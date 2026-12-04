//! The L3 registration/dispatch context and its explicit L2 service handles.
#![allow(unsafe_code)]

use std::cell::{OnceCell, RefCell, RefMut};
use std::marker::PhantomData;
use std::rc::Rc;

use crate::engine_api::InputState;
use crate::engine_api::TextEngine;
use crate::engine_api::TimerState;
use crate::engine_api::{DecodePool, Scene, Storage};
use crate::engine_api::{FrameClock, FrameTimeSource};
use tjs::vm::runtime::bridge::SharedGlobals;
use tjs::{
    NativeClass, NativeClassBuilder, NativeInstanceBuilder, NativeInstanceMembers,
    NativeStaticMembers, Tjs2Engine, Tjs2ValueId,
};

use crate::CompatError;

/// One per-family dispatch-state cell. The map's `RefCell` borrow is released
/// before the cell is borrowed, so two different families' states can be
/// borrowed at once (nested access). The box keeps each cell's address stable
/// for the whole `CompatServices` lifetime.
type StateCell = RefCell<Box<dyn std::any::Any>>;
/// The per-family dispatch-state map, keyed by [`std::any::TypeId`].
type StateMap = RefCell<crate::collections::Map<std::any::TypeId, Box<StateCell>>>;

/// Explicit handles to the L2 services the native classes compose.
///
/// L3 never reaches into L2 state through a global: the host attaches the
/// services it wants exposed and the natives read them through
/// [`CompatCtx::services`]. The set starts minimal — registration itself
/// needs only the VM.
///
/// The handles are raw pointers rather than borrows because the single
/// process-wide binding is lifetime-free: the host owns the
/// services for the lifetime of the VM and the binding only stores addresses.
/// Callers must keep the attached values alive as long as the binding.
///
/// The scratch/cache fields are the L3 *dispatch* state the binding points
/// at; keeping them here (rather than in a second hidden global) preserves
/// the "exactly one process-wide binding" rule.
#[derive(Default)]
pub struct CompatServices {
    scene: Option<*mut Scene>,
    storage: Option<*mut Storage>,
    /// The L2 text service: the registered faces, the shaping database and
    /// the per-character caches.
    ///
    /// One text service is attached per host, so every text consumer (the
    /// visual `Font` native, the `TextRenderBase` plugin, the layer-ex draw
    /// plugin) reaches the same faces through the same registry.
    text: Option<*mut TextEngine>,
    input: Option<*mut InputState>,
    timer: Option<*mut TimerState>,
    /// The L2 frame clock the timers, the sound poll and the transitions read.
    ///
    /// `None` when the host attached no clock: those steps raise instead of
    /// pacing themselves against no time at all.
    clock: Option<*mut FrameClock>,
    /// The clock source the script's tick count reads on demand.
    ///
    /// It is the same source the engine paces the frames from, so the script's
    /// clock and the frame's clock are one base read at two moments. `None`
    /// when the host attached none: the tick count then reads the frame clock,
    /// which is the whole time such a host has.
    frame_time: Option<*const (dyn FrameTimeSource + 'static)>,
    /// The L2 image decode pool the visual natives submit decodes to.
    ///
    /// `None` when the host attached no pool: the loads then decode
    /// synchronously, exactly as they did before the pool existed.
    decode_pool: Option<*mut DecodePool>,
    /// Per-family L3 dispatch state, keyed by type. Natives that need state
    /// that outlives a callback (the `System` command line, the `Debug` log
    /// ring, timer/sound/input registries, ...) stash it here instead of in a
    /// process global, so the single documented binding stays the only
    /// process-wide state.
    states: StateMap,
    visual_state: OnceCell<RefCell<crate::natives::visual::common::VisualState>>,
    sound_state: OnceCell<RefCell<crate::natives::sound::SoundState>>,
    resource_resolver: OnceCell<RefCell<crate::resource::ResourceResolver>>,
    system_state: OnceCell<RefCell<crate::natives::system::SystemState>>,
    timer_posts: OnceCell<RefCell<crate::natives::visual::TimerPosts>>,
    layer_extras: OnceCell<RefCell<crate::natives::visual::LayerExtras>>,
    layer_index: OnceCell<RefCell<crate::natives::visual::LayerIndex>>,
    transition_runtime: OnceCell<RefCell<crate::natives::visual::TransitionRuntimeState>>,
    /// The members the Rust executor keeps outside the engine's global object.
    ///
    /// Every script entry from the compatibility surface shares this store, so
    /// a top-level function one script declares stays callable from the next.
    /// A host that has its own store attaches it before the surface is
    /// installed; the default store is enough for a host that does not.
    script_globals: SharedGlobals,
    /// Scratch buffers for `Plugins.getList()`'s returned `VAL_ARRAY`.
    linked_array: RefCell<(Vec<*const std::ffi::c_char>, Vec<Vec<u8>>)>,
}

impl CompatServices {
    /// Create an empty service set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Borrow the scratch buffers for `Plugins.getList()`.
    pub(crate) fn linked_array_scratch(
        &self,
    ) -> RefMut<'_, (Vec<*const std::ffi::c_char>, Vec<Vec<u8>>)> {
        self.linked_array.borrow_mut()
    }

