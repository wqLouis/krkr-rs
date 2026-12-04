//! Shared helpers, dispatch state and value utilities for the visual natives.
#![allow(unsafe_code)]

use std::any::Any;
use std::cell::RefCell;
use std::ffi::{c_char, c_void};
use std::rc::{Rc, Weak};

use crate::engine_api::DecodePool;
use crate::engine_api::InputState;
use crate::engine_api::Scene;
use crate::engine_api::TimerId;
use tjs::native_seam::{NativeClass, NativeObject};
use tjs::vm::runtime::bridge::CHandle;
use tjs::vm::runtime::object::Dispatch;
use tjs::vm::runtime::string::TjsString;
use tjs::{DetachedValue, RetainedValue, Tjs2Engine, Tjs2ValueId, Value, Variant};

use crate::CompatCtx;
use crate::collections::Map;
use crate::natives::system::resolve;

/// Default font face used when a `Font` is created without a face (the
/// reference `TVPDefaultFontFaceName`).
pub(crate) const DEFAULT_FONT_FACE: &str = "MS Gothic";
/// Default font height (`TVPDefaultFontHeight`).
pub(crate) const DEFAULT_FONT_HEIGHT: i32 = 16;
/// Default font color (opaque white, ARGB).
pub(crate) const DEFAULT_FONT_COLOR: i64 = 0xffff_ffff;

// ---------------------------------------------------------------------------
// Per-family dispatch state (never a process global)
// ---------------------------------------------------------------------------

/// Scene id → the script object (`objthis`) that wraps it. This is the one
/// cross-object mapping the visual natives need: it lets
/// `Window.primaryLayer`, `Layer.parent`, `Layer.window`, `Layer.children`
/// and `Layer.getLayerAt` hand back the *real* object a script created. Both
/// entries are non-owning [`ObjectHandle`]s.
#[derive(Default)]
pub(crate) struct ObjectRegistry {
    pub(crate) windows: Map<u32, ObjectHandle>,
    pub(crate) layers: Map<u32, ObjectHandle>,
}

/// A non-owning handle to a script object, keyed by scene id.
///
/// The registry must not retain the object, so the script object can reach
/// reference count zero and run its invalidate/destructor when its script
/// references drop. A lookup retains the object only for the returned handle.
#[derive(Clone)]
pub(crate) enum ObjectHandle {
    /// An object the runtime holds, named weakly: the registry keeps the
    /// object reachable but never keeps it alive.
    Runtime(Weak<dyn Dispatch>),
}

impl ObjectHandle {
    /// Name a runtime-held object without retaining it.
    pub(crate) fn runtime(object: &Rc<dyn Dispatch>) -> Self {
        Self::Runtime(Rc::downgrade(object))
    }
}

/// One object registered with a window through `Window.add`, mirroring the
/// reference `tTJSNI_BaseWindow::ObjectVector`. The window holds the retained
/// closure and invalidates it when the window is destroyed (breaking
/// window↔object reference cycles).
pub(crate) struct WindowObject {
    /// Identity of the registered closure: the raw `iTJSDispatch2*` object
    /// pointer and the closure receiver (`0` for a plain object). Used to
    /// make a repeated `Window.add` of the same closure a no-op, like the
    /// reference `std::find` over `ObjectVector`.
    pub(crate) identity: (usize, usize),
    /// The retained value, released after invalidation.
    pub(crate) value: DetachedValue,
}

