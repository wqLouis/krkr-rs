//! The visual `Timer` native class and its frame poll.
//!
//! Behavioral reference: `reference/cpp/core/utils/TimerIntf.cpp` and
//! `reference/cpp/core/utils/impl/TimerImpl.cpp`.
//!
//! The L3 glue owns exactly what `tTJSNI_BaseTimer` owns: the retained
//! action owner / action name, the script-visible `interval` (sub-ms fixed
//! point), `capacity`, `mode` and `enabled` — all stored verbatim in the
//! [`TimerBinding`] and never read back from L2 — plus the dispatch seam.
//! Scheduling is L2 (`engine_api::TimerState`): the constructor registers
//! a callback that performs the `onTimer` dispatch on every fire, and L3
//! decides whether the timer is armed *at all*. The reference's two "armed
//! and enabled yet never fires" cases — a negative `Capacity` posting
//! nothing (`TimerIntf.cpp:76-84`) and a zero interval being skipped by the
//! timer thread (`TimerImpl.cpp:125`) — are expressed by **not arming** the
//! L2 timer while the binding keeps reporting the script's `enabled`.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::rc::{Rc, Weak};

use crate::engine_api::{TimerCallback, TimerId, TimerState};
use tjs::native_seam::{self, DropHook, MemberFn, NativeClass, NativeInstance, NativeObject};
use tjs::vm::runtime::object::{CustomObject, Dispatch, MemberFlags, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};

use super::common::{DEFAULT_TIMER_CAPACITY, TimerBinding, VisualState, bound};
use crate::collections::Map;
use crate::natives::system::{tjs_string_to_integer, tjs_string_to_real};
use crate::{CompatCtx, CompatError, CompatServices};

/// The reference `TVPActionName` — the default action member
/// (`EventIntf.cpp:740`, stored at `TimerIntf.cpp:34`).
const DEFAULT_ACTION_NAME: &str = "action";

/// `TVP_SUBMILLI_FRAC_BITS` (`TimerIntf.h:18`): `interval` is stored as
/// integer sub-millisecond fixed point. The reference setter scales the
/// script value by `1 << 16` (`TimerIntf.cpp:196-197`) and the getter
/// converts back with `1.0 / (1 << 16)` (`TimerIntf.cpp:186-188`).
const SUBMILLI_FRAC_BITS: u32 = 16;

/// `1 << TVP_SUBMILLI_FRAC_BITS` as the setter/getter scale factor. A power
/// of two, so both directions are exact in `f64`.
const SUBMILLI_SCALE: f64 = 65536.0;

/// The script-visible default `interval`: the reference constructor default
/// of 1000 ms (`TimerImpl.cpp:363`) held in the same sub-ms fixed-point
/// storage the setter writes, so the getter's reference conversion
/// (`TimerIntf.cpp:186-188`) reports `1000.0` — matching
/// [`DEFAULT_INTERVAL_MS`].
const DEFAULT_INTERVAL_UNITS: u64 = 1000 << SUBMILLI_FRAC_BITS;

/// The L2 counterpart of [`DEFAULT_INTERVAL_UNITS`]: the reference default
/// interval of 1000 ms (`TimerImpl.cpp:363`) in whole milliseconds — the
/// interval the constructor registers its callback with.
const DEFAULT_INTERVAL_MS: u64 = 1000;

/// `Timer` payload: the L2 timer registry id and weak self-handle.
#[derive(Default)]
struct TimerInst {
    id: Option<TimerId>,
    self_dispatch: Option<Weak<dyn Dispatch>>,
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

fn variant_f64(value: &Variant) -> f64 {
    match value {
        Variant::Real(number) => *number,
        Variant::Integer(number) => *number as f64,
        Variant::String(text) => tjs_string_to_real(&text.to_string()),
        Variant::Void | Variant::Object(_) | Variant::Octet(_) => 0.0,
    }
}

/// Deferred `onTimer` deliveries for the current poll.
///
/// The reference `tTJSNI_BaseTimer::Fire` does not call the action: it
/// **posts** `onTimer` to the owner (`TimerIntf.cpp:100`) with the mode's
/// priority flag (`TimerIntf.cpp:86-98`) and the event loop delivers the
/// queued events later, exclusive first, then normal, then idle
/// (`EventIntf.cpp:426-519`). This is the L3 half of that model: the L2
/// callback enqueues one entry per fire, and [`timer_posts_poll`] drains the
/// queue after the L2 registry advanced, ordering by the mode captured at
/// fire time.
///
/// A schedule write while the queue is draining cancels the timer's pending
/// entries the way the reference's `CancelEvents` does, tracked by the
/// per-timer generation counter: [`post_on_timer`] stamps each entry with the
/// current generation and [`sync_schedule`] bumps it for the writes the
/// reference cancels on (`SetEnabled(false)`, `SetInterval`), so the drain
/// skips a cancelled entry.
#[derive(Default)]
struct TimerPosts {
    /// Posts in fire order; [`timer_posts_poll`] sorts a copy by priority
    /// before delivery.
    pending: Vec<TimerPost>,
    /// Cancellation generation per timer. An absent entry is generation 0.
    generation: Map<TimerId, u64>,
    /// How many entries of `pending` belong to each timer.
    ///
    /// The index is what the capacity clamp asks: how many `onTimer` events
    /// does this timer still have queued. It is maintained wherever the
    /// queue changes — a push, a timer's posts being dropped, the drain — so
    /// it always holds the queue's own count, and a firing timer reads it in
    /// one lookup instead of walking the whole queue.
    queued: Map<TimerId, u64>,
}

impl TimerPosts {
    /// How many posts `id` has queued.
    fn queued_for(&self, id: TimerId) -> u64 {
        self.queued.get(&id).copied().unwrap_or(0)
    }

