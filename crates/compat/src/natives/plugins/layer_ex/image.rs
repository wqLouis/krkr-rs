//! The `GdiPlus.Image` value type.
//!
//! Reference: `reference/cpp/plugins/layerex_draw/blend2d/LayerExDraw.cpp`
//! (`ImageConvertor`, `ImageFactory`, `ImageLoad`, `ImageClone`,
//! `ImageBounds`, `NCB_REGISTER_GDIP_SUBCLASS2(GdipImage, ImageConvertor)`)
//! and `blend2d/LayerExDraw.hpp` (`class GdipImage`). The wrapper holds a
//! decoded bitmap and turns its pixels in place on `RotateFlip`. The port
//! keeps the decoded straight-alpha RGBA and reproduces the accessor results.
//! The pixels come from the engine's decoded-image cache.
#![allow(unsafe_code)]

use std::cell::RefCell;
use std::ffi::c_void;
use std::rc::{Rc, Weak};

use crate::engine_api::{
    BitmapState, DecodedImageKey, DecodedImageMode, Storage, StorageReadError,
};
use tjs::native_seam::{self, MemberFn, NativeClass, NativeInstance};
use tjs::vm::runtime::bridge::CHandle;
use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::variant::{Closure, Variant};

use super::appearance::{engine_error, loose_string, strict_integer};
use super::scene_mut;
use crate::natives::visual::{COLOR_KEY_NONE, image_candidates, resolved_image_name};
use crate::storage::strip_file_media;
use crate::{CompatCtx, CompatError};

/// `PixelFormatGDI` / `PixelFormatAlpha` / `PixelFormatCanonical`
/// (`reference/cpp/plugins/layerex_draw/blend2d/LayerExDraw.hpp:14-19`).
const PIXEL_FORMAT_GDI: i64 = 0x0002_0000;
const PIXEL_FORMAT_ALPHA: i64 = 0x0004_0000;
const PIXEL_FORMAT_CANONICAL: i64 = 0x0020_0000;

/// `PixelFormat32bppRGB` / `PixelFormat32bppARGB` (`reference/cpp/plugins/
/// layerex_draw/blend2d/LayerExDraw.hpp:33-35`).
const PIXEL_FORMAT_32BPP_RGB: i64 = 9 | (32 << 8) | PIXEL_FORMAT_GDI;
const PIXEL_FORMAT_32BPP_ARGB: i64 =
    10 | (32 << 8) | PIXEL_FORMAT_ALPHA | PIXEL_FORMAT_GDI | PIXEL_FORMAT_CANONICAL;

/// `ImageFlagsHasAlpha` / `ImageFlagsColorSpaceRGB` / `ImageFlagsReadOnly`
/// (`reference/cpp/plugins/layerex_draw/blend2d/LayerExDraw.hpp:54,57,60`).
const IMAGE_FLAGS_HAS_ALPHA: i64 = 0x0002;
const IMAGE_FLAGS_COLOR_SPACE_RGB: i64 = 0x0010;
const IMAGE_FLAGS_READONLY: i64 = 0x0001_0000;

/// `ImageTypeUnknown` / `ImageTypeBitmap` / `ImageTypeMetafile`
/// (`reference/cpp/plugins/layerex_draw/blend2d/LayerExDraw.hpp:213-216`).
const IMAGE_TYPE_UNKNOWN: i64 = 0;
const IMAGE_TYPE_BITMAP: i64 = 1;
const IMAGE_TYPE_METAFILE: i64 = 2;

/// `InvalidParameter` in the `GdiPlus.Status` table.
const INVALID_PARAMETER: i64 = 2;

/// The reference `GdipImage` payload (`reference/cpp/plugins/layerex_draw/
/// blend2d/LayerExDraw.hpp:630-773`): a bitmap image plus the rotate/flip
/// operation. A freshly loaded image is always a bitmap (`type == 0`).
#[derive(Clone, Debug, Default)]
pub(super) struct ImageData {
    /// 0 = bitmap, 1 = vector metafile.
    kind: i32,
    width: i32,
    height: i32,
    /// Straight-alpha RGBA8, `width * height * 4` bytes.
    rgba: Vec<u8>,
    /// Whether the encoded image carried an alpha channel.
    has_alpha: bool,
}

impl ImageData {
    /// Reference `_core.empty()`: a vector image and a bitmap with no data
    /// are empty.
    fn is_empty(&self) -> bool {
        self.kind != 0 || self.rgba.is_empty()
    }