    /// Attach the L2 scene graph (state) the visual natives will compose.
    ///
    /// # Safety
    /// `scene` must stay valid for as long as the binding is installed (the
    /// VM's lifetime).
    pub unsafe fn attach_scene(&mut self, scene: *mut Scene) {
        self.scene = Some(scene);
    }

    /// Attach the L2 storage namespace the `Storages` native will compose.
    ///
    /// # Safety
    /// `storage` must stay valid for as long as the binding is installed.
    pub unsafe fn attach_storage(&mut self, storage: *mut Storage) {
        self.storage = Some(storage);
    }

    /// The attached scene graph pointer, if any.
    ///
    /// This hands out the raw pointer rather than a `&Scene`: the services
    /// container does not track the lifetime of the L2 owner, so forming a
    /// shared reference here would be a safe aliasing hazard. Callers
    /// dereference under their own `unsafe` contract (see
    /// [`Self::attach_scene`]).
    pub fn scene(&self) -> Option<*mut Scene> {
        self.scene
    }

    /// The attached storage namespace pointer, if any.
    ///
    /// See [`Self::scene`] for why this returns a raw pointer.
    pub fn storage(&self) -> Option<*mut Storage> {
        self.storage
    }

    /// Attach the L2 text service the text natives compose.
    ///
    /// # Safety
    ///
    /// `text` must stay valid for as long as the binding is installed.
    pub unsafe fn attach_text(&mut self, text: *mut TextEngine) {
        self.text = Some(text);
    }

    /// The attached text service pointer, if any.
    ///
    /// See [`Self::scene`] for why this returns a raw pointer.
    pub fn text(&self) -> Option<*mut TextEngine> {
        self.text
    }

    /// Attach the L2 generic input state the input natives will read.
    ///
    /// # Safety
    /// `input` must stay valid for as long as the binding is installed (the
    /// VM's lifetime).
    pub unsafe fn attach_input(&mut self, input: *mut InputState) {
        self.input = Some(input);
    }

    /// The attached L2 input state pointer, if any.
    ///
    /// See [`Self::scene`] for why this returns a raw pointer.
    pub fn input(&self) -> Option<*mut InputState> {
        self.input
    }

    /// Attach the L2 timer registry the `Timer` native will compose.
    ///
    /// # Safety
    /// `timer` must stay valid for as long as the binding is installed.
    pub unsafe fn attach_timer(&mut self, timer: *mut TimerState) {
        self.timer = Some(timer);
    }

    /// The attached L2 timer registry pointer, if any.
    ///
    /// See [`Self::scene`] for why this returns a raw pointer.
    pub fn timer(&self) -> Option<*mut TimerState> {
        self.timer
    }

    /// Attach the L2 frame clock the `System` native reads.
    ///
    /// # Safety
    /// `clock` must stay valid for as long as the binding is installed.
    pub unsafe fn attach_clock(&mut self, clock: *mut FrameClock) {
        self.clock = Some(clock);
    }

    /// The attached L2 frame clock pointer, if any.
    ///
    /// See [`Self::scene`] for why this returns a raw pointer.
    pub fn clock(&self) -> Option<*mut FrameClock> {
        self.clock
    }

