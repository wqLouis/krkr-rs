//! `BitmapLayerTreeOwner` — the layer-tree event owner.
//!
//! Behavioral reference: `reference/cpp/core/visual/BitmapLayerTreeOwner.cpp`
//! and its base `tTVPLayerTreeOwner` (`LayerTreeOwnerImpl.cpp`). The reference
//! class is the draw target for a layer tree: it owns an internal `Bitmap`,
//! keeps a focused/primary layer, and turns host/input events into a dispatch
//! on the layer tree (`Fire*`) while the tree notifies it back with `On*`
//! hooks.
//!
//! # The layered model
//!
//! There is no separate layer manager in the L2 scene: the state lives in
//! `engine_api::Scene` and the generic input lives in
//! `engine_api::InputState`. This adapter therefore:
//!
//! * reads the tree bounds from the LTO's primary layer (falling back to the
//!   scene window size) and the focused layer object from its own retained
//!   handle (the setter also pushes the id into the L2 scene, so the scene
//!   stays the single source of truth for `Scene::set_focus`);
//! * translates each `fire*` call into a **runtime** member lookup on the
//!   focused layer (`onClick`, `onKeyDown`, …) and invokes it. The handler is
//!   resolved by name at dispatch time, so it does not depend on `Layer`'s
//!   implementation existing at compile time; the event is reported as
//!   consumed only when the handler returns a truthy value (the port's no-op
//!   defaults return `void`, so an unimplemented event is not consumed);
//! * registers the `on*` hooks as assignable no-op methods whose default is
//!   callable, so a script subclass or host can override them and a direct
//!   call never raises. This is the same shape the port's `Layer` event
//!   handlers use; the reference declares them as overridable native methods.
//!
//! The `fire*` argument lists mirror the reference; a missing argument is
//! filled from the attached L2 input state (pointer, wheel, shift flags, last
//! key, text input), which is the port's version of the OS-supplied payload.
//!
//! # Deliberately deferred
//!
//! * `primaryLayer` is read-only, matching the reference's
//!   `TJS_DENY_NATIVE_PROP_SETTER`
//!   (`reference/cpp/core/visual/BitmapLayerTreeOwner.cpp:617-635`). The
//!   primary layer is established by the layer manager in the reference;
//!   the port has no such wiring yet, so the getter raises until a primary
//!   layer is attached.
//! * The owner-notification `on*` hooks that the reference posts from layer
//!   resize/image/attention/IME/cursor/hint changes are assignable no-ops
//!   here: those layer-manager notifications are not part of the L2 service
//!   set yet. `fireReleaseCapture` does consult `onReleaseMouseCapture`,
//!   which *is* reachable through the reference's release path.
//! * `fireDisplayRotate` / `fireRecheckInputState` have no layer handler in
//!   the reference either; they resolve to a runtime lookup and report
//!   "not consumed".
#![allow(unsafe_code)]

use std::cell::RefCell;
use std::ffi::c_void;
use std::rc::{Rc, Weak};

use tjs::native_seam::{self, MemberFn, NativeInstance, NativeObject};
use tjs::vm::runtime::bridge::CHandle;
use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{DetachedValue, RetainedValue, Tjs2Engine, Tjs2ValueId, TjsValue};

use super::input::{MB_LEFT, MOUSE_BUTTONS, mouse_button, shift_flags, vk_from_index};
use crate::natives::system::resolve;
use crate::natives::visual::{clear_layer_focus, focus_layer};
use crate::script::{ScriptOptions, ScriptScope};
use crate::{CompatCtx, CompatError};

/// The `on*` owner hooks, in reference order (test/documentation copy of the
/// explicit registrations in [`tree_owner_methods`]).
#[cfg(test)]
const HOOK_NAMES: [&str; 11] = [
    "onChangeLayerImage",
    "onDisableAttentionPoint",
    "onGetCursorPos",
    "onReleaseMouseCapture",
    "onResetImeMode",
    "onResizeLayer",
    "onSetAttentionPoint",
    "onSetCursorPos",
    "onSetHintText",
    "onSetImeMode",
    "onSetMouseCursor",
];

// ---------------------------------------------------------------------------
// Per-object payload
// ---------------------------------------------------------------------------

