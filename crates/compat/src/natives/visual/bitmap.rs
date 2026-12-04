//! The visual `Bitmap` native class.
#![allow(unsafe_code)]

use std::any::Any;
use std::cell::RefCell;
use std::ffi::c_void;
use std::ops::Range;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::engine_api::{
    BitmapState, DecodePass, DecodedImageKey, DecodedImageMode, PendingImage, Scene, Storage,
    StorageEntry, StorageReadError,
};
use api::geometry::PixelRegion;
use api::media::{DecodedImage, ImageInfo};
use tjs::native_seam::{self, DropHook, MemberFn, NativeClass, NativeInstance, NativeObject};
use tjs::vm::runtime::bridge::CHandle;
use tjs::vm::runtime::object::{Dispatch, MemberFlags, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{DetachedValue, Tjs2Engine, TjsValue};

use super::common::{
    actual_color_bytes, decode_pool_mut, register_seam_class, rgba_to_pixel_word, scene_mut,
    scene_ref,
};
use crate::collections::Map;
use crate::native_util::services;
use crate::natives::construct;
use crate::natives::storages::extract_storage_ext;
use crate::natives::system::{EngineBinding, resolve, tjs_string_to_integer};
use crate::resource::{ResourceResolver, await_pending_write, resource_state};
use crate::storage::strip_file_media;
use crate::{CompatCtx, CompatError, CompatServices};

/// `Bitmap` payload: the scene bitmap id plus the async-load flag.
#[derive(Default)]
struct BitmapInst {
    id: Option<u32>,
    loading: bool,
}

/// The scene id a `Bitmap` payload carries — the reader behind the VM's
/// native-instance lookup (`native_instance_payload("Bitmap")`), replacing
/// the removed `id`/`nativeId` script members for engine call sites.
pub(super) fn bitmap_payload_id(payload: *mut c_void) -> Option<u32> {
    // SAFETY: `native_instance_payload("Bitmap")` only hands out Bitmap payloads.
    unsafe { &*(payload as *const BitmapInst) }.id
}

/// The scene id in the payload of a `Bitmap` instance held by the runtime.
pub(super) fn bitmap_seam_payload_id(payload: &dyn Any) -> Option<u32> {
    payload.downcast_ref::<RefCell<BitmapInst>>()?.borrow().id
}

/// The image extensions a request that carries none is probed with.
///
/// The one list every L3 image path probes with: the `Bitmap` path, the
/// `Layer` path and the layerEx image path. The graphic loader registers one
/// handler per extension and suggests the first one whose file exists, so the
/// list is the handler table.
const IMAGE_EXTENSION_PROBE: [&str; 21] = [
    ".webp", ".bmp", ".dib", ".jpeg", ".jpg", ".jif", ".png", ".tlg", ".tlg5", ".tlg6", ".gif",
    ".tif", ".tiff", ".tga", ".dds", ".pnm", ".ico", ".qoi", ".hdr", ".exr", ".ff",
];

/// The storage names an image request is looked up under, in order.
///
/// A request that carries an extension is looked up under that name and under
/// no other: the extension names the file, so no extension is suggested for
/// it. A request that carries none is looked up as given first and then with
/// each registered extension appended, and the first candidate that resolves
/// wins.
///
/// The one rule every L3 image path resolves through: the `Bitmap` path, the
/// `Layer` path and the layerEx image path.
pub(crate) fn image_candidates(requested: &str) -> Vec<String> {
    let lookup = strip_file_media(requested);
    if extract_storage_ext(lookup).is_some() {
        return vec![lookup.to_string()];
    }
    let mut candidates = Vec::with_capacity(IMAGE_EXTENSION_PROBE.len() + 1);
    candidates.push(lookup.to_string());
    candidates.extend(
        IMAGE_EXTENSION_PROBE
            .iter()
            .map(|extension| format!("{lookup}{extension}")),
    );
    candidates
}

/// The name a resolved image is decoded under.
///
/// A name that resolves as given keeps the spelling the script gave it; a
/// name that resolves through an extension carries the extension, so the
/// decoder picks its format from it.
pub(crate) fn resolved_image_name(requested: &str, candidate: &str) -> String {
    if candidate == strip_file_media(requested) {
        requested.to_string()
    } else {
        candidate.to_string()
    }
}

/// Why an image could not be loaded.
///
/// A storage failure keeps the storage's own message, so it must not be
/// reworded by the caller: the words the storage raised are the words the
/// script sees.
#[derive(Debug, Clone)]
pub(crate) enum ImageLoadError {
    /// The storage could not deliver the bytes.
    Storage(StorageReadError),
    /// The image could not be decoded or installed.
    Message(String),
}

impl ImageLoadError {
    /// The message the script sees.
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Storage(error) => error.to_string(),
            Self::Message(message) => message.clone(),
        }
    }

    /// The message the script sees, with `prefix` in front of a failure that
    /// is not the storage's own.
    pub(crate) fn message_with(&self, prefix: &str) -> String {
        match self {
            Self::Storage(error) => error.to_string(),
            Self::Message(message) => format!("{prefix}{message}"),
        }
    }
}

impl std::fmt::Display for ImageLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl From<StorageReadError> for ImageLoadError {
    fn from(error: StorageReadError) -> Self {
        Self::Storage(error)
    }
}

impl From<String> for ImageLoadError {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

/// Read `name` through the attached L2 [`Storage`], resolving it to the
/// storage names an image request is looked up under.
///
/// A request that carries an extension is read under that name alone; a
/// request that carries none is read as given first and then under each
/// registered extension.
pub(crate) fn read_image_from_storage(
    ctx: &CompatCtx,
    storage: &Storage,
    name: &str,
) -> Result<(String, Vec<u8>), ImageLoadError> {
    let resolved = resolve_image(ctx, storage, name)?;
    let resolved_name = resolved.name().to_string();
    let bytes = resolved.bytes(storage)?;
    Ok((resolved_name, bytes))
}

/// A resolved image: the name it resolved under and the entry that holds it.
///
/// The entry of the default media is a **scheduled read**: the bytes are
/// produced by the storage's read pool, off the thread that resolved the
/// name, and the caller waits for them when it needs them. The entry of a
/// storage media is read by its provider, on the thread that asks for the
/// bytes: a provider owns state that belongs to that thread — the `var://`
/// media walks the script object graph, and that walk may not run on a
/// worker.
pub(crate) enum ResolvedImage {
    /// A file of the default media; its read is scheduled.
    File {
        /// The name the image resolved under.
        name: String,
        /// The entry the image resolved to.
        entry: StorageEntry,
    },
    /// An entry a storage media serves; the provider answered with the bytes.
    Media {
        /// The name the image resolved under.
        name: String,
        /// The bytes the provider answered with.
        bytes: Vec<u8>,
    },
}

impl ResolvedImage {
    /// The name the image resolved under.
    ///
    /// A name that resolves as given keeps the spelling the script gave it;
    /// a name that resolves through an extension carries the extension, so
    /// the decoder picks its format from it.
    pub(crate) fn name(&self) -> &str {
        match self {
            Self::File { name, .. } | Self::Media { name, .. } => name,
        }
    }

