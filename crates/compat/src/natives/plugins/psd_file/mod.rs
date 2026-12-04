//! `PSD` native class — the `psd.dll` plugin surface.
//!
//! Behavioral reference: `reference/cpp/plugins/psdfile/`
//! (`main.cpp`, `psdclass.{h,cpp}`, `psdclass_load*.cpp`, `psdparse/`). The
//! plugin parses a Photoshop document (header, colour mode, image resources,
//! layers and the merged composite), expands the RLE / zip channel data and
//! exposes the decoded pixels as L2 bitmaps on a script [`Layer`].
//!
//! The registered surface mirrors `NCB_REGISTER_CLASS(PSD)`:
//!
//! * the constructor and `load`;
//! * read-only `width`, `height`, `channels`, `depth`, `color_mode` and
//!   `layer_count`;
//! * `getLayerType`, `getLayerName`, `getLayerInfo`;
//! * `getLayerData`, `getLayerDataRaw`, `getLayerDataMask`;
//! * `getSlices`, `getGuides`, `getBlend`, `getLayerComp`;
//! * the static `color_mode_*`, `blend_mode_*`, `layer_type_*` constants and
//!   `clearStorageCache`.
//!
//! A `psd://` storage media would let a layer image be opened as
//! `psd://file.psd/root/folder/layer.bmp`. The engine owns the media-provider
//! seam, and nothing here registers a `psd://` provider, so that part of the
//! plugin is a deliberate no-op and the class surface is what the module
//! serves. The `loadMemory`/`loadStream` helpers are native helpers rather
//! than TJS members, so they are not registered.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::rc::Rc;

use crate::engine_api::{Scene, StorageReadError};
use api::blend::BlendMode as SceneBlend;
use api::fs::FsPath;
use tjs::native_seam::{self, MemberFn, NativeClass, NativeInstance, NativeObject};
use tjs::vm::runtime::bridge::{CHandle, retain_host_object};
use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{DetachedValue, Tjs2Engine, Tjs2ValueId, TjsValue};

use crate::native_util::services as bound_services;
use crate::natives::construct;
use crate::natives::system::{EngineBinding, resolve};
use crate::natives::visual::from_native;
use crate::storage::strip_file_media;
use crate::{CompatCtx, CompatError, CompatServices};

use psd::decode;
use psd::parse::{
    BlendMode, GridGuideResource, ImageMode, LayerInfo, LayerType, PsdFile, SliceResource,
};

// ---------------------------------------------------------------------------
// Per-instance payload
// ---------------------------------------------------------------------------

/// The parsed document, if `load` has succeeded.
#[derive(Default)]
struct PsdInst {
    file: Option<PsdFile>,
}

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

const COLOR_MODE_BITMAP: i64 = 0;
const COLOR_MODE_GRAYSCALE: i64 = 1;
const COLOR_MODE_INDEXED: i64 = 2;
const COLOR_MODE_RGB: i64 = 3;
const COLOR_MODE_CMYK: i64 = 4;
const COLOR_MODE_MULTICHANNEL: i64 = 7;
const COLOR_MODE_DUOTONE: i64 = 8;
const COLOR_MODE_LAB: i64 = 9;

const BLEND_MODE_NORMAL: i64 = 0;
const BLEND_MODE_DISSOLVE: i64 = 1;
const BLEND_MODE_DARKEN: i64 = 2;
const BLEND_MODE_MULTIPLY: i64 = 3;
const BLEND_MODE_COLOR_BURN: i64 = 4;
const BLEND_MODE_LINEAR_BURN: i64 = 5;
const BLEND_MODE_LIGHTEN: i64 = 6;
const BLEND_MODE_SCREEN: i64 = 7;
const BLEND_MODE_COLOR_DODGE: i64 = 8;
const BLEND_MODE_LINEAR_DODGE: i64 = 9;
const BLEND_MODE_OVERLAY: i64 = 10;
const BLEND_MODE_SOFT_LIGHT: i64 = 11;
const BLEND_MODE_HARD_LIGHT: i64 = 12;
const BLEND_MODE_VIVID_LIGHT: i64 = 13;
const BLEND_MODE_LINEAR_LIGHT: i64 = 14;
const BLEND_MODE_PIN_LIGHT: i64 = 15;
const BLEND_MODE_HARD_MIX: i64 = 16;
const BLEND_MODE_DIFFERENCE: i64 = 17;
const BLEND_MODE_EXCLUSION: i64 = 18;
const BLEND_MODE_HUE: i64 = 19;
const BLEND_MODE_SATURATION: i64 = 20;
const BLEND_MODE_COLOR: i64 = 21;
const BLEND_MODE_LUMINOSITY: i64 = 22;
const BLEND_MODE_PASS_THROUGH: i64 = 23;
const BLEND_MODE_DARKER_COLOR: i64 = 24;
const BLEND_MODE_LIGHTER_COLOR: i64 = 25;
const BLEND_MODE_SUBTRACT: i64 = 26;
const BLEND_MODE_DIVIDE: i64 = 27;

const LAYER_TYPE_NORMAL: i64 = 0;
const LAYER_TYPE_HIDDEN: i64 = 1;
const LAYER_TYPE_FOLDER: i64 = 2;
const LAYER_TYPE_ADJUST: i64 = 3;
const LAYER_TYPE_FILL: i64 = 4;

/// A read-only integer constant on the class object.
fn constant(value: i64) -> MemberFn {
    native_seam::value(move |_class| Variant::Integer(value))
}

// ---------------------------------------------------------------------------
// TJS object helpers
// ---------------------------------------------------------------------------

