//! Registration for native classes owned by the Rust runtime.
//!
//! A class is a name, a table of Rust members and, when it makes objects, a
//! Rust payload for each of them. The table owns the member implementations,
//! and the class object owns the mutable set of members a script sees: its
//! initial members come from the table, and the class object's writes and
//! deletes change that own set. An instance copies the class object's current
//! non-static members when it is made, binding callable members to itself, so
//! the class object and its instances share the table without sharing their
//! own members. The class object itself is built by the one dispatch in
//! [`super::registry`], so a registered class and a builtin class answer a
//! script through the same rules.
//!
//! An instance is a Rust object with its payload in a cell. The class keeps a
//! weak index from an instance's identity to that object, which is how a class
//! member finds the receiver it was called on without entering the engine. Two
//! lookups are deliberately separate: [`NativeClass::instance_for_lookup`]
//! resolves an instance by identity after it was finalized, because an argument
//! can still be tested for that identity, while
//! [`NativeClass::instance_for_dispatch`] refuses one that was finalized. A
//! member call uses the second, so invalidation changes when a call raises.

use std::any::Any;
use std::cell::{Cell, OnceCell, RefCell};
use std::rc::{Rc, Weak};

use super::registry::{class_named_member, method, named_native_value, native_identity};
use crate::vm::runtime::hash::HashTable;

/// Reads a property from a payload.
pub type PropertyGetter = Rc<dyn Fn(&dyn Any) -> Result<Variant, ObjectError>>;

/// Writes a property on a payload and answers the written value.
pub type PropertySetter = Rc<dyn Fn(&mut dyn Any, &Variant) -> Result<Variant, ObjectError>>;

/// Reads a property from a payload with the receiver it was reached on.
pub type ReceiverPropertyGetter =
    Rc<dyn Fn(&dyn Any, Option<&dyn Dispatch>) -> Result<Variant, ObjectError>>;

/// Writes a property on a payload with the receiver it was reached on.
pub type ReceiverPropertySetter =
    Rc<dyn Fn(&mut dyn Any, &Variant, Option<&dyn Dispatch>) -> Result<Variant, ObjectError>>;

/// Reads an instance property that sees only its receiver.
pub type ObjThisPropertyGetter = dyn Fn(Option<&dyn Dispatch>) -> Result<Variant, ObjectError>;

/// Writes an instance property that sees only its receiver.
pub type ObjThisPropertySetter =
    dyn Fn(&Variant, Option<&dyn Dispatch>) -> Result<Variant, ObjectError>;

/// Runs when a payload is dropped.
pub type DropHook<P> = Rc<dyn Fn(&mut P)>;

type InvalidateHook<P> = Rc<dyn Fn(&RefCell<P>)>;

/// A script delivery recorded while a payload borrow is live.
pub type DeferredCall = Box<dyn FnOnce() -> Result<Variant, ObjectError>>;

use crate::vm::runtime::member::MemberMap;
use crate::vm::runtime::object::{
    CustomObject, Dispatch, MemberFlags, MirrorChanges, NamedConstructor, ObjectError,
    PropertyCall, invalid_object_context, next_object_id, read_only_property,
};
use crate::vm::runtime::string::TjsString;
use crate::vm::runtime::variant::{Closure, Variant};

/// The implementation behind one entry of a class's Rust member table.
#[derive(Clone)]
pub enum MemberFn {
    /// A value the class publishes without running code, such as a constant.
    Value(Rc<ValueFn>),
    /// A class-level property with its own getter and optional setter.
    ///
    /// The class object reads through the getter and writes through the
    /// setter; a write that has no setter is refused.
    ClassProperty {
        /// The read of the property.
        get: Rc<ClassPropertyGetter>,
        /// The write of the property, when it is writable.
        set: Option<Rc<ClassPropertySetter>>,
    },
    /// A class-only member a call reaches on the class object.
    Static(Rc<StaticFn>),
    /// A member whose receiver is its own state, callable on the class and on
    /// an instance without a payload cell.
    Receiver(Rc<StaticFn>),
    /// A member that needs the payload of an instance of this class.
    Instance(Rc<InstanceFn>),
    /// An instance member whose class object publishes a refusing callable.
    Refused(Rc<InstanceFn>),
    /// A member whose class and instance calls have the same name but rules.
    Both(Rc<StaticFn>, Rc<InstanceFn>),
    /// An instance member whose class object refuses the call.
    ///
    /// Its instance is a Rust object outside this module, so the call receives
    /// the object rather than a borrowed payload cell.
    ObjectInstance(Rc<ObjectFn>),
    /// A member whose class object publishes no value but can still be called.
    HiddenInstance(Rc<StaticFn>),
    /// An instance value member backed by the instance's Rust payload.
    InstanceProperty {
        /// The getter, run with the instance's payload.
        get: PropertyGetter,
        /// The setter, when the member is writable.
        set: Option<PropertySetter>,
        /// The write a class object answers when it has no instance.
        write: fn() -> ObjectError,
    },
    /// An instance value member whose accessors see the receiver.
    ///
    /// A setter that can reach its own object can dispatch a script override
    /// on it instead of answering from its Rust state alone.
    InstancePropertyWithReceiver {
        /// The getter, run with the payload and the receiver.
        get: ReceiverPropertyGetter,
        /// The setter, when the member is writable.
        set: Option<ReceiverPropertySetter>,
        /// The write a class object answers when it has no instance.
        write: fn() -> ObjectError,
    },
    /// An instance property whose accessors see only their receiver.
    ReceiverProperty {
        /// The read of the property.
        get: Rc<ObjThisPropertyGetter>,
        /// The write of the property, when it is writable.
        set: Option<Rc<ObjThisPropertySetter>>,
        /// The write a class object answers when it has no instance.
        write: fn() -> ObjectError,
    },
    /// A value member whose instance is a Rust object outside this module.
    ObjectProperty {
        /// The write a class object answers when it has no instance.
        write: fn() -> ObjectError,
    },
    /// The empty finalizer, which an instance can call without a payload.
    Finalizer,
}

/// A class value the member table computes.
pub type ValueFn = dyn Fn(&NativeClass) -> Variant;
/// The read of a class-level property.
pub type ClassPropertyGetter = dyn Fn() -> Result<Variant, ObjectError>;
/// The write of a class-level property.
pub type ClassPropertySetter = dyn Fn(&Variant) -> Result<Variant, ObjectError>;
/// A call a class member makes without an instance payload.
pub type StaticFn =
    dyn Fn(&NativeClass, &[Variant], Option<&dyn Dispatch>) -> Result<Variant, ObjectError>;
/// A call made on the object that carries an instance's Rust state.
pub type ObjectFn =
    dyn Fn(&dyn Any, &[Variant], Option<&dyn Dispatch>) -> Result<Variant, ObjectError>;
/// The function that makes an instance of a class.
pub type ConstructorFn = dyn Fn(&Rc<NativeClass>, &[Variant]) -> Result<Variant, ObjectError>;
/// The construction a native base installs on a subclass receiver.
pub type BaseConstructorFn =
    dyn Fn(&Rc<NativeClass>, &Rc<dyn Dispatch>) -> Result<Option<Rc<dyn Dispatch>>, ObjectError>;
/// A call an instance member makes on its payload.
pub type InstanceFn =
    dyn Fn(&mut dyn Any, &[Variant], Option<&dyn Dispatch>) -> Result<Variant, ObjectError>;

/// A value the class publishes, such as a constant.
pub fn value(call: impl Fn(&NativeClass) -> Variant + 'static) -> MemberFn {
    MemberFn::Value(Rc::new(call))
}

/// A class-level property implemented in Rust.
pub fn class_property(
    get: impl Fn() -> Result<Variant, ObjectError> + 'static,
    set: Option<impl Fn(&Variant) -> Result<Variant, ObjectError> + 'static>,
) -> MemberFn {
    MemberFn::ClassProperty {
        get: Rc::new(get),
        set: set.map(|set| Rc::new(set) as Rc<ClassPropertySetter>),
    }
}

/// A static member implemented in Rust.
pub fn static_member(
    call: impl Fn(&NativeClass, &[Variant], Option<&dyn Dispatch>) -> Result<Variant, ObjectError>
    + 'static,
) -> MemberFn {
    MemberFn::Static(Rc::new(call))
}

/// A member callable on the class and on any receiver that carries its own
/// state, such as an array member.
pub(crate) fn receiver_member(
    call: impl Fn(&NativeClass, &[Variant], Option<&dyn Dispatch>) -> Result<Variant, ObjectError>
    + 'static,
) -> MemberFn {
    MemberFn::Receiver(Rc::new(call))
}

/// A member the class table owns whose class object publishes no value.
pub fn hidden_member(
    call: impl Fn(&NativeClass, &[Variant], Option<&dyn Dispatch>) -> Result<Variant, ObjectError>
    + 'static,
) -> MemberFn {
    MemberFn::HiddenInstance(Rc::new(call))
}

/// A member whose class and instance calls are both implemented in Rust.
pub(crate) fn both<P: 'static>(
    class_call: impl Fn(&NativeClass, &[Variant], Option<&dyn Dispatch>) -> Result<Variant, ObjectError>
    + 'static,
    instance_call: impl Fn(&mut P, &[Variant], Option<&dyn Dispatch>) -> Result<Variant, ObjectError>
    + 'static,
) -> MemberFn {
    MemberFn::Both(
        Rc::new(class_call),
        Rc::new(move |payload, arguments, objthis| {
            let payload = payload
                .downcast_mut::<P>()
                .expect("the instance holds the payload its table declares");
            instance_call(payload, arguments, objthis)
        }),
    )
}

/// An instance member whose class object refuses the call.
pub fn refused_instance<P: 'static>(
    call: impl Fn(&mut P, &[Variant], Option<&dyn Dispatch>) -> Result<Variant, ObjectError> + 'static,
) -> MemberFn {
    let member = instance(call);
    match member {
        MemberFn::Instance(call) => MemberFn::Refused(call),
        other => other,
    }
}

/// An instance member implemented on the object that carries the state.
pub(crate) fn object_member<T: 'static>(
    call: impl Fn(&T, &[Variant], Option<&dyn Dispatch>) -> Result<Variant, ObjectError> + 'static,
) -> MemberFn {
    MemberFn::ObjectInstance(Rc::new(move |object, arguments, objthis| {
        let object = object
            .downcast_ref::<T>()
            .expect("the instance is the object its table declares");
        call(object, arguments, objthis)
    }))
}

/// An instance value member backed by the Rust payload.
pub fn property<P: 'static>(
    get: impl Fn(&P) -> Result<Variant, ObjectError> + 'static,
    set: Option<impl Fn(&mut P, &Variant) -> Result<Variant, ObjectError> + 'static>,
    write: fn() -> ObjectError,
) -> MemberFn {
    let setter = set.map(|set| {
        Rc::new(move |payload: &mut dyn Any, value: &Variant| {
            let payload = payload
                .downcast_mut::<P>()
                .expect("the instance holds the payload its table declares");
            set(payload, value)
        }) as Rc<dyn Fn(&mut dyn Any, &Variant) -> Result<Variant, ObjectError>>
    });
    MemberFn::InstanceProperty {
        get: Rc::new(move |payload| {
            let payload = payload
                .downcast_ref::<P>()
                .expect("the instance holds the payload its table declares");
            get(payload)
        }),
        set: setter,
        write,
    }
}

