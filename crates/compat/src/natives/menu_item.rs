//! The `MenuItem` native class: a logical menu tree over a Rust payload.
//!
//! A class object and every instance it makes come from one Rust member table.
//! The payload holds only the node id, a weak handle to its script object and
//! the constructed flag; the per-binding dispatch state owns the tree, the
//! retained action owner and window, and the cached child array.
//!
//! The item flags are plain logical state. `HMENU` reports zero and `popup`
//! returns the success value after the same argument conversions, while the
//! click path checks the enabled chain and the nearest window before calling
//! `onClick` on the item object.

#![allow(unsafe_code)]

use std::any::Any;
use std::cell::RefCell;
use std::ffi::c_void;
use std::rc::{Rc, Weak};

use tjs::native_seam::{self, MemberFn, NativeObject};
use tjs::vm::runtime::bridge::{CHandle, SharedGlobals, retain_host_object};
use tjs::vm::runtime::object::{
    Dispatch, MemberFlags, MirrorChanges, NamedConstructor, PropertyCall,
};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{
    DetachedValue, NativeInstance, ObjectError, RetainedValue, Tjs2Engine, Tjs2ValueId, TjsValue,
};

use crate::collections::Map;
use crate::native_util::services;
use crate::native_util::{class_only, engine_error, payload_cell, variant_bool, variant_string};
use crate::natives::construct;
use crate::natives::system::{EngineBinding, resolve, system_events_disabled};
use crate::script::{ScriptOptions, ScriptScope};
use crate::{CompatCtx, CompatError, CompatServices};

// ---------------------------------------------------------------------------
// Dispatch state
// ---------------------------------------------------------------------------

struct MenuNode {
    caption: String,
    checked: bool,
    enabled: bool,
    radio: bool,
    group: i64,
    visible: bool,
    shortcut: String,
    parent: Option<u64>,
    children: Vec<u64>,
    retained_children: Map<u64, DetachedValue>,
    action_owner: Option<DetachedValue>,
    window: Option<DetachedValue>,
    self_object: Option<Weak<dyn Dispatch>>,
    children_array: Option<DetachedValue>,
    children_dirty: bool,
}

impl Default for MenuNode {
    fn default() -> Self {
        Self {
            caption: String::new(),
            checked: false,
            enabled: true,
            radio: false,
            group: 0,
            visible: true,
            shortcut: String::new(),
            parent: None,
            children: Vec::new(),
            retained_children: Map::default(),
            action_owner: None,
            window: None,
            self_object: None,
            children_array: None,
            children_dirty: true,
        }
    }
}

#[derive(Default)]
struct MenuState {
    nodes: Map<u64, MenuNode>,
    next_id: u64,
    /// The class the registry published, so an item can be made on it without
    /// reaching for it through a script.
    class: Option<Weak<tjs::NativeClass>>,
}

/// The per-item flags `windowEx.dll` attaches to a `MenuItem`.
///
/// Every item carries its own flags, so a released item's flags are released
/// with its payload.
#[derive(Default)]
pub(crate) struct MenuItemExFlags {
    pub(crate) right_justify: bool,
    pub(crate) bmp_item: bool,
    pub(crate) bmp_checked: bool,
    pub(crate) bmp_unchecked: bool,
}

/// The payload of one instance. The fields are shared so a constructor member
/// can fill in an instance that already received member writes.
#[derive(Default)]
pub(crate) struct MenuItemInst {
    id: Option<u64>,
    attached: bool,
    self_object: Option<Weak<dyn Dispatch>>,
    /// The instance's own dispatch handle, held weakly so the payload never
    /// roots its object. A member body records its script deliveries here,
    /// and the instance runs them once its payload borrow is released.
    self_dispatch: Option<Weak<dyn Dispatch>>,
    /// The flags `windowEx.dll` keeps for this item.
    pub(crate) ex: MenuItemExFlags,
}

/// The instance that owns one payload cell.
///
/// A member body queues its script deliveries on it: the handle is the
/// instance whose `call_member` borrowed the payload, so it is also the
/// instance that runs them when the borrow ends.
fn owning_dispatch(payload: &MenuItemInst) -> Result<Rc<dyn Dispatch>, ObjectError> {
    payload
        .self_dispatch
        .as_ref()
        .and_then(Weak::upgrade)
        .ok_or(ObjectError::InvalidObject)
}

/// Values published by the class object.
struct MenuClassState {
    text_to_keycode: Variant,
    keycode_to_text: Variant,
}

/// The class handle, resolved by a table member when it needs to map an
/// argument object back to this class's instance.
type ClassHandle = Rc<RefCell<Option<Weak<tjs::NativeClass>>>>;

// ---------------------------------------------------------------------------
// Marshalling
// ---------------------------------------------------------------------------

fn bound(engine: *mut c_void, what: &str) -> Result<(EngineBinding, CompatCtx), ObjectError> {
    let resolved = resolve(engine)
        .ok_or_else(|| engine_error(format!("MenuItem.{what}: compat context is not bound")))?;
    let ctx = resolved.ctx();
    Ok((resolved, ctx))
}

fn variant_i64(value: &Variant) -> Result<i64, ObjectError> {
    match value {
        Variant::Object(closure) if closure.is_null() => {
            Err(engine_error("value is null, not an integer"))
        }
        Variant::Object(_) => Err(engine_error("value is an object, not an integer")),
        Variant::Octet(_) => Err(engine_error("value is an octet, not an integer")),
        _ => value
            .to_integer()
            .map_err(|error| engine_error(error.to_string())),
    }
}

/// Retain an object argument, whether the script handed over an engine object
/// or a Rust object published through an engine anchor.
fn retain_argument(
    host: &Tjs2Engine,
    value: &Variant,
    services: &CompatServices,
    what: &str,
) -> Result<DetachedValue, ObjectError> {
    let Variant::Object(closure) = value else {
        return Err(engine_error(format!("MenuItem.{what}: expected an object")));
    };
    let object = closure
        .object()
        .ok_or_else(|| engine_error(format!("MenuItem.{what}: the object is null")))?;
    match object.engine_id() {
        Some(id) => host
            .duplicate_retained(id)
            .map_err(|error| engine_error(format!("MenuItem.{what}: {error}"))),
        None => retain_host_object(host, object, &services.script_globals())
            .map_err(|error| engine_error(format!("MenuItem.{what}: {error}"))),
    }
}

/// A retained object as a variant the member call can return.
fn object_variant(host: &Tjs2Engine, raw: Tjs2ValueId) -> Result<Variant, ObjectError> {
    let duplicate = host
        .duplicate_retained(raw)
        .map_err(|error| engine_error(format!("MenuItem: {error}")))?;
    let handle = CHandle::new(Rc::new(host.share()), duplicate)?;
    Ok(Variant::Object(Closure::bound(Rc::new(handle))))
}