/// Per-object `BitmapLayerTreeOwner` payload.
///
/// Every field is an explicit retained script object (or scalar) owned by the
/// payload; dropping the payload releases the retentions. The L2 scene owns
/// the actual layer/bitmap state — this struct only holds the handles the
/// owner needs to answer its properties and dispatch events.
#[derive(Default)]
struct TreeOwnerInst {
    /// The L2 window the owner was attached to at construction (the scene's
    /// first window), used for the tree bounds fallback.
    window: Option<u32>,
    /// The focused layer object (`null`/unset = none).
    focused: Option<DetachedValue>,
    /// The scene id of [`Self::focused`], used to clear the L2 focus.
    focused_id: Option<u32>,
    /// The primary layer object (`null`/unset = none).
    primary: Option<DetachedValue>,
    /// Lazily created internal render-target bitmap.
    bitmap: std::cell::RefCell<Option<DetachedValue>>,
    /// The owner's own script object, held weakly: the interface property
    /// answers with it, and a weak handle keeps the payload from keeping its
    /// own object alive.
    owner: Weak<NativeInstance<TreeOwnerInst>>,
}

impl TreeOwnerInst {
    /// The event-dispatch target: the focused layer, falling back to the
    /// primary layer (the reference dispatches to the focused layer and, for
    /// some events, the primary layer when no focus exists).
    fn target(&self) -> Option<&DetachedValue> {
        self.focused.as_ref().or(self.primary.as_ref())
    }
}

// ---------------------------------------------------------------------------
// Value marshalling helpers
// ---------------------------------------------------------------------------

/// A snapshot of the L2 input state used to fill missing `fire*` arguments.
///
/// The snapshot copies scalars out of the attached [`InputState`] so no
/// borrow is held across a VM call.
struct InputSnapshot {
    pointer: (f64, f64),
    flags: i64,
    wheel: f64,
    last_key: i64,
    text: String,
    button: i64,
}

/// Copy the attached L2 input state, if one is attached.
fn input_snapshot(ctx: &CompatCtx) -> Option<InputSnapshot> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine and the
    // host keeps the attached input state alive for the binding's lifetime.
    let ptr = unsafe { ctx.services() }.input()?;
    // SAFETY: see above.
    let state = unsafe { &*ptr };
    let (x, y) = state.pointer();
    let button = (0..MOUSE_BUTTONS)
        .find(|&index| mouse_button(index).is_some_and(|b| state.is_button_down(b)))
        .unwrap_or(MB_LEFT);
    Some(InputSnapshot {
        pointer: (f64::from(x), f64::from(y)),
        flags: i64::from(shift_flags(state)),
        wheel: f64::from(state.wheel()),
        last_key: state
            .last_pressed()
            .last()
            .copied()
            .map_or(0, |index| i64::from(vk_from_index(index))),
        text: state.text_input().to_string(),
        button: button as i64,
    })
}

/// The failure a member reports, with the text a script sees.
fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

/// TJS `AsInteger`: numbers pass through, text is read with the integer
/// grammar, the other kinds are zero.
fn loose_integer(value: &Variant) -> i64 {
    match value {
        Variant::Integer(number) => *number,
        Variant::Real(number) => *number as i64,
        Variant::String(text) => crate::natives::tjsnum::tjs_string_to_integer(&text.to_string()),
        Variant::Void | Variant::Octet(_) | Variant::Object(_) => 0,
    }
}

/// A detached retention as a member result.
fn retained_result(host: &Tjs2Engine, value: DetachedValue) -> Result<Variant, ObjectError> {
    let handle = CHandle::new(Rc::new(host.share()), value)?;
    Ok(Variant::Object(Closure::bound(Rc::new(handle))))
}

/// The `i`-th argument as an integer, or `None` for a missing/void slot.
fn arg_i64(argv: &[Variant], index: usize) -> Option<i64> {
    argv.get(index)
        .filter(|value| !matches!(value, Variant::Void))
        .map(loose_integer)
}

/// The `i`-th argument as a real, or `None` for a missing/void slot.
fn arg_f64(argv: &[Variant], index: usize) -> Option<f64> {
    argv.get(index)
        .filter(|value| !matches!(value, Variant::Void))
        .map(|value| match value {
            Variant::Real(number) => *number,
            _ => loose_integer(value) as f64,
        })
}

/// TJS `operator bool` for a fired event's result: it reports whether the
/// handler consumed the event. The no-op defaults return `void` and therefore
/// do not consume; a handler opts in by returning a truthy value.
fn is_truthy(value: &TjsValue) -> bool {
    match value {
        TjsValue::Void => false,
        TjsValue::Integer(v) => *v != 0,
        TjsValue::Real(v) => *v != 0.0,
        TjsValue::String(v) => !v.is_empty(),
        TjsValue::Octet(bytes) => !bytes.is_empty(),
        TjsValue::Object | TjsValue::Retained(_) => true,
    }
}

/// Evaluate an expression and retain an object result.
fn eval_object(ctx: &CompatCtx, expression: &str, what: &str) -> Option<DetachedValue> {
    // SAFETY: `ctx` is only created for a bound, live engine.
    let host = unsafe { ctx.engine() };
    match ScriptScope::new(host, ctx).evaluate(expression, what, ScriptOptions::default()) {
        Ok(RetainedValue::Object(object)) => Some(object),
        Ok(_) => None,
        Err(error) => {
            log::warn!("{what}: evaluation failed: {error}");
            None
        }
    }
}

