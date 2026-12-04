//! The `AsyncTrigger` deferred-callback class.
//!
//! A call to `trigger` posts a fire; the frame body's [`async_trigger_poll`]
//! delivers it later by calling the object's `onFire` member, so a script
//! subclass override wins and a re-trigger from inside a handler waits for the
//! next poll. One registry entry per live object owns the retained action and
//! its name; the queue holds a strong handle to each source until delivery.
//!
//! `cached` and `mode` stay on the instance, so they keep their written values
//! after the object is invalidated. `finalize` drops the entry, the action and
//! every fire that object posted; the same cleanup runs when the instance is
//! released without an explicit finalization.

use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::time::Instant;

use tjs::native_seam::{self, MemberFn, NativeClass, NativeInstance, NativeObject};
use tjs::vm::runtime::object::{CustomObject, Dispatch, MemberFlags, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};

use crate::collections::Map;
use crate::native_util::services;
use crate::natives::system::tjs_string_to_integer;
use crate::{CompatCtx, CompatError, CompatServices};

/// The event `type` the action receives.
const EVENT_TYPE: &str = "onFire";

/// The action member used when the constructor's name is omitted or void.
const DEFAULT_ACTION_NAME: &str = "action";

/// A dispatch at least this long is logged, so a slow frame's async poll names
/// the trigger that took the time.
const ASYNC_DISPATCH_LOG_MS: f64 = 5.0;

/// The one member table this class publishes.
type MemberTable = Vec<(&'static str, MemberFn)>;

/// The shared registry, held by the class and by the frame poll.
type SharedState = Rc<RefCell<AsyncTriggerState>>;

/// A native failure with the text a script sees.
fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

/// The write a class object answers for an instance property.
fn class_only() -> ObjectError {
    ObjectError::CallNotServed
}

/// One live trigger: its action and a weak handle to the object it belongs to.
struct AsyncTriggerBinding {
    action: Option<Variant>,
    action_name: Option<String>,
}

/// One queued fire. The strong handle keeps a local trigger alive until the
/// poll delivers it; a cancelled fire drops the handle immediately.
struct PendingTrigger {
    id: u64,
    source: Rc<dyn Dispatch>,
    next_same: Option<usize>,
}

#[derive(Default)]
struct AsyncTriggerState {
    next_id: u64,
    triggers: Map<u64, AsyncTriggerBinding>,
    pending: Vec<Option<PendingTrigger>>,
    chains: Map<u64, usize>,
}

impl AsyncTriggerState {
    /// Register a constructed object and return its handle.
    fn insert(&mut self, action: Variant, action_name: Option<String>) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.triggers.insert(
            id,
            AsyncTriggerBinding {
                action: Some(action),
                action_name,
            },
        );
        id
    }

    /// Remove an entry, releasing its action and every fire it posted.
    fn remove(&mut self, id: u64) {
        self.drop_pending(id);
        self.triggers.remove(&id);
    }

    /// Drop only this trigger's fires, leaving the other fires in order.
    fn drop_pending(&mut self, id: u64) {
        let mut cursor = self.chains.remove(&id);
        while let Some(position) = cursor {
            // The chain links positions this state created, so the slot is
            // there. Taking it also drops the source handle.
            cursor = self.pending[position]
                .take()
                .and_then(|fire| fire.next_same);
        }
    }

    /// Queue a fire at the end of the delivery order.
    fn post(&mut self, id: u64, source: Rc<dyn Dispatch>) {
        let position = self.pending.len();
        let next_same = self.chains.get(&id).copied();
        self.pending.push(Some(PendingTrigger {
            id,
            source,
            next_same,
        }));
        self.chains.insert(id, position);
    }

    /// Post this object's `onFire`; a cached trigger replaces its own fire.
    fn trigger(&mut self, id: u64, cached: bool, source: Rc<dyn Dispatch>) {
        if !self.triggers.contains_key(&id) {
            return;
        }
        if cached {
            self.drop_pending(id);
        }
        self.post(id, source);
    }

    /// Take the fires scheduled for this poll, emptying the queue first so a
    /// trigger issued by a handler waits for the next poll.
    fn take_pending(&mut self) -> Vec<PendingTrigger> {
        let slots = std::mem::take(&mut self.pending);
        self.chains.clear();
        slots.into_iter().flatten().collect()
    }
}

/// The registry handle the class, the instances and the poll all share.
#[derive(Clone)]
struct AsyncTriggerStateHandle(SharedState);

impl Default for AsyncTriggerStateHandle {
    fn default() -> Self {
        Self(Rc::new(RefCell::new(AsyncTriggerState::default())))
    }
}