fn class_from(handle: &ClassHandle) -> Result<Rc<tjs::NativeClass>, ObjectError> {
    handle
        .borrow()
        .as_ref()
        .and_then(|weak| weak.upgrade())
        .ok_or(ObjectError::InvalidObject)
}

/// Resolve the Rust instance behind an argument object. An engine proxy keeps
/// the class-named constructor as a member outside the engine; that member
/// carries the instance it was installed on as its receiver.
fn instance_for(
    class: &Rc<tjs::NativeClass>,
    object: &Rc<dyn Dispatch>,
) -> Option<Rc<dyn NativeObject>> {
    if let Some(instance) = class.instance_for_lookup(Some(object.as_ref())) {
        return Some(instance);
    }
    let member = object.rust_member(&TjsString::from(class.name()))?;
    let Variant::Object(closure) = member else {
        return None;
    };
    let receiver = closure.objthis()?;
    class.instance_for_lookup(Some(receiver.as_ref()))
}

fn item_id_from_arg(
    class: &Rc<tjs::NativeClass>,
    value: &Variant,
) -> Result<Option<u64>, ObjectError> {
    let Variant::Object(closure) = value else {
        return Ok(None);
    };
    let Some(object) = closure.object() else {
        return Ok(None);
    };
    let Some(instance) = instance_for(class, object) else {
        return Ok(None);
    };
    let cell = payload_cell::<MenuItemInst>(instance.as_ref())?;
    Ok(cell.borrow().id)
}

fn self_object(payload: &MenuItemInst) -> Result<Rc<dyn Dispatch>, ObjectError> {
    payload
        .self_object
        .as_ref()
        .and_then(|weak| weak.upgrade())
        .ok_or(ObjectError::InvalidObject)
}

fn with_node<T>(
    services: &CompatServices,
    id: u64,
    f: impl FnOnce(&MenuNode) -> T,
) -> Result<T, ObjectError> {
    let state = services.state::<MenuState>();
    state
        .nodes
        .get(&id)
        .map(f)
        .ok_or(ObjectError::InvalidObject)
}

fn node_id(payload: &MenuItemInst, what: &str) -> Result<u64, ObjectError> {
    payload
        .id
        .ok_or_else(|| engine_error(format!("MenuItem.{what}: this item is not constructed")))
}

/// Detach `child_id` from `parent_id`, if it is a child.
fn detach_child(state: &mut MenuState, parent_id: u64, child_id: u64) -> Option<DetachedValue> {
    let mut released = None;
    if let Some(parent) = state.nodes.get_mut(&parent_id) {
        if let Some(index) = parent.children.iter().position(|&child| child == child_id) {
            parent.children.remove(index);
            parent.children_dirty = true;
        }
        released = parent.retained_children.remove(&child_id);
    }
    if let Some(child) = state.nodes.get_mut(&child_id) {
        child.parent = None;
    }
    released
}

fn child_object(state: &MenuState, child_id: u64) -> Option<Rc<dyn Dispatch>> {
    state.nodes.get(&child_id)?.self_object.as_ref()?.upgrade()
}

/// Anchor a child object without a state borrow held: mirroring a Rust object
/// reads its native members, and those members read the same state.
fn retain_child(
    host: &Tjs2Engine,
    globals: &SharedGlobals,
    object: &Rc<dyn Dispatch>,
) -> Result<DetachedValue, ObjectError> {
    retain_host_object(host, object, globals).map_err(|error| {
        log::debug!("compat.menu: a child could not be retained: {error}");
        engine_error(format!("MenuItem: a child could not be retained: {error}"))
    })
}

fn insert_child(
    host: &Tjs2Engine,
    services: &CompatServices,
    state: &mut MenuState,
    parent_id: u64,
    child_id: u64,
    index: usize,
) -> Result<Option<DetachedValue>, ObjectError> {
    if !state.nodes.contains_key(&parent_id) || !state.nodes.contains_key(&child_id) {
        return Err(engine_error("MenuItem: the item no longer exists"));
    }
    let mut cursor = Some(parent_id);
    while let Some(current) = cursor {
        if current == child_id {
            return Err(engine_error(
                "MenuItem: inserting here would create a cycle",
            ));
        }
        cursor = state.nodes.get(&current).and_then(|node| node.parent);
    }
    let old = match state.nodes.get(&child_id).and_then(|node| node.parent) {
        Some(old_parent) => detach_child(state, old_parent, child_id),
        None => None,
    };
    let retention = match child_object(state, child_id) {
        Some(object) => {
            let globals = services.script_globals();
            let retained = match retain_child(host, &globals, &object) {
                Ok(retained) => Some(retained),
                Err(error) => {
                    log::debug!("compat.menu: {error:?}");
                    None
                }
            };
            drop(globals);
            retained
        }
        None => None,
    };
    {
        let parent = state
            .nodes
            .get_mut(&parent_id)
            .ok_or(ObjectError::InvalidObject)?;
        let index = index.min(parent.children.len());
        parent.children.insert(index, child_id);
        parent.children_dirty = true;
        if let Some(retention) = retention {
            parent.retained_children.insert(child_id, retention);
        }
    }
    if let Some(child) = state.nodes.get_mut(&child_id) {
        child.parent = Some(parent_id);
    }
    Ok(old)
}

fn can_deliver(state: &MenuState, id: u64) -> bool {
    let mut current = Some(id);
    while let Some(id) = current {
        let Some(node) = state.nodes.get(&id) else {
            return false;
        };
        if !node.enabled {
            return false;
        }
        current = node.parent;
    }
    true
}

fn window_chain(state: &MenuState, id: u64) -> Option<Tjs2ValueId> {
    let mut current = Some(id);
    while let Some(id) = current {
        let node = state.nodes.get(&id)?;
        if let Some(window) = node.window.as_ref() {
            return Some(window.raw_id());
        }
        current = node.parent;
    }
    None
}

fn window_can_deliver(host: &Tjs2Engine, window: Tjs2ValueId) -> bool {
    match host.member(window, "visible") {
        Ok(TjsValue::Integer(visible)) => visible != 0,
        Ok(TjsValue::Real(visible)) => visible != 0.0,
        Ok(_) => false,
        Err(error) => {
            log::debug!("MenuItem: window.visible is not readable ({error})");
            false
        }
    }
}

fn do_save_system_variables(host: &Tjs2Engine, ctx: &CompatCtx) {
    let scripts = ScriptScope::new(host, ctx);
    let Ok(RetainedValue::Object(kag)) = scripts.evaluate(
        "kag",
        "MenuItem.saveSystemVariables",
        ScriptOptions::default(),
    ) else {
        return;
    };
    if let Err(error) = host.call_member(kag.raw_id(), "saveSystemVariables", &[]) {
        log::debug!("MenuItem: kag.saveSystemVariables: {error}");
    }
}

