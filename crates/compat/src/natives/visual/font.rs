//! The visual `Font` native class.
//!
//! # Text metrics
//!
//! `getTextWidth`/`getTextHeight`, the `getEsc*` rotation variants and
//! `getGlyphDrawRect` are backed by the L2 `engine_api::TextEngine`
//! (cosmic-text shaping); the width itself is the sum of the font's
//! per-character advances, so a measurement shapes nothing. A font mapped
//! with `mapPrerenderedFont` reads the `.tft` per-character `Inc` metrics
//! instead. A face is
//! resolved through the shared [`crate::resource::ResourceResolver`]: the
//! `System.addFont` registry, then the attached `engine_api::Storage` (the face
//! string read as a storage name), then the host's installed system fonts,
//! with the reference's default-face fallback for an unresolved name.
//! `defaultFaceName`/`getList` report the resolver's registered faces;
//! `doUserSelect` accepts its four arguments and returns `0`, matching the
//! reference's disabled host-selection call.
#![allow(unsafe_code)]

use std::any::Any;
use std::cell::RefCell;
use std::ffi::c_void;
use std::rc::Rc;

use crate::engine_api::FontState;
use crate::engine_api::{FontId, TextEngine, TextError, TextStyle};
use tjs::native_seam::{self, DropHook, MemberFn, NativeClass, NativeInstance, NativeObject};
use tjs::vm::runtime::bridge::{CHandle, retain_host_object, scope_global};
use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{DetachedValue, Tjs2Engine, TjsValue};

use super::common::{
    DEFAULT_FONT_COLOR, DEFAULT_FONT_FACE, DEFAULT_FONT_HEIGHT, VisualState, argb_to_rgba, bound,
    register_seam_class, scene_mut, scene_ref,
};
use crate::collections::Map;
use crate::natives::system::tjs_string_to_integer;
use crate::resource::{PrerenderedBody, PrerenderedKey};
use crate::{CompatCtx, CompatError};

/// `Font` payload: the scene font id. `owns_state` is true while this object
/// created the font itself (`new Font(...)`) and is false once it is bound to
/// a layer-owned font (the `Layer.font` wrapper).
#[derive(Default)]
struct FontInst {
    id: Option<u32>,
    /// Set by the native constructor (`super.Font(...)`). `font_create`
    /// already registered a default scene font, so the id alone cannot tell
    /// whether the constructor ran.
    attached: bool,
    owns_state: bool,
}

/// The scene id a `Font` payload carries — the reader behind the VM's
/// native-instance lookup (`native_instance_payload("Font")`), replacing
/// the removed `id` script member for engine call sites.
pub(super) fn font_seam_payload_id(payload: &dyn Any) -> Option<u32> {
    payload
        .downcast_ref::<RefCell<FontInst>>()?
        .try_borrow()
        .ok()?
        .id
}

fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

fn class_only() -> ObjectError {
    ObjectError::CallNotServed
}

fn variant_string(value: &Variant) -> String {
    match value {
        Variant::String(text) => text.to_string(),
        Variant::Integer(number) => number.to_string(),
        Variant::Real(number) => number.to_string(),
        Variant::Void | Variant::Object(_) | Variant::Octet(_) => String::new(),
    }
}

fn variant_bool(value: &Variant) -> bool {
    match value {
        Variant::Integer(number) => *number != 0,
        Variant::Real(number) => *number != 0.0,
        Variant::String(text) => tjs_string_to_integer(&text.to_string()) != 0,
        Variant::Void => false,
        Variant::Object(closure) if closure.is_null() => false,
        Variant::Object(_) | Variant::Octet(_) => true,
    }
}

fn variant_i64(value: &Variant) -> i64 {
    match value {
        Variant::Integer(number) => *number,
        Variant::Real(number) => *number as i64,
        Variant::String(text) => tjs_string_to_integer(&text.to_string()),
        Variant::Void | Variant::Object(_) | Variant::Octet(_) => 0,
    }
}

/// Explicit `Font` dispatch state, keyed by type inside
/// [`CompatServices::state`](crate::CompatServices::state).
///
/// * `face_is_file_name` is the per-font `Font.faceIsFileName` flag, keyed by
///   scene font id (the reference keeps it in `tTVPFont.Flags`).
/// * `rasterizer` is the active rasterizer index. Compat has exactly one
///   rasterizer, index `0` (the L1 `render` glyph rasterizer).
///
/// The shaping/layout engine, the face cache and the pre-rendered-font map
/// live in the shared [`crate::resource::ResourceResolver`].
#[derive(Default)]
struct FontMetricsState {
    face_is_file_name: Map<u32, bool>,
    rasterizer: i64,
}