    /// The bytes of the entry, waiting for the scheduled read.
    ///
    /// # Errors
    ///
    /// The storage's own error: a read that failed, or one that was
    /// cancelled before it produced a result.
    pub(crate) fn bytes(self, storage: &Storage) -> Result<Vec<u8>, ImageLoadError> {
        match self {
            Self::File { entry, .. } => storage.read_entry(&entry).map_err(ImageLoadError::Storage),
            Self::Media { bytes, .. } => Ok(bytes),
        }
    }
}

/// Resolves an image name into the entry that holds it.
///
/// The candidates are the storage names an image request is looked up under:
/// a request that carries an extension is resolved under that name alone, and
/// a request that carries none is resolved as given first and then under each
/// registered extension.
///
/// A candidate is **resolved**, never read: the default media's entry is
/// looked up and its read is scheduled, and a media's entry is read by its
/// provider. A candidate that does not resolve costs a lookup and no read at
/// all.
pub(crate) fn resolve_image(
    ctx: &CompatCtx,
    storage: &Storage,
    name: &str,
) -> Result<ResolvedImage, ImageLoadError> {
    // The names whose write is still in flight. The reader waits for the
    // write of the name it resolves, and the file that write produced is in
    // the directory the storage has listed.
    let written = resource_state(ctx).pending_save_names();
    for candidate in image_candidates(name) {
        // A write of this name may still be in flight: the reader waits for
        // it, so the file is in place when the name is resolved.
        let awaited = written.contains(&candidate);
        await_pending_write(ctx, &candidate).map_err(ImageLoadError::Message)?;
        if awaited {
            // The write landed: the file is in the directory now, so the
            // storage's listing of that directory no longer describes it.
            storage.invalidate_disk_listings();
        }
        match storage.resolve_entry(&candidate)? {
            Some(StorageEntry::File {
                name: entry_name,
                pending,
            }) => {
                return Ok(ResolvedImage::File {
                    name: resolved_image_name(name, &candidate),
                    entry: StorageEntry::File {
                        name: entry_name,
                        pending,
                    },
                });
            }
            Some(StorageEntry::Media { provider, path }) => {
                // A media's entry is read by its provider, here: the
                // provider owns state that belongs to this thread, and the
                // `var://` media's script-graph walk may not run on a
                // worker.
                let media = StorageEntry::Media { provider, path };
                match storage.read_entry(&media) {
                    Ok(bytes) => {
                        return Ok(ResolvedImage::Media {
                            name: resolved_image_name(name, &candidate),
                            bytes,
                        });
                    }
                    // The media holds no such entry: the next candidate is
                    // tried.
                    Err(StorageReadError::NotFound(_)) => {}
                    Err(error) => return Err(ImageLoadError::Storage(error)),
                }
            }
            // The storage holds no such entry: the next candidate is tried.
            None => {}
        }
    }
    Err(ImageLoadError::Storage(StorageReadError::NotFound(
        name.to_string(),
    )))
}

/// The province image's name for a graphic: `_p` before the extension.
///
/// `foo.png` → `foo_p.png`, `foo` → `foo_p`, `dir/foo.png` → `dir/foo_p.png`.
/// The media prefix is part of the path and is kept.
fn province_image_name(name: &str) -> String {
    // The extension starts after the last path separator: the media prefix
    // (`file://.`) carries a dot of its own.
    let path = name.rfind('/').map_or(0, |at| at + 1);
    match name[path..].rfind('.') {
        Some(at) => {
            let at = path + at;
            format!("{}_p{}", &name[..at], &name[at..])
        }
        None => format!("{name}_p"),
    }
}

/// The province image's storage name for a graphic, when the storage holds
/// it.
///
/// The name carries `_p` before the extension and is resolved as an image
/// name is: it carries an extension of its own, so it is looked up under that
/// name alone. A storage without that image has no province image.
pub(crate) fn resolve_province_image(
    ctx: &CompatCtx,
    storage: &Storage,
    name: &str,
) -> Result<Option<String>, ImageLoadError> {
    let province_name = province_image_name(name);
    match resolve_image(ctx, storage, &province_name) {
        Ok(resolved) => Ok(Some(resolved.name().to_string())),
        // The storage holds no province image for this graphic.
        Err(ImageLoadError::Storage(StorageReadError::NotFound(_))) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Decode image bytes through the installed host decoder.
pub(crate) fn decode_image(
    services: &CompatServices,
    name: &str,
    bytes: &[u8],
) -> Result<DecodedImage, String> {
    services
        .state::<ResourceResolver>()
        .decode(bytes, Some(name))
}

/// The host decoder that reads an image's 8-bit index plane.
///
/// The plane is the image's own 8-bit sample — the palette index of a
/// palettized image, the gray level of a grayscale one — and it travels as a
/// gray image: every pixel's red, green and blue channels carry the plane
/// value.
pub(crate) type IndexPlaneDecodeFn = dyn Fn(&[u8], Option<&str>) -> Result<DecodedImage, String>;

/// The installed index-plane decoder.
#[derive(Default)]
pub(crate) struct IndexPlaneDecoder {
    /// The decoder, absent until the host installs one.
    decoder: Option<Rc<IndexPlaneDecodeFn>>,
}

/// Install the index-plane decoder the province load composes.
pub(crate) fn set_index_plane_decoder(
    services: &CompatServices,
    decoder: impl Fn(&[u8], Option<&str>) -> Result<DecodedImage, String> + 'static,
) {
    services.state::<IndexPlaneDecoder>().decoder = Some(Rc::new(decoder));
}

/// The installed index-plane decoder, if the host installed one.
///
/// A host that installed no decoder gets a typed error instead of a colour
/// image: the plane is not the image's colour.
fn installed_index_plane_decoder(
    services: &CompatServices,
) -> Result<Rc<IndexPlaneDecodeFn>, String> {
    let decoder = {
        let state = services.state::<IndexPlaneDecoder>();
        state.decoder.clone()
    };
    decoder.ok_or_else(|| "no index-plane decoder is installed".to_string())
}

/// Probe image bytes through the installed host prober.
fn probe_image(services: &CompatServices, name: &str, bytes: &[u8]) -> Result<ImageInfo, String> {
    services
        .state::<ResourceResolver>()
        .probe(bytes, Some(name))
}

/// `TVP_clNone`: no color key.
pub(crate) const COLOR_KEY_NONE: u32 = 0x1fff_ffff;
/// `TVP_clAdapt`: the most frequent color on the first scanline.
const COLOR_KEY_ADAPT: u32 = 0x01ff_ffff;

/// Apply the reference color-key transparency to a decoded RGBA8 image
/// (`TVPMakeAlphaFromKey`): matching pixels become transparent, all others
/// opaque.
pub(crate) fn apply_color_key(rgba: &mut [u8], width: u32, keyidx: u32) {
    if keyidx == COLOR_KEY_NONE {
        return;
    }
    if keyidx == COLOR_KEY_ADAPT {
        make_alpha_from_key(rgba, adaptive_color_key(rgba, width));
        return;
    }
    if keyidx & 0xff00_0000 == 0 {
        make_alpha_from_key(rgba, keyidx & 0x00ff_ffff);
    }
}

/// The most frequent RGB value on the first scanline.
fn adaptive_color_key(rgba: &[u8], width: u32) -> u32 {
    let mut counts: Map<u32, u32> = Map::default();
    let mut best = 0u32;
    let mut best_count = 0u32;
    for pixel in rgba.as_chunks::<4>().0.iter().take(width as usize) {
        let rgb = (u32::from(pixel[0]) << 16) | (u32::from(pixel[1]) << 8) | u32::from(pixel[2]);
        let count = counts.entry(rgb).or_insert(0);
        *count += 1;
        if *count > best_count {
            best_count = *count;
            best = rgb;
        }
    }
    best
}

/// Make `key`-colored pixels transparent and everything else opaque.
fn make_alpha_from_key(rgba: &mut [u8], key: u32) {
    for pixel in rgba.as_chunks_mut::<4>().0.iter_mut() {
        let rgb = (u32::from(pixel[0]) << 16) | (u32::from(pixel[1]) << 8) | u32::from(pixel[2]);
        pixel[3] = if rgb == key { 0 } else { 255 };
    }
}

/// The pass a decode worker runs for a colour-keyed load, when the load has
/// one: the key transformation over the decoded pixels.
///
/// The pass owns no frame-thread state, so it runs on the pool's worker with
/// the decode it belongs to; the load installs the keyed pixels the worker
/// produced.
fn color_key_pass(colorkey: u32) -> Option<Arc<DecodePass>> {
    if colorkey == COLOR_KEY_NONE {
        return None;
    }
    Some(Arc::new(move |image: DecodedImage| {
        if !image.is_consistent() {
            return Err("the decoded image is malformed".to_string());
        }
        let (width, height) = (image.width, image.height);
        let mut rgba = image.rgba;
        apply_color_key(&mut rgba, width, colorkey);
        Ok(DecodedImage::new(width, height, rgba))
    }))
}

/// The metainfo dictionary returned by `Bitmap.load`/`Bitmap.loadAsync` (the
/// game-visible `width`/`height`/`bpp` subset of the reference meta tags).
fn metainfo_object(
    host: &Tjs2Engine,
    width: u32,
    height: u32,
    bpp: u32,
) -> Result<DetachedValue, String> {
    let metainfo = construct::dictionary(host)?;
    host.set_member(
        metainfo.raw_id(),
        "width",
        &TjsValue::Integer(i64::from(width)),
    )?;
    host.set_member(
        metainfo.raw_id(),
        "height",
        &TjsValue::Integer(i64::from(height)),
    )?;
    host.set_member(metainfo.raw_id(), "bpp", &TjsValue::Integer(i64::from(bpp)))?;
    Ok(metainfo)
}

/// One save option: the entry a save format offers.
///
/// The entry carries the option's `type`, the values it offers (`items`), the
/// bounds of a ranged option (`min`/`max`), its `desc` and its `default`.
struct SaveOption<'a> {
    /// The option's kind (`select`, `range`, `boolean`, `integer`, ...).
    kind: &'a str,
    /// The offered values, for a kind that offers a list.
    items: Option<&'a [&'a str]>,
    /// The bounds, for a kind that has them.
    bounds: Option<(i64, i64)>,
    /// The option's description.
    description: &'a str,
    /// The option's default value.
    default: TjsValue,
}

/// Build one save option's dictionary.
///
/// # Errors
///
/// Returns the VM's error when the dictionary cannot be created, and the
/// write's error when a member cannot be stored.
fn save_option_entry(host: &Tjs2Engine, option: &SaveOption<'_>) -> Result<DetachedValue, String> {
    let entry = construct::dictionary(host)?;
    host.set_member(
        entry.raw_id(),
        "type",
        &TjsValue::String(option.kind.to_string()),
    )?;
    if let Some(items) = option.items {
        let array = construct::array(host)?;
        for (index, item) in items.iter().enumerate() {
            host.set_member(
                array.raw_id(),
                &index.to_string(),
                &TjsValue::String((*item).to_string()),
            )?;
        }
        let id = array.raw_id().as_ptr() as usize as u64;
        host.set_member(entry.raw_id(), "items", &TjsValue::Retained(id))?;
        drop(array);
    }
    if let Some((min, max)) = option.bounds {
        host.set_member(entry.raw_id(), "min", &TjsValue::Integer(min))?;
        host.set_member(entry.raw_id(), "max", &TjsValue::Integer(max))?;
    }
    host.set_member(
        entry.raw_id(),
        "desc",
        &TjsValue::String(option.description.to_string()),
    )?;
    host.set_member(entry.raw_id(), "default", &option.default)?;
    Ok(entry)
}

/// Install `option` as the named entry of the save-option dictionary.
///
/// # Errors
///
/// Returns the write's error when the entry cannot be stored.
fn install_save_option(
    host: &Tjs2Engine,
    options: &DetachedValue,
    name: &str,
    option: DetachedValue,
) -> Result<(), String> {
    let id = option.raw_id().as_ptr() as usize as u64;
    host.set_member(options.raw_id(), name, &TjsValue::Retained(id))?;
    drop(option);
    Ok(())
}

/// The save options of the BMP writer: the `bpp` entry offers the three
/// depths.
///
/// # Errors
///
/// Returns the VM's error when a dictionary cannot be created, and the
/// write's error when a member cannot be stored.
fn save_option_bmp(host: &Tjs2Engine) -> Result<DetachedValue, String> {
    let bpp = save_option_entry(
        host,
        &SaveOption {
            kind: "select",
            items: Some(&["32", "24", "8"]),
            bounds: None,
            description: "bpp",
            default: TjsValue::Integer(0),
        },
    )?;
    let options = construct::dictionary(host)?;
    install_save_option(host, &options, "bpp", bpp)?;
    Ok(options)
}

/// The save options of the JPEG writer: the quality, the subsampling, the DCT
/// method and the progressive flag.
///
/// # Errors
///
/// Returns the VM's error when a dictionary cannot be created, and the
/// write's error when a member cannot be stored.
fn save_option_jpeg(host: &Tjs2Engine) -> Result<DetachedValue, String> {
    let quality = save_option_entry(
        host,
        &SaveOption {
            kind: "range",
            items: None,
            bounds: Some((1, 100)),
            description: "100 is high quality, 1 is low quality",
            default: TjsValue::Integer(90),
        },
    )?;
    let subsampling = save_option_entry(
        host,
        &SaveOption {
            kind: "select",
            items: Some(&["4:2:0", "4:2:2", "4:4:4"]),
            bounds: None,
            description: "subsampling",
            default: TjsValue::Integer(0),
        },
    )?;
    let dct = save_option_entry(
        host,
        &SaveOption {
            kind: "select",
            items: Some(&["islow", "ifast", "float"]),
            bounds: None,
            description: "DCT method",
            default: TjsValue::Integer(0),
        },
    )?;
    let progressive = save_option_entry(
        host,
        &SaveOption {
            kind: "boolean",
            items: None,
            bounds: None,
            description: "progressive",
            default: TjsValue::Integer(1),
        },
    )?;
    let options = construct::dictionary(host)?;
    install_save_option(host, &options, "quality", quality)?;
    install_save_option(host, &options, "subsampling", subsampling)?;
    install_save_option(host, &options, "dct", dct)?;
    install_save_option(host, &options, "progressive", progressive)?;
    Ok(options)
}

/// The save options of the TLG writer: the blending mode and the two offsets.
///
/// # Errors
///
/// Returns the VM's error when a dictionary cannot be created, and the
/// write's error when a member cannot be stored.
fn save_option_tlg(host: &Tjs2Engine) -> Result<DetachedValue, String> {
    let mode = save_option_entry(
        host,
        &SaveOption {
            kind: "select text",
            items: Some(&[
                "opaque",
                "alpha",
                "add",
                "sub",
                "mul",
                "dodge",
                "darken",
                "lighten",
                "screen",
                "addalpha",
                "psnormal",
                "psadd",
                "pssub",
                "psmul",
                "psscreen",
                "psoverlay",
                "pshlight",
                "psslight",
                "psdodge",
                "psdodge5",
                "psburn",
                "pslighten",
                "psdarken",
                "psdiff",
                "psdiff5",
                "psexcl",
            ]),
            bounds: None,
            description: "blending mode",
            default: TjsValue::String("alpha".to_string()),
        },
    )?;
    let offset_x = save_option_entry(
        host,
        &SaveOption {
            kind: "integer",
            items: None,
            bounds: None,
            description: "offset x",
            default: TjsValue::Integer(0),
        },
    )?;
    let offset_y = save_option_entry(
        host,
        &SaveOption {
            kind: "integer",
            items: None,
            bounds: None,
            description: "offset y",
            default: TjsValue::Integer(0),
        },
    )?;
    let offset_unit = save_option_entry(
        host,
        &SaveOption {
            kind: "select text",
            items: Some(&["pixel"]),
            bounds: None,
            description: "offset unit",
            default: TjsValue::String("pixel".to_string()),
        },
    )?;
    let options = construct::dictionary(host)?;
    install_save_option(host, &options, "mode", mode)?;
    install_save_option(host, &options, "offs_x", offset_x)?;
    install_save_option(host, &options, "offs_y", offset_y)?;
    install_save_option(host, &options, "offs_unit", offset_unit)?;
    Ok(options)
}

/// The save-option dictionary for `type`, or `None` when no
/// handler accepts it (the reference `TVPGetSaveOption` then yields `void`).
fn save_option_object(host: &Tjs2Engine, type_name: &str) -> Option<Result<DetachedValue, String>> {
    let lower = type_name.to_ascii_lowercase();
    if lower.starts_with("bmp") || lower == ".bmp" || lower == ".dib" {
        Some(save_option_bmp(host))
    } else if lower.starts_with("png") || lower == ".png" {
        Some(construct::dictionary(host))
    } else if lower.starts_with("jpg") || lower == ".jpg" || lower == ".jpeg" || lower == ".jif" {
        Some(save_option_jpeg(host))
    } else if lower.starts_with("tlg") || lower == ".tlg" || lower == ".tlg5" || lower == ".tlg6" {
        Some(save_option_tlg(host))
    } else {
        None
    }
}

/// Read `name` through the attached storage and decode it. This is the
/// uncached decode body the scene's decoded-image cache wraps.
///
/// The `mode` picks the decode: a full-colour load reads the image's pixels
/// and applies the color key, a province load reads the image's 8-bit index
/// plane — the palette index of a palettized image, not the colour the
/// palette maps it to. The plane travels as a gray image, so its red channel
/// is the plane value.
pub(crate) fn decode_storage_image_uncached(
    ctx: &CompatCtx,
    name: &str,
    colorkey: u32,
    mode: DecodedImageMode,
) -> Result<DecodedImage, ImageLoadError> {
    // SAFETY: `ctx` is only created for a bound, live engine, so its service pointer is valid for `decode_storage_image_uncached`.
    let services = unsafe { ctx.services() };
    let storage = services
        .storage()
        .ok_or_else(|| "no storage attached".to_string())?;
    let started = Instant::now();
    // SAFETY: `attach_storage` guarantees the pointer stays valid.
    let (resolved, bytes) = read_image_from_storage(ctx, unsafe { &*storage }, name)?;
    let read_ms = started.elapsed().as_secs_f64() * 1000.0;
    let decode_started = Instant::now();
    let image = match mode {
        DecodedImageMode::Full => {
            let image = decode_image(services, &resolved, &bytes)?;
            if !image.is_consistent() {
                return Err(ImageLoadError::Message(
                    "the decoded image is malformed".to_string(),
                ));
            }
            let (width, height) = (image.width, image.height);
            let mut rgba = image.rgba;
            apply_color_key(&mut rgba, width, colorkey);
            DecodedImage::new(width, height, rgba)
        }
        DecodedImageMode::Province => {
            // The province plane is the image's own 8-bit sample; the color
            // key does not apply to it.
            let decoder = installed_index_plane_decoder(services)?;
            let image = decoder(&bytes, Some(resolved.as_str()))?;
            if !image.is_consistent() {
                return Err(ImageLoadError::Message(
                    "the decoded image is malformed".to_string(),
                ));
            }
            image
        }
    };
    report_slow_sync_load(
        services,
        name,
        started.elapsed(),
        read_ms,
        decode_started.elapsed().as_secs_f64() * 1000.0,
    );
    Ok(image)
}

/// Load `name` through the scene's decoded-image cache (the reference
/// `TVPLoadGraphic` cache path,
/// `reference/cpp/core/visual/GraphicsLoaderIntf.cpp:1878-1960`). The cache is
/// keyed by the requested name, color key, mode and desired size; the decode
/// body runs only on a miss, or while the cache is disabled.
pub(crate) fn load_cached_storage_image(
    ctx: &CompatCtx,
    name: &str,
    colorkey: u32,
    mode: DecodedImageMode,
) -> Result<DecodedImage, ImageLoadError> {
    let key = DecodedImageKey::new(name, colorkey, mode, 0, 0);
    let scene = scene_mut(ctx)?;
    scene.cached_decoded_image(key, || {
        decode_storage_image_uncached(ctx, name, colorkey, mode)
    })
}

/// Decode the storage image `name` into RGBA8, applying the color key, through
/// the cache.
fn decode_storage_image(
    ctx: &CompatCtx,
    name: &str,
    colorkey: u32,
) -> Result<DecodedImage, ImageLoadError> {
    load_cached_storage_image(ctx, name, colorkey, DecodedImageMode::Full)
}

/// Load `name` into bitmap `id`, allocating the scene bitmap when the payload
/// is still the reference's empty initial bitmap. Returns `(id, width,
/// height)`. Shared by the constructor, `load` and `loadAsync`.
///
/// `defer` asks for the decode to run on the pool: the call returns with the
/// image's size known and its pixels still decoding, and every read of those
/// pixels waits for the decode. `loadAsync` does not defer: it reports the
/// load's result to the script, so the decode must have run.
fn load_into_bitmap(
    ctx: &CompatCtx,
    id: Option<u32>,
    name: &str,
    colorkey: u32,
    defer: bool,
) -> Result<(u32, u32, u32), ImageLoadError> {
    // The decoded-image cache comes first: a hit is installed synchronously,
    // exactly as a cached graphic is installed.
    let key = DecodedImageKey::new(name, colorkey, DecodedImageMode::Full, 0, 0);
    let cached = {
        let scene = scene_mut(ctx)?;
        scene.lookup_decoded_image(&key)
    };
    if let Some(image) = cached {
        return install_decoded_image(ctx, id, image);
    }
    if defer
        && let Some((width, height, pending)) =
            start_pending_decode(ctx, name, colorkey, DecodedImageMode::Full)?
    {
        let id = install_pending_image(ctx, id, width, height, pending)?;
        let scene = scene_mut(ctx)?;
        // The image is the script `Bitmap`'s, so it is released with that
        // object; a layer's own image stays layer-owned.
        scene.set_bitmap_script_owned(id);
        return Ok((id, width, height));
    }
    // The synchronous path: the decode runs here and the cache keeps it.
    let image = decode_storage_image(ctx, name, colorkey)?;
    install_decoded_image(ctx, id, image)
}

/// Installs a decoded image as the image of `id`, or of a new bitmap.
///
/// The failure is the scene's own: no scene attached, or the bitmap that is
/// gone. It is a message, not a storage failure, so the caller keeps its own
/// prefix.
fn install_decoded_image(
    ctx: &CompatCtx,
    id: Option<u32>,
    image: DecodedImage,
) -> Result<(u32, u32, u32), ImageLoadError> {
    let (width, height) = (image.width, image.height);
    let rgba = image.rgba;
    let scene = scene_mut(ctx)?;
    let id = match id {
        Some(id) => {
            scene.replace_bitmap_image(id, width, height, rgba);
            id
        }
        None => scene.add_bitmap(width, height, rgba),
    };
    // The image is the script `Bitmap`'s, so it is released with that
    // object; a layer's own image stays layer-owned.
    scene.set_bitmap_script_owned(id);
    Ok((id, width, height))
}

/// A load that took longer than this many milliseconds is reported in the
/// log.
///
/// The threshold is a few tens of milliseconds: a faster load is a normal
/// one, and only the slow ones are reported.
const SLOW_LOAD_MS: f64 = 50.0;

/// The minimum interval between two reports of a slow load.
///
/// A load that runs in every frame would report in every frame; the
/// interval keeps the log readable while the problem stays visible.
const SLOW_REPORT_INTERVAL: Duration = Duration::from_secs(5);

/// The reporter that keeps the slow-load report bounded.
///
/// The reporter holds the time of its last report, so a load that is slow
/// in every frame is reported once per interval instead of once per frame.
#[derive(Default)]
struct SlowLoadReporter {
    /// The time of the last report.
    last: Option<Instant>,
}

impl SlowLoadReporter {
    /// Whether a report is due: the last one is at least the interval old.
    ///
    /// The check is what keeps the report bounded: a load that is slow in
    /// every frame is reported once per interval instead of once per frame.
    fn is_due(&mut self) -> bool {
        let now = Instant::now();
        let due = self
            .last
            .is_none_or(|last| now.duration_since(last) >= SLOW_REPORT_INTERVAL);
        if due {
            self.last = Some(now);
        }
        due
    }
}

/// Whether a load that took `elapsed` is slow enough to report.
///
/// The threshold is what keeps the report quiet: a faster load is a normal
/// one.
fn is_slow(elapsed: Duration) -> bool {
    elapsed.as_secs_f64() * 1000.0 >= SLOW_LOAD_MS
}

/// The phases of one image load.
///
/// The load is timed as a whole and in its phases: the name resolution (the
/// lookup and the scheduling of the read), the storage read (the bytes the
/// scheduled read produces) and the header probe (the decoder's look at the
/// header, which yields the image's size).
#[derive(Clone, Copy, Default)]
struct LoadPhases {
    /// The time the name resolution took.
    resolve_ms: f64,
    /// The time the storage read took.
    read_ms: f64,
    /// The time the header probe took.
    probe_ms: f64,
}

/// Reports a load that took longer than the threshold.
///
/// The line names the phases, so a reader can see which one cost what. The
/// report is bounded: the reporter keeps the interval between two reports,
/// so a load that is slow in every frame does not report in every frame.
fn report_slow_load(services: &CompatServices, name: &str, elapsed: Duration, phases: LoadPhases) {
    if !is_slow(elapsed) {
        return;
    }
    let mut reporter = services.state::<SlowLoadReporter>();
    if !reporter.is_due() {
        return;
    }
    log::warn!(
        "image: the load of {name:?} took {:.1} ms (resolve={:.1} storage_read={:.1} header_probe={:.1})",
        elapsed.as_secs_f64() * 1000.0,
        phases.resolve_ms,
        phases.read_ms,
        phases.probe_ms,
    );
}

/// Reports a synchronous load that took longer than the threshold.
///
/// The line names the phases: the storage read (the name resolution and the
/// bytes it produced) and the decode, which runs on the calling thread on
/// this path. The report is bounded like the deferred one.
fn report_slow_sync_load(
    services: &CompatServices,
    name: &str,
    elapsed: Duration,
    read_ms: f64,
    decode_ms: f64,
) {
    if !is_slow(elapsed) {
        return;
    }
    let mut reporter = services.state::<SlowLoadReporter>();
    if !reporter.is_due() {
        return;
    }
    log::warn!(
        "image: the synchronous load of {name:?} took {:.1} ms (storage_read={read_ms:.1} decode={decode_ms:.1})",
        elapsed.as_secs_f64() * 1000.0,
    );
}

/// A pending image load: the decode that is already running for the image,
/// or the entry the load reads.
///
/// The load is resolved and submitted in two steps, so a caller that loads a
/// burst of images can resolve them all before it submits any of them: the
/// resolution schedules the reads, and the storage's read pool runs them
/// concurrently.
pub(crate) enum PendingLoad {
    /// A decode that is already running for this image: the load shares it.
    Running(u32, u32, PendingImage),
    /// The entry the load reads and decodes.
    Entry {
        /// The name the script asked for; the cache key is built from it.
        name: String,
        /// The entry the load reads.
        entry: ResolvedImage,
        /// The time the name resolution took: the lookup and the scheduling
        /// of the read.
        resolve: Duration,
    },
}

/// Resolves an image load into the decode that is already running for it, or
/// the entry it reads.
///
/// The resolution is a **lookup**: the name is resolved against the storage
/// namespace and the entry's read is scheduled on the storage's read pool,
/// so the bytes are produced off the thread that resolved the name. The
/// storage namespace is not shared with the workers.
///
/// Returns `None` when the deferred path does not apply: no pool is
/// attached, or the load is a province load. The caller then decodes
/// synchronously.
///
/// # Errors
///
/// Returns the resolution failure. It is raised at the call, the way a load
/// failure is raised there: a name that does not resolve never reaches the
/// pool.
pub(crate) fn resolve_pending_load(
    ctx: &CompatCtx,
    name: &str,
    colorkey: u32,
    mode: DecodedImageMode,
) -> Result<Option<PendingLoad>, ImageLoadError> {
    // The province plane is a separate target whose reads cannot wait for a
    // decode, so only a full-colour image is deferred.
    if mode != DecodedImageMode::Full {
        return Ok(None);
    }
    // Without a pool the load decodes synchronously.
    if decode_pool_mut(ctx).is_none() {
        return Ok(None);
    }
    // The key depends on the load's inputs alone, so it is known before the
    // bytes are read.
    let key = DecodedImageKey::new(name, colorkey, mode, 0, 0);
    // A decode that is already running for the same image is shared: the
    // load reads no bytes, probes no header and submits no second job. Every
    // holder of the shared decode waits for the same pixels.
    let running = {
        let scene = scene_ref(ctx)?;
        scene.pending_decode_for(&key)
    };
    if let Some((width, height, pending)) = running {
        return Ok(Some(PendingLoad::Running(width, height, pending)));
    }
    // The resolution and the extension resolution stay on this thread: the
    // storage namespace is not shared with the workers.
    // SAFETY: `ctx` is only created for a bound, live engine, so its service
    // pointer is valid for `resolve_pending_load`.
    let services = unsafe { ctx.services() };
    let storage = services
        .storage()
        .ok_or_else(|| "no storage attached".to_string())?;
    let started = Instant::now();
    // SAFETY: `attach_storage` guarantees the pointer stays valid.
    let entry = resolve_image(ctx, unsafe { &*storage }, name)?;
    Ok(Some(PendingLoad::Entry {
        name: name.to_string(),
        entry,
        resolve: started.elapsed(),
    }))
}

/// Submits the decode of a resolved load, probing its header first.
///
/// The probe runs on the calling thread: the load's size is known before the
/// call returns, and the probe's failure is raised at the call, the way a
/// load failure is raised there.
///
/// The load is timed as a whole and in its phases, and a load that took
/// longer than the threshold is reported with the phase times.
///
/// Returns the probed size and the future the result lands in, or `None` when
/// the deferred path does not apply: the pool refused the job. The caller
/// then decodes synchronously. A colour key does not keep the load
/// synchronous: the key is a pass over the decoded pixels, and the pool runs
/// it on the worker.
///
/// # Errors
///
/// Returns the read or the probe failure. Both are raised at the call, the
/// way a load failure is raised there: a name that does not resolve and an
/// image the codec does not recognise never reach the pool.
pub(crate) fn submit_pending_load(
    ctx: &CompatCtx,
    load: PendingLoad,
    colorkey: u32,
    mode: DecodedImageMode,
) -> Result<Option<(u32, u32, PendingImage)>, ImageLoadError> {
    let started = Instant::now();
    let (name, entry, resolve) = match load {
        // A decode that is already running for this image: the load shares
        // it.
        PendingLoad::Running(width, height, pending) => {
            return Ok(Some((width, height, pending)));
        }
        PendingLoad::Entry {
            name,
            entry,
            resolve,
        } => (name, entry, resolve),
    };
    let mut phases = LoadPhases {
        resolve_ms: resolve.as_secs_f64() * 1000.0,
        ..LoadPhases::default()
    };
    let result = submit_resolved_load(ctx, &name, entry, colorkey, mode, &mut phases);
    // SAFETY: `ctx` is only created for a bound, live engine, so its service
    // pointer is valid for `submit_pending_load`.
    let services = unsafe { ctx.services() };
    report_slow_load(services, &name, resolve + started.elapsed(), phases);
    result
}

/// Submits the decode of a resolved load, probing its header first.
///
/// The probe runs on the calling thread: the load's size is known before the
/// call returns, and the probe's failure is raised at the call, the way a
/// load failure is raised there.
///
/// The phases the load went through are recorded in `phases`: the storage
/// read and the header probe.
///
/// Returns the probed size and the future the result lands in, or `None` when
/// the deferred path does not apply: the pool refused the job. The caller
/// then decodes synchronously. A colour key does not keep the load
/// synchronous: the key is a pass over the decoded pixels, and the pool runs
/// it on the worker.
///
/// # Errors
///
/// Returns the read or the probe failure. Both are raised at the call, the
/// way a load failure is raised there: a name that does not resolve and an
/// image the codec does not recognise never reach the pool.
fn submit_resolved_load(
    ctx: &CompatCtx,
    name: &str,
    entry: ResolvedImage,
    colorkey: u32,
    mode: DecodedImageMode,
    phases: &mut LoadPhases,
) -> Result<Option<(u32, u32, PendingImage)>, ImageLoadError> {
    // SAFETY: `ctx` is only created for a bound, live engine, so its service
    // pointer is valid for `submit_resolved_load`.
    let services = unsafe { ctx.services() };
    let Some(pool) = decode_pool_mut(ctx) else {
        return Ok(None);
    };
    let key = DecodedImageKey::new(name, colorkey, mode, 0, 0);
    // The name the image resolved under: the decoder picks its format from
    // it.
    let resolved_name = entry.name().to_string();
    // The bytes the scheduled read produced.
    let Some(storage_ptr) = services.storage() else {
        return Err(ImageLoadError::Message("no storage attached".to_string()));
    };
    // SAFETY: `attach_storage` guarantees the pointer stays valid.
    let storage = unsafe { &*storage_ptr };
    let read_started = Instant::now();
    let bytes = entry.bytes(storage)?;
    phases.read_ms = read_started.elapsed().as_secs_f64() * 1000.0;
    // The header probe gives the dimensions the image is sized from, and it
    // rejects an image the load would have rejected at the call.
    let probe_started = Instant::now();
    let info = probe_image(services, &resolved_name, &bytes)?;
    phases.probe_ms = probe_started.elapsed().as_secs_f64() * 1000.0;
    let Some(expected) = decoded_size_bytes(info.width, info.height) else {
        return Ok(None);
    };
    let bytes: Arc<[u8]> = Arc::from(bytes);
    let hint = Some(resolved_name);
    // A colour key is a pass over the decoded pixels: the worker applies it,
    // so the frame thread never sees the unkeyed image and never runs the
    // pass.
    let pass = color_key_pass(colorkey);
    match pool.submit_cached(key, bytes, hint, expected, pass) {
        Ok((_id, pending)) => Ok(Some((info.width, info.height, pending))),
        Err(error) => {
            // The pool refused the job: the load decodes synchronously, and
            // the refusal is reported rather than swallowed. The error names
            // the limit the pool refused the job against.
            log::warn!(
                "image: the decode pool refused {name:?} ({error}); the load decodes synchronously on the calling thread"
            );
            Ok(None)
        }
    }
}

/// Starts a pending decode for `name`, when the pool can take it.
///
/// Returns the probed size and the future the result lands in, or `None` when
/// the deferred path does not apply: no pool is attached, the load is a
/// province load, or the pool refused the job. The caller then decodes
/// synchronously. A colour key does not keep the load synchronous: the key is
/// a pass over the decoded pixels, and the pool runs it on the worker.
///
/// A decode that is already running for the same image is shared: the load
/// takes the future of that decode instead of reading the bytes, probing the
/// header and submitting a second job. Every holder of the shared future
/// waits for the same pixels.
///
/// # Errors
///
/// Returns the read or the probe failure. Both are raised at the call, the
/// way a load failure is raised there: a name that does not resolve and an
/// image the codec does not recognise never reach the pool.
pub(crate) fn start_pending_decode(
    ctx: &CompatCtx,
    name: &str,
    colorkey: u32,
    mode: DecodedImageMode,
) -> Result<Option<(u32, u32, PendingImage)>, ImageLoadError> {
    let Some(load) = resolve_pending_load(ctx, name, colorkey, mode)? else {
        return Ok(None);
    };
    submit_pending_load(ctx, load, colorkey, mode)
}

/// Installs a pending decode as the image of `id`, or of a new bitmap.
///
/// The bitmap carries the probed size and no pixels: the decode result lands
/// in it when the scene resolves it. Returns the bitmap id.
pub(crate) fn install_pending_image(
    ctx: &CompatCtx,
    id: Option<u32>,
    width: u32,
    height: u32,
    pending: PendingImage,
) -> Result<u32, String> {
    let scene = scene_mut(ctx)?;
    let id = match id {
        Some(id) => {
            if !scene.set_pending_image(id, width, height, pending) {
                return Err("the bitmap is gone".to_string());
            }
            id
        }
        None => scene
            .add_pending_bitmap(width, height, pending)
            .map_err(|error| error.to_string())?,
    };
    Ok(id)
}

/// The number of bytes an image of `width` x `height` RGBA8 pixels holds.
///
/// `None` when the count is not representable.
fn decoded_size_bytes(width: u32, height: u32) -> Option<u64> {
    let pixels = usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?
        .checked_mul(4)?;
    u64::try_from(pixels).ok()
}

// ---------------------------------------------------------------------------
// Bitmap
// ---------------------------------------------------------------------------

/// The failure a script sees for a member that got bad input.
fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

/// The write a class object answers for an instance property.
fn class_only() -> ObjectError {
    ObjectError::CallNotServed
}

/// The integer form a member uses for a script value: numbers pass through,
/// text is read with the TJS number grammar, the other kinds are zero.
fn loose_integer(value: &Variant) -> i64 {
    match value {
        Variant::Integer(number) => *number,
        Variant::Real(number) => *number as i64,
        Variant::String(text) => tjs_string_to_integer(&text.to_string()),
        Variant::Void | Variant::Octet(_) | Variant::Object(_) => 0,
    }
}

/// The text form a member uses for a script value.
fn loose_string(value: Option<&Variant>) -> String {
    match value {
        Some(Variant::String(text)) => text.to_string(),
        Some(Variant::Integer(number)) => number.to_string(),
        Some(Variant::Real(number)) => number.to_string(),
        Some(Variant::Void | Variant::Octet(_) | Variant::Object(_)) | None => String::new(),
    }
}

/// A non-negative dimension that fits the scene's 32-bit sizes.
fn dimension(value: &Variant, member: &str) -> Result<u32, ObjectError> {
    let number = loose_integer(value);
    if number < 0 {
        return Err(engine_error(format!(
            "Bitmap.{member}: the size is negative"
        )));
    }
    u32::try_from(number)
        .map_err(|_| engine_error(format!("Bitmap.{member}: the requested size is too large")))
}

/// The scene id of a constructed bitmap.
fn bitmap_id(payload: &BitmapInst, member: &str) -> Result<u32, ObjectError> {
    payload
        .id
        .ok_or_else(|| engine_error(format!("Bitmap.{member}: this bitmap has no image")))
}

/// The bound engine and context a member call runs on.
fn bind(engine: *mut c_void, member: &str) -> Result<(EngineBinding, CompatCtx), ObjectError> {
    let resolved = resolve(engine)
        .ok_or_else(|| engine_error(format!("Bitmap.{member}: compat context is not bound")))?;
    let ctx = resolved.ctx();
    Ok((resolved, ctx))
}

/// A dictionary the script can hold, as a member result.
fn detached_variant(host: &Tjs2Engine, value: DetachedValue) -> Result<Variant, ObjectError> {
    let handle = CHandle::new(Rc::new(host.share()), value)?;
    Ok(Variant::Object(Closure::bound(Rc::new(handle))))
}

/// A `{ width, height, bpp }` member result.
fn metainfo_variant(
    host: &Tjs2Engine,
    width: u32,
    height: u32,
    bpp: u32,
) -> Result<Variant, ObjectError> {
    let object = metainfo_object(host, width, height, bpp).map_err(engine_error)?;
    detached_variant(host, object)
}

/// Release the scene image this bitmap owns. A layer still referencing the
/// image keeps it alive. Idempotent, so a finalizer and the payload's drop can
/// both run it.
fn release_image(engine: *mut c_void, payload: &BitmapInst) {
    let Some(id) = payload.id else {
        return;
    };
    let Ok((_resolved, ctx)) = bind(engine, "finalize") else {
        return;
    };
    if let Ok(scene) = scene_mut(&ctx) {
        scene.release_script_bitmap(id);
    }
}

/// The byte length of a `width` x `height` straight-alpha RGBA8 image.
///
/// `None` when the count is not representable.
fn image_bytes(width: u32, height: u32) -> Option<usize> {
    usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)
        .and_then(|pixels| pixels.checked_mul(4))
}