fn index_of(state: &MenuState, id: u64) -> usize {
    let Some(parent) = state.nodes.get(&id).and_then(|node| node.parent) else {
        return 0;
    };
    state
        .nodes
        .get(&parent)
        .and_then(|parent| parent.children.iter().position(|&child| child == id))
        .unwrap_or(0)
}

fn release_node(engine: *mut c_void, id: u64) {
    let Ok((_resolved, ctx)) = bound(engine, "destroy") else {
        return;
    };
    let services = services(&ctx);
    let removed = {
        let mut state = services.state::<MenuState>();
        if let Some(parent) = state.nodes.get(&id).and_then(|node| node.parent)
            && let Some(parent) = state.nodes.get_mut(&parent)
            && let Some(index) = parent.children.iter().position(|&child| child == id)
        {
            parent.children.remove(index);
            parent.children_dirty = true;
        }
        let children: Vec<u64> = state
            .nodes
            .get(&id)
            .map_or_else(Vec::new, |node| node.children.clone());
        for child in children {
            if let Some(node) = state.nodes.get_mut(&child) {
                node.parent = None;
            }
        }
        state.nodes.remove(&id)
    };
    drop(removed);
}

/// Release this item's resources and cascade the same operation to its
/// children. The retentions are taken first so dropping them cannot re-enter
/// the tree while it is borrowed.
fn invalidate_node(engine: *mut c_void, id: u64) {
    let Ok((resolved, ctx)) = bound(engine, "invalidate") else {
        return;
    };
    let services = services(&ctx);
    let (taken, children) = {
        let mut state = services.state::<MenuState>();
        let Some(node) = state.nodes.get_mut(&id) else {
            return;
        };
        let children = std::mem::take(&mut node.children);
        node.children_dirty = true;
        node.parent = None;
        (
            (
                node.action_owner.take(),
                node.window.take(),
                node.children_array.take(),
                std::mem::take(&mut node.retained_children),
            ),
            children,
        )
    };
    let objects: Vec<Rc<dyn Dispatch>> = {
        let state = services.state::<MenuState>();
        children
            .iter()
            .filter_map(|child| state.nodes.get(child))
            .filter_map(|node| node.self_object.as_ref())
            .filter_map(|weak| weak.upgrade())
            .collect()
    };
    for object in &objects {
        if let Ok(anchor) =
            retain_host_object(resolved.engine(), object, &services.script_globals())
            && let Err(error) = resolved.engine().invalidate_retained(anchor.raw_id())
        {
            log::debug!("MenuItem.invalidate: child invalidate failed: {error}");
        }
    }
    drop(objects);
    drop(taken);
}

// ---------------------------------------------------------------------------
// Construction
// ---------------------------------------------------------------------------

fn new_node(services: &CompatServices, self_object: Option<Rc<dyn Dispatch>>) -> MenuItemInst {
    let mut state = services.state::<MenuState>();
    let id = state.next_id.max(1);
    state.next_id = id + 1;
    let node = MenuNode {
        self_object: self_object.map(|object| Rc::downgrade(&object)),
        ..MenuNode::default()
    };
    state.nodes.insert(id, node);
    MenuItemInst {
        id: Some(id),
        attached: false,
        self_object: None,
        self_dispatch: None,
        ex: MenuItemExFlags::default(),
    }
}

/// Fill in the node the constructor's instance already owns. A script subclass
/// may have written flags before this call; only the owner, window and a
/// supplied caption are changed.
fn construct_item(
    engine: *mut c_void,
    arguments: &[Variant],
    payload: &mut MenuItemInst,
    self_object: Option<Rc<dyn Dispatch>>,
) -> Result<(), ObjectError> {
    if payload.attached {
        return Err(engine_error("MenuItem: this item is already constructed"));
    }
    let id = node_id(payload, "MenuItem")?;
    let (resolved, ctx) = bound(engine, "MenuItem")?;
    let services = services(&ctx);
    let host = resolved.engine();

    let action_owner = match arguments.first() {
        None => None,
        Some(Variant::Object(closure)) if closure.is_null() => None,
        Some(Variant::Object(_)) => Some(retain_argument(
            host,
            &arguments[0],
            services,
            "constructor",
        )?),
        Some(_) => return Err(engine_error("MenuItem: the action owner is not an object")),
    };
    let (window, caption) = match arguments.get(1) {
        Some(Variant::Object(closure)) if !closure.is_null() => {
            let object = retain_argument(host, &arguments[1], services, "constructor")?;
            match crate::CompatCtx::native_instance_id(host, object.raw_id(), &["Window"]) {
                Ok(Some(_)) => (Some(object), None),
                Ok(None) => {
                    return Err(engine_error(
                        "MenuItem: the second argument is not a Window",
                    ));
                }
                Err(error) => {
                    return Err(engine_error(format!("MenuItem: window lookup: {error}")));
                }
            }
        }
        Some(second) => (None, Some(variant_string(second))),
        None => (None, None),
    };
    {
        let mut state = services.state::<MenuState>();
        if let Some(node) = state.nodes.get_mut(&id) {
            if let Some(caption) = caption {
                node.caption = caption;
            }
            node.action_owner = action_owner;
            node.window = window;
            if let Some(object) = &self_object {
                node.self_object = Some(Rc::downgrade(object));
            }
        }
    }
    payload.attached = true;
    payload.self_object = self_object.map(|object| Rc::downgrade(&object));
    Ok(())
}

fn prepare_payload(engine: *mut c_void) -> Result<MenuItemInst, ObjectError> {
    let (_resolved, ctx) = bound(engine, "constructor")?;
    Ok(new_node(services(&ctx), None))
}

fn install_constructor(
    class: &Rc<tjs::NativeClass>,
    receiver: &Rc<dyn Dispatch>,
    engine: *mut c_void,
) -> Result<(), ObjectError> {
    let weak = Rc::downgrade(receiver);
    class.install_named_constructor(receiver, move |arguments, instance| {
        let cell = payload_cell::<MenuItemInst>(instance.as_ref())?;
        let mut payload = cell.borrow_mut();
        construct_item(engine, arguments, &mut payload, weak.upgrade())?;
        Ok(Variant::Void)
    })
}

/// A `MenuItem` object: the runtime instance plus the native teardown an
/// invalidation owes the menu tree.
///
/// The script's `invalidate` reaches [`Dispatch::invalidate`] and nothing
/// else, so the object answers it itself: it invalidates the node's children
/// through the VM (running each child's script `finalize` before its own
/// native teardown) and only then flips its own validity.
struct MenuItemObject {
    engine: *mut c_void,
    instance: Rc<NativeInstance<MenuItemInst>>,
}

impl MenuItemObject {
    fn id(&self) -> Option<u64> {
        payload_cell::<MenuItemInst>(self.instance.as_ref())
            .ok()
            .and_then(|cell| cell.borrow().id)
    }
}