/// Borrow the `Font` dispatch state.
fn font_state(ctx: &CompatCtx) -> std::cell::RefMut<'_, FontMetricsState> {
    // SAFETY: the caller resolved `ctx` from the installed binding.
    unsafe { ctx.services() }.state::<FontMetricsState>()
}

/// The font fields the measurement methods need, copied out of the scene so
/// the scene borrow is released before the text engine runs.
pub(crate) struct MeasuredFont {
    pub(crate) face: String,
    pub(crate) size_px: f32,
    pub(crate) height: i32,
    pub(crate) bold: bool,
    pub(crate) italic: bool,
    pub(crate) angle: f64,
}

/// Read the measured font fields from the scene for `inst`.
fn measured_font(engine: *mut c_void, inst: &FontInst) -> Result<MeasuredFont, String> {
    with_font_read(engine, inst, |f| MeasuredFont {
        face: f.face.clone(),
        size_px: f.height.unsigned_abs() as f32,
        height: f.height.unsigned_abs() as i32,
        bold: f.bold,
        italic: f.italic,
        angle: f.angle,
    })
}

/// The pre-rendered-font map key for this `Font` instance.
fn font_prerendered_key(engine: *mut c_void, inst: &FontInst) -> Result<PrerenderedKey, String> {
    let font = measured_font(engine, inst)?;
    Ok(PrerenderedKey {
        face: font.face,
        height: font.height,
        bold: font.bold,
        italic: font.italic,
        angle: font.angle.round() as i32,
    })
}

/// Measure `text` with the instance's face/size/style and return
/// `(width, height, angle)`.
///
/// A mapped pre-rendered font supplies the width (the sum of its `Inc`
/// values) and the height (`abs(Font.Height)`); the reference's
/// `getTextWidth`/`getTextHeight` are otherwise the rasterizer's
/// per-character advance sum
/// and `abs(Font.Height)` (`reference/cpp/core/visual/LayerIntf.cpp:11702-11731`,
/// `reference/cpp/core/visual/impl/LayerBitmapImpl.cpp:1435-1473`). The angle
/// is returned unchanged for the `getEsc*` callers, which apply the rotation.
fn measure_text(
    engine: *mut c_void,
    inst: &FontInst,
    text: &str,
) -> Result<(f64, f64, f64), String> {
    let font = measured_font(engine, inst)?;
    // The reference only consults the pre-rendered font through a layer-bound
    // font; a standalone `new Font()` measures directly
    // (`reference/cpp/core/visual/LayerIntf.cpp:11716-11731`). `owns_state`
    // is true for `new Font()` and false for the `Layer.font` wrapper.
    let (width, height) = measure_text_with(engine, &font, text, !inst.owns_state, "Font")?;
    Ok((width, f64::from(height), font.angle))
}

/// Measure `text` with the copied font fields, optionally consulting the
/// mapped pre-rendered font.
///
/// `error_prefix` names the caller in the measurement error, so the
/// `Font` and `Layer` measurement methods keep their own messages.
fn measure_text_with(
    engine: *mut c_void,
    font: &MeasuredFont,
    text: &str,
    use_prerendered: bool,
    error_prefix: &str,
) -> Result<(f64, i32), String> {
    let (_resolved, ctx) = bound(engine)?;
    let resolver = crate::resource::resource_state(&ctx);
    let service = crate::resource::text_service(&ctx)?;
    let id = crate::resource::resolve_face(&ctx, service, &font.face)?;
    let mut style = TextStyle::new(font.size_px);
    style.bold = font.bold;
    style.italic = font.italic;
    let key = PrerenderedKey {
        face: font.face.clone(),
        height: font.height,
        bold: font.bold,
        italic: font.italic,
        angle: font.angle.round() as i32,
    };
    if use_prerendered && let Some(prerendered) = resolver.prerendered_for(&key) {
        let body = prerendered.ensure_body()?;
        let width = prerendered_text_width(service, id, &body, text, &style)
            .map_err(|error| format!("{error_prefix}: text layout failed: {error}"))?;
        return Ok((width, font.height));
    }
    // The face and the size are checked first, so an unusable one is still
    // reported. The width comes from the font's metrics, one character at a
    // time: nothing is shaped and nothing is rasterized. The error text is
    // script visible, so it keeps the wording it has.
    service
        .validate_text(id, &style)
        .map_err(|error| format!("{error_prefix}: text layout failed: {error}"))?;
    let width = service
        .measure_text(id, text, &style)
        .map_err(|error| format!("{error_prefix}: text measurement failed: {error}"))?;
    Ok((width, font.height))
}

