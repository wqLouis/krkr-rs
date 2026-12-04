//! The native classes the Rust side publishes, and the objects they make.
//!
//! A script reaches a native class through the global object. The global
//! handle answers the names registered here before it asks the engine, so a
//! name that would otherwise resolve to the engine's own class resolves to the
//! Rust one instead.
//!
//! Each class object is built from the member table of the module that owns the
//! class: the names, the arities and the rules stay in that table, and this
//! module only turns a table lookup into the callable value a script reads and
//! the call it makes. The members a class owns itself — its finalizer, its
//! constructor member, `Math.random`, `Math.RandomGenerator` and `RegExp.last`
//! — are added here because the module's table does not hold them.
//!
//! The class registry belongs to one global scope, so a read of a class name
//! answers the same class object every time and a class static such as
//! `RegExp.last` keeps its state for that scope. An instance the registry
//! makes is a Rust object with no engine id; a write of it to the global object
//! stays in the global handle's own store.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::{Rc, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use super::conversion_error;
use super::exception::{CLASS_NAME as EXCEPTION, Exception, ExceptionMember};
use super::regexp::{
    CLASS_NAME as REGEXP, LastMatch, RegExpMember, RegExpObject,
    access_denied as regexp_access_denied, object_error as regexp_error,
};
use super::seam::{
    self, ClassPropertyGetter, ClassPropertySetter, MemberFn, NativeClass, NativeObject,
    object_member, object_property,
};
use crate::vm::runtime::array::{ArrayMember, ArrayObject, CLASS_NAME as ARRAY};
use crate::vm::runtime::bridge::{CHandle, SharedGlobals};
use crate::vm::runtime::dictionary::{
    CLASS_NAME as DICTIONARY, Dictionary, DictionaryMember, DictionaryReceiver, identity,
};
use crate::vm::runtime::hash::HashTable;
use crate::vm::runtime::member::MemberMap;
use crate::vm::runtime::object::{
    CallerFrame, CustomObject, Dispatch, MemberFlags, ObjectError, invalid_object_context,
    next_object_id, property_object,
};
use crate::vm::runtime::string::TjsString;
use crate::vm::runtime::variant::{Closure, Target, Variant, VariantError};

/// The call a method value makes.
pub(super) type MethodCall =
    dyn Fn(&[Variant], Option<&dyn Dispatch>) -> Result<Variant, ObjectError>;

/// The failure a write to a read-only class property reports.
fn read_only_property() -> ObjectError {
    let text =
        crate::vm::runtime::message::format(crate::vm::runtime::message::TJS_ACCESS_DENIED, &[])
            .unwrap_or_else(|| {
                String::from("Invalid operation for Read-only or Write-only property")
            });
    ObjectError::Engine(TjsString::from(text))
}

/// One class the registry publishes: its global spelling, its table and its object.
struct PublishedClass {
    /// The spelling the class is listed under.
    name: &'static str,
    /// The member table the class object reads.
    class: Rc<NativeClass>,
    /// The class object.
    object: Rc<ClassObject<Rc<NativeClass>>>,
    /// Cached script value for the class object so repeated reads share one
    /// closure handle without allocating per lookup.
    value: Variant,
}

impl PublishedClass {
    /// The class object as the dispatch value a script reads.
    fn dispatch(&self) -> Rc<dyn Dispatch> {
        let object: Rc<ClassObject<Rc<NativeClass>>> = Rc::clone(&self.object);
        object
    }
}

/// The classes the Rust side publishes, by the global name each is read from.
///
/// One registry belongs to one global scope. Its classes are made once, so a
/// name answers one object for the life of the scope.
pub struct NativeRegistry {
    /// The class objects, by the name the global object publishes them under.
    classes: HashTable<TjsString, PublishedClass>,
}

/// The class object a name resolves to, for a class just registered.
fn registered_object(registry: &NativeRegistry, name: &str) -> Rc<dyn Dispatch> {
    let Variant::Object(closure) = registry
        .get(&TjsString::from(name))
        .expect("the class was just registered")
    else {
        panic!("a class object is an object value");
    };
    Rc::clone(closure.object().expect("the class object is present"))
}

impl NativeRegistry {
    /// The classes a global scope publishes, with no engine class behind them.
    pub fn new() -> Self {
        Self::over(None)
    }

    /// The classes a global scope publishes, with `fallback` as the engine's
    /// global object.
    ///
    /// A class object asks the engine's class of its own name for a member it
    /// does not publish, so a member the host attached to the engine's class
    /// stays reachable when the Rust class answers the name first.
    pub fn over(fallback: Option<Rc<CHandle>>) -> Self {
        let engine_backed = fallback.is_some();
        let last = Rc::new(LastMatch::default());

        let mut registry = Self {
            classes: HashTable::new(),
        };
        registry.register_table(dictionary_class(), fallback.clone());
        // An engine-backed global keeps the engine's array class: the array a
        // script builds is the array a native reads, so both are one object.
        // A global with no engine behind it publishes the Rust class, because
        // an array literal is compiled as `new Array()` and nothing else would
        // answer that construction.
        if !engine_backed {
            registry.register_table(array_class(), None);
        }
        registry.register_table(exception_class(), fallback.clone());
        registry.register_table(regexp_class(last), fallback.clone());
        registry.register_table(super::random::class(), fallback.clone());
        let generator = registered_object(&registry, super::random::CLASS_NAME);
        registry.register_table(
            super::math::class(generator, clock_word()),
            fallback.clone(),
        );
        registry.register_table(
            super::date::class(system_offset().map_err(|_| ObjectError::CallNotServed)),
            fallback,
        );
        registry
    }

    /// Publishes a class built from a Rust member table.
    ///
    /// The table owns the member implementations. The class object is the same
    /// kind of object the fixed classes use: a script reads and calls it through
    /// one dispatch, and its instances carry their payloads in Rust.
    pub(crate) fn register_table(&mut self, class: Rc<NativeClass>, fallback: Option<Rc<CHandle>>) {
        let name = class.name();
        let object = class_object(Rc::clone(&class), fallback);
        let dispatch: Rc<dyn Dispatch> = Rc::clone(&object) as Rc<dyn Dispatch>;
        let value = class_value(dispatch);
        self.classes.insert(
            TjsString::from(name),
            PublishedClass {
                name,
                object,
                class,
                value,
            },
        );
    }

    /// Adds one member to a class this registry already publishes.
    ///
    /// The class table and the class object are updated together, so a read,
    /// a call and a member walk all resolve the same implementation.
    ///
    /// # Errors
    ///
    /// The name is not a class this registry publishes.
    pub fn add_member(
        &self,
        class_name: &str,
        name: &'static str,
        function: MemberFn,
    ) -> Result<(), ObjectError> {
        let Some(published) = self.classes.get(&TjsString::from(class_name)) else {
            return Err(ObjectError::MemberNotFound);
        };
        let index = published.class.add_member(name, function);
        published.object.add_member(TjsString::from(name), index);
        Ok(())
    }

    /// Publishes a registered class to the engine's global object.
    ///
    /// This is an adapter for the one side of the crossing that is still an
    /// engine: the value written there is the class object above, mirrored into
    /// a value the engine's own scripts can read and call. Nothing is copied
    /// out of the Rust member table. The adapter is deleted with the engine's
    /// global executor, when every script reads the registry's object directly.
    ///
    /// # Errors
    ///
    /// The name is not registered, the engine refused the read or the write,
    /// or the class object could not be published as an engine value.
    pub fn publish(&self, name: &str, fallback: &Rc<CHandle>) -> Result<(), ObjectError> {
        let key = TjsString::from(name);
        let Some(class) = self.classes.get(&key) else {
            return Err(ObjectError::MemberNotFound);
        };
        match fallback.prop_get(
            &key,
            MemberFlags::MUST_EXIST | MemberFlags::IGNORE_PROPERTY,
            None,
        ) {
            Ok(_) => Ok(()),
            Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist) => {
                // The compiled executor publishes classes as callable values:
                // a `new X()` there reaches this view's construction, while
                // the Rust executor reads the class object from the registry.
                // The view is held by the published function after the scope
                // that made it is gone, so it keeps that scope alive.
                let view: Rc<dyn Dispatch> = Rc::new(NativeMemberView {
                    owner: class.name,
                    name: class.name,
                    inner: class.dispatch(),
                    callable: true,
                    scope: Some(fallback.scope()?),
                });
                fallback.project_member(&key, &class_value(view))
            }
            Err(error) => Err(error),
        }
    }

    /// The class object the global name denotes, when it denotes one.
    #[inline]
    pub fn get(&self, name: &TjsString) -> Option<Variant> {
        self.classes.get(name).map(|class| class.value.clone())
    }

    /// Whether the global name denotes a class this registry publishes.
    pub fn contains(&self, name: &TjsString) -> bool {
        self.classes.get(name).is_some()
    }

    /// The names the registry publishes.
    pub fn names(&self) -> impl Iterator<Item = &'static str> + '_ {
        let mut names: Vec<&'static str> =
            self.classes.iter().map(|(_, class)| class.name).collect();
        names.sort_unstable();
        names.into_iter()
    }
}