/// The per-instance payload. The instance holds `cached`/`mode` as live
/// properties and a weak handle to the object whose class chain owns `onFire`.
struct AsyncTriggerInst {
    id: Option<u64>,
    cached: bool,
    mode: i64,
    self_object: Option<Weak<dyn Dispatch>>,
    /// The instance's own dispatch handle, held weakly so the payload never
    /// roots its object. A member body records its script deliveries here,
    /// and the instance runs them once its payload borrow is released.
    self_dispatch: Option<Weak<dyn Dispatch>>,
}

impl Default for AsyncTriggerInst {
    fn default() -> Self {
        Self {
            id: None,
            cached: true,
            mode: 0,
            self_object: None,
            self_dispatch: None,
        }
    }
}

/// The instance that owns one payload cell.
///
/// A member body queues its script deliveries on it: the handle is the
/// instance whose `call_member` borrowed the payload, so it is also the
/// instance that runs them when the borrow ends.
fn owning_dispatch(payload: &AsyncTriggerInst) -> Result<Rc<dyn Dispatch>, ObjectError> {
    payload
        .self_dispatch
        .as_ref()
        .and_then(Weak::upgrade)
        .ok_or(ObjectError::InvalidObject)
}

/// An action taken out of the registry across a member call.
struct TakenAction {
    action: Variant,
    action_name: Option<String>,
}

/// The payload cell an instance member works on.
fn payload_cell(instance: &dyn NativeObject) -> Result<&RefCell<AsyncTriggerInst>, ObjectError> {
    instance
        .payload()
        .downcast_ref::<RefCell<AsyncTriggerInst>>()
        .ok_or(ObjectError::InvalidObject)
}

/// The string form of one TJS variant, for the optional action name.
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
        Variant::Object(closure) => !closure.is_null(),
        Variant::Octet(_) => true,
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

/// The action event dictionary the callback receives.
fn event_variant(
    event_type: &str,
    target: Option<&Rc<dyn Dispatch>>,
) -> Result<Variant, ObjectError> {
    let event: Rc<dyn Dispatch> = Rc::new(CustomObject::new([TjsString::from("Dictionary")]));
    event.prop_set(
        &TjsString::from("type"),
        MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY,
        &Variant::String(TjsString::from(event_type)),
        Some(event.as_ref()),
    )?;
    if let Some(target) = target {
        event.prop_set(
            &TjsString::from("target"),
            MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY,
            &Variant::Object(Closure::bound(Rc::clone(target))),
            Some(event.as_ref()),
        )?;
    }
    Ok(Variant::Object(Closure::bound(event)))
}

/// Take the action out of the registry so a handler can re-enter `trigger` or
/// `cancel` without borrowing the registry twice.
fn take_action(state: &SharedState, id: u64) -> Option<TakenAction> {
    let mut state = state.borrow_mut();
    let binding = state.triggers.get_mut(&id)?;
    Some(TakenAction {
        action: binding.action.take()?,
        action_name: binding.action_name.clone(),
    })
}

/// Restore a taken action, unless the object was destroyed while it ran.
fn restore_action(state: &SharedState, id: u64, action: Variant) {
    if let Some(binding) = state.borrow_mut().triggers.get_mut(&id) {
        binding.action = Some(action);
    }
}

/// Invoke a taken action with its event dictionary.
fn invoke_action(
    state: &SharedState,
    id: u64,
    taken: TakenAction,
    target: Option<&Rc<dyn Dispatch>>,
) -> Result<(), ObjectError> {
    let Variant::Object(closure) = &taken.action else {
        restore_action(state, id, taken.action);
        return Ok(());
    };
    let Some(object) = closure.object().cloned() else {
        restore_action(state, id, taken.action);
        return Ok(());
    };
    if !object.is_valid() {
        restore_action(state, id, taken.action);
        return Ok(());
    }
    let event = match event_variant(EVENT_TYPE, target) {
        Ok(event) => event,
        Err(error) => {
            restore_action(state, id, taken.action);
            return Err(error);
        }
    };
    let result = match &taken.action_name {
        Some(name) => object.func_call(
            &TjsString::from(name.as_str()),
            Some(&[event]),
            Some(object.as_ref()),
        ),
        None => object.func_call(
            &TjsString::new(),
            Some(&[event]),
            closure.objthis().map(|receiver| receiver.as_ref()),
        ),
    };
    restore_action(state, id, taken.action);
    result
        .map(|_| ())
        .map_err(|error| engine_error(format!("AsyncTrigger action failed: {error}")))
}