/// One registered `Timer`'s L3 payload: the retained action owner, the timer
/// object, the script-visible reference fields (`tTJSNI_BaseTimer`) and L3's
/// mirror of the L2 schedule. The L2 `TimerState` registry holds only what
/// "wait, then call" needs — the integer-millisecond interval, the armed
/// deadline and the dispatch callback — so every script-visible readback
/// (interval, capacity, mode, enabled) is served from here, never from L2.
pub(crate) struct TimerBinding {
    /// The constructor's `param[0]` retained as the reference's
    /// `ActionOwner` (`TimerIntf.cpp:51`, `param[0]->AsObjectClosure()`).
    /// `None` when the argument was not an object: the reference stores an
    /// empty closure then and its native `onTimer` skips the invocation
    /// (`if(obj.Object)`, `TimerIntf.cpp:161`), so such a timer is accepted
    /// silently and never called back. Taken out across the VM call so the
    /// state borrow is released while the action runs.
    pub(crate) action_owner: Option<tjs::vm::runtime::variant::Variant>,
    /// The timer object itself (held as a weak handle), for `onTimer` dispatch
    /// through its class chain (a script subclass override wins).
    pub(crate) owner: std::rc::Weak<dyn tjs::vm::runtime::object::Dispatch>,
    /// The reference `ActionName` (`TimerIntf.cpp:48-49`), stored verbatim:
    /// it defaults to `TVPActionName == "action"` (`EventIntf.cpp:740`) and
    /// is overwritten only when the script passes a non-void second
    /// argument. An empty name dispatches the owner itself instead of a
    /// member (`TimerIntf.cpp:165`).
    pub(crate) action_name: String,
    /// Event delivery mode (`tTVPAsyncTriggerMode`, `EventIntf.h:312`),
    /// TVP-specific event priority — unrelated to when the timer fires.
    pub(crate) mode: i64,
    /// The script-visible `Capacity` (reference `tTJSNI_BaseTimer::Capacity`,
    /// `TimerIntf.h:63`), stored **verbatim** as the script wrote it —
    /// `0` and negatives survive, the getter reports them back
    /// (`TimerIntf.cpp:222-236`) — default [`DEFAULT_TIMER_CAPACITY`]
    /// (`TVP_DEFAULT_TIMER_CAPACITY`). Only the sign is re-read, to decide
    /// whether L2 is armed at all: a negative capacity makes the reference
    /// post no `onTimer` event at all (`TimerIntf.cpp:76-84`), while `0` is
    /// its "no limit" sentinel (`TimerIntf.cpp:77`) and any positive value
    /// only bounds the *queued* events — under synchronous dispatch the
    /// queue is always empty, so neither stops delivery.
    pub(crate) capacity: i64,
    /// The script-visible `enabled`, stored **verbatim** as the script wrote
    /// it (the reference getter reports what `SetEnabled` stored,
    /// `TimerIntf.cpp:204-216`): a timer the script enabled reports `true`
    /// even while L3 keeps it *unarmed* in L2, because the reference's
    /// "armed and enabled yet never posts" states — `capacity < 0`
    /// (`TimerIntf.cpp:76-84`) and `interval <= 0` (`TimerImpl.cpp:125`) —
    /// are expressed by not arming the L2 schedule at all. The getter reads
    /// this field, never L2.
    pub(crate) enabled: bool,
    /// Whether L2 currently has this timer armed — L3's mirror of the
    /// schedule it pushed (L2 has no introspection). Maintained
    /// exclusively by `timer.rs`'s schedule sync: armed iff `enabled &&
    /// capacity >= 0 && interval > 0`, and `timer_poll` reports "any timer
    /// still enabled" from this.
    pub(crate) armed: bool,
    /// The reference `Interval` in sub-millisecond fixed point
    /// (`TVP_SUBMILLI_FRAC_BITS = 16`, `TimerIntf.h:18`): the exact
    /// `tjs_uint64` the reference setter stores (`TimerIntf.cpp:196-197`),
    /// so the getter reproduces the reference readback
    /// (`TimerIntf.cpp:186-188`) *including* wrapped negatives (a script
    /// `interval = -1` reads back `2^48 - 1`). The L2 registry keeps integer
    /// milliseconds derived from this value instead (see `timer.rs`).
    ///
    /// Initial value: the reference constructor default interval of 1000 ms
    /// (`TimerImpl.cpp:363`) expressed in sub-ms units, so the reference
    /// getter conversion reports `1000.0` — matching the L2 default interval
    /// (1000 ms, pushed whenever L3 arms the timer) and the pinned
    /// `timer_behavior::interval_defaults_roundtrip_and_reports_a_real`.
    pub(crate) interval_units: u64,
}