/// Read a numeric member of a retained object.
fn member_i64(host: &Tjs2Engine, id: Tjs2ValueId, member: &str) -> Option<i64> {
    match host.member(id, member) {
        Ok(TjsValue::Integer(v)) => Some(v),
        Ok(TjsValue::Real(v)) => Some(v as i64),
        _ => None,
    }
}

/// The scene id of a retained object as a native `Layer`, or `Ok(None)` when
/// it is not a `Layer`.
fn scene_id_of(host: &Tjs2Engine, object: Tjs2ValueId) -> Result<Option<u32>, String> {
    CompatCtx::native_instance_id(host, object, &["Layer"])
}

/// The attached scene's window size, if the window exists.
fn window_size(ctx: &CompatCtx, window: u32) -> Option<(i64, i64)> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine and the
    // host keeps the attached scene alive for the binding's lifetime.
    let ptr = unsafe { ctx.services() }.scene()?;
    // SAFETY: see above.
    let scene = unsafe { &*ptr };
    let state = scene.window(window)?;
    Some((i64::from(state.inner_size.0), i64::from(state.inner_size.1)))
}

/// The owner's tree bounds: the primary layer's size when one is attached,
/// otherwise the attached window's inner size.
fn tree_size(host: &Tjs2Engine, owner: &TreeOwnerInst, ctx: &CompatCtx) -> (i64, i64) {
    let (primary, window) = (
        owner.primary.as_ref().map(DetachedValue::raw_id),
        owner.window,
    );
    if let Some(raw) = primary
        && let Ok(object) = host.duplicate_retained(raw)
    {
        let width = member_i64(host, object.raw_id(), "width");
        let height = member_i64(host, object.raw_id(), "height");
        if let (Some(width), Some(height)) = (width, height) {
            return (width, height);
        }
    }
    window
        .and_then(|window| window_size(ctx, window))
        .unwrap_or((0, 0))
}

// ---------------------------------------------------------------------------
// Event dispatch
// ---------------------------------------------------------------------------

/// Dispatch `handler` on the owner's focused (or primary) layer and return
/// whether it consumed the event.
///
/// The target is duplicated before the call so a handler that re-enters the
/// owner (e.g. clears `focusedLayer`) cannot invalidate the object mid-call.
fn dispatch_event(
    host: &Tjs2Engine,
    owner: &TreeOwnerInst,
    handler: &str,
    args: &[TjsValue],
) -> bool {
    let target = owner.target().map(DetachedValue::raw_id);
    let Some(target) = target else {
        return false;
    };
    let Ok(object) = host.duplicate_retained(target) else {
        return false;
    };
    match host.call_member(object.raw_id(), handler, args) {
        Ok(value) => is_truthy(&value),
        Err(_) => false,
    }
}

/// Invoke an owner hook on the LTO script object (side-effect only).
fn notify_owner(owner: Option<&dyn Dispatch>, handler: &str) -> bool {
    let Some(owner) = owner else {
        return false;
    };
    owner
        .func_call(&TjsString::from(handler), Some(&[]), Some(owner))
        .is_ok()
}

// ---------------------------------------------------------------------------
// Payload builders (missing arguments fall back to the L2 input state)
// ---------------------------------------------------------------------------

fn pointer_x(snapshot: Option<&InputSnapshot>) -> i64 {
    snapshot.map_or(0, |s| s.pointer.0.round() as i64)
}

fn pointer_y(snapshot: Option<&InputSnapshot>) -> i64 {
    snapshot.map_or(0, |s| s.pointer.1.round() as i64)
}

fn payload_xy(argv: &[Variant], snapshot: Option<&InputSnapshot>) -> Vec<TjsValue> {
    vec![
        TjsValue::Integer(arg_i64(argv, 0).unwrap_or_else(|| pointer_x(snapshot))),
        TjsValue::Integer(arg_i64(argv, 1).unwrap_or_else(|| pointer_y(snapshot))),
    ]
}

fn payload_mouse(argv: &[Variant], snapshot: Option<&InputSnapshot>) -> Vec<TjsValue> {
    let button = arg_i64(argv, 2)
        .or_else(|| snapshot.map(|s| s.button))
        .unwrap_or(MB_LEFT as i64);
    let flags = arg_i64(argv, 3)
        .or_else(|| snapshot.map(|s| s.flags))
        .unwrap_or(0);
    vec![
        TjsValue::Integer(arg_i64(argv, 0).unwrap_or_else(|| pointer_x(snapshot))),
        TjsValue::Integer(arg_i64(argv, 1).unwrap_or_else(|| pointer_y(snapshot))),
        TjsValue::Integer(button),
        TjsValue::Integer(flags),
    ]
}