/// Set an integer member.
fn set_int_member(
    host: &Tjs2Engine,
    object: Tjs2ValueId,
    key: &str,
    value: i64,
) -> Result<(), String> {
    host.set_member(object, key, &TjsValue::Integer(value))
        .map_err(|error| error.to_string())
}

/// Set a string member.
fn set_str_member(
    host: &Tjs2Engine,
    object: Tjs2ValueId,
    key: &str,
    value: &str,
) -> Result<(), String> {
    host.set_member(object, key, &TjsValue::String(value.to_string()))
        .map_err(|error| error.to_string())
}

/// Move a retained object into a member; the retention is consumed by the
/// member copy.
fn set_obj_member(
    host: &Tjs2Engine,
    object: Tjs2ValueId,
    key: &str,
    child: DetachedValue,
) -> Result<(), String> {
    let id = child.raw_id();
    host.set_member(object, key, &TjsValue::Retained(id.as_ptr() as u64))
        .map_err(|error| error.to_string())?;
    std::mem::forget(child);
    Ok(())
}

/// An engine-facing failure, with the text a script sees.
fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

/// The write a class object answers for an instance property it has no
/// instance for.
fn class_only() -> ObjectError {
    ObjectError::CallNotServed
}

/// The engine binding a member runs on.
fn bound(engine: *mut c_void, member: &str) -> Result<EngineBinding, ObjectError> {
    resolve(engine)
        .ok_or_else(|| engine_error(format!("PSD.{member}: compat context is not bound")))
}

/// A retained engine object as a variant, owning the scope that keeps it
/// alive.
fn object_variant(host: &Tjs2Engine, object: DetachedValue) -> Result<Variant, ObjectError> {
    let handle = CHandle::new(Rc::new(host.share()), object)
        .map_err(|error| engine_error(format!("PSD: the object was refused: {error}")))?;
    let object: Rc<dyn Dispatch> = Rc::new(handle);
    Ok(Variant::Object(Closure::bound(object)))
}

/// The parsed document the members read.
fn file_of(payload: &PsdInst) -> Result<&PsdFile, ObjectError> {
    payload
        .file
        .as_ref()
        .ok_or_else(|| engine_error("PSD: no data"))
}

/// The text form the members read an argument in: a text, and the decimal form
/// of a number; every other kind is empty.
fn loose_string(value: &Variant) -> String {
    match value {
        Variant::String(text) => text.to_string(),
        Variant::Integer(number) => number.to_string(),
        Variant::Real(number) => number.to_string(),
        Variant::Void | Variant::Octet(_) | Variant::Object(_) => String::new(),
    }
}

/// The integer form the members read an argument in: a number, the numeric form
/// of a text, and zero for every other kind.
fn loose_integer(value: &Variant) -> i64 {
    match value {
        Variant::Integer(number) => *number,
        Variant::Real(number) => *number as i64,
        Variant::String(text) => crate::natives::system::tjs_string_to_integer(&text.to_string()),
        Variant::Void | Variant::Octet(_) | Variant::Object(_) => 0,
    }
}

// ---------------------------------------------------------------------------
// Scene helpers
// ---------------------------------------------------------------------------

/// The attached L2 scene, mutably.
fn scene_mut<'a>(ctx: &CompatCtx) -> Result<&'a mut Scene, String> {
    // SAFETY: `ctx` is only created for a bound, live engine, so its service pointer is valid for `scene_mut`.
    let ptr = unsafe { ctx.services() }
        .scene()
        .ok_or_else(|| "PSD: no scene attached".to_string())?;
    // SAFETY: the host keeps the attached scene alive for the binding's
    // lifetime and the VM is single-threaded.
    Ok(unsafe { &mut *ptr })
}

/// ARGB (`0xAARRGGBB`) → straight-alpha RGBA.
fn argb_to_rgba(color: i64) -> [u8; 4] {
    let value = color as u32;
    [
        (value >> 16) as u8,
        (value >> 8) as u8,
        value as u8,
        (value >> 24) as u8,
    ]
}

/// The scene blend for a PSD blend mode.
fn psd_blend_to_scene(blend: BlendMode) -> SceneBlend {
    // Every type the mapping names is a type the layer knows, so the
    // fallback is the normal type the unsupported modes report.
    from_native(i64::from(tvp_layer_type(blend))).unwrap_or(SceneBlend::PsNormal)
}

/// The `tTVPLayerType` a PSD blend mode maps onto.
fn tvp_layer_type(blend: BlendMode) -> i32 {
    match blend {
        BlendMode::Normal => 13,      // ltPsNormal
        BlendMode::Darken => 25,      // ltPsDarken
        BlendMode::Multiply => 16,    // ltPsMultiplicative
        BlendMode::ColorBurn => 23,   // ltPsColorBurn
        BlendMode::LinearBurn => 15,  // ltPsSubtractive
        BlendMode::Lighten => 24,     // ltPsLighten
        BlendMode::Screen => 17,      // ltPsScreen
        BlendMode::ColorDodge => 21,  // ltPsColorDodge
        BlendMode::LinearDodge => 14, // ltPsAdditive
        BlendMode::Overlay => 18,     // ltPsOverlay
        BlendMode::SoftLight => 20,   // ltPsSoftLight
        BlendMode::HardLight => 19,   // ltPsHardLight
        BlendMode::Difference => 26,  // ltPsDifference
        BlendMode::Exclusion => 28,   // ltPsExclusion
        // Every other mode is unsupported and reports the normal type.
        BlendMode::Invalid
        | BlendMode::Dissolve
        | BlendMode::VividLight
        | BlendMode::LinearLight
        | BlendMode::PinLight
        | BlendMode::HardMix
        | BlendMode::Hue
        | BlendMode::Saturation
        | BlendMode::Color
        | BlendMode::Luminosity
        | BlendMode::PassThrough
        | BlendMode::DarkerColor
        | BlendMode::LighterColor
        | BlendMode::Subtract
        | BlendMode::Divide => 13,
    }
}

