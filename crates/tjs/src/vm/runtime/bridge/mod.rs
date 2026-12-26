//! The dispatch adapter over an object that lives in the engine.
//!
//! A bridge: a value the Rust executor manipulates may be an object the
//! engine owns, so the value is reached through the engine's interface and
//! seen as a dispatch object. Each entry is one call across that interface
//! plus the value marshalling, and a shape the interface cannot carry is a
//! typed refusal that names it.
//!
//! # The two directions of the crossing
//!
//! A script value crosses **into** the engine as a [`TjsValue`]: the scalar
//! kinds as themselves, and an object as the engine's retained id. The id is
//! taken from the object itself — [`Dispatch::engine_id`] — never from its
//! address, and a duplicate of it is made for the call because the engine
//! consumes the retention it is handed. An object the Rust object model owns
//! answers no engine id, so the bridge publishes it as an engine value
//! ([`retain_host_object`]): a callable becomes a native function object the
//! engine can call, and every other object becomes a dictionary anchor. The
//! store of the scope its object belongs to keys the value to the Rust object
//! behind it. A context object's store is keyed by the context's retained id
//! in the scope's store.
//!
//! An answer crosses **out** of the engine as a [`Variant`]: an object the
//! call retained becomes a [`CHandle`], so the next entry reaches the same
//! object; `null` is the null closure, and a byte string becomes the
//! variant's octet.
//!
//! # The global scope
//!
//! The object a script's top-level scope is — its `this`, and the object a
//! `var` or a `function` at the top level is declared on — is the scope's
//! [`GlobalObject`], not a handle over the engine's global object. That object
//! owns the scope's members and class objects, projects the members it owns
//! onto the engine's global object so the engine's own code reads them, and
//! asks the engine's global object as one source for a name it does not hold;
//! the resolution order is written once, there. A handle's store keys the Rust
//! objects the scope published to the engine anchors that stand for them and
//! counts the scope's entries into the engine, which is how the global object
//! knows a member it projected may have been overwritten there.
//! [`scope_global`] is where the scope's object is read from.
//!
//! # What remains limited
//!
//! An ordered member walk is not served: [`Dispatch::enum_members`] answers
//! the safe wrapper's sorted, de-duplicated names and gives every member zero
//! flags. A call carries the receiver the executor computed when it is an
//! engine object; a receiver the Rust object model owns has no retained id,
//! so the call is refused rather than run on another object.
//!
//! A callable is published as a native function object, so the engine's own
//! call entry runs the Rust object's code. A non-callable is an anchor: a
//! dictionary whose members mirror the Rust object's, so the engine's own code
//! reads them, and whose scope store names the object behind it.
//!
//! A handle made from any retention of an anchor finds the object in the
//! scope's store, so it is known to be an anchor. A member read through such a
//! handle is a lookup: the dictionary only mirrors the Rust object's members,
//! so a key it does not hold is a missing member and not the empty value a
//! script's own dictionary would answer. A frame's `this` view
//! stops its member walk on a missing member and on nothing else, so a name the
//! receiver does not hold has to reach the object behind it.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::rc::{Rc, Weak};

use crate::vm::codegen::context::ContextType;
use crate::vm::runtime::global::GlobalObject;
use crate::vm::runtime::message;
use crate::vm::runtime::natives::registry::NativeRegistry;
use crate::vm::runtime::number::Number;
use crate::vm::runtime::object::{CallerFrame, Dispatch, Identified, MemberFlags, ObjectError};
use crate::vm::runtime::octet::Octet;
use crate::vm::runtime::retained::RetainedId;
use crate::vm::runtime::string::TjsString;
use crate::vm::runtime::variant::{Closure, Variant};
use host_function::{HostFunction, dispatch_host_function, release_host_function};

mod host_function;
use crate::{CallAnswer, DetachedValue, MemberShape, Tjs2Engine, Tjs2ValueId, TjsValue};

/// The Rust objects one scope published through engine anchors.
///
/// The engine cannot hold an object of the Rust object model as itself, so the
/// bridge gives it an engine dictionary anchor and keys the Rust object here by
/// the anchor's retained id. The root store of a scope also owns the scope's
/// [`GlobalObject`], the table that gives a Rust object a stable token — so a
/// later answer for the same engine object finds the Rust object it stands for
/// — and the scope's clock, which says when the engine was last entered.
type PublishedFunctionKey = (u64, Option<ReceiverId>);

/// The process-global table the engine's script surface is published into.
pub struct GlobalMembers {
    log: Option<LogSink>,
    parent: Option<Weak<GlobalMembers>>,
    children: RefCell<HashMap<Tjs2ValueId, SharedGlobals>>,
    host: RefCell<Option<Rc<dyn Dispatch>>>,
    /// Whether a Rust object has been published into this scope.
    ///
    /// Nothing a Rust object published is ever withdrawn, so one crossing is
    /// all a reader needs to know that the scope may hold such a value.
    hosted: Cell<bool>,
    /// The engine anchor each Rust object already has in this scope.
    ///
    /// A construction runs the native base class with the new object as its
    /// receiver; the anchor that call writes to is the one every later call on
    /// the same object must use, or the native instance the base attached is
    /// lost. The key is the object's runtime id, which a borrowed `&dyn
    /// Dispatch` answers as well as the `Rc` that holds the object.
    anchors: RefCell<HashMap<u64, Rc<DetachedValue>>>,
    /// The engine function value each callable Rust object already has in
    /// this scope, with the receiver it was published with.
    ///
    /// A callable is published as a native function object, not as a
    /// dictionary anchor; the key is the object's id and its receiver's
    /// identity.
    functions: RefCell<HashMap<PublishedFunctionKey, Rc<DetachedValue>>>,
    /// The receiver each published native function keeps for its Rust context.
    ///
    /// The key is the engine's own retained id for the function value, which
    /// is the same for every duplicate host handle a call hands back.
    function_receivers: RefCell<HashMap<RetainedId, Rc<dyn Dispatch>>>,
    /// The global object of this scope, once its first script call made it.
    global: RefCell<Option<Rc<GlobalObject>>>,
    /// The class registry the scope's globals publish.
    ///
    /// A class object outlives the compiled global, so a member is published
    /// onto one through this registry, before any script scope exists.
    registry: RefCell<Option<Rc<RefCell<NativeRegistry>>>>,
    /// The number of times this scope entered the engine.
    ///
    /// Every entry may have run engine code that wrote a global member, so the
    /// scope's global object asks the engine again for a member it projected
    /// before this count last stood where it does now. The root's counter is
    /// shared with every store in the scope and with every handle over one of
    /// its objects, so a handle reads it without reaching the root.
    crossings: Rc<Cell<u64>>,
    /// The objects a mirror walk is inside, by the runtime id the scope keys
    /// their anchors on.
    ///
    /// A walk over an object graph can reach an object it is already filling,
    /// and the anchor of that object is the value the cycle names. The set is
    /// shared with every store in the scope, so a crossing that starts inside
    /// a walk is part of that walk.
    mirroring: Rc<RefCell<HashSet<u64>>>,
}

/// What a refused engine call reports to.
pub type LogSink = Rc<dyn Fn(&str)>;

/// The identity a published callable keeps for its receiver.
///
/// An engine receiver is named by its canonical retained id; a receiver the
/// Rust object model owns is named by its runtime object id. Neither is an
/// address, and neither can name another object after it is freed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ReceiverId {
    /// The canonical retained id of an engine object.
    Engine(Tjs2ValueId),
    /// The runtime id of an object the Rust object model owns.
    Object(u64),
}

impl GlobalMembers {
    /// An empty store with no log sink.
    pub fn new() -> Self {
        Self {
            log: None,
            parent: None,
            children: RefCell::new(HashMap::new()),
            host: RefCell::new(None),
            hosted: Cell::new(false),
            anchors: RefCell::new(HashMap::new()),
            functions: RefCell::new(HashMap::new()),
            function_receivers: RefCell::new(HashMap::new()),
            global: RefCell::new(None),
            registry: RefCell::new(None),
            crossings: Rc::new(Cell::new(0)),
            mirroring: Rc::new(RefCell::new(HashSet::new())),
        }
    }

    /// A store for one object in `root`'s scope, published through the root.
    fn detached_to(root: &SharedGlobals) -> Self {
        Self {
            log: root.log.clone(),
            parent: Some(Rc::downgrade(root)),
            children: RefCell::new(HashMap::new()),
            host: RefCell::new(None),
            hosted: Cell::new(false),
            anchors: RefCell::new(HashMap::new()),
            functions: RefCell::new(HashMap::new()),
            function_receivers: RefCell::new(HashMap::new()),
            global: RefCell::new(None),
            registry: RefCell::new(None),
            crossings: Rc::clone(&root.crossings),
            mirroring: Rc::clone(&root.mirroring),
        }
    }

    /// Binds the class registry the scope's globals publish.
    pub fn attach_registry(&self, registry: Rc<RefCell<NativeRegistry>>) {
        *self.registry.borrow_mut() = Some(registry);
    }

    /// The class registry the scope's globals publish, once an engine owns it.
    pub fn registry(&self) -> Option<Rc<RefCell<NativeRegistry>>> {
        if let Some(registry) = self.registry.borrow().as_ref() {
            return Some(Rc::clone(registry));
        }
        let parent = self.parent.as_ref().and_then(Weak::upgrade)?;
        parent.registry()
    }

    /// Counts one entry into the engine through an object of this scope.
    fn entered(&self) {
        self.crossings.set(self.crossings.get().wrapping_add(1));
    }

    /// The same store, reporting a refused engine call to `log`.
    pub fn with_log(mut self, log: impl Fn(&str) + 'static) -> Self {
        self.log = Some(Rc::new(log));
        self
    }

    /// The store's log sink.
    fn log(&self) -> Option<LogSink> {
        self.log.clone().or_else(|| {
            self.parent
                .as_ref()
                .and_then(Weak::upgrade)
                .and_then(|p| p.log())
        })
    }

    /// The object whose members this store stands in front of, when it is the
    /// store for a Rust object that crossed into the engine.
    fn host(&self) -> Option<Rc<dyn Dispatch>> {
        self.host.borrow().clone()
    }

    /// Makes `object` the object this store stands in front of.
    fn set_host(&self, object: Rc<dyn Dispatch>) {
        *self.host.borrow_mut() = Some(object);
    }

    /// Records that a Rust object has crossed into this scope.
    fn mark_hosted(&self) {
        self.hosted.set(true);
    }

    /// Whether a Rust object has crossed into this scope.
    fn has_hosted(&self) -> bool {
        self.hosted.get()
    }

    /// The anchor a Rust object already has in this scope, when it has one.
    fn cached_anchor(&self, key: u64) -> Option<Rc<DetachedValue>> {
        self.anchors.borrow().get(&key).cloned()
    }

    /// Remembers the anchor a Rust object published in this scope.
    fn cache_anchor(&self, key: u64, anchor: Rc<DetachedValue>) {
        self.anchors.borrow_mut().insert(key, anchor);
    }

    /// The function value a callable Rust object already has, when it has one.
    fn cached_function(&self, key: (u64, Option<ReceiverId>)) -> Option<Rc<DetachedValue>> {
        self.functions.borrow().get(&key).cloned()
    }

    /// The receiver a published native function keeps, when it has one.
    fn function_receiver(&self, id: RetainedId) -> Option<Rc<dyn Dispatch>> {
        self.function_receivers.borrow().get(&id).cloned()
    }

    /// Remembers the receiver a published native function keeps.
    fn cache_function_receiver(&self, id: RetainedId, receiver: Rc<dyn Dispatch>) {
        self.function_receivers.borrow_mut().insert(id, receiver);
    }

    /// Remembers the function value a callable Rust object published.
    fn cache_function(&self, key: (u64, Option<ReceiverId>), function: Rc<DetachedValue>) {
        self.functions.borrow_mut().insert(key, function);
    }
}

impl Default for GlobalMembers {
    fn default() -> Self {
        Self::new()
    }
}

/// The shared store a global handle uses.
pub type SharedGlobals = Rc<GlobalMembers>;

/// A fresh store for a scope's published objects.
pub fn global_members() -> SharedGlobals {
    Rc::new(GlobalMembers::new())
}

/// The root of a store's scope.
fn root_of(store: &SharedGlobals) -> SharedGlobals {
    let mut current = Rc::clone(store);
    loop {
        let parent = current.parent.as_ref().and_then(Weak::upgrade);
        match parent {
            Some(parent) => current = parent,
            None => return current,
        }
    }
}