impl NativeObject for MenuItemObject {
    fn dispatch(&self) -> &dyn Dispatch {
        self
    }

    fn payload(&self) -> &dyn Any {
        self.instance.payload()
    }

    fn any(&self) -> &dyn Any {
        self
    }

    fn call_member(
        &self,
        member: usize,
        arguments: &[Variant],
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.instance.call_member(member, arguments, objthis)
    }
}

impl Dispatch for MenuItemObject {
    fn defer(&self, call: tjs::native_seam::DeferredCall) -> Result<(), ObjectError> {
        self.instance.defer(call)
    }

    fn property_pair(
        &self,
        name: &TjsString,
    ) -> Option<(Rc<dyn PropertyCall>, Rc<dyn PropertyCall>)> {
        self.instance.property_pair(name)
    }

    fn define_native_property(
        &self,
        name: &TjsString,
        value: Variant,
        getter: Rc<dyn PropertyCall>,
        setter: Rc<dyn PropertyCall>,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.instance
            .define_native_property(name, value, getter, setter, objthis)
    }

    fn engine_id(&self) -> Option<Tjs2ValueId> {
        self.instance.engine_id()
    }

    fn object_id(&self) -> Option<u64> {
        self.instance.object_id()
    }

    fn call_generation(&self) -> Option<u64> {
        self.instance.call_generation()
    }

    fn is_host_proxy(&self) -> bool {
        self.instance.is_host_proxy()
    }

    fn fallback(&self) -> Option<Rc<dyn Dispatch>> {
        self.instance.fallback()
    }

    fn set_fallback(&self, fallback: Option<Rc<dyn Dispatch>>) {
        self.instance.set_fallback(fallback)
    }

    fn define_member(
        &self,
        name: &TjsString,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.instance.define_member(name, value, objthis)
    }

    fn mirror_generation(&self) -> Option<u64> {
        self.instance.mirror_generation()
    }

    fn mirror_changes(&self, generation: u64) -> Result<Option<MirrorChanges>, ObjectError> {
        self.instance.mirror_changes(generation)
    }

    fn prop_get(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.instance.prop_get(name, flags, objthis)
    }

    fn prop_get_with(
        &self,
        site: Option<&tjs::vm::runtime::cache::MemberSite>,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.instance.prop_get_with(site, name, flags, objthis)
    }

    fn prop_get_default(&self, objthis: Option<&dyn Dispatch>) -> Result<Variant, ObjectError> {
        self.instance.prop_get_default(objthis)
    }

    fn prop_set_default(
        &self,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.instance.prop_set_default(value, objthis)
    }

    fn is_property_object(&self) -> bool {
        self.instance.is_property_object()
    }

    fn prop_set(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.instance.prop_set(name, flags, value, objthis)
    }

    fn prop_set_through(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Option<Closure>, ObjectError> {
        self.instance.prop_set_through(name, flags, value, objthis)
    }

    fn prop_set_through_with(
        &self,
        site: Option<&tjs::vm::runtime::cache::MemberSite>,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Option<Closure>, ObjectError> {
        self.instance
            .prop_set_through_with(site, name, flags, value, objthis)
    }

    fn delete_member(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.instance.delete_member(name, flags, objthis)
    }

    fn enum_members(
        &self,
        flags: MemberFlags,
        callback: &mut dyn FnMut(&TjsString, u32, &Variant) -> bool,
    ) -> Result<(), ObjectError> {
        self.instance.enum_members(flags, callback)
    }

    fn is_instance_of(
        &self,
        class: &TjsString,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<bool, ObjectError> {
        self.instance.is_instance_of(class, objthis)
    }

    fn class_names(&self) -> Vec<TjsString> {
        self.instance.class_names()
    }

    fn add_class_name(&self, name: &TjsString) -> Result<(), ObjectError> {
        self.instance.add_class_name(name)
    }

    fn text_type(&self) -> Option<TjsString> {
        self.instance.text_type()
    }

    fn set_object_type(&self, text: Option<TjsString>) -> Result<(), ObjectError> {
        self.instance.set_object_type(text)
    }

    fn set_class_display(&self, name: &TjsString) -> Result<(), ObjectError> {
        self.instance.set_class_display(name)
    }

    fn set_call_missing(&self) -> Result<(), ObjectError> {
        self.instance.set_call_missing()
    }

    fn owned_handle(&self) -> Option<Rc<dyn Dispatch>> {
        self.instance.owned_handle()
    }

    fn set_named_constructor(&self, construct: NamedConstructor) -> Result<(), ObjectError> {
        self.instance.set_named_constructor(construct)
    }

    fn named_constructor(&self) -> Option<NamedConstructor> {
        self.instance.named_constructor()
    }

    fn retain_base(&self, base: Rc<dyn Dispatch>) {
        self.instance.retain_base(base)
    }

    fn rust_member(&self, name: &TjsString) -> Option<Variant> {
        self.instance.rust_member(name)
    }

    fn func_member(
        &self,
        name: &TjsString,
        objthis: Option<&dyn Dispatch>,
    ) -> Option<Result<Variant, ObjectError>> {
        self.instance.func_member(name, objthis)
    }

    fn func_call(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.instance.func_call(name, argv, objthis)
    }

    fn func_call_with_caller(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
        caller: &mut dyn tjs::vm::runtime::object::CallerFrame,
    ) -> Option<Result<Variant, ObjectError>> {
        self.instance
            .func_call_with_caller(name, argv, objthis, caller)
    }

    fn create_new(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.instance.create_new(name, argv, objthis)
    }

    fn create_new_with_caller(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
        caller: &mut dyn tjs::vm::runtime::object::CallerFrame,
    ) -> Result<Variant, ObjectError> {
        self.instance
            .create_new_with_caller(name, argv, objthis, caller)
    }

    fn is_valid(&self) -> bool {
        self.instance.is_valid()
    }

    fn invalidate(&self) -> bool {
        if !self.instance.is_valid() {
            return false;
        }
        if let Some(id) = self.id() {
            invalidate_node(self.engine, id);
        }
        self.instance.invalidate()
    }

    fn calls_finalizer(&self) -> bool {
        self.instance.calls_finalizer()
    }

    fn begin_invalidation(&self) -> bool {
        self.instance.begin_invalidation()
    }

    fn finish_invalidation(&self) {
        self.instance.finish_invalidation()
    }
}

fn make_instance(
    class: &Rc<tjs::NativeClass>,
    engine: *mut c_void,
) -> Result<Rc<MenuItemObject>, ObjectError> {
    let payload = prepare_payload(engine)?;
    let id = payload.id;
    let drop_engine = engine;
    let instance = NativeInstance::with_drop(
        class,
        "MenuItem",
        payload,
        Some(Rc::new(move |payload: &mut MenuItemInst| {
            if let Some(id) = payload.id.or(id) {
                release_node(drop_engine, id);
            }
        })),
    );
    let object = Rc::new(MenuItemObject { engine, instance });
    let native: Rc<dyn NativeObject> = object.clone();
    class.index_for(object.as_ref() as &dyn Dispatch, &native);
    let dispatch: Rc<dyn Dispatch> = object.clone();
    payload_cell::<MenuItemInst>(object.as_ref())?
        .borrow_mut()
        .self_dispatch = Some(Rc::downgrade(&dispatch));
    Ok(object)
}

// ---------------------------------------------------------------------------
// Item properties
// ---------------------------------------------------------------------------

fn caption_get(engine: *mut c_void, payload: &MenuItemInst) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine, "caption")?;
    let id = node_id(payload, "caption")?;
    let caption = with_node(services(&ctx), id, |node| node.caption.clone())?;
    Ok(Variant::String(TjsString::from(caption)))
}

fn caption_set(
    engine: *mut c_void,
    payload: &MenuItemInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine, "caption")?;
    let id = node_id(payload, "caption")?;
    let caption = variant_string(value);
    let mut state = services(&ctx).state::<MenuState>();
    if let Some(node) = state.nodes.get_mut(&id) {
        node.caption = caption;
    }
    drop(state);
    Ok(Variant::Void)
}