/// Allocate (or resize) `layer_id`'s bitmap and return its id, filling new
/// area with the layer's neutral colour.
fn ensure_bitmap(scene: &mut Scene, layer_id: u32, width: u32, height: u32) -> Option<u32> {
    let (fill, existing) = {
        let layer = scene.layer(layer_id)?;
        (argb_to_rgba(layer.neutral_color), layer.bitmap)
    };
    match existing {
        Some(bitmap_id) => {
            scene.resize_bitmap(bitmap_id, width, height, fill);
            Some(bitmap_id)
        }
        None => {
            let count = (width as usize)
                .checked_mul(height as usize)?
                .checked_mul(4)?;
            let mut rgba = vec![0u8; count];
            for chunk in rgba.as_chunks_mut::<4>().0.iter_mut() {
                chunk.copy_from_slice(&fill);
            }
            Some(scene.add_bitmap(width, height, rgba))
        }
    }
}

/// Copy `pixels` into the layer's bitmap, resizing it first. The image is the
/// layer's MainImage: the reference writes it through
/// `mainImageBufferForWrite` (`reference/cpp/plugins/psdfile/psdclass.cpp:380-385`),
/// so the layer owns it and no script `Bitmap` object claims it.
fn write_layer_pixels(scene: &mut Scene, layer_id: u32, width: u32, height: u32, pixels: Vec<u8>) {
    let Some(bitmap_id) = ensure_bitmap(scene, layer_id, width, height) else {
        return;
    };
    scene.replace_bitmap_image(bitmap_id, width, height, pixels);
    if let Some(layer) = scene.layer_mut(layer_id) {
        layer.bitmap = Some(bitmap_id);
        layer.image_modified = true;
    }
}

/// Place a decoded layer image (reference `PSD::_getLayerData`).
fn place_layer_image(
    scene: &mut Scene,
    layer_id: u32,
    image: decode::LayerImage,
    visible: bool,
    name: &str,
) {
    let decode::LayerImage {
        left,
        top,
        width,
        height,
        opacity,
        blend,
        pixels,
    } = image;
    write_layer_pixels(scene, layer_id, width, height, pixels);
    if let Some(layer) = scene.layer_mut(layer_id) {
        layer.rect.x = left;
        layer.rect.y = top;
        layer.rect.w = width;
        layer.rect.h = height;
        layer.image_left = 0;
        layer.image_top = 0;
        layer.image_width = width;
        layer.image_height = height;
        layer.opacity = f32::from(opacity) / 255.0;
        layer.visible = visible;
        layer.blend = psd_blend_to_scene(blend);
        layer.name = name.to_string();
        layer.image_modified = true;
    }
}

// ---------------------------------------------------------------------------
// Layer argument resolution
// ---------------------------------------------------------------------------

/// Read a scene layer id out of a layer object argument (reference
/// `ncbPropAccessor`-based `Layer` downcast): the VM's native-instance
/// lookup for the `Layer` class. A non-`Layer` object is an error.
fn resolve_layer_id(
    host: &Tjs2Engine,
    services: &CompatServices,
    value: &Variant,
) -> Result<u32, String> {
    let id = match value {
        Variant::Integer(number) => *number,
        Variant::Real(number) => *number as i64,
        Variant::Object(closure) => {
            let keepalive = retain_object(host, services, closure)?;
            match crate::CompatCtx::native_instance_id(host, keepalive.raw_id(), &["Layer"]) {
                Ok(Some(id)) => i64::from(id),
                Ok(None) => return Err("PSD: not a layer".to_string()),
                Err(error) => return Err(error),
            }
        }
        Variant::Void | Variant::String(_) | Variant::Octet(_) => {
            return Err("PSD: not a layer".to_string());
        }
    };
    u32::try_from(id).map_err(|_| "PSD: not a layer".to_string())
}

/// Retain an object argument for the duration of the lookup that names it.
fn retain_object(
    host: &Tjs2Engine,
    services: &CompatServices,
    closure: &Closure,
) -> Result<DetachedValue, String> {
    let object = closure
        .object()
        .ok_or_else(|| "PSD: not a layer".to_string())?;
    match object.engine_id() {
        Some(id) => host
            .duplicate_retained(id)
            .map_err(|error| error.to_string()),
        None => retain_host_object(host, object, &services.script_globals())
            .map_err(|error| format!("PSD: {error}")),
    }
}

/// The script-visible layer name, preferring the Unicode name.
fn layer_name(layer: &LayerInfo) -> String {
    if layer.layer_name_unicode.is_empty() {
        layer.extra_data.layer_name.clone()
    } else {
        layer.layer_name_unicode.clone()
    }
}

/// Look up layer `no`, validating the index.
fn layer_at(file: &PsdFile, no: i64) -> Result<&LayerInfo, String> {
    if no < 0 || no as usize >= file.layers.len() {
        return Err("PSD: not such layer".to_string());
    }
    Ok(&file.layers[no as usize])
}

// ---------------------------------------------------------------------------
// load
// ---------------------------------------------------------------------------