/// One object's place in a mirror walk.
///
/// Dropping it leaves the walk, so a refusal on the way out does not leave the
/// object marked as one the walk is inside.
struct Mirroring {
    /// The identities the walk is inside.
    set: Rc<RefCell<HashSet<u64>>>,
    /// The identity this entry holds.
    identity: u64,
}

impl Drop for Mirroring {
    fn drop(&mut self) {
        self.set.borrow_mut().remove(&self.identity);
    }
}

/// Enters `identity` in the walk over `root`'s scope, or answers `None` when
/// the walk is already inside it.
///
/// The identity is the one the scope keys the object's anchor on, so the walk
/// and the anchor table always agree about which object a second crossing
/// reached: the value the cycle names is the object's own anchor.
fn enter_mirror(root: &SharedGlobals, identity: u64) -> Option<Mirroring> {
    if !root.mirroring.borrow_mut().insert(identity) {
        return None;
    }
    Some(Mirroring {
        set: Rc::clone(&root.mirroring),
        identity,
    })
}

/// The store one object in `root`'s scope has, creating it when this is the
/// first use.
fn child_of(root: &SharedGlobals, id: Tjs2ValueId) -> SharedGlobals {
    let root = root_of(root);
    if let Some(store) = root.children.borrow().get(&id) {
        return Rc::clone(store);
    }
    let store = Rc::new(GlobalMembers::detached_to(&root));
    root.children.borrow_mut().insert(id, Rc::clone(&store));
    store
}

/// The store one object already has, when it has one.
fn store_for(root: &SharedGlobals, id: Tjs2ValueId) -> Option<SharedGlobals> {
    root_of(root).children.borrow().get(&id).cloned()
}

/// The store a context object keeps within `globals`'s scope.
pub fn context_members(globals: &SharedGlobals, id: Tjs2ValueId) -> SharedGlobals {
    child_of(globals, id)
}

/// The global object the scope's scripts run against, when it has one.
///
/// The object's members are the scope's, so the answer is the same object for as
/// long as the scope lives.
pub fn scope_global(scope: &SharedGlobals) -> Option<Rc<GlobalObject>> {
    let root = root_of(scope);
    root.global.borrow().clone()
}

/// Calls `name` on `value` (or `value` itself when `name` is empty) in the
/// global scope `scope` holds.
pub fn call_in_scope(
    scope: &SharedGlobals,
    value: &Variant,
    name: &TjsString,
    arguments: &[Variant],
    receiver: Option<&Rc<dyn Dispatch>>,
) -> Result<Variant, String> {
    let global: Rc<dyn Dispatch> = match scope_global(scope) {
        Some(global) => global,
        None => GlobalObject::new_rc(),
    };
    let machine = crate::vm::runtime::exec::Machine::with_global(global);
    crate::vm::runtime::exec::call::call_named(&machine, value, name, arguments, receiver, false)
}

/// Gives the engine every global member the scope has changed but not written
/// through, so the engine's own code reads what the scope wrote.
///
/// The flush belongs before anything can read a global in the engine — an
/// engine call, an engine script, the end of the script that wrote it — and not
/// at the write, because a loop over a script's own globals would then pay a
/// crossing per assignment.
///
/// # Errors
///
/// A projection the engine refused. A name that was refused stays pending, so
/// the next flush offers it again.
pub fn flush_globals(scope: &SharedGlobals) -> Result<(), ObjectError> {
    match scope_global(scope) {
        Some(global) => global.flush(),
        None => Ok(()),
    }
}

/// Answers the scope's global object, making one over the engine's registry
/// when the scope has none.
///
/// A scope has one global object: a scope that already has one keeps it, so a
/// member a script declared in an earlier call is still there. The object the
/// scope is given has its own handle and no source behind it.
pub fn scope_global_or_create(engine: &Tjs2Engine, scope: &SharedGlobals) -> Rc<GlobalObject> {
    let root = root_of(scope);
    root.attach_registry(engine.shared_registry());
    if let Some(global) = root.global.borrow().clone() {
        return global;
    }
    let global = GlobalObject::with_registry_rc(engine.shared_registry(), None);
    root.global.borrow_mut().replace(Rc::clone(&global));
    global
}

/// Makes `value`, the engine's global object, the one source behind the scope's
/// global object, and answers that object.
///
/// A scope has one global object: a scope that already has one keeps it, and
/// `value` is released, so a member a script declared in an earlier call is
/// still there. When the scope has none, the object is made with `value` behind
/// it and kept by the scope.
///
/// # Errors
///
/// [`ObjectError::InvalidObject`] when the engine cannot answer for `value`:
/// the class-name read or the validity question failed.
pub fn global_object(
    engine: &Rc<Tjs2Engine>,
    scope: &SharedGlobals,
    value: DetachedValue,
) -> Result<Rc<GlobalObject>, ObjectError> {
    let root = root_of(scope);
    root.attach_registry(engine.shared_registry());
    if let Some(global) = root.global.borrow().clone() {
        return Ok(global);
    }
    let store = Rc::new(GlobalMembers::detached_to(&root));
    let fallback = CHandle::with_store(Rc::clone(engine), value, store, &root, false)?;
    let global = GlobalObject::with_registry_rc(engine.shared_registry(), Some(Rc::new(fallback)));
    root.global.borrow_mut().replace(Rc::clone(&global));
    Ok(global)
}

/// An engine object, reached through its retained id.
///
/// The handle owns one retention, shared by its clones and released when the
/// last clone drops, so it may be cloned into any number of closures.
#[derive(Clone)]
pub struct CHandle {
    /// The retention that keeps the object alive.
    ///
    /// It is declared before the engine so that it drops first: the retention
    /// releases through the engine, and the engine has to be alive then.
    retained: Rc<DetachedValue>,
    /// The canonical retained id of the object, resolved when this handle was
    /// built. Scope keys and identity use this id; every engine call uses
    /// [`Self::id`], because the engine resolves only the retention it made.
    canonical: Tjs2ValueId,
    /// The engine the object belongs to.
    engine: Rc<Tjs2Engine>,
    /// The scope an answer handle belongs to, kept alive by the answer.
    ///
    /// Handles stored inside a scope keep only the weak link above, so the
    /// scope does not own itself; a handle handed to script code owns its
    /// scope and can outlive the call that produced it.
    owned_root: Option<SharedGlobals>,
    /// The class names the interface answered for the object.
    class_names: Rc<RefCell<Vec<TjsString>>>,
    /// Whether the object was usable, from the last interface answer.
    valid: Rc<Cell<bool>>,
    /// The scope the object belongs to; the stores of its objects are keyed
    /// there.
    ///
    /// The scope owns its global object, and that object owns the handle that
    /// stands for the engine's global object, so this link is weak: a strong
    /// one would keep the scope and the object alive for each other.
    root: Weak<GlobalMembers>,
    /// The scope's entry counter, shared with the root store.
    ///
    /// It is the same cell the root counts entries in, so the epoch is read
    /// without upgrading `root`.
    crossings: Rc<Cell<u64>>,
    /// The Rust object this handle stands in front of, when it is a proxy for
    /// one that crossed into the engine.
    host: Option<Rc<dyn Dispatch>>,
    /// The receiver a retained closure or a published native function keeps.
    receiver: Option<Rc<dyn Dispatch>>,
    /// Whether the retained value is a callable that carried no receiver of
    /// its own.
    closure_unbound: bool,
    /// Whether the engine object is an anchor, whose dictionary members only
    /// mirror the Rust object's.
    mirror: bool,
    /// Whether the handle names a Rust object directly.
    direct: bool,
    /// The sink a refused engine call reports to.
    log: Option<LogSink>,
}

impl std::fmt::Debug for CHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CHandle")
            .field("retained_id", &self.retained.raw_id())
            .field("valid", &self.valid.get())
            .finish()
    }
}

impl CHandle {
    /// The adapter over `value`, whose object belongs to `engine`.
    ///
    /// # Errors
    ///
    /// The id is not an object the engine can answer for: the class-name read
    /// or the validity question failed.
    pub fn new(engine: Rc<Tjs2Engine>, value: DetachedValue) -> Result<Self, ObjectError> {
        let globals = Rc::new(GlobalMembers::new());
        let root = Rc::clone(&globals);
        let mut handle = Self::with_store(engine, value, globals, &root, true)?;
        // This adapter is published to script code, not stored inside its
        // scope; it outlives the call that made it and keeps that scope alive.
        handle.owned_root = Some(root);
        Ok(handle)
    }

    /// The global object over `value`, the engine's global object, in
    /// `globals`'s scope.
    ///
    /// The object owns its members and class objects, and `value` is the one
    /// source behind it for a name the object does not hold. It is the object a
    /// caller that reads the global scope through the handle builds; the object
    /// a scope's scripts run against is the scope's own ([`scope_global`]), and
    /// this constructor does not replace it.
    ///
    /// # Errors
    ///
    /// The id is not an object the engine can answer for: the class-name read
    /// or the validity question failed.
    pub fn with_members(
        engine: Rc<Tjs2Engine>,
        value: DetachedValue,
        globals: SharedGlobals,
    ) -> Result<GlobalObject, ObjectError> {
        let root = root_of(&globals);
        root.attach_registry(engine.shared_registry());
        let store = Rc::new(GlobalMembers::detached_to(&root));
        let mut fallback =
            Self::with_store(std::rc::Rc::clone(&engine), value, store, &root, false)?;
        fallback.owned_root = Some(root);
        Ok(GlobalObject::with_registry(
            engine.shared_registry(),
            Some(Rc::new(fallback)),
        ))
    }

    /// The adapter over `value`, carrying a non-global object's own members.
    ///
    /// # Errors
    ///
    /// The id is not an object the engine can answer for: the class-name read
    /// or the validity question failed.
    pub fn with_context(
        engine: Rc<Tjs2Engine>,
        value: DetachedValue,
        globals: SharedGlobals,
    ) -> Result<Self, ObjectError> {
        let root = root_of(&globals);
        let mut handle = Self::with_store(engine, value, globals, &root, true)?;
        // A receiver handed to a script context can be held past the call that
        // made it, so it owns the scope its anchors are keyed in.
        handle.owned_root = Some(root);
        Ok(handle)
    }

    /// The adapter over `value`, taking the store its object already has in
    /// `root`'s scope.
    fn with_root(
        engine: Rc<Tjs2Engine>,
        value: DetachedValue,
        root: SharedGlobals,
    ) -> Result<Self, ObjectError> {
        let id = value.raw_id();
        let store = store_for(&root, id).or_else(|| {
            root.children.borrow().iter().find_map(|(anchor, store)| {
                engine
                    .same_retained_object(id, *anchor)
                    .then(|| Rc::clone(store))
            })
        });
        let globals = store.unwrap_or_else(|| Rc::new(GlobalMembers::detached_to(&root)));
        Self::with_store(engine, value, globals, &root, true)
    }

    /// The adapter over `value` with an explicit store.
    ///
    /// `anchor` says whether the object may be a Rust object anchored in the
    /// scope; the handle over the engine's global object is not one.
    fn with_store(
        engine: Rc<Tjs2Engine>,
        value: DetachedValue,
        globals: SharedGlobals,
        root: &SharedGlobals,
        anchor: bool,
    ) -> Result<Self, ObjectError> {
        let id = value.raw_id();
        let class_names = class_names_of(&engine, id)?;
        let valid = engine
            .is_valid(id)
            .map_err(|_| ObjectError::InvalidObject)?;
        let log = globals.log().or_else(|| root.log());
        let canonical = canonical_handle_id(
            &engine,
            id,
            &class_names,
            anchor,
            globals.host().is_some(),
            log.as_ref(),
        )?;
        let mut host = globals.host();
        // A native function is a fresh retained id on every read but the same
        // engine object the scope published, so its host is found through the
        // id the scope already holds. Every other object is found by its store.
        let dictionary = class_names.iter().any(|name| name.eq_str("Dictionary"));
        if host.is_none() && (class_names.is_empty() || (anchor && dictionary)) {
            host = store_for(root, id)
                .and_then(|store| store.host())
                .or_else(|| store_for(root, canonical).and_then(|store| store.host()));
        }
        // The store answers for an anchor it published; one VM can run more
        // than one store root, so the VM's own table answers when this store
        // did not publish the anchor.
        if host.is_none() {
            host = engine.identities().anchor_host(canonical);
        }
        let mut discovered_host = false;
        if host.is_none() {
            host = engine.rust_object(id);
            discovered_host = host.is_some();
        }
        // An anchor is a mirror even when its Rust object is not known: a name
        // the object does not hold is looked for on the anchor, whose
        // dictionary members are only the copy the object published.
        let mirror = !discovered_host
            && anchor
            && dictionary
            && (host.is_some() || engine.identities().is_receiver_anchor(canonical));
        let mut closure_receiver = None;
        let mut closure_unbound = false;
        let mut value_key = None;
        if let Some(handle) = crate::handle_from_id(id) {
            let held = engine
                .core()
                .value_handle(handle)
                .map_err(|_| ObjectError::InvalidObject)?;
            value_key = Some(
                engine
                    .core()
                    .resolve_handle(handle)
                    .map_err(|_| ObjectError::InvalidObject)?,
            );
            if let Variant::Object(closure) = held {
                let distinct = match (closure.object(), closure.objthis()) {
                    (Some(object), Some(receiver)) if !Rc::ptr_eq(object, receiver) => {
                        Some(Rc::clone(receiver))
                    }
                    _ => None,
                };
                closure_unbound = distinct.is_none()
                    && closure.objthis().is_none()
                    && closure
                        .object()
                        .is_some_and(|object| object.context().is_some());
                closure_receiver = distinct;
            }
        }
        let receiver = value_key
            .and_then(|key| root.function_receiver(key))
            .or(closure_receiver);
        // A retained closure that reaches a receiver — its own or the
        // receiver cached for the published function — is not unbound.
        let closure_unbound = closure_unbound && receiver.is_none();
        Ok(Self {
            retained: Rc::new(value),
            canonical,
            engine,
            class_names: Rc::new(RefCell::new(class_names)),
            valid: Rc::new(Cell::new(valid)),
            root: Rc::downgrade(root),
            owned_root: None,
            crossings: Rc::clone(&root.crossings),
            host,
            receiver,
            closure_unbound,
            mirror,
            direct: discovered_host,
            log,
        })
    }