/// The reference `TVP_DEFAULT_TIMER_CAPACITY = 6`
/// (`reference/cpp/core/utils/TimerIntf.cpp:17,32`), script-visible and
/// stored verbatim (negatives included) — hence `i64`, not `u32`.
pub(crate) const DEFAULT_TIMER_CAPACITY: i64 = 6;

/// `VisualState` — the visual family's dispatch state, keyed by type inside
/// [`CompatServices::state`](crate::CompatServices::state).
#[derive(Default)]
pub(crate) struct VisualState {
    pub(crate) objects: ObjectRegistry,
    /// Window scene id → objects registered through `Window.add`, in
    /// registration order (reference `ObjectVector`).
    pub(crate) window_objects: Map<u32, Vec<WindowObject>>,
    /// L3 payload per L2 timer id.
    pub(crate) timers: Map<TimerId, TimerBinding>,
    /// `Window.bringToFront` requests for the host to drain.
    pub(crate) bring_to_front: Vec<u32>,
    /// `Window.update` requests `(window_id, update_type)`.
    pub(crate) update_requests: Vec<(u32, i32)>,
    /// Reusable `out.string` scratch. The C++ trampoline copies the string
    /// before the callback returns, so the buffer only has to outlive the
    /// call. (System owns a shared `StringScratch`; the visual property
    /// setters need their own so a re-entrant visual callback cannot clobber
    /// a System result mid-marshal.)
    pub(crate) scratch: RefCell<Vec<u8>>,
    /// The classes this family builds through the runtime seam, by class
    /// name. A class that holds its instances in Rust indexes them itself;
    /// the weak handle keeps this state from outliving the class.
    pub(crate) seam_classes: Map<String, Weak<NativeClass>>,
}

/// Resolve the bound engine for a callback and return its dispatch context.
pub(crate) fn bound(
    engine: *mut c_void,
) -> Result<(crate::natives::system::EngineBinding, CompatCtx), String> {
    let resolved =
        resolve(engine).ok_or_else(|| "visual: compat context is not bound".to_string())?;
    let ctx = resolved.ctx();
    Ok((resolved, ctx))
}

/// The attached L2 scene, mutably.
pub(crate) fn scene_mut<'a>(ctx: &CompatCtx) -> Result<&'a mut Scene, String> {
    // SAFETY: the host keeps the attached scene alive for the binding's
    // lifetime and the VM is single-threaded (the documented `attach_scene`
    // contract), so forming this reference is sound within the callback.
    let ptr = unsafe { ctx.services() }
        .scene()
        .ok_or_else(|| "visual: no scene attached".to_string())?;
    // SAFETY: see above.
    Ok(unsafe { &mut *ptr })
}

/// The attached L2 image decode pool, mutably.
///
/// `None` when the host attached no pool: the loads then decode
/// synchronously, exactly as they did before the pool existed.
pub(crate) fn decode_pool_mut<'a>(ctx: &CompatCtx) -> Option<&'a mut DecodePool> {
    // SAFETY: the host keeps the attached pool alive for the binding's
    // lifetime and the VM is single-threaded (the documented
    // `attach_decode_pool` contract), so forming the borrow is sound
    // within the callback.
    let ptr = unsafe { ctx.services() }.decode_pool()?;
    // SAFETY: see above.
    Some(unsafe { &mut *ptr })
}

/// The attached L2 scene, shared.
pub(crate) fn scene_ref<'a>(ctx: &CompatCtx) -> Result<&'a Scene, String> {
    // SAFETY: see [`scene_mut`].
    let ptr = unsafe { ctx.services() }
        .scene()
        .ok_or_else(|| "visual: no scene attached".to_string())?;
    // SAFETY: see [`scene_mut`].
    Ok(unsafe { &*ptr })
}