/// Read a PSD file through the attached L2 storage, falling back to the host
/// file system (the reference's placed-path lookup then local read).
fn read_psd_bytes(ctx: &CompatCtx, filename: &str) -> Result<Vec<u8>, String> {
    // SAFETY: `ctx` is only created for a bound, live engine, so its service pointer is valid for `read_psd_bytes`.
    let services = unsafe { ctx.services() };
    // The media prefix is L3 syntax; the L2 namespace resolves the bare name.
    let lookup = strip_file_media(filename);
    if let Some(storage) = services.storage() {
        // SAFETY: the host keeps the attached storage alive for the binding's
        // lifetime.
        match unsafe { &*storage }.read(lookup) {
            Ok(bytes) => return Ok(bytes),
            Err(StorageReadError::NotFound(_)) => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    let file_system = fs::FileSystem::host("");
    fs::read(&file_system, &FsPath::host(lookup))
        .map_err(|error| format!("cannot read {filename}: {error}"))
}

/// `load()` — read the file, parse it and store the result on the instance.
fn load(
    engine: *mut c_void,
    payload: &mut PsdInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "load")?;
    let ctx = resolved.ctx();
    let Some(filename) = arguments.first() else {
        return Err(engine_error("PSD.load requires 1 argument"));
    };
    let filename = loose_string(filename);

    match read_psd_bytes(&ctx, &filename) {
        Ok(bytes) => match psd::parse::parse(&bytes) {
            Ok(file) => {
                payload.file = Some(file);
                Ok(Variant::Integer(1))
            }
            Err(error) => {
                payload.file = None;
                log::warn!("PSD.load({filename:?}): {error}");
                Ok(Variant::Integer(0))
            }
        },
        Err(error) => {
            payload.file = None;
            log::warn!("PSD.load({filename:?}): {error}");
            Ok(Variant::Integer(0))
        }
    }
}

// ---------------------------------------------------------------------------
// Basic properties
// ---------------------------------------------------------------------------

/// A read-only integer property over the parsed header.
fn header_property(get: fn(&PsdInst) -> i64) -> MemberFn {
    native_seam::property(
        move |payload: &PsdInst| Ok(Variant::Integer(get(payload))),
        Some(|_payload: &mut PsdInst, _value: &Variant| {
            Err(engine_error("PSD: the member is read-only"))
        }),
        class_only,
    )
}

/// The number of layer records, or `-1` when nothing is loaded.
fn layer_count(payload: &PsdInst) -> i64 {
    payload
        .file
        .as_ref()
        .map_or(-1, |file| file.layers.len() as i64)
}

// ---------------------------------------------------------------------------
// Layer accessors
// ---------------------------------------------------------------------------

/// `getLayerType(no)`.
fn get_layer_type(
    engine: *mut c_void,
    payload: &PsdInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    bound(engine, "getLayerType")?;
    let file = file_of(payload)?;
    let Some(no) = arguments.first() else {
        return Err(engine_error("PSD.getLayerType requires 1 argument"));
    };
    let layer = layer_at(file, loose_integer(no)).map_err(engine_error)?;
    Ok(Variant::Integer(i64::from(layer.layer_type.as_i32())))
}

/// `getLayerName(no)`.
fn get_layer_name(
    engine: *mut c_void,
    payload: &PsdInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    bound(engine, "getLayerName")?;
    let file = file_of(payload)?;
    let Some(no) = arguments.first() else {
        return Err(engine_error("PSD.getLayerName requires 1 argument"));
    };
    let layer = layer_at(file, loose_integer(no)).map_err(engine_error)?;
    Ok(Variant::String(TjsString::from(layer_name(layer))))
}

/// Build the `getLayerInfo` dictionary for one layer.
fn build_layer_info(
    host: &Tjs2Engine,
    file: &PsdFile,
    layer: &LayerInfo,
) -> Result<DetachedValue, String> {
    let dict = construct::dictionary(host)?;
    let id = dict.raw_id();
    set_int_member(host, id, "top", i64::from(layer.top))?;
    set_int_member(host, id, "left", i64::from(layer.left))?;
    set_int_member(host, id, "bottom", i64::from(layer.bottom))?;
    set_int_member(host, id, "right", i64::from(layer.right))?;
    set_int_member(host, id, "width", i64::from(layer.width))?;
    set_int_member(host, id, "height", i64::from(layer.height))?;
    set_int_member(host, id, "opacity", i64::from(layer.opacity))?;
    set_int_member(host, id, "fill_opacity", i64::from(layer.fill_opacity))?;
    set_int_member(
        host,
        id,
        "mask",
        i64::from(layer.channels.iter().any(|c| c.is_mask_channel())),
    )?;
    set_int_member(
        host,
        id,
        "type",
        i64::from(tvp_layer_type(layer.blend_mode)),
    )?;
    set_int_member(host, id, "layer_type", i64::from(layer.layer_type.as_i32()))?;
    set_int_member(host, id, "blend_mode", i64::from(layer.blend_mode.as_i32()))?;
    set_int_member(host, id, "visible", i64::from(layer.is_visible()))?;
    set_str_member(host, id, "name", &layer_name(layer))?;
    set_int_member(host, id, "clipping", i64::from(layer.clipping))?;
    set_int_member(host, id, "layer_id", i64::from(layer.layer_id))?;
    set_int_member(host, id, "obsolete", i64::from(layer.is_obsolete()))?;
    set_int_member(
        host,
        id,
        "transparency_protected",
        i64::from(layer.is_transparency_protected()),
    )?;
    set_int_member(
        host,
        id,
        "pixel_data_irrelevant",
        i64::from(layer.is_pixel_data_irrelevant()),
    )?;
    if let Some(parent) = layer.parent {
        set_int_member(
            host,
            id,
            "group_layer_id",
            i64::from(file.layers[parent].layer_id),
        )?;
    }
    if !layer.layer_comps.is_empty() {
        let comps = construct::dictionary(host)?;
        for (comp_id, comp) in &layer.layer_comps {
            let entry = construct::dictionary(host)?;
            set_int_member(host, entry.raw_id(), "id", i64::from(comp.id))?;
            set_int_member(host, entry.raw_id(), "offset_x", i64::from(comp.offset_x))?;
            set_int_member(host, entry.raw_id(), "offset_y", i64::from(comp.offset_y))?;
            set_int_member(host, entry.raw_id(), "enable", i64::from(comp.is_enabled))?;
            set_obj_member(host, comps.raw_id(), &comp_id.to_string(), entry)?;
        }
        set_obj_member(host, id, "layer_comp", comps)?;
    }
    Ok(dict)
}

/// `getLayerInfo(no)`.
fn get_layer_info(
    engine: *mut c_void,
    payload: &PsdInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "getLayerInfo")?;
    let host = resolved.engine();
    let file = file_of(payload)?;
    let Some(no) = arguments.first() else {
        return Err(engine_error("PSD.getLayerInfo requires 1 argument"));
    };
    let layer = layer_at(file, loose_integer(no)).map_err(engine_error)?;
    let dict = build_layer_info(host, file, layer).map_err(engine_error)?;
    object_variant(host, dict)
}