    /// The id this object answers in its runtime.
    ///
    /// The id belongs to the object and not to the handle: every handle that
    /// names the same object answers it, whichever scope built the handle, and
    /// the counter it comes from never hands one out twice, so an id never
    /// comes to name a second object.
    pub fn identity(&self) -> u64 {
        self.engine.identities().id(self.canonical)
    }

    /// The scope the object belongs to.
    ///
    /// # Errors
    ///
    /// [`ObjectError::InvalidObject`] when the scope is gone: an object that
    /// outlives the scope it was read in has nowhere to publish a Rust object
    /// and no store keying an anchor to it.
    fn root(&self) -> Result<SharedGlobals, ObjectError> {
        self.root
            .upgrade()
            .or_else(|| self.owned_root.clone())
            .ok_or(ObjectError::InvalidObject)
    }

    /// The scope this handle belongs to, for values published through it.
    ///
    /// A published value outlives the native call that made it and must keep
    /// the scope its engine anchors and native functions are keyed in alive.
    /// An object stored inside the scope keeps only the weak link above.
    pub fn scope(&self) -> Result<SharedGlobals, ObjectError> {
        self.root()
    }

    /// The anchored Rust object the engine member `name` holds, when it holds
    /// one.
    ///
    /// A write publishes an object the engine cannot hold behind an anchor
    /// ([`retain_host_object`]), and the engine member names that anchor. The
    /// member is read with its property left alone and required to exist, so a
    /// property is not invoked here and an absent name answers nothing; every
    /// other member is the engine's to call. The value carries no receiver of
    /// its own, so the call entry hands the caller's receiver to a function it
    /// answers.
    pub(super) fn anchored_member(&self, name: &TjsString) -> Option<Variant> {
        let root = match self.root() {
            Ok(root) => root,
            Err(error) => {
                self.report(&error);
                return None;
            }
        };
        if !root.has_hosted() {
            return None;
        }
        let shape = match self.engine.member_read_exact(
            self.id(),
            &name.to_string(),
            crate::TJS_IGNOREPROP | crate::TJS_MEMBERMUSTEXIST,
        ) {
            Ok(shape) => shape,
            Err(error) => {
                self.report(&ObjectError::Engine(TjsString::from(error)));
                return None;
            }
        };
        let value = match shape {
            MemberShape::Object(object) => {
                let handle = match CHandle::with_root(self.engine.clone(), object, root) {
                    Ok(handle) => handle,
                    Err(error) => {
                        self.report(&error);
                        return None;
                    }
                };
                handle.host.as_ref()?;
                object_value(handle)
            }
            MemberShape::BoundObject(object, receiver) => {
                let handle = match CHandle::with_root(self.engine.clone(), object, root.clone()) {
                    Ok(handle) => handle,
                    Err(error) => {
                        self.report(&error);
                        return None;
                    }
                };
                handle.host.as_ref()?;
                match bound_object_value(handle, receiver, &root) {
                    Ok(value) => value,
                    Err(error) => {
                        self.report(&error);
                        return None;
                    }
                }
            }
            MemberShape::Absent
            | MemberShape::Void
            | MemberShape::Null
            | MemberShape::Octet(_)
            | MemberShape::Scalar(_) => return None,
        };
        Some(value)
    }

    /// The engine the object belongs to.
    pub fn engine(&self) -> &Rc<Tjs2Engine> {
        &self.engine
    }

    /// The retained id the engine calls use.
    pub fn id(&self) -> Tjs2ValueId {
        self.retained.raw_id()
    }

    /// The failure an object that has been invalidated answers with.
    fn live(&self) -> Result<(), ObjectError> {
        if self.valid.get() {
            Ok(())
        } else {
            Err(ObjectError::InvalidObject)
        }
    }

    /// Counts this entry into the engine, and gives the engine the global
    /// members the scope has changed but not written through.
    ///
    /// The entry may run engine code that reads a global and one that writes
    /// one, so the scope's own values are written first, and every member the
    /// scope projected before the call is asked of the engine again before it
    /// is answered.
    fn enter(&self) -> Result<(), ObjectError> {
        let Some(root) = self.root.upgrade() else {
            return Ok(());
        };
        root.entered();
        flush_globals(&root)
    }

    /// Reports a failure this entry cannot answer with.
    fn report(&self, error: &ObjectError) {
        if let Some(log) = &self.log {
            log(&error.to_string());
        }
    }

    /// The moment the engine was last entered for this object's scope.
    ///
    /// It is the scope's count of entries plus the scripts the engine itself
    /// evaluated, which is the other way engine code can run; it never goes
    /// backwards, so a member stamped with an earlier moment is one the engine
    /// may have overwritten since.
    ///
    /// The shared cell is read directly: a lost root needs no reset because an
    /// entry upgrades the same weak link, so a scope that is gone can never be
    /// entered again and its count stays at its exact final value.
    pub fn epoch(&self) -> u64 {
        self.crossings
            .get()
            .wrapping_add(self.engine.script_evaluation_count())
    }

    /// Writes a member the scope owns onto the engine object this handle
    /// stands for.
    ///
    /// It is the write a global member's projection makes, so it is not an
    /// entry into the engine: the scope's own write runs no script of the
    /// engine's, and a member stamped before it is still the value the engine
    /// holds. A write of a name the engine object does not hold creates it.
    ///
    /// # Errors
    ///
    /// The value cannot cross into the engine, or the engine refused the
    /// write.
    pub fn project_member(&self, name: &TjsString, value: &Variant) -> Result<(), ObjectError> {
        self.live()?;
        self.store_member(name, MemberFlags::ENSURE, value)
    }

    /// Reads a member the scope owns back from the engine object this handle
    /// stands for.
    ///
    /// It is the read a global member's projection is confirmed with, so it is
    /// not an entry into the engine: a member stamped before it is still
    /// current afterwards, and confirming one member does not make the next
    /// one ask again.
    ///
    /// # Errors
    ///
    /// The engine answered no member, or refused the read.
    pub fn read_projection(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.read_through(name, flags, objthis)
    }

    /// Reads one member from the engine object this handle stands for.
    fn read_through(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.live()?;
        if self.direct
            && let Some(host) = &self.host
        {
            return host.prop_get(name, flags, objthis);
        }
        // An anchor is a mirror: the dictionary the engine holds for a Rust
        // object does not own the object's members, so a key it does not hold is
        // no member at all and not an empty one that happens to be stored there.
        let flags = if self.mirror {
            flags | MemberFlags::MUST_EXIST
        } else {
            flags
        };
        if let Some(host) = &self.host {
            match host.prop_get(name, flags, objthis) {
                Ok(value) => return Ok(value),
                Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist) => {}
                Err(error) => return Err(error),
            }
            let root = self.root()?;
            return read_member(&self.engine, self.id(), &name.to_string(), flags, &root);
        }
        let root = self.root()?;
        let answer = read_member(&self.engine, self.id(), &name.to_string(), flags, &root);
        // An instance member of a native class lives on the receiver's object,
        // and the class object's own read cannot carry a receiver. Only a name
        // the class object holds can be such a member: a name it does not hold
        // is absent, and the reader's receiver is not a second place to look.
        if answer.is_err()
            && let Some(receiver) = objthis
            && self.holds_member(name)
        {
            let receiver_id = match receiver.engine_id() {
                Some(id) => Some(id),
                None => match dispatch_key(receiver) {
                    Ok(id) => root.cached_anchor(id).map(|anchor| anchor.raw_id()),
                    Err(error) => {
                        self.report(&error);
                        None
                    }
                },
            };
            if let Some(id) = receiver_id
                && id != self.id()
                && let Ok(value) = read_member(&self.engine, id, &name.to_string(), flags, &root)
            {
                return Ok(value);
            }
        }
        answer
    }

    /// Whether this object holds `name` itself, without asking the receiver.
    fn holds_member(&self, name: &TjsString) -> bool {
        let flags = crate::TJS_IGNOREPROP | crate::TJS_MEMBERMUSTEXIST;
        self.engine
            .member_read_exact(self.id(), &name.to_string(), flags)
            .is_ok_and(|shape| !matches!(shape, crate::MemberShape::Absent))
    }

    /// Stores one member on the engine object, with the flags the write
    /// carries.
    fn store_member(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
    ) -> Result<(), ObjectError> {
        let root = self.root()?;
        self.store_member_on(self.id(), &root, name, flags, value)
    }

    /// Stores one member on the engine object `target`.
    fn store_member_on(
        &self,
        target: Tjs2ValueId,
        root: &SharedGlobals,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
    ) -> Result<(), ObjectError> {
        let mut keep = Vec::new();
        let crossing = to_value(&self.engine, value, root, &mut keep)?;
        let member = name.to_string();
        // The write carries the instruction's own flags, unrewritten: a flagless
        // assignment asks the object to set what it holds, so an object that
        // does not hold the name refuses it, and the receiver's scope chain
        // reaches the object behind it. Ensuring the name here would create it
        // on the receiver instead, where the script's own scope never looks.
        let answer = self
            .engine
            .set_member_with_flags(target, &member, flags.bits(), &crossing);
        drop(keep);
        match answer {
            Ok(()) => Ok(()),
            Err(error) if crate::is_missing_member(&error) => Err(ObjectError::MemberMustExist),
            // The engine ran the write and reported its own failure; the text is
            // its message, not a refusal of the object surface.
            Err(error) => Err(ObjectError::Engine(TjsString::from(error))),
        }
    }
}

/// The names a retained string array holds, in its own order.
fn names_of(engine: &Tjs2Engine, array: DetachedValue) -> Result<Vec<TjsString>, ObjectError> {
    let count = match engine
        .member(array.raw_id(), "count")
        .map_err(|_| ObjectError::CallNotServed)?
    {
        TjsValue::Integer(count) => {
            usize::try_from(count).map_err(|_| ObjectError::CallNotServed)?
        }
        TjsValue::Void
        | TjsValue::Real(_)
        | TjsValue::String(_)
        | TjsValue::Octet(_)
        | TjsValue::Object
        | TjsValue::Retained(_) => return Err(ObjectError::CallNotServed),
    };
    let mut names = Vec::with_capacity(count);
    for index in 0..count {
        match engine
            .member(array.raw_id(), &index.to_string())
            .map_err(|_| ObjectError::CallNotServed)?
        {
            TjsValue::String(name) => names.push(TjsString::from(name)),
            TjsValue::Void
            | TjsValue::Integer(_)
            | TjsValue::Real(_)
            | TjsValue::Octet(_)
            | TjsValue::Object
            | TjsValue::Retained(_) => return Err(ObjectError::CallNotServed),
        }
    }
    Ok(names)
}