    /// Queue `count` posts for `id`.
    fn push(&mut self, id: TimerId, mode: i64, generation: u64, count: u64) {
        for _ in 0..count {
            self.pending.push(TimerPost {
                id,
                mode,
                generation,
            });
        }
        *self.queued.entry(id).or_insert(0) += count;
    }

    /// Drop every post of `id`, with the count that went with them.
    fn forget(&mut self, id: TimerId) {
        self.pending.retain(|post| post.id != id);
        self.queued.remove(&id);
    }

    /// Take the whole queue out for delivery.
    ///
    /// Nothing is queued any more, so every timer's count starts over.
    fn take_pending(&mut self) -> Vec<TimerPost> {
        self.queued.clear();
        std::mem::take(&mut self.pending)
    }
}

/// One queued `onTimer` posting: the timer, the mode captured at fire time,
/// and the schedule generation it was posted under.
struct TimerPost {
    id: TimerId,
    mode: i64,
    generation: u64,
}

/// The delivery priority of a `tTVPAsyncTriggerMode` (`EventIntf.h:312`):
/// exclusive events are delivered before normal events, which are delivered
/// before idle events (`EventIntf.cpp:426-519`).
fn mode_priority(mode: i64) -> u8 {
    match mode {
        // atmExclusive
        1 => 0,
        // atmAtIdle
        2 => 2,
        // atmNormal (0) and anything unrecognized
        _ => 1,
    }
}

/// Queue the `onTimer` postings for the fires of `id` a delivery replays.
///
/// The effective capacity is 65535 for the no-limit sentinel (`0`) and the
/// binding's capacity otherwise; a non-positive capacity posts nothing. The
/// engine hands this function the whole replay count in one call, so it clamps
/// once and queues at most the room the capacity leaves: a backlog that does
/// not fit is dropped. The clamp is O(1) in the replay length — a process
/// suspended for an hour queues at most `cap` postings, not one per interval.
/// A negative capacity is already expressed by not arming the engine timer
/// (`sync_schedule`).
///
/// The room the capacity leaves is the capacity minus the posts the timer
/// still has queued, and that count comes from the queue's own index: the
/// clamp costs one lookup, not a walk over the whole queue, so a frame that
/// fires a thousand timers pays a thousand lookups and not a million post
/// reads.
fn post_on_timer(services: &CompatServices, id: TimerId, fires: u64) {
    let mut posts = services.state::<TimerPosts>();
    let (mode, capacity) = {
        let state = services.state::<VisualState>();
        let Some(binding) = state.timers.get(&id) else {
            return;
        };
        (binding.mode, binding.capacity)
    };
    // `TimerIntf.cpp:76-77`: `0` is the "no limit" sentinel.
    let cap = if capacity == 0 { 65535 } else { capacity };
    if cap <= 0 {
        return;
    }
    // `cap` is positive here, so its magnitude is its value and the
    // conversion is total for every capacity that reaches this point.
    let cap = cap.unsigned_abs();
    let queued = posts.queued_for(id);
    let count = fires.min(cap.saturating_sub(queued));
    if count == 0 {
        return;
    }
    let generation = posts.generation.get(&id).copied().unwrap_or(0);
    posts.push(id, mode, generation, count);
}

/// Bump `id`'s cancellation generation, invalidating every entry already
/// queued for it (the reference `CancelEvents`, `TimerIntf.cpp:62-67`).
fn cancel_pending(services: &CompatServices, id: TimerId) {
    let mut posts = services.state::<TimerPosts>();
    let entry = posts.generation.entry(id).or_insert(0);
    *entry = entry.wrapping_add(1);
}

/// Drop all queue state for a torn-down timer, so a long session does not
/// accumulate generation entries for ids that can never be reused.
fn forget_posts(services: &CompatServices, id: TimerId) {
    let mut posts = services.state::<TimerPosts>();
    posts.forget(id);
    posts.generation.remove(&id);
}

/// Whether a queued post may still be delivered: its timer has not been
/// invalidated and no schedule write cancelled it since it was posted.
fn timer_post_is_live(services: &CompatServices, id: TimerId, generation: u64) -> bool {
    if !services.state::<VisualState>().timers.contains_key(&id) {
        return false;
    }
    services
        .state::<TimerPosts>()
        .generation
        .get(&id)
        .copied()
        .unwrap_or(0)
        == generation
}

// ---------------------------------------------------------------------------
// Timer (L3 adapter over the L2 `engine_api::TimerState` registry)
// ---------------------------------------------------------------------------

/// The number of live `Timer` bindings in the dispatch state.
///
/// A host diagnostic: `timer_destroy` removes the binding, so a count that
/// grows across create/drop cycles is a retention leak.
pub(crate) fn binding_count(services: &CompatServices) -> usize {
    services.state::<VisualState>().timers.len()
}

fn timer_cleanup(engine: *mut c_void) -> DropHook<TimerInst> {
    Rc::new(move |inst: &mut TimerInst| {
        log::trace!("Timer destroyed: {:?}", inst.id);
        timer_invalidate(engine, inst);
    })
}

/// `Timer(actionOwner[, actionName])` — retain the action owner and register
/// the L2 timer.
///
/// Reference `tTJSNI_BaseTimer::Construct` (`TimerIntf.cpp:34-51`):
/// * `numparams < 1` raises `TJS_E_BADPARAMCOUNT` (`TimerIntf.cpp:41-42`) —
///   a missing argument is an error, our message text may differ;
/// * a second argument replaces the `TVPActionName == "action"` default only
///   when it is present and not void (`TimerIntf.cpp:48-49`); `""` selects
///   the "call the owner itself" dispatch;
/// * `param[0]` becomes the action owner *unconditionally*
///   (`param[0]->AsObjectClosure()`, `TimerIntf.cpp:51`) — a non-object
///   (e.g. `new Timer(42)`) yields an empty closure that is silently never
///   invoked, so it must not raise here.
///
/// The L2 timer starts at the reference defaults (`TimerImpl.cpp:361-366`):
/// interval 1000 ms, **disabled** — `create_interval` arms by contract, so
/// the constructor disarms it again and only a script `enabled = true`
/// arms it for real. `Capacity` is kept in the binding only: it bounds
/// *queued* `onTimer` events (`TimerIntf.cpp:69-92`), never fires, so it
/// never narrows the schedule.
fn timer_ctor(
    engine: *mut c_void,
    inst: &mut TimerInst,
    arguments: &[Variant],
    owner: Weak<dyn Dispatch>,
) -> Result<(), ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error("Timer: constructor requires an action owner"));
    };
    let Ok((_resolved, ctx)) = bound(engine) else {
        return Err(engine_error("Timer: compat context is not bound"));
    };
    // Any first argument is accepted; a non-object becomes an empty closure
    // that the native `onTimer` never invokes.
    let action_owner = match first {
        Variant::Object(closure) if !closure.is_null() => Some(first.clone()),
        _ => None,
    };
    // Reference `if(numparams >= 2 && param[1]->Type() != tvtVoid)
    // ActionName = *param[1]` (`TimerIntf.cpp:48-49`).
    let action_name = match arguments.get(1) {
        Some(value) if !matches!(value, Variant::Void) => variant_string(value),
        _ => DEFAULT_ACTION_NAME.to_string(),
    };
    if inst.id.is_some() {
        return Err(engine_error("Timer: already constructed"));
    }
    // SAFETY: the caller resolved `ctx` from the installed binding.
    let services = unsafe { ctx.services() };
    let Some(timer_ptr) = services.timer() else {
        return Err(engine_error("Timer: timer registry is not attached"));
    };
    // The reference constructs the timer disabled with a 1000 ms interval
    // (`TimerImpl.cpp:361-366`). `create_interval` arms by contract, so the
    // fresh timer is disarmed immediately; the binding starts `enabled =
    // false`, and only a script `enabled = true` arms it (through the
    // schedule sync).
    let id = {
        // SAFETY: `attach_timer` guarantees the pointer stays valid.
        let timer = unsafe { &mut *timer_ptr };
        let id = timer
            .create_interval(DEFAULT_INTERVAL_MS, timer_callback(engine))
            .map_err(|error| engine_error(format!("Timer: {error}")))?;
        timer
            .set_enabled(id, false)
            .map_err(|error| engine_error(format!("Timer: {error}")))?;
        id
    };
    services.state::<VisualState>().timers.insert(
        id,
        TimerBinding {
            action_owner,
            owner,
            action_name,
            mode: 0,
            capacity: DEFAULT_TIMER_CAPACITY,
            interval_units: DEFAULT_INTERVAL_UNITS,
            enabled: false,
            armed: false,
        },
    );
    inst.id = Some(id);
    Ok(())
}