/// Measure `text` with a layer's font fields (`Layer.getTextWidth` /
/// `Layer.getTextHeight`).
///
/// The width is the mapped pre-rendered `Inc` sum when the font has a mapping,
/// otherwise the rasterizer advance sum; the height is the absolute font
/// height.
pub(crate) fn measure_layer_text(
    engine: *mut c_void,
    font: &MeasuredFont,
    text: &str,
    method: &str,
) -> Result<(i32, i32), String> {
    let (width, height) = measure_text_with(engine, font, text, true, method)?;
    Ok((width.round() as i32, height))
}

/// The pre-rendered text width: the sum of each UTF-16 unit's `Inc`, falling
/// back to the rasterizer advance for a unit the `.tft` does not carry
/// (`reference/cpp/core/visual/impl/LayerBitmapImpl.cpp:1435-1473`).
fn prerendered_text_width(
    engine: &mut TextEngine,
    font: FontId,
    body: &PrerenderedBody,
    text: &str,
    style: &TextStyle,
) -> Result<f64, TextError> {
    let mut width: i64 = 0;
    for unit in text.encode_utf16() {
        if let Some(item) = body.find_code_unit(unit) {
            width = width.saturating_add(i64::from(item.inc));
        } else if let Some(ch) = char::from_u32(u32::from(unit)) {
            width = width.saturating_add(engine.measure_code_unit(font, ch, style)?.round() as i64);
        }
    }
    Ok(width as f64)
}

/// The reference's rotation conversion: the font angle is in tenths of a
/// degree, so `angle * PI / 1800` radians.
fn angle_radians(angle_tenths: f64) -> f64 {
    angle_tenths * std::f64::consts::PI / 1800.0
}

// ---------------------------------------------------------------------------
// Font
// ---------------------------------------------------------------------------

fn font_create_default(engine: *mut c_void) -> FontInst {
    // The reference's `CreateNativeInstance` returns a font whose fields are
    // usable; `Construct` only binds it to a layer or resets it to the default
    // font. A script subclass may touch a member before `super.Font(...)`, so
    // the scene font exists from creation.
    let mut inst = FontInst::default();
    if let Ok((_resolved, ctx)) = bound(engine)
        && let Ok(scene) = scene_mut(&ctx)
    {
        let id = scene.add_font(
            DEFAULT_FONT_FACE.to_string(),
            DEFAULT_FONT_HEIGHT,
            argb_to_rgba(DEFAULT_FONT_COLOR),
        );
        inst.id = Some(id);
        inst.owns_state = true;
    }
    inst
}

fn font_cleanup(engine: *mut c_void) -> DropHook<FontInst> {
    Rc::new(move |inst: &mut FontInst| {
        if let (Some(id), Ok((_resolved, ctx))) = (inst.id, bound(engine)) {
            // SAFETY: the caller resolved `ctx` from the installed binding.
            let services = unsafe { ctx.services() };
            services
                .state::<FontMetricsState>()
                .face_is_file_name
                .remove(&id);
            if inst.owns_state
                && let Some(scene) = services.scene()
            {
                // SAFETY: the scene is live for the binding's lifetime.
                let scene = unsafe { &mut *scene };
                scene.fonts.retain(|font| font.id != id);
            }
        }
    })
}