impl Default for NativeRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Adds one member to a class this scope's globals publish.
///
/// The class object and its table belong to the engine's registry, so the
/// publication resolves there and needs no script scope: the class object a
/// script reads and every instance it makes read the new member from the
/// table.
///
/// # Errors
///
/// The scope is not bound to a class registry, or the class name is not
/// published.
pub fn add_member(
    globals: &SharedGlobals,
    class_name: &str,
    name: &'static str,
    function: MemberFn,
) -> Result<(), ObjectError> {
    let registry = globals.registry().ok_or_else(|| {
        ObjectError::Engine(TjsString::from("the class registry is not attached"))
    })?;
    registry.borrow().add_member(class_name, name, function)
}

/// A class object: the members a class publishes and the instances it makes.
struct ClassObject<C: Class> {
    /// The name the class object answers for.
    name: TjsString,
    /// The type text carried by the class-named constructor member.
    constructor: TjsString,
    /// The class's own rules.
    class: C,
    /// The members the class publishes, by name.
    ///
    /// One entry answers both whether the class object publishes a name and
    /// which rule implements it, so a read and a call resolve the name once.
    names: RefCell<MemberMap<C::Member>>,
    /// Generation bumped whenever a member is added to `names`.
    names_generation: Cell<u64>,
    /// Members a script added to the class object, and the object's class
    /// names.
    members: CustomObject,
    /// The engine's global object, asked for the class of this name.
    fallback: Option<Rc<CHandle>>,
    /// The engine's class object, once it has been resolved.
    engine: RefCell<Option<Rc<dyn Dispatch>>>,
}

/// The rules one class contributes to its class object.
pub(super) trait Class {
    /// The rule a published member maps to.
    type Member: Copy + 'static;

    /// The name the class object carries.
    fn name(&self) -> &'static str;

    /// The members the class object publishes, with the rule behind each.
    fn members(&self) -> Vec<(&'static str, Self::Member)>;

    /// The name a published member is read under.
    fn member_name(&self, member: Self::Member) -> &'static str;

    /// The value a member read answers, when the class publishes the member.
    fn get(&self, member: Self::Member) -> Option<Variant>;

    /// The accessors of a class-level property, when the member is one.
    fn class_property(
        &self,
        _member: Self::Member,
    ) -> Option<(Rc<ClassPropertyGetter>, Option<Rc<ClassPropertySetter>>)> {
        None
    }

    /// Calls the member `member`.
    fn call(
        &self,
        member: Self::Member,
        arguments: &[Variant],
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError>;

    /// Whether a member is an instance value a read on the class object cannot
    /// reach.
    fn needs_instance(&self, _member: Self::Member) -> bool {
        false
    }

    /// Resolves a direct static native call handle when the member is a static
    /// class method that needs no instance.
    fn static_call(&self, _member: Self::Member) -> Option<(Rc<NativeClass>, Rc<seam::StaticFn>)> {
        None
    }

    /// The failure a write to an instance value on the class object gives.
    fn instance_only_write(&self, _member: Self::Member) -> ObjectError {
        invalid_object_context()
    }

    /// Constructs an instance.
    fn construct(&self, _arguments: &[Variant]) -> Result<Variant, ObjectError> {
        Err(ObjectError::CallNotServed)
    }

    /// Initializes this native base on a subclass receiver without an engine
    /// class behind it.
    fn initialize_base(
        &self,
        _receiver: &Rc<dyn Dispatch>,
        _arguments: &[Variant],
    ) -> Result<Variant, ObjectError> {
        Err(ObjectError::CallNotServed)
    }
}

/// A class object over one class's rules.
fn class_object<T: Class + 'static>(class: T, fallback: Option<Rc<CHandle>>) -> Rc<ClassObject<T>> {
    let name = TjsString::from(class.name());
    let mut names = MemberMap::new();
    for (member, rule) in class.members() {
        names.insert(TjsString::from(member), rule);
    }
    let constructor = native_identity(class.name(), class.name());
    Rc::new(ClassObject {
        name: name.clone(),
        constructor,
        names: RefCell::new(names),
        names_generation: Cell::new(0),
        class,
        members: CustomObject::new([name]),
        fallback,
        engine: RefCell::new(None),
    })
}

impl<C: Class + 'static> ClassObject<C> {
    /// Publishes a member added to the class after this object was built.
    fn add_member(&self, name: TjsString, rule: C::Member) {
        self.names.borrow_mut().insert(name, rule);
        self.names_generation
            .set(self.names_generation.get().wrapping_add(1));
    }

    /// Calls the engine's native base initialization, adding the class name to
    /// the receiver it was handed.
    fn base_call(
        &self,
        engine: &Rc<dyn Dispatch>,
        receiver: Option<&dyn Dispatch>,
        argv: Option<&[Variant]>,
    ) -> Result<Variant, ObjectError> {
        let answer = engine.func_call(&TjsString::new(), argv, receiver)?;
        if let Some(receiver) = receiver
            && !receiver.class_names().contains(&self.name)
        {
            receiver.add_class_name(&self.name)?;
        }
        Ok(answer)
    }

    /// Initializes a native base class on a receiver that carries the engine's
    /// native instance, and installs the class-named constructor bound to that
    /// receiver so a base's class name in a subclass body reaches it.
    fn initialize_base(
        &self,
        receiver: &Rc<dyn Dispatch>,
        argv: Option<&[Variant]>,
    ) -> Result<Variant, ObjectError> {
        let Some(engine) = self.engine_class()? else {
            return self.class.initialize_base(receiver, argv.unwrap_or(&[]));
        };
        let answer = self.base_call(&engine, Some(receiver.as_ref()), argv)?;
        let class = self.name.clone();
        let weak = Rc::downgrade(receiver);
        let call = move |arguments: &[Variant], objthis: Option<&dyn Dispatch>| {
            let receiver = weak.upgrade().ok_or(ObjectError::InvalidObject)?;
            let constructor = engine.prop_get(
                &class,
                MemberFlags::MUST_EXIST | MemberFlags::IGNORE_PROPERTY,
                objthis.or(Some(receiver.as_ref())),
            )?;
            let Variant::Object(closure) = constructor else {
                return Err(ObjectError::CallNotServed);
            };
            let object = closure.object().ok_or(ObjectError::InvalidObject)?;
            let reached = closure
                .objthis()
                .map(|handle| &**handle)
                .or(Some(receiver.as_ref()));
            object.func_call(&TjsString::new(), Some(arguments), reached)
        };
        let value = class_named_value_named(self.name.clone(), receiver, call);
        receiver.prop_set(
            &self.name,
            MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY,
            &value,
            Some(receiver.as_ref()),
        )?;
        Ok(answer)
    }

    /// The engine's class object of this name, once it is needed.
    ///
    /// The engine's global object is the one source of the class: a global
    /// without one answers nothing, and the class then has no fallback.
    fn engine_class(&self) -> Result<Option<Rc<dyn Dispatch>>, ObjectError> {
        if let Some(engine) = self.engine.borrow().as_ref() {
            return Ok(Some(Rc::clone(engine)));
        }
        let Some(fallback) = self.fallback.as_ref() else {
            return Ok(None);
        };
        let engine = match fallback.prop_get(&self.name, MemberFlags::NONE, None) {
            Ok(Variant::Object(closure)) => match closure.object() {
                Some(engine) => Rc::clone(engine),
                None => return Ok(None),
            },
            Ok(
                Variant::Void
                | Variant::Integer(_)
                | Variant::Real(_)
                | Variant::String(_)
                | Variant::Octet(_),
            ) => return Ok(None),
            Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist) => return Ok(None),
            Err(error) => return Err(error),
        };
        *self.engine.borrow_mut() = Some(Rc::clone(&engine));
        Ok(Some(engine))
    }

    /// Whether the Rust class object itself publishes `name`.
    fn publishes(&self, name: &TjsString) -> bool {
        name == &self.name || self.names.borrow().get(name).is_some()
    }

    /// Whether a script has already written `name` onto this class object.
    fn holds(&self, name: &TjsString) -> bool {
        self.members
            .prop_get(
                name,
                MemberFlags::MUST_EXIST | MemberFlags::IGNORE_PROPERTY,
                None,
            )
            .is_ok()
    }
}