/// The attached L2 generic input state, shared.
pub(crate) fn input_ref<'a>(ctx: &CompatCtx) -> Result<&'a InputState, String> {
    // SAFETY: the host keeps the attached input state alive for the binding's
    // lifetime and the VM is single-threaded (the documented `attach_input`
    // contract), so forming this reference is sound within the callback.
    let ptr = unsafe { ctx.services() }
        .input()
        .ok_or_else(|| "visual: no input state attached".to_string())?;
    // SAFETY: see above.
    Ok(unsafe { &*ptr })
}

/// Write a string result into `out` using the visual family's scratch buffer.
pub(crate) fn set_visual_string_out(ctx: &CompatCtx, out: *mut Value, text: &str) {
    if out.is_null() {
        return;
    }
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    let state = services.state::<VisualState>();
    let mut scratch = state.scratch.borrow_mut();
    scratch.clear();
    scratch.extend_from_slice(text.as_bytes());
    scratch.push(0);
    // SAFETY: the trampoline passes a valid out slot for the call.
    unsafe {
        (*out).ty = tjs::VAL_STRING;
        (*out).integer = 0;
        (*out).real = 0.0;
        (*out).string = scratch.as_ptr() as *const c_char;
        (*out).array = std::ptr::null();
        (*out).array_count = 0;
        (*out).retained = 0;
    }
}

/// ARGB (`0xAARRGGBB`) → straight-alpha RGBA.
pub(crate) fn argb_to_rgba(color: i64) -> [u8; 4] {
    let value = color as u32;
    [
        (value >> 16) as u8,
        (value >> 8) as u8,
        value as u8,
        (value >> 24) as u8,
    ]
}

/// Straight-alpha RGBA → the packed pixel word.
///
/// The word is the RGBA planes read as a little-endian word, so the red is
/// in the low byte, the green in the second, the blue in the third and the
/// alpha in the fourth.
pub(crate) fn rgba_to_pixel_word(color: [u8; 4]) -> i64 {
    (i64::from(color[3]) << 24)
        | (i64::from(color[2]) << 16)
        | (i64::from(color[1]) << 8)
        | i64::from(color[0])
}

/// A colour with its red and blue bytes swapped.
///
/// The glyph path and the image function's text paths hand the colour to
/// the bitmap as it is, and the bitmap reads the value's low bytes as the
/// red, green and blue planes, so the drawn colour names the red and the
/// blue the other way round.
pub(crate) fn swap_red_blue(color: [u8; 4]) -> [u8; 4] {
    [color[2], color[1], color[0], color[3]]
}

pub(crate) use crate::natives::system::actual_color_bytes;

/// Which [`ObjectRegistry`] map an id belongs to.
#[derive(Clone, Copy)]
pub(crate) enum ObjectKind {
    Window,
    Layer,
}

impl ObjectKind {
    /// The class name a registry kind holds, for a diagnostic.
    const fn class(self) -> &'static str {
        match self {
            Self::Window => "Window",
            Self::Layer => "Layer",
        }
    }
}

/// Return a handle to a registered object as an owned [`DetachedValue`].
///
/// Both registries hold only a non-owning [`ObjectHandle`], so the object is
/// retained here for the returned handle: an engine-held object through the
/// engine's own retention, a runtime-held one through the runtime's.
///
/// `None` is an ordinary miss (no registration, or the object was released);
/// a retention that fails is reported and answers `None` too, because the
/// caller has no object to hand back either way.
pub(crate) fn duplicate_object(
    ctx: &CompatCtx,
    host: &Tjs2Engine,
    kind: ObjectKind,
    id: u32,
) -> Option<DetachedValue> {
    // SAFETY: the caller resolved `ctx` from the installed binding.
    let services = unsafe { ctx.services() };
    let handle = {
        let state = services.state::<VisualState>();
        let registry = match kind {
            ObjectKind::Window => &state.objects.windows,
            ObjectKind::Layer => &state.objects.layers,
        };
        registry.get(&id).cloned()
    }?;
    match handle {
        ObjectHandle::Runtime(object) => {
            let Some(object) = object.upgrade() else {
                log::debug!(
                    "compat.layer: the {} object {id} was released",
                    kind.class()
                );
                return None;
            };
            match host.retain_rust_object(Rc::clone(&object)) {
                Ok(RetainedValue::Object(value)) => Some(value),
                Ok(RetainedValue::Value(_)) => {
                    log::error!(
                        "compat.layer: the {} object {id} retained as a scalar",
                        kind.class()
                    );
                    None
                }
                Err(error) => {
                    log::warn!(
                        "compat.layer: cannot retain the {} object {id}: {error}",
                        kind.class()
                    );
                    None
                }
            }
        }
    }
}