fn shortcut_get(engine: *mut c_void, payload: &MenuItemInst) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine, "shortcut")?;
    let id = node_id(payload, "shortcut")?;
    let shortcut = with_node(services(&ctx), id, |node| node.shortcut.clone())?;
    Ok(Variant::String(TjsString::from(shortcut)))
}

fn shortcut_set(
    engine: *mut c_void,
    payload: &MenuItemInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine, "shortcut")?;
    let id = node_id(payload, "shortcut")?;
    let shortcut = variant_string(value);
    let mut state = services(&ctx).state::<MenuState>();
    if let Some(node) = state.nodes.get_mut(&id) {
        node.shortcut = shortcut;
    }
    drop(state);
    Ok(Variant::Void)
}

/// Generate the getter and setter of one boolean flag.
macro_rules! bool_property {
    ($get:ident, $set:ident, $field:ident, $name:literal) => {
        fn $get(engine: *mut c_void, payload: &MenuItemInst) -> Result<Variant, ObjectError> {
            let (_resolved, ctx) = bound(engine, $name)?;
            let id = node_id(payload, $name)?;
            let value = with_node(services(&ctx), id, |node| node.$field)?;
            Ok(Variant::Integer(i64::from(value)))
        }

        fn $set(
            engine: *mut c_void,
            payload: &MenuItemInst,
            value: &Variant,
        ) -> Result<Variant, ObjectError> {
            let (_resolved, ctx) = bound(engine, $name)?;
            let id = node_id(payload, $name)?;
            let value = variant_bool(value);
            let mut state = services(&ctx).state::<MenuState>();
            if let Some(node) = state.nodes.get_mut(&id) {
                node.$field = value;
            }
            drop(state);
            Ok(Variant::Void)
        }
    };
}

bool_property!(enabled_get, enabled_set, enabled, "enabled");
bool_property!(radio_get, radio_set, radio, "radio");
bool_property!(visible_get, visible_set, visible, "visible");

fn checked_get(engine: *mut c_void, payload: &MenuItemInst) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine, "checked")?;
    let id = node_id(payload, "checked")?;
    let checked = with_node(services(&ctx), id, |node| node.checked)?;
    Ok(Variant::Integer(i64::from(checked)))
}

fn checked_set(
    engine: *mut c_void,
    payload: &MenuItemInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine, "checked")?;
    let id = node_id(payload, "checked")?;
    let checked = variant_bool(value);
    let mut state = services(&ctx).state::<MenuState>();
    let (radio, group, parent) = match state.nodes.get(&id) {
        Some(node) => (node.radio, node.group, node.parent),
        None => (false, 0, None),
    };
    if checked
        && radio
        && let Some(parent) = parent
    {
        let siblings: Vec<u64> = state
            .nodes
            .get(&parent)
            .map_or_else(Vec::new, |node| node.children.clone());
        for sibling in siblings {
            if sibling == id {
                continue;
            }
            if let Some(node) = state.nodes.get_mut(&sibling)
                && node.radio
                && node.group == group
            {
                node.checked = false;
            }
        }
    }
    if let Some(node) = state.nodes.get_mut(&id) {
        node.checked = checked;
    }
    drop(state);
    Ok(Variant::Void)
}

fn group_get(engine: *mut c_void, payload: &MenuItemInst) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine, "group")?;
    let id = node_id(payload, "group")?;
    let group = with_node(services(&ctx), id, |node| node.group)?;
    Ok(Variant::Integer(group))
}

fn group_set(
    engine: *mut c_void,
    payload: &MenuItemInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine, "group")?;
    let id = node_id(payload, "group")?;
    let group = variant_i64(value)?;
    let mut state = services(&ctx).state::<MenuState>();
    if let Some(node) = state.nodes.get_mut(&id) {
        node.group = group;
    }
    drop(state);
    Ok(Variant::Void)
}

fn index_get(engine: *mut c_void, payload: &MenuItemInst) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine, "index")?;
    let id = node_id(payload, "index")?;
    let state = services(&ctx).state::<MenuState>();
    let index = index_of(&state, id);
    drop(state);
    Ok(Variant::Integer(index as i64))
}

fn index_set(
    engine: *mut c_void,
    payload: &MenuItemInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let (_resolved, _ctx) = bound(engine, "index")?;
    node_id(payload, "index")?;
    variant_i64(value)?;
    Ok(Variant::Void)
}

fn parent_get(engine: *mut c_void, payload: &MenuItemInst) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine, "parent")?;
    let id = node_id(payload, "parent")?;
    let object = {
        let state = services(&ctx).state::<MenuState>();
        state
            .nodes
            .get(&id)
            .and_then(|node| node.parent)
            .and_then(|parent| state.nodes.get(&parent))
            .and_then(|parent| parent.self_object.as_ref())
            .and_then(|weak| weak.upgrade())
    };
    match object {
        Some(object) => Ok(Variant::Object(Closure::bound(object))),
        None => Ok(Variant::Object(Closure::null())),
    }
}

fn root_get(engine: *mut c_void, payload: &MenuItemInst) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine, "root")?;
    let id = node_id(payload, "root")?;
    let object = {
        let state = services(&ctx).state::<MenuState>();
        let mut current = Some(id);
        let mut root = id;
        while let Some(node_id) = current {
            root = node_id;
            current = state.nodes.get(&node_id).and_then(|node| node.parent);
        }
        state
            .nodes
            .get(&root)
            .and_then(|node| node.self_object.as_ref())
            .and_then(|weak| weak.upgrade())
    };
    match object {
        Some(object) => Ok(Variant::Object(Closure::bound(object))),
        None => Ok(Variant::Object(Closure::null())),
    }
}