impl<C: Class + 'static> Dispatch for ClassObject<C> {
    fn object_id(&self) -> Option<u64> {
        self.members.object_id()
    }

    fn mirror_generation(&self) -> Option<u64> {
        self.members.mirror_generation()
    }

    #[inline]
    fn call_generation(&self) -> Option<u64> {
        let member_gen = self.members.call_generation()?;
        Some(member_gen.wrapping_add(self.names_generation.get()))
    }

    fn static_native_call(
        &self,
        name: &TjsString,
    ) -> Option<(Rc<NativeClass>, Rc<seam::StaticFn>)> {
        if name.is_empty() || name == &self.name || !self.members.is_valid() {
            return None;
        }
        if !self.members.is_empty() && self.members.func_member(name, None).is_some() {
            return None;
        }
        let member = self.names.borrow().get(name).copied()?;
        if self.class.needs_instance(member) {
            return None;
        }
        self.class.static_call(member)
    }

    fn mirror_changes(
        &self,
        generation: u64,
    ) -> Result<Option<(u64, Vec<(TjsString, Variant)>)>, ObjectError> {
        self.members.mirror_changes(generation)
    }

    fn prop_get(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        // A class property is read through its getter even when the class
        // object's own store holds a value of that name.
        if let Some(member) = self.names.borrow().get(name).copied()
            && let Some((get, _)) = self.class.class_property(member)
        {
            return get().map(|value| {
                named_native_value(self.class.name(), self.class.member_name(member), value)
            });
        }
        match self.members.prop_get(name, flags, objthis) {
            Ok(value) => return Ok(value),
            Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist) => {}
            Err(error) => return Err(error),
        }
        if name == &self.name {
            return Ok(refused_method(self.constructor.clone()));
        }
        if let Some(member) = self.names.borrow().get(name).copied() {
            let member_name = self.class.member_name(member);
            return match self.class.get(member) {
                Some(value) => Ok(named_native_value(self.class.name(), member_name, value)),
                None if self.class.needs_instance(member) => Err(invalid_object_context()),
                None => Err(ObjectError::MemberNotFound),
            };
        }
        match self.engine_class()? {
            Some(engine) => engine.prop_get(name, flags, objthis),
            None => Err(ObjectError::MemberNotFound),
        }
    }

    fn prop_set_through(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Option<Closure>, ObjectError> {
        if let Some(member) = self.names.borrow().get(name).copied()
            && self.class.class_property(member).is_some()
        {
            return self.prop_set(name, flags, value, objthis).map(|()| None);
        }
        if let Some(member) = self.names.borrow().get(name).copied()
            && self.class.needs_instance(member)
            && !self.holds(name)
        {
            return Err(self.class.instance_only_write(member));
        }
        if !flags.contains(MemberFlags::IGNORE_PROPERTY) {
            match self.prop_get(name, MemberFlags::IGNORE_PROPERTY, objthis) {
                Ok(held) => {
                    if let Some(property) = property_object(&held) {
                        return Ok(Some(property.clone()));
                    }
                }
                Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist) => {}
                Err(error) => return Err(error),
            }
        }
        self.prop_set(name, flags, value, objthis).map(|()| None)
    }

    fn prop_set(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        if let Some(member) = self.names.borrow().get(name).copied()
            && let Some((_, set)) = self.class.class_property(member)
        {
            return match set {
                Some(set) => set(value).map(|_| ()),
                None => Err(read_only_property()),
            };
        }
        if !self.publishes(name)
            && !self.holds(name)
            && let Some(engine) = self.engine_class()?
        {
            return engine.prop_set(name, flags, value, objthis);
        }
        self.members.prop_set(name, flags, value, objthis)
    }

    fn delete_member(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        if !self.publishes(name)
            && !self.holds(name)
            && let Some(engine) = self.engine_class()?
        {
            return engine.delete_member(name, flags, objthis);
        }
        self.members.delete_member(name, flags, objthis)
    }

    fn enum_members(
        &self,
        flags: MemberFlags,
        callback: &mut dyn FnMut(&TjsString, u32, &Variant) -> bool,
    ) -> Result<(), ObjectError> {
        let mut seen: MemberMap<()> = MemberMap::new();
        let mut stopped = false;
        self.members
            .enum_members(flags, &mut |name, member_flags, value| {
                seen.insert(name.clone(), ());
                let keep = callback(name, member_flags, value);
                stopped = !keep;
                keep
            })?;
        if stopped {
            return Ok(());
        }
        for (name, member) in self.names.borrow().iter() {
            if seen.get(name).is_some() {
                continue;
            }
            let value = if flags.contains(MemberFlags::ENUM_NO_VALUE) {
                Variant::Void
            } else {
                let value = match self.class.class_property(*member) {
                    Some((get, _)) => get()?,
                    None => self.class.get(*member).unwrap_or(Variant::Void),
                };
                named_native_value(self.class.name(), self.class.member_name(*member), value)
            };
            if !callback(name, 0, &value) {
                return Ok(());
            }
        }
        // The class-name constructor is a member of the class object, so a
        // member walk publishes it even though the module's table does not
        // list it.
        let class_name = &self.name;
        if seen.get(class_name).is_none() {
            let value = if flags.contains(MemberFlags::ENUM_NO_VALUE) {
                Variant::Void
            } else {
                refused_method(self.constructor.clone())
            };
            if !callback(class_name, 0, &value) {
                return Ok(());
            }
            seen.insert(class_name.clone(), ());
        }
        if let Some(engine) = self.engine_class()? {
            engine.enum_members(flags, &mut |name, member_flags, value| {
                if seen.get(name).is_some() {
                    return true;
                }
                seen.insert(name.clone(), ());
                callback(name, member_flags, value)
            })?;
        }
        Ok(())
    }

    fn is_instance_of(
        &self,
        class: &TjsString,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<bool, ObjectError> {
        if self.members.is_instance_of(class, objthis)? {
            return Ok(true);
        }
        Ok(class.eq_str("Class"))
    }

    fn class_names(&self) -> Vec<TjsString> {
        self.members.class_names()
    }

    fn text_type(&self) -> Option<TjsString> {
        Some(TjsString::from(format!("(native class) {}", self.name)))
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

    fn func_call(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        if name.is_empty() {
            // A class body calls its base with the new instance as receiver.
            return match self.engine_class()? {
                Some(engine) => self.base_call(&engine, objthis, argv),
                None => {
                    // A receiver means the call initializes a subclass, not
                    // that it constructs a new instance of this class.
                    let receiver = objthis.filter(|object| {
                        !std::ptr::eq(
                            *object as *const dyn Dispatch as *const (),
                            self as *const Self as *const (),
                        )
                    });
                    if let Some(receiver) = receiver.and_then(Dispatch::owned_handle) {
                        return self.initialize_base(&receiver, argv);
                    }
                    self.class.construct(argv.unwrap_or(&[]))
                }
            };
        }
        if name == &self.name {
            let receiver = objthis.filter(|object| {
                !std::ptr::eq(
                    *object as *const dyn Dispatch as *const (),
                    self as *const Self as *const (),
                )
            });
            if let Some(receiver) = receiver.and_then(Dispatch::owned_handle) {
                self.initialize_base(&receiver, argv)?;
                return receiver.func_call(name, argv, Some(&*receiver));
            }
            return Err(ObjectError::CallNotServed);
        }
        if !self.members.is_empty()
            && let Some(answer) = self.members.func_member(name, objthis)
        {
            let stored = answer?;
            return call_value(&stored, &TjsString::new(), argv.unwrap_or(&[]));
        }
        if let Some(member) = self.names.borrow().get(name).copied() {
            // The table says whether this member needs an instance. The class
            // object is not one of its own instances, so an instance member
            // reaches the call with no receiver and answers the same refusal
            // as a read through the class object. A static keeps the receiver
            // the caller gave it.
            if self.class.needs_instance(member) {
                let receiver = objthis.filter(|object| {
                    !std::ptr::eq(
                        *object as *const dyn Dispatch as *const (),
                        self as *const Self as *const (),
                    )
                });
                let Some(receiver) = receiver else {
                    return Err(invalid_object_context());
                };
                return self.class.call(member, argv.unwrap_or(&[]), Some(receiver));
            }
            return self.class.call(member, argv.unwrap_or(&[]), objthis);
        }
        let Some(engine) = self.engine_class()? else {
            return Err(ObjectError::CallNotServed);
        };
        let receiver = objthis.or(Some(engine.as_ref()));
        engine.func_call(name, argv, receiver)
    }

    fn func_call_with_caller(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
        caller: &mut dyn CallerFrame,
    ) -> Option<Result<Variant, ObjectError>> {
        // A named call needs nothing from the caller, so it is answered here
        // instead of being handed back for a second dispatch.
        if !name.is_empty() {
            return Some(self.func_call(name, argv, objthis));
        }
        let Some(receiver) = caller.receiver() else {
            return Some(self.func_call(name, argv, objthis));
        };
        if self.name.eq_str(DICTIONARY) {
            // A script subclass of this class carries the class name
            // but gets no native dictionary instance and no
            // class-named constructor on the new object.
            if !receiver.class_names().contains(&self.name) {
                return Some(receiver.add_class_name(&self.name).map(|()| Variant::Void));
            }
            Some(Ok(Variant::Void))
        } else {
            Some(self.initialize_base(receiver, argv))
        }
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
        self.class.construct(argv.unwrap_or(&[]))
    }
}

/// The exception class, registered from a Rust member table.
fn exception_class() -> Rc<NativeClass> {
    let members: Vec<(&'static str, seam::MemberFn)> = ExceptionMember::ALL
        .iter()
        .filter(|member| member.is_class_member())
        .map(|&member| (member.name(), seam::finalizer()))
        .collect();
    let class = NativeClass::new(
        EXCEPTION,
        Rc::new(()),
        members,
        Some(Rc::new(|_class, arguments| {
            let value = Exception::new(arguments).object()?;
            let Variant::Object(closure) = value else {
                return Err(ObjectError::InvalidType);
            };
            let inner = closure.object().ok_or(ObjectError::CallNotServed)?.clone();
            let weak = Rc::downgrade(&inner);
            let named = class_named_value(EXCEPTION, &inner, move |arguments, _objthis| {
                let exception = Exception::new(arguments);
                let object = weak.upgrade().ok_or(ObjectError::InvalidObject)?;
                let receiver: &dyn Dispatch = object.as_ref();
                for (member, value) in [
                    (ExceptionMember::Message, exception.message.clone()),
                    (ExceptionMember::Trace, exception.trace.clone()),
                ] {
                    object.prop_set(
                        &TjsString::from(member.name()),
                        MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY,
                        &value,
                        Some(receiver),
                    )?;
                }
                Ok(Variant::Void)
            });
            let object: Rc<dyn Dispatch> = Rc::new(ExceptionInstance {
                name: TjsString::from(EXCEPTION),
                inner,
                named,
            });
            Ok(object_value(object))
        })),
    );
    class.set_base_constructor(|_class, receiver| {
        let weak = Rc::downgrade(receiver);
        class_named_member(EXCEPTION, receiver, move |arguments, _objthis| {
            let exception = Exception::new(arguments);
            let receiver = weak.upgrade().ok_or(ObjectError::InvalidObject)?;
            for (member, value) in [
                (ExceptionMember::Message, exception.message.clone()),
                (ExceptionMember::Trace, exception.trace.clone()),
            ] {
                receiver.prop_set(
                    &TjsString::from(member.name()),
                    MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY,
                    &value,
                    Some(receiver.as_ref()),
                )?;
            }
            Ok(Variant::Void)
        })?;
        Ok(None)
    });
    class
}

/// An exception instance with the constructor member its class gives it.
///
/// The member is answered beside the instance's own store, so adding it does
/// not change where the store enumerates its existing members.
struct ExceptionInstance {
    /// The class name the constructor member answers.
    name: TjsString,
    /// The exception's own members.
    inner: Rc<dyn Dispatch>,
    /// The constructor member carried by this instance.
    named: Variant,
}

impl Dispatch for ExceptionInstance {
    fn object_id(&self) -> Option<u64> {
        self.inner.object_id()
    }

    fn mirror_generation(&self) -> Option<u64> {
        self.inner.mirror_generation()
    }

    fn mirror_changes(
        &self,
        generation: u64,
    ) -> Result<Option<(u64, Vec<(TjsString, Variant)>)>, ObjectError> {
        self.inner.mirror_changes(generation)
    }

    fn prop_get(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        if name == &self.name {
            return Ok(self.named.clone());
        }
        self.inner.prop_get(name, flags, objthis)
    }

    fn prop_set(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.inner.prop_set(name, flags, value, objthis)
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

    fn add_class_name(&self, name: &TjsString) -> Result<(), ObjectError> {
        self.inner.add_class_name(name)
    }

    fn is_valid(&self) -> bool {
        self.inner.is_valid()
    }

    fn invalidate(&self) -> bool {
        self.inner.invalidate()
    }

    fn func_member(
        &self,
        name: &TjsString,
        objthis: Option<&dyn Dispatch>,
    ) -> Option<Result<Variant, ObjectError>> {
        self.inner.func_member(name, objthis)
    }

    fn func_call(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.inner.func_call(name, argv, objthis)
    }
}

/// The regular-expression class, registered from a Rust member table.
///
/// The nine last-match statics are one state in this registry. An instance
/// records the object a script holds, so a comparison against the static
/// answers equal by identity.
struct RegExpClassState {
    /// The value a read of `last` answers.
    last: Rc<LastMatch>,
}

fn regexp_class(last: Rc<LastMatch>) -> Rc<NativeClass> {
    let mut table: Vec<(&'static str, seam::MemberFn)> = Vec::new();
    for &member in RegExpMember::ALL {
        let function = match member {
            RegExpMember::Last => {
                seam::value(move |class| class.state::<RegExpClassState>().last.read())
            }
            RegExpMember::Finalize => seam::finalizer(),
            RegExpMember::Matches
            | RegExpMember::Start
            | RegExpMember::Index
            | RegExpMember::LastIndex
            | RegExpMember::Input
            | RegExpMember::LastMatch
            | RegExpMember::LastParen
            | RegExpMember::LeftContext
            | RegExpMember::RightContext => object_property(if member.is_writable() {
                invalid_object_context
            } else {
                regexp_access_denied
            }),
            _ => object_member(move |object: &RegExpObject, arguments, objthis| {
                object.func_call(&TjsString::from(member.name()), Some(arguments), objthis)
            }),
        };
        table.push((member.name(), function));
    }
    let class = NativeClass::new(
        REGEXP,
        Rc::new(RegExpClassState { last }),
        table,
        Some(Rc::new(|class, arguments| {
            let last = Rc::clone(&class.state::<RegExpClassState>().last);
            let object = RegExpObject::new_with_last(arguments, Rc::downgrade(&last))
                .map_err(regexp_error)?;
            let instance: Rc<dyn NativeObject> = object.clone();
            class.index_instance(&instance);
            let receiver: Rc<dyn Dispatch> = object;
            let class = Rc::clone(class);
            class_named_member(REGEXP, &receiver, move |arguments, objthis| {
                let instance = class.instance_for_dispatch(objthis)?;
                let object = instance
                    .any()
                    .downcast_ref::<RegExpObject>()
                    .ok_or(ObjectError::InvalidObject)?;
                object
                    .state_mut()
                    .compile(arguments)
                    .map(|()| Variant::Void)
                    .map_err(regexp_error)
            })?;
            Ok(object_value(receiver))
        })),
    );
    class.set_base_constructor(|class, receiver| {
        let last = Rc::clone(&class.state::<RegExpClassState>().last);
        let object =
            RegExpObject::new_with_last(&[], Rc::downgrade(&last)).map_err(regexp_error)?;
        let native: Rc<dyn NativeObject> = object.clone();
        class.index_for(receiver.as_ref(), &native);
        class.install_named_constructor(receiver, |arguments, instance| {
            let object = instance
                .any()
                .downcast_ref::<RegExpObject>()
                .ok_or(ObjectError::InvalidObject)?;
            object
                .state_mut()
                .compile(arguments)
                .map(|()| Variant::Void)
                .map_err(regexp_error)
        })?;
        Ok(Some(object))
    });
    class
}

fn dictionary_class() -> Rc<NativeClass> {
    let instances: Rc<RefCell<Vec<Weak<Dictionary>>>> = Rc::new(RefCell::new(Vec::new()));
    let table: Vec<(&'static str, seam::MemberFn)> = DictionaryMember::all()
        .map(|member| {
            let held = Rc::clone(&instances);
            (
                member.name(),
                seam::static_member(move |_class, arguments, objthis| {
                    dictionary_member_call(member, arguments, objthis, &held)
                }),
            )
        })
        .collect();
    NativeClass::new(
        DICTIONARY,
        Rc::new(instances.clone()),
        table,
        Some(Rc::new(move |_class, _arguments| {
            let dictionary = Rc::new(Dictionary::new());
            {
                let mut held = instances.borrow_mut();
                held.retain(|weak| weak.strong_count() > 0);
                held.push(Rc::downgrade(&dictionary));
            }
            let object: Rc<dyn Dispatch> = dictionary;
            Ok(object_value(object))
        })),
    )
}

/// The dictionary member a class static runs.
///
/// A receiver that carries the class name but has no dictionary instance made
/// by this class is reported as an invalid object. A script subclass of the
/// native class carries the name without the instance: its validity as a
/// script object is a different question.
fn dictionary_member_call(
    member: DictionaryMember,
    arguments: &[Variant],
    objthis: Option<&dyn Dispatch>,
    instances: &RefCell<Vec<Weak<Dictionary>>>,
) -> Result<Variant, ObjectError> {
    match dictionary_receiver(instances, objthis) {
        Some(receiver) => member.call(arguments, Some(&receiver)),
        // A failed instance lookup is one of this member's own argument
        // rules: it runs its name and mode validation without a receiver.
        None if member == DictionaryMember::LoadStruct => member.call(arguments, None),
        None => Err(dictionary_instance_failure(objthis)),
    }
}

/// The failure of a dictionary static with no native instance.
fn dictionary_instance_failure(objthis: Option<&dyn Dispatch>) -> ObjectError {
    if objthis.is_some_and(|object| {
        object
            .class_names()
            .iter()
            .any(|name| name.eq_str(DICTIONARY))
    }) {
        return ObjectError::InvalidObject;
    }
    invalid_object_context()
}

/// The receiver a dictionary class static runs on.
///
/// A receiver is the dictionary instance this class made, found by identity:
/// the name alone is not the native instance. The handle is the value that
/// names the receiver, so a member that answers the receiver can hand it back.
fn dictionary_receiver<'a>(
    instances: &RefCell<Vec<Weak<Dictionary>>>,
    objthis: Option<&'a dyn Dispatch>,
) -> Option<DictionaryReceiver<'a>> {
    let object = objthis?;
    if !object
        .class_names()
        .iter()
        .any(|name| name.eq_str(DICTIONARY))
    {
        return None;
    }
    let mut instances = instances.borrow_mut();
    instances.retain(|weak| weak.strong_count() > 0);
    let dictionary = instances.iter().find_map(|weak| {
        let dictionary = weak.upgrade()?;
        // the receiver and the instance are one object: the same data behind
        // the dispatch value, whatever route reached it
        (identity(object) == identity(&*dictionary)).then_some(dictionary)
    })?;
    let handle: Rc<dyn Dispatch> = dictionary;
    Some(DictionaryReceiver::new(
        object,
        Some(Variant::Object(Closure::bound(handle))),
    ))
}

/// The arrays this class made, and the arrays attached to subclass receivers.
struct ArrayInstances {
    /// Every array the class made, in construction order.
    all: Vec<Weak<ArrayObject>>,
    /// The array a native base attached to a script subclass receiver.
    by_receiver: HashTable<u64, Rc<ArrayObject>>,
}

impl ArrayInstances {
    /// Drops the arrays that are gone.
    fn retain(&mut self) {
        self.all.retain(|weak| weak.strong_count() > 0);
    }
}

fn array_class() -> Rc<NativeClass> {
    let instances = Rc::new(RefCell::new(ArrayInstances {
        all: Vec::new(),
        by_receiver: HashTable::new(),
    }));
    let table: Vec<(&'static str, seam::MemberFn)> = ArrayMember::names()
        .map(|name| {
            let member = ArrayMember::lookup(&TjsString::from(name))
                .expect("every published array name has a member");
            let held = Rc::clone(&instances);
            let function = if member.min_params().is_some() {
                seam::static_member(move |_class, arguments, objthis| {
                    let array = array_receiver(&held, objthis).ok_or(ObjectError::CallNotServed)?;
                    check_member_arguments(member, name, arguments)?;
                    member.call(&array, arguments)
                })
            } else {
                seam::hidden_member(move |_class, arguments, objthis| {
                    let array = array_receiver(&held, objthis).ok_or(ObjectError::CallNotServed)?;
                    member.call(&array, arguments)
                })
            };
            (name, function)
        })
        .collect();
    let held_construct = Rc::clone(&instances);
    let class = NativeClass::new(
        ARRAY,
        Rc::new(instances.clone()),
        table,
        Some(Rc::new(move |_class, _arguments| {
            let array = ArrayObject::rc_new();
            {
                let mut held = held_construct.borrow_mut();
                held.retain();
                held.all.push(Rc::downgrade(&array));
            }
            let object: Rc<dyn Dispatch> = array;
            Ok(object_value(object))
        })),
    );
    class.set_base_constructor(|class, receiver| {
        let array = ArrayObject::rc_new();
        if let Some(key) = receiver.object_id() {
            class
                .state::<Rc<RefCell<ArrayInstances>>>()
                .borrow_mut()
                .by_receiver
                .insert(key, Rc::clone(&array));
        }
        Ok(Some(array))
    });
    class
}

/// The native members whose arguments are read as objects before they run.
///
/// A member is named by the class that declares it and by its script name;
/// the positions are the arguments the rule converts. A null object is an
/// Object argument and reaches the rule, which may raise null access.
const OBJECT_ARGUMENTS: &[(&str, &str, &[usize])] =
    &[(ARRAY, "assignStruct", &[0]), (ARRAY, "assign", &[0])];

/// Checks a member's argument count and object arguments before its rule runs.
///
/// The caller resolves the receiver first, so a member that the receiver cannot
/// run is refused before any argument is read.
///
/// # Errors
///
/// [`ObjectError::ParameterCount`] when the call gives fewer arguments than the
/// member needs, and the conversion failure a non-object source raises.
fn check_member_arguments(
    member: ArrayMember,
    name: &str,
    arguments: &[Variant],
) -> Result<(), ObjectError> {
    if let Some(required) = member.min_params()
        && arguments.len() < required
    {
        return Err(ObjectError::ParameterCount);
    }
    convert_object_arguments(name, arguments)
}

/// Converts an instance member's object arguments before its rule runs.
///
/// A class object has no instance for the member to run on: the class route
/// resolves its receiver before it reads an argument, and the member's call
/// applies the same argument rule once the receiver is known.
///
/// # Errors
///
/// A source with no object form is a conversion failure, and a missing source
/// is a parameter-count failure.
pub(crate) fn check_object_arguments(
    holder: &dyn Dispatch,
    name: &TjsString,
    arguments: &[Variant],
) -> Result<(), ObjectError> {
    for (owner, member, _) in OBJECT_ARGUMENTS {
        if !name.eq_str(member) {
            continue;
        }
        if !holder.class_names().iter().any(|class| class.eq_str(owner)) {
            continue;
        }
        if holder.is_instance_of(&TjsString::from("Class"), None)? {
            return Ok(());
        }
        return convert_object_arguments(member, arguments);
    }
    Ok(())
}

/// Converts the object arguments `member` reads.
///
/// # Errors
///
/// A source with no object form is a conversion failure, and a missing source
/// is a parameter-count failure.
fn convert_object_arguments(member: &str, arguments: &[Variant]) -> Result<(), ObjectError> {
    let Some((_, _, positions)) = OBJECT_ARGUMENTS.iter().find(|entry| entry.1 == member) else {
        return Ok(());
    };
    for &position in *positions {
        let Some(source) = arguments.get(position) else {
            return Err(ObjectError::ParameterCount);
        };
        if !matches!(source, Variant::Object(_)) {
            return Err(conversion_error(VariantError::Convert {
                to: Target::Object.name(),
                value: source.readable(),
            }));
        }
    }
    Ok(())
}

/// The array the receiver is, when this class made it.
///
/// The receiver and the instance are one object: the same sequence behind the
/// dispatch value, whatever route reached it. A receiver the class did not make
/// has no array to run a member on.
fn array_receiver(
    instances: &RefCell<ArrayInstances>,
    objthis: Option<&dyn Dispatch>,
) -> Option<Rc<ArrayObject>> {
    let object = objthis?;
    let mut instances = instances.borrow_mut();
    instances.retain();
    if let Some(key) = object.object_id()
        && let Some(array) = instances.by_receiver.get(&key).cloned()
    {
        return Some(array);
    }
    instances.all.iter().find_map(|weak| {
        let array = weak.upgrade()?;
        if identity(object) != identity(&*array) {
            return None;
        }
        Some(array)
    })
}

/// The owned array receiver a member call was made on.
///
/// A member can hand this value to a script helper that needs to keep the
/// receiver alive after the call's borrowed receiver is gone.
pub fn array_receiver_for(
    class: &NativeClass,
    objthis: Option<&dyn Dispatch>,
) -> Option<Rc<dyn Dispatch>> {
    let instances = class.state::<Rc<RefCell<ArrayInstances>>>();
    array_receiver(instances, objthis).map(|array| array as Rc<dyn Dispatch>)
}

/// The owned dictionary receiver a member call was made on.
pub fn dictionary_receiver_for(
    class: &NativeClass,
    objthis: Option<&dyn Dispatch>,
) -> Option<Rc<dyn Dispatch>> {
    let object = objthis?;
    let instances = class.state::<Rc<RefCell<Vec<Weak<Dictionary>>>>>();
    let mut held = instances.borrow_mut();
    held.retain(|weak| weak.strong_count() > 0);
    let dictionary = held.iter().find_map(|weak| {
        let dictionary = weak.upgrade()?;
        (identity(object) == identity(&*dictionary)).then_some(dictionary)
    })?;
    Some(dictionary)
}

/// A method value: an object a script can call and read as a function.
struct NativeMethod {
    /// The rule the call runs.
    call: Box<MethodCall>,
    /// The id that names this method in its runtime.
    id: u64,
    /// The type the method's text form carries.
    kind: Option<TjsString>,
}

impl Dispatch for NativeMethod {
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
        Ok(class.eq_str("Object") || class.eq_str("Function"))
    }

    fn class_names(&self) -> Vec<TjsString> {
        Vec::new()
    }

    fn text_type(&self) -> Option<TjsString> {
        self.kind.clone()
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

    fn func_call(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        if !name.is_empty() {
            return Err(ObjectError::CallNotServed);
        }
        (self.call)(argv.unwrap_or(&[]), objthis)
    }
}

/// A class member's callable value, with the name the read was made under.
///
/// A class object's placeholder refuses an unnamed call because it has no
/// instance of its own. A receiver carried by the value is the instance the
/// call is for, so a refusal is retried as that instance's named member. A
/// static answers on the first call and never reaches the retry.
struct NativeMemberView {
    /// The name of the class the member was read from.
    owner: &'static str,
    /// The member name a call retry asks the receiver for.
    name: &'static str,
    /// The value the class object published.
    inner: Rc<dyn Dispatch>,
    /// Whether the view answers as a callable when it is published.
    callable: bool,
    /// The scope a published view keeps alive, when it is one.
    scope: Option<SharedGlobals>,
}

impl NativeMemberView {
    /// The scope a published view keeps alive.
    fn published_scope(&self) -> Option<&SharedGlobals> {
        self.scope.as_ref()
    }
}

impl Dispatch for NativeMemberView {
    fn prop_get(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.inner.prop_get(name, flags, objthis)
    }

    fn prop_get_with(
        &self,
        site: Option<&crate::vm::runtime::cache::MemberSite>,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.inner.prop_get_with(site, name, flags, objthis)
    }

    fn prop_set(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.inner.prop_set(name, flags, value, objthis)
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
        if self.callable && class.eq_str("Function") {
            return Ok(true);
        }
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

    fn engine_id(&self) -> Option<crate::Tjs2ValueId> {
        self.inner.engine_id()
    }

    fn object_id(&self) -> Option<u64> {
        self.inner.object_id()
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

    fn mirror_generation(&self) -> Option<u64> {
        self.inner.mirror_generation()
    }

    fn mirror_changes(
        &self,
        generation: u64,
    ) -> Result<Option<crate::vm::runtime::object::MirrorChanges>, ObjectError> {
        self.inner.mirror_changes(generation)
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

    fn is_valid(&self) -> bool {
        self.inner.is_valid()
    }

    fn invalidate(&self) -> bool {
        self.inner.invalidate()
    }

    fn func_member(
        &self,
        name: &TjsString,
        objthis: Option<&dyn Dispatch>,
    ) -> Option<Result<Variant, ObjectError>> {
        // An unnamed call of this callable asks for the member it was read
        // as, which the call uses when the member needs a receiver.
        if name.is_empty() {
            return Some(Ok(Variant::String(TjsString::from(self.name))));
        }
        self.inner.func_member(name, objthis)
    }

    fn func_call(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        let answer = self.inner.func_call(name, argv, objthis);
        match answer {
            Err(ObjectError::CallNotServed)
                if name.is_empty()
                    && let Some(receiver) = objthis
                    && receiver
                        .class_names()
                        .iter()
                        .any(|class| class.eq_str(self.owner)) =>
            {
                receiver.func_call(&TjsString::from(self.name), argv, Some(receiver))
            }
            other => other,
        }
    }

    fn func_call_with_caller(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
        caller: &mut dyn crate::vm::runtime::object::CallerFrame,
    ) -> Option<Result<Variant, ObjectError>> {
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
        if self.callable && self.published_scope().is_none() {
            return Err(ObjectError::InvalidObject);
        }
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
}

/// The callable value a class object published, named by the member read.
pub(super) fn named_native_value(
    owner: &'static str,
    name: &'static str,
    value: Variant,
) -> Variant {
    match value {
        Variant::Object(closure) => match closure.object() {
            Some(inner) => {
                let inner = Rc::clone(inner);
                let view: Rc<dyn Dispatch> = Rc::new(NativeMemberView {
                    owner,
                    name,
                    inner,
                    callable: false,
                    scope: None,
                });
                Variant::Object(Closure::with(Some(view), closure.objthis().cloned()))
            }
            None => Variant::Object(closure),
        },
        other => other,
    }
}

/// The type text a native member's callable value carries.
pub(super) fn native_identity(
    class: impl std::fmt::Display,
    member: impl std::fmt::Display,
) -> TjsString {
    TjsString::from(format!("(native function) {class}.{member}"))
}

/// The method a member read answers.
pub(super) fn method(
    identity: TjsString,
    call: impl Fn(&[Variant], Option<&dyn Dispatch>) -> Result<Variant, ObjectError> + 'static,
) -> Variant {
    let object: Rc<dyn Dispatch> = Rc::new(NativeMethod {
        call: Box::new(call),
        id: next_object_id(),
        kind: Some(identity),
    });
    // A native method takes its receiver from the call that reaches it, so
    // the value it is read as carries no receiver of its own.
    Variant::Object(Closure::new(object))
}

/// The constructor member a native instance carries under its class's name.
///
/// A class registers its constructor under its own name, and every instance
/// copies that constructor with itself as the receiver. Calling the member
/// runs the constructor on the instance that holds it.
///
/// # Errors
///
/// The instance's refusal to hold the member.
pub(super) fn class_named_member(
    class: &'static str,
    instance: &Rc<dyn Dispatch>,
    call: impl Fn(&[Variant], Option<&dyn Dispatch>) -> Result<Variant, ObjectError> + 'static,
) -> Result<(), ObjectError> {
    let value = class_named_value(class, instance, call);
    store_class_named_member(class, instance, &value)
}

/// The constructor member an instance carries, with the instance as receiver.
fn class_named_value(
    class: &'static str,
    receiver: &Rc<dyn Dispatch>,
    call: impl Fn(&[Variant], Option<&dyn Dispatch>) -> Result<Variant, ObjectError> + 'static,
) -> Variant {
    class_named_value_named(TjsString::from(class), receiver, call)
}

/// The constructor member an instance carries, named by a runtime class name.
fn class_named_value_named(
    class: TjsString,
    receiver: &Rc<dyn Dispatch>,
    call: impl Fn(&[Variant], Option<&dyn Dispatch>) -> Result<Variant, ObjectError> + 'static,
) -> Variant {
    let method: Rc<dyn Dispatch> = Rc::new(NativeMethod {
        call: Box::new(call),
        id: next_object_id(),
        kind: Some(native_identity(&class, &class)),
    });
    Variant::Object(Closure::with(Some(method), Some(Rc::clone(receiver))))
}

/// Stores a constructor member on an instance.
fn store_class_named_member(
    class: &'static str,
    instance: &Rc<dyn Dispatch>,
    value: &Variant,
) -> Result<(), ObjectError> {
    instance.prop_set(
        &TjsString::from(class),
        MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY,
        value,
        Some(instance.as_ref()),
    )
}

/// The empty finalizer a class object publishes.
pub(super) fn empty_method(identity: TjsString) -> Variant {
    method(identity, |_arguments, _objthis| Ok(Variant::Void))
}

/// A method a class object publishes but cannot run without an instance.
pub(super) fn refused_method(identity: TjsString) -> Variant {
    method(identity, |_arguments, _objthis| {
        Err(ObjectError::CallNotServed)
    })
}

/// The object value a dispatch object becomes.
pub(super) fn object_value(object: Rc<dyn Dispatch>) -> Variant {
    Variant::Object(Closure::bound(object))
}

/// The value a class object becomes: the class itself, with no receiver.
pub(super) fn class_value(object: Rc<dyn Dispatch>) -> Variant {
    Variant::Object(Closure::new(object))
}

/// The class object a registered Rust class's scripts read.
///
/// A nested class member on another class holds this value; it is the same
/// table the registry registered, not a second class definition.
pub fn rust_class_object(class: Rc<NativeClass>) -> Variant {
    class_value(class_object(class, None))
}

/// Calls a method value with the receiver it carries.
fn call_value(
    value: &Variant,
    name: &TjsString,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Variant::Object(closure) = value else {
        return Err(ObjectError::CallNotServed);
    };
    let object = closure.object().ok_or(ObjectError::CallNotServed)?;
    object.func_call(
        name,
        Some(arguments),
        closure.objthis().map(|handle| &**handle),
    )
}

/// The low word of the wall clock's seconds, the seed the generators use.
fn clock_word() -> u32 {
    let seconds = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => i128::from(elapsed.as_secs()),
        Err(error) => -i128::from(error.duration().as_secs()),
    };
    let modulus: i128 = 1 << 32;
    let low = seconds.rem_euclid(modulus);
    u32::try_from(low).expect("a value below 2^32 fits in a u32")
}

/// The system zone's standard offset, or the failure that reading it gave.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
enum ZoneError {
    /// The zone file cannot be read.
    #[error("the system zone file cannot be read")]
    Read,
    /// The text is not a zone the reader knows.
    #[error("the system zone text is not a zone")]
    Text,
    /// The file is not a zone image the reader knows.
    #[error("the system zone image is not a zone file")]
    Format,
    /// The zone image names no standard offset.
    #[error("the system zone names no standard offset")]
    NoStandard,
}

/// The system zone's standard offset, in seconds east of UTC.
///
/// `TZ` selects the zone when it is set: a POSIX form carries its offset, and
/// a zone name or a path names a zone image. With no `TZ`, the system's own
/// `/etc/localtime` is the image. A zone that cannot be read is a typed
/// failure, not an assumed offset.
fn system_offset() -> Result<i64, ZoneError> {
    let Some(value) = std::env::var_os("TZ") else {
        return zone_file(Path::new("/etc/localtime"));
    };
    let text = value.to_string_lossy();
    // a zone may name its image with the leading colon the POSIX form allows
    let name = match text.strip_prefix(':') {
        Some(name) => name,
        None => text.as_ref(),
    };
    if name.is_empty() {
        return Ok(0);
    }
    if name.starts_with('/') {
        return zone_file(Path::new(name));
    }
    let path = Path::new("/usr/share/zoneinfo").join(name);
    if path.is_file() {
        return zone_file(&path);
    }
    posix_offset(name)
}

/// The standard offset a zone image carries.
fn zone_file(path: &Path) -> Result<i64, ZoneError> {
    let bytes = std::fs::read(path).map_err(|_| ZoneError::Read)?;
    zone_image(&bytes)
}

/// The standard offset a TZif image carries: the last type that is not a
/// daylight-saving one.
fn zone_image(bytes: &[u8]) -> Result<i64, ZoneError> {
    let (version, first_counts) = zone_header(bytes, 0)?;
    let (time_size, start, counts) = if version >= b'2' {
        let first = zone_block_length(first_counts, 4, 8)?;
        let second = 44usize.checked_add(first).ok_or(ZoneError::Format)?;
        let (_, counts) = zone_header(bytes, second)?;
        (
            8usize,
            second.checked_add(44).ok_or(ZoneError::Format)?,
            counts,
        )
    } else {
        (4usize, 44usize, first_counts)
    };
    let timecnt = usize::try_from(counts[3]).map_err(|_| ZoneError::Format)?;
    let typecnt = usize::try_from(counts[4]).map_err(|_| ZoneError::Format)?;
    let transitions = timecnt.checked_mul(time_size).ok_or(ZoneError::Format)?;
    let types_start = start
        .checked_add(transitions)
        .and_then(|value| value.checked_add(timecnt))
        .ok_or(ZoneError::Format)?;
    let types_length = typecnt.checked_mul(6).ok_or(ZoneError::Format)?;
    let types_end = types_start
        .checked_add(types_length)
        .ok_or(ZoneError::Format)?;
    let types = bytes.get(types_start..types_end).ok_or(ZoneError::Format)?;
    let mut standard = None;
    for entry in types.as_chunks::<6>().0 {
        let offset = i32::from_be_bytes([entry[0], entry[1], entry[2], entry[3]]);
        if entry[4] == 0 {
            standard = Some(i64::from(offset));
        }
    }
    standard.ok_or(ZoneError::NoStandard)
}

/// The version and the six counts of a TZif header at `offset`.
fn zone_header(bytes: &[u8], offset: usize) -> Result<(u8, [u32; 6]), ZoneError> {
    let magic_end = offset.checked_add(4).ok_or(ZoneError::Format)?;
    if bytes.get(offset..magic_end).ok_or(ZoneError::Format)? != b"TZif" {
        return Err(ZoneError::Format);
    }
    let version = *bytes.get(magic_end).ok_or(ZoneError::Format)?;
    let mut counts = [0u32; 6];
    for (index, count) in counts.iter_mut().enumerate() {
        let start = offset
            .checked_add(20)
            .and_then(|value| value.checked_add(index.checked_mul(4)?))
            .ok_or(ZoneError::Format)?;
        let end = start.checked_add(4).ok_or(ZoneError::Format)?;
        let field: [u8; 4] = bytes
            .get(start..end)
            .ok_or(ZoneError::Format)?
            .try_into()
            .map_err(|_| ZoneError::Format)?;
        *count = u32::from_be_bytes(field);
    }
    Ok((version, counts))
}

/// The length of one TZif data block, from its header counts.
fn zone_block_length(
    counts: [u32; 6],
    time_size: usize,
    leap_size: usize,
) -> Result<usize, ZoneError> {
    let timecnt = usize::try_from(counts[3]).map_err(|_| ZoneError::Format)?;
    let typecnt = usize::try_from(counts[4]).map_err(|_| ZoneError::Format)?;
    let charcnt = usize::try_from(counts[5]).map_err(|_| ZoneError::Format)?;
    let leapcnt = usize::try_from(counts[2]).map_err(|_| ZoneError::Format)?;
    let stdcnt = usize::try_from(counts[0]).map_err(|_| ZoneError::Format)?;
    let gmtcnt = usize::try_from(counts[1]).map_err(|_| ZoneError::Format)?;
    let parts = [
        timecnt.checked_mul(time_size),
        Some(timecnt),
        typecnt.checked_mul(6),
        Some(charcnt),
        leapcnt.checked_mul(leap_size),
        Some(stdcnt),
        Some(gmtcnt),
    ];
    let mut total = 0usize;
    for part in parts {
        total = total
            .checked_add(part.ok_or(ZoneError::Format)?)
            .ok_or(ZoneError::Format)?;
    }
    Ok(total)
}

/// The standard offset a POSIX zone text names, in seconds east of UTC.
fn posix_offset(text: &str) -> Result<i64, ZoneError> {
    let rest = if let Some(after) = text.strip_prefix('<') {
        let end = after.find('>').ok_or(ZoneError::Text)?;
        &after[end + 1..]
    } else {
        let end = text
            .find(|character: char| !character.is_ascii_alphabetic())
            .unwrap_or(text.len());
        if end < 3 {
            return Err(ZoneError::Text);
        }
        &text[end..]
    };
    let (west, _) = posix_duration(rest)?;
    west.checked_neg().ok_or(ZoneError::Text)
}

/// A POSIX offset, and the text after it.
fn posix_duration(text: &str) -> Result<(i64, &str), ZoneError> {
    let (sign, rest) = match text.as_bytes().first() {
        Some(b'-') => (-1i64, &text[1..]),
        Some(b'+') => (1i64, &text[1..]),
        _ => (1i64, text),
    };
    let end = rest
        .find(|character: char| !(character.is_ascii_digit() || character == ':'))
        .unwrap_or(rest.len());
    if end == 0 {
        return Err(ZoneError::Text);
    }
    let (field, tail) = rest.split_at(end);
    let mut parts = field.split(':');
    let hours = posix_part(parts.next())?;
    let minutes = match parts.next() {
        Some(part) => posix_part(Some(part))?,
        None => 0,
    };
    let seconds = match parts.next() {
        Some(part) => posix_part(Some(part))?,
        None => 0,
    };
    if parts.next().is_some() || hours > 24 || minutes > 59 || seconds > 59 {
        return Err(ZoneError::Text);
    }
    let value = hours
        .checked_mul(3_600)
        .and_then(|value| {
            minutes
                .checked_mul(60)
                .and_then(|minutes| value.checked_add(minutes))
        })
        .and_then(|value| value.checked_add(seconds))
        .ok_or(ZoneError::Text)?;
    Ok((sign.checked_mul(value).ok_or(ZoneError::Text)?, tail))
}

/// One field of a POSIX offset, one or two digits.
fn posix_part(text: Option<&str>) -> Result<i64, ZoneError> {
    let text = text.ok_or(ZoneError::Text)?;
    if text.is_empty() || text.len() > 2 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ZoneError::Text);
    }
    text.parse::<i64>().map_err(|_| ZoneError::Text)
}

#[cfg(test)]
mod tests {
    use super::NativeRegistry;
    use crate::vm::runtime::object::MemberFlags;
    use crate::vm::runtime::string::TjsString;
    use crate::vm::runtime::test_support::vm_lock;
    use crate::vm::runtime::variant::Variant;
    use crate::{Tjs2Engine, TjsValue};
    use std::rc::Rc;

    /// Compares the Rust executor with the compiled engine's live answer.
    fn compare_script_answer(name: &str, script: &str) {
        let engine = Tjs2Engine::new().expect("the compiled engine starts");
        let compiled = engine
            .exec_script_cpp(script, name)
            .map_err(|error| error.to_string());
        drop(engine);

        let engine = Tjs2Engine::new().expect("the Rust engine starts");
        let rust = engine
            .exec_script(script, name)
            .map_err(|error| error.to_string());
        assert_eq!(rust, compiled, "{name}: the Rust executor's live answer");
    }

    /// A native class object's text names it as a native class, not as an
    /// instance of its own class.
    ///
    /// reference/krkr2/cpp/core/tjs2/tjsNative.cpp:236-242
    /// reference/krkr2/cpp/core/tjs2/tjsVariant.cpp:187-210
    #[test]
    fn a_native_class_objects_text_names_the_class() {
        let registry = NativeRegistry::new();
        let class = registry
            .get(&TjsString::from("Dictionary"))
            .expect("the dictionary class is published");
        let Variant::Object(closure) = class else {
            panic!("a class object is an object value");
        };
        let object = Rc::clone(closure.object().expect("the class object is present"));
        assert!(
            closure.objthis().is_none(),
            "a class object carries no receiver"
        );
        assert_eq!(
            object.text_type(),
            Some(TjsString::from("(native class) Dictionary"))
        );
    }

    /// A native member's text carries its class and member name on every read.
    ///
    /// reference/krkr2/cpp/core/tjs2/tjsNative.cpp:262-269
    #[test]
    fn a_native_function_text_names_its_class_and_member() {
        let registry = NativeRegistry::new();
        let class = registry
            .get(&TjsString::from("Math"))
            .expect("the math class is published");
        let Variant::Object(closure) = class else {
            panic!("a class object is an object value");
        };
        let object = Rc::clone(closure.object().expect("the class object is present"));
        let member = TjsString::from("abs");
        for _ in 0..2 {
            let value = object
                .prop_get(&member, MemberFlags::NONE, None)
                .expect("the class publishes the member");
            let Variant::Object(closure) = value else {
                panic!("a member callable is an object value");
            };
            let callable = closure.object().expect("the callable is present");
            assert_eq!(
                callable.text_type(),
                Some(TjsString::from("(native function) Math.abs"))
            );
        }
    }

    /// A class member's callable names its own handle and the receiver it
    /// carries: a value bound only to itself carries no separate receiver.
    ///
    /// reference/krkr2/cpp/core/tjs2/tjsVariant.cpp:146-170
    #[test]
    fn a_native_member_callable_prints_no_receiver() {
        let registry = NativeRegistry::new();
        let class = registry
            .get(&TjsString::from("Math"))
            .expect("the math class is published");
        let Variant::Object(closure) = class else {
            panic!("a class object is an object value");
        };
        let object = Rc::clone(closure.object().expect("the class object is present"));
        let value = object
            .prop_get(&TjsString::from("abs"), MemberFlags::NONE, None)
            .expect("the class publishes the member");
        let form = value
            .to_string()
            .expect("an object has a text form")
            .to_string();
        assert!(
            form.ends_with("[(native function) Math.abs]:0x0)"),
            "the receiver is printed from its own field: {form}"
        );
    }

    /// A structured copy converts its source to an Object before it runs, so
    /// a value with no object form reports the conversion and not null access.
    ///
    /// reference/krkr2/cpp/core/tjs2/tjsArray.cpp:752-772
    /// reference/krkr2/cpp/core/tjs2/tjsVariant.h:722-731
    #[test]
    fn assign_struct_converts_a_non_object_source() {
        let _lock = vm_lock();
        let engine = Tjs2Engine::new().expect("the engine starts");
        let answer = engine
            .exec_script(
                "try { (new Array()).assignStruct(5); } \
                 catch (error) { return error.message; } return 'served';",
                "assign_struct_source",
            )
            .expect("the script runs");
        assert_eq!(
            answer,
            TjsValue::String(String::from(
                "Cannot convert the variable type ((int)5 to Object)"
            ))
        );
    }

    /// Every name the registry lists resolves through the same table, so a
    /// class cannot be half registered.
    #[test]
    fn every_published_name_resolves() {
        let registry = NativeRegistry::new();
        let mut seen = Vec::new();
        for name in registry.names() {
            seen.push(name);
            let name = TjsString::from(name);
            assert!(registry.contains(&name), "the name is not contained");
            assert!(registry.get(&name).is_some(), "the name does not resolve");
        }
        assert!(
            seen.contains(&"Dictionary"),
            "the dictionary class is absent"
        );
    }

    /// A native base is initialized by a default call on the new instance, not
    /// by its named constructor. The call adds the base class name and its
    /// non-static members before the subclass body and constructor run.
    ///
    /// reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.cpp:3604-3627
    /// (`CreateExtendsExprCode`: the base is called with the new instance as its
    /// receiver); reference/krkr2/cpp/core/tjs2/tjsNative.cpp:307-384 (the empty
    /// native-class call installs the class name, native instance and members);
    /// reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2909-2930 (the subclass
    /// constructor runs after the class body and its answer is ignored).
    #[test]
    fn native_base_initialization_matches_engine() {
        let _lock = vm_lock();
        for (base, member, arguments) in [
            ("Dictionary", "count", ""),
            ("Exception", "finalize", ""),
            ("Date", "getTime", "0"),
            ("Math", "finalize", ""),
            ("RegExp", "test", "\"a\""),
            ("Array", "count", ""),
        ] {
            let script = format!(
                "class S extends {base} {{ }} var s = new S({arguments}); \
                 var present; try {{ present = typeof (s.{member}); }} \
                 catch (e) {{ present = 'missing'; }} \
                 return typeof s + ':' + present + ':' + \
                 (s instanceof 'S') + ':' + (s instanceof '{base}') + ':' + \
                 (s instanceof 'Object');"
            );
            compare_script_answer(&format!("{base} empty subclass"), &script);

            let script = format!(
                "class S extends {base} {{ function S(value) {{ \
                 global.constructorThis = this; \
                 global.constructorMember = typeof (this.{member}); \
                 this.value = value; return 'ignored'; }} }} \
                 var s = new S({arguments}); \
                 return (constructorThis === s) + ':' + constructorMember + ':' + \
                 s.value + ':' + typeof s;"
            );
            compare_script_answer(&format!("{base} subclass constructor"), &script);
        }
    }

    /// The base's named constructor is not run for an empty subclass: invalid
    /// Date and RegExp constructor arguments are not consumed, and Exception's
    /// constructor does not create the message member.
    ///
    /// reference/krkr2/cpp/core/tjs2/tjsDate.cpp:46-91 (the named Date
    /// constructor parses its first argument);
    /// reference/krkr2/cpp/core/tjs2/tjsRegExp.cpp:627-654 (the named RegExp
    /// constructor compiles its pattern);
    /// reference/krkr2/cpp/core/tjs2/tjsException.cpp:28-49 (the named Exception
    /// constructor writes message and trace).
    #[test]
    fn native_base_constructor_is_not_implicitly_run() {
        let _lock = vm_lock();
        for (base, arguments) in [("Date", "'not a date'"), ("RegExp", "'('")] {
            let script = format!(
                "class S extends {base} {{ }} var s = new S({arguments}); return typeof s;"
            );
            compare_script_answer(&format!("{base} constructor arguments"), &script);
        }

        compare_script_answer(
            "Exception subclass message",
            "class MyError extends Exception { } var e = new MyError('m'); \
             var message; try { message = e.message; } \
             catch (missing) { message = missing.message; } \
             return (e instanceof 'Exception') + ':' + message;",
        );
    }
}