    /// The raster dimensions, after checking that the pixel buffer holds four
    /// straight-alpha RGBA8 bytes per pixel.
    ///
    /// # Errors
    ///
    /// Returns an error when a stored dimension is negative, the size is not
    /// representable, or the buffer length disagrees with it.
    fn checked_raster_size(&self) -> Result<(u32, u32), String> {
        let width = u32::try_from(self.width)
            .map_err(|_| format!("the image width {} is out of range", self.width))?;
        let height = u32::try_from(self.height)
            .map_err(|_| format!("the image height {} is out of range", self.height))?;
        let width_slots = usize::try_from(width)
            .map_err(|_| format!("the image size {width}x{height} is not representable"))?;
        let height_slots = usize::try_from(height)
            .map_err(|_| format!("the image size {width}x{height} is not representable"))?;
        let expected = width_slots
            .checked_mul(height_slots)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| format!("the image size {width}x{height} is not representable"))?;
        if self.rgba.len() != expected {
            return Err(format!(
                "the image pixel buffer holds {} bytes, {expected} expected",
                self.rgba.len()
            ));
        }
        Ok((width, height))
    }

    /// The pixels a drawing operation blits.
    ///
    /// `Ok(None)` when the image has nothing to place — an empty image, or the
    /// vector kind, which has no raster.
    ///
    /// # Errors
    ///
    /// Returns an error when the payload's dimensions and pixel buffer do not
    /// describe the same raster.
    pub(super) fn blit_snapshot(&self) -> Result<Option<BitmapState>, String> {
        if self.is_empty() {
            return Ok(None);
        }
        let (width, height) = self.checked_raster_size()?;
        Ok(Some(BitmapState::new(width, height, self.rgba.clone())))
    }

    /// Apply `transform` to the raster in place: the pixels are rotated or
    /// mirrored and a quarter turn swaps the stored width and height, so the
    /// size accessors and a later draw see the transformed image.
    ///
    /// An image with no raster has nothing to transform.
    ///
    /// # Errors
    ///
    /// Returns an error when the payload's dimensions and pixel buffer do not
    /// describe the same raster.
    fn apply_rotate_flip(&mut self, transform: RotateFlip) -> Result<(), String> {
        if transform == RotateFlip::Keep || self.is_empty() {
            return Ok(());
        }
        let (width, height) = self.checked_raster_size()?;
        let (out_width, out_height) = transform.size(width, height);
        let (src_width, src_height) = (width as usize, height as usize);
        let (dest_width, dest_height) = (out_width as usize, out_height as usize);
        let src_stride = src_width * 4;
        let dest_stride = dest_width * 4;
        let mut rgba = vec![0u8; self.rgba.len()];
        for y in 0..dest_height {
            for x in 0..dest_width {
                let (sx, sy) = transform.source(src_width, src_height, x, y);
                let src = sy * src_stride + sx * 4;
                let dest = y * dest_stride + x * 4;
                rgba[dest..dest + 4].copy_from_slice(&self.rgba[src..src + 4]);
            }
        }
        self.width = i32::try_from(out_width)
            .map_err(|_| format!("the rotated image width {out_width} is out of range"))?;
        self.height = i32::try_from(out_height)
            .map_err(|_| format!("the rotated image height {out_height} is out of range"))?;
        self.rgba = rgba;
        Ok(())
    }
}

/// The rotate/flip transforms `RotateFlip` applies to an image's pixels.
///
/// A quarter turn exchanges the width and the height; every other transform
/// keeps them.
#[derive(Clone, Copy, Debug, PartialEq)]
enum RotateFlip {
    /// `RotateNoneFlipNone`: the image stays as it is.
    Keep,
    /// `Rotate90FlipNone`: a quarter turn clockwise.
    Clockwise90,
    /// `Rotate180FlipNone`: a half turn.
    HalfTurn,
    /// `Rotate270FlipNone`: a quarter turn counter-clockwise.
    CounterClockwise90,
    /// `RotateNoneFlipX`: a horizontal mirror.
    MirrorX,
    /// `Rotate90FlipX`: a quarter turn clockwise, then a horizontal mirror.
    Clockwise90MirrorX,
    /// `RotateNoneFlipY`: a vertical mirror.
    MirrorY,
    /// `Rotate270FlipX`: a quarter turn counter-clockwise, then a horizontal
    /// mirror.
    CounterClockwise90MirrorX,
}

