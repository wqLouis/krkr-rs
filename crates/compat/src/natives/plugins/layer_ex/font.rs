//! The `FontInfo` value type and the text rendering used by
//! `Layer.drawString` / `measureString`.
//!
//! Reference: `reference/cpp/plugins/layerex_draw/windows/LayerExDraw.cpp`
//! (`class FontInfo`, `drawString`, `measureString`) and the blend2d build.
//! The port resolves the family through the L2 `engine_api::TextEngine` (the
//! same text service the visual `Font` native uses) and rasterizes glyphs
//! with the L1 glyph rasterizer exposed by the text engine. A face that
//! cannot be loaded is a typed error, never a fabricated metric.
#![allow(unsafe_code)]

use std::cell::RefCell;
use std::ffi::c_void;
use std::rc::Rc;

use crate::engine_api::{BitmapState, StorageReadError};
use crate::engine_api::{FontId, TextEngine, TextStyle};
use tjs::TjsValue;
use tjs::native_seam::{self, MemberFn, NativeClass, NativeInstance, NativeObject};
use tjs::vm::runtime::bridge::CHandle;
use tjs::vm::runtime::object::{Dispatch, MemberFlags, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};

use super::appearance::{
    Paint, class_only, engine_error, loose_string, paint_color_at, strict_integer, strict_real,
};
use crate::storage::strip_file_media;
use crate::{CompatCtx, CompatError};

/// The script-visible fields of a `FontInfo`.
#[derive(Clone, Debug, Default)]
pub(super) struct FontData {
    pub(super) family: String,
    pub(super) em_size: f64,
    pub(super) style: i32,
    pub(super) force_self_path_draw: bool,
}

impl FontData {
    pub(super) fn bold(&self) -> bool {
        self.style & 1 != 0
    }

    pub(super) fn italic(&self) -> bool {
        self.style & 2 != 0
    }
}

/// The layer-ex private-font state, keyed in
/// [`CompatServices::state`](crate::CompatServices::state).
#[derive(Default)]
pub(super) struct TextState {
    /// Family names of the faces added by `GdiPlus.addPrivateFont`, in
    /// registration order (the reference `bl_font_face_name`).
    pub(super) private_fonts: Vec<String>,
}

/// Borrow the layer_ex shared text state.
pub(super) fn text_state(ctx: &CompatCtx) -> std::cell::RefMut<'_, TextState> {
    // SAFETY: `ctx` was resolved from the installed binding.
    unsafe { ctx.services() }.state::<TextState>()
}

/// Resolve `family` to an L2 [`FontId`], loading it on first use.
///
/// The resolution logic is shared with the visual `Font` native through
/// [`crate::resource::resolve_face`] (the registered faces, the attached
/// storage, the installed system fonts, then the default face).
pub(super) fn ensure_face(
    ctx: &CompatCtx,
    service: &mut TextEngine,
    family: &str,
) -> Result<FontId, String> {
    if family.is_empty() {
        return Err("FontInfo: the family name is empty".to_string());
    }
    crate::resource::resolve_face(ctx, service, family)
}

/// Read a `FontInfo` argument's public properties.
pub(super) fn read_font(value: &Variant, what: &str) -> Result<FontData, String> {
    let object = match value {
        Variant::Object(closure) => closure
            .object()
            .ok_or_else(|| format!("{what}: the font argument is not an object"))?,
        Variant::Void
        | Variant::Integer(_)
        | Variant::Real(_)
        | Variant::String(_)
        | Variant::Octet(_) => {
            return Err(format!("{what}: the font argument is not an object"));
        }
    };
    let member = |name: &str| {
        object.prop_get(
            &TjsString::from(name),
            MemberFlags::NONE,
            Some(object.as_ref()),
        )
    };
    let family = match member("familyName") {
        Ok(Variant::String(value)) => value.to_string(),
        _ => String::new(),
    };
    let em_size = match member("emSize") {
        Ok(Variant::Integer(value)) => value as f64,
        Ok(Variant::Real(value)) => value,
        _ => 12.0,
    };
    let style = match member("style") {
        Ok(Variant::Integer(value)) => value as i32,
        Ok(Variant::Real(value)) => value as i32,
        _ => 0,
    };
    let force_self_path_draw = match member("forceSelfPathDraw") {
        Ok(Variant::Integer(value)) => value != 0,
        Ok(Variant::Real(value)) => value != 0.0,
        _ => false,
    };
    Ok(FontData {
        family,
        em_size: if em_size > 0.0 { em_size } else { 12.0 },
        style,
        force_self_path_draw,
    })
}