fn window_get(engine: *mut c_void, payload: &MenuItemInst) -> Result<Variant, ObjectError> {
    let (resolved, ctx) = bound(engine, "window")?;
    let id = node_id(payload, "window")?;
    let raw = with_node(services(&ctx), id, |node| {
        node.window.as_ref().map(|window| window.raw_id())
    })?;
    match raw {
        Some(raw) => object_variant(resolved.engine(), raw),
        None => Ok(Variant::Object(Closure::null())),
    }
}

/// Rebuild the cached child array from the logical child list.
fn refresh_children_array(
    host: &Tjs2Engine,
    services: &CompatServices,
    id: u64,
) -> Result<(), ObjectError> {
    let (array, objects) = {
        let state = services.state::<MenuState>();
        let Some(node) = state.nodes.get(&id) else {
            return Ok(());
        };
        let Some(array) = node.children_array.as_ref().map(|array| array.raw_id()) else {
            return Ok(());
        };
        let objects: Vec<Rc<dyn Dispatch>> = node
            .children
            .iter()
            .filter_map(|child| state.nodes.get(child))
            .filter_map(|node| node.self_object.as_ref())
            .filter_map(|weak| weak.upgrade())
            .collect();
        (array, objects)
    };
    host.call_member(array, "clear", &[])
        .map_err(|error| engine_error(format!("MenuItem.children: clear failed: {error}")))?;
    let globals = services.script_globals();
    for object in &objects {
        let anchor = retain_host_object(host, object, &globals)
            .map_err(|error| engine_error(format!("MenuItem.children: {error}")))?;
        let duplicate = host
            .duplicate_retained(anchor.raw_id())
            .map_err(|error| engine_error(format!("MenuItem.children: {error}")))?;
        let result = host.call_member(
            array,
            "push",
            &[TjsValue::Retained(duplicate.raw_id().as_ptr() as u64)],
        );
        drop(duplicate);
        result.map_err(|error| engine_error(format!("MenuItem.children: push failed: {error}")))?;
    }
    drop(objects);
    drop(globals);
    let mut state = services.state::<MenuState>();
    if let Some(node) = state.nodes.get_mut(&id) {
        node.children_dirty = false;
    }
    drop(state);
    Ok(())
}

fn children_get(engine: *mut c_void, payload: &MenuItemInst) -> Result<Variant, ObjectError> {
    let (resolved, ctx) = bound(engine, "children")?;
    let id = node_id(payload, "children")?;
    let services = services(&ctx);
    let has_array = {
        let state = services.state::<MenuState>();
        state
            .nodes
            .get(&id)
            .is_some_and(|node| node.children_array.is_some())
    };
    if !has_array {
        let array = construct::array(resolved.engine()).map_err(|error| {
            engine_error(format!(
                "MenuItem.children: could not create the array: {error}"
            ))
        })?;
        let mut state = services.state::<MenuState>();
        if let Some(node) = state.nodes.get_mut(&id)
            && node.children_array.is_none()
        {
            node.children_array = Some(array);
            node.children_dirty = true;
        }
        drop(state);
    }
    let dirty = {
        let state = services.state::<MenuState>();
        state.nodes.get(&id).is_none_or(|node| node.children_dirty)
    };
    if dirty {
        refresh_children_array(resolved.engine(), services, id)?;
    }
    let raw = with_node(services, id, |node| {
        node.children_array.as_ref().map(|array| array.raw_id())
    })?
    .ok_or_else(|| engine_error("MenuItem.children: the array is missing"))?;
    object_variant(resolved.engine(), raw)
}

// ---------------------------------------------------------------------------
// Tree methods
// ---------------------------------------------------------------------------

fn add(
    engine: *mut c_void,
    class_handle: &ClassHandle,
    payload: &MenuItemInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine, "add")?;
    let id = node_id(payload, "add")?;
    let class = class_from(class_handle)?;
    let Some(value) = arguments.first() else {
        return Err(engine_error("MenuItem.add requires a MenuItem"));
    };
    let Ok(Some(child)) = item_id_from_arg(&class, value) else {
        return Err(engine_error("MenuItem.add expects a MenuItem"));
    };
    let services = services(&ctx);
    let (old, index, object) = {
        let mut state = services.state::<MenuState>();
        if state.nodes.get(&child).and_then(|node| node.parent) == Some(id) {
            return Ok(Variant::Void);
        }
        let index = state.nodes.get(&id).map_or(0, |node| node.children.len());
        let old = match state.nodes.get(&child).and_then(|node| node.parent) {
            Some(old_parent) => detach_child(&mut state, old_parent, child),
            None => None,
        };
        let object = child_object(&state, child);
        (old, index, object)
    };
    let retention = match object {
        Some(object) => {
            let globals = services.script_globals();
            let retained = match retain_child(_resolved.engine(), &globals, &object) {
                Ok(retained) => Some(retained),
                Err(error) => {
                    log::debug!("compat.menu: {error:?}");
                    None
                }
            };
            drop(globals);
            retained
        }
        None => None,
    };
    {
        let mut state = services.state::<MenuState>();
        let parent = state.nodes.get_mut(&id).ok_or(ObjectError::InvalidObject)?;
        let index = index.min(parent.children.len());
        parent.children.insert(index, child);
        parent.children_dirty = true;
        if let Some(retention) = retention {
            parent.retained_children.insert(child, retention);
        }
        if let Some(node) = state.nodes.get_mut(&child) {
            node.parent = Some(id);
        }
    }
    drop(old);
    Ok(Variant::Void)
}

fn insert(
    engine: *mut c_void,
    class_handle: &ClassHandle,
    payload: &MenuItemInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine, "insert")?;
    let id = node_id(payload, "insert")?;
    if arguments.len() < 2 {
        return Err(engine_error(
            "MenuItem.insert requires an item and an index",
        ));
    }
    let class = class_from(class_handle)?;
    let Ok(Some(child)) = item_id_from_arg(&class, &arguments[0]) else {
        return Err(engine_error("MenuItem.insert expects a MenuItem"));
    };
    let index = variant_i64(&arguments[1])?;
    let index = usize::try_from(index.max(0))
        .map_err(|_| engine_error("MenuItem.insert: the index is out of range"))?;
    let services = services(&ctx);
    let old = {
        let mut state = services.state::<MenuState>();
        if state.nodes.get(&child).and_then(|node| node.parent) == Some(id) {
            return Ok(Variant::Void);
        }
        insert_child(_resolved.engine(), services, &mut state, id, child, index)?
    };
    drop(old);
    Ok(Variant::Void)
}

