//! The visual `Window` native class.
//!
//! The class object and every instance it makes come from one Rust member
//! table. A window's payload holds the scene id, the window facts the engine
//! window state does not model, the default draw device, the per-window menu
//! root and the objects the script registered through `Window.add`. The object
//! releases all of it when the script invalidates it and when the script
//! releases it, so the scene drops the window with the window's own state.
#![allow(unsafe_code)]

use std::any::Any;
use std::cell::RefCell;
use std::ffi::c_void;
use std::rc::{Rc, Weak};

use tjs::native_seam::{self, MemberFn, NativeInstance, NativeObject};
use tjs::vm::runtime::bridge::{CHandle, SharedGlobals, retain_host_object};
use tjs::vm::runtime::object::{Dispatch, MemberFlags, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{DetachedValue, NativeClass, RetainedValue, Tjs2Engine, Tjs2ValueId, TjsValue};

use super::common::{
    ObjectHandle, ObjectKind, WindowObject as RegisteredWindowObject, bound, duplicate_object,
    input_ref, scene_mut, scene_ref,
};
use super::{clear_layer_focus, focus_layer_in_input_domain};
use crate::collections::Map;
use crate::native_util::{class_only, engine_error, payload_cell, variant_bool, variant_string};
use crate::native_util::{object_is_valid, services};
use crate::natives::event::event_dictionary;
use crate::natives::system::{EngineBinding, tjs_string_to_integer};
use crate::script::{ScriptOptions, ScriptScope};
use crate::{CompatCtx, CompatError};

/// The client size a window starts with.
const DEFAULT_WINDOW_SIZE: (u32, u32) = (1920, 1080);

/// The refusal every geometry member raises on a full-screen window.
const FULL_SCREEN_REFUSAL: &str = "Invalid property in fullscreen : %1";

// ---------------------------------------------------------------------------
// The instance payload
// ---------------------------------------------------------------------------

/// The per-window flags `windowEx.dll` attaches to a `Window`.
///
/// Every window carries its own `WindowEx` flags, and they live with it.
#[derive(Default)]
pub(crate) struct WindowExFlags {
    pub(crate) disable_resize: bool,
    pub(crate) enable_nc_mouse_event: bool,
    pub(crate) message_hook_all: bool,
    pub(crate) sys_menu: Option<DetachedValue>,
    pub(crate) overlay: Option<DetachedValue>,
}

/// `Window` payload: the scene id plus the window properties the engine window
/// state does not model.
pub(crate) struct WindowInst {
    pub(crate) id: Option<u32>,
    /// Set by the native constructor. Before it runs the window exists but is
    /// not yet registered with the manager; `id` is already allocated so the
    /// pre-construction member writes land.
    attached: bool,
    left: i32,
    top: i32,
    min_width: i32,
    min_height: i32,
    max_width: i32,
    max_height: i32,
    focusable: bool,
    zoom_numer: i64,
    zoom_denom: i64,
    full_screen: bool,
    wait_vsync: bool,
    enable_touch: bool,
    hint_delay: i32,
    mouse_cursor_state: i32,
    ime_mode: i32,
    use_mouse_key: bool,
    trap_key: bool,
    modal: bool,
    /// The border style (0 = `bsNone`).
    border_style: i32,
    stay_on_top: bool,
    touch_scale_threshold: f64,
    touch_rotate_threshold: f64,
    /// The script's `Window.drawDevice` object.
    draw_device: Option<DetachedValue>,
    /// The per-window root `MenuItem`, built on first read and kept so
    /// repeated reads hand the same object back.
    menu_root: RefCell<Option<Rc<dyn Dispatch>>>,
    /// `Window.registerMessageReceiver` entries as `(proc, userdata)`.
    message_receivers: Vec<(i64, i64)>,
    /// The window object's own dispatch handle, held weakly so the payload
    /// never roots its object. A member body records its script deliveries
    /// here, and the instance runs them once the payload borrow is released.
    self_dispatch: Option<Weak<dyn Dispatch>>,
    /// The flags `windowEx.dll` keeps for this window.
    pub(crate) ex: WindowExFlags,
}

impl Default for WindowInst {
    fn default() -> Self {
        Self {
            id: None,
            attached: false,
            left: 0,
            top: 0,
            min_width: 0,
            min_height: 0,
            max_width: 0,
            max_height: 0,
            focusable: true,
            zoom_numer: 1,
            zoom_denom: 1,
            full_screen: false,
            wait_vsync: false,
            enable_touch: false,
            hint_delay: 500,
            mouse_cursor_state: 0,
            ime_mode: 0,
            use_mouse_key: false,
            trap_key: false,
            modal: false,
            border_style: 0,
            stay_on_top: false,
            touch_scale_threshold: 5.0,
            touch_rotate_threshold: 5.0,
            draw_device: None,
            menu_root: RefCell::new(None),
            message_receivers: Vec::new(),
            self_dispatch: None,
            ex: WindowExFlags::default(),
        }
    }
}

impl WindowInst {
    /// The scene id the window holds, once it is created.
    pub(crate) fn scene_id(&self) -> Option<u32> {
        self.id
    }

    /// The window's recorded left position.
    pub(crate) fn left(&self) -> i32 {
        self.left
    }

    /// The window's recorded top position.
    pub(crate) fn top(&self) -> i32 {
        self.top
    }
}

/// The `Window` mouse-velocity sampler.
///
/// The engine input state tracks the live pointer but keeps no mouse velocity
/// of its own, so this state samples the pointer at `Window.getMouseVelocity` and
/// reports the delta since the previous sample per window;
/// `Window.resetMouseVelocity` clears it.
#[derive(Default)]
struct MouseVelocityState {
    /// window scene id → pointer position at the previous sample.
    last: Map<u32, (f32, f32)>,
}

// ---------------------------------------------------------------------------
// The window object
// ---------------------------------------------------------------------------

/// A `Window` object: the runtime instance plus the teardown an invalidation
/// owes the scene.
///
/// The script's `invalidate` reaches [`Dispatch::invalidate`] and nothing else,
/// so the object answers it itself: it takes what the window owns out of the
/// payload, releases it with no payload borrow held (a registered object's
/// `finalize` may read the window), and only then flips its own validity.
struct WindowObject {
    engine: *mut c_void,
    instance: Rc<NativeInstance<WindowInst>>,
}

impl WindowObject {
    /// The payload cell this object's members work on.
    fn cell(&self) -> Result<&RefCell<WindowInst>, ObjectError> {
        payload_cell(self.instance.as_ref())
    }

    /// Everything the window owns, taken out of the payload so the release can
    /// run script with no payload borrow held.
    fn take_owned(&self) -> Option<(u32, Option<DetachedValue>)> {
        let cell = self.cell().ok()?;
        let mut payload = cell.borrow_mut();
        let id = payload.id.take()?;
        Some((id, payload.draw_device.take()))
    }
}

impl Drop for WindowObject {
    fn drop(&mut self) {
        let Some((id, _device)) = self.take_owned() else {
            return;
        };
        release_window(self.engine, id, None);
    }
}

impl NativeObject for WindowObject {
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

impl Dispatch for WindowObject {
    fn defer(&self, call: tjs::native_seam::DeferredCall) -> Result<(), ObjectError> {
        self.instance.defer(call)
    }

    fn property_pair(
        &self,
        name: &TjsString,
    ) -> Option<(
        Rc<dyn tjs::vm::runtime::object::PropertyCall>,
        Rc<dyn tjs::vm::runtime::object::PropertyCall>,
    )> {
        self.instance.property_pair(name)
    }

    fn define_native_property(
        &self,
        name: &TjsString,
        value: Variant,
        getter: Rc<dyn tjs::vm::runtime::object::PropertyCall>,
        setter: Rc<dyn tjs::vm::runtime::object::PropertyCall>,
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

    /// The instance's own handle: the anchor the engine keeps for this window is
    /// a stand-in for the instance, so the store names the instance rather than
    /// this surface around it.
    fn owned_handle(&self) -> Option<Rc<dyn Dispatch>> {
        self.instance.owned_handle()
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

    /// The member a named call reaches, answered by the instance's store.
    fn rust_member(&self, name: &TjsString) -> Option<Variant> {
        self.instance.rust_member(name)
    }

    fn mirror_generation(&self) -> Option<u64> {
        self.instance.mirror_generation()
    }

    fn mirror_changes(
        &self,
        generation: u64,
    ) -> Result<Option<tjs::vm::runtime::object::MirrorChanges>, ObjectError> {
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

    fn set_named_constructor(
        &self,
        construct: tjs::vm::runtime::object::NamedConstructor,
    ) -> Result<(), ObjectError> {
        self.instance.set_named_constructor(construct)
    }

    fn named_constructor(&self) -> Option<tjs::vm::runtime::object::NamedConstructor> {
        self.instance.named_constructor()
    }

    fn retain_base(&self, base: Rc<dyn Dispatch>) {
        self.instance.retain_base(base)
    }

    fn is_valid(&self) -> bool {
        self.instance.is_valid()
    }

    fn invalidate(&self) -> bool {
        if !self.instance.is_valid() {
            return false;
        }
        if let Some((id, device)) = self.take_owned() {
            release_window(self.engine, id, device);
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
}

/// The window object that owns `payload`, for the deliveries it must queue.
fn owning_dispatch(payload: &WindowInst) -> Result<Rc<dyn Dispatch>, ObjectError> {
    payload
        .self_dispatch
        .as_ref()
        .and_then(Weak::upgrade)
        .ok_or(ObjectError::InvalidObject)
}

/// The scene id a `Window` payload carries — the reader behind the runtime's
/// native-instance lookup (`native_instance_id`), which replaces the removed
/// `id`/`nativeId` script members for engine call sites.
pub(super) fn window_seam_payload_id(payload: &dyn Any) -> Option<u32> {
    payload
        .downcast_ref::<RefCell<WindowInst>>()?
        .try_borrow()
        .ok()?
        .scene_id()
}

// ---------------------------------------------------------------------------
// Marshalling
// ---------------------------------------------------------------------------

/// The bound engine and context a member runs on.
fn bind(engine: *mut c_void, member: &str) -> Result<(EngineBinding, CompatCtx), ObjectError> {
    bound(engine).map_err(|_| engine_error(format!("Window.{member}: compat context is not bound")))
}

/// TJS `AsInteger`: numbers pass through, text is read with the integer
/// grammar, the other kinds are zero.
fn variant_integer(value: &Variant) -> i64 {
    match value {
        Variant::Integer(number) => *number,
        Variant::Real(number) => *number as i64,
        Variant::String(text) => tjs_string_to_integer(&text.to_string()),
        Variant::Void | Variant::Octet(_) | Variant::Object(_) => 0,
    }
}

/// TJS `AsReal` for the members that read a real and ignore every other kind.
fn value_as_f64(value: &Variant) -> f64 {
    match value {
        Variant::Real(number) => *number,
        Variant::Integer(number) => *number as f64,
        _ => 0.0,
    }
}

/// The script object a value names, with TJS `null` answering `None`.
fn object_of(value: &Variant) -> Option<&Rc<dyn Dispatch>> {
    match value {
        Variant::Object(closure) => closure.object(),
        _ => None,
    }
}

/// A retained script object as a member result.
fn detached_variant(host: &Tjs2Engine, value: DetachedValue) -> Result<Variant, ObjectError> {
    let handle = CHandle::new(Rc::new(host.share()), value)?;
    Ok(Variant::Object(Closure::bound(Rc::new(handle))))
}

/// A retained id as a member result.
fn object_variant(host: &Tjs2Engine, raw: Tjs2ValueId) -> Result<Variant, ObjectError> {
    let duplicate = host
        .duplicate_retained(raw)
        .map_err(|error| engine_error(format!("Window: {error}")))?;
    detached_variant(host, duplicate)
}

/// A runtime object as a member result.
fn bound_object(object: Rc<dyn Dispatch>) -> Variant {
    Variant::Object(Closure::bound(object))
}

/// TJS `null` as a member result.
fn null_object() -> Variant {
    Variant::Object(Closure::null())
}

/// Retain an object argument on the engine, whether the engine or the runtime
/// holds it.
fn retain_object(
    host: &Tjs2Engine,
    globals: &SharedGlobals,
    value: &Variant,
) -> Result<DetachedValue, ObjectError> {
    let Some(object) = object_of(value) else {
        return Err(engine_error("Window: the argument is not an object"));
    };
    match object.engine_id() {
        Some(id) => host
            .duplicate_retained(id)
            .map_err(|error| engine_error(format!("Window: {error}"))),
        None => retain_host_object(host, object, globals)
            .map_err(|error| engine_error(format!("Window: {error}"))),
    }
}

/// A registered scene object of `kind` as a member result (`null` when the
/// registry holds none).
fn registered_object(
    ctx: &CompatCtx,
    host: &Tjs2Engine,
    kind: ObjectKind,
    id: u32,
) -> Result<Variant, ObjectError> {
    match duplicate_object(ctx, host, kind, id) {
        Some(object) => detached_variant(host, object),
        None => Ok(null_object()),
    }
}

/// The scene id a script argument names as an instance of one of `classes`.
///
/// TJS `null` and the non-object kinds name no scene object.
fn object_argument_id(
    host: &Tjs2Engine,
    value: &Variant,
    classes: &[&str],
) -> Result<Option<u32>, ObjectError> {
    match value {
        Variant::Integer(id) => Ok(u32::try_from(*id).ok()),
        Variant::Real(id) => Ok(u32::try_from(*id as i64).ok()),
        Variant::Object(closure) if closure.is_null() => Ok(None),
        Variant::Object(_) => {
            let Some(object) = object_of(value) else {
                return Ok(None);
            };
            let retained = host
                .retain_object(Rc::clone(object))
                .map_err(engine_error)?;
            let RetainedValue::Object(retained) = retained else {
                return Ok(None);
            };
            super::common::native_instance_id(host, retained.raw_id(), classes)
                .map_err(engine_error)
        }
        Variant::Void | Variant::String(_) | Variant::Octet(_) => Ok(None),
    }
}

/// A script number as a 32-bit window value.
///
/// A number the 32-bit field cannot hold raises instead of wrapping into the
/// field, so a coordinate the script wrote is never silently changed.
fn window_i32(value: i64, member: &str) -> Result<i32, ObjectError> {
    i32::try_from(value)
        .map_err(|_| engine_error(format!("Window.{member}: the value is out of the range")))
}

/// A script number as a non-negative 32-bit size.
///
/// A negative size is the empty size; a size the field cannot hold raises.
fn window_u32(value: i64, member: &str) -> Result<u32, ObjectError> {
    u32::try_from(value.max(0))
        .map_err(|_| engine_error(format!("Window.{member}: the value is out of the range")))
}

/// The low `bits` bits of a script integer, the value a narrowing cast to a
/// `bits`-wide field reads.
fn low_bits(value: i64, bits: u32) -> i64 {
    let mask = (1i64 << bits) - 1;
    value & mask
}

/// The full-screen guard a geometry member applies before it writes.
fn full_screen_guard(payload: &WindowInst) -> Result<(), ObjectError> {
    if payload.attached && payload.full_screen {
        return Err(engine_error(FULL_SCREEN_REFUSAL));
    }
    Ok(())
}

/// Resolve a `getTouchPoint`/`getTouchVelocity` argument that may be a contact
/// id or a 0-based index into the contacts sorted by id.
fn resolve_touch_id(input: &crate::engine_api::InputState, arg: i64) -> Option<u64> {
    if arg < 0 {
        return None;
    }
    let value = arg as u64;
    if input.touch_contact(value).is_some() {
        return Some(value);
    }
    let mut ids: Vec<u64> = input.touch_contacts().map(|c| c.point.id).collect();
    ids.sort_unstable();
    ids.get(value as usize).copied()
}

/// Reduce a zoom fraction to its lowest terms.
fn reduce_zoom(numer: i64, denom: i64) -> (i64, i64) {
    let mut a = numer;
    let mut b = denom;
    while b != 0 {
        let t = b;
        b = a.wrapping_rem(b);
        a = t;
    }
    if a == 0 {
        return (numer, denom);
    }
    (numer.wrapping_div(a), denom.wrapping_div(a))
}

/// Apply one `registerMessageReceiver` call: mode `0` registers the
/// `(proc, userdata)` pair, mode `1` removes the first matching pair, and any
/// other mode changes nothing.
fn apply_message_receiver_mode(
    receivers: &mut Vec<(i64, i64)>,
    mode: i64,
    proc: i64,
    userdata: i64,
) {
    match mode {
        0 => receivers.push((proc, userdata)),
        1 => {
            if let Some(index) = receivers
                .iter()
                .position(|entry| *entry == (proc, userdata))
            {
                receivers.remove(index);
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------

/// Register `object` under `id` so cross-object properties hand it back.
///
/// The entry is a non-owning handle: a window the script drops reaches a
/// count of zero and its teardown runs.
fn register_window_object(ctx: &CompatCtx, id: u32, object: &Rc<dyn Dispatch>) {
    services(ctx)
        .visual_state()
        .objects
        .windows
        .insert(id, ObjectHandle::runtime(object));
}

/// Release the per-window state: the `Window.add` registry, the scene-id →
/// script-object handle and the mouse-velocity sample.
///
/// Every registered object is invalidated, which runs its script `finalize`
/// before the native teardown, and the retained values are released when the
/// list drops.
fn release_window_objects(ctx: &CompatCtx, host: &Tjs2Engine, id: u32) {
    let registered = {
        let services = services(ctx);
        services.state::<MouseVelocityState>().last.remove(&id);
        let mut state = services.visual_state();
        state.objects.windows.remove(&id);
        state.window_objects.remove(&id)
    };
    if let Some(registered) = registered {
        for entry in &registered {
            if let Err(error) = host.invalidate_retained(entry.value.raw_id()) {
                log::warn!("compat.layer: the registered object could not be invalidated: {error}");
            }
        }
    }
}

/// Unregister the window and release everything it owns.
///
/// The window's **layers are not touched**: a layer's native state belongs to
/// its own script object, so the layers are torn down by their own
/// invalidation, never by the window's.
fn release_window(engine: *mut c_void, id: u32, device: Option<DetachedValue>) {
    let Ok((resolved, ctx)) = bound(engine) else {
        return;
    };
    release_window_objects(&ctx, resolved.engine(), id);
    if let Some(device) = device
        && let Err(error) = resolved.engine().invalidate_retained(device.raw_id())
    {
        log::warn!("compat.layer: the draw device could not be invalidated: {error}");
    }
    if let Ok(scene) = scene_mut(&ctx) {
        scene.remove_window(id);
    }
}

/// Make a window object whose payload owns a scene window.
///
/// A window's fields are usable from the moment it is created; only the
/// manager registration and the default draw device wait for the constructor.
/// A script subclass may touch a `Window` member before it calls
/// `super.Window(...)`, so the scene window exists from creation, at the
/// default client size.
fn make_object(
    class: &Rc<NativeClass>,
    engine: *mut c_void,
) -> Result<Rc<WindowObject>, ObjectError> {
    let mut payload = WindowInst::default();
    if let Ok((_resolved, ctx)) = bound(engine)
        && let Ok(scene) = scene_mut(&ctx)
    {
        payload.id = Some(scene.add_window(String::new(), DEFAULT_WINDOW_SIZE));
    }
    let instance = NativeInstance::new(class, "Window", payload);
    let object = Rc::new(WindowObject { engine, instance });
    let native: Rc<dyn NativeObject> = object.clone();
    // The class files the object under its own identity, so a member call on
    // any receiver it answers resolves this payload.
    class.index_for(object.as_ref() as &dyn Dispatch, &native);
    {
        let dispatch: Rc<dyn Dispatch> = object.clone();
        object.cell()?.borrow_mut().self_dispatch = Some(Rc::downgrade(&dispatch));
    }
    Ok(object)
}

/// The default draw device every window installs at construction.
fn default_draw_device(host: &Tjs2Engine, ctx: &CompatCtx) -> Result<DetachedValue, ObjectError> {
    match ScriptScope::new(host, ctx).evaluate(
        "new Window.BasicDrawDevice()",
        "Window",
        ScriptOptions::default(),
    ) {
        Ok(RetainedValue::Object(object)) => Ok(object),
        Ok(RetainedValue::Value(_)) => Err(engine_error("Internal error")),
        Err(error) => {
            log::warn!("compat.layer: the default draw device could not be created: {error}");
            Err(engine_error("Internal error"))
        }
    }
}

/// `Window(...)` — join the window to the scene and install its default draw
/// device.
fn construct_window(
    engine: *mut c_void,
    instance: &Rc<dyn NativeObject>,
    receiver: &Rc<dyn Dispatch>,
) -> Result<(), ObjectError> {
    let (resolved, ctx) = bind(engine, "Window")?;
    let cell = payload_cell::<WindowInst>(instance.as_ref())?;
    let id = {
        let mut payload = cell.borrow_mut();
        if payload.attached {
            return Err(engine_error("Window: this window is already constructed"));
        }
        match payload.id {
            Some(id) => id,
            None => {
                let id = scene_mut(&ctx)
                    .map_err(engine_error)?
                    .add_window(String::new(), DEFAULT_WINDOW_SIZE);
                payload.id = Some(id);
                id
            }
        }
    };
    register_window_object(&ctx, id, receiver);
    // The draw device is a script object: build it before the payload borrow,
    // so no member can re-enter the payload while it is held.
    let device = default_draw_device(resolved.engine(), &ctx)?;
    let mut payload = cell.borrow_mut();
    payload.draw_device = Some(device);
    payload.attached = true;
    log::trace!("compat.layer: window constructed id={id}");
    Ok(())
}

/// Install the class-named constructor on a receiver.
///
/// The constructor runs on the instance already filed for the receiver, so a
/// subclass that does not call its base does not construct it.
fn install_constructor(
    class: &Rc<NativeClass>,
    receiver: &Rc<dyn Dispatch>,
    engine: *mut c_void,
) -> Result<(), ObjectError> {
    let bound_receiver = Rc::downgrade(receiver);
    class.install_named_constructor(receiver, move |_arguments, instance| {
        let receiver = bound_receiver.upgrade().ok_or(ObjectError::InvalidObject)?;
        construct_window(engine, instance, &receiver)?;
        Ok(Variant::Void)
    })
}

// ---------------------------------------------------------------------------
// Methods
// ---------------------------------------------------------------------------

/// `Window.close()` — drop the window record and release what it registered.
fn close(engine: *mut c_void, payload: &mut WindowInst) -> Result<Variant, ObjectError> {
    let Some(window) = payload.id.take() else {
        return Err(engine_error("Window.close: this window is not constructed"));
    };
    let device = payload.draw_device.take();
    // The registered objects' `finalize` runs game script, so it waits for this
    // member's payload borrow to end.
    owning_dispatch(payload)?.defer(Box::new(move || {
        release_window(engine, window, device);
        Ok(Variant::Void)
    }))?;
    Ok(Variant::Void)
}

/// `Window.add(obj)` — register an object whose lifetime is tied to the
/// window. The window retains `obj` and invalidates it when the window is torn
/// down; adding the same closure twice is a no-op.
fn add(
    engine: *mut c_void,
    payload: &WindowInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.is_empty() {
        return Err(engine_error("Window.add requires 1 argument"));
    }
    let (resolved, ctx) = bind(engine, "add")?;
    let value = &arguments[0];
    let Some(object) = object_of(value) else {
        return Err(engine_error("Window.add requires an object argument"));
    };
    // Identity is the object plus the closure receiver it was handed as.
    let receiver = match value {
        Variant::Object(closure) => closure.objthis(),
        _ => None,
    };
    let identity = (
        Rc::as_ptr(object) as *const () as usize,
        receiver
            .as_ref()
            .map_or(0, |handle| Rc::as_ptr(handle) as *const () as usize),
    );
    let host = resolved.engine();
    let retained = retain_object(host, &services(&ctx).script_globals(), value)?;
    let window = payload
        .id
        .ok_or_else(|| engine_error("Window.add: this window is not constructed"))?;
    let mut registered = services(&ctx).visual_state();
    let entries = registered.window_objects.entry(window).or_default();
    if entries.iter().any(|entry| entry.identity == identity) {
        return Ok(Variant::Void);
    }
    entries.push(RegisteredWindowObject {
        identity,
        value: retained,
    });
    Ok(Variant::Void)
}

/// `Window.remove(obj)` — unregister a `Window.add`ed object.
fn remove(
    engine: *mut c_void,
    payload: &WindowInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.is_empty() {
        return Err(engine_error("Window.remove requires 1 argument"));
    }
    let (_resolved, ctx) = bind(engine, "remove")?;
    let value = &arguments[0];
    let Some(object) = object_of(value) else {
        return Err(engine_error("Window.remove requires an object argument"));
    };
    let receiver = match value {
        Variant::Object(closure) => closure.objthis(),
        _ => None,
    };
    let identity = (
        Rc::as_ptr(object) as *const () as usize,
        receiver
            .as_ref()
            .map_or(0, |handle| Rc::as_ptr(handle) as *const () as usize),
    );
    let window = payload
        .id
        .ok_or_else(|| engine_error("Window.remove: this window is not constructed"))?;
    let registered = services(&ctx);
    if let Some(entries) = registered.visual_state().window_objects.get_mut(&window) {
        entries.retain(|entry| entry.identity != identity);
    }
    Ok(Variant::Void)
}

/// `Window.bringToFront()` — record a host raise request.
fn bring_to_front(engine: *mut c_void, payload: &WindowInst) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bind(engine, "bringToFront")?;
    if let Some(id) = payload.id {
        services(&ctx).visual_state().bring_to_front.push(id);
    }
    Ok(Variant::Void)
}

/// `Window.update([type])` — mark every layer of the window for repaint and
/// record a host redraw request.
fn update(
    engine: *mut c_void,
    payload: &WindowInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bind(engine, "update")?;
    let update_type = if arguments.len() >= 2 {
        match &arguments[1] {
            Variant::Void => 0,
            _ => window_i32(variant_integer(&arguments[0]), "update")?,
        }
    } else {
        0
    };
    let id = payload
        .id
        .ok_or_else(|| engine_error("Window.update: this window is not constructed"))?;
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    for layer_id in scene.window_layer_order(id) {
        if let Some(layer) = scene.layer_mut(layer_id) {
            layer.pending_paint = true;
        }
    }
    services(&ctx)
        .visual_state()
        .update_requests
        .push((id, update_type));
    Ok(Variant::Void)
}

/// `Window.setSize(width, height)` and `Window.setInnerSize(width, height)`.
fn set_size(
    engine: *mut c_void,
    payload: &WindowInst,
    arguments: &[Variant],
    member: &str,
) -> Result<Variant, ObjectError> {
    if arguments.len() < 2 {
        return Err(engine_error("Window.setSize requires 2 arguments"));
    }
    full_screen_guard(payload)?;
    let (_resolved, ctx) = bind(engine, member)?;
    let width = window_u32(variant_integer(&arguments[0]), "setSize")?;
    let height = window_u32(variant_integer(&arguments[1]), "setSize")?;
    // The size lives on the form, which does not exist before the constructor
    // runs, so a pre-construction write is a no-op.
    if !payload.attached {
        return Ok(Variant::Void);
    }
    let id = payload
        .id
        .ok_or_else(|| engine_error("Window.setSize: this window is not constructed"))?;
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    if let Some(window) = scene.window_mut(id) {
        window.inner_size = (width, height);
    }
    Ok(Variant::Void)
}

/// `Window.setPos(left, top)`.
fn set_pos(
    _engine: *mut c_void,
    payload: &mut WindowInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.len() < 2 {
        return Err(engine_error("Window.setPos requires 2 arguments"));
    }
    full_screen_guard(payload)?;
    payload.left = window_i32(variant_integer(&arguments[0]), "setPos")?;
    payload.top = window_i32(variant_integer(&arguments[1]), "setPos")?;
    Ok(Variant::Void)
}

/// `Window.setMinSize(width, height)`.
fn set_min_size(
    _engine: *mut c_void,
    payload: &mut WindowInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.len() < 2 {
        return Err(engine_error("Window.setMinSize requires 2 arguments"));
    }
    full_screen_guard(payload)?;
    payload.min_width = window_i32(variant_integer(&arguments[0]), "setMinSize")?;
    payload.min_height = window_i32(variant_integer(&arguments[1]), "setMinSize")?;
    Ok(Variant::Void)
}

/// `Window.setMaxSize(width, height)`.
fn set_max_size(
    _engine: *mut c_void,
    payload: &mut WindowInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.len() < 2 {
        return Err(engine_error("Window.setMaxSize requires 2 arguments"));
    }
    full_screen_guard(payload)?;
    payload.max_width = window_i32(variant_integer(&arguments[0]), "setMaxSize")?;
    payload.max_height = window_i32(variant_integer(&arguments[1]), "setMaxSize")?;
    Ok(Variant::Void)
}

/// `Window.setZoom(numer, denom)` — the ratio is stored in lowest terms for
/// the script to read back.
fn set_zoom(
    _engine: *mut c_void,
    payload: &mut WindowInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.len() < 2 {
        return Err(engine_error("Window.setZoom requires 2 arguments"));
    }
    let (numer, denom) = reduce_zoom(
        variant_integer(&arguments[0]),
        variant_integer(&arguments[1]),
    );
    payload.zoom_numer = numer;
    payload.zoom_denom = denom;
    Ok(Variant::Void)
}

/// `Window.showModal([modal])` — record the modal state.
fn show_modal(
    _engine: *mut c_void,
    payload: &mut WindowInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    full_screen_guard(payload)?;
    payload.modal = match arguments.first() {
        Some(value) => variant_bool(value),
        None => true,
    };
    Ok(Variant::Void)
}

/// `Window.setMaskRegion(threshold)` — the window keeps no mask region, so the
/// call only requires the primary layer.
fn set_mask_region(engine: *mut c_void, payload: &WindowInst) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bind(engine, "setMaskRegion")?;
    let Some(id) = payload.id else {
        // A window without a scene record has no layer to check.
        return Ok(Variant::Void);
    };
    let scene = scene_ref(&ctx).map_err(engine_error)?;
    if !scene
        .window(id)
        .is_some_and(|window| window.primary_layer.is_some())
    {
        return Err(engine_error("Window has no layer"));
    }
    Ok(Variant::Void)
}

/// `Window.hideMouseCursor()` — record the cursor-hidden state.
fn hide_mouse_cursor(payload: &mut WindowInst) -> Result<Variant, ObjectError> {
    payload.mouse_cursor_state = 2;
    Ok(Variant::Void)
}

/// `Window.registerMessageReceiver(mode, recv, handler)` — record the
/// registration.
fn register_message_receiver(
    payload: &mut WindowInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.len() < 3 {
        return Err(engine_error(
            "Window.registerMessageReceiver requires 3 arguments",
        ));
    }
    apply_message_receiver_mode(
        &mut payload.message_receivers,
        variant_integer(&arguments[0]),
        variant_integer(&arguments[1]),
        variant_integer(&arguments[2]),
    );
    Ok(Variant::Void)
}

/// `Window.findFullScreenCandidates(...)` — validated and otherwise inert: the
/// body writes nothing.
fn find_full_screen_candidates(arguments: &[Variant]) -> Result<Variant, ObjectError> {
    if arguments.len() < 5 {
        return Err(engine_error(
            "Window.findFullScreenCandidates requires 5 arguments",
        ));
    }
    Ok(Variant::Void)
}

// ---------------------------------------------------------------------------
// Input
// ---------------------------------------------------------------------------

/// Read `params.key` / `params.shift` as an integer. A missing member raises
/// the needs-parameter error.
fn read_param_int(
    engine: &Tjs2Engine,
    object: Tjs2ValueId,
    event: &str,
    param: &str,
) -> Result<i64, String> {
    let value = engine
        .member(object, param)
        .map_err(|_| format!("Specified event {event} needs parameter {param}"))?;
    match value {
        TjsValue::Integer(value) => Ok(value),
        TjsValue::Real(value) => Ok(value as i64),
        TjsValue::String(text) => Ok(tjs_string_to_integer(&text)),
        TjsValue::Void => Ok(0),
        TjsValue::Octet(_) => Err("value is an octet, not an integer".to_string()),
        TjsValue::Object | TjsValue::Retained(_) => {
            Err("value is an object, not an integer".to_string())
        }
    }
}

/// `Window.postInputEvent(name[, params])` — post a synthetic input event to
/// the window and its focused layer.
///
/// Only `onKeyDown`, `onKeyUp` and `onKeyPress` are accepted, and `params.key`
/// (plus `params.shift` for down/up) is handed to the same event the input
/// adapter posts.
fn post_input_event(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<crate::TjsEvent, ObjectError> {
    if arguments.is_empty() {
        return Err(engine_error("Window.postInputEvent requires an event name"));
    }
    let (resolved, ctx) = bind(engine, "postInputEvent")?;
    let name = variant_string(&arguments[0]);
    let object_id = |params: &Variant| -> Result<Tjs2ValueId, ObjectError> {
        if !matches!(params, Variant::Object(closure) if !closure.is_null()) {
            return Err(engine_error(format!(
                "Specified event {name} needs parameter"
            )));
        }
        let host = resolved.engine();
        let object = retain_object(host, &services(&ctx).script_globals(), params)
            .map_err(|error| engine_error(format!("Window.postInputEvent: {error}")))?;
        let id = object.raw_id();
        std::mem::forget(object);
        Ok(id)
    };
    let event = match name.as_str() {
        "onKeyDown" | "onKeyUp" => {
            let params = arguments
                .get(1)
                .ok_or_else(|| engine_error(format!("Specified event {name} needs parameter")))?;
            let id = object_id(params)?;
            let key = read_param_int(resolved.engine(), id, &name, "key")
                .map_err(|error| engine_error(format!("Window.postInputEvent: {error}")))?;
            let shift = read_param_int(resolved.engine(), id, &name, "shift")
                .map_err(|error| engine_error(format!("Window.postInputEvent: {error}")))?;
            // The window takes the low 16 bits of the key.
            let key = low_bits(key, 16);
            let shift = if name == "onKeyUp" {
                crate::event::key_up_shift(&ctx, shift)
            } else {
                shift
            };
            crate::TjsEvent {
                name: if name == "onKeyDown" {
                    "onKeyDown"
                } else {
                    "onKeyUp"
                },
                args: vec![
                    crate::EventValue::Int(key),
                    crate::EventValue::Int(shift),
                    crate::EventValue::Int(1),
                ],
            }
        }
        "onKeyPress" => {
            let params = arguments
                .get(1)
                .ok_or_else(|| engine_error(format!("Specified event {name} needs parameter")))?;
            let id = object_id(params)?;
            let key = read_param_int(resolved.engine(), id, &name, "key")
                .map_err(|error| engine_error(format!("Window.postInputEvent: {error}")))?;
            // The low 8 bits are a signed character widened to the 16-bit
            // code unit the window carries.
            let low = low_bits(key, 8);
            let signed = if low >= 128 { low - 256 } else { low };
            let unit = u16::try_from(signed & 0xffff)
                .map_err(|_| engine_error("Window.postInputEvent: the key is out of the range"))?;
            let character = String::from_utf16_lossy(&[unit]);
            crate::TjsEvent {
                name: "onKeyPress",
                args: vec![crate::EventValue::Str(character), crate::EventValue::Int(1)],
            }
        }
        _ => {
            return Err(engine_error(format!(
                "Specified event name {name} is unknown"
            )));
        }
    };
    Ok(event)
}

/// `Window.getTouchPoint(id)` — a dictionary
/// `{ startX, startY, x, y, ID }` for the contact. The argument may be a
/// contact id or a 0-based index into the contacts sorted by id.
fn get_touch_point(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    if arguments.is_empty() {
        return Err(engine_error("Window.getTouchPoint requires 1 argument"));
    }
    let (resolved, ctx) = bind(engine, "getTouchPoint")?;
    let input = input_ref(&ctx).map_err(engine_error)?;
    let Some(id) = resolve_touch_id(input, variant_integer(&arguments[0])) else {
        return Err(engine_error("Window.getTouchPoint: no such touch contact"));
    };
    let Some(contact) = input.touch_contact(id) else {
        return Err(engine_error("Window.getTouchPoint: no such touch contact"));
    };
    let host = resolved.engine();
    let dict = event_dictionary(host).map_err(|error| {
        engine_error(format!(
            "Window.getTouchPoint: cannot build the result object: {error}"
        ))
    })?;
    let entries: [(&str, TjsValue); 5] = [
        ("startX", TjsValue::Real(f64::from(contact.start_pos.0))),
        ("startY", TjsValue::Real(f64::from(contact.start_pos.1))),
        ("x", TjsValue::Real(f64::from(contact.point.pos.0))),
        ("y", TjsValue::Real(f64::from(contact.point.pos.1))),
        ("ID", TjsValue::Integer(contact.point.id as i64)),
    ];
    for (key, value) in entries {
        host.set_member(dict.raw_id(), key, &value)
            .map_err(|error| engine_error(format!("Window.getTouchPoint: {error}")))?;
    }
    detached_variant(host, dict)
}

/// `Window.getTouchVelocity(id)` — a dictionary `{ x, y, speed }` for the
/// contact, or TJS `null` when it is not active.
fn get_touch_velocity(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    if arguments.is_empty() {
        return Err(engine_error("Window.getTouchVelocity requires 1 argument"));
    }
    let (resolved, ctx) = bind(engine, "getTouchVelocity")?;
    let input = input_ref(&ctx).map_err(engine_error)?;
    let Some(id) = resolve_touch_id(input, variant_integer(&arguments[0])) else {
        return Ok(null_object());
    };
    let (vx, vy) = input.touch_velocity(id).unwrap_or((0.0, 0.0));
    let speed = input.touch_speed(id).unwrap_or(0.0);
    let host = resolved.engine();
    let dict = event_dictionary(host).map_err(|error| {
        engine_error(format!(
            "Window.getTouchVelocity: cannot build the result object: {error}"
        ))
    })?;
    let entries: [(&str, TjsValue); 3] = [
        ("x", TjsValue::Real(f64::from(vx))),
        ("y", TjsValue::Real(f64::from(vy))),
        ("speed", TjsValue::Real(f64::from(speed))),
    ];
    for (key, value) in entries {
        host.set_member(dict.raw_id(), key, &value)
            .map_err(|error| engine_error(format!("Window.getTouchVelocity: {error}")))?;
    }
    detached_variant(host, dict)
}

/// `Window.getMouseVelocity(x, y, speed)` — the pointer delta since the
/// previous sample, written into the caller's out-parameters, with the boolean
/// result.
fn get_mouse_velocity(
    engine: *mut c_void,
    payload: &WindowInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.len() < 3 {
        return Err(engine_error("Window.getMouseVelocity requires 3 arguments"));
    }
    let (resolved, ctx) = bind(engine, "getMouseVelocity")?;
    let input = input_ref(&ctx).map_err(engine_error)?;
    let (x, y) = input.pointer();
    let id = payload
        .id
        .ok_or_else(|| engine_error("Window.getMouseVelocity: this window is not constructed"))?;
    let (vx, vy) = {
        let mut state = services(&ctx).state::<MouseVelocityState>();
        match state.last.insert(id, (x, y)) {
            Some((px, py)) => (x - px, y - py),
            None => (0.0, 0.0),
        }
    };
    let speed = (vx * vx + vy * vy).sqrt();
    let host = resolved.engine();
    for (index, value) in [f64::from(vx), f64::from(vy), f64::from(speed)]
        .into_iter()
        .enumerate()
    {
        if let Err(error) = host.set_arg(index, &TjsValue::Real(value)) {
            return Err(engine_error(format!("Window.getMouseVelocity: {error}")));
        }
    }
    Ok(Variant::Integer(i64::from(vx != 0.0 || vy != 0.0)))
}

/// `Window.resetMouseVelocity()` — drop the pointer sample for this window.
fn reset_mouse_velocity(engine: *mut c_void, payload: &WindowInst) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bind(engine, "resetMouseVelocity")?;
    let id = payload
        .id
        .ok_or_else(|| engine_error("Window.resetMouseVelocity: this window is not constructed"))?;
    services(&ctx)
        .state::<MouseVelocityState>()
        .last
        .remove(&id);
    Ok(Variant::Void)
}

// ---------------------------------------------------------------------------
// Event handlers
// ---------------------------------------------------------------------------

/// One named member of the action event dictionary and the positional
/// argument it is copied from.
pub(crate) type EventMember = (&'static str, usize);

/// Retain the actual script receiver of a native member call as an object
/// value, whether the engine or the runtime owns it.
pub(crate) fn retain_receiver(
    host: &Tjs2Engine,
    globals: &SharedGlobals,
    object: &dyn Dispatch,
    what: &str,
) -> Result<DetachedValue, ObjectError> {
    if let Some(id) = object.engine_id() {
        return host
            .duplicate_retained(id)
            .map_err(|error| engine_error(format!("{what}: {error}")));
    }
    let handle = object
        .owned_handle()
        .ok_or_else(|| engine_error(format!("{what}: the receiver has no identity")))?;
    retain_host_object(host, &handle, globals)
        .map_err(|error| engine_error(format!("{what}: {error}")))
}

/// Copy one argument into an event-dictionary member, keeping its type.
fn set_event_member(
    host: &Tjs2Engine,
    event: Tjs2ValueId,
    name: &str,
    value: &Variant,
    what: &str,
) -> Result<(), ObjectError> {
    let write = |value: TjsValue| {
        host.set_member(event, name, &value)
            .map_err(|error| engine_error(format!("{what}: {error}")))
    };
    match value {
        Variant::Void => write(TjsValue::Void),
        Variant::Integer(number) => write(TjsValue::Integer(*number)),
        Variant::Real(number) => write(TjsValue::Real(*number)),
        Variant::String(text) => write(TjsValue::String(text.to_string())),
        Variant::Octet(_) => Err(engine_error(format!(
            "{what}: value is an octet, not a script value"
        ))),
        Variant::Object(closure) => {
            let retained = if closure.is_null() {
                host.retain_null()
            } else {
                host.retain_closure(closure)
            }
            .map_err(|error| engine_error(format!("{what}: {error}")))?;
            let id = retained.raw_id().as_ptr() as u64;
            let result = host
                .set_member(event, name, &TjsValue::Retained(id))
                .map_err(|error| engine_error(format!("{what}: {error}")));
            drop(retained);
            result
        }
    }
}

/// The action event's owner, target and naming.
pub(crate) struct ActionEvent<'a> {
    /// The object whose `action` member is called.
    pub(crate) owner: &'a DetachedValue,
    /// The object written to the event's `target` member.
    pub(crate) target: &'a DetachedValue,
    /// The member name used in diagnostics, e.g. `Window.onMouseMove`.
    pub(crate) what: &'a str,
    /// The event `type`, e.g. `onMouseMove`.
    pub(crate) event_type: &'a str,
}

/// Build the action event dictionary, copy the named members into it, and
/// queue `owner.action(event)`.
///
/// The dictionary carries `type` and `target`; each handler adds the members
/// its event names. The call runs game script, so it waits for the member's
/// payload borrow to end, and its result is discarded.
pub(crate) fn dispatch_action_event(
    host: &'static Tjs2Engine,
    defer: &dyn Dispatch,
    event: ActionEvent<'_>,
    arguments: &[Variant],
    members: &[EventMember],
) -> Result<(), ObjectError> {
    let ActionEvent {
        owner,
        target,
        what,
        event_type,
    } = event;
    if !object_is_valid(host, owner) {
        return Ok(());
    }
    let dictionary = event_dictionary(host)
        .map_err(|error| engine_error(format!("{what}: cannot build the event: {error}")))?;
    host.set_member(
        dictionary.raw_id(),
        "type",
        &TjsValue::String(event_type.to_string()),
    )
    .map_err(|error| engine_error(format!("{what}: {error}")))?;
    let target_copy = host
        .duplicate_retained(target.raw_id())
        .map_err(|error| engine_error(format!("{what}: {error}")))?;
    let target_id = target_copy.raw_id().as_ptr() as u64;
    let result = host.set_member(
        dictionary.raw_id(),
        "target",
        &TjsValue::Retained(target_id),
    );
    drop(target_copy);
    result.map_err(|error| engine_error(format!("{what}: {error}")))?;
    for &(name, index) in members {
        if let Some(value) = arguments.get(index) {
            set_event_member(host, dictionary.raw_id(), name, value, what)?;
        }
    }
    let event_copy = host
        .duplicate_retained(dictionary.raw_id())
        .map_err(|error| engine_error(format!("{what}: {error}")))?;
    let owner_copy = host
        .duplicate_retained(owner.raw_id())
        .map_err(|error| engine_error(format!("{what}: {error}")))?;
    let failure = format!("{what}: the action dispatch failed");
    defer.defer(Box::new(move || {
        let result = host.call_member(
            owner_copy.raw_id(),
            "action",
            &[TjsValue::Retained(event_copy.raw_id().as_ptr() as u64)],
        );
        if let Err(error) = result {
            log::debug!("compat.layer: {failure}: {error}");
        }
        drop(event_copy);
        drop(owner_copy);
        Ok(Variant::Void)
    }))?;
    drop(dictionary);
    Ok(())
}

/// The object an action event is dispatched to: the actual script receiver
/// when the call carries one, otherwise the window object itself.
fn action_target(
    host: &Tjs2Engine,
    globals: &SharedGlobals,
    payload: &WindowInst,
    objthis: Option<&dyn Dispatch>,
) -> Result<DetachedValue, ObjectError> {
    if let Some(object) = objthis {
        return retain_receiver(host, globals, object, "Window");
    }
    let object = owning_dispatch(payload)?;
    retain_host_object(host, &object, globals)
        .map_err(|error| engine_error(format!("Window: {error}")))
}

/// Build the action event dictionary, copy the named members into it and queue
/// `owner.action(event)`.
fn forward_action_event(
    engine: *mut c_void,
    payload: &WindowInst,
    objthis: Option<&dyn Dispatch>,
    event_type: &str,
    arguments: &[Variant],
    members: &[EventMember],
) -> Result<Variant, ObjectError> {
    let (resolved, ctx) = bind(engine, event_type)?;
    let host = resolved.engine();
    let globals = services(&ctx).script_globals();
    let owner = action_target(host, &globals, payload, objthis)?;
    let receiver = owning_dispatch(payload)?;
    let what = format!("Window.{event_type}");
    dispatch_action_event(
        host,
        receiver.as_ref(),
        ActionEvent {
            owner: &owner,
            target: &owner,
            what: &what,
            event_type,
        },
        arguments,
        members,
    )?;
    Ok(Variant::Void)
}

/// One `Window.on*` handler that forwards to the object's `action` member.
fn action_event(
    engine: *mut c_void,
    event: &'static str,
    argcount: usize,
    members: &'static [EventMember],
) -> MemberFn {
    native_seam::instance(move |payload: &mut WindowInst, arguments, objthis| {
        if arguments.len() < argcount {
            return Err(engine_error(format!(
                "Window.{event}: requires {argcount} arguments"
            )));
        }
        forward_action_event(engine, payload, objthis, event, arguments, members)
    })
}

// ---------------------------------------------------------------------------
// Properties
// ---------------------------------------------------------------------------

/// `Window.visible`.
fn visible_get(engine: *mut c_void, payload: &WindowInst) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bind(engine, "visible")?;
    let Some(id) = payload.id else {
        return Ok(Variant::Integer(0));
    };
    let scene = scene_ref(&ctx).map_err(engine_error)?;
    Ok(Variant::Integer(i64::from(
        scene.window(id).is_some_and(|w| w.visible),
    )))
}

/// `Window.visible = value`.
fn visible_set(
    engine: *mut c_void,
    payload: &mut WindowInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bind(engine, "visible")?;
    full_screen_guard(payload)?;
    let Some(id) = payload.id else {
        return Ok(Variant::Void);
    };
    let visible = variant_bool(value);
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    if let Some(window) = scene.window_mut(id) {
        window.visible = visible;
    }
    // The scene draws its windows in the order it holds them, so showing a
    // window also brings it to the front.
    if visible {
        scene.bring_window_to_front(id);
    }
    Ok(Variant::Void)
}

/// `Window.caption`.
fn caption_get(engine: *mut c_void, payload: &WindowInst) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bind(engine, "caption")?;
    let Some(id) = payload.id else {
        return Ok(Variant::Void);
    };
    let scene = scene_ref(&ctx).map_err(engine_error)?;
    let title = scene
        .window(id)
        .map(|w| w.title.clone())
        .unwrap_or_default();
    Ok(Variant::String(TjsString::from(title)))
}

/// `Window.caption = text`.
fn caption_set(
    engine: *mut c_void,
    payload: &mut WindowInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bind(engine, "caption")?;
    let Some(id) = payload.id else {
        return Ok(Variant::Void);
    };
    let title = variant_string(value);
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    if let Some(window) = scene.window_mut(id) {
        window.title = title;
    }
    Ok(Variant::Void)
}

/// `Window.width`/`Window.innerWidth` — the window's client width.
fn width_get(engine: *mut c_void, payload: &WindowInst) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bind(engine, "width")?;
    let Some(id) = payload.id else {
        return Ok(Variant::Void);
    };
    let scene = scene_ref(&ctx).map_err(engine_error)?;
    Ok(Variant::Integer(i64::from(
        scene.window(id).map_or(0, |w| w.inner_size.0),
    )))
}

/// `Window.width = value`.
fn width_set(
    engine: *mut c_void,
    payload: &mut WindowInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bind(engine, "width")?;
    full_screen_guard(payload)?;
    let Some(id) = payload.id else {
        return Ok(Variant::Void);
    };
    let width = window_u32(variant_integer(value), "width")?;
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    if let Some(window) = scene.window_mut(id) {
        window.inner_size.0 = width;
    }
    Ok(Variant::Void)
}

/// `Window.height`/`Window.innerHeight` — the window's client height.
fn height_get(engine: *mut c_void, payload: &WindowInst) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bind(engine, "height")?;
    let Some(id) = payload.id else {
        return Ok(Variant::Void);
    };
    let scene = scene_ref(&ctx).map_err(engine_error)?;
    Ok(Variant::Integer(i64::from(
        scene.window(id).map_or(0, |w| w.inner_size.1),
    )))
}

/// `Window.height = value`.
fn height_set(
    engine: *mut c_void,
    payload: &mut WindowInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bind(engine, "height")?;
    full_screen_guard(payload)?;
    let Some(id) = payload.id else {
        return Ok(Variant::Void);
    };
    let height = window_u32(variant_integer(value), "height")?;
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    if let Some(window) = scene.window_mut(id) {
        window.inner_size.1 = height;
    }
    Ok(Variant::Void)
}

/// `Window.focusedLayer` — the window's focused layer object, or `null`.
fn focused_layer_get(engine: *mut c_void, payload: &WindowInst) -> Result<Variant, ObjectError> {
    let (resolved, ctx) = bind(engine, "focusedLayer")?;
    let Some(id) = payload.id else {
        return Ok(null_object());
    };
    let scene = scene_ref(&ctx).map_err(engine_error)?;
    let host = resolved.engine();
    let Some(layer) = scene.window(id).and_then(|w| w.focused_layer) else {
        return Ok(null_object());
    };
    registered_object(&ctx, host, ObjectKind::Layer, layer)
}

/// `Window.focusedLayer = layer` — focus the layer (null/void clears it).
fn focused_layer_set(
    engine: *mut c_void,
    payload: &mut WindowInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let (resolved, ctx) = bind(engine, "focusedLayer")?;
    let Some(window) = payload.id else {
        return Ok(Variant::Void);
    };
    let layer = match value {
        Variant::Integer(id) => u32::try_from(*id).ok(),
        Variant::Real(id) => u32::try_from(*id as i64).ok(),
        Variant::Object(closure) if closure.is_null() => None,
        Variant::Object(_) => match object_argument_id(resolved.engine(), value, &["Layer"])
            .map_err(|error| engine_error(format!("Window.focusedLayer: {error}")))?
        {
            Some(layer) => Some(layer),
            None => {
                return Err(engine_error(
                    "Window.focusedLayer: expected a native Layer object",
                ));
            }
        },
        Variant::Void | Variant::String(_) | Variant::Octet(_) => None,
    };
    // The focus transition delivers `onBlur`/`onFocus`, so it waits for this
    // member's payload borrow to end.
    owning_dispatch(payload)?.defer(Box::new(move || {
        match layer {
            Some(layer) => {
                focus_layer_in_input_domain(&ctx, window, layer, false);
            }
            None => {
                clear_layer_focus(&ctx, window, false);
            }
        }
        Ok(Variant::Void)
    }))?;
    Ok(Variant::Void)
}

/// `Window.primaryLayer` — the window's primary layer object.
///
/// Raises when the window has no primary layer; `null` only when the primary
/// layer has no script object.
fn primary_layer_get(engine: *mut c_void, payload: &WindowInst) -> Result<Variant, ObjectError> {
    let (resolved, ctx) = bind(engine, "primaryLayer")?;
    let Some(id) = payload.id else {
        return Ok(null_object());
    };
    let scene = scene_ref(&ctx).map_err(engine_error)?;
    let Some(primary) = scene.window(id).and_then(|w| w.primary_layer) else {
        return Err(engine_error("Window has no layer"));
    };
    registered_object(&ctx, resolved.engine(), ObjectKind::Layer, primary)
}

/// `Window.mainWindow` (a class member) — the scene's first window object.
fn main_window_get(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let (resolved, ctx) = bind(engine, "mainWindow")?;
    let scene = scene_ref(&ctx).map_err(engine_error)?;
    let Some(id) = scene.windows.first().map(|w| w.id) else {
        return Ok(null_object());
    };
    registered_object(&ctx, resolved.engine(), ObjectKind::Window, id)
}

/// `Window.touchPointCount` — the number of active touch contacts.
fn touch_point_count_get(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bind(engine, "touchPointCount")?;
    let input = input_ref(&ctx).map_err(engine_error)?;
    Ok(Variant::Integer(input.touch_point_count() as i64))
}

/// `Window.HWND` — the window's opaque native-instance handle.
fn hwnd_get(payload: &WindowInst) -> Result<Variant, ObjectError> {
    let instance = payload as *const WindowInst;
    Ok(Variant::Integer(instance as i64))
}

/// `Window.menu` — the per-window root `MenuItem`, built on first read and
/// kept.
fn menu_get(engine: *mut c_void, payload: &WindowInst) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bind(engine, "menu")?;
    if let Some(root) = payload.menu_root.borrow().as_ref() {
        return Ok(bound_object(Rc::clone(root)));
    }
    let receiver = owning_dispatch(payload)?;
    let window = bound_object(Rc::clone(&receiver));
    let arguments = [window.clone(), window];
    let created = crate::natives::menu_item::create_root(&ctx, engine, &arguments)
        .map_err(|error| engine_error(format!("Window.menu: {error}")))?;
    let Variant::Object(closure) = created else {
        return Err(engine_error("Window.menu: the root is not an object"));
    };
    let root = closure
        .object()
        .cloned()
        .ok_or_else(|| engine_error("Window.menu: the root is not an object"))?;
    *payload.menu_root.borrow_mut() = Some(Rc::clone(&root));
    Ok(bound_object(root))
}

/// `Window.drawDevice`.
fn draw_device_get(engine: *mut c_void, payload: &WindowInst) -> Result<Variant, ObjectError> {
    let (resolved, _ctx) = bind(engine, "drawDevice")?;
    match payload.draw_device.as_ref() {
        Some(object) => object_variant(resolved.engine(), object.raw_id()),
        None => Ok(null_object()),
    }
}

/// `Window.drawDevice = value` — store a draw-device object.
///
/// A non-object value is ignored; an object whose `interface` cannot be read
/// or is zero raises. The stored object replaces the previous one, whose
/// `finalize` runs when the replacement is released.
fn draw_device_set(
    engine: *mut c_void,
    payload: &mut WindowInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    if !matches!(value, Variant::Object(_)) {
        return Ok(Variant::Void);
    }
    let (resolved, ctx) = bind(engine, "drawDevice")?;
    let host = resolved.engine();
    let object = retain_object(host, &services(&ctx).script_globals(), value).map_err(|_| {
        engine_error("Window.drawDevice: cannot retrieve the interface from the draw device")
    })?;
    match host.member(object.raw_id(), "interface") {
        Ok(TjsValue::Integer(interface)) if interface != 0 => {
            let previous = payload.draw_device.replace(object);
            if let Some(previous) = previous {
                // The release runs the previous device's `finalize`, so it
                // waits for this member's payload borrow to end.
                owning_dispatch(payload)?.defer(Box::new(move || {
                    if let Err(error) = host.invalidate_retained(previous.raw_id()) {
                        log::warn!("compat.layer: the previous draw device could not be invalidated: {error}");
                    }
                    drop(previous);
                    Ok(Variant::Void)
                }))?;
            }
            Ok(Variant::Void)
        }
        Ok(_) => Err(engine_error(
            "Window.drawDevice: cannot retrieve the interface from the draw device",
        )),
        Err(error) => {
            log::warn!("compat.layer: the draw device interface could not be read: {error}");
            Err(engine_error(
                "Window.drawDevice: cannot retrieve the interface from the draw device",
            ))
        }
    }
}

/// `Window.layerTreeOwnerInterface` — the window object itself.
fn layer_tree_owner_get(payload: &WindowInst) -> Result<Variant, ObjectError> {
    Ok(bound_object(owning_dispatch(payload)?))
}

// ---------------------------------------------------------------------------
// Host request drains
// ---------------------------------------------------------------------------

/// Drain the queued `Window.bringToFront` requests (`(window_id)`).
///
/// The queue is emptied; the returned window ids are the scene ids the script
/// asked to raise.
pub fn take_bring_to_front_requests(services: &crate::CompatServices) -> Vec<u32> {
    std::mem::take(&mut services.visual_state().bring_to_front)
}

/// Drain the queued `Window.update` requests (`(window_id, update_type)`).
///
/// The queue is emptied; the returned pairs are the scene ids the script asked
/// to redraw and the update type it passed.
pub fn take_update_requests(services: &crate::CompatServices) -> Vec<(u32, i32)> {
    std::mem::take(&mut services.visual_state().update_requests)
}

// ---------------------------------------------------------------------------
// The one Rust member table
// ---------------------------------------------------------------------------

/// A read-only `Window` property backed by the payload.
fn read_property(
    get: fn(*mut c_void, &WindowInst) -> Result<Variant, ObjectError>,
    engine: *mut c_void,
) -> MemberFn {
    native_seam::property::<WindowInst>(
        move |payload| get(engine, payload),
        None::<fn(&mut WindowInst, &Variant) -> Result<Variant, ObjectError>>,
        class_only,
    )
}

/// A writable `Window` property backed by the payload.
fn write_property(
    get: fn(*mut c_void, &WindowInst) -> Result<Variant, ObjectError>,
    set: fn(*mut c_void, &mut WindowInst, &Variant) -> Result<Variant, ObjectError>,
    engine: *mut c_void,
) -> MemberFn {
    native_seam::property::<WindowInst>(
        move |payload| get(engine, payload),
        Some(move |payload: &mut WindowInst, value: &Variant| set(engine, payload, value)),
        class_only,
    )
}

/// A writable `Window` property whose value the payload holds directly.
fn field_property(
    field: fn(&WindowInst) -> i64,
    store: fn(&mut WindowInst, i32),
    member: &'static str,
    guarded: bool,
) -> MemberFn {
    native_seam::property::<WindowInst>(
        move |payload| Ok(Variant::Integer(field(payload))),
        Some(
            move |payload: &mut WindowInst, value: &Variant| -> Result<Variant, ObjectError> {
                if guarded {
                    full_screen_guard(payload)?;
                }
                store(payload, window_i32(variant_integer(value), member)?);
                Ok(Variant::Void)
            },
        ),
        class_only,
    )
}

/// A writable `Window` boolean property whose value the payload holds.
fn flag_property(field: fn(&WindowInst) -> bool, store: fn(&mut WindowInst, bool)) -> MemberFn {
    native_seam::property::<WindowInst>(
        move |payload| Ok(Variant::Integer(i64::from(field(payload)))),
        Some(
            move |payload: &mut WindowInst, value: &Variant| -> Result<Variant, ObjectError> {
                store(payload, variant_bool(value));
                Ok(Variant::Void)
            },
        ),
        class_only,
    )
}

/// A writable `Window` real property whose value the payload holds.
fn real_property(field: fn(&WindowInst) -> f64, store: fn(&mut WindowInst, f64)) -> MemberFn {
    native_seam::property::<WindowInst>(
        move |payload| Ok(Variant::Real(field(payload))),
        Some(
            move |payload: &mut WindowInst, value: &Variant| -> Result<Variant, ObjectError> {
                store(payload, value_as_f64(value));
                Ok(Variant::Void)
            },
        ),
        class_only,
    )
}

/// The class object and member table this class publishes.
fn window_class(engine: *mut c_void) -> Rc<NativeClass> {
    let mut table: Vec<(&'static str, MemberFn)> = Vec::new();

    // The constructor-name member is installed per receiver, and `finalize`
    // releases everything the window owns.
    table.push((
        "finalize",
        native_seam::instance(move |payload: &mut WindowInst, _arguments, _objthis| {
            let Some(window) = payload.id.take() else {
                return Ok(Variant::Void);
            };
            let device = payload.draw_device.take();
            let receiver = owning_dispatch(payload)?;
            receiver.defer(Box::new(move || {
                release_window(engine, window, device);
                Ok(Variant::Void)
            }))?;
            Ok(Variant::Void)
        }),
    ));
    table.push((
        "close",
        native_seam::instance(move |payload: &mut WindowInst, _arguments, _objthis| {
            close(engine, payload)
        }),
    ));
    table.push((
        "beginMove",
        native_seam::instance(|payload: &mut WindowInst, _arguments, _objthis| {
            full_screen_guard(payload)?;
            Ok(Variant::Void)
        }),
    ));
    table.push((
        "bringToFront",
        native_seam::instance(move |payload: &mut WindowInst, _arguments, _objthis| {
            bring_to_front(engine, payload)
        }),
    ));
    table.push((
        "update",
        native_seam::instance(move |payload: &mut WindowInst, arguments, _objthis| {
            update(engine, payload, arguments)
        }),
    ));
    table.push((
        "add",
        native_seam::instance(move |payload: &mut WindowInst, arguments, _objthis| {
            add(engine, payload, arguments)
        }),
    ));
    table.push((
        "remove",
        native_seam::instance(move |payload: &mut WindowInst, arguments, _objthis| {
            remove(engine, payload, arguments)
        }),
    ));
    table.push((
        "setSize",
        native_seam::instance(move |payload: &mut WindowInst, arguments, _objthis| {
            set_size(engine, payload, arguments, "setSize")
        }),
    ));
    table.push((
        "setInnerSize",
        native_seam::instance(move |payload: &mut WindowInst, arguments, _objthis| {
            set_size(engine, payload, arguments, "setInnerSize")
        }),
    ));
    table.push((
        "setPos",
        native_seam::instance(move |payload: &mut WindowInst, arguments, _objthis| {
            set_pos(engine, payload, arguments)
        }),
    ));
    table.push((
        "setLayerPos",
        native_seam::instance(|_payload: &mut WindowInst, arguments, _objthis| {
            if arguments.len() < 2 {
                return Err(engine_error("Window.setLayerPos requires 2 arguments"));
            }
            Ok(Variant::Void)
        }),
    ));
    table.push((
        "setMinSize",
        native_seam::instance(move |payload: &mut WindowInst, arguments, _objthis| {
            set_min_size(engine, payload, arguments)
        }),
    ));
    table.push((
        "setMaxSize",
        native_seam::instance(move |payload: &mut WindowInst, arguments, _objthis| {
            set_max_size(engine, payload, arguments)
        }),
    ));
    table.push((
        "setZoom",
        native_seam::instance(move |payload: &mut WindowInst, arguments, _objthis| {
            set_zoom(engine, payload, arguments)
        }),
    ));
    table.push((
        "showModal",
        native_seam::instance(move |payload: &mut WindowInst, arguments, _objthis| {
            show_modal(engine, payload, arguments)
        }),
    ));
    table.push((
        "setMaskRegion",
        native_seam::instance(move |payload: &mut WindowInst, _arguments, _objthis| {
            set_mask_region(engine, payload)
        }),
    ));
    table.push((
        "removeMaskRegion",
        native_seam::instance(|_payload: &mut WindowInst, _arguments, _objthis| {
            // The window keeps no mask region, so there is nothing to remove.
            Ok(Variant::Void)
        }),
    ));
    table.push((
        "hideMouseCursor",
        native_seam::instance(|payload: &mut WindowInst, _arguments, _objthis| {
            hide_mouse_cursor(payload)
        }),
    ));
    table.push((
        "postInputEvent",
        native_seam::instance(move |payload: &mut WindowInst, arguments, _objthis| {
            let event = post_input_event(engine, arguments)?;
            let receiver = owning_dispatch(payload)?;
            // The dispatch delivers game script, so it waits for this member's
            // payload borrow to end.
            receiver.defer(Box::new(move || {
                let Ok((_resolved, mut ctx)) = bound(engine) else {
                    return Err(engine_error(
                        "Window.postInputEvent: compat context is not bound",
                    ));
                };
                crate::EventAdapter::new()
                    .dispatch(&mut ctx, &event)
                    .map_err(|error| engine_error(format!("Window.postInputEvent: {error}")))?;
                Ok(Variant::Void)
            }))?;
            Ok(Variant::Void)
        }),
    ));
    table.push((
        "getTouchPoint",
        native_seam::instance(move |_payload: &mut WindowInst, arguments, _objthis| {
            get_touch_point(engine, arguments)
        }),
    ));
    table.push((
        "getTouchVelocity",
        native_seam::instance(move |_payload: &mut WindowInst, arguments, _objthis| {
            get_touch_velocity(engine, arguments)
        }),
    ));
    table.push((
        "getMouseVelocity",
        native_seam::instance(move |payload: &mut WindowInst, arguments, _objthis| {
            get_mouse_velocity(engine, payload, arguments)
        }),
    ));
    table.push((
        "resetMouseVelocity",
        native_seam::instance(move |payload: &mut WindowInst, _arguments, _objthis| {
            reset_mouse_velocity(engine, payload)
        }),
    ));
    table.push((
        "registerMessageReceiver",
        native_seam::instance(|payload: &mut WindowInst, arguments, _objthis| {
            register_message_receiver(payload, arguments)
        }),
    ));
    table.push((
        "findFullScreenCandidates",
        native_seam::instance(|_payload: &mut WindowInst, arguments, _objthis| {
            find_full_screen_candidates(arguments)
        }),
    ));

    // The event handlers.
    table.push(("onActivate", action_event(engine, "onActivate", 0, &[])));
    table.push((
        "onClick",
        action_event(engine, "onClick", 2, &[("x", 0), ("y", 1)]),
    ));
    table.push((
        "onCloseQuery",
        native_seam::instance(|_payload: &mut WindowInst, _arguments, _objthis| {
            // The default body does nothing; a script assignment shadows it
            // through the instance's own member.
            Ok(Variant::Void)
        }),
    ));
    table.push(("onDeactivate", action_event(engine, "onDeactivate", 0, &[])));
    table.push((
        "onDisplayRotate",
        action_event(
            engine,
            "onDisplayRotate",
            5,
            &[
                ("orientation", 0),
                ("angle", 1),
                ("bpp", 2),
                ("width", 3),
                ("height", 4),
            ],
        ),
    ));
    table.push((
        "onDoubleClick",
        action_event(engine, "onDoubleClick", 2, &[("x", 0), ("y", 1)]),
    ));
    table.push((
        "onFileDrop",
        action_event(engine, "onFileDrop", 1, &[("files", 0)]),
    ));
    table.push((
        "onKeyDown",
        action_event(engine, "onKeyDown", 2, &[("key", 0), ("shift", 1)]),
    ));
    table.push((
        "onKeyPress",
        action_event(engine, "onKeyPress", 1, &[("key", 0)]),
    ));
    table.push((
        "onKeyUp",
        action_event(engine, "onKeyUp", 2, &[("key", 0), ("shift", 1)]),
    ));
    table.push((
        "onMouseDown",
        action_event(
            engine,
            "onMouseDown",
            4,
            &[("x", 0), ("y", 1), ("button", 2), ("shift", 3)],
        ),
    ));
    table.push(("onMouseEnter", action_event(engine, "onMouseEnter", 0, &[])));
    table.push(("onMouseLeave", action_event(engine, "onMouseLeave", 0, &[])));
    table.push((
        "onMouseMove",
        action_event(
            engine,
            "onMouseMove",
            3,
            &[("x", 0), ("y", 1), ("shift", 2)],
        ),
    ));
    table.push((
        "onMouseUp",
        action_event(
            engine,
            "onMouseUp",
            4,
            &[("x", 0), ("y", 1), ("button", 2), ("shift", 3)],
        ),
    ));
    table.push((
        "onMouseWheel",
        action_event(
            engine,
            "onMouseWheel",
            4,
            &[("shift", 0), ("delta", 1), ("x", 2), ("y", 3)],
        ),
    ));
    table.push(("onMultiTouch", action_event(engine, "onMultiTouch", 0, &[])));
    table.push(("onPopupHide", action_event(engine, "onPopupHide", 0, &[])));
    table.push(("onResize", action_event(engine, "onResize", 0, &[])));
    table.push((
        "onTouchDown",
        action_event(
            engine,
            "onTouchDown",
            5,
            &[("x", 0), ("y", 1), ("cx", 2), ("cy", 3), ("id", 4)],
        ),
    ));
    table.push((
        "onTouchMove",
        action_event(
            engine,
            "onTouchMove",
            5,
            &[("x", 0), ("y", 1), ("cx", 2), ("cy", 3), ("id", 4)],
        ),
    ));
    table.push((
        "onTouchRotate",
        action_event(
            engine,
            "onTouchRotate",
            6,
            &[
                ("startangle", 0),
                ("currentangle", 1),
                ("distance", 2),
                ("cx", 3),
                ("cy", 4),
                ("flag", 5),
            ],
        ),
    ));
    table.push((
        "onTouchScaling",
        action_event(
            engine,
            "onTouchScaling",
            5,
            &[
                ("startdistance", 0),
                ("currentdistance", 1),
                ("cx", 2),
                ("cy", 3),
                ("flag", 4),
            ],
        ),
    ));
    table.push((
        "onTouchUp",
        action_event(
            engine,
            "onTouchUp",
            5,
            &[("x", 0), ("y", 1), ("cx", 2), ("cy", 3), ("id", 4)],
        ),
    ));

    // The properties.
    table.push(("visible", write_property(visible_get, visible_set, engine)));
    table.push(("caption", write_property(caption_get, caption_set, engine)));
    table.push(("width", write_property(width_get, width_set, engine)));
    table.push(("innerWidth", write_property(width_get, width_set, engine)));
    table.push(("height", write_property(height_get, height_set, engine)));
    table.push((
        "innerHeight",
        write_property(height_get, height_set, engine),
    ));
    table.push((
        "left",
        field_property(
            |payload| i64::from(payload.left),
            |payload, value| payload.left = value,
            "left",
            true,
        ),
    ));
    table.push((
        "top",
        field_property(
            |payload| i64::from(payload.top),
            |payload, value| payload.top = value,
            "top",
            true,
        ),
    ));
    table.push((
        "layerLeft",
        native_seam::property::<WindowInst>(
            |_payload| Ok(Variant::Integer(0)),
            Some(
                |_payload: &mut WindowInst, _value: &Variant| -> Result<Variant, ObjectError> {
                    Ok(Variant::Void)
                },
            ),
            class_only,
        ),
    ));
    table.push((
        "layerTop",
        native_seam::property::<WindowInst>(
            |_payload| Ok(Variant::Integer(0)),
            Some(
                |_payload: &mut WindowInst, _value: &Variant| -> Result<Variant, ObjectError> {
                    Ok(Variant::Void)
                },
            ),
            class_only,
        ),
    ));
    table.push((
        "innerSunken",
        native_seam::property::<WindowInst>(
            |_payload| Ok(Variant::Integer(0)),
            Some(
                move |payload: &mut WindowInst, _value: &Variant| -> Result<Variant, ObjectError> {
                    full_screen_guard(payload)?;
                    Ok(Variant::Void)
                },
            ),
            class_only,
        ),
    ));
    table.push((
        "showScrollBars",
        native_seam::property::<WindowInst>(
            |_payload| Ok(Variant::Integer(1)),
            Some(
                |_payload: &mut WindowInst, _value: &Variant| -> Result<Variant, ObjectError> {
                    Ok(Variant::Void)
                },
            ),
            class_only,
        ),
    ));
    table.push((
        "minWidth",
        field_property(
            |payload| i64::from(payload.min_width),
            |payload, value| payload.min_width = value,
            "minWidth",
            true,
        ),
    ));
    table.push((
        "minHeight",
        field_property(
            |payload| i64::from(payload.min_height),
            |payload, value| payload.min_height = value,
            "minHeight",
            true,
        ),
    ));
    table.push((
        "maxWidth",
        field_property(
            |payload| i64::from(payload.max_width),
            |payload, value| payload.max_width = value,
            "maxWidth",
            true,
        ),
    ));
    table.push((
        "maxHeight",
        field_property(
            |payload| i64::from(payload.max_height),
            |payload, value| payload.max_height = value,
            "maxHeight",
            true,
        ),
    ));
    table.push((
        "focusable",
        flag_property(
            |payload| payload.focusable,
            |payload, value| payload.focusable = value,
        ),
    ));
    table.push((
        "zoomNumer",
        native_seam::property::<WindowInst>(
            |payload| Ok(Variant::Integer(payload.zoom_numer)),
            Some(
                |payload: &mut WindowInst, value: &Variant| -> Result<Variant, ObjectError> {
                    let (numer, denom) = reduce_zoom(variant_integer(value), payload.zoom_denom);
                    payload.zoom_numer = numer;
                    payload.zoom_denom = denom;
                    Ok(Variant::Void)
                },
            ),
            class_only,
        ),
    ));
    table.push((
        "zoomDenom",
        native_seam::property::<WindowInst>(
            |payload| Ok(Variant::Integer(payload.zoom_denom)),
            Some(
                |payload: &mut WindowInst, value: &Variant| -> Result<Variant, ObjectError> {
                    let (numer, denom) = reduce_zoom(payload.zoom_numer, variant_integer(value));
                    payload.zoom_numer = numer;
                    payload.zoom_denom = denom;
                    Ok(Variant::Void)
                },
            ),
            class_only,
        ),
    ));
    table.push((
        "fullScreen",
        flag_property(
            |payload| payload.full_screen,
            |payload, value| payload.full_screen = value,
        ),
    ));
    table.push((
        "waitVSync",
        flag_property(
            |payload| payload.wait_vsync,
            |payload, value| payload.wait_vsync = value,
        ),
    ));
    table.push((
        "enableTouch",
        flag_property(
            |payload| payload.enable_touch,
            |payload, value| payload.enable_touch = value,
        ),
    ));
    table.push((
        "hintDelay",
        field_property(
            |payload| i64::from(payload.hint_delay),
            |payload, value| payload.hint_delay = value,
            "hintDelay",
            false,
        ),
    ));
    table.push((
        "mouseCursorState",
        field_property(
            |payload| i64::from(payload.mouse_cursor_state),
            |payload, value| payload.mouse_cursor_state = value,
            "mouseCursorState",
            false,
        ),
    ));
    table.push((
        "imeMode",
        field_property(
            |payload| i64::from(payload.ime_mode),
            |payload, value| payload.ime_mode = value,
            "imeMode",
            false,
        ),
    ));
    table.push((
        "useMouseKey",
        flag_property(
            |payload| payload.use_mouse_key,
            |payload, value| payload.use_mouse_key = value,
        ),
    ));
    table.push((
        "trapKey",
        flag_property(
            |payload| payload.trap_key,
            |payload, value| payload.trap_key = value,
        ),
    ));
    table.push((
        "focusedLayer",
        write_property(focused_layer_get, focused_layer_set, engine),
    ));
    table.push(("primaryLayer", read_property(primary_layer_get, engine)));
    table.push((
        "touchPointCount",
        native_seam::property::<WindowInst>(
            move |_payload| touch_point_count_get(engine),
            None::<fn(&mut WindowInst, &Variant) -> Result<Variant, ObjectError>>,
            class_only,
        ),
    ));
    table.push((
        "HWND",
        native_seam::property::<WindowInst>(
            hwnd_get,
            None::<fn(&mut WindowInst, &Variant) -> Result<Variant, ObjectError>>,
            class_only,
        ),
    ));
    table.push(("menu", read_property(menu_get, engine)));
    table.push((
        "drawDevice",
        write_property(draw_device_get, draw_device_set, engine),
    ));
    table.push((
        "borderStyle",
        field_property(
            |payload| i64::from(payload.border_style),
            |payload, value| payload.border_style = value,
            "borderStyle",
            true,
        ),
    ));
    table.push((
        "displayOrientation",
        native_seam::property::<WindowInst>(
            |_payload| Ok(Variant::Integer(2)),
            None::<fn(&mut WindowInst, &Variant) -> Result<Variant, ObjectError>>,
            class_only,
        ),
    ));
    table.push((
        "displayRotate",
        native_seam::property::<WindowInst>(
            |_payload| Ok(Variant::Integer(0)),
            None::<fn(&mut WindowInst, &Variant) -> Result<Variant, ObjectError>>,
            class_only,
        ),
    ));
    table.push((
        "stayOnTop",
        flag_property(
            |payload| payload.stay_on_top,
            |payload, value| payload.stay_on_top = value,
        ),
    ));
    table.push((
        "touchScaleThreshold",
        real_property(
            |payload| payload.touch_scale_threshold,
            |payload, value| payload.touch_scale_threshold = value,
        ),
    ));
    table.push((
        "touchRotateThreshold",
        real_property(
            |payload| payload.touch_rotate_threshold,
            |payload, value| payload.touch_rotate_threshold = value,
        ),
    ));
    table.push((
        "layerTreeOwnerInterface",
        native_seam::property::<WindowInst>(
            layer_tree_owner_get,
            None::<fn(&mut WindowInst, &Variant) -> Result<Variant, ObjectError>>,
            class_only,
        ),
    ));
    // The class-object member: the scene's first window.
    table.push((
        "mainWindow",
        native_seam::class_property(
            move || main_window_get(engine),
            None::<fn(&Variant) -> Result<Variant, ObjectError>>,
        ),
    ));

    let class = NativeClass::new(
        "Window",
        Rc::new(()),
        table,
        Some(Rc::new(move |class, _arguments| {
            let object = make_object(class, engine)?;
            {
                let native: Rc<dyn NativeObject> = object.clone();
                let receiver: Rc<dyn Dispatch> = object.clone();
                construct_window(engine, &native, &receiver)?;
            }
            let receiver: Rc<dyn Dispatch> = object;
            let bound_receiver = receiver.clone();
            install_constructor(class, &bound_receiver, engine)?;
            Ok(bound_object(receiver))
        })),
    );
    class.set_base_constructor(move |class, receiver| {
        let object = make_object(class, engine)?;
        let native: Rc<dyn NativeObject> = object.clone();
        class.index_for(receiver.as_ref(), &native);
        install_constructor(class, receiver, engine)?;
        let dispatch: Rc<dyn Dispatch> = object;
        Ok(Some(dispatch))
    });
    class
}

/// Register the `Window` class on the VM.
pub(super) fn register_window_class(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let engine = unsafe { ctx.engine() }.raw() as *mut c_void;
    super::common::register_seam_class(ctx, window_class(engine))
}

#[cfg(test)]
mod tests {
    use super::{WindowInst, apply_message_receiver_mode};

    #[test]
    fn message_receiver_modes_update_the_list() {
        let mut inst = WindowInst::default();
        // Mode 0 registers the `(proc, userdata)` pair.
        apply_message_receiver_mode(&mut inst.message_receivers, 0, 1, 2);
        apply_message_receiver_mode(&mut inst.message_receivers, 0, 3, 4);
        assert_eq!(inst.message_receivers, vec![(1, 2), (3, 4)]);

        // Mode 1 removes the first matching pair.
        apply_message_receiver_mode(&mut inst.message_receivers, 1, 1, 2);
        assert_eq!(inst.message_receivers, vec![(3, 4)]);

        // Any other mode leaves the list unchanged.
        apply_message_receiver_mode(&mut inst.message_receivers, 9, 5, 6);
        assert_eq!(inst.message_receivers, vec![(3, 4)]);
    }
}