/// The class names of a value, most-derived first.
///
/// A Rust-owned value answers the names it carries; an engine object is asked
/// through the ABI's class-name array. A handle is built from inside a walk
/// over the object, so building one must not read its own names back through
/// the member surface: that read is a member read, and a member read can run
/// the walk again.
fn class_names_of(engine: &Tjs2Engine, id: Tjs2ValueId) -> Result<Vec<TjsString>, ObjectError> {
    if let Some(handle) = crate::handle_from_id(id) {
        return engine
            .core()
            .class_names_handle(handle)
            .map_err(|_| ObjectError::InvalidObject);
    }
    let names = engine
        .class_names(id)
        .map_err(|_| ObjectError::InvalidObject)?;
    names_of(engine, names)
}

/// The engine value a variant marshals to.
///
/// Scalar kinds cross as themselves; an octet's bytes are copied into the
/// owned value. An object crosses as a duplicate of its retained id, because
/// the engine consumes the retention it is handed; a `null` object crosses as
/// a retained `null`. An object the engine cannot hold is published as an
/// engine value ([`retain_host_object`]) and crosses as that value, so a
/// member write stores the same function or anchor an argument hands over.
///
/// The retentions the crossing takes are pushed onto `keep`: the engine
/// consumes them when it copies the value, so they must outlive the call, not
/// the marshalling.
fn to_value(
    engine: &Tjs2Engine,
    variant: &Variant,
    globals: &SharedGlobals,
    keep: &mut Vec<DetachedValue>,
) -> Result<TjsValue, ObjectError> {
    match variant {
        Variant::Void => Ok(TjsValue::Void),
        Variant::Integer(value) => Ok(TjsValue::Integer(*value)),
        Variant::Real(value) => Ok(TjsValue::Real(*value)),
        Variant::String(text) => Ok(TjsValue::String(text.to_string())),
        Variant::Octet(octet) => Ok(TjsValue::Octet(octet.as_slice().to_vec())),
        Variant::Object(closure) => object_to_value(engine, closure, globals, keep),
    }
}

/// The engine value a script object marshals to.
///
/// An object with an engine id crosses as a duplicate of that id. An object the
/// Rust object model owns is published behind an anchor with the scope's
/// `globals`, so the engine holds the same value a member write stores. A
/// published callable crosses with the original's type text, and with its
/// engine-owned receiver when it has one, so the engine quotes the value the
/// script handed it.
fn object_to_value(
    engine: &Tjs2Engine,
    closure: &Closure,
    globals: &SharedGlobals,
    keep: &mut Vec<DetachedValue>,
) -> Result<TjsValue, ObjectError> {
    let receiver = match (closure.object(), closure.objthis()) {
        (Some(object), Some(receiver)) if !Rc::ptr_eq(object, receiver) => Some(receiver),
        _ => None,
    };
    let retained = match closure.object() {
        // `null` is an object with no handle; the engine has a retained form
        // for it, so it crosses as itself.
        None => engine
            .retain_null()
            .map_err(|_| ObjectError::CallNotServed)?,
        Some(object) => match object.engine_id() {
            Some(id) => engine
                .duplicate_retained(id)
                .map_err(|_| ObjectError::CallNotServed)?,
            None => anchor_object(engine, object, globals, receiver)?,
        },
    };
    let value = retained_value(&retained);
    keep.push(retained);
    Ok(value)
}

/// The argument a retention crosses the interface as.
///
/// The id is the engine's own opaque handle, and the ABI carries it in the
/// retained-value slot; this is that slot's value, not an address the bridge
/// derived. The retention is consumed by the copy the engine makes; the handle
/// that carries it is dropped after the call, and the release of a consumed id
/// is a no-op.
fn retained_value(value: &DetachedValue) -> TjsValue {
    TjsValue::Retained(value.raw_id().as_ptr() as u64)
}

/// The variant a scalar engine answer marshals to.
///
/// An object never reaches here: the read and the call adopt it through
/// [`CHandle`].
fn to_variant(answer: TjsValue) -> Result<Variant, ObjectError> {
    match answer {
        TjsValue::Void => Ok(Variant::Void),
        TjsValue::Integer(value) => Ok(Variant::Integer(value)),
        TjsValue::Real(value) => Ok(Variant::Real(value)),
        TjsValue::String(text) => Ok(Variant::String(TjsString::from(text))),
        TjsValue::Octet(bytes) => Ok(Variant::Octet(Octet::from_vec(bytes))),
        TjsValue::Object | TjsValue::Retained(_) => Err(ObjectError::CallNotServed),
    }
}

/// The argument list a dispatch call crosses with.
///
/// Each argument crosses by the same rule a member write uses: an object the
/// engine cannot hold is published behind an anchor ([`to_value`]), so a
/// function value handed to an engine call is the engine's value too.
fn arguments(
    engine: &Tjs2Engine,
    argv: Option<&[Variant]>,
    globals: &SharedGlobals,
    keep: &mut Vec<DetachedValue>,
) -> Result<Vec<TjsValue>, ObjectError> {
    match argv {
        Some(argv) => argv
            .iter()
            .map(|value| to_value(engine, value, globals, keep))
            .collect(),
        None => Ok(Vec::new()),
    }
}

/// The receiver id a call crosses with.
///
/// `None` is no fallback receiver: the engine then uses the value's own
/// receiver, or the value itself. A receiver the Rust object model owns has no
/// retained id of its own, so it crosses as the engine anchor it published
/// ([`anchor_object`]); that anchor is where a native base class keeps the
/// instance state it attaches.
fn receiver_id(
    engine: &Tjs2Engine,
    root: &SharedGlobals,
    objthis: Option<&dyn Dispatch>,
) -> Result<Option<Tjs2ValueId>, ObjectError> {
    match objthis {
        None => Ok(None),
        Some(receiver) => match receiver.engine_id() {
            Some(id) => Ok(Some(id)),
            None => Ok(Some(anchor_for_receiver(engine, receiver, root)?)),
        },
    }
}

/// The variant an engine call answer becomes.
fn call_answer(
    engine: &Rc<Tjs2Engine>,
    answer: CallAnswer,
    root: &SharedGlobals,
) -> Result<Variant, ObjectError> {
    match answer {
        CallAnswer::Null => Ok(Variant::Object(Closure::null())),
        CallAnswer::Object(object) => Ok(object_value(CHandle::with_root(
            engine.clone(),
            object,
            Rc::clone(root),
        )?)),
        CallAnswer::Scalar(value) => to_variant(value),
    }
}

/// The object value a handle becomes.
///
/// A value whose call runs code — a function or a class — carries no receiver,
/// so a call uses the receiver the caller computed. Every other object is its
/// own receiver, which is how a member call on a container reaches the
/// container.
///
/// A handle that stands in front of a Rust object answers **that object**: an
/// anchor is the engine's copy of a value the Rust object model owns, so the
/// value read back is the one that was written, and two reads of one member are
/// one object. The handle's retention goes with it — the engine member the
/// anchor was written to is what keeps the anchor alive.
fn object_value(handle: CHandle) -> Variant {
    // A class object and a function carry no class names. They must not bind
    // themselves as the receiver: `super.Native(...)` and a method copied onto
    // an instance run on the frame's `this`, which is the instance. Every
    // other engine object is its own receiver.
    let own_receiver = handle.context().is_none() && !handle.class_names().is_empty();
    let published_receiver = handle.receiver.clone();
    let object: Rc<dyn Dispatch> = match handle.host.clone() {
        Some(host) => host,
        None => Rc::new(handle),
    };
    let receiver = published_receiver.or_else(|| own_receiver.then(|| Rc::clone(&object)));
    match receiver {
        Some(receiver) => Variant::Object(Closure::with(Some(object), Some(receiver))),
        None => Variant::Object(Closure::new(object)),
    }
}

/// The object value an engine read answers when its closure carries a distinct
/// receiver.
fn bound_object_value(
    handle: CHandle,
    receiver: DetachedValue,
    root: &SharedGlobals,
) -> Result<Variant, ObjectError> {
    let receiver = CHandle::with_root(handle.engine.clone(), receiver, Rc::clone(root))?;
    // A property published through a dictionary anchor reads back with the
    // anchor as its receiver. The anchor is publication state; the member's
    // holder is the receiver the property accessor must take.
    if handle
        .context()
        .is_some_and(|context| context.kind() == crate::vm::codegen::context::ContextType::Property)
        && receiver.host.as_ref().is_some_and(|receiver_host| {
            handle
                .host
                .as_ref()
                .is_some_and(|property_host| Rc::ptr_eq(property_host, receiver_host))
        })
    {
        return Ok(object_value(handle));
    }
    let Variant::Object(receiver) = object_value(receiver) else {
        return Err(ObjectError::CallNotServed);
    };
    let receiver = receiver
        .object()
        .cloned()
        .ok_or(ObjectError::CallNotServed)?;
    let Variant::Object(object) = object_value(handle) else {
        return Err(ObjectError::CallNotServed);
    };
    Ok(Variant::Object(object.rebind(Some(receiver))))
}

/// The member a read answered, as a variant.
fn read_member(
    engine: &Rc<Tjs2Engine>,
    id: Tjs2ValueId,
    name: &str,
    flags: MemberFlags,
    root: &SharedGlobals,
) -> Result<Variant, ObjectError> {
    let shape = engine
        .member_read_exact(id, name, flags.bits())
        // The engine ran the read and reported its own failure; the text is its
        // message, not a refusal of the object surface.
        .map_err(|error| ObjectError::Engine(TjsString::from(error)))?;
    member_value(engine, shape, root)
}

/// The variant a member's shape crosses back as.
fn member_value(
    engine: &Rc<Tjs2Engine>,
    shape: MemberShape,
    root: &SharedGlobals,
) -> Result<Variant, ObjectError> {
    match shape {
        MemberShape::Absent => Err(ObjectError::MemberNotFound),
        MemberShape::Void => Ok(Variant::Void),
        MemberShape::Null => Ok(Variant::Object(Closure::null())),
        MemberShape::Object(object) => {
            let handle = CHandle::with_root(engine.clone(), object, Rc::clone(root))?;
            Ok(object_value(handle))
        }
        MemberShape::BoundObject(object, receiver) => {
            let handle = CHandle::with_root(engine.clone(), object, Rc::clone(root))?;
            bound_object_value(handle, receiver, root)
        }
        MemberShape::Octet(bytes) => Ok(Variant::Octet(Octet::from_vec(bytes))),
        MemberShape::Scalar(value) => to_variant(value),
    }
}

/// Retain `object` as a value the engine can hold.
///
/// The object is Rust-owned, so it is published as an engine value. A callable
/// becomes a native function object whose callback runs the Rust code; every
/// other object becomes a dictionary anchor whose members mirror the Rust
/// object's, and the object itself is the store host. Code that reaches either
/// value through the Rust bridge sees the object itself, so a class, a function
/// or a dictionary keeps its identity after the call that produced it. A member
/// write publishes an object this way too, so a value a Rust-executed script
/// writes is on the engine object the write named.
pub fn retain_host_object(
    engine: &Tjs2Engine,
    object: &Rc<dyn Dispatch>,
    _globals: &SharedGlobals,
) -> Result<DetachedValue, ObjectError> {
    match engine
        .retain_object(Rc::clone(object))
        .map_err(|_| ObjectError::CallNotServed)?
    {
        crate::RetainedValue::Object(value) => Ok(value),
        crate::RetainedValue::Value(_) => Err(ObjectError::CallNotServed),
    }
}

/// The address that names a Rust object in its scope's anchor table.
///
/// The id is not script-visible: it only allows a later call that reaches the
/// same object to find the engine object that object already published, so a
/// native base class keeps the instance state it attached to it.
fn object_key(object: &Rc<dyn Dispatch>) -> Result<u64, ObjectError> {
    object.object_id().ok_or(ObjectError::NoIdentity)
}

/// The id that names a borrowed Rust object in its scope's anchor table.
fn dispatch_key(object: &dyn Dispatch) -> Result<u64, ObjectError> {
    object.object_id().ok_or(ObjectError::NoIdentity)
}

/// The retained id that keys an engine object's state in a scope.
fn canonical_id(engine: &Tjs2Engine, id: Tjs2ValueId) -> Result<Tjs2ValueId, ObjectError> {
    engine
        .find_retained_id(id)
        .ok_or(ObjectError::NoCanonicalId)
}