    /// Attach the clock source the composition root paces the frames from.
    ///
    /// This is the same source the engine reads the frame's elapsed time from;
    /// the `System.getTickCount` native reads it on demand so the script's
    /// clock moves inside a frame, where the frame clock only moves at a frame
    /// boundary.
    ///
    /// # Safety
    /// `source` must stay valid for as long as the binding is installed, and it
    /// must be the source the host is stepped with: a different one would make
    /// the script's time and the frame's time two bases.
    pub unsafe fn attach_frame_time(&mut self, source: *const (dyn FrameTimeSource + 'static)) {
        if source.is_null() {
            self.frame_time = None;
        } else {
            self.frame_time = Some(source);
        }
    }

    /// The attached frame-time source, if any.
    ///
    /// See [`Self::scene`] for why this returns a raw pointer.
    pub fn frame_time(&self) -> Option<*const (dyn FrameTimeSource + 'static)> {
        self.frame_time
    }

    /// Attach the L2 image decode pool the visual natives submit decodes to.
    ///
    /// # Safety
    /// `pool` must stay valid for as long as the binding is installed, and
    /// the pool must not be replaced while the binding is installed: the
    /// natives hold the address of the pool the host attached.
    pub unsafe fn attach_decode_pool(&mut self, pool: *mut DecodePool) {
        self.decode_pool = if pool.is_null() { None } else { Some(pool) };
    }

    /// The attached L2 image decode pool pointer, if any.
    ///
    /// See [`Self::scene`] for why this returns a raw pointer.
    pub fn decode_pool(&self) -> Option<*mut DecodePool> {
        self.decode_pool
    }

    /// Attach the global-member store the script entries share.
    ///
    /// A host attaches its store before installing the binding, so the store's
    /// log sink and the scripts' view of the globals are the same one.
    pub fn attach_script_globals(&mut self, globals: SharedGlobals) {
        self.script_globals = globals;
    }

    /// The global-member store the script entries share.
    pub fn script_globals(&self) -> SharedGlobals {
        std::rc::Rc::clone(&self.script_globals)
    }

    /// Borrow (creating if absent) the per-family dispatch state of type `T`.
    ///
    /// This is the extension point that keeps native-family state out of
    /// process globals: a family defines its own state type, defaults it, and
    /// reads it back here. `T` is keyed by [`std::any::TypeId`].
    pub fn state<T: Default + 'static>(&self) -> std::cell::RefMut<'_, T> {
        use std::any::{Any, TypeId};
        use std::cell::{RefCell, RefMut};
        // Ensure the entry exists, then take a stable pointer to its cell. Each
        // entry is boxed and never removed or replaced, so its address stays
        // valid for the whole `&self` lifetime and the map borrow can be
        // released before the entry is borrowed. That lets one state be borrowed
        // while another already is (nested access); the previous single-`RefCell`
        // map panicked with `RefCell already borrowed`.
        let cell: *const RefCell<Box<dyn Any>> = {
            let mut map = self.states.borrow_mut();
            let entry = map
                .entry(TypeId::of::<T>())
                .or_insert_with(|| Box::new(RefCell::new(Box::new(T::default()) as Box<dyn Any>)));
            &**entry
        };
        // SAFETY: entries are boxed (stable address) and never removed or
        // replaced, so `cell` remains valid while `&self` is alive. The borrow
        // flags are still enforced by the entry's `RefCell`, so aliasing `&mut T`
        // of the same type panics exactly as it must.
        let cell: &RefCell<Box<dyn Any>> = unsafe { &*cell };
        RefMut::map(cell.borrow_mut(), |any| {
            any.downcast_mut::<T>().expect("state is keyed by TypeId")
        })
    }

    /// Borrow the per-engine `VisualState` directly without `TypeId` lookup.
    pub(crate) fn visual_state(&self) -> RefMut<'_, crate::natives::visual::common::VisualState> {
        self.visual_state.get_or_init(Default::default).borrow_mut()
    }