fn payload_move(argv: &[Variant], snapshot: Option<&InputSnapshot>) -> Vec<TjsValue> {
    let flags = arg_i64(argv, 2)
        .or_else(|| snapshot.map(|s| s.flags))
        .unwrap_or(0);
    vec![
        TjsValue::Integer(arg_i64(argv, 0).unwrap_or_else(|| pointer_x(snapshot))),
        TjsValue::Integer(arg_i64(argv, 1).unwrap_or_else(|| pointer_y(snapshot))),
        TjsValue::Integer(flags),
    ]
}

fn payload_wheel(argv: &[Variant], snapshot: Option<&InputSnapshot>) -> Vec<TjsValue> {
    let shift = arg_i64(argv, 0)
        .or_else(|| snapshot.map(|s| s.flags))
        .unwrap_or(0);
    let delta = arg_i64(argv, 1)
        .or_else(|| snapshot.map(|s| s.wheel.round() as i64))
        .unwrap_or(0);
    vec![
        TjsValue::Integer(shift),
        TjsValue::Integer(delta),
        TjsValue::Integer(arg_i64(argv, 2).unwrap_or_else(|| pointer_x(snapshot))),
        TjsValue::Integer(arg_i64(argv, 3).unwrap_or_else(|| pointer_y(snapshot))),
    ]
}

fn payload_empty(_argv: &[Variant], _snapshot: Option<&InputSnapshot>) -> Vec<TjsValue> {
    Vec::new()
}

fn payload_touch(argv: &[Variant], snapshot: Option<&InputSnapshot>) -> Vec<TjsValue> {
    let x = arg_f64(argv, 0).unwrap_or_else(|| snapshot.map_or(0.0, |s| s.pointer.0));
    let y = arg_f64(argv, 1).unwrap_or_else(|| snapshot.map_or(0.0, |s| s.pointer.1));
    vec![
        TjsValue::Real(x),
        TjsValue::Real(y),
        TjsValue::Real(arg_f64(argv, 2).unwrap_or(0.0)),
        TjsValue::Real(arg_f64(argv, 3).unwrap_or(0.0)),
        TjsValue::Integer(arg_i64(argv, 4).unwrap_or(0)),
    ]
}

fn payload_touch_scaling(argv: &[Variant], _snapshot: Option<&InputSnapshot>) -> Vec<TjsValue> {
    vec![
        TjsValue::Real(arg_f64(argv, 0).unwrap_or(0.0)),
        TjsValue::Real(arg_f64(argv, 1).unwrap_or(0.0)),
        TjsValue::Real(arg_f64(argv, 2).unwrap_or(0.0)),
        TjsValue::Real(arg_f64(argv, 3).unwrap_or(0.0)),
        TjsValue::Integer(arg_i64(argv, 4).unwrap_or(0)),
    ]
}

fn payload_touch_rotate(argv: &[Variant], _snapshot: Option<&InputSnapshot>) -> Vec<TjsValue> {
    vec![
        TjsValue::Real(arg_f64(argv, 0).unwrap_or(0.0)),
        TjsValue::Real(arg_f64(argv, 1).unwrap_or(0.0)),
        TjsValue::Real(arg_f64(argv, 2).unwrap_or(0.0)),
        TjsValue::Real(arg_f64(argv, 3).unwrap_or(0.0)),
        TjsValue::Real(arg_f64(argv, 4).unwrap_or(0.0)),
        TjsValue::Integer(arg_i64(argv, 5).unwrap_or(0)),
    ]
}

fn payload_key2(argv: &[Variant], snapshot: Option<&InputSnapshot>) -> Vec<TjsValue> {
    let key = arg_i64(argv, 0)
        .or_else(|| snapshot.map(|s| s.last_key))
        .unwrap_or(0);
    let shift = arg_i64(argv, 1)
        .or_else(|| snapshot.map(|s| s.flags))
        .unwrap_or(0);
    vec![TjsValue::Integer(key), TjsValue::Integer(shift)]
}

fn payload_key1(argv: &[Variant], snapshot: Option<&InputSnapshot>) -> Vec<TjsValue> {
    let key = arg_i64(argv, 0)
        .or_else(|| snapshot.and_then(|s| s.text.chars().next().map(|c| i64::from(u32::from(c)))))
        .unwrap_or(0);
    vec![TjsValue::Integer(key)]
}

fn payload_display(argv: &[Variant], _snapshot: Option<&InputSnapshot>) -> Vec<TjsValue> {
    (0..5)
        .map(|index| TjsValue::Integer(arg_i64(argv, index).unwrap_or(0)))
        .collect()
}