/// The canonical id a new handle keeps, with the refusal's context.
///
/// The only answer to a missing id is the typed refusal. The raw id is never
/// used in its place: it names one retention, not the value the handle stands
/// for. The diagnostic names the crossing, the value, its classes and the two
/// store facts that decide where the handle was built.
fn canonical_handle_id(
    engine: &Tjs2Engine,
    id: Tjs2ValueId,
    class_names: &[TjsString],
    anchor: bool,
    hosted: bool,
    log: Option<&LogSink>,
) -> Result<Tjs2ValueId, ObjectError> {
    if let Some(canonical) = engine.find_retained_id(id) {
        return Ok(canonical);
    }
    let names = class_names
        .iter()
        .map(|name| name.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let message = format!(
        "no canonical retained id at CHandle::with_store: raw id {id:?}, class names [{names}], anchor request {anchor}, store host {hosted}"
    );
    if let Some(sink) = log {
        sink(&message);
    }
    eprintln!("vm.tjs: {message}");
    Err(ObjectError::NoCanonicalId)
}

/// The anchor a borrowed Rust receiver already has, or a fresh one it can be
/// handed to an engine call as.
///
/// The class's own code runs in a Rust object, but the `extends` call hands
/// the native base class that object as its receiver. The anchor is the
/// engine's stand-in for it; a later crossing fills in the host and the
/// members the Rust object has by then. The class names are the exception: a
/// fresh anchor carries them at once, so the engine's copy of a receiver
/// answers a class question the same way on the call that made the anchor and
/// on every call after it.
fn anchor_for_receiver(
    engine: &Tjs2Engine,
    receiver: &dyn Dispatch,
    globals: &SharedGlobals,
) -> Result<Tjs2ValueId, ObjectError> {
    let root = root_of(globals);
    let key = dispatch_key(receiver)?;
    if let Some(anchor) = root.cached_anchor(key) {
        let id = anchor.raw_id();
        let identity = engine.identities().id(canonical_id(engine, id)?);
        let since = engine.identities().mirrored(identity);
        let generation = mirror_object(
            engine,
            MirrorRun {
                anchor: id,
                object: receiver,
                globals,
                preserve_properties: true,
                since,
                holder: None,
            },
        )?;
        engine.identities().set_mirrored(identity, generation);
        return Ok(id);
    }
    let anchor = new_anchor(engine, receiver)?;
    let id = anchor.raw_id();
    root.cache_anchor(key, Rc::new(anchor));
    root.mark_hosted();
    // The anchor is the engine's stand-in for this receiver, so the scope's
    // store for it names the Rust object. A read of the anchor then asks the
    // object itself, which is where the class put the members it attached —
    // the class-named constructor member among them. Without the host the
    // anchor answers only the class names written below.
    if let Some(object) = receiver.owned_handle() {
        child_of(globals, id).set_host(Rc::clone(&object));
        engine.identities().set_anchor_host(id, object);
    }
    engine.identities().record_receiver_anchor(id);
    mirror_class_names(engine, id, receiver)?;
    Ok(id)
}

/// Publishes `object` behind an engine value in `globals`'s scope.
///
/// A callable object is published as a native function object, so the engine
/// can call it. Every other object is published behind an engine dictionary
/// anchor. A walk that is inside this object answers its anchor without a
/// second walk of the same members, so an object that reaches itself is the
/// anchor the walk already made.
fn anchor_object(
    engine: &Tjs2Engine,
    object: &Rc<dyn Dispatch>,
    globals: &SharedGlobals,
    receiver: Option<&Rc<dyn Dispatch>>,
) -> Result<DetachedValue, ObjectError> {
    // An object a host did not number gets its identity here, at the seam that
    // publishes it. The view carries one id for every value that holds it, so
    // the anchor and the mirror are named without using the object's address.
    let identified: Rc<dyn Dispatch>;
    let object = if object.object_id().is_none() && object.engine_id().is_none() {
        identified = Rc::new(Identified::over(Rc::clone(object)));
        &identified
    } else {
        object
    };
    let root = root_of(globals);
    let valid = object.is_valid();
    if valid && is_callable(engine, object)? {
        return function_object(engine, object, receiver, globals);
    }
    let key = object_key(object)?;
    if let Some(anchor) = root.cached_anchor(key) {
        let id = anchor.raw_id();
        let store = child_of(globals, id);
        if store.host().is_none() {
            root.mark_hosted();
        }
        store.set_host(Rc::clone(object));
        engine.identities().set_anchor_host(id, Rc::clone(object));
        if !valid {
            return engine
                .duplicate_retained(id)
                .map_err(|_| ObjectError::CallNotServed);
        }
        // The anchor of an object the walk is inside is the value the cycle
        // names: it is the object's own engine value, filled as far as the walk
        // has reached it. Only the frame that owns the walk advances the
        // generation the next crossing mirrors from.
        if root.mirroring.borrow().contains(&key) {
            return engine
                .duplicate_retained(id)
                .map_err(|_| ObjectError::CallNotServed);
        }
        // A native base class attached its members to this anchor, and a
        // property member is a live object there. The Rust object may hold a
        // snapshot of that property's value from construction, and writing it
        // back would replace the property with the value it once answered.
        let identity = engine.identities().id(canonical_id(engine, id)?);
        let since = engine.identities().mirrored(identity);
        let generation = mirror_object(
            engine,
            MirrorRun {
                anchor: id,
                object: object.as_ref(),
                globals,
                preserve_properties: true,
                since,
                holder: Some(object),
            },
        )?;
        engine.identities().set_mirrored(identity, generation);
        return engine
            .duplicate_retained(id)
            .map_err(|_| ObjectError::CallNotServed);
    }
    let anchor = new_anchor(engine, object.as_ref())?;
    let id = anchor.raw_id();
    root.cache_anchor(key, Rc::new(anchor));
    root.mark_hosted();
    child_of(globals, id).set_host(Rc::clone(object));
    engine.identities().set_anchor_host(id, Rc::clone(object));
    if !valid {
        return engine
            .duplicate_retained(id)
            .map_err(|_| ObjectError::CallNotServed);
    }
    let identity = engine.identities().id(canonical_id(engine, id)?);
    let generation = mirror_object(
        engine,
        MirrorRun {
            anchor: id,
            object: object.as_ref(),
            globals,
            preserve_properties: false,
            since: None,
            holder: Some(object),
        },
    )?;
    engine.identities().set_mirrored(identity, generation);
    engine
        .duplicate_retained(id)
        .map_err(|_| ObjectError::CallNotServed)
}

/// The fresh engine anchor a Rust object is published as.
///
/// A dense sequence becomes an engine array, so its indices and length answer
/// there; every other object becomes a dictionary.
fn new_anchor(engine: &Tjs2Engine, object: &dyn Dispatch) -> Result<DetachedValue, ObjectError> {
    let anchor = if object.dense_items().is_some() {
        engine.new_array()
    } else {
        engine.new_dictionary()
    };
    anchor.map_err(|_| ObjectError::CallNotServed)
}

/// The receiver a mirrored callable member is published with.
///
/// A member whose value is code belongs to the object that holds it, so the
/// engine's copy of that member must carry the holder as its receiver. A
/// value that already carries a receiver of its own keeps it: a script can
/// store `other.method` on this object, and the bound method still runs with
/// `other` as `this`.
///
/// `None` is a value that is not code, which is mirrored as itself.
fn mirrored_receiver(
    engine: &Tjs2Engine,
    value: &Variant,
    holder: Option<&Rc<dyn Dispatch>>,
) -> Result<Option<Rc<dyn Dispatch>>, ObjectError> {
    let Variant::Object(closure) = value else {
        return Ok(None);
    };
    if !is_rust_callable(engine, value)? {
        return Ok(None);
    }
    Ok(closure.objthis().cloned().or_else(|| holder.cloned()))
}

/// Whether a Rust object is a function value the engine can call.
///
/// A context is code, so its call needs a machine and the object cannot be
/// held as a member table. A native function value has no context and reports
/// itself as a `Function`; the member-table objects answer neither and keep
/// the dictionary anchor. An object the engine owns is asked the engine, which
/// is the only source that knows what its classes carry, and a refusal of that
/// question is reported instead of silently choosing the dictionary.
fn is_callable(engine: &Tjs2Engine, object: &Rc<dyn Dispatch>) -> Result<bool, ObjectError> {
    if let Some(context) = object.context() {
        return Ok(context.kind() != ContextType::Property);
    }
    match object.engine_id() {
        Some(id) if !object.is_host_proxy() => engine_instance_of(engine, id, "Function"),
        _ => object.is_instance_of(&TjsString::from("Function"), None),
    }
}

/// Whether a Rust value's call runs code.
fn is_rust_callable(engine: &Tjs2Engine, value: &Variant) -> Result<bool, ObjectError> {
    match value {
        Variant::Object(closure) => match closure.object() {
            Some(object) => is_callable(engine, object),
            None => Ok(false),
        },
        _ => Ok(false),
    }
}

/// Whether an engine object belongs to `class`, for a question the bridge asks
/// about a value it has to mirror.
///
/// A native class answers the names it carries and refuses every other: a
/// native function names itself `Function`, a native property names itself
/// `Property`, and a native class names itself `Class` and its own class name.
/// That refusal is the object's answer for a name it does not carry, which is
/// the question's negative and not a fault of the object surface; every other
/// refusal travels.
fn engine_instance_of(
    engine: &Tjs2Engine,
    id: Tjs2ValueId,
    class: &str,
) -> Result<bool, ObjectError> {
    match engine.is_instance_of(id, class) {
        Ok(answer) => Ok(answer),
        Err(refusal) if class_question_refused(&refusal) => Ok(false),
        Err(_) => Err(ObjectError::CallNotServed),
    }
}

/// Whether an engine refusal is the answer of a class asked for a name it does
/// not carry.
fn class_question_refused(refusal: &str) -> bool {
    message::default_text(message::TJS_NOT_IMPLEMENTED) == Some(refusal)
}

/// Publishes a callable Rust object as a native function value.
///
/// The value is a real TJS function object, so both a call and a construction
/// reach the Rust object instead of the dictionary anchor that cannot be
/// called. The function value is cached per object, like a dictionary anchor,
/// so the native instance a construction attaches to the same object stays
/// reachable. Its type text is the original's, and an engine-owned receiver
/// travels with the retention, so an engine member that formats the argument
/// names what the script handed it. A Rust-owned receiver stays named by the
/// bridge's function cache.
fn function_object(
    engine: &Tjs2Engine,
    object: &Rc<dyn Dispatch>,
    receiver: Option<&Rc<dyn Dispatch>>,
    globals: &SharedGlobals,
) -> Result<DetachedValue, ObjectError> {
    let root = root_of(globals);
    let (receiver_key, objthis) = match receiver {
        Some(receiver) => match receiver.engine_id() {
            Some(id) => {
                let id = canonical_id(engine, id)?;
                (Some(ReceiverId::Engine(id)), id)
            }
            None => {
                let key = ReceiverId::Object(dispatch_key(receiver.as_ref())?);
                // The receiver's anchor is the one the enclosing mirror is
                // building, so the crossing finds the walk that is inside it
                // instead of starting a second walk that mirrors the callable
                // bound back to it. The receiver itself stays on the Rust side
                // of the bridge, so the engine value carries no receiver of
                // its own.
                drop(anchor_object(engine, receiver, globals, None)?);
                (Some(key), Tjs2ValueId::null())
            }
        },
        None => (None, Tjs2ValueId::null()),
    };
    let type_text = match object.text_type() {
        Some(text) => text.to_string(),
        None => String::new(),
    };
    let key = (object_key(object)?, receiver_key);
    if let Some(function) = root.cached_function(key) {
        let id = function.raw_id();
        engine
            .set_object_type(id, &type_text)
            .map_err(|_| ObjectError::CallNotServed)?;
        child_of(globals, id).set_host(Rc::clone(object));
        if let Some(receiver) = receiver {
            let receiver_key = value_cache_key(engine, id).ok_or(ObjectError::InvalidObject)?;
            root.cache_function_receiver(receiver_key, Rc::clone(receiver));
        }
        return engine
            .duplicate_retained(id)
            .map_err(|_| ObjectError::CallNotServed);
    }
    let host = Box::new(HostFunction::new(
        Rc::clone(object),
        receiver.cloned(),
        engine.weak_handle(),
        Rc::downgrade(&root),
    ));
    let function = engine
        .make_native_function(
            Box::into_raw(host) as *mut c_void,
            dispatch_host_function,
            release_host_function,
            objthis,
        )
        .map_err(|_| ObjectError::CallNotServed)?;
    let id = function.raw_id();
    engine
        .set_object_type(id, &type_text)
        .map_err(|_| ObjectError::CallNotServed)?;
    root.cache_function(key, Rc::new(function));
    child_of(globals, id).set_host(Rc::clone(object));
    if let Some(receiver) = receiver {
        let receiver_key = value_cache_key(engine, id).ok_or(ObjectError::InvalidObject)?;
        root.cache_function_receiver(receiver_key, Rc::clone(receiver));
    }
    engine
        .duplicate_retained(id)
        .map_err(|_| ObjectError::CallNotServed)
}

/// The stable engine id behind a host handle, when the handle names one.
///
/// Duplicating a retained value adds a fresh host handle over the same engine
/// retention, so the host handle cannot key anything that must survive the
/// duplicate; the retention's own id can.
fn value_cache_key(engine: &Tjs2Engine, id: Tjs2ValueId) -> Option<RetainedId> {
    let handle = crate::handle_from_id(id)?;
    engine.core().resolve_handle(handle).ok()
}

/// Copies a Rust object's class names and the members it changed onto its
/// engine anchor, and answers the generation the mirror now holds.
///
/// With `preserve_properties`, a name the anchor already holds as a native
/// property keeps that property: the Rust member is the value the property
/// last answered, not the property itself. `since` is the generation the
/// anchor last mirrored; `None` means every member is copied.
/// One mirror run: the anchor to publish into and the object whose surface is
/// published, with the walk state that run carries.
struct MirrorRun<'a> {
    anchor: Tjs2ValueId,
    object: &'a dyn Dispatch,
    globals: &'a SharedGlobals,
    /// Keep the anchor's own native properties instead of overwriting them with
    /// the values the Rust object holds.
    preserve_properties: bool,
    /// The generation the anchor last mirrored, or `None` for a full publish.
    since: Option<u64>,
    /// The owning handle, for a receiver whose members fall back to it.
    holder: Option<&'a Rc<dyn Dispatch>>,
}

