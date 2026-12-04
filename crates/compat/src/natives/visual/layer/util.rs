//! Shared helpers for the `Layer` method submodules.
//!
//! These are the small marshalling / geometry / borrow routines every method
//! group needs. They live here (rather than in a process global) so the
//! `Layer` code stays a thin adapter over the L2 `engine_api::Scene`.
#![allow(unsafe_code)]

use crate::engine_api::InputState;
use crate::engine_api::layer_ops::RectI;
use crate::engine_api::{BitmapState, Scene};
use api::blend::BlendMode;
use tjs::vm::runtime::object::ObjectError;
use tjs::vm::runtime::variant::Variant;
use tjs::{RetainedValue, Tjs2Engine, TjsValue, VAL_REAL, VAL_STRING, VAL_VOID, Value};

use super::super::common::{VisualState, native_instance_id, scene_ref};
use crate::CompatCtx;
use crate::natives::system::{value_as_bool, value_as_i64};
use crate::script::{ScriptOptions, ScriptScope};

/// The subtree's content: the device composite when the device can draw it.
///
/// The device path is the fast one and the CPU composite is the exact one:
/// the device refuses a tree it cannot reproduce — a coverage plane, a
/// scaled image, a face whose alpha it stores differently — and the engine
/// draws that tree on the CPU instead. The refusal is a typed error, so the
/// fallback is a decision and not a silent approximation.
///
/// The composite itself is the engine's work: the engine owns the device and
/// runs the request before the frame is drawn, so the content the caller
/// names is filled when the frame reaches the screen.
///
/// `None` when the scene belongs to no engine: the caller composites the
/// tree on the CPU.
pub(super) fn device_subtree_content(scene: &mut Scene, root: u32) -> Option<u32> {
    if !scene.device_present {
        // A scene that belongs to no engine has no device: the CPU path
        // draws the tree.
        return None;
    }
    // The content's identity: the bitmap the composite writes into. The
    // engine draws the tree on the device, so the pixels are in the frame the
    // engine draws.
    let content = scene.subtree_content_id(root)?;
    scene.request_device_composite(root);
    Some(content)
}

/// A script argument read as a number or a flag.
///
/// A member body is written once and reaches it in either marshalling: the
/// callback ABI's [`Value`] or the class table's [`Variant`].
pub(super) trait Argument {
    /// TJS `AsInteger`.
    fn as_integer(&self) -> i64;

    /// TJS `AsReal`.
    fn as_real(&self) -> f64;

    /// TJS `operator bool`.
    fn as_flag(&self) -> bool;

    /// Whether the argument is TJS `void`.
    fn is_void(&self) -> bool;
}

impl Argument for Value {
    fn as_integer(&self) -> i64 {
        value_as_i64(self)
    }

    fn as_real(&self) -> f64 {
        match self.ty {
            tjs::VAL_INTEGER => self.integer as f64,
            VAL_REAL => self.real,
            VAL_STRING => crate::natives::system::tjs_string_to_real(
                &crate::native_util::value_as_string(self),
            ),
            _ => 0.0,
        }
    }

    fn as_flag(&self) -> bool {
        value_as_bool(self)
    }

    fn is_void(&self) -> bool {
        self.ty == VAL_VOID
    }
}

impl Argument for Variant {
    fn as_integer(&self) -> i64 {
        super::variant_integer(self)
    }

    fn as_real(&self) -> f64 {
        super::variant_real(self)
    }

    fn as_flag(&self) -> bool {
        super::variant_truthy(self)
    }

    fn is_void(&self) -> bool {
        matches!(self, Variant::Void)
    }
}

/// TJS `AsInteger` coercion with the reference's `tvtVoid` default.
pub(super) fn opt_i64<A: Argument>(a: &[A], index: usize, default: i64) -> i64 {
    match a.get(index) {
        Some(v) if !v.is_void() => v.as_integer(),
        _ => default,
    }
}