impl RotateFlip {
    /// The transform `flip_type` names, or `InvalidParameter` for a value
    /// outside the `RotateFlipType` range.
    fn from_type(flip_type: i64) -> Result<Self, i64> {
        Ok(match flip_type {
            0 => Self::Keep,
            1 => Self::Clockwise90,
            2 => Self::HalfTurn,
            3 => Self::CounterClockwise90,
            4 => Self::MirrorX,
            5 => Self::Clockwise90MirrorX,
            6 => Self::MirrorY,
            7 => Self::CounterClockwise90MirrorX,
            _ => return Err(INVALID_PARAMETER),
        })
    }

    /// The size of the raster after the transform.
    fn size(self, width: u32, height: u32) -> (u32, u32) {
        match self {
            Self::Clockwise90
            | Self::CounterClockwise90
            | Self::Clockwise90MirrorX
            | Self::CounterClockwise90MirrorX => (height, width),
            Self::Keep | Self::HalfTurn | Self::MirrorX | Self::MirrorY => (width, height),
        }
    }

    /// The source pixel the destination pixel `(x, y)` reads. `width` and
    /// `height` are the source dimensions, and non-empty images are at least
    /// one pixel wide and high.
    fn source(self, width: usize, height: usize, x: usize, y: usize) -> (usize, usize) {
        match self {
            Self::Keep => (x, y),
            Self::Clockwise90 => (y, height - 1 - x),
            Self::HalfTurn => (width - 1 - x, height - 1 - y),
            Self::CounterClockwise90 => (width - 1 - y, x),
            Self::MirrorX => (width - 1 - x, y),
            Self::Clockwise90MirrorX => (y, x),
            Self::MirrorY => (x, height - 1 - y),
            Self::CounterClockwise90MirrorX => (width - 1 - y, height - 1 - x),
        }
    }
}