/// Whether a bitmap's buffer is the pixels its declared size names.
///
/// An empty buffer is never an addressable image: `Vec::new().as_ptr()` is a
/// dangling one-byte pointer, not the null the script members report for an
/// image that is not there.
fn holds_addressable_pixels(bitmap: &BitmapState) -> bool {
    image_bytes(bitmap.width, bitmap.height) == Some(bitmap.rgba.len()) && !bitmap.rgba.is_empty()
}

/// The byte range of one RGBA pixel inside a bitmap's buffer.
///
/// `None` when the point is outside the bitmap's declared size, or when the
/// bitmap declares the pixel but does not hold its four bytes: a blank image
/// whose allocation failed keeps the probed size and an empty buffer, and a
/// read or a write of it is then the same no-op as a point outside the image.
fn pixel_range(bitmap: &BitmapState, x: i32, y: i32) -> Option<Range<usize>> {
    if x < 0 || y < 0 {
        return None;
    }
    let offset = bitmap.pixel_offset(x as u32, y as u32)?;
    let end = offset.checked_add(4)?;
    if end > bitmap.rgba.len() {
        log::error!(
            "Bitmap: the image {} declares {}x{} pixels but holds {} bytes",
            bitmap.id,
            bitmap.width,
            bitmap.height,
            bitmap.rgba.len()
        );
        return None;
    }
    Some(offset..end)
}

