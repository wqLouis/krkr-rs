//! The `layerExDraw` plugin family: the `GdiPlus` namespace and the
//! `Layer.draw*` / `perspectiveCopy` / movie members.
//!
//! Behavioral references:
//!
//! * `reference/cpp/plugins/layerExPerspective.cpp` — `perspectiveCopy`,
//!   attached to `Layer`.
//! * `reference/cpp/plugins/layerExMovie.cpp` — the movie members
//!   (`openMovie`/`startMovie`/`stopMovie`/`isPlayingMovie` plus the
//!   `onStartMovie`/`onStopMovie`/`onUpdateMovie` callbacks), attached to
//!   `Layer`.
//! * `reference/cpp/plugins/layerex_draw/` — the GDI+ `GdiPlus` namespace
//!   (`PointF`/`RectF`/`Image`/`Matrix`/`Path`/`Font`/`Appearance` value
//!   types and the `Layer.draw*` / transform / record members).
//!
//! `layerExBase` is an internal native-instance base and is not a TJS class
//! (`reference/cpp/plugins/layerExPerspective.cpp:255-296`); `LayerExMovie`
//! and `LayerExPerspective` are likewise not classes, only `Layer` member
//! sets. The port composes the L2 `engine_api::layer_ops` /
//! `engine_api::raster` primitives for the pixel work and the L2
//! `engine_api::Scene` / `engine_api::LayerState` for layer state; the extension
//! owns only the dispatch state that has no home in L2 (the movie playback
//! slots and the per-layer draw transform/record state), kept in
//! [`CompatServices::state`](crate::CompatServices::state) rather than in a
//! process global.
#![allow(unsafe_code)]

mod appearance;
mod draw;
mod font;
mod gdiplus;
mod geom;
mod image;
mod matrix;
mod movie;
mod path;
mod perspective;
mod record;

use std::ffi::c_void;
use std::rc::Rc;

use crate::engine_api::Scene;
use tjs::vm::runtime::bridge::CHandle;
use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{DetachedValue, RetainedValue, Tjs2Engine};

use crate::binding;
use crate::natives::system::resolve;
use crate::script::{ScriptOptions, ScriptScope};
use crate::{CompatCtx, CompatError};

pub use crate::natives::video::VideoSource;
pub use movie::{movie_poll, set_movie_source};

/// Drop every piece of per-layer state this plugin keeps for `id`.
///
/// The layer's invalidate and destroy hooks call this, so no transform,
/// recording or movie playback state outlives the layer.
pub(crate) fn forget_layer(ctx: &CompatCtx, id: u32) {
    movie::forget_layer(ctx, id);
    draw::forget_layer(ctx, id);
}

/// Resolve the installed engine → context binding for a native callback.
pub(super) fn bound(
    engine: *mut c_void,
) -> Result<(crate::natives::system::EngineBinding, CompatCtx), String> {
    let resolved =
        resolve(engine).ok_or_else(|| "LayerEx: compat context is not bound".to_string())?;
    let ctx = resolved.ctx();
    Ok((resolved, ctx))
}

/// The attached L2 scene, mutably.
pub(super) fn scene_mut<'a>(ctx: &CompatCtx) -> Result<&'a mut Scene, String> {
    // SAFETY: the host keeps the attached scene alive for the binding's
    // lifetime and the VM is single-threaded.
    let ptr = unsafe { ctx.services() }
        .scene()
        .ok_or_else(|| "LayerEx: no scene attached".to_string())?;
    // SAFETY: see above.
    Ok(unsafe { &mut *ptr })
}

/// The attached L2 scene, shared.
pub(super) fn scene_ref<'a>(ctx: &CompatCtx) -> Result<&'a Scene, String> {
    // SAFETY: see [`scene_mut`].
    let ptr = unsafe { ctx.services() }
        .scene()
        .ok_or_else(|| "LayerEx: no scene attached".to_string())?;
    // SAFETY: see above.
    Ok(unsafe { &*ptr })
}

/// ARGB (`0xAARRGGBB`) → straight-alpha RGBA, the scene's channel order.
pub(super) fn argb_to_rgba(color: i64) -> [u8; 4] {
    let value = color as u32;
    [
        (value >> 16) as u8,
        (value >> 8) as u8,
        value as u8,
        (value >> 24) as u8,
    ]
}

/// Mark a layer as needing a repaint (the reference `layerExBase::redraw`
/// calls `Layer.update` over the whole image).
pub(super) fn mark_layer_paint(scene: &mut Scene, id: u32) {
    if let Some(layer) = scene.layer_mut(id) {
        layer.pending_paint = true;
    }
}

/// A layer's clip rectangle in the half-open pixel convention the L2
/// operations use (`None` means the whole image).
pub(super) fn layer_clip(scene: &Scene, id: u32) -> crate::engine_api::layer_ops::RectI {
    crate::engine_api::layer_ops::clip_rect(scene.layer(id).and_then(|l| l.clip))
}

/// Ensure `layer_id` owns a MainImage of at least `w` x `h`, preserving
/// content and filling the expansion with the layer's neutral color.
pub(super) fn ensure_layer_image(scene: &mut Scene, layer_id: u32, w: u32, h: u32) {
    scene.ensure_layer_image(layer_id, w, h);
}