    /// Borrow the per-engine `SoundState` directly without `TypeId` lookup.
    pub(crate) fn sound_state(&self) -> RefMut<'_, crate::natives::sound::SoundState> {
        self.sound_state.get_or_init(Default::default).borrow_mut()
    }

    /// Borrow the per-engine `ResourceResolver` directly without `TypeId` lookup.
    pub(crate) fn resource_resolver(&self) -> RefMut<'_, crate::resource::ResourceResolver> {
        self.resource_resolver
            .get_or_init(Default::default)
            .borrow_mut()
    }

    /// Borrow the per-engine `SystemState` directly without `TypeId` lookup.
    pub(crate) fn system_state(&self) -> RefMut<'_, crate::natives::system::SystemState> {
        self.system_state.get_or_init(Default::default).borrow_mut()
    }

    /// Borrow the per-engine `TimerPosts` directly without `TypeId` lookup.
    pub(crate) fn timer_posts(&self) -> RefMut<'_, crate::natives::visual::TimerPosts> {
        self.timer_posts.get_or_init(Default::default).borrow_mut()
    }

    /// Borrow the per-engine `LayerExtras` directly without `TypeId` lookup.
    pub(crate) fn layer_extras(&self) -> RefMut<'_, crate::natives::visual::LayerExtras> {
        self.layer_extras.get_or_init(Default::default).borrow_mut()
    }

    /// Borrow the per-engine `LayerIndex` directly without `TypeId` lookup.
    pub(crate) fn layer_index(&self) -> RefMut<'_, crate::natives::visual::LayerIndex> {
        self.layer_index.get_or_init(Default::default).borrow_mut()
    }

    /// Borrow the per-engine `TransitionRuntimeState` directly without `TypeId` lookup.
    pub(crate) fn transition_runtime(
        &self,
    ) -> RefMut<'_, crate::natives::visual::TransitionRuntimeState> {
        self.transition_runtime
            .get_or_init(Default::default)
            .borrow_mut()
    }
}

/// The context native plugins register against and callbacks dispatch
/// through.
///
/// It is deliberately **lifetime-free**: the C ABI hands native callbacks
/// only the raw `tjs2_engine*` and `tjs` has no user-data slot, so the
/// process-wide binding (see the `binding` module) resolves the raw engine
/// back to this context as plain addresses. `CompatCtx` therefore stores two
/// `usize`s — the address of the Rust [`Tjs2Engine`] and of the
/// [`CompatServices`] — and reconstructs references on demand.
///
/// It is **not** a safe value handle:
///
/// * it is `!Send + !Sync` (`PhantomData<*mut ()>`) because the VM is
///   single-threaded;
/// * it is not `Copy`/`Clone`, so it cannot be duplicated into an unbounded
///   lifetime;
/// * the raw accessors ([`Self::engine`], [`Self::services`],
///   [`Self::services_mut`]) are `unsafe`: the caller must uphold the
///   "bound and alive" contract. The safe registration helpers on this type
///   rely on that invariant.
pub struct CompatCtx {
    engine: usize,
    services: usize,
    /// `!Send + !Sync`: the VM must stay on one thread.
    _nosend: PhantomData<*mut ()>,
}

impl CompatCtx {
    /// Build a context from raw addresses.
    ///
    /// # Safety
    /// `engine` must be the address of a live [`Tjs2Engine`] and `services`
    /// the address of a live [`CompatServices`]; both must outlive the
    /// returned handle's use.
    pub(crate) unsafe fn from_raw(engine: usize, services: usize) -> Self {
        Self {
            engine,
            services,
            _nosend: PhantomData,
        }
    }

    /// The VM the compat surface is installed on.
    ///
    /// # Safety
    /// The binding must currently be installed and the engine alive.
    pub unsafe fn engine(&self) -> &Tjs2Engine {
        // SAFETY: the caller upholds the bound/alive contract above.
        unsafe { &*(self.engine as *const Tjs2Engine) }
    }

    /// The L2 services attached by the host.
    ///
    /// # Safety
    /// The binding must currently be installed and the services alive.
    pub unsafe fn services(&self) -> &CompatServices {
        // SAFETY: the caller upholds the bound/alive contract above.
        unsafe { &*(self.services as *const CompatServices) }
    }

    /// The L2 services, mutably.
    ///
    /// # Safety
    /// The caller must not hold any other reference derived from the same
    /// services for the duration of the returned borrow.
    pub unsafe fn services_mut(&mut self) -> &mut CompatServices {
        // SAFETY: the caller upholds the exclusivity contract above.
        unsafe { &mut *(self.services as *mut CompatServices) }
    }

    /// Register a class built by the Rust seam.
    ///
    /// # Errors
    ///
    /// Returns [`CompatError::Register`] when the VM rejects the class — a
    /// duplicate class name, for instance.
    pub fn register_rust_class(&self, class: Rc<NativeClass>) -> Result<(), CompatError> {
        // SAFETY: a `CompatCtx` is only created for a bound, live engine.
        unsafe { self.engine() }
            .register_rust_class(class)
            .map_err(CompatError::Register)
    }

    /// Register a static native class, mapping the `tjs` error string
    /// into a [`CompatError`].
    ///
    /// # Errors
    ///
    /// Returns [`CompatError::Register`] when the VM rejects the class — a
    /// duplicate class name, for instance. The registration is atomic: a
    /// rejected class leaves nothing behind.
    pub fn register_class(&self, builder: &NativeClassBuilder<'_>) -> Result<(), CompatError> {
        // SAFETY: a `CompatCtx` is only created for a bound, live engine.
        unsafe { self.engine() }
            .register_native_class(builder)
            .map_err(CompatError::Register)
    }