/// Read one bitmap pixel as the packed word.
fn read_bitmap_pixel(scene: &Scene, id: u32, x: i32, y: i32) -> i64 {
    let Some(bitmap) = scene.bitmap(id) else {
        return 0;
    };
    match pixel_range(bitmap, x, y) {
        Some(range) => rgba_to_pixel_word([
            bitmap.rgba[range.start],
            bitmap.rgba[range.start + 1],
            bitmap.rgba[range.start + 2],
            bitmap.rgba[range.start + 3],
        ]),
        None => 0,
    }
}

/// Write one bitmap pixel's red, green and blue bytes. The mask byte is
/// left as it is.
fn write_bitmap_pixel(scene: &mut Scene, id: u32, x: i32, y: i32, rgb: [u8; 3]) {
    if x < 0 || y < 0 {
        return;
    }
    let Some(bitmap) = scene.bitmap_mut(id) else {
        return;
    };
    let Some(range) = pixel_range(bitmap, x, y) else {
        return;
    };
    bitmap.rgba[range.start..range.start + 3].copy_from_slice(&rgb);
    // The write touched one pixel, so the upload needs that pixel and not
    // the whole image.
    bitmap.mark_dirty_rect(PixelRegion::new(x as u32, y as u32, 1, 1));
}

/// The payload cell of one instance.
fn payload_cell(instance: &dyn NativeObject) -> Result<&RefCell<BitmapInst>, ObjectError> {
    instance
        .payload()
        .downcast_ref::<RefCell<BitmapInst>>()
        .ok_or(ObjectError::InvalidObject)
}