// ---------------------------------------------------------------------------
// Layer data
// ---------------------------------------------------------------------------

/// The mode one of the three `getLayerData*` methods decodes.
struct LayerDatum {
    mode: ImageMode,
    method: &'static str,
}

fn get_layer_data(
    engine: *mut c_void,
    payload: &PsdInst,
    arguments: &[Variant],
    datum: LayerDatum,
) -> Result<Variant, ObjectError> {
    let LayerDatum { mode, method } = datum;
    let resolved = bound(engine, method)?;
    let host = resolved.engine();
    let ctx = resolved.ctx();
    let services = bound_services(&ctx);
    if arguments.len() < 2 {
        return Err(engine_error(format!("PSD.{method} requires 2 arguments")));
    }
    let file = file_of(payload)?;
    let layer = layer_at(file, loose_integer(&arguments[1])).map_err(engine_error)?;
    if layer.layer_type != LayerType::Normal
        && !(layer.layer_type == LayerType::Folder && mode == ImageMode::Mask)
    {
        return Err(engine_error("PSD: invalid layer type"));
    }
    let layer_id = resolve_layer_id(host, services, &arguments[0]).map_err(engine_error)?;
    let image = match decode::layer_image(file, layer, mode) {
        Ok(Some(image)) => image,
        Ok(None) => return Ok(Variant::Void),
        Err(error) => return Err(engine_error(format!("PSD: {error}"))),
    };
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    if scene.layer(layer_id).is_none() {
        return Err(engine_error("PSD: not a layer"));
    }
    let name = layer_name(layer);
    place_layer_image(scene, layer_id, image, layer.is_visible(), &name);
    Ok(Variant::Void)
}

/// `getLayerData(layer, no)` — image with the mask folded into alpha.
fn get_layer_data_masked(
    engine: *mut c_void,
    payload: &PsdInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    get_layer_data(
        engine,
        payload,
        arguments,
        LayerDatum {
            mode: ImageMode::MaskedImage,
            method: "getLayerData",
        },
    )
}

/// `getLayerDataRaw(layer, no)` — the image without its mask.
fn get_layer_data_raw(
    engine: *mut c_void,
    payload: &PsdInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    get_layer_data(
        engine,
        payload,
        arguments,
        LayerDatum {
            mode: ImageMode::Image,
            method: "getLayerDataRaw",
        },
    )
}

/// `getLayerDataMask(layer, no)` — the mask only, as grayscale.
fn get_layer_data_mask(
    engine: *mut c_void,
    payload: &PsdInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    get_layer_data(
        engine,
        payload,
        arguments,
        LayerDatum {
            mode: ImageMode::Mask,
            method: "getLayerDataMask",
        },
    )
}

/// `getBlend(layer)` — the stored composite image.
fn get_blend(
    engine: *mut c_void,
    payload: &PsdInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "getBlend")?;
    let host = resolved.engine();
    let ctx = resolved.ctx();
    let services = bound_services(&ctx);
    let Some(layer_value) = arguments.first() else {
        return Err(engine_error("PSD.getBlend requires 1 argument"));
    };
    let file = file_of(payload)?;
    let (width, height, pixels) = match decode::merged_image(file) {
        Ok(Some(image)) => image,
        Ok(None) => return Ok(Variant::Integer(0)),
        Err(error) => return Err(engine_error(format!("PSD.getBlend: {error}"))),
    };
    let layer_id = resolve_layer_id(host, services, layer_value).map_err(engine_error)?;
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    if scene.layer(layer_id).is_none() {
        return Err(engine_error("PSD: not a layer"));
    }
    write_layer_pixels(scene, layer_id, width, height, pixels);
    if let Some(layer) = scene.layer_mut(layer_id) {
        layer.rect.w = width;
        layer.rect.h = height;
        layer.image_left = 0;
        layer.image_top = 0;
        layer.image_width = width;
        layer.image_height = height;
        layer.image_modified = true;
    }
    Ok(Variant::Integer(1))
}