fn mirror_object(engine: &Tjs2Engine, run: MirrorRun<'_>) -> Result<u64, ObjectError> {
    let MirrorRun {
        anchor,
        object,
        globals,
        preserve_properties,
        since,
        holder,
    } = run;
    let identity = object.object_id().ok_or(ObjectError::NoIdentity)?;
    let Some(_walk) = enter_mirror(&root_of(globals), identity) else {
        return Ok(since.unwrap_or(0));
    };
    mirror_class_names(engine, anchor, object)?;
    let changed = match since {
        Some(generation) => object.mirror_changes(generation)?,
        None => None,
    };
    let generation = match &changed {
        Some((generation, _)) => *generation,
        None => 0,
    };
    let mut members = match changed {
        Some((_, members)) => members,
        None => {
            let mut all = Vec::new();
            object
                .enum_members(MemberFlags::IGNORE_PROPERTY, &mut |name, _flags, value| {
                    all.push((name.clone(), value.clone()));
                    true
                })
                .map_err(|_| ObjectError::CallNotServed)?;
            all
        }
    };
    // The engine files the first name of a bucket in the bucket's own slot
    // and each later name at the head of its chain, then walks the chain
    // before the slot. Writing the object's walk backwards reproduces that
    // walk as long as no rehash re-files the chains between those writes.
    // Hidden pad members take the anchor's table to the width the object's
    // walk already uses; they are removed before the real write, so the
    // backwards write cannot rebuild and the resulting order is exact. The
    // pads count to the member map's bucket widths: eight to start, a
    // fourfold rehash on growth.
    let mut padded = 8usize;
    while padded < members.len() {
        padded *= 4;
    }
    let mut pads = Vec::with_capacity(padded);
    for index in 0..padded {
        let name = format!("\u{1}krkr_mirror_pad_{index}");
        engine
            .set_member_with_flags(
                anchor,
                &name,
                (MemberFlags::HIDDEN | MemberFlags::ENSURE).bits(),
                &TjsValue::Integer(0),
            )
            .map_err(|_| ObjectError::CallNotServed)?;
        pads.push(name);
    }
    for name in &pads {
        engine
            .delete_member(anchor, name)
            .map_err(|_| ObjectError::CallNotServed)?;
    }
    members.reverse();
    for (name, value) in members {
        if preserve_properties
            && matches!(value, Variant::Object(_))
            && anchor_member_is_property(engine, anchor, &name)?
        {
            continue;
        }
        let receiver = mirrored_receiver(engine, &value, holder)?;
        mirror_member(engine, anchor, &name, &value, globals, receiver.as_ref())?;
    }
    if let Some(elements) = object.dense_items() {
        for (index, value) in elements.iter().enumerate() {
            let index = i64::try_from(index).map_err(|_| ObjectError::CallNotServed)?;
            let name = TjsString::from(&Number::Integer(index));
            mirror_member(engine, anchor, &name, value, globals, None)?;
        }
        let length = i64::try_from(elements.len()).map_err(|_| ObjectError::CallNotServed)?;
        engine
            .set_member(anchor, "length", &TjsValue::Integer(length))
            .map_err(|_| ObjectError::CallNotServed)?;
    }
    Ok(generation)
}

/// Copies a Rust object's class names onto its engine anchor.
///
/// The Rust object is where a name is recorded: a class's own code adds the
/// class's name to the object it makes, and the names of the classes it extends
/// reach the object the same way. The engine answers a class question from the
/// names its own object carries, and the anchor is the engine's copy of that
/// object, so the names are mirrored onto it as the members are. A name the
/// anchor already carries is not added a second time: the same object is
/// published again on every crossing.
fn mirror_class_names(
    engine: &Tjs2Engine,
    anchor: Tjs2ValueId,
    object: &dyn Dispatch,
) -> Result<(), ObjectError> {
    let names = object.class_names();
    if names.is_empty() {
        return Ok(());
    }
    let class = names.first().cloned();
    let mut present = class_names_of(engine, anchor)?;
    let mut added = false;
    for name in names {
        if present.contains(&name) {
            continue;
        }
        engine
            .add_class_name(anchor, &name.to_string())
            .map_err(|_| ObjectError::CallNotServed)?;
        present.push(name);
        added = true;
    }
    if added && let Some(class) = class {
        // The engine prints the class name its object registered first, and
        // the anchor registered the container it was made as. The engine's
        // copy of this object prints the class the Rust object carries.
        engine
            .set_class_display(anchor, &class.to_string())
            .map_err(|_| ObjectError::CallNotServed)?;
    }
    Ok(())
}

/// Whether the anchor's member is a native class property rather than a value.
///
/// The member is the engine's, so the question is the engine's class question;
/// a class that answers no name at all answers `Property` with a no.
fn anchor_member_is_property(
    engine: &Tjs2Engine,
    anchor: Tjs2ValueId,
    name: &TjsString,
) -> Result<bool, ObjectError> {
    match engine.member_read_exact(
        anchor,
        &name.to_string(),
        crate::TJS_IGNOREPROP | crate::TJS_MEMBERMUSTEXIST,
    ) {
        Ok(MemberShape::Object(object) | MemberShape::BoundObject(object, _)) => {
            engine_instance_of(engine, object.raw_id(), "Property")
        }
        Ok(
            MemberShape::Absent
            | MemberShape::Void
            | MemberShape::Null
            | MemberShape::Octet(_)
            | MemberShape::Scalar(_),
        ) => Ok(false),
        // The exact read reports absence as a shape; every other refusal is
        // the engine's and travels.
        Err(_) => Err(ObjectError::CallNotServed),
    }
}

/// Copies the engine's class names for an anchor onto the Rust object behind
/// it.
fn sync_anchor_classes(
    engine: &Tjs2Engine,
    anchor: Tjs2ValueId,
    host: &dyn Dispatch,
) -> Result<(), ObjectError> {
    let names = engine
        .class_names(anchor)
        .map_err(|_| ObjectError::CallNotServed)?;
    let names = names_of(engine, names)?;
    let present = host.class_names();
    for name in names {
        if name.to_string() == "Dictionary" || present.contains(&name) {
            continue;
        }
        host.add_class_name(&name)?;
    }
    Ok(())
}

/// Makes the anchor the object a Rust receiver falls through to.
///
/// The engine object a native base class attached is the home of its own
/// members; the Rust object is the home of the class body's. A name the Rust
/// object does not hold is answered and written on the engine object, so a
/// native property stays live rather than becoming a value snapshot taken
/// before the constructor ran.
fn set_anchor_fallback(
    engine: &Rc<Tjs2Engine>,
    anchor: Tjs2ValueId,
    host: &dyn Dispatch,
    root: &SharedGlobals,
) -> Result<(), ObjectError> {
    let mut proxy = CHandle::with_root(
        engine.clone(),
        engine
            .duplicate_retained(anchor)
            .map_err(|_| ObjectError::CallNotServed)?,
        Rc::clone(root),
    )?;
    // The fallback is the engine side; if it stood in front of the same Rust
    // object a member the object does not hold would come back to it forever.
    proxy.host = None;
    host.set_fallback(Some(Rc::new(proxy)));
    Ok(())
}

/// Copies one Rust member's value onto an engine anchor.
fn mirror_member(
    engine: &Tjs2Engine,
    anchor: Tjs2ValueId,
    name: &TjsString,
    value: &Variant,
    globals: &SharedGlobals,
    receiver: Option<&Rc<dyn Dispatch>>,
) -> Result<(), ObjectError> {
    let member = name.to_string();
    match value {
        Variant::Object(closure) => match closure.object() {
            None => {
                let null = engine
                    .retain_null()
                    .map_err(|_| ObjectError::CallNotServed)?;
                set_retained_member(engine, anchor, &member, null)
            }
            Some(object) => {
                if let Some(id) = object.engine_id() {
                    let duplicate = engine
                        .duplicate_retained(id)
                        .map_err(|_| ObjectError::CallNotServed)?;
                    set_retained_member(engine, anchor, &member, duplicate)
                } else {
                    let nested = anchor_object(engine, object, globals, receiver)?;
                    set_retained_member(engine, anchor, &member, nested)
                }
            }
        },
        _ => {
            let mut keep = Vec::new();
            let crossing = to_value(engine, value, globals, &mut keep)?;
            let answer = engine.set_member(anchor, &member, &crossing);
            drop(keep);
            answer.map_err(|_| ObjectError::CallNotServed)
        }
    }
}

/// Sets an engine member from a retention, consuming the retention.
fn set_retained_member(
    engine: &Tjs2Engine,
    anchor: Tjs2ValueId,
    name: &str,
    value: DetachedValue,
) -> Result<(), ObjectError> {
    let id = value.raw_id();
    let crossing = TjsValue::Retained(id.as_ptr() as u64);
    let answer = engine.set_member(anchor, name, &crossing);
    drop(value);
    answer.map_err(|_| ObjectError::CallNotServed)
}

impl CHandle {
    /// Invokes this engine object through the ABI with the caller's answer flag.
    ///
    /// The flag decides whether the engine receives a result slot: a call whose
    /// value the caller drops must reach a native member as a null result, so
    /// the member compiles its own scripts without requiring a value.
    fn func_call_with_needed(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
        result_needed: bool,
    ) -> Result<Variant, ObjectError> {
        self.live()?;
        if let Some(host) = &self.host {
            return host.func_call(name, argv, objthis);
        }
        let root = self.root()?;
        let receiver = receiver_id(&self.engine, &root, objthis)?;
        let mut keep = Vec::new();
        let args = arguments(&self.engine, argv, &root, &mut keep)?;
        // A named call goes through the object's class chain; the value's own
        // call is its default member. The computed receiver crosses as its
        // retained id, so the engine's own receiver preference still wins.
        self.enter()?;
        let answer = if name.is_empty() {
            self.engine
                .call_value_answer(self.id(), &args, receiver, result_needed)
        } else {
            self.engine.call_member_answer(
                self.id(),
                &name.to_string(),
                &args,
                receiver,
                result_needed,
            )
        };
        drop(keep);
        // The engine ran the call and reported its own failure; its message is
        // the raise the script reads, so it travels instead of becoming "this
        // value cannot be called". The engine records a caught failure in its
        // own log, so the same record is kept here on the way out.
        let answer = answer.map_err(|error| {
            if let Some(sink) = root.log() {
                sink(&error);
            }
            ObjectError::Engine(TjsString::from(error))
        })?;
        if let Some(receiver) = objthis {
            // The engine attached the native class to the receiver's anchor,
            // not to the class object this call was made on. The class's own
            // code runs in the Rust object, which falls through to that anchor
            // for a member it does not hold.
            match receiver.engine_id() {
                Some(id) => {
                    // The store that published the anchor names its object; a
                    // store of another root of this VM asks the VM's table.
                    let host = child_of(&root, id)
                        .host()
                        .or_else(|| self.engine.identities().anchor_host(id));
                    if let Some(host) = host {
                        sync_anchor_classes(&self.engine, id, host.as_ref())?;
                        set_anchor_fallback(&self.engine, id, host.as_ref(), &root)?;
                    }
                }
                None => {
                    // Only an object a class body already published has an
                    // anchor to fall through to. A method call does not give a
                    // plain Rust receiver one.
                    if let Ok(id) = dispatch_key(receiver)
                        && let Some(anchor) = root.cached_anchor(id)
                    {
                        let id = anchor.raw_id();
                        sync_anchor_classes(&self.engine, id, receiver)?;
                        set_anchor_fallback(&self.engine, id, receiver, &root)?;
                    }
                }
            }
        }
        call_answer(&self.engine, answer, &root)
    }