    /// Register an instance native class.
    ///
    /// # Where the members land (override semantics)
    ///
    /// The members are registered **on the class** (`RegisterNCM`, the
    /// reference `TJS_BEGIN_NATIVE_MEMBERS` shape) — this call never copies
    /// them onto live objects. Two instance shapes then coexist:
    ///
    /// * `new Timer()` (the native class creates the object): the class's
    ///   `FuncCall` copies every non-static member onto the new object as an
    ///   own property (reference `tjsNative.cpp:305-375`).
    /// * `class OnceTimer extends Timer { function onTimer() {...} }` (a
    ///   script subclass creates the object): object creation registers the
    ///   **script** members as own properties (reference `VM_REGMEMBER`,
    ///   `tjsInterCodeGen.cpp:704-715`) *after* the extends chain is wired,
    ///   while the native members stay reachable through the class chain.
    ///
    /// Either way a script-defined member shadows the native default. That
    /// is why every dispatch seam in this crate resolves the member **on the
    /// object** (`Tjs2Engine::call_member`, e.g. `Timer.onTimer`,
    /// `AsyncTrigger.onFire`, `MenuItem.onClick`,
    /// `Layer.onTransitionCompleted`) instead of invoking our native
    /// callback directly — verified by `tests/extend_dispatch.rs`.
    ///
    /// # Errors
    ///
    /// Returns [`CompatError::Register`] when the VM rejects the class — a
    /// duplicate class name, for instance.
    pub fn register_instance(
        &self,
        builder: &NativeInstanceBuilder<'_>,
    ) -> Result<(), CompatError> {
        // SAFETY: a `CompatCtx` is only created for a bound, live engine.
        unsafe { self.engine() }
            .register_native_class_instance(builder)
            .map_err(CompatError::Register)
    }

    /// Attach static (class-level) members to an already-registered class.
    ///
    /// # Errors
    ///
    /// Returns [`CompatError::Register`] when the VM rejects the members or
    /// the class does not exist.
    pub fn register_static_members(
        &self,
        members: &NativeStaticMembers<'_>,
    ) -> Result<(), CompatError> {
        // SAFETY: a `CompatCtx` is only created for a bound, live engine.
        unsafe { self.engine() }
            .register_native_static_members(members)
            .map_err(CompatError::Register)
    }

    /// Attach instance members (no native payload) to an already-existing
    /// class, including a TJS2 builtin such as `Array` / `Dictionary`
    /// (reference `NCB_ATTACH_CLASS` / `NCB_ATTACH_FUNCTION`).
    ///
    /// Like [`Self::register_instance`], the members land on the class (or,
    /// for a builtin, the class object looked up on the VM global), so a
    /// script-defined member of an instance or subclass still shadows them.
    ///
    /// # Errors
    ///
    /// Returns [`CompatError::Register`] when the VM rejects the members or
    /// the class does not exist.
    pub fn register_instance_members(
        &self,
        members: &NativeInstanceMembers<'_>,
    ) -> Result<(), CompatError> {
        // SAFETY: a `CompatCtx` is only created for a bound, live engine.
        unsafe { self.engine() }
            .register_native_instance_members(members)
            .map_err(CompatError::Register)
    }

    /// Delete a named member from a retained object, mapping the `tjs` error
    /// string into a [`CompatError`].
    ///
    /// Registration publishes class-name globals but has no way to undo a
    /// member write; this is the removal path for the reference's
    /// `NCB_REGISTER_SUBCLASS_DELAY(X)` shape, whose class is published only
    /// for the duration of the delay (reference
    /// `cpp/core/plugin/ncbind.hpp:1963-1970`). An absent member and a
    /// non-object id are reported as [`CompatError::Engine`].
    ///
    /// # Errors
    ///
    /// Returns [`CompatError::Engine`] when the member is absent or the id
    /// does not name an object.
    pub fn delete_member(&self, id: Tjs2ValueId, membername: &str) -> Result<(), CompatError> {
        // SAFETY: a `CompatCtx` is only created for a bound, live engine.
        unsafe { self.engine() }
            .delete_member(id, membername)
            .map_err(CompatError::Engine)
    }
}