// ---------------------------------------------------------------------------
// Resources
// ---------------------------------------------------------------------------

/// The `getSlices` dictionary of one document.
fn build_slices(host: &Tjs2Engine, slice: &SliceResource) -> Result<DetachedValue, String> {
    let dict = construct::dictionary(host)?;
    let id = dict.raw_id();
    set_int_member(host, id, "top", i64::from(slice.bounding_top))?;
    set_int_member(host, id, "left", i64::from(slice.bounding_left))?;
    set_int_member(host, id, "bottom", i64::from(slice.bounding_bottom))?;
    set_int_member(host, id, "right", i64::from(slice.bounding_right))?;
    set_str_member(host, id, "name", &slice.group_name)?;
    let array = construct::array(host)?;
    for (index, item) in slice.slices.iter().enumerate() {
        let entry = construct::dictionary(host)?;
        let entry_id = entry.raw_id();
        set_int_member(host, entry_id, "id", i64::from(item.id))?;
        set_int_member(host, entry_id, "group_id", i64::from(item.group_id))?;
        set_int_member(host, entry_id, "origin", i64::from(item.origin))?;
        set_int_member(host, entry_id, "type", i64::from(item.slice_type))?;
        set_int_member(host, entry_id, "left", i64::from(item.left))?;
        set_int_member(host, entry_id, "top", i64::from(item.top))?;
        set_int_member(host, entry_id, "right", i64::from(item.right))?;
        set_int_member(host, entry_id, "bottom", i64::from(item.bottom))?;
        let color = (i64::from(item.color_a) << 24)
            | (i64::from(item.color_r) << 16)
            | (i64::from(item.color_g) << 8)
            | i64::from(item.color_b);
        set_int_member(host, entry_id, "color", color)?;
        set_int_member(
            host,
            entry_id,
            "cell_text_is_html",
            i64::from(item.cell_text_is_html),
        )?;
        set_int_member(
            host,
            entry_id,
            "horizontal_alignment",
            i64::from(item.horizontal_align),
        )?;
        set_int_member(
            host,
            entry_id,
            "vertical_alignment",
            i64::from(item.vertical_align),
        )?;
        set_int_member(
            host,
            entry_id,
            "associated_layer_id",
            i64::from(item.associated_layer_id),
        )?;
        set_str_member(host, entry_id, "name", &item.name)?;
        set_str_member(host, entry_id, "url", &item.url)?;
        set_str_member(host, entry_id, "target", &item.target)?;
        set_str_member(host, entry_id, "message", &item.message)?;
        set_str_member(host, entry_id, "alt_tag", &item.alt_tag)?;
        set_str_member(host, entry_id, "cell_text", &item.cell_text)?;
        set_obj_member(host, array.raw_id(), &index.to_string(), entry)?;
    }
    set_obj_member(host, id, "slices", array)?;
    Ok(dict)
}

/// The `getGuides` dictionary of one document.
fn build_guides(host: &Tjs2Engine, grid: &GridGuideResource) -> Result<DetachedValue, String> {
    let dict = construct::dictionary(host)?;
    let id = dict.raw_id();
    set_int_member(host, id, "horz_grid", i64::from(grid.horizontal_grid))?;
    set_int_member(host, id, "vert_grid", i64::from(grid.vertical_grid))?;
    let vertical = construct::array(host)?;
    let horizontal = construct::array(host)?;
    let mut v = 0usize;
    let mut h = 0usize;
    for guide in &grid.guides {
        if guide.direction == 0 {
            set_obj_element(host, vertical.raw_id(), v, i64::from(guide.location))?;
            v += 1;
        } else {
            set_obj_element(host, horizontal.raw_id(), h, i64::from(guide.location))?;
            h += 1;
        }
    }
    set_obj_member(host, id, "vertical", vertical)?;
    set_obj_member(host, id, "horizontal", horizontal)?;
    Ok(dict)
}

/// The `getLayerComp` dictionary of one document.
fn build_layer_comps(host: &Tjs2Engine, file: &PsdFile) -> Result<DetachedValue, String> {
    let dict = construct::dictionary(host)?;
    let id = dict.raw_id();
    set_int_member(
        host,
        id,
        "last_applied_id",
        i64::from(file.last_applied_comp_id),
    )?;
    let array = construct::array(host)?;
    for (index, comp) in file.layer_comps.iter().enumerate() {
        let entry = construct::dictionary(host)?;
        let entry_id = entry.raw_id();
        set_int_member(host, entry_id, "id", i64::from(comp.id))?;
        set_int_member(
            host,
            entry_id,
            "record_visibility",
            i64::from(comp.record_visibility),
        )?;
        set_int_member(
            host,
            entry_id,
            "record_position",
            i64::from(comp.record_position),
        )?;
        set_int_member(
            host,
            entry_id,
            "record_appearance",
            i64::from(comp.record_appearance),
        )?;
        set_str_member(host, entry_id, "name", &comp.name)?;
        set_str_member(host, entry_id, "comment", &comp.comment)?;
        set_obj_member(host, array.raw_id(), &index.to_string(), entry)?;
    }
    set_obj_member(host, id, "comps", array)?;
    Ok(dict)
}

/// `getSlices()`.
fn get_slices(engine: *mut c_void, payload: &PsdInst) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "getSlices")?;
    let host = resolved.engine();
    let file = file_of(payload)?;
    let Some(slice) = file.slice.as_ref() else {
        return Ok(Variant::Void);
    };
    let dict = build_slices(host, slice).map_err(engine_error)?;
    object_variant(host, dict)
}