/// An instance value member whose accessors see the receiver.
pub fn property_with_receiver<P: 'static>(
    get: impl Fn(&P, Option<&dyn Dispatch>) -> Result<Variant, ObjectError> + 'static,
    set: Option<
        impl Fn(&mut P, &Variant, Option<&dyn Dispatch>) -> Result<Variant, ObjectError> + 'static,
    >,
    write: fn() -> ObjectError,
) -> MemberFn {
    let setter = set.map(|set| {
        Rc::new(
            move |payload: &mut dyn Any, value: &Variant, receiver: Option<&dyn Dispatch>| {
                let payload = payload
                    .downcast_mut::<P>()
                    .expect("the instance holds the payload its table declares");
                set(payload, value, receiver)
            },
        ) as ReceiverPropertySetter
    });
    MemberFn::InstancePropertyWithReceiver {
        get: Rc::new(move |payload, receiver| {
            let payload = payload
                .downcast_ref::<P>()
                .expect("the instance holds the payload its table declares");
            get(payload, receiver)
        }),
        set: setter,
        write,
    }
}

/// An instance value member whose accessors see only their receiver.
pub(crate) fn receiver_property(
    get: impl Fn(Option<&dyn Dispatch>) -> Result<Variant, ObjectError> + 'static,
    set: Option<impl Fn(&Variant, Option<&dyn Dispatch>) -> Result<Variant, ObjectError> + 'static>,
    write: fn() -> ObjectError,
) -> MemberFn {
    MemberFn::ReceiverProperty {
        get: Rc::new(get),
        set: set.map(|set| Rc::new(set) as Rc<ObjThisPropertySetter>),
        write,
    }
}

/// An instance value member whose class object has no instance.
pub fn object_property(write: fn() -> ObjectError) -> MemberFn {
    MemberFn::ObjectProperty { write }
}

/// An instance member implemented on its Rust payload.
pub fn instance<P: 'static>(
    call: impl Fn(&mut P, &[Variant], Option<&dyn Dispatch>) -> Result<Variant, ObjectError> + 'static,
) -> MemberFn {
    MemberFn::Instance(Rc::new(move |payload, arguments, objthis| {
        let payload = payload
            .downcast_mut::<P>()
            .expect("the instance holds the payload its table declares");
        call(payload, arguments, objthis)
    }))
}

/// The empty finalizer every instance carries.
pub fn finalizer() -> MemberFn {
    MemberFn::Finalizer
}

/// The object a registered class makes, as seen by its class.
pub trait NativeObject: 'static {
    /// The dispatch value the instance is.
    fn dispatch(&self) -> &dyn Dispatch;

    /// The payload cell the class's member functions work on.
    fn payload(&self) -> &dyn Any;

    /// The object itself, for a class whose instance owns its Rust state.
    fn any(&self) -> &dyn Any;

    /// Calls a member of the class table on this instance.
    ///
    /// # Errors
    ///
    /// The instance was finalized, or the member's own function refused the
    /// arguments.
    fn call_member(
        &self,
        member: usize,
        arguments: &[Variant],
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError>;
}

/// The owned members of a native class, shared by its class object and the
/// instances it makes.
struct OwnMembers {
    /// The identity the class object carries in its runtime.
    id: u64,
    /// The class's own members, in insertion order.
    entries: MemberMap<OwnEntry>,
    /// The generation of the member surface.
    generation: u64,
    /// Whether the class object is usable.
    valid: bool,
}

impl OwnMembers {
    /// An empty member store with a fresh runtime identity.
    fn new() -> Self {
        Self {
            id: crate::vm::runtime::object::next_object_id(),
            entries: MemberMap::new(),
            generation: 0,
            valid: true,
        }
    }
}

/// One member the class object owns.
#[derive(Clone)]
struct OwnEntry {
    /// What the member holds.
    kind: OwnKind,
    /// The carried member flags, in the bits they are reported in.
    flags: u32,
    /// The generation at which this member last changed.
    changed: u64,
}

/// What one class-owned member holds.
#[derive(Clone)]
enum OwnKind {
    /// A plain value or callable, with the table entry it came from when it is
    /// still the original native member.
    Plain {
        value: Variant,
        origin: Option<usize>,
    },
    /// A class property with no instance receiver.
    ClassProperty {
        get: Rc<ClassPropertyGetter>,
        set: Option<Rc<ClassPropertySetter>>,
        member: &'static str,
    },
    /// An instance property backed by the instance's Rust payload.
    InstanceProperty { write: fn() -> ObjectError },
    /// An instance property whose instance is a Rust object outside this module.
    ObjectProperty { write: fn() -> ObjectError },
}

/// The origin of the class-name constructor member a class starts with.
const CLASS_NAME_ORIGIN: usize = usize::MAX;

/// The member flags a class own member carries, in the bits it reports.
const OWN_CARRIED_FLAGS: u32 = MemberFlags::HIDDEN.bits() | MemberFlags::STATIC.bits();

/// One implementation a class publishes.
struct MemberEntry {
    /// The name the member is published under.
    name: &'static str,
    /// The implementation the entry owns.
    function: MemberFn,
    /// The callable's type text, filled when a callable is first handed out.
    identity: OnceCell<TjsString>,
}

/// The names and implementations a class publishes.
struct MemberTable {
    /// One entry for each name the class publishes.
    entries: Vec<MemberEntry>,
    /// The names the class publishes, with the index of the implementation.
    names: MemberMap<usize>,
}

/// An instance filed under a receiver's identity.
///
/// A base constructor files the instance it made under the subclass receiver
/// it attaches to, which is a different object from the instance.
struct IndexedInstance {
    /// The instance, held weakly.
    instance: Weak<dyn NativeObject>,
    /// Whether the key is another object's identity.
    for_receiver: bool,
}

/// A class published by name with a Rust member table.
pub struct NativeClass {
    /// The global name the class is published under.
    name: &'static str,
    /// The one table every reader of the class consults.
    members: RefCell<MemberTable>,
    /// State the class's member functions share, owned by the class.
    state: Rc<dyn Any>,
    /// The function that makes an instance, when the class makes them.
    construct: Option<Rc<ConstructorFn>>,
    /// The function that makes an instance with its default state, used when
    /// the class-name constructor member has been overwritten or removed.
    default_construct: RefCell<Option<Rc<ConstructorFn>>>,
    /// The instances made by this class, held weakly by identity.
    instances: RefCell<HashTable<u64, IndexedInstance>>,
    /// The construction a native base performs on a subclass receiver.
    base_construct: RefCell<Option<Rc<BaseConstructorFn>>>,
    /// The class object's own mutable members.
    own: RefCell<OwnMembers>,
    /// The member names added after the class table was built.
    added: RefCell<MemberMap<usize>>,
    /// The handle that holds this class, for callables built after construction.
    self_ref: Weak<Self>,
}

impl NativeClass {
    /// Builds a class from its name, state, member table and constructor.
    pub fn new(
        name: &'static str,
        state: Rc<dyn Any>,
        members: Vec<(&'static str, MemberFn)>,
        construct: Option<Rc<ConstructorFn>>,
    ) -> Rc<Self> {
        let mut names = MemberMap::new();
        for (index, (member, _)) in members.iter().enumerate() {
            names.insert(TjsString::from(*member), index);
        }
        let entries = members
            .into_iter()
            .map(|(name, function)| MemberEntry {
                name,
                function,
                identity: OnceCell::new(),
            })
            .collect();
        let class = Rc::new_cyclic(|self_ref| Self {
            name,
            members: RefCell::new(MemberTable { entries, names }),
            state,
            construct,
            default_construct: RefCell::new(None),
            instances: RefCell::new(HashTable::new()),
            base_construct: RefCell::new(None),
            own: RefCell::new(OwnMembers::new()),
            added: RefCell::new(MemberMap::new()),
            self_ref: self_ref.clone(),
        });
        class.initialize_own_members();
        class
    }

    /// Gives the class the construction that makes an instance with its
    /// default state, without running a constructor member.
    pub fn set_default_constructor(
        &self,
        construct: impl Fn(&Rc<NativeClass>, &[Variant]) -> Result<Variant, ObjectError> + 'static,
    ) {
        self.default_construct.replace(Some(Rc::new(construct)));
    }

    /// Gives the class a Rust construction for a subclass receiver.
    pub fn set_base_constructor(
        &self,
        construct: impl Fn(
            &Rc<NativeClass>,
            &Rc<dyn Dispatch>,
        ) -> Result<Option<Rc<dyn Dispatch>>, ObjectError>
        + 'static,
    ) {
        self.base_construct.replace(Some(Rc::new(construct)));
    }

    /// Indexes an instance under another object's identity.
    ///
    /// A subclass receiver finds its native base through its own identity, so
    /// the base constructor files the instance it made under that key.
    pub fn index_for(&self, receiver: &dyn Dispatch, instance: &Rc<dyn NativeObject>) {
        if let Some(key) = receiver.object_id() {
            self.instances.borrow_mut().insert(
                key,
                IndexedInstance {
                    instance: Rc::downgrade(instance),
                    for_receiver: true,
                },
            );
        }
    }

    /// Installs the class-named constructor on a subclass receiver.
    ///
    /// The constructor runs the member under the class's own name on the
    /// instance already indexed for the receiver. It is installed, not run:
    /// a subclass that does not call its base does not construct it.
    ///
    /// # Errors
    ///
    /// The receiver refuses to hold the constructor member.
    pub fn install_named_constructor(
        self: &Rc<Self>,
        receiver: &Rc<dyn Dispatch>,
        construct: impl Fn(&[Variant], &Rc<dyn NativeObject>) -> Result<Variant, ObjectError> + 'static,
    ) -> Result<(), ObjectError> {
        let construct: NamedConstructor = Rc::new(construct);
        if !self.class_name_is_default() {
            receiver.set_named_constructor(construct)?;
            return Ok(());
        }
        let class = Rc::clone(self);
        let weak = Rc::downgrade(receiver);
        class_named_member(self.name, receiver, move |arguments, objthis| {
            let receiver = weak.upgrade().ok_or(ObjectError::InvalidObject)?;
            let key = objthis.unwrap_or(receiver.as_ref());
            let instance = class.instance_for_dispatch(Some(key))?;
            construct(arguments, &instance)
        })
    }

    /// The handle that holds this class.
    fn rc(&self) -> Rc<Self> {
        self.self_ref
            .upgrade()
            .expect("a native class is held while it answers")
    }

    /// Builds the class object's own members from the member table.
    fn initialize_own_members(self: &Rc<Self>) {
        let snapshot: Vec<(usize, &'static str, MemberFn)> = {
            let table = self.members.borrow();
            table
                .entries
                .iter()
                .enumerate()
                .map(|(index, entry)| (index, entry.name, entry.function.clone()))
                .collect()
        };
        let mut own = self.own.borrow_mut();
        for (index, name, function) in snapshot {
            if name == self.name {
                continue;
            }
            let (kind, flags) = self.build_own_entry(index, name, &function);
            own.entries.insert(
                TjsString::from(name),
                OwnEntry {
                    kind,
                    flags,
                    changed: 0,
                },
            );
        }
        let identity = native_identity(self.name, self.name);
        let weak = Rc::downgrade(self);
        let class_name = TjsString::from(self.name);
        let placeholder_id = Rc::new(std::cell::Cell::new(0u64));
        let placeholder_cell = Rc::clone(&placeholder_id);
        let value = method(identity, move |arguments, objthis| {
            let Some(class) = weak.upgrade() else {
                return Err(ObjectError::CallNotServed);
            };
            let Some(receiver) = objthis.and_then(Dispatch::owned_handle) else {
                return Err(invalid_object_context());
            };
            class.initialize_base(&receiver)?;
            if let Some(construct) = receiver.named_constructor() {
                let instance = class.instance_for_dispatch(Some(receiver.as_ref()))?;
                return construct(arguments, &instance);
            }
            match receiver.prop_get(
                &class_name,
                MemberFlags::MUST_EXIST | MemberFlags::IGNORE_PROPERTY,
                Some(receiver.as_ref()),
            ) {
                Ok(Variant::Object(closure)) => {
                    let same = closure
                        .object()
                        .and_then(|object| object.object_id())
                        .is_some_and(|id| id == placeholder_cell.get());
                    if same {
                        return Ok(Variant::Void);
                    }
                    receiver.func_call(&class_name, Some(arguments), Some(receiver.as_ref()))
                }
                Ok(_) => Ok(Variant::Void),
                Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist) => {
                    Ok(Variant::Void)
                }
                Err(error) => Err(error),
            }
        });
        if let Variant::Object(closure) = &value
            && let Some(id) = closure.object().and_then(|object| object.object_id())
        {
            placeholder_id.set(id);
        }
        own.entries.insert(
            TjsString::from(self.name),
            OwnEntry {
                kind: OwnKind::Plain {
                    value,
                    origin: Some(CLASS_NAME_ORIGIN),
                },
                flags: 0,
                changed: 0,
            },
        );
    }