/// Drop an entry and every fire it posted, keeping `cached`/`mode` readable.
fn release(state: &SharedState, payload: &mut AsyncTriggerInst) {
    if let Some(id) = payload.id.take() {
        state.borrow_mut().remove(id);
    }
}

/// The cleanup attached to an instance's payload.
fn cleanup(state: SharedState) -> Rc<dyn Fn(&mut AsyncTriggerInst)> {
    Rc::new(move |payload| release(&state, payload))
}

/// Construct the instance's action and self handle.
fn construct(
    state: &SharedState,
    payload: &mut AsyncTriggerInst,
    arguments: &[Variant],
    self_object: Option<Rc<dyn Dispatch>>,
) -> Result<(), ObjectError> {
    if payload.id.is_some() {
        return Err(engine_error("AsyncTrigger: already constructed"));
    }
    let action = match arguments.first() {
        Some(Variant::Object(closure)) if !closure.is_null() => closure.clone(),
        _ => {
            return Err(engine_error(
                "AsyncTrigger: constructor requires an action callback",
            ));
        }
    };
    let action_name = match arguments.get(1) {
        None | Some(Variant::Void) => Some(DEFAULT_ACTION_NAME.to_string()),
        Some(value) => {
            let name = variant_string(value);
            if name.is_empty() { None } else { Some(name) }
        }
    };
    let self_object = self_object.ok_or_else(|| engine_error("AsyncTrigger: no object to bind"))?;
    let id = state
        .borrow_mut()
        .insert(Variant::Object(action), action_name);
    payload.id = Some(id);
    payload.self_object = Some(Rc::downgrade(&self_object));
    Ok(())
}

/// Install the class-named constructor on a new object, including a subclass
/// receiver that calls its base explicitly.
fn install_constructor(
    class: &Rc<NativeClass>,
    receiver: &Rc<dyn Dispatch>,
    state: SharedState,
) -> Result<(), ObjectError> {
    let weak = Rc::downgrade(receiver);
    class.install_named_constructor(receiver, move |arguments, instance| {
        let cell = payload_cell(instance.as_ref())?;
        let mut payload = cell.borrow_mut();
        construct(&state, &mut payload, arguments, weak.upgrade())?;
        Ok(Variant::Void)
    })
}