/// `Font([face, height, color])` — create a font and return its id.
fn font_ctor(
    engine: *mut c_void,
    inst: &mut FontInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Ok((_resolved, ctx)) = bound(engine) else {
        return Err(engine_error("Font: compat context is not bound"));
    };
    let face = arguments
        .first()
        .and_then(|v| match v {
            Variant::String(text) => Some(text.to_string()),
            _ => None,
        })
        .unwrap_or_else(|| DEFAULT_FONT_FACE.to_string());
    let height = arguments
        .get(1)
        .map(variant_i64)
        .unwrap_or(i64::from(DEFAULT_FONT_HEIGHT))
        .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    // A negative height is normalized to positive (`SetFontHeight`,
    // `reference/cpp/core/visual/LayerIntf.cpp:5962-5969`).
    let height = height.saturating_abs();
    let color = arguments
        .get(2)
        .map(variant_i64)
        .unwrap_or(DEFAULT_FONT_COLOR);
    if inst.attached {
        return Err(engine_error("Font: this font is already constructed"));
    }
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    let id = match inst.id {
        Some(id) if scene.font(id).is_some() => {
            scene.reset_font(id, face, height, argb_to_rgba(color));
            id
        }
        _ => {
            let id = scene.add_font(face, height, argb_to_rgba(color));
            inst.id = Some(id);
            inst.owns_state = true;
            id
        }
    };
    inst.attached = true;
    Ok(Variant::Integer(i64::from(id)))
}

/// Create a `Font` wrapper bound to a layer-owned scene font id.
pub(super) fn create_bound_font(
    host: &Tjs2Engine,
    ctx: &CompatCtx,
    font_id: u32,
) -> Result<(Variant, DetachedValue), ObjectError> {
    // SAFETY: `ctx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    let class = services
        .state::<VisualState>()
        .seam_classes
        .get("Font")
        .and_then(std::rc::Weak::upgrade)
        .ok_or_else(|| engine_error("Font: class is not registered"))?;
    let raw = host.raw() as *mut c_void;
    let instance = NativeInstance::with_drop(
        &class,
        "Font",
        FontInst {
            id: Some(font_id),
            attached: false,
            owns_state: false,
        },
        Some(font_cleanup(raw)),
    );
    let receiver: Rc<dyn Dispatch> = instance.clone();
    let retained = retain_host_object(host, &receiver, &services.script_globals())?;
    Ok((Variant::Object(Closure::bound(receiver)), retained))
}

// --- Font properties -------------------------------------------------------

/// Read a font field from the scene.
fn with_font_read<R>(
    engine: *mut c_void,
    inst: &FontInst,
    f: impl FnOnce(&FontState) -> R,
) -> Result<R, String> {
    let id = inst
        .id
        .ok_or_else(|| "Font: this font is not constructed".to_string())?;
    let (_resolved, ctx) = bound(engine)?;
    let scene = scene_ref(&ctx)?;
    scene
        .font(id)
        .map(f)
        .ok_or_else(|| "Font: font no longer exists".to_string())
}

/// Mutate a font field in the scene.
fn with_font_write(
    engine: *mut c_void,
    inst: &FontInst,
    f: impl FnOnce(&mut FontState),
) -> Result<(), String> {
    let id = inst
        .id
        .ok_or_else(|| "Font: this font is not constructed".to_string())?;
    let (_resolved, ctx) = bound(engine)?;
    let scene = scene_mut(&ctx)?;
    let font = scene
        .fonts
        .iter_mut()
        .find(|font| font.id == id)
        .ok_or_else(|| "Font: font no longer exists".to_string())?;
    f(font);
    Ok(())
}

fn font_int_prop(
    engine: *mut c_void,
    getter: fn(&FontState) -> i64,
    setter: fn(&mut FontState, &Variant),
) -> MemberFn {
    native_seam::property::<FontInst>(
        move |inst| {
            let value = with_font_read(engine, inst, getter).map_err(engine_error)?;
            Ok(Variant::Integer(value))
        },
        Some(move |inst: &mut FontInst, value: &Variant| {
            with_font_write(engine, inst, |font| setter(font, value)).map_err(engine_error)?;
            Ok(Variant::Void)
        }),
        class_only,
    )
}

/// Normalize an angle in tenths of a degree to `0..3600`, the reference's
/// `SetFontAngle` (`reference/cpp/core/visual/LayerIntf.cpp:5975-5988`).
fn normalize_angle(angle: i64) -> i64 {
    angle.rem_euclid(3600)
}