    /// Builds one own member from a table entry.
    fn build_own_entry(
        self: &Rc<Self>,
        index: usize,
        name: &'static str,
        function: &MemberFn,
    ) -> (OwnKind, u32) {
        match function {
            MemberFn::Value(value) => (
                OwnKind::Plain {
                    value: value(self),
                    origin: None,
                },
                0,
            ),
            MemberFn::ClassProperty { get, set } => (
                OwnKind::ClassProperty {
                    get: Rc::clone(get),
                    set: set.clone(),
                    member: name,
                },
                MemberFlags::STATIC.bits(),
            ),
            MemberFn::Static(_) => (
                OwnKind::Plain {
                    value: self.callable_for(index),
                    origin: Some(index),
                },
                MemberFlags::STATIC.bits(),
            ),
            MemberFn::Instance(_)
            | MemberFn::Refused(_)
            | MemberFn::Both(_, _)
            | MemberFn::ObjectInstance(_)
            | MemberFn::Receiver(_)
            | MemberFn::Finalizer => (
                OwnKind::Plain {
                    value: self.callable_for(index),
                    origin: Some(index),
                },
                0,
            ),
            MemberFn::HiddenInstance(_) => (
                OwnKind::Plain {
                    value: self.callable_for(index),
                    origin: Some(index),
                },
                0,
            ),
            MemberFn::InstanceProperty { write, .. }
            | MemberFn::InstancePropertyWithReceiver { write, .. }
            | MemberFn::ReceiverProperty { write, .. } => {
                (OwnKind::InstanceProperty { write: *write }, 0)
            }
            MemberFn::ObjectProperty { write } => (OwnKind::ObjectProperty { write: *write }, 0),
        }
    }

    /// The callable a table member publishes.
    fn callable_for(self: &Rc<Self>, index: usize) -> Variant {
        let identity = self.identity(index);
        let class = Rc::clone(self);
        method(identity, move |arguments, objthis| {
            class.call_stored_member(index, arguments, objthis)
        })
    }

    /// The callable one instance carries for a table member, reaching the
    /// instance through a weak handle when the call names no receiver of its
    /// own.
    fn instance_callable(&self, index: usize, receiver: Weak<dyn Dispatch>) -> Variant {
        let identity = self.identity(index);
        let class = self.rc();
        method(identity, move |arguments, objthis| {
            let fallback = receiver.upgrade();
            let reached: Option<&dyn Dispatch> = match objthis {
                Some(candidate) if class.instance_for_lookup(Some(candidate)).is_some() => {
                    Some(candidate)
                }
                Some(candidate)
                    if fallback.as_deref().is_some_and(|own| {
                        std::ptr::eq(
                            own as *const dyn Dispatch as *const (),
                            candidate as *const dyn Dispatch as *const (),
                        )
                    }) =>
                {
                    Some(candidate)
                }
                _ => fallback.as_deref(),
            };
            class.call_stored_member(index, arguments, reached)
        })
    }

    /// Calls one table member on the receiver it was handed.
    fn call_stored_member(
        &self,
        index: usize,
        arguments: &[Variant],
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        match self.function(index) {
            MemberFn::Static(call) | MemberFn::Receiver(call) | MemberFn::HiddenInstance(call) => {
                call(self, arguments, objthis)
            }
            MemberFn::Finalizer => Ok(Variant::Void),
            MemberFn::Instance(_) | MemberFn::Refused(_) => {
                if self.instance_for_lookup(objthis).is_none() {
                    return Err(ObjectError::Engine(TjsString::from(
                        "native instance method called on an object that is not an instance of this native class",
                    )));
                }
                self.instance_for_dispatch(objthis)?
                    .call_member(index, arguments, objthis)
            }
            MemberFn::Both(static_call, _) => {
                if self.instance_for_lookup(objthis).is_some() {
                    self.instance_for_dispatch(objthis)?
                        .call_member(index, arguments, objthis)
                } else {
                    static_call(self, arguments, objthis)
                }
            }
            MemberFn::ObjectInstance(call) => {
                if self.instance_for_lookup(objthis).is_none() {
                    return Err(invalid_object_context());
                }
                let instance = self.instance_for_dispatch(objthis)?;
                call(instance.any(), arguments, objthis)
            }
            MemberFn::Value(_)
            | MemberFn::ClassProperty { .. }
            | MemberFn::InstanceProperty { .. }
            | MemberFn::InstancePropertyWithReceiver { .. }
            | MemberFn::ReceiverProperty { .. }
            | MemberFn::ObjectProperty { .. } => Err(ObjectError::CallNotServed),
        }
    }

    /// Whether the class-name member is still the constructor the class
    /// starts with.
    pub(crate) fn class_name_is_default(&self) -> bool {
        let own = self.own.borrow();
        match own.entries.get(&TjsString::from(self.name)) {
            Some(entry) => matches!(
                &entry.kind,
                OwnKind::Plain {
                    origin: Some(origin),
                    ..
                } if *origin == CLASS_NAME_ORIGIN
            ),
            None => false,
        }
    }

    /// Whether the member table publishes `name`, including the class-name
    /// member.
    pub(crate) fn published_member(&self, name: &TjsString) -> bool {
        name.eq_str(self.name) || self.member(name).is_some()
    }

    /// Whether the class object currently owns `name`.
    pub(crate) fn own_has(&self, name: &TjsString) -> bool {
        self.own.borrow().entries.get(name).is_some()
    }

    /// Whether the class object's member under `name` is a plain value.
    pub(crate) fn own_is_plain(&self, name: &TjsString) -> bool {
        let own = self.own.borrow();
        if !own.valid {
            return false;
        }
        matches!(
            own.entries.get(name).map(|entry| &entry.kind),
            Some(OwnKind::Plain { .. })
        )
    }

    /// The plain value the class object owns under `name`.
    pub(crate) fn own_plain_value(&self, name: &TjsString) -> Option<Variant> {
        let own = self.own.borrow();
        if !own.valid {
            return None;
        }
        match &own.entries.get(name)?.kind {
            OwnKind::Plain { value, .. } => Some(value.clone()),
            _ => None,
        }
    }