fn remove(
    engine: *mut c_void,
    class_handle: &ClassHandle,
    payload: &MenuItemInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine, "remove")?;
    let id = node_id(payload, "remove")?;
    let class = class_from(class_handle)?;
    let Some(value) = arguments.first() else {
        return Err(engine_error("MenuItem.remove requires a MenuItem"));
    };
    let Ok(Some(child)) = item_id_from_arg(&class, value) else {
        return Err(engine_error("MenuItem.remove expects a MenuItem"));
    };
    let services = services(&ctx);
    let released = {
        let mut state = services.state::<MenuState>();
        detach_child(&mut state, id, child)
    };
    drop(released);
    Ok(Variant::Void)
}

fn popup(arguments: &[Variant]) -> Result<Variant, ObjectError> {
    if arguments.len() < 3 {
        return Err(engine_error("MenuItem.popup requires flags, x and y"));
    }
    for value in &arguments[..3] {
        variant_i64(value)?;
    }
    Ok(Variant::Integer(1))
}

fn fire_click(engine: *mut c_void, payload: &MenuItemInst) -> Result<Variant, ObjectError> {
    let (resolved, ctx) = bound(engine, "fireClick")?;
    let id = node_id(payload, "fireClick")?;
    let services = services(&ctx);
    let host = resolved.engine();
    let (object, deliver) = {
        let state = services.state::<MenuState>();
        let object = state
            .nodes
            .get(&id)
            .and_then(|node| node.self_object.as_ref())
            .and_then(|weak| weak.upgrade());
        let enabled = can_deliver(&state, id);
        let window = enabled.then(|| window_chain(&state, id)).flatten();
        (object, window)
    };
    let Some(object) = object else {
        return Ok(Variant::Void);
    };
    let Some(window) = deliver else {
        return Ok(Variant::Void);
    };
    if !window_can_deliver(host, window) {
        return Ok(Variant::Void);
    }
    let anchor = retain_host_object(host, &object, &services.script_globals())?;
    let receiver = owning_dispatch(payload)?;
    if !system_events_disabled(services)
        && let Ok(self_obj) = host.duplicate_retained(anchor.raw_id())
    {
        // The item's `onClick` runs game script, so it waits for this member's
        // payload borrow to end; the native `onClick` queues its own action
        // dispatch the same way.
        receiver.defer(Box::new(move || {
            if let Err(error) = host.call_member(self_obj.raw_id(), "onClick", &[]) {
                log::warn!("MenuItem.fireClick: onClick handler failed: {error}");
            }
            Ok(Variant::Void)
        }))?;
    }
    // The system variables are saved after the click dispatch.
    receiver.defer(Box::new(move || {
        let (resolved, ctx) = bound(engine, "fireClick")?;
        do_save_system_variables(resolved.engine(), &ctx);
        Ok(Variant::Void)
    }))?;
    Ok(Variant::Void)
}

fn on_click(engine: *mut c_void, payload: &MenuItemInst) -> Result<Variant, ObjectError> {
    let (resolved, ctx) = bound(engine, "onClick")?;
    let id = node_id(payload, "onClick")?;
    let services = services(&ctx);
    let host = resolved.engine();
    let owner = with_node(services, id, |node| {
        node.action_owner.as_ref().map(|owner| owner.raw_id())
    })?;
    let Some(owner) = owner else {
        return Ok(Variant::Void);
    };
    let object = self_object(payload)?;
    let anchor = retain_host_object(host, &object, &services.script_globals())?;
    let event = construct::dictionary(host)
        .map_err(|error| engine_error(format!("MenuItem.onClick: {error}")))?;
    host.set_member(
        event.raw_id(),
        "type",
        &TjsValue::String("onClick".to_string()),
    )
    .map_err(|error| engine_error(format!("MenuItem.onClick: {error}")))?;
    let target = host
        .duplicate_retained(anchor.raw_id())
        .map_err(|error| engine_error(format!("MenuItem.onClick: {error}")))?;
    let result = host.set_member(
        event.raw_id(),
        "target",
        &TjsValue::Retained(target.raw_id().as_ptr() as u64),
    );
    drop(target);
    result.map_err(|error| engine_error(format!("MenuItem.onClick: {error}")))?;
    let action_event = host
        .duplicate_retained(event.raw_id())
        .map_err(|error| engine_error(format!("MenuItem.onClick: {error}")))?;
    // The action owner runs game script, so the call waits for this member's
    // payload borrow to end.
    owning_dispatch(payload)?.defer(Box::new(move || {
        let result = host.call_member(
            owner,
            "action",
            &[TjsValue::Retained(action_event.raw_id().as_ptr() as u64)],
        );
        if let Err(error) = result {
            log::debug!("MenuItem.onClick: action owner dispatch failed: {error}");
        }
        Ok(Variant::Void)
    }))?;
    Ok(Variant::Void)
}

// ---------------------------------------------------------------------------
// Static shortcut tables
// ---------------------------------------------------------------------------

const SHORTCUT_KEYS: &[(&str, i64)] = &[("BkSp", 8), ("PgUp", 33), ("PgDn", 34)];

fn text_to_keycode(host: &Tjs2Engine) -> Result<DetachedValue, String> {
    let keys: Vec<(String, TjsValue)> = SHORTCUT_KEYS
        .iter()
        .map(|(display, code)| (display.to_lowercase(), TjsValue::Integer(*code)))
        .collect();
    let entries: Vec<(&str, TjsValue)> = keys
        .iter()
        .map(|(key, value)| (key.as_str(), value.clone()))
        .collect();
    construct::dictionary_of(host, &entries)
}

fn keycode_to_text(host: &Tjs2Engine) -> Result<DetachedValue, String> {
    let array = construct::array(host)?;
    for (display, code) in SHORTCUT_KEYS {
        let index = usize::try_from(*code)
            .map_err(|_| format!("the shortcut keycode {code} is not an array index"))?;
        host.set_member(
            array.raw_id(),
            &index.to_string(),
            &TjsValue::String((*display).to_string()),
        )
        .map_err(|error| format!("the shortcut keycode {code} was not stored: {error}"))?;
    }
    Ok(array)
}

fn class_state(engine: &Tjs2Engine) -> Result<MenuClassState, CompatError> {
    let text = text_to_keycode(engine)
        .map_err(|error| CompatError::Register(format!("MenuItem: textToKeycode: {error}")))?;
    let keys = keycode_to_text(engine)
        .map_err(|error| CompatError::Register(format!("MenuItem: keycodeToText: {error}")))?;
    Ok(MenuClassState {
        text_to_keycode: object_variant(engine, text.raw_id()).map_err(|error| {
            CompatError::Register(format!("MenuItem: textToKeycode: {error:?}"))
        })?,
        keycode_to_text: object_variant(engine, keys.raw_id()).map_err(|error| {
            CompatError::Register(format!("MenuItem: keycodeToText: {error:?}"))
        })?,
    })
}