/// TJS numeric coercion.
///
/// Port of `tTJSVariant::AsReal`
/// (`reference/cpp/core/tjs2/tjsVariant.h:937-956`): integers and reals
/// convert directly, `void` is `0.0`, and a **string parses like a number**
/// (`String->ToReal()`, `tjsVariant.cpp:1006-1013` — the lexer's number
/// grammar followed by `TJSStringToReal`, so the leading numeric token wins
/// and trailing garbage is ignored). Objects would raise
/// `TJSThrowVariantConvertError` in the reference; this loose form keeps
/// returning `0.0`, mirroring [`crate::natives::system::value_as_i64`].
pub(super) fn value_as_f64<A: Argument>(v: &A) -> f64 {
    v.as_real()
}

/// TJS numeric coercion for a real-valued default.
pub(super) fn opt_f64<A: Argument>(a: &[A], index: usize, default: f64) -> f64 {
    match a.get(index) {
        Some(v) if !v.is_void() => v.as_real(),
        _ => default,
    }
}

/// TJS `operator bool` coercion with the reference's `tvtVoid` default.
pub(super) fn opt_bool<A: Argument>(a: &[A], index: usize, default: bool) -> bool {
    match a.get(index) {
        Some(v) if !v.is_void() => v.as_flag(),
        _ => default,
    }
}

/// Normalise a rectangle so `right >= left` and `bottom >= top`.
pub(super) fn normalize_rect(rect: RectI) -> RectI {
    let (mut left, mut top, mut right, mut bottom) = rect;
    if right < left {
        std::mem::swap(&mut left, &mut right);
    }
    if bottom < top {
        std::mem::swap(&mut top, &mut bottom);
    }
    (left, top, right, bottom)
}

/// Remap the sub-rectangle `src` from the `from` box into the `to` box,
/// preserving relative coordinates (used to trim a stretched source when the
/// destination is clipped).
pub(super) fn scale_rect(src: RectI, from: RectI, to: RectI) -> RectI {
    let fw = from.2 - from.0;
    let fh = from.3 - from.1;
    let sw = src.2 - src.0;
    let sh = src.3 - src.1;
    if fw == 0 || fh == 0 {
        return src;
    }
    let map_x = |x: i32| -> i32 {
        src.0
            .saturating_add((((x - from.0) as f64 * sw as f64) / fw as f64) as i32)
    };
    let map_y = |y: i32| -> i32 {
        src.1
            .saturating_add((((y - from.1) as f64 * sh as f64) / fh as f64) as i32)
    };
    (map_x(to.0), map_y(to.1), map_x(to.2), map_y(to.3))
}

/// Port of the reference `ClipDestPointAndSrcRect`: clip the destination
/// point `(dx, dy)` and the source rectangle against a destination clip
/// rectangle. Returns the adjusted `(dx, dy, src_rect)` or `None` when the
/// operation is fully clipped away.
pub(super) fn clip_dest_src(
    dx: i32,
    dy: i32,
    src: RectI,
    clip: RectI,
) -> Option<(i32, i32, RectI)> {
    let mut dx = dx;
    let mut dy = dy;
    let mut left = src.0;
    let mut top = src.1;
    let mut right = src.2;
    let mut bottom = src.3;

    let dest_right = dx.saturating_add(right - left);
    let dest_bottom = dy.saturating_add(bottom - top);

    if dx < clip.0 {
        left += clip.0 - dx;
        dx = clip.0;
    }
    if dest_right > clip.2 {
        right -= dest_right - clip.2;
    }
    if right <= left {
        return None;
    }
    if dy < clip.1 {
        top += clip.1 - dy;
        dy = clip.1;
    }
    if dest_bottom > clip.3 {
        bottom -= dest_bottom - clip.3;
    }
    if bottom <= top {
        return None;
    }
    Some((dx, dy, (left, top, right, bottom)))
}

/// The attached L2 input state, mutably.
pub(super) fn input_mut<'a>(ctx: &CompatCtx) -> Result<&'a mut InputState, String> {
    // SAFETY: the host keeps the attached input state alive for the binding's
    // lifetime and the VM is single-threaded (the documented `attach_input`
    // contract), so forming this reference is sound within the callback.
    let ptr = unsafe { ctx.services() }
        .input()
        .ok_or_else(|| "visual: no input state attached".to_string())?;
    // SAFETY: see above.
    Ok(unsafe { &mut *ptr })
}