// ---------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Owner hooks (`on*` assignable no-op methods)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Properties
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// `fire*` events
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Member bodies
// ---------------------------------------------------------------------------

/// Dispatch one `fire*` event and answer whether the handler consumed it.
fn fire(
    engine: *mut c_void,
    owner: &TreeOwnerInst,
    handler: &str,
    payload: fn(&[Variant], Option<&InputSnapshot>) -> Vec<TjsValue>,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let resolved = resolve(engine).ok_or_else(|| {
        engine_error(format!(
            "BitmapLayerTreeOwner.{handler}: compat context is not bound"
        ))
    })?;
    let snapshot = input_snapshot(&resolved.ctx());
    let values = payload(arguments, snapshot.as_ref());
    let consumed = dispatch_event(resolved.engine(), owner, handler, &values);
    Ok(Variant::Integer(i64::from(consumed)))
}

/// `fireReleaseCapture()`: dispatch `onReleaseCapture` on the focused layer
/// and notify the owner's `onReleaseMouseCapture` hook.
fn fire_release_capture(
    engine: *mut c_void,
    owner: &TreeOwnerInst,
    objthis: Option<&dyn Dispatch>,
) -> Result<Variant, ObjectError> {
    let resolved = resolve(engine).ok_or_else(|| {
        engine_error("BitmapLayerTreeOwner.fireReleaseCapture: compat context is not bound")
    })?;
    let consumed = dispatch_event(resolved.engine(), owner, "onReleaseCapture", &[]);
    notify_owner(objthis, "onReleaseMouseCapture");
    Ok(Variant::Integer(i64::from(consumed)))
}

/// `bitmap` — the lazily created internal render target.
fn bitmap_get(engine: *mut c_void, owner: &TreeOwnerInst) -> Result<Variant, ObjectError> {
    let resolved = resolve(engine)
        .ok_or_else(|| engine_error("BitmapLayerTreeOwner.bitmap: compat context is not bound"))?;
    let host = resolved.engine();
    if let Some(id) = owner.bitmap.borrow().as_ref().map(DetachedValue::raw_id) {
        let duplicate = host
            .duplicate_retained(id)
            .map_err(|error| engine_error(format!("BitmapLayerTreeOwner.bitmap: {error}")))?;
        return retained_result(host, duplicate);
    }
    let ctx = resolved.ctx();
    let created = eval_object(&ctx, "new Bitmap(0, 0)", "BitmapLayerTreeOwner.bitmap")
        .ok_or_else(|| engine_error("BitmapLayerTreeOwner.bitmap: cannot create the bitmap"))?;
    let mut slot = owner.bitmap.borrow_mut();
    if slot.is_none() {
        *slot = Some(created);
    }
    let Some(id) = slot.as_ref().map(DetachedValue::raw_id) else {
        return Err(engine_error("BitmapLayerTreeOwner.bitmap: no bitmap"));
    };
    let duplicate = host
        .duplicate_retained(id)
        .map_err(|error| engine_error(format!("BitmapLayerTreeOwner.bitmap: {error}")))?;
    retained_result(host, duplicate)
}

/// `width` — the tree bounds' width.
fn width_get(engine: *mut c_void, owner: &TreeOwnerInst) -> Result<Variant, ObjectError> {
    let resolved = resolve(engine)
        .ok_or_else(|| engine_error("BitmapLayerTreeOwner.width: compat context is not bound"))?;
    let (width, _) = tree_size(resolved.engine(), owner, &resolved.ctx());
    Ok(Variant::Integer(width))
}

/// `height` — the tree bounds' height.
fn height_get(engine: *mut c_void, owner: &TreeOwnerInst) -> Result<Variant, ObjectError> {
    let resolved = resolve(engine)
        .ok_or_else(|| engine_error("BitmapLayerTreeOwner.height: compat context is not bound"))?;
    let (_, height) = tree_size(resolved.engine(), owner, &resolved.ctx());
    Ok(Variant::Integer(height))
}

/// `focusedLayer` getter — the focused layer object, or `null`.
fn focused_layer_get(engine: *mut c_void, owner: &TreeOwnerInst) -> Result<Variant, ObjectError> {
    let resolved = resolve(engine).ok_or_else(|| {
        engine_error("BitmapLayerTreeOwner.focusedLayer: compat context is not bound")
    })?;
    let Some(id) = owner.focused.as_ref().map(DetachedValue::raw_id) else {
        return Ok(Variant::Object(Closure::null()));
    };
    let duplicate = resolved
        .engine()
        .duplicate_retained(id)
        .map_err(|error| engine_error(format!("BitmapLayerTreeOwner.focusedLayer: {error}")))?;
    retained_result(resolved.engine(), duplicate)
}