/// Reference `tTJSNI_Timer::Invalidate` (`TimerImpl.cpp:378-382`) plus
/// `tTJSNI_BaseTimer::Invalidate` (`TimerIntf.cpp:53-60`): remove the timer
/// from the thread, cancel the queued events and drop `Owner` /
/// `ActionOwner`.
fn timer_invalidate(engine: *mut c_void, inst: &mut TimerInst) {
    let (Some(id), Ok((_resolved, ctx))) = (inst.id.take(), bound(engine)) else {
        return;
    };
    // SAFETY: the caller resolved `ctx` from the installed binding.
    let services = unsafe { ctx.services() };
    // Reference `CancelEvents()` + `Owner`/`ActionOwner` release: the entry's
    // drop releases both retentions, so `timer_poll` has nothing to dispatch.
    services.state::<VisualState>().timers.remove(&id);
    forget_posts(services, id);
    // Reference `tTVPTimerThread::Remove(this)`: the timer must not tick
    // again, and `timer_poll` must stop reporting an armed timer.
    if let Some(timer) = services.timer() {
        // SAFETY: `attach_timer` guarantees the pointer stays valid.
        let _ = unsafe { &mut *timer }.remove(id);
    }
}

/// Build the L2 callback that performs the reference-faithful `onTimer`
/// dispatch for a timer registered by [`timer_ctor`].
fn timer_callback(engine: *mut c_void) -> TimerCallback {
    Box::new(move |id, fires| {
        // SAFETY: `engine` is the live pointer the native ABI passed to this
        // timer's constructor; L2 only invokes callbacks from the frame's
        // timer delivery, which requires the same bound context, so `bound`
        // resolves it the same way every other native does.
        let Ok((_resolved, ctx)) = bound(engine) else {
            log::warn!("Timer {id:?}: compat context is not bound; fire dropped");
            return;
        };
        // SAFETY: the caller resolved `ctx` from the installed binding.
        let services = unsafe { ctx.services() };
        post_on_timer(services, id, fires);
    })
}