/// The layer's `ClipRect` (or the whole image when unset) as a half-open
/// pixel rectangle the L2 operations take.
pub(super) fn layer_clip(scene: &Scene, layer_id: u32) -> RectI {
    scene
        .layer(layer_id)
        .map_or(crate::engine_api::layer_ops::clip_rect(None), |l| {
            crate::engine_api::layer_ops::clip_rect(l.clip)
        })
}

/// The layer's main image bitmap id, or a typed error when the layer has no
/// drawable image (the reference `TVPNotDrawableLayerType`).
pub(super) fn main_bitmap(scene: &mut Scene, layer_id: u32, method: &str) -> Result<u32, String> {
    let bitmap_id = scene
        .layer(layer_id)
        .and_then(|l| l.bitmap)
        .ok_or_else(|| format!("Layer.{method}: this layer has no main image"))?;
    // The image may still be decoding: the pixels are not there yet, and
    // every path that reads them waits for the decode.
    scene.resolve_bitmap(bitmap_id);
    let bitmap = scene
        .bitmap(bitmap_id)
        .ok_or_else(|| format!("Layer.{method}: this layer's image no longer exists"))?;
    bitmap_holds_pixels(bitmap, "main-image")
        .map_err(|error| format!("Layer.{method}: {error}"))?;
    Ok(bitmap_id)
}

/// The scene id of `value` when it is a native instance of `class` — the
/// strict object→class check the reference performs with
/// `TJS_NIS_GETINSTANCE` before any legacy member fallback
/// (`reference/cpp/core/visual/LayerIntf.cpp:8745-8752`). `None` for a
/// non-object, a plain script object or an instance of another class.
fn native_class_id(host: &Tjs2Engine, value: &Variant, class: &str) -> Result<Option<u32>, String> {
    let Some(object) = super::object_of(value) else {
        return Ok(None);
    };
    let retained = host.retain_rust_object(std::rc::Rc::clone(object))?;
    let RetainedValue::Object(retained) = retained else {
        return Ok(None);
    };
    native_instance_id(host, retained.raw_id(), &[class])
}

/// Resolve a `Layer` or `Bitmap` script argument to a scene bitmap id, plus
/// the source layer's generic blend when the argument is a `Layer` (needed
/// for the `omAuto` operation-mode default).
///
/// `layer_only` reproduces the reference split between
/// `TVPSpecifyLayer` (`pileRect`, `blendRect`, `piledCopy`, `stretchPile`,
/// `stretchBlend`, `affinePile`, `affineBlend` accept **only** a Layer
/// object) and `TVPSpecifyLayerOrBitmap` (`copyRect`, `operateRect`, … also
/// accept a `Bitmap`): a `Bitmap` argument for a Layer-only member is an
/// error, not a silent success.
pub(super) fn resolve_source_bitmap(
    ctx: &CompatCtx,
    host: &Tjs2Engine,
    value: &Variant,
    method: &str,
    layer_only: bool,
) -> Result<(u32, Option<BlendMode>), String> {
    // The reference resolves an object argument by native class, Layer first
    // and then Bitmap. The native-instance check runs before the legacy id
    // path so a Bitmap whose scene id collides with a Layer is never mistaken
    // for one.
    if let Some(layer_id) = native_class_id(host, value, "Layer")? {
        let scene = scene_ref(ctx)?;
        let layer = scene
            .layer(layer_id)
            .ok_or_else(|| format!("Layer.{method}: the source layer no longer exists"))?;
        let bitmap = layer
            .bitmap
            .ok_or_else(|| format!("Layer.{method}: the source layer has no main image"))?;
        return Ok((bitmap, Some(layer.blend)));
    }
    if let Some(bitmap_id) = native_class_id(host, value, "Bitmap")? {
        if layer_only {
            return Err(format!("Layer.{method}: the source must be a Layer object"));
        }
        let scene = scene_ref(ctx)?;
        if scene.bitmap(bitmap_id).is_none() {
            return Err(format!(
                "Layer.{method}: the source bitmap {bitmap_id} does not exist"
            ));
        }
        return Ok((bitmap_id, None));
    }
    // Legacy form: a numeric scene id.
    let id = match value {
        Variant::Integer(number) => *number,
        Variant::Real(number) => *number as i64,
        Variant::Object(_) => {
            return Err("expected a native Layer/Bitmap object".to_string());
        }
        Variant::Void | Variant::String(_) | Variant::Octet(_) => -1,
    };
    if id < 0 {
        return Err(format!(
            "Layer.{method}: the source is not a Layer or Bitmap object"
        ));
    }
    resolve_numeric_source(ctx, id as u32, method, layer_only)
}