/// `focusedLayer = layer` — retain the layer and mirror the id into the L2
/// scene focus (`null`/void clears it).
fn focused_layer_set(
    engine: *mut c_void,
    owner: &mut TreeOwnerInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let resolved = resolve(engine).ok_or_else(|| {
        engine_error("BitmapLayerTreeOwner.focusedLayer: compat context is not bound")
    })?;
    let host = resolved.engine();
    let (retained, scene_id) = match value {
        Variant::Void => (None, None),
        Variant::Object(closure) if !closure.is_null() => {
            let object = closure.object().ok_or_else(|| {
                engine_error("BitmapLayerTreeOwner.focusedLayer: the value is not an object")
            })?;
            let retained = host
                .retain_rust_object(Rc::clone(object))
                .map_err(|error| {
                    engine_error(format!("BitmapLayerTreeOwner.focusedLayer: {error}"))
                })?;
            let RetainedValue::Object(retained) = retained else {
                return Err(engine_error(
                    "BitmapLayerTreeOwner.focusedLayer: the value is not an object",
                ));
            };
            let scene_id = scene_id_of(host, retained.raw_id())
                .map_err(|error| {
                    engine_error(format!("BitmapLayerTreeOwner.focusedLayer: {error}"))
                })?
                .ok_or_else(|| {
                    engine_error("BitmapLayerTreeOwner.focusedLayer: the value is not a Layer")
                })?;
            (Some(retained), Some(scene_id))
        }
        Variant::Object(_) => (None, None),
        Variant::Integer(_) | Variant::Real(_) | Variant::String(_) | Variant::Octet(_) => {
            (None, None)
        }
    };
    // `SetFocusedLayer` = `SetFocusTo(layer, false)`, so the focusability
    // guard and the focus events apply exactly as for any focus transition.
    if let Some(id) = scene_id {
        let ctx = resolved.ctx();
        focus_layer(&ctx, id, false);
    } else {
        // Clearing: blur the layer that had focus in its own window.
        if let Some(previous) = owner.focused_id {
            let ctx = resolved.ctx();
            // SAFETY: the host keeps the attached scene alive for the binding's
            // lifetime and the VM is single-threaded.
            let scene = unsafe { ctx.services() }.scene();
            // SAFETY: see above; no VM call is made while the borrow is held.
            let window = scene.and_then(|ptr| unsafe { &*ptr }.layer(previous).map(|l| l.window));
            if let Some(window) = window {
                clear_layer_focus(&ctx, window, false);
            }
        }
    }
    owner.focused = retained;
    owner.focused_id = scene_id;
    Ok(Variant::Void)
}

/// `primaryLayer` getter — the primary layer object.
///
/// Raises when no primary layer has been attached; `null` is answered only
/// when the primary layer has no owner object.
fn primary_layer_get(engine: *mut c_void, owner: &TreeOwnerInst) -> Result<Variant, ObjectError> {
    let resolved = resolve(engine).ok_or_else(|| {
        engine_error("BitmapLayerTreeOwner.primaryLayer: compat context is not bound")
    })?;
    let id = owner.primary.as_ref().map(DetachedValue::raw_id);
    let Some(id) = id else {
        return Err(engine_error("Not have primary layer"));
    };
    let duplicate = resolved
        .engine()
        .duplicate_retained(id)
        .map_err(|error| engine_error(format!("BitmapLayerTreeOwner.primaryLayer: {error}")))?;
    retained_result(resolved.engine(), duplicate)
}

/// `layerTreeOwnerInterface` — the owner script object itself.
fn layer_tree_owner_interface_get(owner: &TreeOwnerInst) -> Result<Variant, ObjectError> {
    let object = owner.owner.upgrade().ok_or(ObjectError::InvalidObject)?;
    Ok(Variant::Object(Closure::bound(object)))
}

/// The failure a property write on the class object answers, which it never
/// serves.
fn class_only() -> ObjectError {
    ObjectError::CallNotServed
}

/// A `fire*` member: the handler it dispatches and the payload it builds.
macro_rules! fire_member {
    ($engine:ident, $handler:literal, $payload:ident) => {
        native_seam::refused_instance::<TreeOwnerInst>(
            move |owner: &mut TreeOwnerInst, arguments, _objthis| {
                fire($engine, owner, $handler, $payload, arguments)
            },
        )
    };
}

/// One owner hook's assignable no-op default.
macro_rules! hook_member {
    () => {
        native_seam::refused_instance::<TreeOwnerInst>(|_owner, _arguments, _objthis| {
            Ok(Variant::Void)
        })
    };
}