/// `font.faceIsFileName` (get) — the reference stores it in `Font.Flags`
/// (`tTJSNI_Font::GetFontFaceIsFileName`,
/// `reference/cpp/core/visual/LayerIntf.cpp:11688-11693`).
fn font_face_is_file_name_get(
    engine: *mut c_void,
    inst: &FontInst,
) -> Result<Variant, ObjectError> {
    let Some(id) = inst.id else {
        return Err(engine_error(
            "Font.faceIsFileName: this font is not constructed",
        ));
    };
    let Ok((_resolved, ctx)) = bound(engine) else {
        return Err(engine_error(
            "Font.faceIsFileName: compat context is not bound",
        ));
    };
    let flag = font_state(&ctx)
        .face_is_file_name
        .get(&id)
        .copied()
        .unwrap_or(false);
    Ok(Variant::Integer(i64::from(flag)))
}

/// `font.faceIsFileName` (set) — see [`font_face_is_file_name_get`].
fn font_face_is_file_name_set(
    engine: *mut c_void,
    inst: &mut FontInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let Some(id) = inst.id else {
        return Err(engine_error(
            "Font.faceIsFileName: this font is not constructed",
        ));
    };
    let Ok((_resolved, ctx)) = bound(engine) else {
        return Err(engine_error(
            "Font.faceIsFileName: compat context is not bound",
        ));
    };
    font_state(&ctx)
        .face_is_file_name
        .insert(id, variant_bool(value));
    Ok(Variant::Void)
}

/// `font.face`.
fn font_face_get(engine: *mut c_void, inst: &FontInst) -> Result<Variant, ObjectError> {
    let face = with_font_read(engine, inst, |f| f.face.clone()).map_err(engine_error)?;
    Ok(Variant::String(TjsString::from(face)))
}

fn font_face_set(
    engine: *mut c_void,
    inst: &mut FontInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let text = variant_string(value);
    with_font_write(engine, inst, |f| f.face = text).map_err(engine_error)?;
    Ok(Variant::Void)
}

// --- Font text metrics -----------------------------------------------------

/// `font.getTextWidth(text)` — the pre-rendered `Inc` sum or shaped width in
/// pixels.
fn font_get_text_width(
    engine: *mut c_void,
    inst: &FontInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error("Font.getTextWidth requires a string argument"));
    };
    let text = variant_string(first);
    let (width, _, _) = measure_text(engine, inst, &text).map_err(engine_error)?;
    Ok(Variant::Integer(width.round() as i64))
}

/// `font.getTextHeight(text)` — `abs(Font.Height)` in pixels
/// (`reference/cpp/core/visual/LayerIntf.cpp:11724-11731`).
fn font_get_text_height(
    engine: *mut c_void,
    inst: &FontInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.is_empty() {
        return Err(engine_error(
            "Font.getTextHeight requires a string argument",
        ));
    }
    let standalone = inst.owns_state;
    let height = with_font_read(engine, inst, |font| {
        i32::try_from(font.height.unsigned_abs())
            .map_err(|_| "Font.getTextHeight: the font height is out of range".to_string())
    })
    .map_err(engine_error)?
    .map_err(engine_error)?;
    if !standalone {
        let font = measured_font(engine, inst).map_err(engine_error)?;
        let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
        let mut resolver = crate::resource::resource_state(&ctx);
        resolver
            .resolve_face(&ctx, &font.face)
            .map_err(engine_error)?;
    }
    Ok(Variant::Integer(i64::from(height)))
}

/// `font.getEscWidthX(text)` — the text width projected onto the x axis.
fn font_get_esc_width_x(
    engine: *mut c_void,
    inst: &FontInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error("Font.getEscWidthX requires a string argument"));
    };
    let text = variant_string(first);
    let (width, _, angle) = measure_text(engine, inst, &text).map_err(engine_error)?;
    Ok(Variant::Real(angle_radians(angle).cos() * width))
}

/// `font.getEscWidthY(text)` — the text width projected onto the y axis.
fn font_get_esc_width_y(
    engine: *mut c_void,
    inst: &FontInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error("Font.getEscWidthY requires a string argument"));
    };
    let text = variant_string(first);
    let (width, _, angle) = measure_text(engine, inst, &text).map_err(engine_error)?;
    Ok(Variant::Real(angle_radians(angle).sin() * -width))
}

/// `font.getEscHeightX(text)` — the text height projected onto the x axis.
fn font_get_esc_height_x(
    engine: *mut c_void,
    inst: &FontInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error(
            "Font.getEscHeightX requires a string argument",
        ));
    };
    let text = variant_string(first);
    let (_, height, angle) = measure_text(engine, inst, &text).map_err(engine_error)?;
    Ok(Variant::Real(angle_radians(angle).sin() * height))
}