/// `getGuides()`.
fn get_guides(engine: *mut c_void, payload: &PsdInst) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "getGuides")?;
    let host = resolved.engine();
    let file = file_of(payload)?;
    let Some(grid) = file.grid_guide.as_ref() else {
        return Ok(Variant::Void);
    };
    let dict = build_guides(host, grid).map_err(engine_error)?;
    object_variant(host, dict)
}

/// `getLayerComp()`.
fn get_layer_comp(engine: *mut c_void, payload: &PsdInst) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "getLayerComp")?;
    let host = resolved.engine();
    let file = file_of(payload)?;
    if file.layer_comps.is_empty() {
        return Ok(Variant::Void);
    }
    let dict = build_layer_comps(host, file).map_err(engine_error)?;
    object_variant(host, dict)
}

/// Append an integer to a TJS array.
fn set_obj_element(
    host: &Tjs2Engine,
    object: Tjs2ValueId,
    index: usize,
    value: i64,
) -> Result<(), String> {
    set_int_member(host, object, &index.to_string(), value)
}

// ---------------------------------------------------------------------------
// The class
// ---------------------------------------------------------------------------

/// One `getLayerData*` entry of the member table.
fn layer_data_member(
    engine: *mut c_void,
    call: fn(*mut c_void, &PsdInst, &[Variant]) -> Result<Variant, ObjectError>,
) -> MemberFn {
    native_seam::instance(move |payload: &mut PsdInst, arguments, _objthis| {
        call(engine, payload, arguments)
    })
}