/// One property of the owner, read through the table's own getter.
macro_rules! owner_property {
    ($engine:ident, $get:ident) => {
        native_seam::property::<TreeOwnerInst>(
            move |owner: &TreeOwnerInst| $get($engine, owner),
            None::<fn(&mut TreeOwnerInst, &Variant) -> Result<Variant, ObjectError>>,
            class_only,
        )
    };
}

/// The one class object and member table this class publishes.
fn tree_owner_class(engine: *mut c_void) -> Rc<tjs::vm::runtime::natives::seam::NativeClass> {
    use tjs::vm::runtime::natives::seam::NativeClass;
    let table: Vec<(&'static str, MemberFn)> = vec![
        ("fireClick", fire_member!(engine, "onClick", payload_xy)),
        (
            "fireDoubleClick",
            fire_member!(engine, "onDoubleClick", payload_xy),
        ),
        (
            "fireMouseDown",
            fire_member!(engine, "onMouseDown", payload_mouse),
        ),
        (
            "fireMouseUp",
            fire_member!(engine, "onMouseUp", payload_mouse),
        ),
        (
            "fireMouseMove",
            fire_member!(engine, "onMouseMove", payload_move),
        ),
        (
            "fireMouseWheel",
            fire_member!(engine, "onMouseWheel", payload_wheel),
        ),
        (
            "fireMouseOutOfWindow",
            fire_member!(engine, "onMouseLeave", payload_empty),
        ),
        (
            "fireTouchDown",
            fire_member!(engine, "onTouchDown", payload_touch),
        ),
        (
            "fireTouchUp",
            fire_member!(engine, "onTouchUp", payload_touch),
        ),
        (
            "fireTouchMove",
            fire_member!(engine, "onTouchMove", payload_touch),
        ),
        (
            "fireTouchScaling",
            fire_member!(engine, "onTouchScaling", payload_touch_scaling),
        ),
        (
            "fireTouchRotate",
            fire_member!(engine, "onTouchRotate", payload_touch_rotate),
        ),
        (
            "fireMultiTouch",
            fire_member!(engine, "onMultiTouch", payload_empty),
        ),
        (
            "fireKeyDown",
            fire_member!(engine, "onKeyDown", payload_key2),
        ),
        ("fireKeyUp", fire_member!(engine, "onKeyUp", payload_key2)),
        (
            "fireKeyPress",
            fire_member!(engine, "onKeyPress", payload_key1),
        ),
        (
            "fireDisplayRotate",
            fire_member!(engine, "onDisplayRotate", payload_display),
        ),
        (
            "fireRecheckInputState",
            fire_member!(engine, "onRecheckInputState", payload_empty),
        ),
        (
            "fireReleaseCapture",
            native_seam::refused_instance::<TreeOwnerInst>(
                move |owner: &mut TreeOwnerInst, _arguments, objthis| {
                    fire_release_capture(engine, owner, objthis)
                },
            ),
        ),
        ("onChangeLayerImage", hook_member!()),
        ("onDisableAttentionPoint", hook_member!()),
        ("onGetCursorPos", hook_member!()),
        ("onReleaseMouseCapture", hook_member!()),
        ("onResetImeMode", hook_member!()),
        ("onResizeLayer", hook_member!()),
        ("onSetAttentionPoint", hook_member!()),
        ("onSetCursorPos", hook_member!()),
        ("onSetHintText", hook_member!()),
        ("onSetImeMode", hook_member!()),
        ("onSetMouseCursor", hook_member!()),
        ("bitmap", owner_property!(engine, bitmap_get)),
        ("width", owner_property!(engine, width_get)),
        ("height", owner_property!(engine, height_get)),
        (
            "focusedLayer",
            native_seam::property::<TreeOwnerInst>(
                move |owner: &TreeOwnerInst| focused_layer_get(engine, owner),
                Some(move |owner: &mut TreeOwnerInst, value: &Variant| {
                    focused_layer_set(engine, owner, value)
                }),
                class_only,
            ),
        ),
        ("primaryLayer", owner_property!(engine, primary_layer_get)),
        (
            "layerTreeOwnerInterface",
            native_seam::property::<TreeOwnerInst>(
                |owner: &TreeOwnerInst| layer_tree_owner_interface_get(owner),
                None::<fn(&mut TreeOwnerInst, &Variant) -> Result<Variant, ObjectError>>,
                class_only,
            ),
        ),
        ("finalize", native_seam::finalizer()),
    ];
    let class = NativeClass::new(
        "BitmapLayerTreeOwner",
        Rc::new(()),
        table,
        Some(Rc::new(move |class, _arguments| {
            let instance =
                NativeInstance::new(class, "BitmapLayerTreeOwner", TreeOwnerInst::default());
            let receiver: Rc<dyn Dispatch> = instance.clone();
            attach_owner(class, &instance, &receiver, engine)?;
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    );
    class.set_base_constructor(move |class, receiver| {
        let instance = NativeInstance::new(class, "BitmapLayerTreeOwner", TreeOwnerInst::default());
        let native: Rc<dyn NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        attach_owner(class, &instance, receiver, engine)?;
        Ok(Some(instance))
    });
    class
}

/// Bind a fresh owner to the scene's first window and remember its own
/// script object.
fn attach_owner(
    class: &Rc<tjs::vm::runtime::natives::seam::NativeClass>,
    instance: &Rc<NativeInstance<TreeOwnerInst>>,
    receiver: &Rc<dyn Dispatch>,
    engine: *mut c_void,
) -> Result<(), ObjectError> {
    let payload = instance
        .payload()
        .downcast_ref::<RefCell<TreeOwnerInst>>()
        .ok_or(ObjectError::InvalidObject)?;
    {
        let mut owner = payload.borrow_mut();
        owner.owner = Rc::downgrade(instance);
        if let Some(resolved) = resolve(engine) {
            let ctx = resolved.ctx();
            // SAFETY: a `CompatCtx` is only created for a bound, live engine
            // and the host keeps the attached scene alive for the binding's
            // lifetime.
            let ptr = unsafe { ctx.services() }.scene();
            // SAFETY: see above.
            owner.window = ptr.and_then(|ptr| unsafe { &*ptr }.windows.first().map(|w| w.id));
        }
    }
    class.install_named_constructor(receiver, |_arguments, instance| {
        let payload = instance
            .payload()
            .downcast_ref::<RefCell<TreeOwnerInst>>()
            .ok_or(ObjectError::InvalidObject)?;
        payload.borrow_mut().window = None;
        Ok(Variant::Void)
    })
}

/// Register the `BitmapLayerTreeOwner` class on the VM.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let engine = unsafe { ctx.engine() }.raw() as *mut c_void;
    ctx.register_rust_class(tree_owner_class(engine))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payloads_default_to_the_input_snapshot() {
        let snapshot = InputSnapshot {
            pointer: (12.0, 34.0),
            flags: 0x09,
            wheel: -2.0,
            last_key: 0x41,
            text: "A".to_string(),
            button: 1,
        };
        assert_eq!(
            payload_xy(&[], Some(&snapshot)),
            vec![TjsValue::Integer(12), TjsValue::Integer(34)]
        );
        assert_eq!(
            payload_mouse(&[], Some(&snapshot)),
            vec![
                TjsValue::Integer(12),
                TjsValue::Integer(34),
                TjsValue::Integer(1),
                TjsValue::Integer(0x09)
            ]
        );
        assert_eq!(
            payload_wheel(&[], Some(&snapshot)),
            vec![
                TjsValue::Integer(0x09),
                TjsValue::Integer(-2),
                TjsValue::Integer(12),
                TjsValue::Integer(34)
            ]
        );
        assert_eq!(
            payload_key2(&[], Some(&snapshot)),
            vec![TjsValue::Integer(0x41), TjsValue::Integer(0x09)]
        );
        assert_eq!(
            payload_key1(&[], Some(&snapshot)),
            vec![TjsValue::Integer(i64::from('A' as u32))]
        );
    }

    #[test]
    fn explicit_arguments_win_over_the_snapshot() {
        let snapshot = InputSnapshot {
            pointer: (12.0, 34.0),
            flags: 0,
            wheel: 0.0,
            last_key: 0,
            text: String::new(),
            button: 0,
        };
        let argv = [test_integer(7), test_integer(9)];
        assert_eq!(
            payload_xy(&argv, Some(&snapshot)),
            vec![TjsValue::Integer(7), TjsValue::Integer(9)]
        );
    }

    #[test]
    fn truthiness_matches_tjs_operator_bool() {
        assert!(!is_truthy(&TjsValue::Void));
        assert!(!is_truthy(&TjsValue::Integer(0)));
        assert!(!is_truthy(&TjsValue::Real(0.0)));
        assert!(is_truthy(&TjsValue::Integer(1)));
        assert!(is_truthy(&TjsValue::Real(-0.5)));
        assert!(!is_truthy(&TjsValue::String(String::new())));
        assert!(is_truthy(&TjsValue::String("x".to_string())));
    }

    #[test]
    fn hook_names_match_the_reference_surface() {
        assert_eq!(HOOK_NAMES.len(), 11);
        assert_eq!(HOOK_NAMES[3], "onReleaseMouseCapture");
        assert_eq!(HOOK_NAMES[10], "onSetMouseCursor");
    }

    /// A minimal integer argument for the payload unit tests.
    fn test_integer(integer: i64) -> Variant {
        Variant::Integer(integer)
    }
}