// ---------------------------------------------------------------------------
// Value marshalling helpers shared by the `LayerExDraw` classes
// ---------------------------------------------------------------------------

fn finite(value: f64) -> f64 {
    if value.is_finite() { value } else { 0.0 }
}

pub(super) fn eval_object(
    host: &Tjs2Engine,
    expression: &str,
    what: &str,
) -> Result<DetachedValue, String> {
    let resolved = binding::resolve(host.raw())
        .ok_or_else(|| format!("{what}: compat context is not bound"))?;
    let ctx = resolved.ctx();
    match ScriptScope::new(host, &ctx).evaluate(expression, what, ScriptOptions::default()) {
        Ok(RetainedValue::Object(object)) => Ok(object),
        Ok(RetainedValue::Value(value)) => Err(format!(
            "{what}: `{expression}` returned {value:?}, not an object"
        )),
        Err(error) => Err(error.to_string()),
    }
}

/// Build a fresh `GdiPlus.RectF` object.
pub(super) fn new_rectf(
    host: &Tjs2Engine,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
) -> Result<DetachedValue, String> {
    let expression = format!(
        "new GdiPlus.RectF({}, {}, {}, {})",
        finite(x),
        finite(y),
        finite(w),
        finite(h)
    );
    eval_object(host, &expression, "LayerEx.new GdiPlus.RectF")
}

/// Register the `GdiPlus` namespace and the `Layer` extension members.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    gdiplus::register(ctx)?;
    perspective::attach(ctx)?;
    movie::attach(ctx)?;
    draw::attach(ctx)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Member marshalling shared by the member sets
// ---------------------------------------------------------------------------

/// The failure a member reports, with the text a script sees.
pub(super) fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

/// TJS `AsReal`: numbers pass through, text is read with the number grammar,
/// the other kinds are zero.
pub(super) fn loose_real(value: &Variant) -> f64 {
    match value {
        Variant::Integer(number) => *number as f64,
        Variant::Real(number) => *number,
        Variant::String(text) => crate::natives::system::tjs_string_to_real(&text.to_string()),
        Variant::Void | Variant::Octet(_) | Variant::Object(_) => 0.0,
    }
}

/// TJS `AsInteger`: numbers pass through, text is read with the integer
/// grammar, the other kinds are zero.
pub(super) fn loose_integer(value: &Variant) -> i64 {
    match value {
        Variant::Integer(number) => *number,
        Variant::Real(number) => *number as i64,
        Variant::String(text) => crate::natives::tjsnum::tjs_string_to_integer(&text.to_string()),
        Variant::Void | Variant::Octet(_) | Variant::Object(_) => 0,
    }
}

/// TJS `operator bool`.
pub(super) fn truthy(value: &Variant) -> bool {
    match value {
        Variant::Integer(number) => *number != 0,
        Variant::Real(number) => *number != 0.0,
        Variant::String(text) => {
            crate::natives::tjsnum::tjs_string_to_integer(&text.to_string()) != 0
        }
        Variant::Void => false,
        Variant::Octet(_) => true,
        Variant::Object(closure) => !closure.is_null(),
    }
}

/// The text form a member uses for a string argument.
pub(super) fn value_text(value: Option<&Variant>) -> String {
    match value {
        Some(Variant::String(text)) => text.to_string(),
        Some(Variant::Integer(number)) => number.to_string(),
        Some(Variant::Real(number)) => number.to_string(),
        Some(Variant::Void | Variant::Octet(_) | Variant::Object(_)) | None => String::new(),
    }
}

/// An argument's object.
pub(super) fn object_of<'a>(
    value: &'a Variant,
    what: &str,
) -> Result<&'a Rc<dyn Dispatch>, ObjectError> {
    match value {
        Variant::Object(closure) => closure
            .object()
            .ok_or_else(|| engine_error(format!("{what}: the argument is not an object"))),
        Variant::Void
        | Variant::Integer(_)
        | Variant::Real(_)
        | Variant::String(_)
        | Variant::Octet(_) => Err(engine_error(format!(
            "{what}: the argument is not an object"
        ))),
    }
}

/// The scene id an object argument carries as an instance of one of
/// `classes` (the first class that matches wins).
pub(super) fn argument_id(
    host: &Tjs2Engine,
    object: &Rc<dyn Dispatch>,
    classes: &[&str],
    what: &str,
) -> Result<Option<u32>, ObjectError> {
    let retained = host
        .retain_rust_object(Rc::clone(object))
        .map_err(|error| engine_error(format!("{what}: {error}")))?;
    let RetainedValue::Object(retained) = retained else {
        return Err(engine_error(format!(
            "{what}: the argument is not an object"
        )));
    };
    crate::CompatCtx::native_instance_id(host, retained.raw_id(), classes)
        .map_err(|error| engine_error(format!("{what}: {error}")))
}

/// One retention as a member result.
pub(super) fn object_result(
    host: &Tjs2Engine,
    value: DetachedValue,
) -> Result<Variant, ObjectError> {
    let handle = CHandle::new(Rc::new(host.share()), value)?;
    Ok(Variant::Object(Closure::bound(Rc::new(handle))))
}