/// `font.getEscHeightY(text)` — the text height projected onto the y axis.
fn font_get_esc_height_y(
    engine: *mut c_void,
    inst: &FontInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error(
            "Font.getEscHeightY requires a string argument",
        ));
    };
    let text = variant_string(first);
    let (_, height, angle) = measure_text(engine, inst, &text).map_err(engine_error)?;
    Ok(Variant::Real(angle_radians(angle).cos() * height))
}

/// `font.getGlyphDrawRect(text)` — the rasterized glyphs' bounding rectangle
/// in the text's local coordinate space.
fn font_get_glyph_draw_rect(
    engine: *mut c_void,
    inst: &FontInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error(
            "Font.getGlyphDrawRect requires a string argument",
        ));
    };
    let text = variant_string(first);
    let font = measured_font(engine, inst).map_err(engine_error)?;
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let rect = {
        let service = crate::resource::text_service(&ctx).map_err(engine_error)?;
        let id = crate::resource::resolve_face(&ctx, service, &font.face).map_err(engine_error)?;
        let mut style = TextStyle::new(font.size_px);
        style.bold = font.bold;
        style.italic = font.italic;
        service
            .glyph_draw_rect(id, &text, &style, None)
            .map_err(|error| engine_error(format!("Font.getGlyphDrawRect: {error}")))?
    };
    glyph_rect_variant(&ctx, rect.unwrap_or((0, 0, 0, 0)))
}

/// `font.doUserSelect(flags, caption, prompt, samplestring)` — the reference
/// reads the four arguments, disables the host font-selection call with
/// `#if 0`, and returns `0` without touching the font
/// (`reference/cpp/core/visual/LayerIntf.cpp:11931-11956`).
fn font_do_user_select(arguments: &[Variant]) -> Result<Variant, ObjectError> {
    if arguments.len() < 4 {
        return Err(engine_error(
            "Font.doUserSelect requires flags, caption, prompt and samplestring",
        ));
    }
    Ok(Variant::Integer(0))
}

/// `font.getList(flags)` — the registered face family names as a TJS array
/// (reference `LayerIntf.cpp:11958-11985`).
fn font_get_list(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    if arguments.is_empty() {
        return Err(engine_error("Font.getList requires a flags argument"));
    }
    let (resolved, ctx) = bound(engine).map_err(engine_error)?;
    let names = {
        let mut resolver = crate::resource::resource_state(&ctx);
        resolver.face_names(&ctx)
    };
    let values: Vec<TjsValue> = names.into_iter().map(TjsValue::String).collect();
    let array = crate::natives::construct::array_of(resolved.engine(), &values)
        .map_err(|error| engine_error(format!("Font.getList: {error}")))?;
    let handle = CHandle::new(Rc::new(resolved.engine().share()), array)?;
    Ok(Variant::Object(Closure::bound(Rc::new(handle))))
}

/// `font.mapPrerenderedFont(storage)` — load the storage and map this font
/// value to it. A missing or malformed storage raises, matching the reference
/// `tTJSNI_Font::MapPrerenderedFont` → `TVPMapPrerenderedFont`
/// (`reference/cpp/core/visual/LayerIntf.cpp:11790-11796`).
fn font_map_prerendered_font(
    engine: *mut c_void,
    inst: &FontInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error(
            "Font.mapPrerenderedFont requires a storage argument",
        ));
    };
    let storage = variant_string(first);
    if inst.id.is_none() {
        return Err(engine_error(
            "Font.mapPrerenderedFont: this font is not constructed",
        ));
    }
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let _timing = crate::natives::NativeTimer::start(services, "Font.mapPrerenderedFont");
    let key = font_prerendered_key(engine, inst).map_err(engine_error)?;
    let mut resolver = crate::resource::resource_state(&ctx);
    resolver
        .map_prerendered(&ctx, key, &storage)
        .map_err(engine_error)?;
    Ok(Variant::Void)
}

/// `font.unmapPrerenderedFont()` — drop the prerendered-font registration.
fn font_unmap_prerendered_font(
    engine: *mut c_void,
    inst: &FontInst,
) -> Result<Variant, ObjectError> {
    if inst.id.is_none() {
        return Err(engine_error(
            "Font.unmapPrerenderedFont: this font is not constructed",
        ));
    }
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let key = font_prerendered_key(engine, inst).map_err(engine_error)?;
    crate::resource::resource_state(&ctx).unmap_prerendered(&key);
    Ok(Variant::Void)
}