/// The source a numeric scene id names: a layer's main image or a bitmap.
fn resolve_numeric_source(
    ctx: &CompatCtx,
    id: u32,
    method: &str,
    layer_only: bool,
) -> Result<(u32, Option<BlendMode>), String> {
    let is_layer = {
        // SAFETY: the caller resolved `ctx` from the installed binding.
        let services = unsafe { ctx.services() };
        let state = services.state::<VisualState>();
        state.objects.layers.contains_key(&id)
    };
    let scene = scene_ref(ctx)?;
    if is_layer || scene.layer(id).is_some() {
        let layer = scene
            .layer(id)
            .ok_or_else(|| format!("Layer.{method}: the source layer no longer exists"))?;
        let bitmap = layer
            .bitmap
            .ok_or_else(|| format!("Layer.{method}: the source layer has no main image"))?;
        return Ok((bitmap, Some(layer.blend)));
    }
    if layer_only {
        return Err(format!("Layer.{method}: the source must be a Layer object"));
    }
    if scene.bitmap(id).is_none() {
        return Err(format!(
            "Layer.{method}: the source bitmap {id} does not exist"
        ));
    }
    Ok((id, None))
}

/// Resolve a `Layer` script argument to its scene layer id; a `Bitmap` or
/// any other object is an error. `PiledCopy` needs the layer itself because
/// it reads the layer's composited subtree, not its bare MainImage.
pub(super) fn resolve_source_layer(
    ctx: &CompatCtx,
    host: &Tjs2Engine,
    value: &Variant,
    method: &str,
) -> Result<u32, String> {
    if let Some(layer_id) = native_class_id(host, value, "Layer")? {
        if scene_ref(ctx)?.layer(layer_id).is_none() {
            return Err(format!("Layer.{method}: the source layer no longer exists"));
        }
        return Ok(layer_id);
    }
    if native_class_id(host, value, "Bitmap")?.is_some() {
        return Err(format!("Layer.{method}: the source must be a Layer object"));
    }
    let id = match value {
        Variant::Integer(number) => *number,
        Variant::Real(number) => *number as i64,
        Variant::Object(_) => {
            return Err("expected a native Layer/Bitmap object".to_string());
        }
        Variant::Void | Variant::String(_) | Variant::Octet(_) => -1,
    };
    if id < 0 {
        return Err(format!(
            "Layer.{method}: the source is not a Layer or Bitmap object"
        ));
    }
    let id = id as u32;
    let is_layer = {
        // SAFETY: the caller resolved `ctx` from the installed binding.
        let services = unsafe { ctx.services() };
        let state = services.state::<VisualState>();
        state.objects.layers.contains_key(&id)
    };
    let scene = scene_ref(ctx)?;
    if is_layer || scene.layer(id).is_some() {
        if scene.layer(id).is_none() {
            return Err(format!("Layer.{method}: the source layer no longer exists"));
        }
        return Ok(id);
    }
    Err(format!("Layer.{method}: the source must be a Layer object"))
}

