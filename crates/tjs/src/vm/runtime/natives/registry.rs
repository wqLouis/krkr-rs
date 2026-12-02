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

use std::cell::RefCell;
use std::path::Path;
use std::rc::{Rc, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use super::date::{self, Date, DateMember, object_error as date_error};
use super::exception::{CLASS_NAME as EXCEPTION, Exception, ExceptionMember};
use super::math::{MathMember, object_error as math_error};
use super::random::{RandomGenerator, RandomGeneratorMember, Seed, Xorshift};
use super::regexp::{
    CLASS_NAME as REGEXP, RegExpMember, RegExpObject, access_denied as regexp_access_denied,
    object_error as regexp_error,
};
use crate::vm::runtime::array::{ArrayMember, ArrayObject, CLASS_NAME as ARRAY};
use crate::vm::runtime::bridge::CHandle;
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
use crate::vm::runtime::variant::{Closure, Variant};

/// The name the arithmetic class is registered under.
const MATH: &str = "Math";

/// The name the generator class is registered under.
const RANDOM_GENERATOR: &str = "RandomGenerator";

/// The call a method value makes.
type MethodCall = dyn Fn(&[Variant], Option<&dyn Dispatch>) -> Result<Variant, ObjectError>;

/// One class the registry publishes: its global spelling and its object.
struct PublishedClass {
    /// The spelling the class is listed under.
    name: &'static str,
    /// The class object.
    object: Rc<dyn Dispatch>,
}

/// The classes the Rust side publishes, by the global name each is read from.
///
/// One registry belongs to one global scope. Its classes are made once, so a
/// name answers one object for the life of the scope.
pub struct NativeRegistry {
    /// The class objects, by the name the global object publishes them under.
    classes: HashTable<TjsString, PublishedClass>,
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
        let last = LAST_REGEXP.with(Rc::clone);
        let random_generator: Rc<dyn Dispatch> =
            class_object(RandomGeneratorClass, fallback.clone());
        let math = class_object(
            MathClass {
                random: Rc::new(RefCell::new(Xorshift::seeded(clock_word()))),
                random_generator: Rc::clone(&random_generator),
            },
            fallback.clone(),
        );
        let exception = class_object(ExceptionClass, fallback.clone());
        let regexp = class_object(RegExpClass { last }, fallback.clone());
        let date = class_object(
            DateClass {
                zone: system_offset(),
            },
            fallback.clone(),
        );

        let mut classes = HashTable::new();
        classes.insert(
            TjsString::from(MATH),
            PublishedClass {
                name: MATH,
                object: math,
            },
        );
        classes.insert(
            TjsString::from(EXCEPTION),
            PublishedClass {
                name: EXCEPTION,
                object: exception,
            },
        );
        classes.insert(
            TjsString::from(REGEXP),
            PublishedClass {
                name: REGEXP,
                object: regexp,
            },
        );
        classes.insert(
            TjsString::from(date::CLASS_NAME),
            PublishedClass {
                name: date::CLASS_NAME,
                object: date,
            },
        );
        classes.insert(
            TjsString::from(DICTIONARY),
            PublishedClass {
                name: DICTIONARY,
                object: class_object(
                    DictionaryClass {
                        instances: Rc::new(RefCell::new(Vec::new())),
                    },
                    fallback,
                ),
            },
        );
        // An engine-backed global keeps the engine's array class: the array a
        // script builds is the array a native reads, so both are one object.
        // A global with no engine behind it publishes the Rust class, because
        // an array literal is compiled as `new Array()` and nothing else would
        // answer that construction.
        if !engine_backed {
            classes.insert(
                TjsString::from(ARRAY),
                PublishedClass {
                    name: ARRAY,
                    object: class_object(
                        ArrayClass {
                            instances: Rc::new(RefCell::new(Vec::new())),
                        },
                        None,
                    ),
                },
            );
        }
        Self { classes }
    }

    /// The class object the global name denotes, when it denotes one.
    pub fn get(&self, name: &TjsString) -> Option<Variant> {
        self.classes
            .get(name)
            .map(|class| class_value(Rc::clone(&class.object)))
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

/// A class object: the members a class publishes and the instances it makes.
struct ClassObject<C: Class> {
    /// The name the class object answers for.
    name: TjsString,
    /// The class's own rules.
    class: C,
    /// The members the class publishes, by name.
    ///
    /// One entry answers both whether the class object publishes a name and
    /// which rule implements it, so a read and a call resolve the name once.
    names: MemberMap<C::Member>,
    /// Members a script added to the class object, and the object's class
    /// names.
    members: CustomObject,
    /// The engine's global object, asked for the class of this name.
    fallback: Option<Rc<CHandle>>,
    /// The engine's class object, once it has been resolved.
    engine: RefCell<Option<Rc<dyn Dispatch>>>,
}

/// The rules one class contributes to its class object.
trait Class {
    /// The rule a published member maps to.
    type Member: Copy + 'static;

    /// The name the class object carries.
    fn name(&self) -> &'static str;

    /// The members the class object publishes, with the rule behind each.
    fn members(&self) -> Vec<(&'static str, Self::Member)>;

    /// The value a member read answers, when the class publishes the member.
    ///
    /// `identity` is the type text the member's callable value carries.
    fn get(&self, member: Self::Member, identity: &TjsString) -> Option<Variant>;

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

    /// The failure a write to an instance value on the class object gives.
    fn instance_only_write(&self, _member: Self::Member) -> ObjectError {
        invalid_object_context()
    }

    /// Constructs an instance.
    fn construct(&self, _arguments: &[Variant]) -> Result<Variant, ObjectError> {
        Err(ObjectError::CallNotServed)
    }
}

/// A class object over one class's rules.
fn class_object<T: Class + 'static>(class: T, fallback: Option<Rc<CHandle>>) -> Rc<dyn Dispatch> {
    let name = TjsString::from(class.name());
    let mut names = MemberMap::new();
    for (member, rule) in class.members() {
        names.insert(TjsString::from(member), rule);
    }
    Rc::new(ClassObject {
        name: name.clone(),
        names,
        class,
        members: CustomObject::new([name]),
        fallback,
        engine: RefCell::new(None),
    })
}

impl<C: Class + 'static> ClassObject<C> {
    /// Calls the engine's native base initialization, adding the class name to
    /// the receiver it was handed.
    fn base_call(
        &self,
        receiver: Option<&dyn Dispatch>,
        argv: Option<&[Variant]>,
    ) -> Result<Variant, ObjectError> {
        let engine = self.engine_class()?.ok_or(ObjectError::CallNotServed)?;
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
        let answer = self.base_call(Some(receiver.as_ref()), argv)?;
        let engine = self.engine_class()?.ok_or(ObjectError::CallNotServed)?;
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
        name == &self.name || self.names.get(name).is_some()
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
        match self.members.prop_get(name, flags, objthis) {
            Ok(value) => return Ok(value),
            Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist) => {}
            Err(error) => return Err(error),
        }
        if name == &self.name {
            return Ok(refused_method(native_identity(&self.name, name)));
        }
        if let Some(member) = self.names.get(name) {
            let identity = native_identity(&self.name, name);
            return match self.class.get(*member, &identity) {
                Some(value) => Ok(named_native_value(self.name.clone(), name.clone(), value)),
                None if self.class.needs_instance(*member) => Err(invalid_object_context()),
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
        if let Some(member) = self.names.get(name)
            && self.class.needs_instance(*member)
            && !self.holds(name)
        {
            return Err(self.class.instance_only_write(*member));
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
        for (name, member) in self.names.iter() {
            if seen.get(name).is_some() {
                continue;
            }
            let value = if flags.contains(MemberFlags::ENUM_NO_VALUE) {
                Variant::Void
            } else {
                let identity = native_identity(&self.name, name);
                let value = self.class.get(*member, &identity).unwrap_or(Variant::Void);
                named_native_value(self.name.clone(), name.clone(), value)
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
                refused_method(native_identity(class_name, class_name))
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
            return self.base_call(objthis, argv);
        }
        if name == &self.name {
            return Err(ObjectError::CallNotServed);
        }
        // the class object is not one of its instances, so a member that takes
        // a receiver has none when the call reaches the class object itself
        let objthis = objthis.filter(|object| {
            !std::ptr::eq(
                *object as *const dyn Dispatch as *const (),
                self as *const Self as *const (),
            )
        });
        if let Some(member) = self.names.get(name) {
            return self.class.call(*member, argv.unwrap_or(&[]), objthis);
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
        match (name.is_empty(), caller.receiver()) {
            (true, Some(receiver)) => {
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
            (true, None) => Some(self.func_call(name, argv, objthis)),
            (false, _) => None,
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

/// The arithmetic class object.
struct MathClass {
    /// The generator behind `Math.random`.
    random: Rc<RefCell<Xorshift>>,
    /// The generator class `Math.RandomGenerator` reads.
    random_generator: Rc<dyn Dispatch>,
}

/// The rules the arithmetic class publishes.
#[derive(Clone, Copy)]
enum MathRule {
    /// A member of the arithmetic table.
    Member(MathMember),
    /// The generator behind `Math.random`.
    Random,
    /// The generator class `Math.RandomGenerator` reads.
    RandomGenerator,
    /// The empty finalizer.
    Finalize,
}

impl Class for MathClass {
    type Member = MathRule;

    fn name(&self) -> &'static str {
        MATH
    }

    fn members(&self) -> Vec<(&'static str, Self::Member)> {
        let mut members: Vec<(&'static str, MathRule)> = MathMember::ALL
            .iter()
            .map(|&member| (member.name(), MathRule::Member(member)))
            .collect();
        members.push(("random", MathRule::Random));
        members.push((RANDOM_GENERATOR, MathRule::RandomGenerator));
        members.push(("finalize", MathRule::Finalize));
        members
    }

    fn get(&self, member: Self::Member, identity: &TjsString) -> Option<Variant> {
        match member {
            MathRule::Member(member) => {
                if let Some(value) = member.value() {
                    return Some(value);
                }
                let identity = identity.clone();
                Some(method(identity, move |arguments, _objthis| {
                    member.call(arguments).map_err(math_error)
                }))
            }
            MathRule::Random => {
                let random = Rc::clone(&self.random);
                let identity = identity.clone();
                Some(method(identity, move |_arguments, _objthis| {
                    Ok(Variant::Real(random.borrow_mut().next_real()))
                }))
            }
            MathRule::RandomGenerator => Some(class_value(Rc::clone(&self.random_generator))),
            MathRule::Finalize => Some(empty_method(identity.clone())),
        }
    }

    fn call(
        &self,
        member: Self::Member,
        arguments: &[Variant],
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        match member {
            MathRule::Member(member) => {
                if member.constant().is_some() {
                    return Err(ObjectError::CallNotServed);
                }
                member.call(arguments).map_err(math_error)
            }
            MathRule::Random => Ok(Variant::Real(self.random.borrow_mut().next_real())),
            MathRule::RandomGenerator => Err(ObjectError::CallNotServed),
            MathRule::Finalize => Ok(Variant::Void),
        }
    }
}

/// The generator class object.
struct RandomGeneratorClass;

impl Class for RandomGeneratorClass {
    type Member = RandomGeneratorMember;

    fn name(&self) -> &'static str {
        RANDOM_GENERATOR
    }

    fn members(&self) -> Vec<(&'static str, Self::Member)> {
        RandomGeneratorMember::ALL
            .iter()
            .map(|&member| (member.name(), member))
            .collect()
    }

    fn get(&self, member: Self::Member, identity: &TjsString) -> Option<Variant> {
        Some(if member == RandomGeneratorMember::Finalize {
            empty_method(identity.clone())
        } else {
            refused_method(identity.clone())
        })
    }

    fn call(
        &self,
        member: Self::Member,
        _arguments: &[Variant],
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        if member == RandomGeneratorMember::Finalize {
            return Ok(Variant::Void);
        }
        Err(ObjectError::CallNotServed)
    }

    fn construct(&self, arguments: &[Variant]) -> Result<Variant, ObjectError> {
        let generator = RandomGenerator::new(arguments, fresh_seed())
            .map_err(|_| ObjectError::CallNotServed)?;
        let object = Rc::new(RandomGeneratorObject {
            state: Rc::new(RefCell::new(generator)),
            members: CustomObject::new([TjsString::from(RANDOM_GENERATOR)]),
        });
        let weak = Rc::downgrade(&object);
        let receiver: Rc<dyn Dispatch> = object.clone();
        class_named_member(RANDOM_GENERATOR, &receiver, move |arguments, _objthis| {
            let generator = RandomGenerator::new(arguments, fresh_seed())
                .map_err(|_| ObjectError::CallNotServed)?;
            let object = weak.upgrade().ok_or(ObjectError::InvalidObject)?;
            *object.state.borrow_mut() = generator;
            Ok(Variant::Void)
        })?;
        Ok(object_value(receiver))
    }
}

/// The exception class object.
struct ExceptionClass;

impl Class for ExceptionClass {
    type Member = ExceptionMember;

    fn name(&self) -> &'static str {
        EXCEPTION
    }

    fn members(&self) -> Vec<(&'static str, Self::Member)> {
        ExceptionMember::ALL
            .iter()
            .filter(|member| member.is_class_member())
            .map(|&member| (member.name(), member))
            .collect()
    }

    fn get(&self, member: Self::Member, identity: &TjsString) -> Option<Variant> {
        if member.is_class_member() {
            return Some(empty_method(identity.clone()));
        }
        None
    }

    fn call(
        &self,
        member: Self::Member,
        _arguments: &[Variant],
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        if member.is_class_member() {
            return Ok(Variant::Void);
        }
        Err(ObjectError::CallNotServed)
    }

    fn construct(&self, arguments: &[Variant]) -> Result<Variant, ObjectError> {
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
    }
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

/// The regular-expression class object.
struct RegExpClass {
    /// The instance the last `test` or `exec` ran on.
    last: Rc<LastRegExp>,
}

impl Class for RegExpClass {
    type Member = RegExpMember;

    fn name(&self) -> &'static str {
        REGEXP
    }

    fn members(&self) -> Vec<(&'static str, Self::Member)> {
        RegExpMember::ALL
            .iter()
            .map(|&member| (member.name(), member))
            .collect()
    }

    fn get(&self, member: Self::Member, identity: &TjsString) -> Option<Variant> {
        if member == RegExpMember::Last {
            return Some(self.last.read());
        }
        if member == RegExpMember::Finalize {
            return Some(empty_method(identity.clone()));
        }
        if member.arity().is_some() {
            return Some(refused_method(identity.clone()));
        }
        None
    }

    fn call(
        &self,
        member: Self::Member,
        _arguments: &[Variant],
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        if member == RegExpMember::Finalize {
            return Ok(Variant::Void);
        }
        Err(ObjectError::CallNotServed)
    }

    fn needs_instance(&self, member: Self::Member) -> bool {
        member.is_instance_property()
    }

    fn instance_only_write(&self, member: Self::Member) -> ObjectError {
        if member.is_writable() {
            invalid_object_context()
        } else {
            regexp_access_denied()
        }
    }

    fn construct(&self, arguments: &[Variant]) -> Result<Variant, ObjectError> {
        let object = TrackedRegExp::new(arguments, Rc::downgrade(&self.last))?;
        let weak = Rc::downgrade(&object);
        let receiver: Rc<dyn Dispatch> = object.clone();
        class_named_member(REGEXP, &receiver, move |arguments, _objthis| {
            let object = weak.upgrade().ok_or(ObjectError::InvalidObject)?;
            object
                .inner
                .state_mut()
                .compile(arguments)
                .map(|()| Variant::Void)
                .map_err(regexp_error)
        })?;
        Ok(object_value(receiver))
    }
}

/// The date class object.
struct DateClass {
    /// The system zone's standard offset, or the failure that reading it gave.
    zone: Result<i64, ZoneError>,
}

impl DateClass {
    /// The offset a class operation places a date at.
    fn offset(&self) -> Result<i64, ObjectError> {
        self.zone.clone().map_err(|_| ObjectError::CallNotServed)
    }
}

impl Class for DateClass {
    type Member = DateMember;

    fn name(&self) -> &'static str {
        date::CLASS_NAME
    }

    fn members(&self) -> Vec<(&'static str, Self::Member)> {
        DateMember::ALL
            .iter()
            .map(|&member| (member.name(), member))
            .collect()
    }

    fn get(&self, member: Self::Member, identity: &TjsString) -> Option<Variant> {
        if member == DateMember::Finalize {
            return Some(empty_method(identity.clone()));
        }
        if member != DateMember::GetTimezoneOffset {
            return Some(refused_method(identity.clone()));
        }
        let zone = self.zone.clone();
        let identity = identity.clone();
        Some(method(identity, move |arguments, _objthis| {
            let offset = zone.clone().map_err(|_| ObjectError::CallNotServed)?;
            let mut date = Date { seconds: 0, offset };
            DateMember::GetTimezoneOffset
                .call(&mut date, arguments)
                .map_err(date_error)
        }))
    }

    fn call(
        &self,
        member: Self::Member,
        arguments: &[Variant],
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        match member {
            DateMember::Finalize => Ok(Variant::Void),
            DateMember::GetTimezoneOffset => {
                let mut date = Date {
                    seconds: 0,
                    offset: self.offset()?,
                };
                member.call(&mut date, arguments).map_err(date_error)
            }
            _ => Err(invalid_object_context()),
        }
    }

    fn construct(&self, arguments: &[Variant]) -> Result<Variant, ObjectError> {
        let date = Date::new(arguments, self.offset()?).map_err(date_error)?;
        let object = Rc::new(DateObject::new(date));
        let weak = Rc::downgrade(&object);
        let zone = self.zone.clone();
        let receiver: Rc<dyn Dispatch> = object.clone();
        class_named_member(date::CLASS_NAME, &receiver, move |arguments, _objthis| {
            let zone = zone.clone().map_err(|_| ObjectError::CallNotServed)?;
            let date = Date::new(arguments, zone).map_err(date_error)?;
            let object = weak.upgrade().ok_or(ObjectError::InvalidObject)?;
            *object.state.borrow_mut() = date;
            Ok(Variant::Void)
        })?;
        Ok(object_value(receiver))
    }
}

/// The dictionary class object.
struct DictionaryClass {
    /// The instances the class made, held weakly so the class does not keep
    /// them alive.
    instances: Rc<RefCell<Vec<Weak<Dictionary>>>>,
}

impl Class for DictionaryClass {
    type Member = DictionaryMember;

    fn name(&self) -> &'static str {
        DICTIONARY
    }

    fn members(&self) -> Vec<(&'static str, Self::Member)> {
        DictionaryMember::all()
            .map(|member| (member.name(), member))
            .collect()
    }

    fn get(&self, member: Self::Member, identity: &TjsString) -> Option<Variant> {
        let instances = Rc::clone(&self.instances);
        let identity = identity.clone();
        Some(method(identity, move |arguments, objthis| {
            dictionary_member_call(member, arguments, objthis, &instances)
        }))
    }

    fn call(
        &self,
        member: Self::Member,
        arguments: &[Variant],
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        dictionary_member_call(member, arguments, objthis, &self.instances)
    }

    fn construct(&self, _arguments: &[Variant]) -> Result<Variant, ObjectError> {
        let dictionary = Rc::new(Dictionary::new());
        {
            let mut instances = self.instances.borrow_mut();
            instances.retain(|weak| weak.strong_count() > 0);
            instances.push(Rc::downgrade(&dictionary));
        }
        let object: Rc<dyn Dispatch> = dictionary;
        Ok(object_value(object))
    }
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

/// The array class object.
///
/// The members are the array module's own table, so the class object and an
/// instance publish one set of names. A member call runs on the array the
/// receiver is, when this class made it: the class holds its instances weakly,
/// by identity, which is the rule the dictionary class follows.
struct ArrayClass {
    /// The instances the class made, held weakly so the class does not keep
    /// them alive.
    instances: Rc<RefCell<Vec<Weak<ArrayObject>>>>,
}

impl Class for ArrayClass {
    type Member = ArrayMember;

    fn name(&self) -> &'static str {
        ARRAY
    }

    fn members(&self) -> Vec<(&'static str, Self::Member)> {
        ArrayMember::names()
            .map(|name| {
                let member = ArrayMember::lookup(&TjsString::from(name))
                    .expect("every published array name has a member");
                (name, member)
            })
            .collect()
    }

    fn get(&self, member: Self::Member, identity: &TjsString) -> Option<Variant> {
        // the class object is no instance, so a property has no value there;
        // the engine's class object cannot answer one either
        member.min_params()?;
        let instances = Rc::clone(&self.instances);
        let identity = identity.clone();
        Some(method(identity, move |arguments, objthis| {
            let array = array_receiver(&instances, objthis).ok_or(ObjectError::CallNotServed)?;
            member.call(&array, arguments)
        }))
    }

    fn call(
        &self,
        member: Self::Member,
        arguments: &[Variant],
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        let array = array_receiver(&self.instances, objthis).ok_or(ObjectError::CallNotServed)?;
        member.call(&array, arguments)
    }

    fn construct(&self, _arguments: &[Variant]) -> Result<Variant, ObjectError> {
        let array = Rc::new(ArrayObject::new());
        {
            let mut instances = self.instances.borrow_mut();
            instances.retain(|weak| weak.strong_count() > 0);
            instances.push(Rc::downgrade(&array));
        }
        let object: Rc<dyn Dispatch> = array;
        Ok(object_value(object))
    }
}

/// The array the receiver is, when this class made it.
///
/// The receiver and the instance are one object: the same sequence behind the
/// dispatch value, whatever route reached it. A receiver the class did not make
/// has no array to run a member on.
fn array_receiver(
    instances: &RefCell<Vec<Weak<ArrayObject>>>,
    objthis: Option<&dyn Dispatch>,
) -> Option<Rc<ArrayObject>> {
    let object = objthis?;
    let mut instances = instances.borrow_mut();
    instances.retain(|weak| weak.strong_count() > 0);
    instances.iter().find_map(|weak| {
        let array = weak.upgrade()?;
        if identity(object) != identity(&*array) {
            return None;
        }
        Some(array)
    })
}

thread_local! {
    /// The last match's instance, shared by every registry in one engine process.
    static LAST_REGEXP: Rc<LastRegExp> = Rc::new(LastRegExp::default());
}

/// The value the last `test` or `exec` recorded for the class object.
#[derive(Default)]
struct LastRegExp {
    /// The instance, or the empty value before the first call.
    value: RefCell<Option<Variant>>,
}

impl LastRegExp {
    /// The value a read of `RegExp.last` answers.
    fn read(&self) -> Variant {
        match self.value.borrow().clone() {
            Some(value) => value,
            None => Variant::Void,
        }
    }

    /// Records the instance a call ran on.
    fn record(&self, value: Variant) {
        *self.value.borrow_mut() = Some(value);
    }
}

/// A `RegExp` instance, with the class static it feeds.
struct TrackedRegExp {
    /// The instance's own members.
    inner: Rc<RegExpObject>,
    /// The class static, which is held weakly so the instance does not keep
    /// its class alive.
    last: Weak<LastRegExp>,
    /// The object itself, for the value the class static holds.
    this: Weak<TrackedRegExp>,
}

impl TrackedRegExp {
    /// The instance a construction makes.
    fn new(arguments: &[Variant], last: Weak<LastRegExp>) -> Result<Rc<Self>, ObjectError> {
        let inner = RegExpObject::new(arguments).map_err(regexp_error)?;
        Ok(Rc::new_cyclic(|this| Self {
            inner,
            last,
            this: this.clone(),
        }))
    }

    /// Records this instance as the class static's value.
    fn record(&self) {
        record_last(&self.last, &self.this);
    }
}

impl Dispatch for TrackedRegExp {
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
        let value = self.inner.prop_get(name, flags, objthis)?;
        let tracks = matches!(
            RegExpMember::lookup(name),
            Some(RegExpMember::Test | RegExpMember::Exec)
        );
        if !tracks {
            return Ok(value);
        }
        let last = self.last.clone();
        let this = self.this.clone();
        let none = TjsString::new();
        let identity = native_identity(&TjsString::from(REGEXP), name);
        Ok(method(identity, move |arguments, _objthis| {
            let answer = call_value(&value, &none, arguments)?;
            record_last(&last, &this);
            Ok(answer)
        }))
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

    /// A name the instance holds is the member a call reaches, so a function a
    /// script stored on the instance runs when the call names it. A name the
    /// instance does not hold is the class table's, which `func_call` answers.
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
        let tracks = matches!(
            RegExpMember::lookup(name),
            Some(RegExpMember::Test | RegExpMember::Exec)
        );
        let answer = self.inner.func_call(name, argv, objthis)?;
        if tracks {
            self.record();
        }
        Ok(answer)
    }

    fn engine_id(&self) -> Option<crate::Tjs2ValueId> {
        self.inner.engine_id()
    }

    fn rust_member(&self, name: &TjsString) -> Option<Variant> {
        self.inner.rust_member(name)
    }
}

/// A generator instance.
struct RandomGeneratorObject {
    /// The generator's state.
    state: Rc<RefCell<RandomGenerator>>,
    /// Members a script added to the instance, and the object's class names.
    members: CustomObject,
}

impl Dispatch for RandomGeneratorObject {
    fn object_id(&self) -> Option<u64> {
        self.members.object_id()
    }

    fn mirror_generation(&self) -> Option<u64> {
        self.members.mirror_generation()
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
        match self.members.prop_get(name, flags, objthis) {
            Ok(value) => return Ok(value),
            Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist) => {}
            Err(error) => return Err(error),
        }
        let Some(member) = RandomGeneratorMember::lookup(name) else {
            return Err(ObjectError::MemberNotFound);
        };
        let state = Rc::clone(&self.state);
        let identity = native_identity(&TjsString::from(RANDOM_GENERATOR), name);
        Ok(method(identity, move |arguments, _objthis| {
            let mut generator = state.borrow_mut();
            member
                .call(&mut generator, arguments, fresh_seed())
                .map_err(|_| ObjectError::CallNotServed)
        }))
    }

    fn prop_set(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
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
                if name.eq_str(RANDOM_GENERATOR) {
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
        for member in RandomGeneratorMember::ALL {
            let name = TjsString::from(member.name());
            if seen.contains(&name) {
                continue;
            }
            let value = if flags.contains(MemberFlags::ENUM_NO_VALUE) {
                Variant::Void
            } else {
                let state = Rc::clone(&self.state);
                let identity = native_identity(&TjsString::from(RANDOM_GENERATOR), &name);
                method(identity, move |arguments, _objthis| {
                    let mut generator = state.borrow_mut();
                    member
                        .call(&mut generator, arguments, fresh_seed())
                        .map_err(|_| ObjectError::CallNotServed)
                })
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

    /// A name the instance holds is the member a call reaches, so a function a
    /// script stored on the instance runs when the call names it. A name the
    /// instance does not hold is the class table's, which `func_call` answers.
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
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        let Some(member) = RandomGeneratorMember::lookup(name) else {
            return Err(ObjectError::CallNotServed);
        };
        let arguments = argv.unwrap_or(&[]);
        let mut generator = self.state.borrow_mut();
        member
            .call(&mut generator, arguments, fresh_seed())
            .map_err(|_| ObjectError::CallNotServed)
    }
}

/// A date instance.
struct DateObject {
    /// The instant and the zone its fields are placed in.
    state: Rc<RefCell<Date>>,
    /// Members a script added to the instance, and the object's class names.
    members: CustomObject,
}

impl DateObject {
    /// The instance a construction makes.
    fn new(date: Date) -> Self {
        Self {
            state: Rc::new(RefCell::new(date)),
            members: CustomObject::new([TjsString::from(date::CLASS_NAME)]),
        }
    }
}

impl Dispatch for DateObject {
    fn object_id(&self) -> Option<u64> {
        self.members.object_id()
    }

    fn mirror_generation(&self) -> Option<u64> {
        self.members.mirror_generation()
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
        match self.members.prop_get(name, flags, objthis) {
            Ok(value) => return Ok(value),
            Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist) => {}
            Err(error) => return Err(error),
        }
        let Some(member) = DateMember::lookup(name) else {
            return Err(ObjectError::MemberNotFound);
        };
        let state = Rc::clone(&self.state);
        let identity = native_identity(&TjsString::from(date::CLASS_NAME), name);
        Ok(method(identity, move |arguments, _objthis| {
            let mut date = state.borrow_mut();
            member.call(&mut date, arguments).map_err(date_error)
        }))
    }

    fn prop_set(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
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
                if name.eq_str(date::CLASS_NAME) {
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
        for member in DateMember::ALL {
            let name = TjsString::from(member.name());
            if seen.contains(&name) {
                continue;
            }
            let value = if flags.contains(MemberFlags::ENUM_NO_VALUE) {
                Variant::Void
            } else {
                let state = Rc::clone(&self.state);
                let identity = native_identity(&TjsString::from(date::CLASS_NAME), &name);
                method(identity, move |arguments, _objthis| {
                    let mut date = state.borrow_mut();
                    member.call(&mut date, arguments).map_err(date_error)
                })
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

    /// A name the instance holds is the member a call reaches, so a function a
    /// script stored on the instance runs when the call names it. A name the
    /// instance does not hold is the class table's, which `func_call` answers.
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
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        let Some(member) = DateMember::lookup(name) else {
            return Err(ObjectError::CallNotServed);
        };
        let arguments = argv.unwrap_or(&[]);
        let mut date = self.state.borrow_mut();
        member.call(&mut date, arguments).map_err(date_error)
    }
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
    owner: TjsString,
    /// The member name a call retry asks the receiver for.
    name: TjsString,
    /// The value the class object published.
    inner: Rc<dyn Dispatch>,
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
                        .any(|class| class == &self.owner) =>
            {
                receiver.func_call(&self.name, argv, Some(receiver))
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
fn named_native_value(owner: TjsString, name: TjsString, value: Variant) -> Variant {
    match value {
        Variant::Object(closure) => match closure.object() {
            Some(inner) => {
                let inner = Rc::clone(inner);
                let view: Rc<dyn Dispatch> = Rc::new(NativeMemberView { owner, name, inner });
                Variant::Object(Closure::with(Some(view), closure.objthis().cloned()))
            }
            None => Variant::Object(closure),
        },
        other => other,
    }
}

/// The type text a native member's callable value carries.
fn native_identity(class: &TjsString, member: &TjsString) -> TjsString {
    TjsString::from(format!("(native function) {class}.{member}"))
}

/// The method a member read answers.
fn method(
    identity: TjsString,
    call: impl Fn(&[Variant], Option<&dyn Dispatch>) -> Result<Variant, ObjectError> + 'static,
) -> Variant {
    let object: Rc<dyn Dispatch> = Rc::new(NativeMethod {
        call: Box::new(call),
        id: next_object_id(),
        kind: Some(identity),
    });
    object_value(object)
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
fn class_named_member(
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
        kind: Some(TjsString::from(format!(
            "(native function) {class}.{class}"
        ))),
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
fn empty_method(identity: TjsString) -> Variant {
    method(identity, |_arguments, _objthis| Ok(Variant::Void))
}

/// A method a class object publishes but cannot run without an instance.
fn refused_method(identity: TjsString) -> Variant {
    method(identity, |_arguments, _objthis| {
        Err(ObjectError::CallNotServed)
    })
}

/// The object value a dispatch object becomes.
fn object_value(object: Rc<dyn Dispatch>) -> Variant {
    Variant::Object(Closure::bound(object))
}

/// The value a class object becomes: the class itself, with no receiver.
fn class_value(object: Rc<dyn Dispatch>) -> Variant {
    Variant::Object(Closure::new(object))
}

/// Records the instance a `test` or `exec` call ran on.
fn record_last(last: &Weak<LastRegExp>, this: &Weak<TrackedRegExp>) {
    let (Some(last), Some(this)) = (last.upgrade(), this.upgrade()) else {
        return;
    };
    let object: Rc<dyn Dispatch> = this;
    last.record(Variant::Object(Closure::bound(object)));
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

/// The seed a generator uses when a call gives none.
fn fresh_seed() -> Seed {
    Seed::Time(clock_word())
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
    use crate::Tjs2Engine;
    use crate::vm::runtime::string::TjsString;
    use crate::vm::runtime::test_support::vm_lock;
    use crate::vm::runtime::variant::Variant;

    /// Compares the Rust executor with the compiled engine's live answer.
    fn compare_script_answer(name: &str, script: &str) {
        let engine = Tjs2Engine::new().expect("the compiled engine starts");
        let compiled = engine
            .exec_script_cpp(script, name)
            .map_err(|error| error.to_string());
        drop(engine);

        let engine = Tjs2Engine::new().expect("the Rust engine starts");
        let rust = engine
            .exec_script_rust(script, name)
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
        let object = closure.object().expect("the class object is present");
        assert!(
            closure.objthis().is_none(),
            "a class object carries no receiver"
        );
        assert_eq!(
            object.text_type(),
            Some(TjsString::from("(native class) Dictionary"))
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