/// Dispatch `id`'s `onTimer` — always the object's `onTimer` **member**
/// (`EventIntf.cpp:104`: `Target->FuncCall(0, "onTimer", ...)`), so a script
/// subclass override wins; the native member then invokes the constructor's
/// action owner (see [`invoke_action`]).
///
/// Delivery failures are logged and never disable the timer — the reference
/// has no disable-on-error path in `TimerIntf.cpp`/`TimerImpl.cpp`.
fn dispatch_on_timer(services: &CompatServices, id: TimerId) {
    let owner = {
        let state = services.state::<VisualState>();
        state
            .timers
            .get(&id)
            .and_then(|timer| timer.owner.upgrade())
    };
    log::trace!("timer {id:?}: dispatching (owner {})", owner.is_some());
    let Some(owner) = owner else {
        log::debug!("Timer {id:?}: no timer object handle; onTimer fire skipped");
        return;
    };
    let on_timer = TjsString::from("onTimer");
    if let Err(error) = owner.func_call(&on_timer, Some(&[]), Some(owner.as_ref())) {
        // Reference: `onTimer` returns `TJS_S_OK` whatever happened
        // (`TimerIntf.cpp:169`) and no reference code path disables a timer
        // because its callback failed — keep delivering.
        log::warn!("Timer {id:?}: onTimer dispatch failed ({error}); the timer stays enabled");
    }
}

/// Invoke the retained action for `id` (`Timer.onTimer`).
fn invoke_action(
    services: &CompatServices,
    id: TimerId,
    target: Option<Rc<dyn Dispatch>>,
) -> Result<(), String> {
    let (action, action_name) = {
        let mut state = services.state::<VisualState>();
        match state.timers.get_mut(&id) {
            Some(binding) => (binding.action_owner.take(), binding.action_name.clone()),
            None => return Ok(()),
        }
    };
    let Some(action) = action else {
        return Ok(());
    };
    let restore = |action: Variant| {
        if let Some(binding) = services.state::<VisualState>().timers.get_mut(&id) {
            binding.action_owner = Some(action);
        } else {
            drop(action);
        }
    };
    let Variant::Object(ref closure) = action else {
        restore(action);
        return Ok(());
    };
    let Some(object) = closure.object() else {
        restore(action);
        return Ok(());
    };
    if !object.is_valid() {
        restore(action);
        return Ok(());
    }
    let event: Rc<dyn Dispatch> = Rc::new(CustomObject::new([TjsString::from("Dictionary")]));
    if let Err(error) = event.prop_set(
        &TjsString::from("type"),
        MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY,
        &Variant::String(TjsString::from("onTimer")),
        Some(event.as_ref()),
    ) {
        restore(action);
        return Err(error.to_string());
    }
    if let Some(target) = target
        && let Err(error) = event.prop_set(
            &TjsString::from("target"),
            MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY,
            &Variant::Object(Closure::bound(target)),
            Some(event.as_ref()),
        )
    {
        restore(action);
        return Err(error.to_string());
    }
    let event_arg = Variant::Object(Closure::bound(event));
    let result = if action_name.is_empty() {
        object.func_call(
            &TjsString::new(),
            Some(&[event_arg]),
            closure.objthis().map(Rc::as_ref),
        )
    } else {
        let member = TjsString::from(action_name.as_str());
        object.func_call(&member, Some(&[event_arg]), Some(object.as_ref()))
    };
    restore(action);
    result.map(|_| ()).map_err(|error| error.to_string())
}