/// The two payload shapes a scene-id-bearing class can have. An instance
/// built through the runtime seam keeps its payload in an `Any` cell; an
/// instance built by the engine hands out a raw pointer for the call.
struct PayloadReaders {
    seam: Option<fn(&dyn Any) -> Option<u32>>,
    engine: Option<fn(*mut c_void) -> Option<u32>>,
}

/// The readers for one class, keyed by the name the family registers it with.
fn payload_readers(class: &str) -> Result<PayloadReaders, String> {
    match class {
        "Window" => Ok(PayloadReaders {
            seam: Some(super::window::window_seam_payload_id),
            engine: None,
        }),
        "Layer" => Ok(PayloadReaders {
            seam: Some(super::layer::layer_seam_payload_id),
            engine: Some(super::layer::layer_payload_id),
        }),
        "Bitmap" => Ok(PayloadReaders {
            seam: Some(super::bitmap::bitmap_seam_payload_id),
            engine: Some(super::bitmap::bitmap_payload_id),
        }),
        "Font" => Ok(PayloadReaders {
            seam: Some(super::font::font_seam_payload_id),
            engine: None,
        }),
        _ => Err(format!("native_instance_id: unknown class {class:?}")),
    }
}

/// Publish a class that indexes its own instances and record it for the
/// object-to-instance resolver.
pub(crate) fn register_seam_class(
    ctx: &CompatCtx,
    class: Rc<NativeClass>,
) -> Result<(), crate::CompatError> {
    crate::native_util::services(ctx)
        .state::<VisualState>()
        .seam_classes
        .insert(class.name().to_string(), Rc::downgrade(&class));
    ctx.register_rust_class(class)
}

/// The Rust-held instance behind `object`, when `class` indexes its own
/// instances. An object that crossed the engine keeps its instance as the
/// receiver of the class-named constructor the bridge publishes, so the
/// lookup uses that receiver when the object itself is only a proxy.
fn seam_instance(
    host: &Tjs2Engine,
    object: Tjs2ValueId,
    class: &str,
) -> Result<Option<Rc<dyn NativeObject>>, String> {
    let Some(resolved) = crate::binding::resolve(host.raw()) else {
        return Ok(None);
    };
    let ctx = resolved.ctx();
    let class = {
        let state = crate::native_util::services(&ctx).state::<VisualState>();
        let Some(weak) = state.seam_classes.get(class) else {
            return Ok(None);
        };
        let Some(class) = weak.upgrade() else {
            return Ok(None);
        };
        class
    };
    let globals = crate::native_util::services(&ctx).script_globals();
    let retained = host.duplicate_retained(object)?;
    let handle = CHandle::with_context(Rc::new(host.share()), retained, globals)
        .map_err(|error| format!("native_instance_id: {error:?}"))?;
    if let Some(instance) = class.instance_for_lookup(Some(&handle)) {
        return Ok(Some(instance));
    }
    let Some(Variant::Object(constructor)) = handle.rust_member(&TjsString::from(class.name()))
    else {
        return Ok(None);
    };
    let Some(receiver) = constructor.objthis() else {
        return Ok(None);
    };
    Ok(class.instance_for_lookup(Some(receiver.as_ref())))
}