/// A weak handle to the class, for a member that resolves another instance.
type ClassHandle = Rc<RefCell<Option<Weak<NativeClass>>>>;

fn class_from(handle: &ClassHandle) -> Result<Rc<NativeClass>, ObjectError> {
    handle
        .borrow()
        .as_ref()
        .and_then(Weak::upgrade)
        .ok_or(ObjectError::InvalidObject)
}

/// Make an instance whose payload releases its image when the object dies.
fn make_instance(class: &Rc<NativeClass>, engine: *mut c_void) -> Rc<NativeInstance<BitmapInst>> {
    let cleanup: DropHook<BitmapInst> = Rc::new(move |payload| release_image(engine, payload));
    NativeInstance::with_drop(class, "Bitmap", BitmapInst::default(), Some(cleanup))
}

/// Install the class-named constructor on an instance.
fn install_constructor(
    class: &Rc<NativeClass>,
    receiver: &Rc<dyn Dispatch>,
    engine: *mut c_void,
) -> Result<(), ObjectError> {
    let constructor_engine = engine;
    class.install_named_constructor(receiver, move |arguments, instance| {
        let cell = payload_cell(instance.as_ref())?;
        construct_payload(constructor_engine, arguments, &mut cell.borrow_mut())?;
        Ok(Variant::Void)
    })
}