/// The native `onTimer` method: dispatch the constructor's action owner.
fn timer_on_timer(
    engine: *mut c_void,
    inst: &mut TimerInst,
    _arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Ok((_resolved, ctx)) = bound(engine) else {
        return Err(engine_error("Timer.onTimer: compat context is not bound"));
    };
    let Some(id) = inst.id else {
        log::trace!("Timer.onTimer: the timer is not constructed; nothing to dispatch");
        return Ok(Variant::Void);
    };
    // SAFETY: the caller resolved `ctx` from the installed binding.
    let services = unsafe { ctx.services() };
    let target = inst.self_dispatch.as_ref().and_then(Weak::upgrade);
    if let Err(error) = invoke_action(services, id, target) {
        log::warn!("Timer {id:?}: action dispatch failed ({error}); the timer stays enabled");
    }
    Ok(Variant::Void)
}

// ---------------------------------------------------------------------------
// Schedule sync: the binding decides, L2 executes
// ---------------------------------------------------------------------------

/// The binding's interval in whole L2 milliseconds, rounded **up** so the
/// L2 deadline is never shorter than the reference's, or `None` when the
/// fixed-point value is not strictly positive as a `tjs_int64`.
///
/// `0` and wrapped negatives are not representable in L2 (the reference
/// thread skips a zero interval outright, `TimerImpl.cpp:125`, and a
/// wrapped value would be an ~8775-year interval): in both cases L3 keeps
/// the timer *unarmed* while the binding keeps reporting the script's
/// values verbatim.
fn armable_interval_ms(interval_units: u64) -> Option<u64> {
    let signed = interval_units as i64;
    (signed > 0).then(|| interval_ms_ceil(interval_units))
}

/// `ceil(units / 65536)` — the sub-ms fixed point rounded up to ms.
fn interval_ms_ceil(interval_units: u64) -> u64 {
    interval_units.div_ceil(1 << SUBMILLI_FRAC_BITS)
}

/// Push `interval_ms` into L2 (no-op when the binding's value is not
/// representable, i.e. `None`).
fn push_interval(timer: &mut TimerState, id: TimerId, interval_ms: Option<u64>) {
    let Some(interval_ms) = interval_ms else {
        return;
    };
    if let Err(error) = timer.set_interval(id, interval_ms) {
        log::warn!("Timer {id:?}: set_interval({interval_ms}) failed ({error})");
    }
}

/// Arm or disarm `id` in L2, logging a (cannot-happen) typed error instead
/// of unwinding out of a property setter.
fn push_enabled(timer: &mut TimerState, id: TimerId, enabled: bool) {
    if let Err(error) = timer.set_enabled(id, enabled) {
        log::warn!("Timer {id:?}: set_enabled({enabled}) failed ({error})");
    }
}

/// Reconcile the L2 schedule with `id`'s binding after a script write.
///
/// * `want` is whether the reference-equivalent state calls for an armed L2
///   timer: `enabled && capacity >= 0 && interval > 0`. The reference's two
///   never-post cases — a negative `Capacity` (`TimerIntf.cpp:76-84`) and a
///   non-positive interval (`TimerImpl.cpp:125`) — keep the timer *unarmed*
///   in L2 while the binding still reports `enabled = true`; writing a
///   valid value arms it for real.
/// * A transition into armed injects `now` and pushes the binding's current
///   interval first, so the first fire is one interval after the write —
///   the reference's `NextTick = GetTickCount() + Interval`
///   (`TimerImpl.cpp:274-276`).
/// * A transition out just drops the L2 deadline.
/// * `rearm_interval` (set by the `interval` setter) additionally re-arms an
///   already-armed timer from `now`, like `tTVPTimerThread::SetInterval`
///   (`TimerImpl.cpp:294-301`) — cancelling that round's pending fire. A
///   capacity or enabled write that changes nothing leaves a pending fire
///   untouched (`SetCapacity` only stores).
fn sync_schedule(
    services: &CompatServices,
    id: TimerId,
    now: u64,
    rearm_interval: bool,
    cancel_events: bool,
) {
    let (want, interval_ms, was_armed) = {
        let state = services.state::<VisualState>();
        let Some(binding) = state.timers.get(&id) else {
            // The binding vanished re-entrantly (teardown during the write):
            // there is nothing left to schedule.
            return;
        };
        let interval_ms = armable_interval_ms(binding.interval_units);
        let want = binding.enabled && binding.capacity >= 0 && interval_ms.is_some();
        (want, interval_ms, binding.armed)
    };
    // The reference cancels a timer's queued events on `SetEnabled(false)`
    // (`tTVPTimerThread::SetEnabled`, `TimerImpl.cpp:277-281`) and on
    // `SetInterval` while enabled (`TimerImpl.cpp:294-301`); `SetCapacity`
    // only stores (`TimerIntf.cpp:234-236`). `cancel_events` carries that
    // per-write distinction; bump the delivery generation so any queued post
    // is dropped.
    if cancel_events {
        cancel_pending(services, id);
    }
    let Some(timer_ptr) = services.timer() else {
        log::debug!("Timer {id:?}: no timer registry is attached; the schedule write is dropped");
        return;
    };
    // SAFETY: `attach_timer` guarantees the pointer stays valid. The block
    // below never invokes a callback (no script runs here), so no
    // `VisualState` borrow is held across it either.
    let timer = unsafe { &mut *timer_ptr };
    match (was_armed, want) {
        (false, true) => {
            // Arm for real: inject the write's timestamp, push the binding's
            // interval (L2 may never have seen the current value), then arm.
            timer.now_ms = now;
            push_interval(timer, id, interval_ms);
            push_enabled(timer, id, true);
        }
        (true, false) => push_enabled(timer, id, false),
        // Staying armed: only an `interval` write re-arms from `now`.
        (true, true) if rearm_interval => {
            timer.now_ms = now;
            push_interval(timer, id, interval_ms);
        }
        // Staying disarmed: the binding's interval is pushed at the next
        // arming, so L2 needs nothing now.
        _ => {}
    }
    if was_armed != want {
        let mut state = services.state::<VisualState>();
        if let Some(binding) = state.timers.get_mut(&id) {
            binding.armed = want;
        }
    }
}

