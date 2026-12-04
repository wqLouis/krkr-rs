//! Registration for native classes owned by the Rust runtime.
//!
//! A class is a name, a table of Rust members and, when it makes objects, a
//! Rust payload for each of them. The table is the only owner of a member's
//! implementation: the class object a script reads and the instances it makes
//! both look the member up in it. The class object itself is built by the one
//! dispatch in [`super::registry`], so a registered class and a builtin class
//! answer a script through the same rules.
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
use std::cell::{OnceCell, RefCell};
use std::rc::{Rc, Weak};

use super::registry::Class;
use super::registry::{class_named_member, empty_method, method, native_identity, refused_method};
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

/// Runs when a payload is dropped.
pub type DropHook<P> = Rc<dyn Fn(&mut P)>;

/// A script delivery recorded while a payload borrow is live.
pub type DeferredCall = Box<dyn FnOnce() -> Result<Variant, ObjectError>>;

use crate::vm::runtime::member::MemberMap;
use crate::vm::runtime::message::{self, TJS_ACCESS_DENIED};
use crate::vm::runtime::object::{
    CustomObject, Dispatch, MemberFlags, MirrorChanges, ObjectError, PropertyCall,
    invalid_object_context,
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
    /// A member a call reaches on the class or on any receiver.
    Static(Rc<StaticFn>),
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
    /// The instances made by this class, held weakly by identity.
    instances: RefCell<HashTable<u64, IndexedInstance>>,
    /// The construction a native base performs on a subclass receiver.
    base_construct: RefCell<Option<Rc<BaseConstructorFn>>>,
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
        Rc::new(Self {
            name,
            members: RefCell::new(MemberTable { entries, names }),
            state,
            construct,
            instances: RefCell::new(HashTable::new()),
            base_construct: RefCell::new(None),
        })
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
        let class = Rc::clone(self);
        let weak = Rc::downgrade(receiver);
        class_named_member(self.name, receiver, move |arguments, objthis| {
            let receiver = weak.upgrade().ok_or(ObjectError::InvalidObject)?;
            let key = objthis.unwrap_or(receiver.as_ref());
            let instance = class.instance_for_dispatch(Some(key))?;
            construct(arguments, &instance)
        })
    }

    /// Writes one native member onto a subclass receiver.
    ///
    /// A callable takes the subclass receiver, which is where a native member
    /// looks for the instance the base made.
    fn write_member_on(
        &self,
        receiver: &Rc<dyn Dispatch>,
        name: &TjsString,
        value: &Variant,
    ) -> Result<(), ObjectError> {
        let rebound = match value {
            Variant::Object(closure) => closure.object().cloned(),
            _ => None,
        };
        let value = match rebound {
            Some(object) => Variant::Object(Closure::with(Some(object), Some(Rc::clone(receiver)))),
            None => value.clone(),
        };
        receiver.prop_set(
            name,
            MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY,
            &value,
            Some(receiver.as_ref()),
        )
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
        let class = Rc::clone(self);
        if let Some(attached) = attached {
            receiver.retain_base(Rc::clone(&attached));
            for index in 0..self.member_count() {
                let raw_name = self.member_at(index);
                if raw_name == self.name {
                    continue;
                }
                let name = TjsString::from(raw_name);
                if let Some((getter, setter)) = attached.property_pair(&name) {
                    // A property is copied as its accessors, so the subclass
                    // receiver reads the array the base actually attached.
                    let raw = match attached.prop_get(
                        &name,
                        MemberFlags::IGNORE_PROPERTY,
                        Some(receiver.as_ref()),
                    ) {
                        Ok(value) => value,
                        Err(
                            ObjectError::MemberNotFound
                            | ObjectError::MemberMustExist
                            | ObjectError::CallNotServed,
                        ) => Variant::Void,
                        Err(error) => return Err(error),
                    };
                    receiver.define_native_property(
                        &name,
                        raw,
                        getter,
                        setter,
                        Some(receiver.as_ref()),
                    )?;
                    continue;
                }
                let answer = attached.prop_get(&name, MemberFlags::NONE, Some(receiver.as_ref()));
                let value = match answer {
                    Ok(value) => Some(value),
                    Err(
                        ObjectError::MemberNotFound
                        | ObjectError::MemberMustExist
                        | ObjectError::CallNotServed,
                    ) => class.get(index),
                    Err(error) => return Err(error),
                };
                if let Some(value) = value {
                    self.write_member_on(receiver, &name, &value)?;
                }
            }
        } else {
            for index in 0..self.member_count() {
                let name = TjsString::from(self.member_at(index));
                if let Some(value) = class.get(index) {
                    self.write_member_on(receiver, &name, &value)?;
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
        let mut table = self.members.borrow_mut();
        let key = TjsString::from(name);
        if let Some(&index) = table.names.get(&key) {
            table.entries[index].function = function;
            return index;
        }
        let index = table.entries.len();
        table.names.insert(key, index);
        table.entries.push(MemberEntry {
            name,
            function,
            identity: OnceCell::new(),
        });
        index
    }

    /// The number of members the class publishes.
    pub(crate) fn member_count(&self) -> usize {
        self.members.borrow().entries.len()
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

    /// The accessors of a class-level property by index.
    pub(crate) fn class_property(
        &self,
        index: usize,
    ) -> Option<(Rc<ClassPropertyGetter>, Option<Rc<ClassPropertySetter>>)> {
        match self.function(index) {
            MemberFn::ClassProperty { get, set } => Some((get, set)),
            _ => None,
        }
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
        if indexed.for_receiver
            || std::ptr::eq(
                instance.dispatch() as *const dyn Dispatch as *const (),
                receiver as *const dyn Dispatch as *const (),
            )
        {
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
            MemberFn::Static(call) | MemberFn::Both(call, _) => {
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
            MemberFn::Static(call) | MemberFn::Both(call, _) | MemberFn::HiddenInstance(call) => {
                call(self, arguments, objthis)
            }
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

impl Class for Rc<NativeClass> {
    type Member = usize;

    fn name(&self) -> &'static str {
        self.name
    }

    fn members(&self) -> Vec<(&'static str, Self::Member)> {
        (0..self.member_count())
            .map(|index| (self.member_at(index), index))
            .collect()
    }

    fn member_name(&self, member: Self::Member) -> &'static str {
        self.member_at(member)
    }

    fn get(&self, member: Self::Member) -> Option<Variant> {
        match self.function(member) {
            MemberFn::Value(value) => Some(value(self)),
            MemberFn::Static(call) | MemberFn::Both(call, _) => {
                let identity = self.identity(member);
                let call = Rc::clone(&call);
                let class = Rc::clone(self);
                Some(method(identity, move |arguments, objthis| {
                    call(&class, arguments, objthis)
                }))
            }
            MemberFn::Finalizer => Some(empty_method(self.identity(member))),
            MemberFn::Refused(_) | MemberFn::ObjectInstance(_) => {
                Some(refused_method(self.identity(member)))
            }
            MemberFn::ClassProperty { .. }
            | MemberFn::InstanceProperty { .. }
            | MemberFn::InstancePropertyWithReceiver { .. }
            | MemberFn::ObjectProperty { .. }
            | MemberFn::HiddenInstance(_)
            | MemberFn::Instance(_) => None,
        }
    }

    fn call(
        &self,
        member: Self::Member,
        arguments: &[Variant],
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.call_member(member, arguments, objthis)
    }

    fn needs_instance(&self, member: Self::Member) -> bool {
        (**self).needs_instance(member)
    }

    fn class_property(
        &self,
        member: Self::Member,
    ) -> Option<(Rc<ClassPropertyGetter>, Option<Rc<ClassPropertySetter>>)> {
        (**self).class_property(member)
    }

    fn static_call(&self, member: Self::Member) -> Option<(Rc<NativeClass>, Rc<StaticFn>)> {
        NativeClass::static_call(self, member)
    }

    fn instance_only_write(&self, member: Self::Member) -> ObjectError {
        match self.function(member) {
            MemberFn::ObjectProperty { write }
            | MemberFn::InstanceProperty { write, .. }
            | MemberFn::InstancePropertyWithReceiver { write, .. } => write(),
            _ => invalid_object_context(),
        }
    }

    fn construct(&self, arguments: &[Variant]) -> Result<Variant, ObjectError> {
        let construct = self.construct.as_ref().ok_or(ObjectError::CallNotServed)?;
        construct(self, arguments)
    }

    fn initialize_base(
        &self,
        receiver: &Rc<dyn Dispatch>,
        _arguments: &[Variant],
    ) -> Result<Variant, ObjectError> {
        self.initialize_base(receiver)
    }
}

/// The failure a write to a read-only instance property reports.
fn read_only_property() -> ObjectError {
    let text = message::format(TJS_ACCESS_DENIED, &[])
        .unwrap_or_else(|| String::from("Invalid operation for Read-only or Write-only property"));
    ObjectError::Engine(TjsString::from(text))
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
            None => (self.get)(&*instance.payload.borrow()),
            Some(value) => match &self.set {
                Some(set) => set(&mut *instance.payload.borrow_mut(), value),
                None => Err(read_only_property()),
            },
        }?;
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
            None => (self.get)(&*instance.payload.borrow(), receiver),
            Some(value) => match &self.set {
                Some(set) => set(&mut *instance.payload.borrow_mut(), value, receiver),
                None => Err(read_only_property()),
            },
        }?;
        instance.drain_deferred()?;
        Ok(answer)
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
    /// Script deliveries waiting for the payload borrow to end.
    deferred: RefCell<Vec<DeferredCall>>,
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
            deferred: RefCell::new(Vec::new()),
        });
        let object: Rc<dyn NativeObject> = instance.clone();
        class.index(&object);
        instance
    }

    /// Attaches cleanup once the instance's payload address is known.
    pub fn set_cleanup(&self, cleanup: Rc<dyn Fn(&mut P)>) {
        self.on_drop.replace(Some(cleanup));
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
            _ => None,
        }
    }

    /// The value a member read answers on this instance.
    fn member_value(
        &self,
        index: usize,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        let receiver = objthis.or(Some(self as &dyn Dispatch));
        let answer = match self.class.function(index) {
            MemberFn::InstanceProperty { get, .. } => match get(&*self.payload.borrow()) {
                Ok(value) => value,
                Err(error) => method(self.class.identity(index), move |_arguments, _objthis| {
                    Err(error.clone())
                }),
            },
            MemberFn::InstancePropertyWithReceiver { get, .. } => {
                match get(&*self.payload.borrow(), receiver) {
                    Ok(value) => value,
                    Err(error) => {
                        method(self.class.identity(index), move |_arguments, _objthis| {
                            Err(error.clone())
                        })
                    }
                }
            }
            MemberFn::Value(value) => value(&self.class),
            MemberFn::ClassProperty { get, .. } => get().unwrap_or(Variant::Void),
            MemberFn::Static(call) | MemberFn::Both(call, _) | MemberFn::HiddenInstance(call) => {
                let identity = self.class.identity(index);
                let call = Rc::clone(&call);
                let class = Rc::clone(&self.class);
                let this = self.this.clone();
                method(identity, move |arguments, objthis| {
                    let instance = this.upgrade().ok_or(ObjectError::InvalidObject)?;
                    call(&class, arguments, objthis.or(Some(instance.as_ref())))
                })
            }
            MemberFn::Instance(_)
            | MemberFn::Refused(_)
            | MemberFn::ObjectInstance(_)
            | MemberFn::ObjectProperty { .. }
            | MemberFn::Finalizer => {
                let identity = self.class.identity(index);
                let this = self.this.clone();
                method(identity, move |arguments, objthis| {
                    let instance = this.upgrade().ok_or(ObjectError::InvalidObject)?;
                    instance.call_member(index, arguments, objthis)
                })
            }
        };
        self.drain_deferred()?;
        Ok(answer)
    }

    /// Calls a member of the class table on this instance.
    fn call_member(
        &self,
        index: usize,
        arguments: &[Variant],
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        if !self.members.is_valid() {
            return Err(ObjectError::InvalidObject);
        }
        let answer = match self.class.function(index) {
            MemberFn::Instance(call) | MemberFn::Refused(call) | MemberFn::Both(_, call) => {
                call(&mut *self.payload.borrow_mut(), arguments, objthis)
            }
            MemberFn::InstanceProperty { .. } | MemberFn::InstancePropertyWithReceiver { .. } => {
                Err(ObjectError::NotImplemented)
            }
            MemberFn::Finalizer => Ok(Variant::Void),
            MemberFn::Value(_)
            | MemberFn::ClassProperty { .. }
            | MemberFn::Static(_)
            | MemberFn::HiddenInstance(_)
            | MemberFn::ObjectInstance(_)
            | MemberFn::ObjectProperty { .. } => {
                self.class
                    .call_member(index, arguments, objthis.or(Some(self)))
            }
        };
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

    fn object_id(&self) -> Option<u64> {
        self.members.object_id()
    }

    fn mirror_generation(&self) -> Option<u64> {
        self.members.mirror_generation()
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
        match self.members.prop_get(name, flags, objthis) {
            Ok(value) => return Ok(value),
            Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist) => {}
            Err(error) => return Err(error),
        }
        let Some(index) = self.class.member(name) else {
            return Err(ObjectError::MemberNotFound);
        };
        self.member_value(index, objthis)
    }

    /// The member a named call reaches on this instance.
    ///
    /// A callable this instance's store holds answers with the receiver the
    /// store recorded for it, and the engine cannot name that receiver by
    /// itself: the class-named constructor member a subclass call reaches is
    /// the one such value. A name the store does not hold is left to the class
    /// table and the anchor, which is what a member read already does.
    fn rust_member(&self, name: &TjsString) -> Option<Variant> {
        let value = match self
            .members
            .prop_get(name, MemberFlags::IGNORE_PROPERTY, None)
        {
            Ok(value) => value,
            Err(
                ObjectError::MemberNotFound
                | ObjectError::MemberMustExist
                | ObjectError::CallNotServed
                | ObjectError::InvalidType
                | ObjectError::ParameterCount
                | ObjectError::ArgumentOutOfRange
                | ObjectError::NotImplemented
                | ObjectError::InvalidObject
                | ObjectError::NoIdentity
                | ObjectError::NoCanonicalId
                | ObjectError::Engine(_),
            ) => return None,
        };
        let Variant::Object(closure) = &value else {
            return None;
        };
        closure.objthis()?;
        Some(value)
    }

    /// The handle this instance is held by, so a caller that only borrowed it
    /// can name it.
    fn owned_handle(&self) -> Option<Rc<dyn Dispatch>> {
        let this = self.this.upgrade()?;
        Some(this as Rc<dyn Dispatch>)
    }

    fn prop_set(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        if let Some(index) = self.class.member(name) {
            let receiver = objthis.or(Some(self as &dyn Dispatch));
            match self.class.function(index) {
                MemberFn::InstanceProperty { set: Some(set), .. } => {
                    set(&mut *self.payload.borrow_mut(), value)?;
                    self.drain_deferred()?;
                    return Ok(());
                }
                MemberFn::InstancePropertyWithReceiver { set: Some(set), .. } => {
                    set(&mut *self.payload.borrow_mut(), value, receiver)?;
                    self.drain_deferred()?;
                    return Ok(());
                }
                _ => {}
            }
        }
        self.members.prop_set(name, flags, value, objthis)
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
        let mut seen: Vec<TjsString> = Vec::new();
        let mut stopped = false;
        self.members
            .enum_members(flags, &mut |name, member_flags, value| {
                if name.eq_str(self.class.name) {
                    return true;
                }
                seen.push(name.clone());
                let keep = callback(name, member_flags, value);
                stopped = !keep;
                keep
            })?;
        if stopped {
            return Ok(());
        }
        for index in 0..self.class.member_count() {
            let name = TjsString::from(self.class.member_at(index));
            if seen.contains(&name) {
                continue;
            }
            let value = if flags.contains(MemberFlags::ENUM_NO_VALUE) {
                Variant::Void
            } else {
                self.member_value(index, None)?
            };
            if !callback(&name, 0, &value) {
                break;
            }
        }
        Ok(())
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

    fn is_valid(&self) -> bool {
        self.members.is_valid()
    }

    fn invalidate(&self) -> bool {
        self.members.invalidate()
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
        if let Some(answer) = self.members.func_member(name, objthis) {
            return answer;
        }
        let Some(index) = self.class.member(name) else {
            return Err(ObjectError::CallNotServed);
        };
        self.call_member(index, argv.unwrap_or(&[]), objthis)
    }

    fn create_new(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        if !name.is_empty() {
            return Err(ObjectError::CallNotServed);
        }
        let construct = self
            .class
            .construct
            .as_ref()
            .ok_or(ObjectError::CallNotServed)?;
        construct(&self.class, argv.unwrap_or(&[]))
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