/// Borrow the destination and source bitmaps of an operation simultaneously
/// (`dst` and `src` may be the same bitmap, in which case the source is
/// snapshotted so the blend reads stable pixels).
pub(super) fn with_two_bitmaps<R>(
    scene: &mut Scene,
    dst_id: u32,
    src_id: u32,
    f: impl FnOnce(&mut BitmapState, &BitmapState) -> R,
) -> Result<R, String> {
    // Both images may still be decoding: a composite reads their pixels.
    scene.resolve_bitmap(dst_id);
    scene.resolve_bitmap(src_id);
    let Some(dst) = scene.bitmap(dst_id) else {
        return Err(format!(
            "Layer: the destination bitmap {dst_id} does not exist"
        ));
    };
    let Some(src) = scene.bitmap(src_id) else {
        return Err(format!("Layer: the source bitmap {src_id} does not exist"));
    };
    bitmap_holds_pixels(dst, "destination")?;
    bitmap_holds_pixels(src, "source")?;
    scene
        .with_two_bitmaps(dst_id, src_id, f)
        .ok_or_else(|| format!("Layer: the destination bitmap {dst_id} does not exist"))
}

/// Check that a bitmap whose decode has resolved actually holds a full RGBA
/// buffer before a CPU operation indexes it.
///
/// A failed blank allocation can leave the probed dimensions with no pixels;
/// the operation then has no source to read. The error is typed instead of a
/// silent transparent substitute, and the buffer is never indexed.
pub(super) fn bitmap_holds_pixels(bitmap: &BitmapState, role: &str) -> Result<(), String> {
    let expected = usize::try_from(bitmap.width)
        .ok()
        .zip(usize::try_from(bitmap.height).ok())
        .and_then(|(width, height)| width.checked_mul(height))
        .and_then(|pixels| pixels.checked_mul(4));
    if expected == Some(bitmap.rgba.len()) {
        return Ok(());
    }
    log::error!(
        "Layer: the {role} bitmap {} declares {}x{} pixels but holds {} bytes",
        bitmap.id,
        bitmap.width,
        bitmap.height,
        bitmap.rgba.len()
    );
    Err(format!(
        "Layer: the {role} image {} does not hold its pixels",
        bitmap.id
    ))
}

/// Map a source layer's generic [`BlendMode`] to the operation mode the
/// reference `GetOperationModeFromType` produces.
///
/// A `tTVPBlendOperationMode` shares the native `tTVPLayerType` numbering
/// (`omOpaque == ltOpaque == 1`, …), so the canonical native encoding of the
/// mode (see [`super::blend::to_native`]) *is* its operation mode.
pub(super) const fn operation_mode_from_layer_type(blend: BlendMode) -> i64 {
    super::blend::to_native(blend)
}

/// A `Rect` object carrying explicit `left`/`top`/`right`/`bottom` edges, or
/// TJS `void` when the operation produced no rectangle.
pub(super) fn rect_ltrb_variant(
    ctx: &CompatCtx,
    rect: Option<(i32, i32, i32, i32)>,
) -> Result<Variant, ObjectError> {
    let Some((left, top, right, bottom)) = rect else {
        return Ok(Variant::Void);
    };
    // SAFETY: `ctx` is only created for a bound, live engine.
    let host = unsafe { ctx.engine() };
    let object = match ScriptScope::new(host, ctx).evaluate(
        "new Rect()",
        "Layer.rect",
        ScriptOptions::default(),
    ) {
        Ok(RetainedValue::Object(object)) => object,
        Ok(RetainedValue::Value(_)) => {
            return Err(super::engine_error(
                "Layer: `new Rect()` did not return an object",
            ));
        }
        Err(error) => {
            return Err(super::engine_error(format!(
                "Layer: cannot create the result Rect: {error}"
            )));
        }
    };
    for (name, value) in [
        ("left", left),
        ("top", top),
        ("right", right),
        ("bottom", bottom),
    ] {
        host.set_member(object.raw_id(), name, &TjsValue::Integer(i64::from(value)))
            .map_err(|error| {
                super::engine_error(format!("Layer: cannot set the result Rect.{name}: {error}"))
            })?;
    }
    let duplicate = host.duplicate_retained(object.raw_id());
    duplicate
        .map_err(super::engine_error)
        .and_then(|value| super::detached_variant(host, value))
}