// --- Font static members ---------------------------------------------------

/// Marshal a glyph bounding rectangle into a fresh `Rect` object.
fn glyph_rect_variant(ctx: &CompatCtx, rect: (i32, i32, i32, i32)) -> Result<Variant, ObjectError> {
    // SAFETY: `ctx` is only created for a bound, live engine.
    let globals = unsafe { ctx.services() }.script_globals();
    let scope = scope_global(&globals)
        .ok_or_else(|| engine_error("Font.getGlyphDrawRect: script scope is not installed"))?;
    let Variant::Object(rect_class) = scope.prop_get(
        &TjsString::from("Rect"),
        tjs::vm::runtime::object::MemberFlags::default(),
        None,
    )?
    else {
        return Err(engine_error("Font.getGlyphDrawRect: Rect is not a class"));
    };
    let Some(rect_obj) = rect_class.object() else {
        return Err(engine_error("Font.getGlyphDrawRect: Rect is null"));
    };
    let (left, top, right, bottom) = rect;
    rect_obj.create_new(
        &TjsString::new(),
        Some(&[
            Variant::Integer(i64::from(left)),
            Variant::Integer(i64::from(top)),
            Variant::Integer(i64::from(right)),
            Variant::Integer(i64::from(bottom)),
        ]),
        Some(rect_obj.as_ref()),
    )
}

/// `Font.rasterizer` (get) — the active rasterizer index.
fn font_rasterizer_get(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    Ok(Variant::Integer(font_state(&ctx).rasterizer))
}

/// `Font.rasterizer` (set) — only index `0`, the single L1 `render`
/// rasterizer, is available; anything else is a typed error.
fn font_rasterizer_set(engine: *mut c_void, value: &Variant) -> Result<Variant, ObjectError> {
    let index = variant_i64(value);
    if index != 0 {
        return Err(engine_error(
            "Font.rasterizer: only rasterizer 0 (the platform render rasterizer) is available",
        ));
    }
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    font_state(&ctx).rasterizer = index;
    Ok(Variant::Void)
}

/// `Font.defaultFaceName` (get) — the default face name, or the empty string
/// when no face is registered (reference `LayerIntf.cpp:12177`).
fn font_default_face_name_get(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let name = {
        let mut resolver = crate::resource::resource_state(&ctx);
        resolver.default_face_name(&ctx)
    };
    Ok(Variant::String(TjsString::from(name)))
}

fn payload_cell(instance: &dyn NativeObject) -> Result<&RefCell<FontInst>, ObjectError> {
    instance
        .payload()
        .downcast_ref::<RefCell<FontInst>>()
        .ok_or_else(|| engine_error("Font: invalid native instance"))
}