/// `Bitmap(name[, colorkey])` / `Bitmap(width, height[, bpp])`: a string first
/// argument loads a storage image, numeric arguments size a new image, no
/// argument makes the 32x32 transparent white initial image, and a lone
/// non-string argument leaves the bitmap without an image until `load` fills
/// it.
fn construct_payload(
    engine: *mut c_void,
    arguments: &[Variant],
    payload: &mut BitmapInst,
) -> Result<(), ObjectError> {
    if payload.id.is_some() {
        return Err(engine_error("Bitmap: this bitmap is already constructed"));
    }
    let id = if matches!(arguments.first(), Some(Variant::String(_))) {
        let name = loose_string(arguments.first());
        if name.is_empty() {
            return Err(engine_error("Bitmap: the storage name is empty"));
        }
        let colorkey = arguments
            .get(1)
            .filter(|value| !matches!(value, Variant::Void))
            .map_or(COLOR_KEY_NONE, |value| loose_integer(value) as u32);
        let (_resolved, ctx) = bind(engine, "Bitmap")?;
        let (id, _width, _height) = load_into_bitmap(&ctx, None, &name, colorkey, true)
            .map_err(|error| engine_error(error.message_with("Bitmap: ")))?;
        id
    } else if arguments.len() > 1 {
        let width = dimension(&arguments[0], "Bitmap")?.max(1);
        let height = dimension(&arguments[1], "Bitmap")?.max(1);
        let pixels = usize::try_from(width)
            .ok()
            .and_then(|width| usize::try_from(height).ok().map(|height| (width, height)))
            .and_then(|(width, height)| width.checked_mul(height))
            .and_then(|count| count.checked_mul(4))
            .ok_or_else(|| engine_error("Bitmap: the requested size is too large"))?;
        let mut rgba = Vec::new();
        rgba.try_reserve_exact(pixels)
            .map_err(|_| engine_error("Bitmap: the requested size is too large"))?;
        rgba.resize(pixels, 0);
        let (_resolved, ctx) = bind(engine, "Bitmap")?;
        let scene = scene_mut(&ctx).map_err(engine_error)?;
        let id = scene.add_bitmap(width, height, rgba);
        if let Some(bitmap) = scene.bitmap_mut(id) {
            bitmap.script_owned = true;
        }
        id
    } else if arguments.is_empty() {
        const SIZE: u32 = 32;
        let (_resolved, ctx) = bind(engine, "Bitmap")?;
        let scene = scene_mut(&ctx).map_err(engine_error)?;
        let id = scene.add_bitmap(
            SIZE,
            SIZE,
            [255u8, 255, 255, 0].repeat((SIZE * SIZE) as usize),
        );
        if let Some(bitmap) = scene.bitmap_mut(id) {
            bitmap.script_owned = true;
        }
        id
    } else {
        return Ok(());
    };
    payload.id = Some(id);
    Ok(())
}

/// The scene id of a bitmap argument: a scene id passes through, and an
/// object resolves through this class's instance index.
fn bitmap_argument_id(
    class: &Rc<NativeClass>,
    value: &Variant,
    member: &str,
) -> Result<u32, ObjectError> {
    match value {
        Variant::Integer(id) if *id >= 0 => u32::try_from(*id)
            .map_err(|_| engine_error(format!("Bitmap.{member}: the id is out of range"))),
        Variant::Real(id) if *id >= 0.0 => u32::try_from(*id as i64)
            .map_err(|_| engine_error(format!("Bitmap.{member}: the id is out of range"))),
        Variant::Object(closure) => {
            let object = closure
                .object()
                .ok_or_else(|| engine_error(format!("Bitmap.{member}: not a Bitmap object")))?;
            let instance = class
                .instance_for_lookup(Some(object.as_ref()))
                .ok_or_else(|| engine_error(format!("Bitmap.{member}: not a Bitmap object")))?;
            let cell = payload_cell(instance.as_ref())?;
            bitmap_id(&cell.borrow(), member)
        }
        _ => Err(engine_error(format!(
            "Bitmap.{member}: not a Bitmap object"
        ))),
    }
}

/// Fold the meta dictionary's BMP `bpp` option into the encoder's type hint.
fn apply_save_meta(meta: &Variant, type_name: &str) -> Result<String, ObjectError> {
    let lower = type_name.to_ascii_lowercase();
    let is_bmp = lower.starts_with("bmp")
        || lower.ends_with(".bmp")
        || lower.ends_with(".dib")
        || lower == "dib"
        || lower == "bmp";
    if !is_bmp {
        return Ok(type_name.to_string());
    }
    let Variant::Object(closure) = meta else {
        return Ok(type_name.to_string());
    };
    let object = closure
        .object()
        .ok_or_else(|| engine_error("Bitmap.save: the meta argument is null"))?;
    let bpp = match object.prop_get(&TjsString::from("bpp"), MemberFlags::NONE, None) {
        Ok(Variant::Integer(bpp)) => bpp,
        Ok(Variant::Real(bpp)) => bpp as i64,
        Ok(_) | Err(_) => return Ok(type_name.to_string()),
    };
    Ok(match bpp {
        0 => "bmp".to_string(),
        1 => "bmp24".to_string(),
        2 => "bmp8".to_string(),
        _ => type_name.to_string(),
    })
}