/// A rendered run of text at its layout origin plus the tight ink bounds.
pub(super) struct TextBitmap {
    pub(super) bitmap: BitmapState,
    /// 8-bit per-pixel coverage used by `drawPathString`'s pen outline.
    pub(super) coverage: Vec<u8>,
    pub(super) width: f64,
    pub(super) height: f64,
    /// Tight ink box in bitmap coordinates, or `None` when there is no ink.
    pub(super) ink: Option<(f64, f64, f64, f64)>,
}

/// Render `text` in `font` tinted with `paint` into a fresh bitmap whose
/// origin is the text layout origin.
pub(super) fn render_text(
    ctx: &CompatCtx,
    font: &FontData,
    text: &str,
    paint: &Paint,
) -> Result<TextBitmap, String> {
    let service = crate::resource::text_service(ctx)?;
    let face = ensure_face(ctx, service, &font.family)?;
    let mut style = TextStyle::new(font.em_size as f32);
    style.bold = font.bold();
    style.italic = font.italic();
    style.color = [255, 255, 255, 255];
    let layout = service
        .layout(face, text, &style, None)
        .map_err(|error| format!("Layer.drawString: text layout failed: {error}"))?;
    let width = layout.width.max(1.0).ceil() as u32;
    let height = layout.height.max(1.0).ceil() as u32;
    let mut coverage = vec![0u8; width as usize * height as usize];
    let mut ink: Option<(f64, f64, f64, f64)> = None;
    for glyph in &layout.glyphs {
        let mask = service
            .rasterize_glyph(glyph.font, glyph.codepoint, &style)
            .map_err(|error| format!("Layer.drawString: glyph rasterization failed: {error}"))?;
        if mask.is_empty() {
            continue;
        }
        let dest_x = glyph.x as f64 + mask.bearing_x as f64;
        let dest_y = glyph.baseline_y as f64 - mask.bearing_y as f64;
        let origin_x = dest_x.round() as i64;
        let origin_y = dest_y.round() as i64;
        for row in 0..mask.height as i64 {
            let y = origin_y + row;
            if y < 0 || y >= height as i64 {
                continue;
            }
            for column in 0..mask.width as i64 {
                let x = origin_x + column;
                if x < 0 || x >= width as i64 {
                    continue;
                }
                let value = mask.coverage[(row as usize) * mask.width as usize + column as usize];
                let slot = &mut coverage[y as usize * width as usize + x as usize];
                *slot = (*slot).max(value);
                if value > 0 {
                    let glyph_box = (dest_x, dest_y, mask.width as f64, mask.height as f64);
                    ink = Some(match ink {
                        None => glyph_box,
                        Some((x0, y0, w0, h0)) => {
                            let min_x = x0.min(glyph_box.0);
                            let min_y = y0.min(glyph_box.1);
                            let max_x = (x0 + w0).max(glyph_box.0 + glyph_box.2);
                            let max_y = (y0 + h0).max(glyph_box.1 + glyph_box.3);
                            (min_x, min_y, max_x - min_x, max_y - min_y)
                        }
                    });
                }
            }
        }
    }
    let bitmap = tint_coverage(&coverage, width, height, paint);
    Ok(TextBitmap {
        bitmap,
        coverage,
        width: layout.width as f64,
        height: layout.height as f64,
        ink,
    })
}