    /// Reads one class own member.
    pub(crate) fn own_prop_get(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Option<Variant>, ObjectError> {
        let entry = {
            let own = self.own.borrow();
            if !own.valid {
                return Err(ObjectError::InvalidObject);
            }
            own.entries.get(name).cloned()
        };
        let Some(entry) = entry else {
            return Ok(None);
        };
        match entry.kind {
            OwnKind::Plain { value, origin } => Ok(Some(match origin {
                Some(index) if index != CLASS_NAME_ORIGIN => {
                    named_native_value(self.name, self.member_at(index), value)
                }
                _ => value,
            })),
            OwnKind::ClassProperty { get, set, member } => {
                if flags.contains(MemberFlags::IGNORE_PROPERTY) {
                    let property: Rc<dyn Dispatch> = Rc::new(NativeClassPropertyValue {
                        class: self.name,
                        member,
                        get,
                        set,
                        id: next_object_id(),
                    });
                    return Ok(Some(Variant::Object(Closure::new(property))));
                }
                let value = get()?;
                Ok(Some(named_native_value(self.name, member, value)))
            }
            OwnKind::InstanceProperty { .. } => {
                if flags.contains(MemberFlags::IGNORE_PROPERTY) {
                    let Some(class) = self.self_ref.upgrade() else {
                        return Err(ObjectError::InvalidObject);
                    };
                    let property: Rc<dyn Dispatch> = Rc::new(ClassPropertyObject {
                        class: Rc::downgrade(&class),
                        name: name.clone(),
                    });
                    return Ok(Some(Variant::Object(Closure::new(property))));
                }
                if let Some(receiver) = objthis
                    && let Some(instance) = self.instance_for_lookup(Some(receiver))
                {
                    return instance
                        .dispatch()
                        .prop_get(name, flags, Some(receiver))
                        .map(Some);
                }
                Err(invalid_object_context())
            }
            OwnKind::ObjectProperty { .. } => Err(invalid_object_context()),
        }
    }

    /// Writes one class own member; answers whether the class owned it.
    pub(crate) fn own_prop_set(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<bool, ObjectError> {
        let entry = {
            let own = self.own.borrow();
            if !own.valid {
                return Err(ObjectError::InvalidObject);
            }
            own.entries.get(name).cloned()
        };
        let Some(entry) = entry else {
            return Ok(false);
        };
        if flags.contains(MemberFlags::IGNORE_PROPERTY) {
            let mut own = self.own.borrow_mut();
            let generation = own.generation.wrapping_add(1);
            own.generation = generation;
            if let Some(member) = own.entries.get_mut(name) {
                member.kind = OwnKind::Plain {
                    value: value.clone(),
                    origin: None,
                };
                member.flags = flags.bits() & OWN_CARRIED_FLAGS;
                member.changed = generation;
                return Ok(true);
            }
            return Ok(false);
        }
        match entry.kind {
            OwnKind::Plain { .. } => {
                let mut own = self.own.borrow_mut();
                let generation = own.generation.wrapping_add(1);
                if let Some(member) = own.entries.get_mut(name) {
                    member.kind = OwnKind::Plain {
                        value: value.clone(),
                        origin: None,
                    };
                    member.flags = flags.bits() & OWN_CARRIED_FLAGS;
                    member.changed = generation;
                    own.generation = generation;
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            OwnKind::ClassProperty { set, .. } => {
                {
                    let mut own = self.own.borrow_mut();
                    own.generation = own.generation.wrapping_add(1);
                    let generation = own.generation;
                    if let Some(member) = own.entries.get_mut(name) {
                        member.flags = flags.bits() & OWN_CARRIED_FLAGS;
                        member.changed = generation;
                    }
                }
                match set {
                    Some(set) => {
                        set(value)?;
                        Ok(true)
                    }
                    None => Err(read_only_property()),
                }
            }
            OwnKind::InstanceProperty { write, .. } => {
                {
                    let mut own = self.own.borrow_mut();
                    if let Some(member) = own.entries.get_mut(name) {
                        member.flags = flags.bits() & OWN_CARRIED_FLAGS;
                    }
                }
                if let Some(receiver) = objthis
                    && let Some(instance) = self.instance_for_lookup(Some(receiver))
                {
                    instance
                        .dispatch()
                        .prop_set(name, flags, value, Some(receiver))?;
                    return Ok(true);
                }
                Err(write())
            }
            OwnKind::ObjectProperty { write, .. } => {
                {
                    let mut own = self.own.borrow_mut();
                    if let Some(member) = own.entries.get_mut(name) {
                        member.flags = flags.bits() & OWN_CARRIED_FLAGS;
                    }
                }
                Err(write())
            }
        }
    }

    /// Installs a new plain member on the class object.
    pub(crate) fn own_insert_plain(
        &self,
        name: &TjsString,
        value: &Variant,
        flags: MemberFlags,
    ) -> Result<(), ObjectError> {
        let mut own = self.own.borrow_mut();
        if !own.valid {
            return Err(ObjectError::InvalidObject);
        }
        if flags.contains(MemberFlags::MUST_EXIST) {
            return Err(ObjectError::MemberMustExist);
        }
        if !flags.contains(MemberFlags::ENSURE) {
            return Err(ObjectError::MemberNotFound);
        }
        own.generation = own.generation.wrapping_add(1);
        let generation = own.generation;
        own.entries.insert(
            name.clone(),
            OwnEntry {
                kind: OwnKind::Plain {
                    value: value.clone(),
                    origin: None,
                },
                flags: flags.bits() & OWN_CARRIED_FLAGS,
                changed: generation,
            },
        );
        Ok(())
    }

    /// Removes one class own member; answers whether it was there.
    pub(crate) fn own_delete(&self, name: &TjsString) -> bool {
        let mut own = self.own.borrow_mut();
        if !own.valid {
            return false;
        }
        if own.entries.remove(name) {
            own.generation = own.generation.wrapping_add(1);
            true
        } else {
            false
        }
    }

    /// Walks the class own members.
    pub(crate) fn own_enum_members(
        &self,
        flags: MemberFlags,
        callback: &mut dyn FnMut(&TjsString, u32, &Variant) -> bool,
    ) -> Result<bool, ObjectError> {
        let snapshot: Vec<(TjsString, OwnEntry)> = {
            let own = self.own.borrow();
            if !own.valid {
                return Err(ObjectError::InvalidObject);
            }
            own.entries
                .iter()
                .map(|(name, entry)| (name.clone(), entry.clone()))
                .collect()
        };
        let without_value = flags.contains(MemberFlags::ENUM_NO_VALUE);
        for (name, entry) in snapshot {
            let value = if without_value {
                Variant::Void
            } else {
                match entry.kind {
                    OwnKind::Plain { value, .. } => value,
                    OwnKind::ClassProperty { get, member, .. } => {
                        named_native_value(self.name, member, get()?)
                    }
                    OwnKind::InstanceProperty { .. } | OwnKind::ObjectProperty { .. } => {
                        Variant::Void
                    }
                }
            };
            if !callback(&name, entry.flags, &value) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The class member a direct static call can resolve to.
    pub(crate) fn own_static_call(&self, name: &TjsString) -> Option<(Rc<Self>, Rc<StaticFn>)> {
        let entry = {
            let own = self.own.borrow();
            if !own.valid {
                return None;
            }
            own.entries.get(name)?.clone()
        };
        match entry.kind {
            OwnKind::Plain {
                origin: Some(index),
                ..
            } if index != CLASS_NAME_ORIGIN && !self.needs_instance(index) => {
                let rc = self.self_ref.upgrade()?;
                rc.static_call(index)
            }
            _ => None,
        }
    }

    /// The runtime identity the class object carries.
    pub(crate) fn own_object_id(&self) -> u64 {
        self.own.borrow().id
    }

    /// The member surface generation.
    pub(crate) fn own_generation(&self) -> u64 {
        self.own.borrow().generation
    }

    /// Whether the class object is usable.
    pub(crate) fn own_valid(&self) -> bool {
        self.own.borrow().valid
    }

    /// Invalidates the class object and clears its members.
    pub(crate) fn own_invalidate(&self) -> bool {
        let mut own = self.own.borrow_mut();
        if !own.valid {
            return false;
        }
        own.valid = false;
        own.entries.clear();
        own.generation = own.generation.wrapping_add(1);
        true
    }

    /// The class members changed since `generation`.
    pub(crate) fn own_mirror_changes(
        &self,
        generation: u64,
    ) -> Result<Option<MirrorChanges>, ObjectError> {
        let own = self.own.borrow();
        if !own.valid {
            return Err(ObjectError::InvalidObject);
        }
        let mut values = Vec::new();
        for (name, entry) in own.entries.iter() {
            if entry.changed > generation {
                let value = match &entry.kind {
                    OwnKind::Plain { value, .. } => value.clone(),
                    OwnKind::ClassProperty { get, member, .. } => {
                        named_native_value(self.name, member, get()?)
                    }
                    OwnKind::InstanceProperty { .. } | OwnKind::ObjectProperty { .. } => {
                        Variant::Void
                    }
                };
                values.push((name.clone(), value));
            }
        }
        Ok(Some((own.generation, values)))
    }

    /// Copies the class object's current non-static members onto a fresh
    /// object, binding callable members to `target`.
    pub(crate) fn seed_object_members(&self, target: &Rc<dyn Dispatch>) -> Result<(), ObjectError> {
        let snapshot: Vec<(TjsString, OwnEntry)> = {
            let own = self.own.borrow();
            if !own.valid {
                return Err(ObjectError::InvalidObject);
            }
            own.entries
                .iter()
                .map(|(name, entry)| (name.clone(), entry.clone()))
                .collect()
        };
        for (name, entry) in snapshot {
            if entry.flags & MemberFlags::STATIC.bits() != 0 {
                continue;
            }
            match entry.kind {
                OwnKind::Plain { value, origin } => {
                    let value = match origin {
                        Some(index) if index != CLASS_NAME_ORIGIN => {
                            self.instance_callable(index, Rc::downgrade(target))
                        }
                        _ => value,
                    };
                    let flags = MemberFlags::from_bits(entry.flags)
                        | MemberFlags::ENSURE
                        | MemberFlags::IGNORE_PROPERTY;
                    target.prop_set(&name, flags, &value, Some(target.as_ref()))?;
                }
                OwnKind::ClassProperty { get, set, member } => {
                    let getter: Rc<dyn PropertyCall> = Rc::new(ClassPropertyGetterCall {
                        class: self.name,
                        member,
                        get,
                    });
                    let setter: Rc<dyn PropertyCall> = Rc::new(ClassPropertySetterCall { set });
                    target.define_native_property(
                        &name,
                        Variant::Void,
                        getter,
                        setter,
                        Some(target.as_ref()),
                    )?;
                }
                OwnKind::InstanceProperty { .. } | OwnKind::ObjectProperty { .. } => {
                    let Some((getter, setter)) = target.property_pair(&name) else {
                        return Err(ObjectError::CallNotServed);
                    };
                    target.define_native_property(
                        &name,
                        Variant::Void,
                        getter,
                        setter,
                        Some(target.as_ref()),
                    )?;
                }
            }
        }
        Ok(())
    }

    /// Constructs an instance from a script's arguments.
    pub(crate) fn construct_arguments(
        &self,
        arguments: &[Variant],
    ) -> Result<Variant, ObjectError> {
        let Some(construct) = self.construct.as_ref() else {
            let receiver = Rc::new(CustomObject::new(Vec::new()));
            receiver.set_self(&receiver);
            let receiver: Rc<dyn Dispatch> = receiver;
            self.rc().initialize_base(&receiver)?;
            return Ok(Variant::Object(Closure::bound(receiver)));
        };
        let rc = self.rc();
        construct(&rc, arguments)
    }

    /// Constructs an instance with its default state and no constructor call.
    pub(crate) fn default_instance(&self, arguments: &[Variant]) -> Result<Variant, ObjectError> {
        if let Some(construct) = self.default_construct.borrow().as_ref().cloned() {
            let rc = self.rc();
            return construct(&rc, &[]);
        }
        let empty = self.construct_arguments(&[]);
        if empty.is_ok() {
            return empty;
        }
        if self.base_construct.borrow().is_some() {
            let receiver = Rc::new(CustomObject::new(Vec::new()));
            receiver.set_self(&receiver);
            let receiver: Rc<dyn Dispatch> = receiver;
            self.rc().initialize_base(&receiver)?;
            return Ok(Variant::Object(Closure::bound(receiver)));
        }
        if !arguments.is_empty() {
            return self.construct_arguments(arguments);
        }
        empty
    }

    /// Initializes this native base on a subclass receiver.
    ///
    /// The base instance is constructed with no arguments: the subclass's
    /// arguments belong to its own constructor, and the class-named member is
    /// installed for a subclass that calls it explicitly.
    pub(crate) fn initialize_base(
        self: &Rc<Self>,
        receiver: &Rc<dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        let name = TjsString::from(self.name);
        // A script subclass carries the base's class name before this call,
        // so the name alone is not enough: ask whether the base is already
        // filed under this receiver instead.
        let filed = receiver
            .object_id()
            .is_some_and(|key| self.instances.borrow().get(&key).is_some());
        if filed {
            return Ok(Variant::Void);
        }
        let attached = match self.base_construct.borrow().as_ref() {
            Some(construct) => construct(self, receiver)?,
            None => None,
        };
        if let Some(attached) = attached.as_ref() {
            receiver.retain_base(Rc::clone(attached));
        }
        let snapshot: Vec<(TjsString, OwnEntry)> = {
            let own = self.own.borrow();
            if !own.valid {
                return Err(ObjectError::InvalidObject);
            }
            own.entries
                .iter()
                .map(|(name, entry)| (name.clone(), entry.clone()))
                .collect()
        };
        for (member_name, entry) in snapshot {
            if member_name.eq_str(self.name) && self.class_name_is_default() {
                match receiver.prop_get(
                    &member_name,
                    MemberFlags::MUST_EXIST | MemberFlags::IGNORE_PROPERTY,
                    Some(receiver.as_ref()),
                ) {
                    Ok(_) => continue,
                    Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist) => {}
                    Err(error) => return Err(error),
                }
            }
            if entry.flags & MemberFlags::STATIC.bits() != 0 {
                continue;
            }
            match entry.kind {
                OwnKind::Plain { value, origin } => {
                    let value = match origin {
                        Some(index) if index != CLASS_NAME_ORIGIN => {
                            self.instance_callable(index, Rc::downgrade(receiver))
                        }
                        _ => value,
                    };
                    let flags = MemberFlags::from_bits(entry.flags)
                        | MemberFlags::ENSURE
                        | MemberFlags::IGNORE_PROPERTY;
                    receiver.prop_set(&member_name, flags, &value, Some(receiver.as_ref()))?;
                }
                OwnKind::ClassProperty { get, set, member } => {
                    let getter: Rc<dyn PropertyCall> = Rc::new(ClassPropertyGetterCall {
                        class: self.name,
                        member,
                        get,
                    });
                    let setter: Rc<dyn PropertyCall> = Rc::new(ClassPropertySetterCall { set });
                    receiver.define_native_property(
                        &member_name,
                        Variant::Void,
                        getter,
                        setter,
                        Some(receiver.as_ref()),
                    )?;
                }
                OwnKind::InstanceProperty { .. } | OwnKind::ObjectProperty { .. } => {
                    let source: &dyn Dispatch = match attached.as_deref() {
                        Some(attached) => attached,
                        None => receiver.as_ref(),
                    };
                    if let Some((getter, setter)) = source.property_pair(&member_name) {
                        receiver.define_native_property(
                            &member_name,
                            Variant::Void,
                            getter,
                            setter,
                            Some(receiver.as_ref()),
                        )?;
                    }
                }
            }
        }
        receiver.add_class_name(&name)?;
        Ok(Variant::Void)
    }

    /// The name the class is published under.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// State the class owns, typed by the module that made it.
    pub fn state<T: 'static>(&self) -> &T {
        self.state
            .downcast_ref::<T>()
            .expect("the class owns the state its members ask for")
    }

    /// Adds one member to a class that is already registered.
    ///
    /// A name already published by the class takes the new implementation at
    /// its existing index, so instances keep the identities they were given.
    pub fn add_member(&self, name: &'static str, function: MemberFn) -> usize {
        let build_function = function.clone();
        let index = {
            let mut table = self.members.borrow_mut();
            let key = TjsString::from(name);
            if let Some(&index) = table.names.get(&key) {
                table.entries[index].function = function;
                index
            } else {
                let index = table.entries.len();
                table.names.insert(key, index);
                table.entries.push(MemberEntry {
                    name,
                    function,
                    identity: OnceCell::new(),
                });
                index
            }
        };
        self.added.borrow_mut().insert(TjsString::from(name), index);
        if name != self.name {
            let class = self.rc();
            let (kind, flags) = class.build_own_entry(index, name, &build_function);
            let mut own = self.own.borrow_mut();
            if own.valid {
                own.generation = own.generation.wrapping_add(1);
                let generation = own.generation;
                own.entries.insert(
                    TjsString::from(name),
                    OwnEntry {
                        kind,
                        flags,
                        changed: generation,
                    },
                );
            }
        }
        index
    }

    /// The index of the member named `name`, when the class publishes it.
    pub fn member(&self, name: &TjsString) -> Option<usize> {
        self.members.borrow().names.get(name).copied()
    }

    /// The name of a member by its index.
    pub fn member_at(&self, index: usize) -> &'static str {
        self.members.borrow().entries[index].name
    }

    /// The implementation of a member by index.
    fn function(&self, index: usize) -> MemberFn {
        self.members.borrow().entries[index].function.clone()
    }

    /// The type text a member's callable value carries.
    ///
    /// The entry owns the text once its first callable is made, so later reads
    /// share it and a value member never builds one.
    fn identity(&self, index: usize) -> TjsString {
        let table = self.members.borrow();
        let entry = &table.entries[index];
        entry
            .identity
            .get_or_init(|| native_identity(self.name, entry.name))
            .clone()
    }

    /// Whether the member at `index` needs an instance of this class.
    ///
    /// A class read of an instance member has no receiver; the caller uses this
    /// fact rather than guessing from the value the read answered. A class
    /// static answers its callable with no receiver.
    pub(crate) fn needs_instance(&self, index: usize) -> bool {
        let table = self.members.borrow();
        matches!(
            &table.entries[index].function,
            MemberFn::Instance(_)
                | MemberFn::Refused(_)
                | MemberFn::ObjectInstance(_)
                | MemberFn::HiddenInstance(_)
                | MemberFn::InstanceProperty { .. }
                | MemberFn::InstancePropertyWithReceiver { .. }
                | MemberFn::ReceiverProperty { .. }
                | MemberFn::ObjectProperty { .. }
        )
    }

    /// The instance named by a receiver, without a dispatch guard.
    ///
    /// An argument lookup can test the identity of an instance whose resources
    /// were released; it answers the object so that identity can be compared.
    pub fn instance_for_lookup(
        &self,
        objthis: Option<&dyn Dispatch>,
    ) -> Option<Rc<dyn NativeObject>> {
        let receiver = objthis?;
        let key = receiver.object_id()?;
        let index = self.instances.borrow();
        let indexed = index.get(&key)?;
        let instance = indexed.instance.upgrade()?;
        if indexed.for_receiver || instance.dispatch().object_id() == Some(key) {
            return Some(instance);
        }
        None
    }

    /// The instance a member call may use.
    ///
    /// # Errors
    ///
    /// The receiver is not an instance of this class, or it was finalized.
    pub fn instance_for_dispatch(
        &self,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Rc<dyn NativeObject>, ObjectError> {
        let instance = self
            .instance_for_lookup(objthis)
            .ok_or(ObjectError::InvalidObject)?;
        if !instance.dispatch().is_valid() {
            return Err(ObjectError::InvalidObject);
        }
        Ok(instance)
    }

    /// Indexes an instance so its class can find it by identity.
    pub fn index_instance(&self, instance: &Rc<dyn NativeObject>) {
        self.index(instance)
    }

    fn index(&self, instance: &Rc<dyn NativeObject>) {
        if let Some(key) = instance.dispatch().object_id() {
            self.instances.borrow_mut().insert(
                key,
                IndexedInstance {
                    instance: Rc::downgrade(instance),
                    for_receiver: false,
                },
            );
        }
    }

    /// Resolves a static callable at `index` when it needs no instance.
    pub(crate) fn static_call(self: &Rc<Self>, index: usize) -> Option<(Rc<Self>, Rc<StaticFn>)> {
        let table = self.members.borrow();
        match &table.entries.get(index)?.function {
            MemberFn::Static(call) | MemberFn::Both(call, _) | MemberFn::Receiver(call) => {
                Some((Rc::clone(self), Rc::clone(call)))
            }
            _ => None,
        }
    }

    /// Calls a class member with the receiver the script gave the call.
    fn call_member(
        &self,
        index: usize,
        arguments: &[Variant],
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        match self.function(index) {
            MemberFn::Value(_) => Err(ObjectError::CallNotServed),
            MemberFn::Static(call)
            | MemberFn::Both(call, _)
            | MemberFn::Receiver(call)
            | MemberFn::HiddenInstance(call) => call(self, arguments, objthis),
            MemberFn::Finalizer => Ok(Variant::Void),
            MemberFn::Instance(_) => match objthis {
                None => Err(invalid_object_context()),
                Some(_) => self
                    .instance_for_dispatch(objthis)?
                    .call_member(index, arguments, objthis),
            },
            MemberFn::Refused(_)
            | MemberFn::ClassProperty { .. }
            | MemberFn::InstanceProperty { .. }
            | MemberFn::InstancePropertyWithReceiver { .. }
            | MemberFn::ReceiverProperty { .. }
            | MemberFn::ObjectProperty { .. } => Err(ObjectError::CallNotServed),
            MemberFn::ObjectInstance(call) => match objthis {
                None => Err(ObjectError::CallNotServed),
                Some(receiver) => match receiver.is_instance_of(&TjsString::from("Class"), None) {
                    Ok(true) => Err(ObjectError::CallNotServed),
                    Ok(false) => match self.instance_for_dispatch(objthis) {
                        Ok(instance) => call(instance.any(), arguments, objthis),
                        Err(ObjectError::InvalidObject) => Err(invalid_object_context()),
                        Err(error) => Err(error),
                    },
                    Err(error) => Err(error),
                },
            },
        }
    }
}

/// Whether a member added after class construction is attached to instances.
fn is_instance_member(function: &MemberFn) -> bool {
    matches!(
        function,
        MemberFn::Instance(_)
            | MemberFn::Refused(_)
            | MemberFn::Both(_, _)
            | MemberFn::ObjectInstance(_)
            | MemberFn::Receiver(_)
            | MemberFn::HiddenInstance(_)
            | MemberFn::InstanceProperty { .. }
            | MemberFn::InstancePropertyWithReceiver { .. }
            | MemberFn::ReceiverProperty { .. }
            | MemberFn::ObjectProperty { .. }
    )
}

impl NativeClass {
    /// The index of an instance member attached after the class table was
    /// built.
    fn attached_index(&self, name: &TjsString) -> Option<usize> {
        let index = *self.added.borrow().get(name)?;
        let function = self.function(index);
        is_instance_member(&function).then_some(index)
    }

    /// Whether a member attached after class construction needs an instance.
    pub(crate) fn has_attached_instance_members(&self) -> bool {
        self.added
            .borrow()
            .iter()
            .any(|(_, &index)| is_instance_member(&self.function(index)))
    }
}

/// Installs a member named after its class on an object without binding the
/// object as the member's receiver.
pub(crate) fn set_class_named_method(
    class_name: &'static str,
    receiver: &Rc<dyn Dispatch>,
    call: impl Fn(&[Variant], Option<&dyn Dispatch>) -> Result<Variant, ObjectError> + 'static,
) -> Result<(), ObjectError> {
    let value = method(native_identity(class_name, class_name), call);
    receiver.prop_set(
        &TjsString::from(class_name),
        MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY,
        &value,
        Some(receiver.as_ref()),
    )
}

/// A builtin object that answers the instance members a class has attached.
struct AttachedInstance {
    /// The class whose attached members the object answers.
    class: Rc<NativeClass>,
    /// The builtin object the members sit in front of.
    inner: Rc<dyn Dispatch>,
    /// The object's own handle.
    this: Weak<Self>,
}

/// Wraps a builtin object whose class has attached instance members.
pub(crate) fn attached_instance(
    class: Rc<NativeClass>,
    inner: Rc<dyn Dispatch>,
) -> Rc<dyn Dispatch> {
    Rc::new_cyclic(|this| AttachedInstance {
        class,
        inner,
        this: this.clone(),
    })
}

/// A receiver-only property read through an attached class member.
struct AttachedPropertyCall {
    /// The property getter.
    get: Rc<ObjThisPropertyGetter>,
    /// The property setter, when there is one.
    set: Option<Rc<ObjThisPropertySetter>>,
    /// The object the property was read from.
    receiver: Rc<dyn Dispatch>,
}

impl PropertyCall for AttachedPropertyCall {
    fn call(
        &self,
        value: Option<&Variant>,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        let receiver = match objthis {
            Some(objthis) => objthis,
            None => self.receiver.as_ref(),
        };
        match value {
            None => (self.get)(Some(receiver)),
            Some(value) => match &self.set {
                Some(set) => (set)(value, Some(receiver)).map(|_| Variant::Void),
                None => Err(read_only_property()),
            },
        }
    }
}

impl AttachedInstance {
    /// The wrapper's own handle.
    fn receiver(&self) -> Option<Rc<dyn Dispatch>> {
        self.this.upgrade().map(|this| this as Rc<dyn Dispatch>)
    }

    /// The index of an attached callable member.
    fn attached_method_index(&self, name: &TjsString) -> Option<usize> {
        let index = self.class.attached_index(name)?;
        let function = self.class.function(index);
        (!matches!(
            function,
            MemberFn::ReceiverProperty { .. }
                | MemberFn::InstanceProperty { .. }
                | MemberFn::InstancePropertyWithReceiver { .. }
                | MemberFn::ObjectProperty { .. }
        ))
        .then_some(index)
    }

    /// A callable value for one attached method, bound to this object.
    fn method_value(&self, index: usize, receiver: &Rc<dyn Dispatch>) -> Variant {
        let class = Rc::clone(&self.class);
        let value = method(self.class.identity(index), move |arguments, objthis| {
            class.call_stored_member(index, arguments, objthis)
        });
        if let Variant::Object(closure) = &value
            && let Some(object) = closure.object()
        {
            return Variant::Object(Closure::with(
                Some(Rc::clone(object)),
                Some(Rc::clone(receiver)),
            ));
        }
        value
    }

    /// Reads one attached member, when the name names one.
    fn attached_get(
        &self,
        name: &TjsString,
        _flags: MemberFlags,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<Option<Variant>, ObjectError> {
        let Some(index) = self.class.attached_index(name) else {
            return Ok(None);
        };
        let function = self.class.function(index);
        match function {
            MemberFn::ReceiverProperty { get, .. } => {
                let receiver = self.receiver().ok_or(ObjectError::InvalidObject)?;
                Ok(Some((get)(Some(receiver.as_ref()))?))
            }
            MemberFn::InstanceProperty { .. }
            | MemberFn::InstancePropertyWithReceiver { .. }
            | MemberFn::ObjectProperty { .. } => Ok(None),
            MemberFn::Receiver(_)
            | MemberFn::HiddenInstance(_)
            | MemberFn::Instance(_)
            | MemberFn::Refused(_)
            | MemberFn::Both(_, _)
            | MemberFn::ObjectInstance(_)
            | MemberFn::Finalizer => {
                let receiver = self.receiver().ok_or(ObjectError::InvalidObject)?;
                let value = self.method_value(index, &receiver);
                Ok(Some(named_native_value(
                    self.class.name(),
                    self.class.member_at(index),
                    value,
                )))
            }
            MemberFn::Value(_) | MemberFn::ClassProperty { .. } | MemberFn::Static(_) => Ok(None),
        }
    }

    /// Writes one attached property, when the name names one.
    fn attached_set(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<Option<()>, ObjectError> {
        let Some(index) = self.class.attached_index(name) else {
            return Ok(None);
        };
        let function = self.class.function(index);
        match function {
            MemberFn::ReceiverProperty { set, .. } => {
                if flags.contains(MemberFlags::IGNORE_PROPERTY) {
                    return Ok(None);
                }
                let receiver = self.receiver().ok_or(ObjectError::InvalidObject)?;
                match set {
                    Some(set) => (set)(value, Some(receiver.as_ref())).map(|_| Some(())),
                    None => Err(read_only_property()),
                }
            }
            MemberFn::Value(_)
            | MemberFn::ClassProperty { .. }
            | MemberFn::Static(_)
            | MemberFn::Receiver(_)
            | MemberFn::Instance(_)
            | MemberFn::Refused(_)
            | MemberFn::Both(_, _)
            | MemberFn::ObjectInstance(_)
            | MemberFn::HiddenInstance(_)
            | MemberFn::InstanceProperty { .. }
            | MemberFn::InstancePropertyWithReceiver { .. }
            | MemberFn::ObjectProperty { .. }
            | MemberFn::Finalizer => Ok(None),
        }
    }

    /// Calls one attached method by name.
    fn attached_call(
        &self,
        name: &TjsString,
        arguments: &[Variant],
        objthis: Option<&dyn Dispatch>,
    ) -> Option<Result<Variant, ObjectError>> {
        let index = self.attached_method_index(name)?;
        let receiver = self.receiver();
        let reached = match objthis {
            Some(objthis) => Some(objthis),
            None => receiver.as_ref().map(|receiver| receiver.as_ref()),
        };
        Some(self.class.call_stored_member(index, arguments, reached))
    }
}

impl Dispatch for AttachedInstance {
    fn prop_get(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        if let Some(value) = self.attached_get(name, flags, objthis)? {
            return Ok(value);
        }
        self.inner.prop_get(name, flags, objthis)
    }

    fn prop_get_with(
        &self,
        site: Option<&crate::vm::runtime::cache::MemberSite>,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        if let Some(value) = self.attached_get(name, flags, objthis)? {
            return Ok(value);
        }
        self.inner.prop_get_with(site, name, flags, objthis)
    }

    fn prop_set(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        if self.attached_set(name, flags, value, objthis)?.is_some() {
            return Ok(());
        }
        self.inner.prop_set(name, flags, value, objthis)
    }

    fn prop_set_through(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Option<Closure>, ObjectError> {
        if self.attached_set(name, flags, value, objthis)?.is_some() {
            return Ok(None);
        }
        self.inner.prop_set_through(name, flags, value, objthis)
    }

    fn prop_set_through_with(
        &self,
        site: Option<&crate::vm::runtime::cache::MemberSite>,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Option<Closure>, ObjectError> {
        if self.attached_set(name, flags, value, objthis)?.is_some() {
            return Ok(None);
        }
        self.inner
            .prop_set_through_with(site, name, flags, value, objthis)
    }

    fn delete_member(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.inner.delete_member(name, flags, objthis)
    }

    fn enum_members(
        &self,
        flags: MemberFlags,
        callback: &mut dyn FnMut(&TjsString, u32, &Variant) -> bool,
    ) -> Result<(), ObjectError> {
        self.inner.enum_members(flags, callback)
    }

    fn is_instance_of(
        &self,
        class: &TjsString,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<bool, ObjectError> {
        self.inner.is_instance_of(class, objthis)
    }

    fn class_names(&self) -> Vec<TjsString> {
        self.inner.class_names()
    }

    fn text_type(&self) -> Option<TjsString> {
        self.inner.text_type()
    }

    fn add_class_name(&self, name: &TjsString) -> Result<(), ObjectError> {
        self.inner.add_class_name(name)
    }

    fn set_object_type(&self, text: Option<TjsString>) -> Result<(), ObjectError> {
        self.inner.set_object_type(text)
    }

    fn set_class_display(&self, name: &TjsString) -> Result<(), ObjectError> {
        self.inner.set_class_display(name)
    }

    fn set_call_missing(&self) -> Result<(), ObjectError> {
        self.inner.set_call_missing()
    }

    fn engine_id(&self) -> Option<crate::Tjs2ValueId> {
        self.inner.engine_id()
    }

    fn object_id(&self) -> Option<u64> {
        self.inner.object_id()
    }

    fn mirror_generation(&self) -> Option<u64> {
        self.inner.mirror_generation()
    }

    fn call_generation(&self) -> Option<u64> {
        self.inner.call_generation()
    }

    fn static_native_call(&self, name: &TjsString) -> Option<(Rc<NativeClass>, Rc<StaticFn>)> {
        self.inner.static_native_call(name)
    }

    fn mirror_changes(&self, generation: u64) -> Result<Option<MirrorChanges>, ObjectError> {
        self.inner.mirror_changes(generation)
    }

    fn is_host_proxy(&self) -> bool {
        self.inner.is_host_proxy()
    }

    fn fallback(&self) -> Option<Rc<dyn Dispatch>> {
        self.inner.fallback()
    }

    fn set_fallback(&self, fallback: Option<Rc<dyn Dispatch>>) {
        self.inner.set_fallback(fallback)
    }

    fn define_member(
        &self,
        name: &TjsString,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.inner.define_member(name, value, objthis)
    }

    fn rust_member(&self, name: &TjsString) -> Option<Variant> {
        self.inner.rust_member(name)
    }

    fn defer(
        &self,
        call: Box<dyn FnOnce() -> Result<Variant, ObjectError>>,
    ) -> Result<(), ObjectError> {
        self.inner.defer(call)
    }

    fn defer_target(&self) -> Option<Rc<dyn Dispatch>> {
        self.inner.defer_target()
    }

    fn set_defer_target(&self, target: Option<Rc<dyn Dispatch>>) {
        self.inner.set_defer_target(target)
    }

    fn owned_handle(&self) -> Option<Rc<dyn Dispatch>> {
        self.receiver()
    }

    fn set_named_constructor(
        &self,
        construct: crate::vm::runtime::object::NamedConstructor,
    ) -> Result<(), ObjectError> {
        self.inner.set_named_constructor(construct)
    }

    fn named_constructor(&self) -> Option<crate::vm::runtime::object::NamedConstructor> {
        self.inner.named_constructor()
    }

    fn is_native_dictionary(&self) -> bool {
        self.inner.is_native_dictionary()
    }

    fn binds_member_receiver(&self) -> bool {
        self.inner.binds_member_receiver()
    }

    fn retain_base(&self, base: Rc<dyn Dispatch>) {
        self.inner.retain_base(base)
    }

    fn property_pair(
        &self,
        name: &TjsString,
    ) -> Option<(Rc<dyn PropertyCall>, Rc<dyn PropertyCall>)> {
        if let Some(index) = self.class.attached_index(name)
            && let MemberFn::ReceiverProperty { get, set, .. } = self.class.function(index)
            && let Some(receiver) = self.receiver()
        {
            let call: Rc<dyn PropertyCall> = Rc::new(AttachedPropertyCall { get, set, receiver });
            return Some((Rc::clone(&call), call));
        }
        self.inner.property_pair(name)
    }

    fn define_native_property(
        &self,
        name: &TjsString,
        value: Variant,
        getter: Rc<dyn PropertyCall>,
        setter: Rc<dyn PropertyCall>,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.inner
            .define_native_property(name, value, getter, setter, objthis)
    }

    fn prop_get_default(&self, objthis: Option<&dyn Dispatch>) -> Result<Variant, ObjectError> {
        self.inner.prop_get_default(objthis)
    }

    fn prop_set_default(
        &self,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.inner.prop_set_default(value, objthis)
    }

    fn is_property_object(&self) -> bool {
        self.inner.is_property_object()
    }

    fn is_valid(&self) -> bool {
        self.inner.is_valid()
    }

    fn invalidate(&self) -> bool {
        self.inner.invalidate()
    }

    fn calls_finalizer(&self) -> bool {
        self.inner.calls_finalizer()
    }

    fn begin_invalidation(&self) -> bool {
        self.inner.begin_invalidation()
    }

    fn finish_invalidation(&self) {
        self.inner.finish_invalidation()
    }

    fn func_member(
        &self,
        name: &TjsString,
        objthis: Option<&dyn Dispatch>,
    ) -> Option<Result<Variant, ObjectError>> {
        if let Some(index) = self.attached_method_index(name) {
            let receiver = match self.receiver() {
                Some(receiver) => receiver,
                None => return Some(Err(ObjectError::InvalidObject)),
            };
            let value = self.method_value(index, &receiver);
            return Some(Ok(value));
        }
        self.inner.func_member(name, objthis)
    }

    fn func_call(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        if !name.is_empty() {
            let arguments = match argv {
                Some(argv) => argv,
                None => &[],
            };
            if let Some(result) = self.attached_call(name, arguments, objthis) {
                return result;
            }
        }
        self.inner.func_call(name, argv, objthis)
    }

    fn func_call_with_caller(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
        caller: &mut dyn crate::vm::runtime::object::CallerFrame,
    ) -> Option<Result<Variant, ObjectError>> {
        if !name.is_empty() && self.attached_method_index(name).is_some() {
            return None;
        }
        self.inner
            .func_call_with_caller(name, argv, objthis, caller)
    }

    fn context(&self) -> Option<&crate::vm::runtime::exec::ContextObject> {
        self.inner.context()
    }

    fn create_new(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.inner.create_new(name, argv, objthis)
    }

    fn create_new_with_caller(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
        caller: &mut dyn crate::vm::runtime::object::CallerFrame,
    ) -> Result<Variant, ObjectError> {
        self.inner
            .create_new_with_caller(name, argv, objthis, caller)
    }

    fn operation(
        &self,
        op: &TjsString,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<bool, ObjectError> {
        self.inner.operation(op, value, objthis)
    }

    fn prop_get_by_num(
        &self,
        index: i64,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.inner.prop_get_by_num(index, flags, objthis)
    }

    fn prop_set_by_num(
        &self,
        index: i64,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.inner.prop_set_by_num(index, flags, value, objthis)
    }

    fn dense_items(&self) -> Option<Vec<Variant>> {
        self.inner.dense_items()
    }
}

/// The failure a native payload reports when another call still has it borrowed.
fn payload_busy() -> ObjectError {
    ObjectError::Engine(TjsString::from("the native object is busy in another call"))
}

/// A native class property read raw, without invoking its accessors.
///
/// Its default member runs the class property's getter or setter, and named
/// members are absent, matching the property object a native class stores as
/// the member value.
struct NativeClassPropertyValue {
    class: &'static str,
    member: &'static str,
    get: Rc<ClassPropertyGetter>,
    set: Option<Rc<ClassPropertySetter>>,
    id: u64,
}

impl Dispatch for NativeClassPropertyValue {
    fn object_id(&self) -> Option<u64> {
        Some(self.id)
    }

    fn prop_get(
        &self,
        _name: &TjsString,
        _flags: MemberFlags,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        Err(ObjectError::MemberNotFound)
    }

    fn prop_set(
        &self,
        _name: &TjsString,
        _flags: MemberFlags,
        _value: &Variant,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        Err(ObjectError::MemberNotFound)
    }

    fn delete_member(
        &self,
        _name: &TjsString,
        _flags: MemberFlags,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        Err(ObjectError::MemberNotFound)
    }

    fn enum_members(
        &self,
        _flags: MemberFlags,
        _callback: &mut dyn FnMut(&TjsString, u32, &Variant) -> bool,
    ) -> Result<(), ObjectError> {
        Ok(())
    }

    fn is_instance_of(
        &self,
        class: &TjsString,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<bool, ObjectError> {
        Ok(class.eq_str("Object") || class.eq_str("Property"))
    }

    fn class_names(&self) -> Vec<TjsString> {
        vec![TjsString::from("Property")]
    }

    fn add_class_name(&self, _name: &TjsString) -> Result<(), ObjectError> {
        Err(ObjectError::CallNotServed)
    }

    fn is_valid(&self) -> bool {
        true
    }

    fn invalidate(&self) -> bool {
        false
    }

    fn is_property_object(&self) -> bool {
        true
    }

    fn prop_get_default(&self, _objthis: Option<&dyn Dispatch>) -> Result<Variant, ObjectError> {
        let value = (self.get)()?;
        Ok(named_native_value(self.class, self.member, value))
    }

    fn prop_set_default(
        &self,
        value: &Variant,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        match &self.set {
            Some(set) => set(value).map(|_| ()),
            None => Err(read_only_property()),
        }
    }
}

/// Reads a class property copied onto an instance.
struct ClassPropertyGetterCall {
    class: &'static str,
    member: &'static str,
    get: Rc<ClassPropertyGetter>,
}

impl PropertyCall for ClassPropertyGetterCall {
    fn call(
        &self,
        value: Option<&Variant>,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        match value {
            None => (self.get)().map(|value| named_native_value(self.class, self.member, value)),
            Some(_) => Err(ObjectError::CallNotServed),
        }
    }
}

/// Writes a class property copied onto an instance.
struct ClassPropertySetterCall {
    set: Option<Rc<ClassPropertySetter>>,
}

impl PropertyCall for ClassPropertySetterCall {
    fn call(
        &self,
        value: Option<&Variant>,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        match value {
            Some(value) => match &self.set {
                Some(set) => set(value).map(|_| Variant::Void),
                None => Err(read_only_property()),
            },
            None => Err(ObjectError::CallNotServed),
        }
    }
}

/// An instance property accessor that sees only its receiver.
struct ReceiverOnlyPropertyCall<P: 'static> {
    /// The instance the accessor belongs to.
    instance: Weak<NativeInstance<P>>,
    /// The read of the property.
    get: Rc<ObjThisPropertyGetter>,
    /// The write of the property, when it is writable.
    set: Option<Rc<ObjThisPropertySetter>>,
}

impl<P: 'static> PropertyCall for ReceiverOnlyPropertyCall<P> {
    fn call(
        &self,
        value: Option<&Variant>,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        let instance = self.instance.upgrade().ok_or(ObjectError::InvalidObject)?;
        let fallback = instance.as_ref() as &dyn Dispatch;
        let receiver = objthis.or(Some(fallback));
        match value {
            None => (self.get)(receiver),
            Some(value) => match &self.set {
                Some(set) => (set)(value, receiver).map(|_| Variant::Void),
                None => Err(read_only_property()),
            },
        }
    }
}

/// An instance property accessor that runs against its payload.
struct ErasedPropertyCall<P: 'static> {
    /// The instance the accessor belongs to.
    instance: Weak<NativeInstance<P>>,
    /// The read of the property.
    get: PropertyGetter,
    /// The write of the property, when it is writable.
    set: Option<PropertySetter>,
}

impl<P: 'static> PropertyCall for ErasedPropertyCall<P> {
    fn call(
        &self,
        value: Option<&Variant>,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        let instance = self.instance.upgrade().ok_or(ObjectError::InvalidObject)?;
        let answer = match value {
            None => {
                let payload = instance.payload.try_borrow().map_err(|_| payload_busy())?;
                (self.get)(&*payload)?
            }
            Some(value) => match &self.set {
                Some(set) => {
                    let mut payload = instance
                        .payload
                        .try_borrow_mut()
                        .map_err(|_| payload_busy())?;
                    set(&mut *payload, value)?
                }
                None => return Err(read_only_property()),
            },
        };
        instance.drain_deferred()?;
        Ok(answer)
    }
}

/// An instance property accessor that also sees its receiver.
struct ReceiverPropertyCall<P: 'static> {
    /// The instance the accessor belongs to.
    instance: Weak<NativeInstance<P>>,
    /// The read of the property.
    get: ReceiverPropertyGetter,
    /// The write of the property, when it is writable.
    set: Option<ReceiverPropertySetter>,
}

impl<P: 'static> PropertyCall for ReceiverPropertyCall<P> {
    fn call(
        &self,
        value: Option<&Variant>,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        let instance = self.instance.upgrade().ok_or(ObjectError::InvalidObject)?;
        let receiver = objthis.or(Some(instance.as_ref() as &dyn Dispatch));
        let answer = match value {
            None => {
                let payload = instance.payload.try_borrow().map_err(|_| payload_busy())?;
                (self.get)(&*payload, receiver)?
            }
            Some(value) => match &self.set {
                Some(set) => {
                    let mut payload = instance
                        .payload
                        .try_borrow_mut()
                        .map_err(|_| payload_busy())?;
                    set(&mut *payload, value, receiver)?
                }
                None => return Err(read_only_property()),
            },
        };
        instance.drain_deferred()?;
        Ok(answer)
    }
}

/// A native class property object as a script value.
///
/// The object carries no payload of its own: its default member asks the
/// receiver for the same-named property, which is how the class object stores a
/// property that runs its accessor on an instance.
struct ClassPropertyObject {
    class: Weak<NativeClass>,
    name: TjsString,
}

impl Dispatch for ClassPropertyObject {
    fn prop_get(
        &self,
        _name: &TjsString,
        _flags: MemberFlags,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        Err(ObjectError::MemberNotFound)
    }

    fn prop_set(
        &self,
        _name: &TjsString,
        _flags: MemberFlags,
        _value: &Variant,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        Err(ObjectError::MemberNotFound)
    }

    fn delete_member(
        &self,
        _name: &TjsString,
        _flags: MemberFlags,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        Err(ObjectError::MemberNotFound)
    }

    fn enum_members(
        &self,
        _flags: MemberFlags,
        _callback: &mut dyn FnMut(&TjsString, u32, &Variant) -> bool,
    ) -> Result<(), ObjectError> {
        Ok(())
    }

    fn is_instance_of(
        &self,
        class: &TjsString,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<bool, ObjectError> {
        Ok(class.eq_str("Object") || class.eq_str("Property"))
    }

    fn class_names(&self) -> Vec<TjsString> {
        vec![TjsString::from("Property")]
    }

    fn add_class_name(&self, _name: &TjsString) -> Result<(), ObjectError> {
        Err(ObjectError::CallNotServed)
    }

    fn is_valid(&self) -> bool {
        self.class.upgrade().is_some()
    }

    fn invalidate(&self) -> bool {
        false
    }

    fn is_property_object(&self) -> bool {
        true
    }

    fn prop_get_default(&self, objthis: Option<&dyn Dispatch>) -> Result<Variant, ObjectError> {
        let Some(receiver) = objthis else {
            return Err(invalid_object_context());
        };
        receiver.prop_get(&self.name, MemberFlags::NONE, Some(receiver))
    }

    fn prop_set_default(
        &self,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        let Some(receiver) = objthis else {
            return Err(invalid_object_context());
        };
        receiver.prop_set(&self.name, MemberFlags::NONE, value, Some(receiver))
    }
}

/// A Rust instance with a payload of type `P`.
pub struct NativeInstance<P: 'static> {
    /// The payload the class's member functions work on.
    payload: RefCell<P>,
    /// Members a script added to the instance, and its class names.
    members: CustomObject,
    /// The class whose table the instance answers.
    class: Rc<NativeClass>,
    /// A weak handle to this object, carried by member callables.
    this: Weak<Self>,
    /// Cleanup the class attaches to the payload's release.
    on_drop: RefCell<Option<DropHook<P>>>,
    /// Teardown a class runs when the object is invalidated.
    on_invalidate: RefCell<Option<InvalidateHook<P>>>,
    /// Whether this object's invalidation is already running.
    invalidating: Cell<bool>,
    /// Whether an outer invalidation owns the finalizer run for this object.
    finalizing: Cell<bool>,
    /// Script deliveries waiting for the payload borrow to end.
    deferred: RefCell<Vec<DeferredCall>>,
    /// The native class's named constructor installed on this instance.
    named_constructor: RefCell<Option<NamedConstructor>>,
}

impl<P: 'static> NativeInstance<P> {
    /// Makes an instance and indexes it with its class.
    pub fn new(class: &Rc<NativeClass>, name: &'static str, payload: P) -> Rc<Self> {
        Self::with_drop(class, name, payload, None)
    }

    /// Makes an instance and indexes it, attaching a cleanup for its payload.
    pub fn with_drop(
        class: &Rc<NativeClass>,
        name: &'static str,
        payload: P,
        on_drop: Option<DropHook<P>>,
    ) -> Rc<Self> {
        let instance = Rc::new_cyclic(|this| Self {
            payload: RefCell::new(payload),
            members: CustomObject::new([TjsString::from(name)]),
            class: Rc::clone(class),
            this: this.clone(),
            on_drop: RefCell::new(on_drop),
            on_invalidate: RefCell::new(None),
            invalidating: Cell::new(false),
            finalizing: Cell::new(false),
            deferred: RefCell::new(Vec::new()),
            named_constructor: RefCell::new(None),
        });
        let object: Rc<dyn NativeObject> = instance.clone();
        class.index(&object);
        let receiver: Rc<dyn Dispatch> = instance.clone();
        instance.members.set_owner_handle(&receiver);
        class
            .seed_object_members(&receiver)
            .expect("a fresh native instance accepts its class members");
        instance
    }

    /// Attaches cleanup once the instance's payload address is known.
    pub fn set_cleanup(&self, cleanup: Rc<dyn Fn(&mut P)>) {
        self.on_drop.replace(Some(cleanup));
    }

    /// Attaches the teardown run when the object is invalidated.
    pub(crate) fn set_invalidate_hook(&self, hook: impl Fn(&RefCell<P>) + 'static) {
        let hook: InvalidateHook<P> = Rc::new(hook);
        self.on_invalidate.replace(Some(hook));
    }

    /// Records a script delivery to run after the payload borrow ends.
    ///
    /// A class member calls this on its receiver instead of calling a script
    /// handler while its payload is borrowed:
    /// `receiver.defer(Box::new(move || host.call_member(...)))`.
    pub fn defer(&self, call: DeferredCall) -> Result<(), ObjectError> {
        self.deferred.borrow_mut().push(call);
        Ok(())
    }

    /// Runs the recorded deliveries after every payload borrow is gone.
    fn drain_deferred(&self) -> Result<(), ObjectError> {
        loop {
            let pending = std::mem::take(&mut *self.deferred.borrow_mut());
            if pending.is_empty() {
                return Ok(());
            }
            for call in pending {
                call()?;
            }
        }
    }

    /// The accessors of an instance property by index.
    fn property_pair_for(
        &self,
        index: usize,
    ) -> Option<(Rc<dyn PropertyCall>, Rc<dyn PropertyCall>)> {
        match self.class.function(index) {
            MemberFn::InstanceProperty { get, set, .. } => {
                let call: Rc<dyn PropertyCall> = Rc::new(ErasedPropertyCall {
                    instance: self.this.clone(),
                    get,
                    set,
                });
                Some((Rc::clone(&call), call))
            }
            MemberFn::InstancePropertyWithReceiver { get, set, .. } => {
                let call: Rc<dyn PropertyCall> = Rc::new(ReceiverPropertyCall {
                    instance: self.this.clone(),
                    get,
                    set,
                });
                Some((Rc::clone(&call), call))
            }
            MemberFn::ReceiverProperty { get, set, .. } => {
                let call: Rc<dyn PropertyCall> = Rc::new(ReceiverOnlyPropertyCall {
                    instance: self.this.clone(),
                    get,
                    set,
                });
                Some((Rc::clone(&call), call))
            }
            _ => None,
        }
    }

    /// Calls a member of the class table on this instance.
    fn call_member(
        &self,
        index: usize,
        arguments: &[Variant],
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        let defer_self = Dispatch::owned_handle(self);
        let previous = objthis.map(move |receiver| {
            let previous = receiver.defer_target();
            receiver.set_defer_target(defer_self);
            (receiver, previous)
        });
        let answer = match self.class.function(index) {
            MemberFn::Instance(call) | MemberFn::Refused(call) | MemberFn::Both(_, call) => {
                match self.payload.try_borrow_mut() {
                    Ok(mut payload) => call(&mut *payload, arguments, objthis),
                    Err(_) => Err(payload_busy()),
                }
            }
            MemberFn::InstanceProperty { .. }
            | MemberFn::InstancePropertyWithReceiver { .. }
            | MemberFn::ReceiverProperty { .. } => Err(ObjectError::NotImplemented),
            MemberFn::Finalizer => Ok(Variant::Void),
            MemberFn::Value(_)
            | MemberFn::ClassProperty { .. }
            | MemberFn::Static(_)
            | MemberFn::Receiver(_)
            | MemberFn::HiddenInstance(_)
            | MemberFn::ObjectInstance(_)
            | MemberFn::ObjectProperty { .. } => {
                self.class
                    .call_member(index, arguments, objthis.or(Some(self)))
            }
        };
        if let Some((receiver, previous)) = previous {
            receiver.set_defer_target(previous);
        }
        self.drain_deferred()?;
        answer
    }
}

impl<P: 'static> NativeObject for NativeInstance<P> {
    fn dispatch(&self) -> &dyn Dispatch {
        self
    }

    fn payload(&self) -> &dyn Any {
        &self.payload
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
        self.call_member(member, arguments, objthis)
    }
}

impl<P: 'static> Dispatch for NativeInstance<P> {
    fn defer(&self, call: DeferredCall) -> Result<(), ObjectError> {
        NativeInstance::defer(self, call)
    }

    fn property_pair(
        &self,
        name: &TjsString,
    ) -> Option<(Rc<dyn PropertyCall>, Rc<dyn PropertyCall>)> {
        let index = self.class.member(name)?;
        self.property_pair_for(index)
    }

    fn define_native_property(
        &self,
        name: &TjsString,
        value: Variant,
        getter: Rc<dyn PropertyCall>,
        setter: Rc<dyn PropertyCall>,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.members
            .define_property(name.clone(), value, Some(getter), Some(setter))
    }

    fn object_id(&self) -> Option<u64> {
        self.members.object_id()
    }

    fn mirror_generation(&self) -> Option<u64> {
        self.members.mirror_generation()
    }

    fn call_generation(&self) -> Option<u64> {
        self.members.call_generation()
    }

    fn is_host_proxy(&self) -> bool {
        self.members.is_host_proxy()
    }

    fn fallback(&self) -> Option<Rc<dyn Dispatch>> {
        self.members.fallback()
    }

    fn set_fallback(&self, fallback: Option<Rc<dyn Dispatch>>) {
        self.members.set_fallback(fallback);
    }

    fn mirror_changes(&self, generation: u64) -> Result<Option<MirrorChanges>, ObjectError> {
        self.members.mirror_changes(generation)
    }

    fn prop_get(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        let answer = self.members.prop_get(name, flags, objthis);
        self.drain_deferred()?;
        let receiver: Option<&dyn Dispatch> = match objthis {
            Some(receiver) => Some(receiver),
            None => Some(self),
        };
        answer.map(|value| crate::vm::runtime::object::bind_member_receiver(value, receiver))
    }

    fn prop_get_with(
        &self,
        site: Option<&crate::vm::runtime::cache::MemberSite>,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        let answer = self.members.prop_get_with(site, name, flags, objthis);
        self.drain_deferred()?;
        let receiver: Option<&dyn Dispatch> = match objthis {
            Some(receiver) => Some(receiver),
            None => Some(self),
        };
        answer.map(|value| crate::vm::runtime::object::bind_member_receiver(value, receiver))
    }

    fn prop_get_default(&self, objthis: Option<&dyn Dispatch>) -> Result<Variant, ObjectError> {
        self.members.prop_get_default(objthis)
    }

    fn prop_set_default(
        &self,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.members.prop_set_default(value, objthis)
    }

    fn is_property_object(&self) -> bool {
        self.members.is_property_object()
    }

    /// The member a named call reaches on this instance.
    ///
    /// A callable this instance's store holds answers with the receiver the
    /// store recorded for it, and the engine cannot name that receiver by
    /// itself: the class-named constructor member a subclass call reaches is
    /// the one such value. Only the instance's own member store is probed: a
    /// missing name is left to the call's member lookup, so the missing handler
    /// runs once for the call.
    fn rust_member(&self, name: &TjsString) -> Option<Variant> {
        let Ok(Some(value)) = self
            .members
            .read_own(name, MemberFlags::IGNORE_PROPERTY, None, None)
        else {
            return None;
        };
        let Variant::Object(closure) = &value else {
            return None;
        };
        closure.objthis()?;
        Some(value)
    }

    fn define_member(
        &self,
        name: &TjsString,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.members.define_member(name, value, objthis)
    }

    /// The handle this instance is held by, so a caller that only borrowed it
    /// can name it.
    fn owned_handle(&self) -> Option<Rc<dyn Dispatch>> {
        let this = self.this.upgrade()?;
        Some(this as Rc<dyn Dispatch>)
    }

    fn set_named_constructor(&self, construct: NamedConstructor) -> Result<(), ObjectError> {
        *self.named_constructor.borrow_mut() = Some(construct);
        Ok(())
    }

    fn named_constructor(&self) -> Option<NamedConstructor> {
        self.named_constructor.borrow().clone()
    }

    fn prop_set(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.members.prop_set(name, flags, value, objthis)?;
        self.drain_deferred()?;
        Ok(())
    }

    fn prop_set_through(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Option<Closure>, ObjectError> {
        let answer = self.members.prop_set_through(name, flags, value, objthis);
        self.drain_deferred()?;
        answer
    }

    fn prop_set_through_with(
        &self,
        site: Option<&crate::vm::runtime::cache::MemberSite>,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Option<Closure>, ObjectError> {
        let answer = self
            .members
            .prop_set_through_with(site, name, flags, value, objthis);
        self.drain_deferred()?;
        answer
    }

    fn delete_member(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.members.delete_member(name, flags, objthis)
    }

    fn enum_members(
        &self,
        flags: MemberFlags,
        callback: &mut dyn FnMut(&TjsString, u32, &Variant) -> bool,
    ) -> Result<(), ObjectError> {
        self.members.enum_members(flags, callback)
    }

    fn is_instance_of(
        &self,
        class: &TjsString,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<bool, ObjectError> {
        self.members.is_instance_of(class, objthis)
    }

    fn class_names(&self) -> Vec<TjsString> {
        self.members.class_names()
    }

    fn add_class_name(&self, name: &TjsString) -> Result<(), ObjectError> {
        self.members.add_class_name(name)
    }

    fn text_type(&self) -> Option<TjsString> {
        self.members.text_type()
    }

    fn set_object_type(&self, text: Option<TjsString>) -> Result<(), ObjectError> {
        self.members.set_object_type(text)
    }

    fn set_class_display(&self, name: &TjsString) -> Result<(), ObjectError> {
        self.members.set_class_display(name)
    }

    fn set_call_missing(&self) -> Result<(), ObjectError> {
        self.members.set_call_missing()
    }

    fn retain_base(&self, base: Rc<dyn Dispatch>) {
        self.members.retain_base(base);
    }

    fn is_valid(&self) -> bool {
        self.members.is_valid()
    }

    fn invalidate(&self) -> bool {
        if !self.members.is_valid() || self.invalidating.get() {
            return false;
        }
        self.invalidating.set(true);
        let hook = self.on_invalidate.borrow().as_ref().cloned();
        if let Some(hook) = hook {
            hook(&self.payload);
        }
        let changed = self.members.invalidate();
        self.invalidating.set(false);
        changed
    }

    fn calls_finalizer(&self) -> bool {
        self.members.calls_finalizer()
    }

    fn begin_invalidation(&self) -> bool {
        if self.finalizing.get() {
            return false;
        }
        self.finalizing.set(true);
        true
    }

    fn finish_invalidation(&self) {
        self.finalizing.set(false);
    }

    fn func_member(
        &self,
        name: &TjsString,
        objthis: Option<&dyn Dispatch>,
    ) -> Option<Result<Variant, ObjectError>> {
        self.members.func_member(name, objthis)
    }

    fn func_call(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        let answer = self.members.func_call(name, argv, objthis);
        self.drain_deferred()?;
        answer
    }

    fn func_call_with_caller(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
        caller: &mut dyn crate::vm::runtime::object::CallerFrame,
    ) -> Option<Result<Variant, ObjectError>> {
        let answer = self
            .members
            .func_call_with_caller(name, argv, objthis, caller);
        match answer {
            Some(answer) => {
                if let Err(error) = self.drain_deferred() {
                    return Some(Err(error));
                }
                Some(answer)
            }
            None => None,
        }
    }
}

/// Installs a class-named constructor that replaces a registered instance's
/// payload with one made from the arguments.
///
/// # Errors
///
/// The instance does not hold the member, or making the payload failed.
pub fn class_named_constructor<P: 'static>(
    class: &Rc<NativeClass>,
    receiver: &Rc<dyn Dispatch>,
    make: impl Fn(&[Variant]) -> Result<P, ObjectError> + 'static,
) -> Result<(), ObjectError> {
    if !class.class_name_is_default() {
        return Ok(());
    }
    let class = Rc::clone(class);
    class_named_member(class.name(), receiver, move |arguments, objthis| {
        let instance = class.instance_for_dispatch(objthis)?;
        let payload = instance
            .payload()
            .downcast_ref::<std::cell::RefCell<P>>()
            .ok_or(ObjectError::InvalidObject)?;
        *payload.borrow_mut() = make(arguments)?;
        Ok(Variant::Void)
    })
}

impl<P: 'static> Drop for NativeInstance<P> {
    fn drop(&mut self) {
        if let Some(cleanup) = self.on_drop.borrow_mut().take() {
            cleanup(&mut self.payload.borrow_mut());
        }
    }
}