/// The one class object and member table this class publishes.
fn async_trigger_class(state: SharedState) -> Rc<NativeClass> {
    let ctor_state = state.clone();
    let trigger_state = state.clone();
    let cancel_state = state.clone();
    let fire_state = state.clone();
    let cached_state = state.clone();
    let mode_state = state.clone();
    let final_state = state.clone();
    let table: MemberTable = vec![
        (
            "AsyncTrigger",
            native_seam::instance(move |payload: &mut AsyncTriggerInst, arguments, _objthis| {
                let self_object = payload.self_object.as_ref().and_then(|weak| weak.upgrade());
                construct(&ctor_state, payload, arguments, self_object)?;
                Ok(Variant::Void)
            }),
        ),
        (
            "trigger",
            native_seam::instance(
                move |payload: &mut AsyncTriggerInst, _arguments, _objthis| {
                    let Some(id) = payload.id else {
                        return Ok(Variant::Void);
                    };
                    let Some(source) = payload.self_object.as_ref().and_then(|weak| weak.upgrade())
                    else {
                        return Ok(Variant::Void);
                    };
                    trigger_state
                        .borrow_mut()
                        .trigger(id, payload.cached, source);
                    Ok(Variant::Void)
                },
            ),
        ),
        (
            "cancel",
            native_seam::instance(
                move |payload: &mut AsyncTriggerInst, _arguments, _objthis| {
                    if let Some(id) = payload.id {
                        cancel_state.borrow_mut().drop_pending(id);
                    }
                    Ok(Variant::Void)
                },
            ),
        ),
        (
            "onFire",
            native_seam::instance(
                move |payload: &mut AsyncTriggerInst, _arguments, _objthis| {
                    let Some(id) = payload.id else {
                        return Ok(Variant::Void);
                    };
                    let target = payload.self_object.as_ref().and_then(|weak| weak.upgrade());
                    // The action runs game script, so it waits for this
                    // member's payload borrow to end.
                    let queue = Rc::clone(&fire_state);
                    owning_dispatch(payload)?.defer(Box::new(move || {
                        let Some(taken) = take_action(&queue, id) else {
                            return Ok(Variant::Void);
                        };
                        if let Err(error) = invoke_action(&queue, id, taken, target.as_ref()) {
                            log::warn!("AsyncTrigger.onFire: {error}");
                        }
                        Ok(Variant::Void)
                    }))?;
                    Ok(Variant::Void)
                },
            ),
        ),
        (
            "cached",
            native_seam::property::<AsyncTriggerInst>(
                |payload| Ok(Variant::Integer(i64::from(payload.cached))),
                Some(
                    move |payload: &mut AsyncTriggerInst,
                          value: &Variant|
                          -> Result<Variant, ObjectError> {
                        let cached = variant_bool(value);
                        let changed = payload.cached != cached;
                        payload.cached = cached;
                        if changed && let Some(id) = payload.id {
                            cached_state.borrow_mut().drop_pending(id);
                        }
                        Ok(Variant::Void)
                    },
                ),
                class_only,
            ),
        ),
        (
            "mode",
            native_seam::property::<AsyncTriggerInst>(
                |payload| Ok(Variant::Integer(payload.mode)),
                Some(
                    move |payload: &mut AsyncTriggerInst,
                          value: &Variant|
                          -> Result<Variant, ObjectError> {
                        let mode = variant_i64(value);
                        let changed = payload.mode != mode;
                        payload.mode = mode;
                        if changed && let Some(id) = payload.id {
                            mode_state.borrow_mut().drop_pending(id);
                        }
                        Ok(Variant::Void)
                    },
                ),
                class_only,
            ),
        ),
        (
            "finalize",
            native_seam::instance(
                move |payload: &mut AsyncTriggerInst, _arguments, _objthis| {
                    release(&final_state, payload);
                    Ok(Variant::Void)
                },
            ),
        ),
    ];
    let class_state = state.clone();
    let class = NativeClass::new(
        "AsyncTrigger",
        Rc::new(()),
        table,
        Some(Rc::new(move |class, arguments| {
            let instance = NativeInstance::with_drop(
                class,
                "AsyncTrigger",
                AsyncTriggerInst::default(),
                Some(cleanup(class_state.clone())),
            );
            let receiver: Rc<dyn Dispatch> = instance.clone();
            {
                let cell = payload_cell(instance.as_ref())?;
                let mut payload = cell.borrow_mut();
                construct(
                    &class_state,
                    &mut payload,
                    arguments,
                    Some(Rc::clone(&receiver)),
                )?;
                payload.self_dispatch = Some(Rc::downgrade(&receiver));
            }
            install_constructor(class, &receiver, class_state.clone())?;
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    );
    let base_state = state;
    class.set_base_constructor(move |class, receiver| {
        let instance = NativeInstance::with_drop(
            class,
            "AsyncTrigger",
            AsyncTriggerInst::default(),
            Some(cleanup(base_state.clone())),
        );
        let native: Rc<dyn NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        {
            let cell = payload_cell(instance.as_ref())?;
            cell.borrow_mut().self_dispatch = Some(Rc::downgrade(receiver));
        }
        install_constructor(class, receiver, base_state.clone())?;
        Ok(Some(instance))
    });
    class
}

/// Fire every scheduled `AsyncTrigger` (`FrameBody::async_trigger_poll`).
///
/// The queue is taken before any member call, so a fire posted by a handler is
/// delivered on the next frame. Errors from one object are logged and the
/// remaining fires still run.
pub fn async_trigger_poll(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    let state = services(ctx).state::<AsyncTriggerStateHandle>().0.clone();
    let ready = state.borrow_mut().take_pending();
    let on_fire = TjsString::from("onFire");
    for fire in ready {
        let started = Instant::now();
        let result = fire
            .source
            .func_call(&on_fire, Some(&[]), Some(fire.source.as_ref()));
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        if elapsed_ms >= ASYNC_DISPATCH_LOG_MS {
            log::debug!(
                "compat.event: AsyncTrigger on_fire id={} ms={elapsed_ms:.1}",
                fire.id
            );
        }
        if let Err(error) = result {
            log::warn!(
                "compat.event: AsyncTrigger {}: onFire failed ({error})",
                fire.id
            );
        }
    }
    Ok(())
}

/// The number of live `AsyncTrigger` entries; a diagnostic for retention leaks.
pub(crate) fn trigger_count(services: &CompatServices) -> usize {
    services
        .state::<AsyncTriggerStateHandle>()
        .0
        .borrow()
        .triggers
        .len()
}

/// Publish the `AsyncTrigger` class through the Rust member table.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    let state = AsyncTriggerStateHandle::default();
    *services(ctx).state::<AsyncTriggerStateHandle>() = state.clone();
    ctx.register_rust_class(async_trigger_class(state.0))
}