/// The number of live nodes; a growing count across create/drop cycles means a
/// retained item was never released.
pub(crate) fn node_count(services: &CompatServices) -> usize {
    services.state::<MenuState>().nodes.len()
}

// ---------------------------------------------------------------------------
// The one Rust member table
// ---------------------------------------------------------------------------

fn member_get(
    engine: *mut c_void,
    f: fn(*mut c_void, &MenuItemInst) -> Result<Variant, ObjectError>,
) -> MemberFn {
    native_seam::property::<MenuItemInst>(
        move |payload| f(engine, payload),
        None::<fn(&mut MenuItemInst, &Variant) -> Result<Variant, ObjectError>>,
        class_only,
    )
}

fn member_property(
    engine: *mut c_void,
    get: fn(*mut c_void, &MenuItemInst) -> Result<Variant, ObjectError>,
    set: fn(*mut c_void, &MenuItemInst, &Variant) -> Result<Variant, ObjectError>,
) -> MemberFn {
    native_seam::property::<MenuItemInst>(
        move |payload| get(engine, payload),
        Some(move |payload: &mut MenuItemInst, value: &Variant| set(engine, payload, value)),
        class_only,
    )
}

fn rust_class(engine: *mut c_void, state: MenuClassState) -> Rc<tjs::NativeClass> {
    let handle: ClassHandle = Rc::new(RefCell::new(None));
    let text_to_keycode = state.text_to_keycode.clone();
    let keycode_to_text = state.keycode_to_text.clone();
    let mut table: Vec<(&'static str, MemberFn)> = vec![
        (
            "textToKeycode",
            native_seam::class_property(
                move || Ok(text_to_keycode.clone()),
                None::<fn(&Variant) -> Result<Variant, ObjectError>>,
            ),
        ),
        (
            "keycodeToText",
            native_seam::class_property(
                move || Ok(keycode_to_text.clone()),
                None::<fn(&Variant) -> Result<Variant, ObjectError>>,
            ),
        ),
        ("caption", member_property(engine, caption_get, caption_set)),
        (
            "shortcut",
            member_property(engine, shortcut_get, shortcut_set),
        ),
        ("checked", member_property(engine, checked_get, checked_set)),
        ("enabled", member_property(engine, enabled_get, enabled_set)),
        ("radio", member_property(engine, radio_get, radio_set)),
        ("visible", member_property(engine, visible_get, visible_set)),
        ("group", member_property(engine, group_get, group_set)),
        ("index", member_property(engine, index_get, index_set)),
        ("parent", member_get(engine, parent_get)),
        ("root", member_get(engine, root_get)),
        ("window", member_get(engine, window_get)),
        ("children", member_get(engine, children_get)),
        (
            "HMENU",
            native_seam::property::<MenuItemInst>(
                |_payload| Ok(Variant::Integer(0)),
                None::<fn(&mut MenuItemInst, &Variant) -> Result<Variant, ObjectError>>,
                class_only,
            ),
        ),
        (
            "finalize",
            native_seam::instance(move |payload: &mut MenuItemInst, _arguments, _objthis| {
                if let Some(id) = payload.id {
                    invalidate_node(engine, id);
                }
                Ok(Variant::Void)
            }),
        ),
    ];

    let class_handle = Rc::clone(&handle);
    table.push((
        "add",
        native_seam::instance(move |payload: &mut MenuItemInst, arguments, _objthis| {
            add(engine, &class_handle, payload, arguments)
        }),
    ));
    let class_handle = Rc::clone(&handle);
    table.push((
        "insert",
        native_seam::instance(move |payload: &mut MenuItemInst, arguments, _objthis| {
            insert(engine, &class_handle, payload, arguments)
        }),
    ));
    let class_handle = Rc::clone(&handle);
    table.push((
        "remove",
        native_seam::instance(move |payload: &mut MenuItemInst, arguments, _objthis| {
            remove(engine, &class_handle, payload, arguments)
        }),
    ));
    table.push((
        "popup",
        native_seam::instance(move |_payload: &mut MenuItemInst, arguments, _objthis| {
            popup(arguments)
        }),
    ));
    table.push((
        "onClick",
        native_seam::instance(move |payload: &mut MenuItemInst, _arguments, _objthis| {
            on_click(engine, payload)
        }),
    ));
    table.push((
        "fireClick",
        native_seam::instance(move |payload: &mut MenuItemInst, _arguments, _objthis| {
            fire_click(engine, payload)
        }),
    ));

    let class = tjs::NativeClass::new(
        "MenuItem",
        Rc::new(state),
        table,
        Some(Rc::new(move |class, arguments| {
            construct_root(class, engine, arguments)
        })),
    );
    *handle.borrow_mut() = Some(Rc::downgrade(&class));

    class.set_base_constructor(move |class, receiver| {
        let instance = make_instance(class, engine)?;
        let native: Rc<dyn NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        install_constructor(class, receiver, engine)?;
        let dispatch: Rc<dyn Dispatch> = instance;
        Ok(Some(dispatch))
    });
    class
}

/// Build one item on a class, as the class's constructor does.
///
/// This is the one path an item is made through: the class object's
/// construction and the root another member asks for.
fn construct_root(
    class: &Rc<tjs::NativeClass>,
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let instance = make_instance(class, engine)?;
    let receiver: Rc<dyn Dispatch> = instance.clone();
    {
        let cell = payload_cell::<MenuItemInst>(instance.as_ref())?;
        let mut payload = cell.borrow_mut();
        construct_item(engine, arguments, &mut payload, Some(Rc::clone(&receiver)))?;
    }
    install_constructor(class, &receiver, engine)?;
    Ok(Variant::Object(Closure::bound(receiver)))
}

/// Build an item on the class the registry published, with no script running.
///
/// A member that answers with an item — a window's menu root — calls this, so
/// the read borrows no script context and evaluates no code.
///
/// # Errors
///
/// The class is not registered, or the item could not be constructed.
pub(crate) fn create_root(
    ctx: &CompatCtx,
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let class = {
        let state = services(ctx).state::<MenuState>();
        state
            .class
            .as_ref()
            .and_then(Weak::upgrade)
            .ok_or_else(|| engine_error("MenuItem: the class is not registered"))?
    };
    construct_root(&class, engine, arguments)
}

/// Publish the `MenuItem` class through the Rust member-table seam.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let engine = unsafe { ctx.engine() };
    let state = class_state(engine)?;
    let raw = engine.raw() as *mut c_void;
    let class = rust_class(raw, state);
    services(ctx).state::<MenuState>().class = Some(Rc::downgrade(&class));
    engine
        .register_rust_class(class)
        .map_err(CompatError::Register)
}

/// The built-in DLL registers the core class above and adds no surface of its
/// own. The `Window.menu` member belongs to the core `Window` class.
pub fn register_plugin(_ctx: &mut CompatCtx) -> Result<(), CompatError> {
    Ok(())
}