/// Build a straight-alpha RGBA bitmap from an 8-bit coverage mask, tinted
/// with `paint`. When `paint` is `None`, only the coverage alpha is written.
pub(super) fn tint_coverage(
    coverage: &[u8],
    width: u32,
    height: u32,
    paint: &Paint,
) -> BitmapState {
    let mut rgba = vec![0u8; width as usize * height as usize * 4];
    for y in 0..height {
        for x in 0..width {
            let cov = coverage[y as usize * width as usize + x as usize];
            if cov == 0 {
                continue;
            }
            let color = paint_color_at(paint, x as f64 + 0.5, y as f64 + 0.5);
            let offset = (y as usize * width as usize + x as usize) * 4;
            rgba[offset] = color[0];
            rgba[offset + 1] = color[1];
            rgba[offset + 2] = color[2];
            rgba[offset + 3] = (u32::from(color[3]) * u32::from(cov) / 255) as u8;
        }
    }
    BitmapState::new(width, height, rgba)
}

// ---------------------------------------------------------------------------
// FontInfo class
// ---------------------------------------------------------------------------

/// `FontInfo` payload.
pub(super) struct FontInst {
    pub(super) data: FontData,
}

/// The components a construction installs on a new `FontInfo`.
fn make_payload(arguments: &[Variant]) -> Result<FontInst, ObjectError> {
    if arguments.len() < 3 {
        return Err(engine_error("FontInfo requires 3 arguments"));
    }
    Ok(FontInst {
        data: FontData {
            family: loose_string(&arguments[0]),
            em_size: strict_real(&arguments[1], "FontInfo.emSize")?,
            style: i32::try_from(strict_integer(&arguments[2], "FontInfo.style")?)
                .map_err(|_| engine_error("FontInfo.style is out of range"))?,
            force_self_path_draw: false,
        },
    })
}

/// The payload cell behind an instance of this class.
fn payload_cell(instance: &dyn NativeObject) -> Result<&RefCell<FontInst>, ObjectError> {
    instance
        .payload()
        .downcast_ref::<RefCell<FontInst>>()
        .ok_or(ObjectError::InvalidObject)
}

/// The `operator bool` conversion.
fn variant_bool(value: &Variant) -> bool {
    match value {
        Variant::Integer(number) => *number != 0,
        Variant::Real(number) => *number != 0.0,
        Variant::String(text) => {
            crate::natives::system::tjs_string_to_integer(&text.to_string()) != 0
        }
        Variant::Void => false,
        Variant::Object(closure) => !closure.is_null(),
        Variant::Octet(_) => true,
    }
}

/// The `FontInfo` metrics derived from the L2 text engine.
struct Metrics {
    ascent: f64,
    descent: f64,
    ascent_leading: f64,
    descent_leading: f64,
    line_spacing: f64,
}

fn metrics(ctx: &CompatCtx, data: &FontData) -> Metrics {
    let zero = Metrics {
        ascent: 0.0,
        descent: 0.0,
        ascent_leading: 0.0,
        descent_leading: 0.0,
        line_spacing: 0.0,
    };
    let Ok(service) = crate::resource::text_service(ctx) else {
        return zero;
    };
    let Ok(face) = ensure_face(ctx, service, &data.family) else {
        return zero;
    };
    let Ok(font_metrics) = service.font_metrics(face, data.em_size as f32) else {
        return zero;
    };
    // Reference `FontInfo::updateSizeParams`
    // (`reference/cpp/plugins/layerex_draw/windows/LayerExDraw.cpp:373-379`):
    // `ascent`/`descent` are the Windows cell metrics `tmAscent`/`tmDescent`,
    // the two leading values are the cell metrics minus the font's maximum
    // glyph-box extents (`otmAscent`/`otmDescent`), and `lineSpacing` is
    // `tmHeight`, i.e. `tmAscent + tmDescent`. A face without OS/2 metrics
    // leaves all five at zero.
    let ascent = font_metrics.win_ascent as f64;
    let descent = font_metrics.win_descent as f64;
    let otm_ascent = font_metrics.otm_ascent as f64;
    let otm_descent = font_metrics.otm_descent as f64;
    Metrics {
        ascent,
        descent,
        ascent_leading: ascent - otm_ascent,
        descent_leading: descent + otm_descent,
        line_spacing: ascent + descent,
    }
}

/// One metric the class computes from the L2 text service.
type MetricGet = fn(&Metrics) -> f64;