// ---------------------------------------------------------------------------
// Properties
// ---------------------------------------------------------------------------

/// `timer.interval` — the reference fixed-point readback converted to a
/// double (`TimerIntf.cpp:186-188`): always a TJS `Real`.
fn timer_interval_get(engine: *mut c_void, inst: &TimerInst) -> Result<Variant, ObjectError> {
    let Ok((_resolved, ctx)) = bound(engine) else {
        return Err(engine_error("Timer.interval: compat context is not bound"));
    };
    let units = match inst.id {
        Some(id) => {
            // SAFETY: the caller resolved `ctx` from the installed binding.
            unsafe { ctx.services() }
                .state::<VisualState>()
                .timers
                .get(&id)
                .map_or(DEFAULT_INTERVAL_UNITS, |timer| timer.interval_units)
        }
        None => DEFAULT_INTERVAL_UNITS,
    };
    Ok(Variant::Real(units as f64 * (1.0 / SUBMILLI_SCALE)))
}

/// `timer.interval = v` — the reference fixed-point setter
/// (`TimerIntf.cpp:196-197`) plus the L2 schedule update.
fn timer_interval_set(
    engine: *mut c_void,
    inst: &mut TimerInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let Ok((_resolved, ctx)) = bound(engine) else {
        return Err(engine_error("Timer.interval: compat context is not bound"));
    };
    let requested = variant_f64(value);
    let Some(id) = inst.id else {
        return Ok(Variant::Void);
    };
    // SAFETY: the caller resolved `ctx` from the installed binding.
    let services = unsafe { ctx.services() };
    let units = ((requested * SUBMILLI_SCALE) + 0.5) as i64 as u64;
    let now = {
        let Some(timer_ptr) = services.timer() else {
            return Err(engine_error(
                "Timer.interval: timer registry is not attached",
            ));
        };
        // SAFETY: `attach_timer` guarantees the pointer stays valid; the read
        // ends before the schedule sync borrows the registry mutably.
        unsafe { &*timer_ptr }.now_ms
    };
    {
        let mut state = services.state::<VisualState>();
        let Some(binding) = state.timers.get_mut(&id) else {
            return Ok(Variant::Void);
        };
        binding.interval_units = units;
    }
    sync_schedule(services, id, now, true, true);
    Ok(Variant::Void)
}

/// `timer.enabled` — what the script set (`TimerIntf.cpp:204-208`), read
/// back **verbatim** from the binding.
fn timer_enabled_get(engine: *mut c_void, inst: &TimerInst) -> Result<Variant, ObjectError> {
    let Ok((_resolved, ctx)) = bound(engine) else {
        return Err(engine_error("Timer.enabled: compat context is not bound"));
    };
    let enabled = match inst.id {
        Some(id) => {
            // SAFETY: the caller resolved `ctx` from the installed binding.
            unsafe { ctx.services() }
                .state::<VisualState>()
                .timers
                .get(&id)
                .is_some_and(|binding| binding.enabled)
        }
        None => false,
    };
    Ok(Variant::Integer(i64::from(enabled)))
}

/// `timer.enabled = v` — store the script value verbatim and re-derive the
/// L2 arming.
fn timer_enabled_set(
    engine: *mut c_void,
    inst: &mut TimerInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let Ok((_resolved, ctx)) = bound(engine) else {
        return Err(engine_error("Timer.enabled: compat context is not bound"));
    };
    let enabled = variant_bool(value);
    let Some(id) = inst.id else {
        log::trace!("Timer.enabled -> {enabled} but the instance has no id");
        return Ok(Variant::Void);
    };
    // SAFETY: the caller resolved `ctx` from the installed binding.
    let services = unsafe { ctx.services() };
    let now = {
        let Some(timer_ptr) = services.timer() else {
            return Err(engine_error(
                "Timer.enabled: timer registry is not attached",
            ));
        };
        // SAFETY: `attach_timer` guarantees the pointer stays valid; the read
        // ends before the schedule sync borrows the registry mutably.
        unsafe { &*timer_ptr }.now_ms
    };
    {
        let mut state = services.state::<VisualState>();
        let Some(binding) = state.timers.get_mut(&id) else {
            return Ok(Variant::Void);
        };
        binding.enabled = enabled;
    }
    sync_schedule(services, id, now, false, !enabled);
    let armed = services
        .state::<VisualState>()
        .timers
        .get(&id)
        .map(|binding| binding.armed);
    log::trace!("Timer {id:?}: enabled -> {enabled} (engine armed: {armed:?})");
    Ok(Variant::Void)
}