/// The one class object and member table this class publishes.
fn bitmap_class(engine: *mut c_void) -> Rc<NativeClass> {
    let handle: ClassHandle = Rc::new(RefCell::new(None));
    let mut table: Vec<(&'static str, MemberFn)> = Vec::new();

    table.push((
        "width",
        native_seam::property::<BitmapInst>(
            move |payload| {
                let id = bitmap_id(payload, "width")?;
                let (_resolved, ctx) = bind(engine, "width")?;
                let scene = scene_ref(&ctx).map_err(engine_error)?;
                let bitmap = scene
                    .bitmap(id)
                    .ok_or_else(|| engine_error("Bitmap: bitmap no longer exists"))?;
                Ok(Variant::Integer(i64::from(bitmap.width)))
            },
            Some(move |payload: &mut BitmapInst, value: &Variant| {
                let id = bitmap_id(payload, "width")?;
                let width = dimension(value, "width")?;
                let (_resolved, ctx) = bind(engine, "width")?;
                let scene = scene_mut(&ctx).map_err(engine_error)?;
                let height = scene
                    .bitmap(id)
                    .map(|bitmap| bitmap.height)
                    .ok_or_else(|| engine_error("Bitmap: bitmap no longer exists"))?;
                scene.resize_bitmap(id, width, height, [0, 0, 0, 0]);
                Ok(Variant::Void)
            }),
            class_only,
        ),
    ));
    table.push((
        "height",
        native_seam::property::<BitmapInst>(
            move |payload| {
                let id = bitmap_id(payload, "height")?;
                let (_resolved, ctx) = bind(engine, "height")?;
                let scene = scene_ref(&ctx).map_err(engine_error)?;
                let bitmap = scene
                    .bitmap(id)
                    .ok_or_else(|| engine_error("Bitmap: bitmap no longer exists"))?;
                Ok(Variant::Integer(i64::from(bitmap.height)))
            },
            Some(move |payload: &mut BitmapInst, value: &Variant| {
                let id = bitmap_id(payload, "height")?;
                let height = dimension(value, "height")?;
                let (_resolved, ctx) = bind(engine, "height")?;
                let scene = scene_mut(&ctx).map_err(engine_error)?;
                let width = scene
                    .bitmap(id)
                    .map(|bitmap| bitmap.width)
                    .ok_or_else(|| engine_error("Bitmap: bitmap no longer exists"))?;
                scene.resize_bitmap(id, width, height, [0, 0, 0, 0]);
                Ok(Variant::Void)
            }),
            class_only,
        ),
    ));
    table.push((
        "buffer",
        native_seam::property::<BitmapInst>(
            move |payload| {
                let Some(id) = payload.id else {
                    return Ok(Variant::Integer(0));
                };
                let (_resolved, ctx) = bind(engine, "buffer")?;
                let scene = scene_mut(&ctx).map_err(engine_error)?;
                scene.resolve_bitmap(id);
                let address = scene.bitmap(id).map_or(0, |bitmap| {
                    if holds_addressable_pixels(bitmap) {
                        bitmap.rgba.as_ptr() as i64
                    } else {
                        0
                    }
                });
                Ok(Variant::Integer(address))
            },
            None::<fn(&mut BitmapInst, &Variant) -> Result<Variant, ObjectError>>,
            class_only,
        ),
    ));
    table.push((
        "bufferForWrite",
        native_seam::property::<BitmapInst>(
            move |payload| {
                let Some(id) = payload.id else {
                    return Ok(Variant::Integer(0));
                };
                let (_resolved, ctx) = bind(engine, "bufferForWrite")?;
                let scene = scene_mut(&ctx).map_err(engine_error)?;
                scene.resolve_bitmap(id);
                let address = match scene.bitmap_mut(id) {
                    Some(bitmap) if holds_addressable_pixels(bitmap) => {
                        bitmap.mark_dirty();
                        bitmap.rgba.as_mut_ptr() as i64
                    }
                    _ => 0,
                };
                Ok(Variant::Integer(address))
            },
            None::<fn(&mut BitmapInst, &Variant) -> Result<Variant, ObjectError>>,
            class_only,
        ),
    ));
    table.push((
        "bufferPitch",
        native_seam::property::<BitmapInst>(
            move |payload| {
                let Some(id) = payload.id else {
                    return Ok(Variant::Integer(0));
                };
                let (_resolved, ctx) = bind(engine, "bufferPitch")?;
                let scene = scene_ref(&ctx).map_err(engine_error)?;
                let pitch = scene
                    .bitmap(id)
                    .map_or(0, |bitmap| i64::from(bitmap.width.saturating_mul(4)));
                Ok(Variant::Integer(pitch))
            },
            None::<fn(&mut BitmapInst, &Variant) -> Result<Variant, ObjectError>>,
            class_only,
        ),
    ));
    table.push((
        "loading",
        native_seam::property::<BitmapInst>(
            |payload| Ok(Variant::Integer(i64::from(payload.loading))),
            None::<fn(&mut BitmapInst, &Variant) -> Result<Variant, ObjectError>>,
            class_only,
        ),
    ));

    table.push((
        "getPixel",
        native_seam::refused_instance(move |payload: &mut BitmapInst, arguments, _objthis| {
            if arguments.len() < 2 {
                return Err(engine_error("Bitmap.getPixel requires 2 arguments"));
            }
            let x = loose_integer(&arguments[0]) as i32;
            let y = loose_integer(&arguments[1]) as i32;
            let id = bitmap_id(payload, "getPixel")?;
            let (_resolved, ctx) = bind(engine, "getPixel")?;
            let scene = scene_mut(&ctx).map_err(engine_error)?;
            scene.resolve_bitmap(id);
            let word = match scene.read_pixel(id, x, y) {
                Ok(Some(pixel)) => rgba_to_pixel_word(pixel),
                Ok(None) => read_bitmap_pixel(scene, id, x, y),
                Err(error) => return Err(engine_error(format!("Bitmap.getPixel: {error}"))),
            };
            Ok(Variant::Integer(word & 0x00ff_ffff))
        }),
    ));
    table.push((
        "setPixel",
        native_seam::refused_instance(move |payload: &mut BitmapInst, arguments, _objthis| {
            if arguments.len() < 3 {
                return Err(engine_error("Bitmap.setPixel requires 3 arguments"));
            }
            let x = loose_integer(&arguments[0]) as i32;
            let y = loose_integer(&arguments[1]) as i32;
            let color = actual_color_bytes(loose_integer(&arguments[2]));
            let id = bitmap_id(payload, "setPixel")?;
            let (_resolved, ctx) = bind(engine, "setPixel")?;
            let scene = scene_mut(&ctx).map_err(engine_error)?;
            scene.resolve_bitmap(id);
            write_bitmap_pixel(scene, id, x, y, color);
            Ok(Variant::Void)
        }),
    ));
    table.push((
        "getMaskPixel",
        native_seam::refused_instance(move |payload: &mut BitmapInst, arguments, _objthis| {
            if arguments.len() < 2 {
                return Err(engine_error("Bitmap.getMaskPixel requires 2 arguments"));
            }
            let x = loose_integer(&arguments[0]) as i32;
            let y = loose_integer(&arguments[1]) as i32;
            let id = bitmap_id(payload, "getMaskPixel")?;
            let (_resolved, ctx) = bind(engine, "getMaskPixel")?;
            let scene = scene_mut(&ctx).map_err(engine_error)?;
            scene.resolve_bitmap(id);
            let word = match scene.read_pixel(id, x, y) {
                Ok(Some(pixel)) => rgba_to_pixel_word(pixel),
                Ok(None) => read_bitmap_pixel(scene, id, x, y),
                Err(error) => return Err(engine_error(format!("Bitmap.getMaskPixel: {error}"))),
            };
            Ok(Variant::Integer((word >> 24) & 0xff))
        }),
    ));
    table.push((
        "setMaskPixel",
        native_seam::refused_instance(move |payload: &mut BitmapInst, arguments, _objthis| {
            if arguments.len() < 3 {
                return Err(engine_error("Bitmap.setMaskPixel requires 3 arguments"));
            }
            let x = loose_integer(&arguments[0]) as i32;
            let y = loose_integer(&arguments[1]) as i32;
            let alpha = loose_integer(&arguments[2]).clamp(0, 255) as u8;
            let id = bitmap_id(payload, "setMaskPixel")?;
            let (_resolved, ctx) = bind(engine, "setMaskPixel")?;
            let scene = scene_mut(&ctx).map_err(engine_error)?;
            scene.resolve_bitmap(id);
            if let Some(bitmap) = scene.bitmap_mut(id)
                && let Some(range) = pixel_range(bitmap, x, y)
            {
                bitmap.rgba[range.start + 3] = alpha;
                bitmap.mark_dirty_rect(PixelRegion::new(x as u32, y as u32, 1, 1));
            }
            Ok(Variant::Void)
        }),
    ));
    table.push((
        "independ",
        native_seam::refused_instance(|_payload: &mut BitmapInst, _arguments, _objthis| {
            Ok(Variant::Void)
        }),
    ));
    table.push((
        "setSize",
        native_seam::refused_instance(move |payload: &mut BitmapInst, arguments, _objthis| {
            if arguments.len() < 2 {
                return Err(engine_error("Bitmap.setSize requires 2 arguments"));
            }
            let width = dimension(&arguments[0], "setSize")?;
            let height = dimension(&arguments[1], "setSize")?;
            if width == 0 || height == 0 {
                return Err(engine_error(
                    "Bitmap.setSize: cannot create empty layer image",
                ));
            }
            let id = bitmap_id(payload, "setSize")?;
            let (_resolved, ctx) = bind(engine, "setSize")?;
            let scene = scene_mut(&ctx).map_err(engine_error)?;
            scene.resize_bitmap(id, width, height, [0, 0, 0, 0]);
            Ok(Variant::Void)
        }),
    ));
    let copy_class = Rc::clone(&handle);
    table.push((
        "copyFrom",
        native_seam::refused_instance(move |payload: &mut BitmapInst, arguments, _objthis| {
            let value = arguments
                .first()
                .ok_or_else(|| engine_error("Bitmap.copyFrom requires a Bitmap argument"))?;
            let source_id = bitmap_argument_id(&class_from(&copy_class)?, value, "copyFrom")?;
            let id = bitmap_id(payload, "copyFrom")?;
            let (_resolved, ctx) = bind(engine, "copyFrom")?;
            let scene = scene_mut(&ctx).map_err(engine_error)?;
            scene.resolve_bitmap(source_id);
            let source = scene
                .bitmap(source_id)
                .map(|bitmap| (bitmap.width, bitmap.height, bitmap.rgba.clone()))
                .ok_or_else(|| engine_error("Bitmap.copyFrom: the source bitmap does not exist"))?;
            if image_bytes(source.0, source.1) != Some(source.2.len()) {
                return Err(engine_error(
                    "Bitmap.copyFrom: the source image does not hold its pixels",
                ));
            }
            scene.replace_bitmap_image(id, source.0, source.1, source.2);
            Ok(Variant::Void)
        }),
    ));
    table.push((
        "save",
        native_seam::refused_instance(move |payload: &mut BitmapInst, arguments, _objthis| {
            if arguments.is_empty() {
                return Err(engine_error("Bitmap.save requires a storage name"));
            }
            let name = loose_string(arguments.first());
            if name.is_empty() {
                return Err(engine_error("Bitmap.save: the storage name is empty"));
            }
            let type_name = match arguments.get(1) {
                Some(Variant::Void) | None => "bmp".to_string(),
                Some(value) => loose_string(Some(value)),
            };
            let type_name = match arguments.get(2) {
                Some(meta @ Variant::Object(closure)) if !closure.is_null() => {
                    apply_save_meta(meta, &type_name)?
                }
                Some(Variant::Object(_)) | Some(Variant::Void) | None => type_name,
                Some(_) => {
                    return Err(engine_error(
                        "Bitmap.save: the meta argument is not an object",
                    ));
                }
            };
            if payload.loading {
                return Err(engine_error("Bitmap.save: currently async load bitmap"));
            }
            let id = bitmap_id(payload, "save")?;
            let (_resolved, ctx) = bind(engine, "save")?;
            let services = services(&ctx);
            let mut resolver = services.state::<ResourceResolver>();
            let scene = scene_mut(&ctx).map_err(engine_error)?;
            scene.resolve_bitmap(id);
            let bitmap = scene
                .bitmap(id)
                .ok_or_else(|| engine_error("Bitmap.save: this bitmap no longer exists"))?;
            let (width, height, rgba) =
                (bitmap.width, bitmap.height, Arc::new(bitmap.rgba.clone()));
            if image_bytes(width, height) != Some(rgba.len()) {
                return Err(engine_error(
                    "Bitmap.save: this image does not hold its pixels",
                ));
            }
            let pool = decode_pool_mut(&ctx);
            resolver
                .submit_save(pool, &name, &type_name, width, height, rgba)
                .map_err(|error| engine_error(format!("Bitmap.save: {error}")))?;
            if let Some(storage) = services.storage() {
                // SAFETY: the host keeps the attached storage alive for the
                // binding's lifetime, which covers this call.
                unsafe { &*storage }.invalidate_disk_listings();
            }
            Ok(Variant::Void)
        }),
    ));
    table.push((
        "load",
        native_seam::refused_instance(move |payload: &mut BitmapInst, arguments, _objthis| {
            if arguments.is_empty() {
                return Err(engine_error("Bitmap.load requires a storage name"));
            }
            let name = loose_string(arguments.first());
            if name.is_empty() {
                return Err(engine_error("Bitmap.load: the storage name is empty"));
            }
            let colorkey = arguments
                .get(1)
                .filter(|value| !matches!(value, Variant::Void))
                .map_or(COLOR_KEY_NONE, |value| loose_integer(value) as u32);
            if payload.loading {
                return Err(engine_error("Bitmap.load: currently async load bitmap"));
            }
            let id = payload.id;
            let had_image = id.is_some();
            let (resolved, ctx) = bind(engine, "load")?;
            let (id, width, height) = load_into_bitmap(&ctx, id, &name, colorkey, true)
                .map_err(|error| engine_error(error.message_with("Bitmap.load: ")))?;
            if !had_image {
                payload.id = Some(id);
            }
            match metainfo_variant(resolved.engine(), width, height, 32) {
                Ok(object) => Ok(object),
                Err(error) => {
                    log::warn!("compat.image: Bitmap.load: {error:?}");
                    Ok(Variant::Void)
                }
            }
        }),
    ));
    table.push((
        "loadAsync",
        native_seam::refused_instance(move |payload: &mut BitmapInst, arguments, objthis| {
            if arguments.is_empty() {
                return Err(engine_error("Bitmap.loadAsync requires a storage name"));
            }
            let name = loose_string(arguments.first());
            if name.is_empty() {
                return Err(engine_error("Bitmap.loadAsync: the storage name is empty"));
            }
            if payload.loading {
                return Err(engine_error(
                    "Bitmap.loadAsync: currently async load bitmap",
                ));
            }
            let (resolved, ctx) = bind(engine, "loadAsync")?;
            let id = payload.id;
            let had_image = id.is_some();
            payload.loading = true;
            let result = load_into_bitmap(&ctx, id, &name, COLOR_KEY_NONE, false);
            payload.loading = false;
            if let Ok((new_id, _width, _height)) = &result
                && !had_image
            {
                payload.id = Some(*new_id);
            }
            let (meta, error_flag, message) = match result {
                Ok((_id, width, height)) => {
                    match metainfo_variant(resolved.engine(), width, height, 32) {
                        Ok(object) => (Some(object), 0, String::new()),
                        Err(error) => (None, 1, format!("{error:?}")),
                    }
                }
                Err(error) => (None, 1, error.message()),
            };
            if let Some(owner) = objthis {
                let meta_arg = match meta {
                    Some(object) => object,
                    None => Variant::Void,
                };
                let name = TjsString::from("onLoaded");
                let call_arguments = [
                    meta_arg,
                    Variant::Integer(0),
                    Variant::Integer(error_flag),
                    Variant::String(TjsString::from(message)),
                ];
                if let Err(error) = owner.func_call(&name, Some(&call_arguments), Some(owner)) {
                    log::warn!(
                        "compat.image: Bitmap.loadAsync: onLoaded dispatch failed: {error:?}"
                    );
                }
            }
            Ok(Variant::Void)
        }),
    ));
    table.push((
        "onLoaded",
        native_seam::refused_instance(|_payload: &mut BitmapInst, _arguments, _objthis| {
            Ok(Variant::Void)
        }),
    ));
    table.push((
        "loadHeader",
        native_seam::static_member(move |_class, arguments, _objthis| {
            if arguments.is_empty() {
                return Err(engine_error("Bitmap.loadHeader requires a storage name"));
            }
            let name = loose_string(arguments.first());
            if name.is_empty() {
                return Err(engine_error("Bitmap.loadHeader: the storage name is empty"));
            }
            let (resolved, ctx) = bind(engine, "loadHeader")?;
            let services = services(&ctx);
            let Some(storage) = services.storage() else {
                return Err(engine_error("Bitmap.loadHeader: no storage attached"));
            };
            // SAFETY: the host keeps the attached storage alive for the
            // binding's lifetime, which covers this call.
            let (resolved_name, bytes) = read_image_from_storage(&ctx, unsafe { &*storage }, &name)
                .map_err(|error| engine_error(error.message_with("Bitmap.loadHeader: ")))?;
            let info = match probe_image(services, &resolved_name, &bytes) {
                Ok(info) => info,
                Err(error) => {
                    log::warn!("Bitmap.loadHeader: no header handler accepted {name:?}: {error}");
                    return Ok(Variant::Void);
                }
            };
            let bpp = if info.has_alpha { 32 } else { 24 };
            metainfo_variant(resolved.engine(), info.width, info.height, bpp)
        }),
    ));
    table.push((
        "getSaveOption",
        native_seam::static_member(move |_class, arguments, _objthis| {
            if arguments.is_empty() {
                return Err(engine_error("Bitmap.getSaveOption requires a type"));
            }
            let type_name = loose_string(arguments.first());
            let (resolved, _ctx) = bind(engine, "getSaveOption")?;
            match save_option_object(resolved.engine(), &type_name) {
                Some(Ok(object)) => detached_variant(resolved.engine(), object),
                Some(Err(error)) => Err(engine_error(format!(
                    "Bitmap.getSaveOption: could not build the option object: {error}"
                ))),
                None => Ok(Variant::Void),
            }
        }),
    ));
    table.push((
        "finalize",
        native_seam::refused_instance(move |payload: &mut BitmapInst, _arguments, objthis| {
            release_image(engine, payload);
            if let Some(receiver) = objthis {
                receiver.invalidate();
            }
            Ok(Variant::Void)
        }),
    ));

    let class = NativeClass::new(
        "Bitmap",
        Rc::new(()),
        table,
        Some(Rc::new(move |class, arguments| {
            let instance = make_instance(class, engine);
            let receiver: Rc<dyn Dispatch> = instance.clone();
            {
                let cell = payload_cell(instance.as_ref())?;
                construct_payload(engine, arguments, &mut cell.borrow_mut())?;
            }
            install_constructor(class, &receiver, engine)?;
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    );
    *handle.borrow_mut() = Some(Rc::downgrade(&class));

    class.set_base_constructor(move |class, receiver| {
        let instance = make_instance(class, engine);
        let native: Rc<dyn NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        install_constructor(class, receiver, engine)?;
        Ok(Some(instance))
    });
    class
}

pub(super) fn register_bitmap_class(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let engine = unsafe { ctx.engine() };
    register_seam_class(ctx, bitmap_class(engine.raw() as *mut c_void))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    // reference/krkr2/cpp/core/visual/BitmapIntf.cpp:241-533
    #[test]
    fn one_member_table_publishes_the_bitmap_surface() {
        let class = bitmap_class(std::ptr::null_mut());
        for name in [
            "getPixel",
            "setPixel",
            "getMaskPixel",
            "setMaskPixel",
            "independ",
            "setSize",
            "copyFrom",
            "save",
            "load",
            "loadAsync",
            "loadHeader",
            "getSaveOption",
            "onLoaded",
            "width",
            "height",
            "buffer",
            "bufferForWrite",
            "bufferPitch",
            "loading",
            "finalize",
        ] {
            let key = TjsString::from(name);
            assert!(class.member(&key).is_some(), "{name} is published");
        }
    }

    /// A load below the threshold is never reported, a load above it is
    /// reported once, and the next one is held back until the interval has
    /// passed: the report stays bounded.
    #[test]
    fn the_slow_load_report_is_bounded() {
        assert!(!is_slow(Duration::from_millis(10)), "a fast load");
        assert!(is_slow(Duration::from_millis(80)), "a slow load");

        let mut reporter = SlowLoadReporter::default();
        assert!(reporter.is_due(), "the first slow load is reported");
        assert!(
            !reporter.is_due(),
            "a second slow load inside the interval is held back"
        );
    }

    /// A unique temporary directory, removed by the caller.
    fn unique_temp_dir(tag: &str) -> PathBuf {
        let mut base = std::env::temp_dir();
        base.push(format!(
            "krkr-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        base
    }

    /// The context of a bound engine and its services.
    fn context(engine: &Tjs2Engine, services: &mut CompatServices) -> CompatCtx {
        // SAFETY: both values outlive the returned context.
        unsafe {
            CompatCtx::from_raw(
                engine as *const Tjs2Engine as usize,
                services as *mut CompatServices as usize,
            )
        }
    }

    /// The decoder the pool carries: the test writes no image, so the pool
    /// only runs the write.
    struct WriteOnlyDecoder;

    impl engine::imagedecode::ImageDecoder for WriteOnlyDecoder {
        fn probe(
            &self,
            _bytes: &[u8],
            _hint: Option<&str>,
        ) -> Result<ImageInfo, engine::imagedecode::ImageDecodeError> {
            Err(engine::imagedecode::ImageDecodeError::Failed {
                message: "the test decodes no image".to_string(),
            })
        }

        fn decode(
            &self,
            _bytes: &[u8],
            _hint: Option<&str>,
        ) -> Result<DecodedImage, engine::imagedecode::ImageDecodeError> {
            Err(engine::imagedecode::ImageDecodeError::Failed {
                message: "the test decodes no image".to_string(),
            })
        }
    }

    /// The image the game wrote is found by the next probe.
    ///
    /// The write is deferred: the reader waits for it, and the file it wrote
    /// is in the directory the storage has listed, so the reader drops the
    /// listing before it resolves the name. The file's spelling differs from
    /// the name the script reads, so only the case-insensitive walk finds it.
    #[test]
    fn an_image_the_game_wrote_is_found_by_the_next_probe() {
        let _lock = crate::native_util::test_vm_lock();
        let engine = Tjs2Engine::new().expect("create engine");
        let mut services = CompatServices::new();
        let dir = unique_temp_dir("bitmap-write");
        std::fs::create_dir_all(&dir).expect("create the game directory");
        let mut storage = Storage::mount_archives(
            fs::FileSystem::host(&dir),
            dir.clone(),
            std::iter::empty::<&str>(),
        )
        .expect("mount storage");
        // SAFETY: the storage outlives the context, which is the contract
        // `attach_storage` documents.
        unsafe { services.attach_storage(&mut storage as *mut Storage) };
        let ctx = context(&engine, &mut services);

        // The listing is warmed while the directory holds no file.
        assert!(
            resolve_image(&ctx, &storage, "out.png").is_err(),
            "the file is not there yet"
        );

        // The game writes the image: the write runs on the pool's worker.
        let mut pool = engine::imagedecode::DecodePool::new(
            Arc::new(WriteOnlyDecoder),
            engine::jobpool::JobPoolConfig::default(),
        )
        .expect("start the pool");
        {
            let mut resolver = resource_state(&ctx);
            resolver.set_codec(
                |_bytes, _hint| Ok(DecodedImage::new(2, 2, vec![0; 16])),
                |_bytes, _hint| {
                    Ok(ImageInfo {
                        width: 2,
                        height: 2,
                        has_alpha: true,
                        format: None,
                    })
                },
                {
                    let dir = dir.clone();
                    move |name, _type, _width, _height, _pixels| {
                        std::fs::write(dir.join(name), b"image").map_err(|error| error.to_string())
                    }
                },
            );
            resolver
                .submit_save(
                    Some(&mut pool),
                    "Out.PNG",
                    "bmp",
                    2,
                    2,
                    Arc::new(vec![0u8; 16]),
                )
                .expect("submit the write");
        }

        // The probe of the written name waits for the write, and the probe
        // with the other spelling finds the file through the listing.
        let written = resolve_image(&ctx, &storage, "Out.PNG").expect("the written image resolves");
        assert_eq!(written.name(), "Out.PNG");
        let spelled = resolve_image(&ctx, &storage, "out.png").expect("the image resolves");
        assert_eq!(spelled.name(), "out.png");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