fn font_class(engine: *mut c_void) -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        (
            "Font",
            native_seam::instance::<FontInst>(|_inst, _arguments, _objthis| Ok(Variant::Void)),
        ),
        (
            "getTextWidth",
            native_seam::instance::<FontInst>(move |inst, arguments, _objthis| {
                font_get_text_width(engine, inst, arguments)
            }),
        ),
        (
            "getTextHeight",
            native_seam::instance::<FontInst>(move |inst, arguments, _objthis| {
                font_get_text_height(engine, inst, arguments)
            }),
        ),
        (
            "getEscWidthX",
            native_seam::instance::<FontInst>(move |inst, arguments, _objthis| {
                font_get_esc_width_x(engine, inst, arguments)
            }),
        ),
        (
            "getEscWidthY",
            native_seam::instance::<FontInst>(move |inst, arguments, _objthis| {
                font_get_esc_width_y(engine, inst, arguments)
            }),
        ),
        (
            "getEscHeightX",
            native_seam::instance::<FontInst>(move |inst, arguments, _objthis| {
                font_get_esc_height_x(engine, inst, arguments)
            }),
        ),
        (
            "getEscHeightY",
            native_seam::instance::<FontInst>(move |inst, arguments, _objthis| {
                font_get_esc_height_y(engine, inst, arguments)
            }),
        ),
        (
            "getGlyphDrawRect",
            native_seam::instance::<FontInst>(move |inst, arguments, _objthis| {
                font_get_glyph_draw_rect(engine, inst, arguments)
            }),
        ),
        (
            "doUserSelect",
            native_seam::instance::<FontInst>(move |_inst, arguments, _objthis| {
                font_do_user_select(arguments)
            }),
        ),
        (
            "getList",
            native_seam::instance::<FontInst>(move |_inst, arguments, _objthis| {
                font_get_list(engine, arguments)
            }),
        ),
        (
            "mapPrerenderedFont",
            native_seam::instance::<FontInst>(move |inst, arguments, _objthis| {
                font_map_prerendered_font(engine, inst, arguments)
            }),
        ),
        (
            "unmapPrerenderedFont",
            native_seam::instance::<FontInst>(move |inst, _arguments, _objthis| {
                font_unmap_prerendered_font(engine, inst)
            }),
        ),
        (
            "face",
            native_seam::property::<FontInst>(
                move |inst| font_face_get(engine, inst),
                Some(move |inst: &mut FontInst, value: &Variant| {
                    font_face_set(engine, inst, value)
                }),
                class_only,
            ),
        ),
        (
            "height",
            font_int_prop(
                engine,
                |f: &FontState| i64::from(f.height),
                |f: &mut FontState, v: &Variant| {
                    let height =
                        variant_i64(v).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
                    f.height = height.saturating_abs();
                },
            ),
        ),
        (
            "bold",
            font_int_prop(
                engine,
                |f: &FontState| i64::from(f.bold),
                |f: &mut FontState, v: &Variant| f.bold = variant_bool(v),
            ),
        ),
        (
            "italic",
            font_int_prop(
                engine,
                |f: &FontState| i64::from(f.italic),
                |f: &mut FontState, v: &Variant| f.italic = variant_bool(v),
            ),
        ),
        (
            "strikeout",
            font_int_prop(
                engine,
                |f: &FontState| i64::from(f.strikeout),
                |f: &mut FontState, v: &Variant| f.strikeout = variant_bool(v),
            ),
        ),
        (
            "underline",
            font_int_prop(
                engine,
                |f: &FontState| i64::from(f.underline),
                |f: &mut FontState, v: &Variant| f.underline = variant_bool(v),
            ),
        ),
        (
            "angle",
            font_int_prop(
                engine,
                |f: &FontState| f.angle.round() as i64,
                |f: &mut FontState, v: &Variant| f.angle = normalize_angle(variant_i64(v)) as f64,
            ),
        ),
        (
            "faceIsFileName",
            native_seam::property::<FontInst>(
                move |inst| font_face_is_file_name_get(engine, inst),
                Some(move |inst: &mut FontInst, value: &Variant| {
                    font_face_is_file_name_set(engine, inst, value)
                }),
                class_only,
            ),
        ),
        (
            "rasterizer",
            native_seam::class_property(
                move || font_rasterizer_get(engine),
                Some(move |value: &Variant| font_rasterizer_set(engine, value)),
            ),
        ),
        (
            "defaultFaceName",
            native_seam::class_property(
                move || font_default_face_name_get(engine),
                Some(move |_value: &Variant| Ok(Variant::Void)),
            ),
        ),
        ("finalize", native_seam::finalizer()),
    ];
    let class = NativeClass::new(
        "Font",
        Rc::new(()),
        table,
        Some(Rc::new(move |class, arguments| {
            let instance = NativeInstance::with_drop(
                class,
                "Font",
                font_create_default(engine),
                Some(font_cleanup(engine)),
            );
            let receiver: Rc<dyn Dispatch> = instance.clone();
            {
                let cell = payload_cell(instance.as_ref())?;
                let mut payload = cell.borrow_mut();
                font_ctor(engine, &mut payload, arguments)?;
            }
            native_seam::class_named_constructor(class, &receiver, |_arguments| Ok(()))?;
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    );
    class.set_base_constructor(move |class, receiver| {
        let instance = NativeInstance::with_drop(
            class,
            "Font",
            font_create_default(engine),
            Some(font_cleanup(engine)),
        );
        let native: Rc<dyn NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        class.install_named_constructor(receiver, move |arguments, instance| {
            let cell = payload_cell(instance.as_ref())?;
            let mut payload = cell.borrow_mut();
            font_ctor(engine, &mut payload, arguments)
        })?;
        Ok(Some(instance))
    });
    class
}

pub(super) fn register_font_class(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let engine = unsafe { ctx.engine() }.raw() as *mut c_void;
    register_seam_class(ctx, font_class(engine))
}