/// The one member table `FontInfo` publishes.
fn font_class(engine: *mut c_void) -> Rc<NativeClass> {
    let mut table: Vec<(&'static str, MemberFn)> = vec![
        (
            "familyName",
            native_seam::property::<FontInst>(
                |data| Ok(Variant::String(TjsString::from(data.data.family.as_str()))),
                Some(|data: &mut FontInst, value: &Variant| {
                    data.data.family = loose_string(value);
                    Ok(Variant::Void)
                }),
                class_only,
            ),
        ),
        (
            "emSize",
            native_seam::property::<FontInst>(
                |data| Ok(Variant::Real(data.data.em_size)),
                Some(|data: &mut FontInst, value: &Variant| {
                    data.data.em_size = strict_real(value, "FontInfo.emSize")?;
                    Ok(Variant::Void)
                }),
                class_only,
            ),
        ),
        (
            "style",
            native_seam::property::<FontInst>(
                |data| Ok(Variant::Integer(i64::from(data.data.style))),
                Some(|data: &mut FontInst, value: &Variant| {
                    let style = strict_integer(value, "FontInfo.style")?;
                    data.data.style = i32::try_from(style)
                        .map_err(|_| engine_error("FontInfo.style is out of range"))?;
                    Ok(Variant::Void)
                }),
                class_only,
            ),
        ),
        (
            "forceSelfPathDraw",
            native_seam::property::<FontInst>(
                |data| Ok(Variant::Integer(i64::from(data.data.force_self_path_draw))),
                Some(|data: &mut FontInst, value: &Variant| {
                    data.data.force_self_path_draw = variant_bool(value);
                    Ok(Variant::Void)
                }),
                class_only,
            ),
        ),
    ];
    let metric_fields: [(&'static str, MetricGet); 5] = [
        ("ascent", |m| m.ascent),
        ("descent", |m| m.descent),
        ("ascentLeading", |m| m.ascent_leading),
        ("descentLeading", |m| m.descent_leading),
        ("lineSpacing", |m| m.line_spacing),
    ];
    for (name, get) in metric_fields {
        let local_engine = engine;
        table.push((
            name,
            native_seam::property::<FontInst>(
                move |data| {
                    let (_host, ctx) = super::bound(local_engine)
                        .map_err(|error| engine_error(format!("FontInfo: {error}")))?;
                    Ok(Variant::Real(get(&metrics(&ctx, &data.data))))
                },
                None::<fn(&mut FontInst, &Variant) -> Result<Variant, ObjectError>>,
                class_only,
            ),
        ));
    }
    table.push(("finalize", native_seam::finalizer()));

    let class = NativeClass::new(
        "FontInfo",
        Rc::new(()),
        table,
        Some(Rc::new(|class, arguments| {
            let receiver: Rc<dyn Dispatch> =
                NativeInstance::new(class, "FontInfo", make_payload(arguments)?);
            native_seam::class_named_constructor(class, &receiver, make_payload)?;
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    );
    class.set_base_constructor(|class, receiver| {
        let instance = NativeInstance::new(
            class,
            "FontInfo",
            FontInst {
                data: FontData::default(),
            },
        );
        let native: Rc<dyn NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        class.install_named_constructor(receiver, |arguments, instance| {
            let cell = payload_cell(instance.as_ref())?;
            *cell.borrow_mut() = make_payload(arguments)?;
            Ok(Variant::Void)
        })?;
        Ok(Some(instance))
    });
    class
}

/// Register the `FontInfo` class.
pub(super) fn register_class(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let engine = unsafe { ctx.engine() }.raw() as *mut c_void;
    ctx.register_rust_class(font_class(engine))
}

// ---------------------------------------------------------------------------
// `GdiPlus.addPrivateFont` / `GdiPlus.getFontList`
// ---------------------------------------------------------------------------

/// Read `name` from the attached storage.
///
/// Only a missing entry is the reference's `cannot open:%1`
/// (`reference/cpp/plugins/layerex_draw/blend2d/LayerExDraw.cpp:94-95,125`).
/// Any other read failure is the reference's `ReadBuffer` raising the stream
/// error out of `addPrivateFont`
/// (`reference/cpp/core/tjs2/tjs.cpp:665-669`), so it is returned as itself.
fn read_font_file(ctx: &CompatCtx, name: &str) -> Result<Vec<u8>, String> {
    // SAFETY: `ctx` was resolved from the installed binding.
    let services = unsafe { ctx.services() };
    let Some(storage) = services.storage() else {
        return Err(format!("cannot open:{name}"));
    };
    // SAFETY: `attach_storage` guarantees the pointer stays valid.
    match unsafe { &*storage }.read(strip_file_media(name)) {
        Ok(bytes) => Ok(bytes),
        Err(StorageReadError::NotFound(_)) => Err(format!("cannot open:{name}")),
        Err(error) => Err(error.to_string()),
    }
}

/// `GdiPlus.addPrivateFont(fontFileName)`.
///
/// Reference `GdiPlus::addPrivateFont` (`reference/cpp/plugins/layerex_draw/
/// blend2d/LayerExDraw.cpp:93-126`): a missing placed path throws
/// `cannot open:%1`, a font the blend2d reader rejects throws
/// `blend2d cannot load:%1`, and every face of an accepted file is appended
/// to the private face list. The port parses the file through the L2
/// [`TextEngine`] so the same faces are reachable by family name.
fn register_private_font(ctx: &CompatCtx, name: &str) -> Result<(), String> {
    let bytes = read_font_file(ctx, name)?;
    let mut state = text_state(ctx);
    let service = crate::resource::text_service(ctx)?;
    let mut names = Vec::new();
    let mut index = 0u32;
    loop {
        match service.add_font(&bytes, index) {
            Ok(id) => {
                if let Some(family) = service.family_name(id)
                    && !family.is_empty()
                {
                    names.push(family.to_string());
                }
                index += 1;
            }
            Err(_) if index == 0 => return Err(format!("blend2d cannot load:{name}")),
            Err(_) => break,
        }
    }
    state.private_fonts.extend(names);
    Ok(())
}

/// `GdiPlus.addPrivateFont(fontFileName)` — reference arity 1
/// (`static void addPrivateFont(const tjs_char *)`,
/// `reference/cpp/plugins/layerex_draw/blend2d/LayerExDraw.hpp:780`).
pub(super) fn add_private_font(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error("GdiPlus.addPrivateFont requires 1 argument"));
    };
    let Ok((_resolved, ctx)) = super::bound(engine) else {
        return Err(engine_error(
            "GdiPlus.addPrivateFont: compat context is not bound",
        ));
    };
    let name = loose_string(first);
    register_private_font(&ctx, &name).map_err(engine_error)?;
    Ok(Variant::Void)
}

/// `GdiPlus.getFontList(privateOnly)`.
///
/// Reference `GdiPlus::getFontList` (`reference/cpp/plugins/layerex_draw/
/// blend2d/LayerExDraw.cpp:132-157`): the core font list when `privateOnly`
/// is false, then the private faces; empty names are skipped. The port's
/// core list is the [`ResourceResolver`] registered-face set (the same list
/// `Font.getList` reports).
pub(super) fn get_font_list(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error("GdiPlus.getFontList requires 1 argument"));
    };
    let Ok((resolved, ctx)) = super::bound(engine) else {
        return Err(engine_error(
            "GdiPlus.getFontList: compat context is not bound",
        ));
    };
    let private_only = variant_bool(first);
    let mut names = Vec::new();
    if !private_only {
        let mut resolver = crate::resource::resource_state(&ctx);
        names = resolver.face_names(&ctx);
    }
    {
        let state = text_state(&ctx);
        for name in &state.private_fonts {
            if !name.is_empty() {
                names.push(name.clone());
            }
        }
    }
    let values: Vec<TjsValue> = names.into_iter().map(TjsValue::String).collect();
    let array = crate::natives::construct::array_of(resolved.engine(), &values)
        .map_err(|error| engine_error(format!("GdiPlus.getFontList: {error}")))?;
    let handle = CHandle::new(Rc::new(resolved.engine().share()), array)?;
    Ok(Variant::Object(Closure::bound(Rc::new(handle))))
}