/// Read `name` through the attached storage, under the storage names an image
/// request is looked up under.
///
/// A request that carries an extension is read under that name alone; a
/// request that carries none is read as given first and then under each
/// registered extension. Only a missing entry advances to the next candidate;
/// any other read failure is returned as itself.
fn read_image_candidate(
    storage: &Storage,
    name: &str,
) -> Result<Option<(String, Vec<u8>)>, StorageReadError> {
    for candidate in image_candidates(name) {
        match storage.read(&candidate) {
            Ok(bytes) => return Ok(Some((resolved_image_name(name, &candidate), bytes))),
            Err(StorageReadError::NotFound(_)) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

/// Load `name` through the attached storage and the installed host decoder.
///
/// The reference `loadImage` returns an empty image for a missing placed path
/// or a decode failure, so `Ok(None)` here is the empty image. A storage read
/// failure that is not "not found" is returned as itself instead of being
/// retried as the next candidate.
///
/// The pixels come from the engine's decoded-image cache, keyed by the storage
/// name the candidate search resolved: a second load of that entry reuses the
/// pixels instead of decoding them again.
fn load_image_data(ctx: &CompatCtx, name: &str) -> Result<Option<ImageData>, String> {
    // SAFETY: `ctx` was resolved from the installed binding.
    let services = unsafe { ctx.services() };
    let Some(storage) = services.storage() else {
        return Ok(None);
    };
    // SAFETY: `attach_storage` guarantees the pointer stays valid.
    let storage = unsafe { &*storage };
    let Some((resolved, bytes)) =
        read_image_candidate(storage, name).map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    let key = DecodedImageKey::new(
        strip_file_media(&resolved),
        COLOR_KEY_NONE,
        DecodedImageMode::Full,
        0,
        0,
    );
    let decoded = {
        let scene = scene_mut(ctx)?;
        scene.cached_decoded_image(key, || {
            let resolver = crate::resource::resource_state(ctx);
            let decoded = resolver.decode(&bytes, Some(&resolved))?;
            if !decoded.is_consistent() {
                return Err("the decoded image is malformed".to_string());
            }
            Ok(decoded)
        })
    };
    let decoded = match decoded {
        Ok(decoded) => decoded,
        Err(error) => {
            log::warn!("image: cannot decode {resolved:?}: {error}");
            return Ok(None);
        }
    };
    let has_alpha = {
        let resolver = crate::resource::resource_state(ctx);
        match resolver.probe(&bytes, Some(&resolved)) {
            Ok(info) => info.has_alpha,
            Err(error) => {
                log::warn!("image: cannot probe {resolved:?}: {error}");
                decoded
                    .rgba
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|pixel| pixel[3] < 255)
            }
        }
    };
    Ok(Some(ImageData {
        kind: 0,
        width: decoded.width as i32,
        height: decoded.height as i32,
        rgba: decoded.rgba,
        has_alpha,
    }))
}

/// A class handle a table member uses to make another object of that class.
type ClassHandle = Rc<RefCell<Option<Weak<NativeClass>>>>;

/// The class behind a handle filled after the class table was built.
fn class_from(handle: &ClassHandle) -> Result<Rc<NativeClass>, ObjectError> {
    handle
        .borrow()
        .as_ref()
        .and_then(|weak| weak.upgrade())
        .ok_or(ObjectError::InvalidObject)
}

/// A retained engine object as a variant the member call can return.
fn object_variant(
    host: &tjs::Tjs2Engine,
    object: tjs::DetachedValue,
) -> Result<Variant, ObjectError> {
    let handle = CHandle::new(Rc::new(host.share()), object)?;
    Ok(Variant::Object(Closure::bound(Rc::new(handle))))
}

/// The components a construction installs on a new `Image`.
fn make_payload(engine: *mut c_void, arguments: &[Variant]) -> Result<ImageData, ObjectError> {
    match arguments {
        [] => Ok(ImageData::default()),
        [Variant::String(name)] => {
            let (_host, ctx) = super::bound(engine)
                .map_err(|error| engine_error(format!("GdiPlus.Image: {error}")))?;
            match load_image_data(&ctx, &name.to_string())
                .map_err(|error| engine_error(format!("GdiPlus.Image: {error}")))?
            {
                Some(data) => Ok(data),
                None => Ok(ImageData::default()),
            }
        }
        _ => Err(engine_error("GdiPlus.Image: invalid parameter")),
    }
}

/// The payload cell behind an instance of this class.
fn payload_cell(
    instance: &dyn tjs::native_seam::NativeObject,
) -> Result<&RefCell<ImageData>, ObjectError> {
    instance
        .payload()
        .downcast_ref::<RefCell<ImageData>>()
        .ok_or(ObjectError::InvalidObject)
}

/// `load(filename)` replaces the image with the decoded file.
fn load(
    data: &mut ImageData,
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(value) = arguments.first() else {
        return Err(engine_error("GdiPlus.Image.load requires 1 argument"));
    };
    let (_host, ctx) = super::bound(engine)
        .map_err(|error| engine_error(format!("GdiPlus.Image.load: {error}")))?;
    let name = loose_string(value);
    let loaded = load_image_data(&ctx, &name)
        .map_err(|error| engine_error(format!("GdiPlus.Image.load: {error}")))?;
    *data = loaded.unwrap_or_default();
    Ok(Variant::Void)
}

/// `Clone()` makes a fresh image with the same pixels and transform.
fn clone(handle: &ClassHandle, data: &ImageData) -> Result<Variant, ObjectError> {
    let class = class_from(handle)?;
    let receiver: Rc<dyn Dispatch> = NativeInstance::new(&class, "Image", data.clone());
    Ok(Variant::Object(Closure::bound(receiver)))
}

/// `GetBounds()` — the image rectangle as a `RectF`.
fn get_bounds(engine: *mut c_void, data: &ImageData) -> Result<Variant, ObjectError> {
    let (host, _ctx) = super::bound(engine)
        .map_err(|error| engine_error(format!("GdiPlus.Image.GetBounds: {error}")))?;
    let (x, y, w, h) = if data.kind == 0 && !data.is_empty() {
        (0.0, 0.0, f64::from(data.width), f64::from(data.height))
    } else {
        (0.0, 0.0, 0.0, 0.0)
    };
    let host = host.engine();
    let object = super::new_rectf(host, x, y, w, h)
        .map_err(|error| engine_error(format!("GdiPlus.Image.GetBounds: {error}")))?;
    object_variant(host, object)
}

/// The one member table `Image` publishes.
fn image_class(engine: *mut c_void) -> Rc<NativeClass> {
    let handle: ClassHandle = Rc::new(RefCell::new(None));
    let mut table: Vec<(&'static str, MemberFn)> = Vec::new();

    let local_engine = engine;
    table.push((
        "load",
        native_seam::refused_instance(move |data: &mut ImageData, arguments, _objthis| {
            load(data, local_engine, arguments)
        }),
    ));

    let clone_handle = Rc::clone(&handle);
    table.push((
        "Clone",
        native_seam::refused_instance(move |data: &mut ImageData, _arguments, _objthis| {
            clone(&clone_handle, data)
        }),
    ));

    let bounds_engine = engine;
    table.push((
        "GetBounds",
        native_seam::refused_instance(move |data: &mut ImageData, _arguments, _objthis| {
            get_bounds(bounds_engine, data)
        }),
    ));

    table.push((
        "GetFlags",
        native_seam::refused_instance(|data: &mut ImageData, _arguments, _objthis| {
            let flags = if data.kind == 0 {
                if data.is_empty() {
                    0
                } else {
                    IMAGE_FLAGS_HAS_ALPHA | IMAGE_FLAGS_COLOR_SPACE_RGB
                }
            } else {
                IMAGE_FLAGS_READONLY | IMAGE_FLAGS_COLOR_SPACE_RGB
            };
            Ok(Variant::Integer(flags))
        }),
    ));

    type ImageGet = fn(&ImageData) -> i64;
    let integers: [(&'static str, ImageGet); 5] = [
        ("GetHeight", |data| i64::from(data.height)),
        ("GetWidth", |data| i64::from(data.width)),
        ("GetLastStatus", |data| i64::from(data.is_empty())),
        ("GetPixelFormat", |data| {
            if data.kind != 0 || data.is_empty() {
                0
            } else if data.has_alpha {
                PIXEL_FORMAT_32BPP_ARGB
            } else {
                PIXEL_FORMAT_32BPP_RGB
            }
        }),
        ("GetType", |data| {
            if data.kind == 0 {
                if data.is_empty() {
                    IMAGE_TYPE_UNKNOWN
                } else {
                    IMAGE_TYPE_BITMAP
                }
            } else if data.kind == 1 {
                IMAGE_TYPE_METAFILE
            } else {
                IMAGE_TYPE_UNKNOWN
            }
        }),
    ];
    for (name, get) in integers {
        table.push((
            name,
            native_seam::refused_instance(move |data: &mut ImageData, _arguments, _objthis| {
                Ok(Variant::Integer(get(data)))
            }),
        ));
    }
    for name in ["GetHorizontalResolution", "GetVerticalResolution"] {
        table.push((
            name,
            native_seam::refused_instance(|_data: &mut ImageData, _arguments, _objthis| {
                Ok(Variant::Real(96.0))
            }),
        ));
    }
    table.push((
        "RotateFlip",
        native_seam::refused_instance(|data: &mut ImageData, arguments, _objthis| {
            let Some(value) = arguments.first() else {
                return Err(engine_error("GdiPlus.Image.RotateFlip requires 1 argument"));
            };
            let flip_type = strict_integer(value, "GdiPlus.Image.RotateFlip")?;
            match RotateFlip::from_type(flip_type) {
                Ok(transform) => match data.apply_rotate_flip(transform) {
                    Ok(()) => Ok(Variant::Integer(0)),
                    Err(error) => Err(engine_error(format!("GdiPlus.Image.RotateFlip: {error}"))),
                },
                Err(status) => Ok(Variant::Integer(status)),
            }
        }),
    ));
    table.push(("finalize", native_seam::finalizer()));

    let class = NativeClass::new(
        "Image",
        Rc::new(()),
        table,
        Some(Rc::new(move |class, arguments| {
            let data = make_payload(local_engine, arguments)?;
            let receiver: Rc<dyn Dispatch> = NativeInstance::new(class, "Image", data);
            let local = local_engine;
            native_seam::class_named_constructor(class, &receiver, move |arguments| {
                make_payload(local, arguments)
            })?;
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    );
    *handle.borrow_mut() = Some(Rc::downgrade(&class));

    class.set_base_constructor(move |class, receiver| {
        let instance = NativeInstance::new(class, "Image", ImageData::default());
        let native: Rc<dyn tjs::native_seam::NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        let local = local_engine;
        class.install_named_constructor(receiver, move |arguments, instance| {
            let cell = payload_cell(instance.as_ref())?;
            *cell.borrow_mut() = make_payload(local, arguments)?;
            Ok(Variant::Void)
        })?;
        Ok(Some(instance))
    });
    class
}

/// Register the `Image` class.
pub(super) fn register_class(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let engine = unsafe { ctx.engine() }.raw() as *mut c_void;
    let class = image_class(engine);
    super::appearance::layer_ex_classes(ctx).image = Some(Rc::downgrade(&class));
    ctx.register_rust_class(class)
}