    /// Constructs this engine object through the ABI with the caller's answer
    /// flag.
    fn create_new_with_needed(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
        result_needed: bool,
    ) -> Result<Variant, ObjectError> {
        self.live()?;
        if let Some(host) = &self.host {
            return host.create_new(name, argv, objthis);
        }
        let root = self.root()?;
        let receiver = receiver_id(&self.engine, &root, objthis)?;
        let mut keep = Vec::new();
        let args = arguments(&self.engine, argv, &root, &mut keep)?;
        self.enter()?;
        let answer = self.engine.create_new_answer(
            self.id(),
            &name.to_string(),
            &args,
            receiver,
            result_needed,
        );
        drop(keep);
        // The engine ran the construction and reported its own failure; its
        // message is the raise the script reads.
        match answer.map_err(|error| ObjectError::Engine(TjsString::from(error)))? {
            CallAnswer::Object(object) => Ok(object_value(CHandle::with_root(
                self.engine.clone(),
                object,
                root,
            )?)),
            CallAnswer::Null | CallAnswer::Scalar(_) => Err(ObjectError::CallNotServed),
        }
    }
}

impl Dispatch for CHandle {
    fn object_id(&self) -> Option<u64> {
        self.host.as_ref().and_then(|host| host.object_id())
    }

    fn is_native_dictionary(&self) -> bool {
        self.host
            .as_ref()
            .is_some_and(|host| host.is_native_dictionary())
    }

    fn owned_handle(&self) -> Option<Rc<dyn Dispatch>> {
        // The base call of a compiled script hands the receiver over as a
        // borrowed surface; the host needs an owned handle to install its
        // class-named constructor on it.
        let handle = Self {
            retained: Rc::clone(&self.retained),
            canonical: self.canonical,
            engine: Rc::clone(&self.engine),
            owned_root: self.owned_root.clone(),
            class_names: Rc::clone(&self.class_names),
            valid: Rc::clone(&self.valid),
            root: self.root.clone(),
            crossings: Rc::clone(&self.crossings),
            host: self.host.clone(),
            receiver: self.receiver.clone(),
            closure_unbound: self.closure_unbound,
            mirror: self.mirror,
            direct: self.direct,
            log: self.log.clone(),
        };
        Some(Rc::new(handle))
    }

    fn prop_get(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.enter()?;
        self.read_through(name, flags, objthis)
    }