/// `timer.capacity` — the script-visible reference `Capacity` (default 6),
/// read back **verbatim** including `0` and negatives.
fn timer_capacity_get(engine: *mut c_void, inst: &TimerInst) -> Result<Variant, ObjectError> {
    let Ok((_resolved, ctx)) = bound(engine) else {
        return Err(engine_error("Timer.capacity: compat context is not bound"));
    };
    let Some(id) = inst.id else {
        return Ok(Variant::Integer(DEFAULT_TIMER_CAPACITY));
    };
    // SAFETY: the caller resolved `ctx` from the installed binding.
    let capacity = unsafe { ctx.services() }
        .state::<VisualState>()
        .timers
        .get(&id)
        .map_or(DEFAULT_TIMER_CAPACITY, |timer| timer.capacity);
    Ok(Variant::Integer(capacity))
}

/// `timer.capacity = n` — store the script value verbatim and re-derive the
/// L2 arming.
fn timer_capacity_set(
    engine: *mut c_void,
    inst: &mut TimerInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let Ok((_resolved, ctx)) = bound(engine) else {
        return Err(engine_error("Timer.capacity: compat context is not bound"));
    };
    let requested = variant_i64(value);
    let Some(id) = inst.id else {
        return Ok(Variant::Void);
    };
    // SAFETY: the caller resolved `ctx` from the installed binding.
    let services = unsafe { ctx.services() };
    let now = {
        let Some(timer_ptr) = services.timer() else {
            return Err(engine_error(
                "Timer.capacity: timer registry is not attached",
            ));
        };
        // SAFETY: `attach_timer` guarantees the pointer stays valid; the read
        // ends before the schedule sync borrows the registry mutably.
        unsafe { &*timer_ptr }.now_ms
    };
    {
        let mut state = services.state::<VisualState>();
        let Some(binding) = state.timers.get_mut(&id) else {
            return Ok(Variant::Void);
        };
        binding.capacity = requested;
    }
    sync_schedule(services, id, now, false, false);
    Ok(Variant::Void)
}

/// `timer.mode` (the TVP `tTVPAsyncTriggerMode`, kept in L3).
fn timer_mode_get(engine: *mut c_void, inst: &TimerInst) -> Result<Variant, ObjectError> {
    let Ok((_resolved, ctx)) = bound(engine) else {
        return Err(engine_error("Timer.mode: compat context is not bound"));
    };
    let Some(id) = inst.id else {
        return Ok(Variant::Integer(0));
    };
    // SAFETY: the caller resolved `ctx` from the installed binding.
    let mode = unsafe { ctx.services() }
        .state::<VisualState>()
        .timers
        .get(&id)
        .map_or(0, |timer| timer.mode);
    Ok(Variant::Integer(mode))
}

fn timer_mode_set(
    engine: *mut c_void,
    inst: &mut TimerInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let Ok((_resolved, ctx)) = bound(engine) else {
        return Err(engine_error("Timer.mode: compat context is not bound"));
    };
    let mode = variant_i64(value);
    let Some(id) = inst.id else {
        return Ok(Variant::Void);
    };
    // SAFETY: the caller resolved `ctx` from the installed binding.
    if let Some(timer) = unsafe { ctx.services() }
        .state::<VisualState>()
        .timers
        .get_mut(&id)
    {
        timer.mode = mode;
    }
    Ok(Variant::Void)
}

/// Deliver the `onTimer` events the timer registry queued and return
/// whether any timer remains **armed** (the `system::continuous_handler_poll`
/// convention): a timer the script disabled
/// or that the reference would never post (negative capacity, non-positive
/// interval) does not keep the frame loop polling.
///
/// The registry's pump belongs to the engine: it advances the registry and
/// its callbacks post the `onTimer` events (see [`timer_callback`]). This
/// step delivers the posts the pump produced and reports the armed state.
///
/// The frame body does not call this: the engine advances the timer registry
/// before it runs, so [`timer_posts_poll`] already finds the posts here.
///
/// Delivery failures inside the callbacks are logged by
/// [`dispatch_on_timer`] and never disable the timer — the reference has no
/// disable-on-error path in `TimerIntf.cpp`/`TimerImpl.cpp`.
///
/// # Errors
///
/// Returns [`CompatError::Engine`] when the L2 timer registry is not
/// attached to the host.
pub fn timer_poll(ctx: &mut CompatCtx) -> Result<bool, CompatError> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let attached = unsafe { ctx.services() }.timer().is_some();
    if !attached {
        return Err(CompatError::Engine("timer registry is not attached".into()));
    }
    timer_posts_poll(ctx)?;
    // L3 mirrors what it pushed to L2 (`TimerBinding::armed`).
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let any_armed = unsafe { ctx.services() }
        .state::<VisualState>()
        .timers
        .values()
        .any(|binding| binding.armed);
    Ok(any_armed)
}