/// The one member table the `PSD` class publishes.
fn psd_class(engine: *mut c_void) -> Rc<NativeClass> {
    let mut table: Vec<(&'static str, MemberFn)> = vec![
        (
            "PSD",
            native_seam::instance(|payload: &mut PsdInst, _arguments, _objthis| {
                *payload = PsdInst::default();
                Ok(Variant::Void)
            }),
        ),
        (
            "load",
            native_seam::instance(move |payload: &mut PsdInst, arguments, _objthis| {
                load(engine, payload, arguments)
            }),
        ),
        ("getLayerType", layer_data_member(engine, get_layer_type)),
        ("getLayerName", layer_data_member(engine, get_layer_name)),
        ("getLayerInfo", layer_data_member(engine, get_layer_info)),
        (
            "getLayerData",
            layer_data_member(engine, get_layer_data_masked),
        ),
        (
            "getLayerDataRaw",
            layer_data_member(engine, get_layer_data_raw),
        ),
        (
            "getLayerDataMask",
            layer_data_member(engine, get_layer_data_mask),
        ),
        (
            "getSlices",
            native_seam::instance(move |payload: &mut PsdInst, _arguments, _objthis| {
                get_slices(engine, payload)
            }),
        ),
        (
            "getGuides",
            native_seam::instance(move |payload: &mut PsdInst, _arguments, _objthis| {
                get_guides(engine, payload)
            }),
        ),
        (
            "getBlend",
            native_seam::instance(move |payload: &mut PsdInst, arguments, _objthis| {
                get_blend(engine, payload, arguments)
            }),
        ),
        (
            "getLayerComp",
            native_seam::instance(move |payload: &mut PsdInst, _arguments, _objthis| {
                get_layer_comp(engine, payload)
            }),
        ),
        (
            "width",
            header_property(|payload: &PsdInst| {
                payload
                    .file
                    .as_ref()
                    .map_or(-1, |file| i64::from(file.header.width))
            }),
        ),
        (
            "height",
            header_property(|payload: &PsdInst| {
                payload
                    .file
                    .as_ref()
                    .map_or(-1, |file| i64::from(file.header.height))
            }),
        ),
        (
            "channels",
            header_property(|payload: &PsdInst| {
                payload
                    .file
                    .as_ref()
                    .map_or(-1, |file| i64::from(file.header.channels))
            }),
        ),
        (
            "depth",
            header_property(|payload: &PsdInst| {
                payload
                    .file
                    .as_ref()
                    .map_or(-1, |file| i64::from(file.header.depth))
            }),
        ),
        (
            "color_mode",
            header_property(|payload: &PsdInst| {
                payload
                    .file
                    .as_ref()
                    .map_or(-1, |file| i64::from(file.header.mode))
            }),
        ),
        ("layer_count", header_property(layer_count)),
        ("finalize", native_seam::finalizer()),
        (
            // The static cache clear, a no-op: no process-global PSD storage
            // cache is kept.
            "clearStorageCache",
            native_seam::static_member(|_class, _arguments, _objthis| Ok(Variant::Void)),
        ),
    ];
    table.extend([
        ("color_mode_bitmap", constant(COLOR_MODE_BITMAP)),
        ("color_mode_grayscale", constant(COLOR_MODE_GRAYSCALE)),
        ("color_mode_indexed", constant(COLOR_MODE_INDEXED)),
        ("color_mode_rgb", constant(COLOR_MODE_RGB)),
        ("color_mode_cmyk", constant(COLOR_MODE_CMYK)),
        ("color_mode_multichannel", constant(COLOR_MODE_MULTICHANNEL)),
        ("color_mode_duotone", constant(COLOR_MODE_DUOTONE)),
        ("color_mode_lab", constant(COLOR_MODE_LAB)),
        ("blend_mode_normal", constant(BLEND_MODE_NORMAL)),
        ("blend_mode_dissolve", constant(BLEND_MODE_DISSOLVE)),
        ("blend_mode_darken", constant(BLEND_MODE_DARKEN)),
        ("blend_mode_multiply", constant(BLEND_MODE_MULTIPLY)),
        ("blend_mode_color_burn", constant(BLEND_MODE_COLOR_BURN)),
        ("blend_mode_linear_burn", constant(BLEND_MODE_LINEAR_BURN)),
        ("blend_mode_lighten", constant(BLEND_MODE_LIGHTEN)),
        ("blend_mode_screen", constant(BLEND_MODE_SCREEN)),
        ("blend_mode_color_dodge", constant(BLEND_MODE_COLOR_DODGE)),
        ("blend_mode_linear_dodge", constant(BLEND_MODE_LINEAR_DODGE)),
        ("blend_mode_overlay", constant(BLEND_MODE_OVERLAY)),
        ("blend_mode_soft_light", constant(BLEND_MODE_SOFT_LIGHT)),
        ("blend_mode_hard_light", constant(BLEND_MODE_HARD_LIGHT)),
        ("blend_mode_vivid_light", constant(BLEND_MODE_VIVID_LIGHT)),
        ("blend_mode_linear_light", constant(BLEND_MODE_LINEAR_LIGHT)),
        ("blend_mode_pin_light", constant(BLEND_MODE_PIN_LIGHT)),
        ("blend_mode_hard_mix", constant(BLEND_MODE_HARD_MIX)),
        ("blend_mode_difference", constant(BLEND_MODE_DIFFERENCE)),
        ("blend_mode_exclusion", constant(BLEND_MODE_EXCLUSION)),
        ("blend_mode_hue", constant(BLEND_MODE_HUE)),
        ("blend_mode_saturation", constant(BLEND_MODE_SATURATION)),
        ("blend_mode_color", constant(BLEND_MODE_COLOR)),
        ("blend_mode_luminosity", constant(BLEND_MODE_LUMINOSITY)),
        ("blend_mode_pass_through", constant(BLEND_MODE_PASS_THROUGH)),
        ("blend_mode_darker_color", constant(BLEND_MODE_DARKER_COLOR)),
        (
            "blend_mode_lighter_color",
            constant(BLEND_MODE_LIGHTER_COLOR),
        ),
        ("blend_mode_subtract", constant(BLEND_MODE_SUBTRACT)),
        ("blend_mode_divide", constant(BLEND_MODE_DIVIDE)),
        ("layer_type_normal", constant(LAYER_TYPE_NORMAL)),
        ("layer_type_hidden", constant(LAYER_TYPE_HIDDEN)),
        ("layer_type_folder", constant(LAYER_TYPE_FOLDER)),
        ("layer_type_adjust", constant(LAYER_TYPE_ADJUST)),
        ("layer_type_fill", constant(LAYER_TYPE_FILL)),
    ]);
    let class = NativeClass::new(
        "PSD",
        Rc::new(()),
        table,
        Some(Rc::new(|class, _arguments| {
            let instance = NativeInstance::new(class, "PSD", PsdInst::default());
            let receiver: Rc<dyn Dispatch> = instance.clone();
            native_seam::class_named_constructor(class, &receiver, |_arguments| {
                Ok(PsdInst::default())
            })?;
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    );
    class.set_base_constructor(|class, receiver| {
        let instance = NativeInstance::new(class, "PSD", PsdInst::default());
        let native: Rc<dyn NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        class.install_named_constructor(receiver, |_arguments, instance| {
            let cell = instance
                .payload()
                .downcast_ref::<std::cell::RefCell<PsdInst>>()
                .ok_or(ObjectError::InvalidObject)?;
            *cell.borrow_mut() = PsdInst::default();
            Ok(Variant::Void)
        })?;
        Ok(Some(instance))
    });
    class
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

/// Register the `PSD` native class on the VM.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let engine = unsafe { ctx.engine() }.raw() as *mut c_void;
    ctx.register_rust_class(psd_class(engine))
}

#[cfg(test)]
mod tests {
    use super::{SceneBlend, psd_blend_to_scene, tvp_layer_type};
    use psd::parse::BlendMode;

    /// `convBlendMode` maps each PSD blend onto its `tTVPLayerType`, and a mode
    /// the plugin does not support reports `ltPsNormal`
    /// (`reference/cpp/plugins/psdfile/psdclass.cpp:14-48`).
    #[test]
    fn blend_modes_map_onto_their_layer_type() {
        assert_eq!(tvp_layer_type(BlendMode::Normal), 13);
        assert_eq!(tvp_layer_type(BlendMode::Multiply), 16);
        assert_eq!(tvp_layer_type(BlendMode::LinearDodge), 14);
        assert_eq!(tvp_layer_type(BlendMode::Difference), 26);
        assert_eq!(tvp_layer_type(BlendMode::Exclusion), 28);
        assert_eq!(tvp_layer_type(BlendMode::Invalid), 13);
    }

    /// The blend a decoded layer is placed with is the blend mode's layer type,
    /// read through the render pipeline's blend vocabulary
    /// (`reference/cpp/plugins/psdfile/psdclass.cpp:14-48`).
    #[test]
    fn blend_modes_reach_the_scene_as_their_layer_type() {
        assert_eq!(psd_blend_to_scene(BlendMode::Normal), SceneBlend::PsNormal);
        assert_eq!(
            psd_blend_to_scene(BlendMode::Multiply),
            SceneBlend::PsMultiplicative
        );
        assert_eq!(
            psd_blend_to_scene(BlendMode::Overlay),
            SceneBlend::DestinationDependent(api::blend::DstBlend::Overlay)
        );
    }
}