    fn prop_set(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.live()?;
        if self.direct
            && let Some(host) = &self.host
        {
            return host.prop_set(name, flags, value, objthis);
        }
        if let Some(host) = &self.host {
            let root = self.root()?;
            let receiver = mirrored_receiver(&self.engine, value, Some(host))?;
            host.prop_set(name, flags, value, objthis)?;
            mirror_member(
                &self.engine,
                self.id(),
                name,
                value,
                &root,
                receiver.as_ref(),
            )?;
            let generation = host.mirror_generation().unwrap_or(0);
            self.engine
                .identities()
                .set_mirrored(self.identity(), generation);
            return Ok(());
        }
        self.enter()?;
        let root = self.root()?;
        let answer = self.store_member_on(self.id(), &root, name, flags, value);
        // An instance member of a native class is a member of the instance, and
        // the class object's own write cannot carry the receiver that member
        // needs. Only a member the class object holds can be one: a name it does
        // not hold is refused for every receiver, and it is the caller's to
        // create, not the receiver's. So the receiver is written only when the
        // class object refused a member it has.
        let absent = matches!(
            &answer,
            Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist)
        );
        if !absent
            && answer.is_err()
            && let Some(receiver) = objthis
        {
            let receiver_id = match receiver.engine_id() {
                Some(id) => Some(id),
                None => match dispatch_key(receiver) {
                    Ok(id) => root.cached_anchor(id).map(|anchor| anchor.raw_id()),
                    Err(error) => {
                        self.report(&error);
                        None
                    }
                },
            };
            if let Some(id) = receiver_id
                && id != self.id()
                && self.store_member_on(id, &root, name, flags, value).is_ok()
            {
                return Ok(());
            }
        }
        answer
    }

    /// Reads the value's default member, the member that has no name.
    ///
    /// An anchor's default member belongs to the Rust object it carries; the
    /// engine dictionary behind an anchor declares none of its own. Every other
    /// handle asks the engine object, which is where a native property's getter
    /// and an object's refusal live.
    fn prop_get_default(&self, objthis: Option<&dyn Dispatch>) -> Result<Variant, ObjectError> {
        self.live()?;
        if let Some(host) = &self.host {
            return host.prop_get_default(objthis);
        }
        let root = self.root()?;
        let receiver = receiver_id(&self.engine, &root, objthis)?;
        self.enter()?;
        let shape = self
            .engine
            .default_member_read_exact(self.id(), receiver)
            .map_err(|error| ObjectError::Engine(TjsString::from(error)))?;
        member_value(&self.engine, shape, &root)
    }

    /// Writes the value's default member; see [`Self::prop_get_default`].
    fn prop_set_default(
        &self,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.live()?;
        if let Some(host) = &self.host {
            return host.prop_set_default(value, objthis);
        }
        let root = self.root()?;
        let receiver = receiver_id(&self.engine, &root, objthis)?;
        let mut keep = Vec::new();
        let crossing = to_value(&self.engine, value, &root, &mut keep)?;
        self.enter()?;
        let answer = self
            .engine
            .set_default_member(self.id(), receiver, &crossing);
        drop(keep);
        answer.map_err(|error| ObjectError::Engine(TjsString::from(error)))
    }

    fn delete_member(
        &self,
        name: &TjsString,
        _flags: MemberFlags,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.live()?;
        if self.direct
            && let Some(host) = &self.host
        {
            return host.delete_member(name, _flags, _objthis);
        }
        if let Some(host) = &self.host {
            let answer = host.delete_member(name, _flags, _objthis);
            self.enter()?;
            match self.engine.delete_member(self.id(), &name.to_string()) {
                Ok(()) => {}
                Err(error) if crate::is_missing_member(&error) => {}
                Err(_) => return Err(ObjectError::CallNotServed),
            }
            let generation = host.mirror_generation().unwrap_or(0);
            self.engine
                .identities()
                .set_mirrored(self.identity(), generation);
            return answer;
        }
        self.enter()?;
        match self.engine.delete_member(self.id(), &name.to_string()) {
            Ok(()) => Ok(()),
            Err(error) if crate::is_missing_member(&error) => Err(ObjectError::MemberNotFound),
            Err(_) => Err(ObjectError::CallNotServed),
        }
    }

    fn enum_members(
        &self,
        flags: MemberFlags,
        callback: &mut dyn FnMut(&TjsString, u32, &Variant) -> bool,
    ) -> Result<(), ObjectError> {
        self.live()?;
        if let Some(host) = &self.host {
            return host.enum_members(flags, callback);
        }
        // The safe wrapper sorts and de-duplicates the names, so this walk is
        // not the object's own order, and the interface publishes no member
        // flags: the callback receives zero for every member.
        self.enter()?;
        let names = self
            .engine
            .enum_members(self.id())
            .map_err(|_| ObjectError::CallNotServed)?;
        let read_flags = if flags.contains(MemberFlags::IGNORE_PROPERTY) {
            MemberFlags::IGNORE_PROPERTY
        } else {
            MemberFlags::NONE
        };
        let values = !flags.contains(MemberFlags::ENUM_NO_VALUE);
        let root = self.root()?;
        for name in names {
            let name = TjsString::from(name);
            let value = if values {
                read_member(
                    &self.engine,
                    self.id(),
                    &name.to_string(),
                    read_flags,
                    &root,
                )?
            } else {
                Variant::Void
            };
            if !callback(&name, 0, &value) {
                return Ok(());
            }
        }
        Ok(())
    }

    fn is_instance_of(
        &self,
        class: &TjsString,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<bool, ObjectError> {
        if let Some(host) = &self.host {
            return host.is_instance_of(class, objthis);
        }
        self.enter()?;
        self.engine
            .is_instance_of(self.id(), &class.to_string())
            .map_err(|_| ObjectError::CallNotServed)
    }

    fn class_names(&self) -> Vec<TjsString> {
        match &self.host {
            Some(host) => host.class_names(),
            None => self.class_names.borrow().clone(),
        }
    }

    fn add_class_name(&self, name: &TjsString) -> Result<(), ObjectError> {
        self.live()?;
        if let Some(host) = &self.host {
            return host.add_class_name(name);
        }
        self.enter()?;
        self.engine
            .add_class_name(self.id(), &name.to_string())
            .map_err(|_| ObjectError::CallNotServed)?;
        self.class_names.borrow_mut().push(name.clone());
        Ok(())
    }

    fn text_type(&self) -> Option<TjsString> {
        match &self.host {
            Some(host) => host.text_type(),
            None => self
                .class_names()
                .first()
                .map(|class| TjsString::from(format!("instance of class {class}"))),
        }
    }

    fn set_object_type(&self, text: Option<TjsString>) -> Result<(), ObjectError> {
        self.live()?;
        if let Some(host) = &self.host {
            return host.set_object_type(text);
        }
        self.enter()?;
        let text = text.map(|text| text.to_string()).unwrap_or_default();
        self.engine
            .set_object_type(self.id(), &text)
            .map_err(|_| ObjectError::CallNotServed)
    }

    fn set_class_display(&self, name: &TjsString) -> Result<(), ObjectError> {
        self.live()?;
        if let Some(host) = &self.host {
            return host.set_class_display(name);
        }
        self.enter()?;
        self.engine
            .set_class_display(self.id(), &name.to_string())
            .map_err(|_| ObjectError::CallNotServed)
    }

    fn set_call_missing(&self) -> Result<(), ObjectError> {
        self.live()?;
        if let Some(host) = &self.host {
            return host.set_call_missing();
        }
        self.enter()?;
        self.engine
            .set_call_missing(self.id())
            .map_err(|_| ObjectError::CallNotServed)
    }

    fn engine_id(&self) -> Option<Tjs2ValueId> {
        // the id the engine acts on is the retention's own: a canonicalised id
        // names the value the retention was made from, and the engine refuses
        // it as a receiver ("invalid objthis retained value"), so identity and
        // the retained handle stay two different ids
        Some(self.id())
    }

    fn is_host_proxy(&self) -> bool {
        self.host.is_some()
    }

    /// The member a named call reaches: the Rust object's own member when this
    /// is its anchor, and otherwise the anchored Rust object the engine member
    /// names.
    fn rust_member(&self, name: &TjsString) -> Option<Variant> {
        if self.direct {
            return self.host.as_ref().and_then(|host| host.rust_member(name));
        }
        if let Some(host) = &self.host
            && let Some(member) = host.rust_member(name)
        {
            return Some(member);
        }
        self.anchored_member(name)
    }

    /// The member a named call reaches on the Rust object this handle stands
    /// in front of.
    ///
    /// The object's own member surface is the one that answers a named call for
    /// a class instance or a container, and a value whose call runs code is run
    /// by the machine that asked. An engine object's members stay the engine's
    /// to call.
    fn func_member(
        &self,
        name: &TjsString,
        objthis: Option<&dyn Dispatch>,
    ) -> Option<Result<Variant, ObjectError>> {
        self.host
            .as_ref()
            .and_then(|host| host.func_member(name, objthis))
    }

    fn is_valid(&self) -> bool {
        if let Some(host) = &self.host {
            return host.is_valid() && self.valid.get();
        }
        let Ok(valid) = self.engine.is_valid(self.id()) else {
            // The question could not be asked; the last answer the interface
            // gave is the one the handle keeps.
            return self.valid.get();
        };
        self.valid.set(valid);
        valid
    }

    fn invalidate(&self) -> bool {
        if !self.valid.get() {
            return false;
        }
        // The handle is unusable after the attempt either way: an
        // invalidation whose `finalize` raised leaves nothing this adapter
        // can call.
        self.valid.set(false);
        if self.direct
            && let Some(host) = &self.host
        {
            return host.invalidate();
        }
        let host_changed = self.host.as_ref().is_some_and(|host| host.invalidate());
        // this entry answers whether the object changed, not a member failure;
        // a projection the engine refused is reported and left for the next
        // flush to offer again
        if let Err(error) = self.enter() {
            self.report(&error);
        }
        let engine_changed = self.engine.invalidate_retained(self.id()).is_ok();
        host_changed || engine_changed
    }

    fn context(&self) -> Option<&crate::vm::runtime::exec::ContextObject> {
        self.host.as_ref().and_then(|host| host.context())
    }

    fn closure_receiver(&self) -> Option<Rc<dyn Dispatch>> {
        self.receiver.clone()
    }

    fn closure_unbound(&self) -> bool {
        self.closure_unbound
    }

    fn func_call(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.func_call_with_needed(name, argv, objthis, true)
    }

    fn func_call_with_caller(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
        caller: &mut dyn CallerFrame,
    ) -> Option<Result<Variant, ObjectError>> {
        if let Err(error) = self.live() {
            return Some(Err(error));
        }
        // A host reaches its caller-dependent entries here: a base call in a
        // subclass body must reach the host's frame-aware call, not the plain
        // one, or the receiver it is initializing is lost.
        if let Some(host) = &self.host {
            return host.func_call_with_caller(name, argv, objthis, caller);
        }
        Some(self.func_call_with_needed(name, argv, objthis, caller.result_needed()))
    }

    fn create_new(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.create_new_with_needed(name, argv, objthis, true)
    }

    fn create_new_with_caller(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
        caller: &mut dyn CallerFrame,
    ) -> Result<Variant, ObjectError> {
        self.create_new_with_needed(name, argv, objthis, caller.result_needed())
    }

    fn operation(
        &self,
        op: &TjsString,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<bool, ObjectError> {
        if let Some(host) = &self.host {
            return host.operation(op, value, objthis);
        }
        // The interface has no operator entry: not served, so the executor
        // applies the read-modify-write, which is the engine's own base rule.
        Ok(false)
    }

    fn prop_get_by_num(
        &self,
        index: i64,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        if let Some(host) = &self.host {
            return host.prop_get_by_num(index, flags, objthis);
        }
        let name = TjsString::from(&Number::Integer(index));
        self.prop_get(&name, flags, objthis)
    }

    fn prop_set_by_num(
        &self,
        index: i64,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        if let Some(host) = &self.host {
            return host.prop_set_by_num(index, flags, value, objthis);
        }
        let name = TjsString::from(&Number::Integer(index));
        self.prop_set(&name, flags, value, objthis)
    }
}

#[cfg(test)]
mod mirror_receiver_tests {
    use std::rc::Rc;

    use super::*;
    use crate::vm::runtime::engine::{
        ScriptOptions, eval_with_members_options, run_with_members_options,
    };
    use crate::vm::runtime::object::{CustomObject, Dispatch};
    use crate::vm::runtime::test_support::vm_lock;

    /// A function value compiled in `globals`.
    fn function(engine: &Rc<Tjs2Engine>, globals: &SharedGlobals, body: &str) -> Variant {
        eval_with_members_options(
            Rc::clone(engine),
            body,
            "mirror-test",
            Rc::clone(globals),
            ScriptOptions {
                result_needed: true,
                ..ScriptOptions::default()
            },
        )
        .expect("the function compiles")
    }

    /// An object with a zeroed `hits` member.
    fn object_with_hits() -> Rc<dyn Dispatch> {
        let object: Rc<dyn Dispatch> = Rc::new(CustomObject::new(Vec::new()));
        object
            .prop_set(
                &TjsString::from("hits"),
                MemberFlags::ENSURE,
                &Variant::Integer(0),
                None,
            )
            .expect("hits");
        object
    }

    fn set_member(object: &Rc<dyn Dispatch>, name: &str, value: &Variant) {
        object
            .prop_set(&TjsString::from(name), MemberFlags::ENSURE, value, None)
            .expect("member");
    }

    fn hits(object: &Rc<dyn Dispatch>) -> i64 {
        match object
            .prop_get(&TjsString::from("hits"), MemberFlags::NONE, None)
            .expect("hits")
        {
            Variant::Integer(hits) => hits,
            other => panic!("hits is not an integer: {other:?}"),
        }
    }

    /// The callable the engine anchor holds under `name`.
    fn mirrored_member(engine: &Tjs2Engine, anchor: Tjs2ValueId, name: &str) -> DetachedValue {
        match engine.member_read_exact(anchor, name, 0).expect("read") {
            MemberShape::Object(mirrored) | MemberShape::BoundObject(mirrored, _) => mirrored,
            _ => panic!("the anchor did not hold {name}"),
        }
    }

    /// A callable member mirrored onto an engine anchor runs with the object
    /// that holds it as its receiver.
    ///
    /// The engine reaches a Rust object through the anchor its members were
    /// mirrored onto, so a member that is code must be published bound to that
    /// object. An unbound mirror runs `this`-relative code with no `this`, and
    /// the call is the one the native side made:
    /// `reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:659-707` lays the
    /// receiver into the frame before the member's code runs.
    #[test]
    fn a_mirrored_callable_keeps_the_object_as_its_receiver() {
        let _lock = vm_lock();
        let engine = Rc::new(Tjs2Engine::new().expect("engine"));
        let globals = global_members();
        let object = object_with_hits();
        set_member(
            &object,
            "tick",
            &function(
                &engine,
                &globals,
                "function() { this.hits = this.hits + 1; }",
            ),
        );
        let anchor = retain_host_object(&engine, &object, &globals).expect("anchor");
        let mirrored = mirrored_member(&engine, anchor.raw_id(), "tick");
        engine
            .call_detached(&mirrored, &[])
            .expect("the mirrored call");
        assert_eq!(hits(&object), 1, "the member ran on its object");
    }

    /// A callable written through a handle is mirrored by the same rule as one
    /// written by the anchor's own mirror walk.
    ///
    /// A native member write reaches the anchor through `CHandle::prop_set`,
    /// and the member it publishes is code that later reaches the same engine
    /// dictionary.
    #[test]
    fn a_callable_written_through_the_anchor_keeps_the_object_as_its_receiver() {
        let _lock = vm_lock();
        let engine = Rc::new(Tjs2Engine::new().expect("engine"));
        let globals = global_members();
        let object = object_with_hits();
        let anchor = retain_host_object(&engine, &object, &globals).expect("anchor");
        let handle = CHandle::with_root(
            Rc::clone(&engine),
            engine
                .duplicate_retained(anchor.raw_id())
                .expect("retain the anchor"),
            Rc::clone(&globals),
        )
        .expect("handle");
        handle
            .prop_set(
                &TjsString::from("poke"),
                MemberFlags::ENSURE,
                &function(
                    &engine,
                    &globals,
                    "function() { this.hits = this.hits + 2; }",
                ),
                None,
            )
            .expect("write");
        let mirrored = mirrored_member(&engine, anchor.raw_id(), "poke");
        engine
            .call_detached(&mirrored, &[])
            .expect("the mirrored call");
        assert_eq!(hits(&object), 2, "the written member ran on its object");
    }

    /// A published callable's receiver is keyed by the retention itself, so a
    /// duplicate host handle over the same engine function reaches it.
    ///
    /// reference/krkr2/cpp/core/tjs2/tjsVariant.h:179-199
    #[test]
    fn a_published_callable_receiver_survives_a_duplicate_handle() {
        let _lock = vm_lock();
        let engine = Rc::new(Tjs2Engine::new().expect("engine"));
        let globals = global_members();
        let Variant::Object(closure) = function(
            &engine,
            &globals,
            "function() { this.hits = this.hits + 1; }",
        ) else {
            panic!("the expression did not answer a function");
        };
        let callable = closure.object().cloned().expect("the function object");
        let holder = object_with_hits();
        let published =
            function_object(&engine, &callable, Some(&holder), &globals).expect("published");
        let duplicate = engine
            .duplicate_retained(published.raw_id())
            .expect("duplicate");
        let handle =
            CHandle::with_root(Rc::clone(&engine), duplicate, Rc::clone(&globals)).expect("handle");
        let resolved = handle
            .closure_receiver()
            .expect("the receiver cache reaches a duplicate handle");
        assert!(
            Rc::ptr_eq(&resolved, &holder),
            "the duplicate handle keeps the published receiver"
        );
    }

    // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1276-1311
    #[test]
    fn an_exact_read_reports_an_absent_member_as_a_shape() {
        let _lock = vm_lock();
        let engine = Rc::new(Tjs2Engine::new().expect("engine"));
        let object = engine.new_dictionary().expect("dictionary");
        let shape = engine
            .member_read_exact(
                object.raw_id(),
                "missing",
                crate::TJS_IGNOREPROP | crate::TJS_MEMBERMUSTEXIST,
            )
            .expect("exact read");
        assert!(matches!(shape, MemberShape::Absent));
    }

    // reference/krkr2/cpp/core/tjs2/tjsVariant.h:179-199
    // reference/krkr2/cpp/core/tjs2/tjsVariant.h:222-227
    #[test]
    fn a_published_method_read_from_a_container_keeps_its_receiver() {
        let _lock = vm_lock();
        let engine = Rc::new(Tjs2Engine::new().expect("engine"));
        let globals = global_members();
        let answer = run_with_members_options(
            Rc::clone(&engine),
            "class Runner { \
             function run() { report(); } \
             function report() { global.hits = global.hits + 1; } \
             } \
             global.hits = 0; \
             var runner = new Runner(); \
             var callbacks = []; \
             callbacks.add(runner.run); \
             callbacks[0](); \
             return global.hits;",
            "published-method-test",
            globals,
            ScriptOptions {
                result_needed: true,
                ..ScriptOptions::default()
            },
        )
        .expect("the callback runs");
        assert!(matches!(answer, Variant::Integer(1)), "{answer:?}");
    }

    /// A name the object gained after it was published is on the anchor the
    /// next crossing reuses.
    ///
    /// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1276-1311
    #[test]
    fn a_member_defined_after_publication_is_mirrored_on_the_next_crossing() {
        let _lock = vm_lock();
        let engine = Rc::new(Tjs2Engine::new().expect("engine"));
        let globals = global_members();
        let object = object_with_hits();
        let anchor = retain_host_object(&engine, &object, &globals).expect("anchor");
        set_member(&object, "late", &Variant::Integer(7));
        set_member(&object, "hits", &Variant::Integer(3));
        retain_host_object(&engine, &object, &globals).expect("re-publish");
        // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1276-1311
        let late = engine
            .member_read_exact(
                anchor.raw_id(),
                "late",
                crate::TJS_IGNOREPROP | crate::TJS_MEMBERMUSTEXIST,
            )
            .expect("the name the object gained is on its anchor");
        assert!(
            matches!(late, MemberShape::Scalar(TjsValue::Integer(7))),
            "the late member did not answer its new value"
        );
        // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1276-1311
        let hits = engine
            .member_read_exact(
                anchor.raw_id(),
                "hits",
                crate::TJS_IGNOREPROP | crate::TJS_MEMBERMUSTEXIST,
            )
            .expect("the value the object changed is on its anchor");
        assert!(
            matches!(hits, MemberShape::Scalar(TjsValue::Integer(3))),
            "the changed member did not answer its new value"
        );
    }

    /// A borrowed reference names the object the `Rc` holds, and another
    /// object answers another id.
    #[test]
    fn object_identity_does_not_depend_on_how_the_object_is_held() {
        let first = object_with_hits();
        let second = object_with_hits();
        let held = first.object_id().expect("the first object's id");
        let borrowed = first.as_ref().object_id().expect("the borrowed id");
        let other = second.object_id().expect("the second object's id");
        assert_eq!(held, borrowed);
        assert_ne!(held, other);
    }

    /// A callable that already carries a receiver keeps it when mirrored.
    ///
    /// A script stores `other.method` on this object, so the member's value is
    /// bound to `other`; mirroring must not rebind it to the holder.
    #[test]
    fn a_mirrored_callable_keeps_its_own_receiver() {
        let _lock = vm_lock();
        let engine = Rc::new(Tjs2Engine::new().expect("engine"));
        let globals = global_members();
        let owner = object_with_hits();
        let holder = object_with_hits();
        let Variant::Object(function) = function(
            &engine,
            &globals,
            "function() { this.hits = this.hits + 1; }",
        ) else {
            panic!("the expression did not answer a function");
        };
        set_member(
            &holder,
            "tick",
            &Variant::Object(function.rebind(Some(Rc::clone(&owner)))),
        );
        let anchor = retain_host_object(&engine, &holder, &globals).expect("anchor");
        let mirrored = mirrored_member(&engine, anchor.raw_id(), "tick");
        engine
            .call_detached(&mirrored, &[])
            .expect("the mirrored call");
        assert_eq!(hits(&owner), 1, "the value's own receiver ran the member");
        assert_eq!(hits(&holder), 0, "the holder did not take the call");
    }
}