/// The scene id of `object` as an instance of one of `classes` (the first
/// class that matches wins), resolved through the class's own instance index
/// when it has one and through the engine's native-instance lookup otherwise.
///
/// `Ok(None)` is an ordinary miss: TJS `null`, a plain script object, an
/// instance of another native class, or an instance whose payload carries no
/// scene id yet — never an error. A `classes` entry that is not one of the
/// scene-id-bearing class names is a caller mistake and returns `Err`.
pub(crate) fn seam_dispatch_id(
    ctx: &CompatCtx,
    host: &Tjs2Engine,
    object: &std::rc::Rc<dyn tjs::vm::runtime::object::Dispatch>,
    classes: &[&str],
) -> Result<Option<u32>, String> {
    if let Some(id) = object.engine_id() {
        return native_instance_id(host, id, classes);
    }
    // SAFETY: `ctx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    let state = services.state::<VisualState>();
    for class_name in classes {
        let readers = payload_readers(class_name)?;
        if let Some(read) = readers.seam
            && let Some(class) = state
                .seam_classes
                .get(*class_name)
                .and_then(std::rc::Weak::upgrade)
            && let Some(instance) = class.instance_for_lookup(Some(object.as_ref()))
            && let Some(id) = read(instance.payload())
        {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

pub(crate) fn native_instance_id(
    host: &Tjs2Engine,
    object: Tjs2ValueId,
    classes: &[&str],
) -> Result<Option<u32>, String> {
    for class in classes {
        let readers = payload_readers(class)?;
        if let Some(read) = readers.seam
            && let Some(instance) = seam_instance(host, object, class)?
            && let Some(id) = read(instance.payload())
        {
            return Ok(Some(id));
        }
        if let Some(read) = readers.engine
            && let Some(payload) = host.native_instance_payload(object, class)?
            && let Some(id) = read(payload.as_ptr())
        {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

impl CompatCtx {
    /// Cross-family entry point for [`native_instance_id`]: the scene id of
    /// a retained object as an instance of one of `classes`, `Ok(None)` on an
    /// ordinary miss. The class's own instance index is consulted before the
    /// engine's native-instance lookup.
    pub(crate) fn native_instance_id(
        host: &Tjs2Engine,
        object: Tjs2ValueId,
        classes: &[&str],
    ) -> Result<Option<u32>, String> {
        super::common::native_instance_id(host, object, classes)
    }
}

/// Detach `layer_id` from its current parent and attach it to
/// `new_parent` (`None` = the window root). Rejects self/descendant cycles.
pub(crate) fn reparent_layer(scene: &mut Scene, layer_id: u32, new_parent: Option<u32>) {
    let Some(layer) = scene.layer(layer_id) else {
        return;
    };
    let window = layer.window;
    let old_parent = layer.parent;
    let new_parent = new_parent.filter(|&parent| {
        if parent == layer_id {
            return false;
        }
        if scene.layer(parent).is_none_or(|p| p.window != window) {
            return false;
        }
        // Reject a cycle: the candidate must not be a descendant of this
        // layer.
        let mut cursor = Some(parent);
        while let Some(id) = cursor {
            if id == layer_id {
                return false;
            }
            cursor = scene.layer(id).and_then(|l| l.parent);
        }
        true
    });
    if old_parent == new_parent {
        return;
    }
    match old_parent {
        Some(parent) => {
            if let Some(parent_layer) = scene.layer_mut(parent) {
                parent_layer.children.retain(|&child| child != layer_id);
            }
        }
        None => {
            if let Some(window_state) = scene.window_mut(window) {
                window_state.layers.retain(|&child| child != layer_id);
            }
        }
    }
    if let Some(layer) = scene.layer_mut(layer_id) {
        layer.parent = new_parent;
    }
    scene.assign_front_order(layer_id);
    match new_parent {
        Some(parent) => {
            if let Some(parent_layer) = scene.layer_mut(parent) {
                parent_layer.children.retain(|&child| child != layer_id);
                parent_layer.children.push(layer_id);
            }
        }
        None => {
            if let Some(window_state) = scene.window_mut(window) {
                window_state.layers.retain(|&child| child != layer_id);
                window_state.layers.push(layer_id);
            }
        }
    }
}

// `set_real` is consumed by the real-valued properties (`Timer.interval`,
// `Font.angle`, `Window.touchScaleThreshold`, ...); no keep-alive needed.