/// Deliver the `onTimer` postings queued since the last drain and return
/// whether the queue held any.
///
/// The L2 registry's callbacks only enqueue; this is the L3 delivery step. The
/// frame body runs it first, after L2 advanced the registry, so the events the
/// advance produced are delivered in the frame that produced them. Ordering is
/// the reference event queue's: exclusive before normal before idle
/// (`EventIntf.cpp:426-519`). The queue is taken out whole, so a handler that
/// posts again lands in the next drain rather than re-entering the VM
/// mid-drain.
///
/// # Errors
///
/// Returns [`CompatError::Engine`] when the L2 timer registry is not
/// attached to the host, so the queue cannot be drained against a live
/// registry. A delivery failure inside a handler is logged and never
/// disables the timer.
pub(crate) fn timer_posts_poll(ctx: &mut CompatCtx) -> Result<bool, CompatError> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    let mut posts = {
        let mut queue = services.state::<TimerPosts>();
        queue.take_pending()
    };
    if posts.is_empty() {
        return Ok(false);
    }
    posts.sort_by_key(|post| mode_priority(post.mode));
    for post in posts {
        if !timer_post_is_live(services, post.id, post.generation) {
            continue;
        }
        dispatch_on_timer(services, post.id);
    }
    Ok(true)
}

fn payload_cell(
    instance: &dyn NativeObject,
) -> Result<&std::cell::RefCell<TimerInst>, ObjectError> {
    instance
        .payload()
        .downcast_ref::<std::cell::RefCell<TimerInst>>()
        .ok_or_else(|| engine_error("Timer: invalid native instance"))
}

fn timer_class(engine: *mut c_void) -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        (
            "Timer",
            native_seam::instance::<TimerInst>(|_inst, _arguments, _objthis| Ok(Variant::Void)),
        ),
        (
            "onTimer",
            native_seam::instance::<TimerInst>(move |inst, arguments, _objthis| {
                timer_on_timer(engine, inst, arguments)
            }),
        ),
        (
            "interval",
            native_seam::property::<TimerInst>(
                move |inst| timer_interval_get(engine, inst),
                Some(move |inst: &mut TimerInst, value: &Variant| {
                    timer_interval_set(engine, inst, value)
                }),
                class_only,
            ),
        ),
        (
            "enabled",
            native_seam::property::<TimerInst>(
                move |inst| timer_enabled_get(engine, inst),
                Some(move |inst: &mut TimerInst, value: &Variant| {
                    timer_enabled_set(engine, inst, value)
                }),
                class_only,
            ),
        ),
        (
            "capacity",
            native_seam::property::<TimerInst>(
                move |inst| timer_capacity_get(engine, inst),
                Some(move |inst: &mut TimerInst, value: &Variant| {
                    timer_capacity_set(engine, inst, value)
                }),
                class_only,
            ),
        ),
        (
            "mode",
            native_seam::property::<TimerInst>(
                move |inst| timer_mode_get(engine, inst),
                Some(move |inst: &mut TimerInst, value: &Variant| {
                    timer_mode_set(engine, inst, value)
                }),
                class_only,
            ),
        ),
        (
            "finalize",
            native_seam::instance::<TimerInst>(move |inst, _arguments, _objthis| {
                timer_invalidate(engine, inst);
                Ok(Variant::Void)
            }),
        ),
    ];
    let class = NativeClass::new(
        "Timer",
        Rc::new(()),
        table,
        Some(Rc::new(move |class, arguments| {
            let instance = NativeInstance::with_drop(
                class,
                "Timer",
                TimerInst::default(),
                Some(timer_cleanup(engine)),
            );
            let receiver: Rc<dyn Dispatch> = instance.clone();
            {
                let cell = payload_cell(instance.as_ref())?;
                let mut payload = cell.borrow_mut();
                let owner = Rc::downgrade(&receiver);
                payload.self_dispatch = Some(Weak::clone(&owner));
                timer_ctor(engine, &mut payload, arguments, owner)?;
            }
            native_seam::class_named_constructor(class, &receiver, |_arguments| Ok(()))?;
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    );
    class.set_base_constructor(move |class, receiver| {
        let instance = NativeInstance::with_drop(
            class,
            "Timer",
            TimerInst::default(),
            Some(timer_cleanup(engine)),
        );
        let native: Rc<dyn NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        {
            let cell = payload_cell(instance.as_ref())?;
            cell.borrow_mut().self_dispatch = Some(Rc::downgrade(receiver));
        }
        let owner = Rc::downgrade(receiver);
        class.install_named_constructor(receiver, move |arguments, instance| {
            let cell = payload_cell(instance.as_ref())?;
            let mut payload = cell.borrow_mut();
            timer_ctor(engine, &mut payload, arguments, Weak::clone(&owner))?;
            Ok(Variant::Void)
        })?;
        Ok(Some(instance))
    });
    class
}

pub(super) fn register_timer_class(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let engine = unsafe { ctx.engine() }.raw() as *mut c_void;
    ctx.register_rust_class(timer_class(engine))
}
