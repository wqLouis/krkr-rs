//! The member surface of an object, and the custom object that holds members.
//!
//! A script object is reached through one surface: read a member, write one,
//! delete one, enumerate them, ask whether it belongs to a class, list its
//! class names, and invalidate it. [`Dispatch`] is that surface in Rust terms,
//! and [`CustomObject`] is the object every script dictionary and every plain
//! object is: a member map with a value per member.
//!
//! # The member record
//!
//! A member holds a value. A member can also carry a **property**: a getter
//! and a setter that stand in for the value, where the value is what the
//! member reads as when the property is not invoked. A read invokes the
//! getter unless the flags ignore properties; a write invokes the setter the
//! same way, and a property that answers "not served" falls back to the
//! member's value, which is also what a member without a property simply
//! holds.
//!
//! # The flags
//!
//! [`MemberFlags`] carries what the surface is asked to do: create a member
//! that is not there, require one that is, ignore a member's property, mark a
//! member hidden or static, and skip values while enumerating. The rules the
//! flags select are in [`CustomObject`]'s implementations.
//!
//! # The property seam
//!
//! A property's getter and setter are [`PropertyCall`] trait objects. The
//! object model knows only that a read answers a value and a write takes one;
//! the interpreter implements the trait in terms of a script closure. That is
//! the one seam this part leaves open, and it is why a member whose *value* is
//! a property object is not served by that object's default member here: the
//! store answers the object with the write it could not take
//! ([`Dispatch::prop_set_through`]), and the machine that runs code serves it.
//!
//! # The identity
//!
//! Every [`CustomObject`] carries an id the object model hands out once and
//! never again, and no script sees it. It is what a member site remembers an
//! object by ([`MemberSite`]), so a site can name no object but the one it
//! recorded and an entry cannot outlive its object. A runtime is
//! single-threaded — an object is an `Rc` — so a counter per thread names every
//! object of that thread's runtime.

use std::cell::{Cell, RefCell};
use std::ops::BitOr;
use std::rc::{Rc, Weak};

use super::cache::MemberSite;
#[cfg(test)]
use super::cache::tally;
use super::member::MemberMap;
use super::message::{self, TJS_ACCESS_DENIED};
use super::number::Number;
use super::string::TjsString;
use super::variant::{Closure, Variant};
use crate::Tjs2ValueId;
use crate::vm::codegen::context::ContextType;
use crate::vm::runtime::exec::ContextObject;

/// A native class's named constructor installed on an instance or a subclass
/// receiver.
pub type NamedConstructor = Rc<
    dyn Fn(
        &[Variant],
        &Rc<dyn crate::vm::runtime::natives::seam::NativeObject>,
    ) -> Result<Variant, ObjectError>,
>;

/// What a member surface call is asked to do.
///
/// The bits are the ones the engine's surface uses, so a caller mirroring an
/// engine flag value can build one with [`MemberFlags::from_bits`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemberFlags(u32);

impl MemberFlags {
    /// No flag: a plain call.
    pub const NONE: Self = Self(0);

    /// Create the member when it is not there yet.
    pub const ENSURE: Self = Self(0x0000_0200);

    /// The member must exist; the call fails when it does not.
    pub const MUST_EXIST: Self = Self(0x0000_0400);

    /// Read or write the member's value without invoking its property.
    pub const IGNORE_PROPERTY: Self = Self(0x0000_0800);

    /// The member is hidden.
    pub const HIDDEN: Self = Self(0x0000_1000);

    /// The member is static.
    pub const STATIC: Self = Self(0x0001_0000);

    /// Enumerating does not retrieve the members' values.
    pub const ENUM_NO_VALUE: Self = Self(0x0010_0000);

    /// The flags the given bits name.
    pub fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    /// The bits.
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// Whether every flag of `other` is set.
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl BitOr for MemberFlags {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// The failure of a member surface call.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum ObjectError {
    /// The name names no member.
    #[error("the member does not exist")]
    MemberNotFound,

    /// The name names no member, and the caller required one.
    #[error("the member must exist")]
    MemberMustExist,

    /// The object cannot serve the call: a property answered that it does not
    /// have the read or the write, or a value was asked to be invoked or
    /// constructed and it is not a function or a class.
    #[error("the object cannot serve the call")]
    CallNotServed,

    /// The object has no default member: the memberless read or write reaches a
    /// value that is not a function and declares no default method or property
    /// of its own.
    #[error("the object has no default member")]
    InvalidType,

    /// The member takes a different number of arguments than the call gave.
    #[error("the member does not accept this many arguments")]
    ParameterCount,

    /// A native member call tried to write an argument slot the call does not
    /// have.
    #[error("out-param index out of range")]
    ArgumentOutOfRange,

    /// The name is a declared property, and a property has no call of its own.
    #[error("the member is a property")]
    NotImplemented,

    /// The object has been invalidated.
    #[error("the object is invalid")]
    InvalidObject,

    /// The object has no identity in its runtime, so no engine anchor can name
    /// it.
    #[error("the object has no identity in this runtime")]
    NoIdentity,

    /// The engine has no canonical retention for an id used as an anchor key.
    #[error("the engine has no canonical id for the value")]
    NoCanonicalId,

    /// The engine's own entry refused the operation, and its message is the
    /// text.
    ///
    /// A native member reports its own failures — a storage that is not
    /// there, an argument it cannot use — and the message it reports is the
    /// one its own VM raises. The text therefore travels to the script as the
    /// raise's own text: a script that fails to reach a storage reads that,
    /// not a summary of the refusal.
    ///
    /// The text is one word, so a failure that carries it is still its reason
    /// and one pointer.
    #[error("{0}")]
    Engine(TjsString),
}

/// The refusal of a native class member reached without an instance of its
/// class.
///
/// A class member looks up its instance on the receiver, before it reads any
/// argument. A receiver that is not one of the class's instances fails that
/// lookup and answers with the message text a script can catch.
pub fn invalid_object_context() -> ObjectError {
    ObjectError::Engine(TjsString::from("Invalid object context"))
}

/// The failure a write to a read-only property reports.
pub(crate) fn read_only_property() -> ObjectError {
    let text = message::format(TJS_ACCESS_DENIED, &[])
        .unwrap_or_else(|| String::from("Invalid operation for Read-only or Write-only property"));
    ObjectError::Engine(TjsString::from(text))
}

/// The caller's frame, as a native member call sees it.
///
/// The two entries are the ones a native method uses to talk back to its
/// caller: whether the caller keeps the answer, and the caller's argument
/// slots.
pub trait CallerFrame {
    /// Whether the caller keeps the call's answer.
    fn result_needed(&self) -> bool;

    /// The receiver the call handed over, when it handed one.
    fn receiver(&self) -> Option<&Rc<dyn Dispatch>> {
        None
    }

    /// The global object the calling machine's frames resolve names through.
    fn global(&self) -> Option<&Rc<dyn Dispatch>> {
        None
    }

    /// Writes `value` into the caller's argument slot `index`.
    ///
    /// # Errors
    ///
    /// [`ObjectError::ArgumentOutOfRange`] when the call has no such slot.
    fn set_arg(&mut self, index: usize, value: &Variant) -> Result<(), ObjectError>;
}

/// The call a property member makes for a read or a write.
///
/// The interpreter implements this in terms of a script closure; the object
/// model knows only that a read answers a value and a write takes one.
pub trait PropertyCall {
    /// Calls the property.
    ///
    /// `value` is what a write stores and `None` for a read; `objthis` is the
    /// receiver the member was reached on. A read answers the value the
    /// property produced, and a write's answer is not used. A call the
    /// property cannot serve answers [`ObjectError::CallNotServed`], and the
    /// member's stored value stands in for it; any other error travels to the
    /// caller unchanged.
    fn call(
        &self,
        value: Option<&Variant>,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError>;
}

/// A property member's calls; either of them may be absent.
#[derive(Clone, Default)]
pub struct Property {
    /// The getter, called by a read.
    getter: Option<Rc<dyn PropertyCall>>,
    /// The setter, called by a write.
    setter: Option<Rc<dyn PropertyCall>>,
}

impl Property {
    /// A property with the given getter and setter.
    pub fn new(getter: Option<Rc<dyn PropertyCall>>, setter: Option<Rc<dyn PropertyCall>>) -> Self {
        Self { getter, setter }
    }

    /// The value a read answers: the getter's, or `value` when the getter is
    /// absent or answers that it cannot serve the read.
    ///
    /// `value` is moved into the answer, so a member cloned out of its map is
    /// not cloned a second time for the read.
    fn read(&self, value: Variant, objthis: Option<&dyn Dispatch>) -> Result<Variant, ObjectError> {
        let Some(getter) = &self.getter else {
            return Ok(value);
        };
        match getter.call(None, objthis) {
            Ok(answer) => Ok(answer),
            Err(ObjectError::CallNotServed) => Ok(value),
            Err(error) => Err(error),
        }
    }

    /// Whether a write goes to the setter.
    ///
    /// Answers `Ok(true)` when the setter took the write, `Ok(false)` when the
    /// member's value takes it, and the setter's error otherwise.
    fn write(&self, value: &Variant, objthis: Option<&dyn Dispatch>) -> Result<bool, ObjectError> {
        let Some(setter) = &self.setter else {
            return Err(read_only_property());
        };
        match setter.call(Some(value), objthis) {
            Ok(_) => Ok(true),
            Err(ObjectError::CallNotServed) => Ok(false),
            Err(error) => Err(error),
        }
    }
}

/// Binds a native member callable read from an object to the receiver that
/// read it, matching the receiver the engine gives class members when it
/// copies them onto an instance.
pub(crate) fn bind_member_receiver(value: Variant, receiver: Option<&dyn Dispatch>) -> Variant {
    if let Variant::Object(closure) = &value
        && closure.objthis().is_none()
        && closure
            .object()
            .is_some_and(|object| object.binds_member_receiver())
        && let Some(handle) = receiver.and_then(Dispatch::owned_handle)
    {
        return Variant::Object(closure.rebind(Some(handle)));
    }
    value
}

/// The member flags a member carries, in the bits an enumeration reports them
/// in: the ones a write sets and a read never touches.
const CARRIED_FLAGS: u32 = MemberFlags::HIDDEN.bits() | MemberFlags::STATIC.bits();

/// The value a member holds.
///
/// A closure whose receiver is the object that holds it keeps that receiver
/// weakly: the object's own member must not hold it strongly, or the object
/// can never be released. Reading the member answers a strong receiver while
/// the object is alive.
#[derive(Clone)]
struct StoredValue {
    /// The member value, with a self receiver stripped when one was stored.
    value: Variant,
    /// The holder of a stripped self receiver.
    weak_receiver: Option<Weak<dyn Dispatch>>,
}

impl StoredValue {
    /// A stored value, holding a self-bound closure's receiver weakly.
    fn new(object_id: u64, value: Variant) -> Self {
        if let Variant::Object(closure) = &value
            && let Some(receiver) = closure.objthis()
            && receiver.object_id() == Some(object_id)
        {
            // A view that stands in front of the object reports the object's id
            // but is a temporary handle of its own; the receiver kept weakly is
            // the object the handle names, so the view's death does not drop the
            // receiver.
            let owner = receiver
                .owned_handle()
                .filter(|owner| owner.object_id() == Some(object_id))
                .unwrap_or_else(|| Rc::clone(receiver));
            return Self {
                value: Variant::Object(closure.rebind(None)),
                weak_receiver: Some(Rc::downgrade(&owner)),
            };
        }
        Self {
            value,
            weak_receiver: None,
        }
    }

    /// The value a read answers, with the holder bound back as its receiver.
    fn get(&self, object_id: u64) -> Variant {
        if let Some(receiver) = self
            .weak_receiver
            .as_ref()
            .and_then(Weak::upgrade)
            .filter(|receiver| receiver.object_id() == Some(object_id))
            && let Variant::Object(closure) = &self.value
        {
            return Variant::Object(closure.rebind(Some(receiver)));
        }
        self.value.clone()
    }

    /// Stores a written value, keeping scalar replacements in place.
    fn set(&mut self, object_id: u64, value: &Variant) {
        if self.weak_receiver.is_none() {
            match (&mut self.value, value) {
                (Variant::Integer(dst), Variant::Integer(src)) => {
                    *dst = *src;
                    return;
                }
                (Variant::Real(dst), Variant::Real(src)) => {
                    *dst = *src;
                    return;
                }
                _ => {}
            }
        }
        *self = Self::new(object_id, value.clone());
    }
}

/// One member of a [`CustomObject`].
#[derive(Clone)]
struct Member {
    /// The value the member holds, and what it reads as when its property is
    /// not invoked.
    value: StoredValue,
    /// The property's calls, when the member is a property.
    property: Option<Box<Property>>,
    /// The flags the member surface reports for the member, in the bits it
    /// reports them in.
    flags: u32,
    /// The generation at which this member last took a new value.
    changed: u64,
}

impl Member {
    /// A member that holds a value and nothing else.
    fn value(object_id: u64, value: Variant) -> Self {
        Self {
            value: StoredValue::new(object_id, value),
            property: None,
            flags: MemberFlags::NONE.bits(),
            changed: 0,
        }
    }
}

/// The generation a mirror recorded and the members written since it.
pub type MirrorChanges = (u64, Vec<(TjsString, Variant)>);

/// The member surface of an object.
///
/// Every call answers a typed failure instead of a fabricated value: a member
/// that is not there, a member the caller required, a call a property cannot
/// serve, a member that takes a different number of arguments, a declared
/// property that has no call of its own, and an invalidated object are told
/// apart by [`ObjectError`].
pub trait Dispatch {
    /// Reads the member `name`.
    ///
    /// When the member is a property and `flags` does not contain
    /// [`MemberFlags::IGNORE_PROPERTY`], the getter answers the value.
    /// [`MemberFlags::ENSURE`] creates the member as an empty value first.
    fn prop_get(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError>;

    /// Reads the member `name`, and remembers in `site` where the read found it
    /// so that the instruction naming the member can ask again without the
    /// probe.
    ///
    /// `None` is a read no instruction site asked about, and it is exactly
    /// [`Self::prop_get`]. `Some` is a read an instruction names: an object whose
    /// members are a store a location can name ([`CustomObject`]) answers it from
    /// the site when the site names that store at the generation it is at, and
    /// the probe otherwise, which is then what the site is recorded from. Every
    /// other object answers this the way it answers [`Self::prop_get`]: it has no
    /// location to remember, and the site keeps none.
    ///
    /// The site measures one name — the instruction's own constant — and the
    /// store checks that the member a location names is filed under that name's
    /// hash, so a site handed another name answers nothing.
    fn prop_get_with(
        &self,
        _site: Option<&MemberSite>,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.prop_get(name, flags, objthis)
    }

    /// Reads the object's default member: the member a value reached through
    /// `&` and then read through `*` answers with.
    ///
    /// A default member belongs to the object and to no name: a property object
    /// answers it with its getter, and an object that declares none answers
    /// [`ObjectError::InvalidType`], which is the language's answer for a value
    /// that is not a function and has no method or property of that kind. The
    /// entry takes no name and no flags, because there is no member to look up
    /// and no store to keep the answer in.
    fn prop_get_default(&self, _objthis: Option<&dyn Dispatch>) -> Result<Variant, ObjectError> {
        if !self.is_valid() {
            return Err(ObjectError::InvalidObject);
        }
        Err(ObjectError::InvalidType)
    }

    /// Whether this object is a property object whose default member serves
    /// its accessors.
    fn is_property_object(&self) -> bool {
        false
    }

    /// Writes the object's default member; see [`Self::prop_get_default`].
    fn prop_set_default(
        &self,
        _value: &Variant,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        if !self.is_valid() {
            return Err(ObjectError::InvalidObject);
        }
        Err(ObjectError::InvalidType)
    }

    /// Writes `value` to the member `name`.
    ///
    /// [`MemberFlags::ENSURE`] creates the member, and
    /// [`MemberFlags::MUST_EXIST`] makes an absent member the failure
    /// [`ObjectError::MemberMustExist`] instead. When the member is a property
    /// and the flags do not ignore properties, the setter takes the write.
    /// [`MemberFlags::HIDDEN`] and [`MemberFlags::STATIC`] set the member's
    /// reported flags.
    fn prop_set(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError>;

    /// Writes `value` to the member `name`, remembering where a direct member
    /// instruction found it in `site`.
    ///
    /// `None` is exactly [`Self::prop_set_through`]. A store that owns its
    /// members answers an existing member at the site's location after checking
    /// the object's id, the map's generation and the name's hash. A miss takes
    /// [`Self::prop_set_through`]'s path and records only a member it found.
    fn prop_set_through_with(
        &self,
        _site: Option<&MemberSite>,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Option<Closure>, ObjectError> {
        self.prop_set_through(name, flags, value, objthis)
    }

    /// Writes `value` to the member `name`, and answers the property object the
    /// member holds instead when the write belongs to it.
    ///
    /// A member whose current value is a property object is written **through**
    /// that object rather than over it, and running a property's setter is
    /// running code: the store cannot serve it. So the write that finds such a
    /// member writes nothing and answers the object, which the caller writes
    /// with. `Ok(None)` is a write; `Ok(Some(held))` answers the property object
    /// the member holds, and a member that is a property of its own takes the
    /// write like any other. The flags are [`Self::prop_set`]'s: a write that
    /// ignores properties takes the member itself.
    ///
    /// The default reads the member and then writes it. A store that owns its
    /// members answers both from the one member it found, which is what keeps a
    /// write to a member of a plain object to one lookup. A surface that does
    /// not answer the name as a value has no property to write through, so the
    /// write goes to the surface itself.
    fn prop_set_through(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Option<Closure>, ObjectError> {
        if !flags.contains(MemberFlags::IGNORE_PROPERTY) {
            match self.prop_get(name, MemberFlags::IGNORE_PROPERTY, objthis) {
                Ok(held) => {
                    if let Some(property) = property_object(&held) {
                        return Ok(Some(property.clone()));
                    }
                }
                Err(
                    ObjectError::MemberNotFound
                    | ObjectError::MemberMustExist
                    | ObjectError::CallNotServed
                    | ObjectError::NotImplemented,
                ) => {}
                Err(error) => return Err(error),
            }
        }
        self.prop_set(name, flags, value, objthis).map(|()| None)
    }

    /// Removes the member `name`.
    fn delete_member(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError>;

    /// Walks the members, answering each name, its flags and its value.
    ///
    /// The walk stops when the callback answers `false`. With
    /// [`MemberFlags::ENUM_NO_VALUE`] no value is retrieved and the callback
    /// receives the empty variant; otherwise a property's getter answers,
    /// unless the flags ignore properties.
    fn enum_members(
        &self,
        flags: MemberFlags,
        callback: &mut dyn FnMut(&TjsString, u32, &Variant) -> bool,
    ) -> Result<(), ObjectError>;

    /// Whether the object belongs to `class`.
    ///
    /// Every object belongs to `"Object"`; the other answers come from the
    /// class names the object carries.
    fn is_instance_of(
        &self,
        class: &TjsString,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<bool, ObjectError>;

    /// The class names the object carries.
    fn class_names(&self) -> Vec<TjsString>;

    /// The type text the object's text form carries after its handle.
    ///
    /// A script object's text form names its class or says that it is code
    /// with no class name of its own. An object whose text form names no type
    /// answers `None`.
    fn text_type(&self) -> Option<TjsString> {
        if self.context().is_some() {
            return Some(TjsString::from("unknown type"));
        }
        self.class_names()
            .first()
            .map(|class| TjsString::from(format!("instance of class {class}")))
    }

    /// Adds a class name to the object.
    ///
    /// The names an object carries are how a class question is answered, so an
    /// object that cannot hold one cannot answer it. Every object can: the name
    /// is appended to the list the object already keeps, and both the list and
    /// the class question read that one list.
    fn add_class_name(&self, name: &TjsString) -> Result<(), ObjectError>;

    /// Sets the object's type text verbatim; an empty text clears it.
    fn set_object_type(&self, _text: Option<TjsString>) -> Result<(), ObjectError> {
        Err(ObjectError::CallNotServed)
    }

    /// Sets the class name the object's text form names.
    fn set_class_display(&self, _name: &TjsString) -> Result<(), ObjectError> {
        Err(ObjectError::CallNotServed)
    }

    /// Enables the object's `missing` member handler.
    fn set_call_missing(&self) -> Result<(), ObjectError> {
        Err(ObjectError::CallNotServed)
    }

    /// The engine's retained id for the object, when the object stands for
    /// one.
    ///
    /// An object the engine owns — the one a script's value names, reached
    /// through the engine's interface — answers the id the engine knows it
    /// by, so a value that holds it can cross into an engine call. Every
    /// object the Rust object model owns answers `None`: it has no engine id,
    /// and none is invented from its address, because an address is not a
    /// handle.
    fn engine_id(&self) -> Option<Tjs2ValueId> {
        None
    }

    /// This object's id in its runtime, when the object model gives it one.
    ///
    /// The id comes from a counter that moves forward for every object a
    /// runtime makes and never hands an id out twice, so a freed object's id
    /// cannot name a later one. It is the object's own identity and not an
    /// address: a borrowed `&dyn Dispatch` names the same object as the `Rc`
    /// that holds it. An object the object model does not number answers `None`,
    /// and a bridge that has to name it as an anchor refuses instead of
    /// deriving an identity from its address.
    fn object_id(&self) -> Option<u64> {
        None
    }

    /// The generation of this object's member surface as the bridge mirrors
    /// it, when the object keeps one.
    fn mirror_generation(&self) -> Option<u64> {
        None
    }

    /// The generation of this object's callable member bindings, when a call
    /// site can validate a cached binding with a single generation check.
    fn call_generation(&self) -> Option<u64> {
        None
    }

    /// Resolves a direct static native member call on a class object when the
    /// member is not shadowed by script members and requires no instance.
    fn static_native_call(
        &self,
        _name: &TjsString,
    ) -> Option<(
        Rc<crate::vm::runtime::natives::seam::NativeClass>,
        Rc<crate::vm::runtime::natives::seam::StaticFn>,
    )> {
        None
    }

    /// The members whose values changed since `generation`, and the
    /// generation after those changes.
    ///
    /// `Ok(None)` is an object that keeps no change log: every member has to
    /// be mirrored again. An object that keeps one answers the current
    /// generation and the current values of the names it recorded, so a
    /// bridge can publish only what changed.
    fn mirror_changes(&self, _generation: u64) -> Result<Option<MirrorChanges>, ObjectError> {
        Ok(None)
    }

    /// Whether this value is a Rust-owned object published through an engine
    /// anchor.
    ///
    /// An anchor carries an engine id so it can cross the engine's value
    /// surface, but the object itself is still the Rust object behind it: a
    /// store keeps the value as that object rather than as the anchor.
    fn is_host_proxy(&self) -> bool {
        false
    }

    /// The engine object this value falls through to for a member it does not
    /// hold, when it has one.
    fn fallback(&self) -> Option<Rc<dyn Dispatch>> {
        None
    }

    /// Makes `fallback` the object this value asks for a member it does not
    /// hold.
    fn set_fallback(&self, _fallback: Option<Rc<dyn Dispatch>>) {}

    /// Defines `name` on the object itself, without asking a fallback.
    ///
    /// A class body's members are installed on the instance the class is
    /// constructing, and the class's declaration of a name owns that name even
    /// when a base class attached to the instance holds one too. A script write
    /// is [`Self::prop_set`], which may reach the fallback; this is the
    /// definition the class makes on its instance.
    ///
    /// # Errors
    ///
    /// The failure a write makes on an object that cannot hold members.
    fn define_member(
        &self,
        name: &TjsString,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.prop_set(
            name,
            MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY,
            value,
            objthis,
        )
    }

    /// The member this value keeps outside the engine, when it has one.
    ///
    /// An engine object cannot hold a value of the Rust object model. A handle
    /// that carries such a member answers it here, so a call that names it can
    /// reach the code the engine cannot store.
    fn rust_member(&self, _name: &TjsString) -> Option<Variant> {
        None
    }

    /// Records a call to run once the receiver's payload borrow is released.
    ///
    /// A native member whose payload is borrowed mutably can queue a script
    /// delivery here instead of running it inside the borrow. A surface with
    /// no deferred queue refuses the request.
    fn defer(
        &self,
        _call: Box<dyn FnOnce() -> Result<Variant, ObjectError>>,
    ) -> Result<(), ObjectError> {
        Err(ObjectError::CallNotServed)
    }

    /// The object holding deferred deliveries for this receiver, when one is
    /// installed for the native member call in progress.
    fn defer_target(&self) -> Option<Rc<dyn Dispatch>> {
        None
    }

    /// Installs the object holding deferred deliveries for the native member
    /// call in progress.
    fn set_defer_target(&self, _target: Option<Rc<dyn Dispatch>>) {}

    /// An owned handle to this object, when the surface has one to share.
    ///
    /// A caller that must keep the object as a receiver past the call asks
    /// here. A borrowed surface with no handle of its own answers nothing.
    fn owned_handle(&self) -> Option<Rc<dyn Dispatch>> {
        None
    }

    /// Installs the native class's named constructor on this receiver.
    fn set_named_constructor(&self, _construct: NamedConstructor) -> Result<(), ObjectError> {
        Ok(())
    }

    /// The native class's named constructor installed on this receiver.
    fn named_constructor(&self) -> Option<NamedConstructor> {
        None
    }

    /// Whether this object is a native dictionary instance.
    fn is_native_dictionary(&self) -> bool {
        false
    }

    /// Whether a callable value read from an object member is bound to the
    /// object it is read from, as the engine does for a native class member
    /// copied onto its instance.
    fn binds_member_receiver(&self) -> bool {
        false
    }

    /// Attaches a native base instance so it outlives `initialize_base` for as
    /// long as this receiver stays alive.
    fn retain_base(&self, _base: Rc<dyn Dispatch>) {}

    /// The accessors of a native property this surface declares under `name`.
    ///
    /// A base class copies its members onto a subclass receiver and needs the
    /// accessors rather than the value a single read answered.
    fn property_pair(
        &self,
        _name: &TjsString,
    ) -> Option<(Rc<dyn PropertyCall>, Rc<dyn PropertyCall>)> {
        None
    }

    /// Installs a native property this surface declares, when it declares one
    /// under `name`.
    ///
    /// A base class copies its members onto a subclass receiver; a property
    /// must be copied as its accessors, not as the value one read happened to
    /// answer.
    fn define_native_property(
        &self,
        name: &TjsString,
        value: Variant,
        getter: Rc<dyn PropertyCall>,
        setter: Rc<dyn PropertyCall>,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        let _ = (name, value, getter, setter);
        Err(ObjectError::CallNotServed)
    }

    /// Whether the object is still usable.
    fn is_valid(&self) -> bool;

    /// Invalidates the object and drops its members.
    ///
    /// Answers whether the call changed anything: an object that was already
    /// invalid stays as it is.
    fn invalidate(&self) -> bool;

    /// Whether invalidation runs a `finalize` member before the members are
    /// dropped.
    ///
    /// The default is `false`: a context, a native class, a native class
    /// object, an array and a dictionary do not run a finalizer.
    fn calls_finalizer(&self) -> bool {
        false
    }

    /// Marks the object as running its finalizer when it is not already in
    /// one. Answers whether this call took the mark.
    fn begin_invalidation(&self) -> bool {
        true
    }

    /// Releases the mark begin_invalidation took.
    fn finish_invalidation(&self) {}

    /// The member a named call reaches, when the object answers a named call
    /// by looking the name up in its members.
    ///
    /// `None` means the object serves named calls through its own
    /// [`Self::func_call`] instead. `Some(Ok(member))` is the value the name
    /// holds, and `Some(Err(error))` is the lookup's failure. The caller calls
    /// the value with no name of its own, which is the engine's base rule; a
    /// value whose call is code is run by the caller that has a machine.
    fn func_member(
        &self,
        _name: &TjsString,
        _objthis: Option<&dyn Dispatch>,
    ) -> Option<Result<Variant, ObjectError>> {
        None
    }

    /// Invokes the value as a function.
    ///
    /// `name` is the member the invocation names, or the empty name when the
    /// value itself is invoked; `argv` is the argument list. An object that is
    /// not a function cannot serve the call and answers
    /// [`ObjectError::CallNotServed`], which is the engine's own refusal for a
    /// value it cannot invoke.
    ///
    /// A value whose call runs code is not served here: the caller asks
    /// [`Self::context`] first and runs the code itself.
    fn func_call(
        &self,
        _name: &TjsString,
        _argv: Option<&[Variant]>,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        Err(ObjectError::CallNotServed)
    }

    /// Calls the member `name` with the caller's frame in hand.
    ///
    /// An object whose rule needs the caller's frame — whether the caller keeps
    /// the answer, and the caller's argument slots — answers `Some`; `None`
    /// asks the caller to use [`Self::func_call`].
    fn func_call_with_caller(
        &self,
        _name: &TjsString,
        _argv: Option<&[Variant]>,
        _objthis: Option<&dyn Dispatch>,
        _caller: &mut dyn CallerFrame,
    ) -> Option<Result<Variant, ObjectError>> {
        None
    }

    /// The script context this object's calls run, when its calls run code.
    ///
    /// A context is code as well as a member surface: its call needs a frame, a
    /// receiver held as a value, and the machine that runs it, none of which this
    /// surface carries. A caller that has them asks this before it asks
    /// [`Self::func_call`], so the value whose call is code is found by the
    /// machine that can run it. A view that stands in front of a context answers
    /// the same call, because the name a call reaches is looked up through the
    /// view.
    fn context(&self) -> Option<&crate::vm::runtime::exec::ContextObject> {
        None
    }

    /// The receiver a closure built over this object runs on, when it differs
    /// from the object itself.
    fn closure_receiver(&self) -> Option<Rc<dyn Dispatch>> {
        None
    }

    /// Whether a closure built over this object carries no receiver of its own.
    fn closure_unbound(&self) -> bool {
        false
    }

    /// Constructs an object.
    ///
    /// `name` is the member the construction names, or the empty name when the
    /// object itself is the class; `argv` is the argument list. An object that
    /// is not a class cannot serve the call and answers
    /// [`ObjectError::CallNotServed`], which is the engine's own refusal.
    fn create_new(
        &self,
        _name: &TjsString,
        _argv: Option<&[Variant]>,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        Err(ObjectError::CallNotServed)
    }

    /// Constructs an object with the caller's frame in hand.
    ///
    /// A construction whose entry needs whether the caller keeps the answer
    /// overrides this. The default ignores the frame and calls
    /// [`Self::create_new`], which is the entry for a construction with no
    /// caller frame.
    fn create_new_with_caller(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
        _caller: &mut dyn CallerFrame,
    ) -> Result<Variant, ObjectError> {
        self.create_new(name, argv, objthis)
    }

    /// Applies a compound assignment to a member.
    ///
    /// `op` names the operator and `value` is the right operand. `Ok(false)`
    /// means the object does **not serve** the operator — not that the
    /// operator failed: the caller then reads the member, applies the operator
    /// itself and writes the result back, which is what the engine's base
    /// object does. `Ok(true)` means the object applied it, and an error means
    /// it was attempted and failed.
    fn operation(
        &self,
        _op: &TjsString,
        _value: &Variant,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<bool, ObjectError> {
        Ok(false)
    }

    /// Reads the member a number names.
    ///
    /// The default answers the number's decimal text, which is the engine's
    /// base rule; a container overrides it to answer an index without building
    /// the text.
    fn prop_get_by_num(
        &self,
        index: i64,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        let name = TjsString::from(&Number::Integer(index));
        self.prop_get(&name, flags, objthis)
    }

    /// Writes the member a number names.
    ///
    /// The default writes the number's decimal text, which is the engine's
    /// base rule; a container overrides it to write an index without building
    /// the text.
    fn prop_set_by_num(
        &self,
        index: i64,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        let name = TjsString::from(&Number::Integer(index));
        self.prop_set(&name, flags, value, objthis)
    }

    /// The items a dense sequence owns, independent of its validity and count
    /// member.
    ///
    /// `None` means the object does not own a dense sequence; the caller reads
    /// its index space through [`Self::prop_get_by_num`].
    fn dense_items(&self) -> Option<Vec<Variant>> {
        None
    }
}

/// The property object a value is, when the value is one.
///
/// A property object is the one object that answers a *null* member name: its
/// getter serves a read of that name and its setter serves a write, which is
/// why a member whose value is one takes the read of the member itself and the
/// write of one. Both are code, so neither is served here: the machine that
/// runs code answers them, and this is how it is told what it is writing with.
pub(crate) fn property_object(value: &Variant) -> Option<&Closure> {
    let Variant::Object(closure) = value else {
        return None;
    };
    property_context(closure.object()?.as_ref())?;
    Some(closure)
}

/// The context an object is, when that context declares a property.
///
/// Every other context answers its member store alone, and an object that is
/// not a context at all is not a property either.
pub(crate) fn property_context(object: &dyn Dispatch) -> Option<&ContextObject> {
    object
        .context()
        .filter(|context| context.kind() == ContextType::Property)
}

/// An identity an object model does not number itself gets when it is
/// published.
///
/// A host can hand the runtime an object whose own surface carries no runtime
/// id. The bridge still has to name its anchor without using its address, so
/// the publication seam wraps it in this view, which delegates the whole
/// surface and owns one id from the runtime's counter. The id is kept by every
/// value that holds the view, so a later crossing finds the same anchor.
pub(crate) struct Identified {
    /// The object whose surface this view carries.
    inner: Rc<dyn Dispatch>,
    /// The id that names this view in its runtime.
    id: u64,
}

impl Identified {
    /// Gives `inner` an identity for publication.
    pub(crate) fn over(inner: Rc<dyn Dispatch>) -> Self {
        Self {
            inner,
            id: next_object_id(),
        }
    }
}

impl Dispatch for Identified {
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
        site: Option<&MemberSite>,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.inner.prop_get_with(site, name, flags, objthis)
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

    fn prop_set(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.inner.prop_set(name, flags, value, objthis)
    }

    fn prop_set_through_with(
        &self,
        site: Option<&MemberSite>,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Option<Closure>, ObjectError> {
        self.inner
            .prop_set_through_with(site, name, flags, value, objthis)
    }

    fn prop_set_through(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Option<Closure>, ObjectError> {
        self.inner.prop_set_through(name, flags, value, objthis)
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

    fn text_type(&self) -> Option<TjsString> {
        self.inner.text_type()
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

    fn engine_id(&self) -> Option<Tjs2ValueId> {
        self.inner.engine_id()
    }

    fn object_id(&self) -> Option<u64> {
        Some(self.id)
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
        self.inner.finish_invalidation();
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

    fn func_call_with_caller(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
        caller: &mut dyn CallerFrame,
    ) -> Option<Result<Variant, ObjectError>> {
        self.inner
            .func_call_with_caller(name, argv, objthis, caller)
    }

    fn context(&self) -> Option<&crate::vm::runtime::exec::ContextObject> {
        self.inner.context()
    }

    fn closure_receiver(&self) -> Option<Rc<dyn Dispatch>> {
        self.inner.closure_receiver()
    }

    fn closure_unbound(&self) -> bool {
        self.inner.closure_unbound()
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
        caller: &mut dyn CallerFrame,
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

/// The property wrapper a missing handler receives.
///
/// Its default member reads and writes the value the handler passes back or
/// takes, and every named member is absent, matching the engine's simple
/// get/set property object.
struct MissingProperty {
    value: RefCell<Variant>,
    id: u64,
}

impl MissingProperty {
    fn new(value: Variant) -> Self {
        Self {
            value: RefCell::new(value),
            id: next_object_id(),
        }
    }
}

impl Dispatch for MissingProperty {
    fn object_id(&self) -> Option<u64> {
        Some(self.id)
    }

    fn prop_get_default(&self, _objthis: Option<&dyn Dispatch>) -> Result<Variant, ObjectError> {
        Ok(self.value.borrow().clone())
    }

    fn prop_set_default(
        &self,
        value: &Variant,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        *self.value.borrow_mut() = value.clone();
        Ok(())
    }

    fn prop_get(
        &self,
        name: &TjsString,
        _flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        if name.is_empty() {
            self.prop_get_default(objthis)
        } else {
            Err(ObjectError::MemberNotFound)
        }
    }

    fn prop_set(
        &self,
        name: &TjsString,
        _flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        if name.is_empty() {
            self.prop_set_default(value, objthis)
        } else {
            Err(ObjectError::MemberNotFound)
        }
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
        Ok(class.eq_str("Object"))
    }

    fn class_names(&self) -> Vec<TjsString> {
        Vec::new()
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
}

type OwnerProvider = Box<dyn Fn() -> Option<Rc<dyn Dispatch>>>;

/// The object a script dictionary and a plain script object both are.
///
/// The members are a [`MemberMap`], so enumeration follows the object's bucket
/// order; see that module for the order itself. The map is behind a
/// [`RefCell`] because the surface takes `&self` and a write changes the
/// members; no borrow is held while a property's call runs, so a property may
/// reach its own object again.
pub struct CustomObject {
    /// The members, in the object's enumeration order.
    members: RefCell<MemberMap<Member>>,
    /// The class names the object answers to, `"Object"` aside.
    class_names: RefCell<Vec<TjsString>>,
    /// A type text set verbatim, when one was set.
    type_text: RefCell<Option<TjsString>>,
    /// The class name the text form names, when it differs from the first
    /// registered class name.
    display_class: RefCell<Option<TjsString>>,
    /// Whether an absent member reaches the object's `missing` member.
    call_missing: Cell<bool>,
    /// Whether the missing handler is already running on this object.
    processing_missing: Cell<bool>,
    /// The engine object this one falls through to for a name it does not
    /// hold.
    fallback: RefCell<Option<Rc<dyn Dispatch>>>,
    /// Whether `fallback` is populated, cached for cheap inline checks.
    has_fallback: Cell<bool>,
    /// Whether the object has been invalidated.
    invalid: Cell<bool>,
    /// Whether the object is currently running its finalizer.
    invalidating: Cell<bool>,
    /// The id a member site remembers this object by, and a bridge names it by.
    id: u64,
    /// The generation of the member changes the bridge mirrors.
    mirror_generation: Cell<u64>,
    /// The object's own handle, once the code that made it has one to give.
    ///
    /// A caller that only borrowed the object can name it by this; it is the
    /// same `Rc` that made the object, never a second one.
    this: RefCell<Option<std::rc::Weak<CustomObject>>>,
    /// The handle of the enclosing wrapper object, when this store is embedded
    /// in one.
    owner: RefCell<Option<OwnerProvider>>,
    /// Native base instances attached during subclass initialization.
    bases: RefCell<Vec<Rc<dyn Dispatch>>>,
    /// The object that queues deferred deliveries during a native member call
    /// on this receiver.
    defer_target: RefCell<Option<Rc<dyn Dispatch>>>,
    /// The native class's named constructor installed on this receiver.
    named_constructor: RefCell<Option<NamedConstructor>>,
}

// The counter the next id comes from. An id is not a value any script sees: it
// is what a member site remembers the object it read by, so that a site can
// never name an object that is gone, and what a bridge names an object by
// without using its address. A runtime is single-threaded — an object is an
// `Rc` — so one counter per thread names every object of that thread's
// runtime, and an id is never handed out twice.
thread_local! {
    static NEXT_OBJECT_ID: Cell<u64> = const { Cell::new(1) };
}

/// Takes the id of the next object in this runtime.
pub(crate) fn next_object_id() -> u64 {
    NEXT_OBJECT_ID.with(|next| {
        let id = next.get();
        // sixty-four bits, and one id per object: a repeat is not reachable
        next.set(id.wrapping_add(1));
        id
    })
}

/// What a write does with a member whose value is a property object.
#[derive(Clone, Copy)]
pub(crate) enum Through {
    /// The write lands on the member: the value replaces the property object,
    /// which is what a write of the member itself is.
    Store,
    /// The property object takes the write, so the member keeps its value and
    /// the object is answered to the caller that runs its setter.
    Held,
}

/// One write of a member on an object.
///
/// The store's lookup, property dispatch and missing-member rule all belong to
/// this request, so adding another part of a write does not extend a parameter
/// list.
pub(crate) struct MemberWrite<'a> {
    /// The member's name.
    pub(crate) name: &'a TjsString,
    /// The flags the write carries.
    pub(crate) flags: MemberFlags,
    /// The value being written.
    pub(crate) value: &'a Variant,
    /// The receiver the write is handed.
    pub(crate) receiver: Option<&'a dyn Dispatch>,
    /// What the write does with a held property object.
    pub(crate) through: Through,
    /// What the write makes of a name the store does not hold.
    pub(crate) missing: Missing,
    /// The instruction's member site, when it has one.
    pub(crate) site: Option<&'a MemberSite>,
}

impl Through {
    /// The property object `held` takes the write with, when this write is one a
    /// member's value takes.
    #[inline]
    fn takes(self, held: &Variant, flags: MemberFlags) -> Option<Closure> {
        match self {
            Self::Store => None,
            Self::Held if !flags.contains(MemberFlags::IGNORE_PROPERTY) => {
                property_object(held).cloned()
            }
            Self::Held => None,
        }
    }
}

/// What a write makes of a name the member store does not hold.
#[derive(Clone, Copy)]
pub(crate) enum Missing {
    /// The flags decide: [`MemberFlags::ENSURE`] makes the member with the
    /// value being written, and a write that does not ask for it fails as its
    /// flags say.
    ByFlags,
    /// The member is made whatever the flags say, because the name is the
    /// object's own already and the store simply holds no member for it: the
    /// object answers the name from a source in front of the store.
    Always,
}

impl CustomObject {
    /// An object with no member that carries the given class names.
    pub fn new(class_names: impl IntoIterator<Item = TjsString>) -> Self {
        Self {
            members: RefCell::new(MemberMap::new()),
            class_names: RefCell::new(class_names.into_iter().collect()),
            type_text: RefCell::new(None),
            display_class: RefCell::new(None),
            call_missing: Cell::new(false),
            processing_missing: Cell::new(false),
            fallback: RefCell::new(None),
            has_fallback: Cell::new(false),
            invalid: Cell::new(false),
            invalidating: Cell::new(false),
            id: next_object_id(),
            this: RefCell::new(None),
            owner: RefCell::new(None),
            bases: RefCell::new(Vec::new()),
            defer_target: RefCell::new(None),
            named_constructor: RefCell::new(None),
            mirror_generation: Cell::new(0),
        }
    }

    /// Advances the member generation so cached bindings observe removals or
    /// invalidations.
    pub(crate) fn bump_generation(&self) {
        let generation = self.mirror_generation.get().wrapping_add(1);
        self.mirror_generation.set(generation);
    }

    /// Records that `member` holds a new value, so a mirror of this object can
    /// publish just the names changed since the generation it last saw.
    fn record_change(&self, member: &mut Member) {
        let generation = self.mirror_generation.get().wrapping_add(1);
        self.mirror_generation.set(generation);
        member.changed = generation;
    }

    /// Stores a property under `name`.
    ///
    /// `value` is what the member reads as when the property is not invoked,
    /// and the two calls stand in for the reads and the writes that do invoke
    /// it.
    pub fn define_property(
        &self,
        name: TjsString,
        value: Variant,
        getter: Option<Rc<dyn PropertyCall>>,
        setter: Option<Rc<dyn PropertyCall>>,
    ) -> Result<(), ObjectError> {
        self.check_valid()?;
        let member = Member {
            value: StoredValue::new(self.id, value),
            property: Some(Box::new(Property::new(getter, setter))),
            flags: MemberFlags::NONE.bits(),
            changed: 0,
        };
        let mut members = self.members.borrow_mut();
        members.insert(name.clone(), member);
        if let Some(member) = members.get_mut(&name) {
            self.record_change(member);
        }
        Ok(())
    }

    /// The number of members the object holds.
    pub fn len(&self) -> usize {
        self.members.borrow().len()
    }

    /// Whether the object holds no member.
    pub fn is_empty(&self) -> bool {
        self.members.borrow().is_empty()
    }

    /// The failure an invalidated object answers with.
    fn check_valid(&self) -> Result<(), ObjectError> {
        if self.invalid.get() {
            return Err(ObjectError::InvalidObject);
        }
        Ok(())
    }

    /// Runs the object's missing handler for one member access.
    ///
    /// Answers the property wrapper's value when the handler reports the
    /// member handled, and None when the member stays absent. The flag keeps
    /// a handler that reaches an absent member of its own object from
    /// recursing into itself.
    fn call_missing_handler(
        &self,
        set: bool,
        name: &TjsString,
        value: Variant,
    ) -> Result<Option<Variant>, ObjectError> {
        if !self.call_missing.get() || self.processing_missing.get() {
            return Ok(None);
        }
        let Some(handle) = self.owned_handle() else {
            return Ok(None);
        };
        struct Processing<'a>(&'a Cell<bool>);
        impl Drop for Processing<'_> {
            fn drop(&mut self) {
                self.0.set(false);
            }
        }
        self.processing_missing.set(true);
        let _processing = Processing(&self.processing_missing);
        let property = Rc::new(MissingProperty::new(value));
        let property_dispatch: Rc<dyn Dispatch> = Rc::clone(&property) as Rc<dyn Dispatch>;
        let arguments = [
            Variant::Integer(i64::from(set)),
            Variant::String(name.clone()),
            Variant::Object(Closure::bound(property_dispatch)),
        ];
        let outcome = crate::vm::runtime::exec::call::with_active_machine(|machine| {
            crate::vm::runtime::exec::call::call_missing_handler(machine, &handle, &arguments)
        });
        let Some(outcome) = outcome else {
            return Ok(None);
        };
        let Some(returned) = outcome? else {
            return Ok(None);
        };
        let handled = returned
            .to_integer()
            .map_err(|error| ObjectError::Engine(TjsString::from(error.to_string())))?
            != 0;
        if !handled {
            return Ok(None);
        }
        Ok(Some(property.value.borrow().clone()))
    }

    /// The value an absent member read answers through the missing handler.
    fn missing_get(&self, name: &TjsString) -> Result<Option<Variant>, ObjectError> {
        self.call_missing_handler(false, name, Variant::Void)
    }

    /// Whether the missing handler handled an absent member write.
    fn missing_set(&self, name: &TjsString, value: &Variant) -> Result<bool, ObjectError> {
        Ok(self
            .call_missing_handler(true, name, value.clone())?
            .is_some())
    }

    /// Applies the default-member read after a missing handler answers.
    fn missing_value_read(
        value: Variant,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        if !flags.contains(MemberFlags::IGNORE_PROPERTY)
            && let Variant::Object(closure) = &value
            && let Some(object) = closure.object()
        {
            let receiver = closure.objthis().map(|handle| handle.as_ref()).or(objthis);
            match object.prop_get_default(receiver) {
                Ok(value) => return Ok(value),
                Err(
                    ObjectError::NotImplemented
                    | ObjectError::InvalidType
                    | ObjectError::InvalidObject,
                ) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(value)
    }

    /// Reads `name`, and remembers where the read found the member in `site`
    /// when the caller hands one over.
    ///
    /// One lookup: the site answers where the member sits while it names this
    /// object at the generation its map is at, and only a read the site does not
    /// answer takes the probe, which then tells the site what it found. The
    /// entry is recorded inside the borrow that read the generation, so the two
    /// cannot straddle a change to the map, and the getter runs after the borrow
    /// is gone, so a property may reach this object again.
    /// Reads `name` from this object's own member map without invoking fallback
    /// or creation paths. Returns `Ok(None)` when the map does not hold `name`.
    #[inline(always)]
    pub(crate) fn read_own(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
        site: Option<&MemberSite>,
    ) -> Result<Option<Variant>, ObjectError> {
        self.check_valid()?;
        let members = self.members.borrow();
        let hash = name.member_hash();
        let generation = members.generation();
        let cached = site
            .and_then(|site| site.location(self.id, generation))
            .and_then(|location| members.at(location, hash));
        // a read with no site is not a miss: it is a read no instruction asked
        // the site about
        #[cfg(test)]
        if site.is_some() {
            tally::count(cached.is_some());
        }
        let member = match cached {
            // the site names this map at this generation, and a location the map
            // reaches is the member it names
            Some(member) => member,
            None => {
                let Some((location, member)) = members.locate(hash, name) else {
                    return Ok(None);
                };
                if let Some(site) = site {
                    site.record(self.id, generation, location);
                }
                member
            }
        };
        // Fast path for plain value members: clone the value and return without
        // cloning or dropping an Option<Property>.
        if let Some(property) = &member.property
            && !flags.contains(MemberFlags::IGNORE_PROPERTY)
        {
            let property = property.clone();
            let value = member.value.get(self.id);
            drop(members);
            return property
                .read(value, objthis)
                .map(|value| Some(bind_member_receiver(value, objthis)));
        }
        Ok(Some(bind_member_receiver(
            member.value.get(self.id),
            objthis,
        )))
    }

    #[inline(always)]
    fn read(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
        site: Option<&MemberSite>,
    ) -> Result<Variant, ObjectError> {
        match self.read_own(name, flags, objthis, site)? {
            Some(value) => Ok(value),
            None => self.prop_get_miss(name, flags, objthis),
        }
    }

    /// Answers whether the flags create a member a call missed, and the
    /// failure when they do not.
    fn may_create(flags: MemberFlags) -> Result<(), ObjectError> {
        if flags.contains(MemberFlags::MUST_EXIST) {
            return Err(ObjectError::MemberMustExist);
        }
        if !flags.contains(MemberFlags::ENSURE) {
            return Err(ObjectError::MemberNotFound);
        }
        Ok(())
    }

    /// Answers a read the member store does not hold: the fallback's answer,
    /// or the member the flags create.
    #[cold]
    #[inline(never)]
    fn prop_get_miss(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        let fallback = self.fallback.borrow().clone();
        if let Some(fallback) = fallback {
            match fallback.prop_get(name, flags, objthis) {
                Ok(value) => return Ok(value),
                Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist) => {}
                Err(error) => return Err(error),
            }
        }
        if let Some(value) = self.missing_get(name)? {
            return Self::missing_value_read(value, flags, objthis);
        }
        Self::may_create(flags)?;
        let mut members = self.members.borrow_mut();
        members.insert(name.clone(), Member::value(self.id, Variant::Void));
        if let Some(member) = members.get_mut(name) {
            self.record_change(member);
        }
        Ok(Variant::Void)
    }

    /// Answers a write the member store does not hold: the fallback's member,
    /// or the member the flags create.
    ///
    /// The engine part owns the members its native base attached, and this
    /// object owns the class body's. A name the engine part holds is written
    /// there; every other write keeps its own flag rule on this object, so a
    /// class-body member declared after the base attach is not stored on the
    /// engine part. A member the engine part holds that is a property object
    /// takes the write the way a member of this object's does.
    #[cold]
    #[inline(never)]
    fn write_miss(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
        through: Through,
        missing: Missing,
    ) -> Result<Option<Closure>, ObjectError> {
        // a name the object's own is no one else's to hold, so nothing in front
        // of the store is asked for it
        if let Missing::ByFlags = missing {
            let fallback = self.fallback.borrow().clone();
            if let Some(fallback) = fallback {
                match fallback.prop_get(
                    name,
                    MemberFlags::MUST_EXIST | MemberFlags::IGNORE_PROPERTY,
                    objthis,
                ) {
                    Ok(held) => {
                        if let Some(property) = through.takes(&held, flags) {
                            return Ok(Some(property));
                        }
                        return fallback
                            .prop_set(name, flags, value, objthis)
                            .map(|()| None);
                    }
                    Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist) => {}
                    Err(error) => return Err(error),
                }
            }
            if self.missing_set(name, value)? {
                return Ok(None);
            }
            Self::may_create(flags)?;
        }
        let mut member = Member::value(self.id, value.clone());
        member.flags = flags.bits() & CARRIED_FLAGS;
        let mut members = self.members.borrow_mut();
        members.insert(name.clone(), member);
        if let Some(member) = members.get_mut(name) {
            self.record_change(member);
        }
        Ok(None)
    }

    /// Writes `value` to the member `name`: one lookup, which answers both the
    /// write and the value it has to go through.
    ///
    /// `through` is what the write does with a member that holds a property
    /// object, and `missing` what it makes of a name the store does not hold. A
    /// member's declared property takes the write first, and a member whose
    /// value is a property object takes it too when the caller routes the write
    /// through that value: that object is answered rather than written over,
    /// because running its setter is running code.
    #[inline(always)]
    pub(crate) fn write_member(
        &self,
        write: MemberWrite<'_>,
    ) -> Result<Option<Closure>, ObjectError> {
        let MemberWrite {
            name,
            flags,
            value,
            receiver: objthis,
            through,
            missing,
            site,
        } = write;
        self.check_valid()?;
        let mut members = self.members.borrow_mut();
        let hash = name.member_hash();
        let generation = members.generation();
        let cached = site
            .and_then(|site| site.location(self.id, generation))
            .and_then(|location| members.at_mut(location, hash));
        #[cfg(test)]
        if site.is_some() {
            tally::count(cached.is_some());
        }
        let member = match cached {
            Some(member) => member,
            None => {
                let Some((location, member)) = members.locate_mut(hash, name) else {
                    drop(members);
                    return self.write_miss(name, flags, value, objthis, through, missing);
                };
                if let Some(site) = site {
                    site.record(self.id, generation, location);
                }
                member
            }
        };
        member.flags = flags.bits() & CARRIED_FLAGS;
        if flags.contains(MemberFlags::IGNORE_PROPERTY) {
            member.property = None;
        }
        // a member whose value is a property object takes the write through it
        let held = member.value.get(self.id);
        if let Some(property) = through.takes(&held, flags) {
            return Ok(Some(property));
        }
        // A declared property takes the write first; a write that ignores
        // properties has already dropped it and lands on the member itself.
        if let Some(property) = &member.property
            && !flags.contains(MemberFlags::IGNORE_PROPERTY)
        {
            let property = property.clone();
            // The setter runs with the map borrow gone: it may reach this object
            // again, and the value reaches it without a copy.
            drop(members);
            if property.write(value, objthis)? {
                return Ok(None);
            }
            // The setter declined, and may have changed the members while it ran:
            // the member is looked up again to take the value.
            let mut members = self.members.borrow_mut();
            let member = members.get_mut(name).ok_or(ObjectError::MemberNotFound)?;
            member.property = None;
            member.value.set(self.id, value);
            self.record_change(member);
            return Ok(None);
        }
        member.value.set(self.id, value);
        self.record_change(member);
        Ok(None)
    }
}

impl CustomObject {
    /// Gives the object its own handle.
    ///
    /// The code that made the object has the `Rc` and calls this once; a
    /// caller that only borrowed the object then names it through
    /// [`Dispatch::owned_handle`]. The handle is the object's own, so two
    /// handles over one object still name one object.
    pub(crate) fn set_self(&self, this: &std::rc::Rc<CustomObject>) {
        *self.this.borrow_mut() = Some(std::rc::Rc::downgrade(this));
    }

    /// Gives the embedded store the handle of the wrapper that owns it.
    pub(crate) fn set_owner_handle(&self, this: &Rc<dyn Dispatch>) {
        let owner = Rc::downgrade(this);
        *self.owner.borrow_mut() = Some(Box::new(move || owner.upgrade()));
    }

    /// Gives the embedded store a way to make its owner's handle.
    pub(crate) fn set_owner_provider(
        &self,
        provider: impl Fn() -> Option<Rc<dyn Dispatch>> + 'static,
    ) {
        *self.owner.borrow_mut() = Some(Box::new(provider));
    }
}

impl Dispatch for CustomObject {
    /// The object's own handle, when the code that made it gave one.
    fn owned_handle(&self) -> Option<Rc<dyn Dispatch>> {
        if let Some(handle) = self.owner.borrow().as_ref().and_then(|owner| owner()) {
            return Some(handle);
        }
        let this = self.this.borrow().as_ref()?.upgrade()?;
        Some(this as Rc<dyn Dispatch>)
    }

    fn defer(
        &self,
        call: Box<dyn FnOnce() -> Result<Variant, ObjectError>>,
    ) -> Result<(), ObjectError> {
        let target = self.defer_target.borrow().clone();
        match target {
            Some(target) => target.defer(call),
            None => Err(ObjectError::CallNotServed),
        }
    }

    fn defer_target(&self) -> Option<Rc<dyn Dispatch>> {
        self.defer_target.borrow().clone()
    }

    fn set_defer_target(&self, target: Option<Rc<dyn Dispatch>>) {
        *self.defer_target.borrow_mut() = target;
    }

    fn set_named_constructor(&self, construct: NamedConstructor) -> Result<(), ObjectError> {
        *self.named_constructor.borrow_mut() = Some(construct);
        Ok(())
    }

    fn named_constructor(&self) -> Option<NamedConstructor> {
        self.named_constructor.borrow().clone()
    }

    fn retain_base(&self, base: Rc<dyn Dispatch>) {
        self.bases.borrow_mut().push(base);
    }

    fn define_native_property(
        &self,
        name: &TjsString,
        value: Variant,
        getter: Rc<dyn PropertyCall>,
        setter: Rc<dyn PropertyCall>,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.define_property(name.clone(), value, Some(getter), Some(setter))
    }

    fn prop_get(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.read(name, flags, objthis, None)
    }

    fn prop_get_with(
        &self,
        site: Option<&MemberSite>,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.read(name, flags, objthis, site)
    }

    fn prop_set(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        // a plain write lands on the member, whatever the member holds
        self.write_member(MemberWrite {
            name,
            flags,
            value,
            receiver: objthis,
            through: Through::Store,
            missing: Missing::ByFlags,
            site: None,
        })
        .map(|_taken| ())
    }

    fn prop_set_through(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Option<Closure>, ObjectError> {
        self.write_member(MemberWrite {
            name,
            flags,
            value,
            receiver: objthis,
            through: Through::Held,
            missing: Missing::ByFlags,
            site: None,
        })
    }

    fn prop_set_through_with(
        &self,
        site: Option<&MemberSite>,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Option<Closure>, ObjectError> {
        self.write_member(MemberWrite {
            name,
            flags,
            value,
            receiver: objthis,
            through: Through::Held,
            missing: Missing::ByFlags,
            site,
        })
    }

    fn delete_member(
        &self,
        name: &TjsString,
        _flags: MemberFlags,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.check_valid()?;
        if self.members.borrow_mut().remove(name) {
            self.bump_generation();
            return Ok(());
        }
        Err(ObjectError::MemberNotFound)
    }

    fn enum_members(
        &self,
        flags: MemberFlags,
        callback: &mut dyn FnMut(&TjsString, u32, &Variant) -> bool,
    ) -> Result<(), ObjectError> {
        self.check_valid()?;
        // The members are cloned out before a callback or a getter runs, so no
        // borrow is held across either: a property and a callback may reach
        // this object again, and a member added or dropped meanwhile does not
        // join or leave this walk.
        let mut members = Vec::new();
        for (name, member) in self.members.borrow().iter() {
            members.push((name.clone(), member.flags, member.clone()));
        }
        for (name, member_flags, member) in members {
            let value = if flags.contains(MemberFlags::ENUM_NO_VALUE) {
                Variant::Void
            } else {
                match member.property {
                    Some(property) if !flags.contains(MemberFlags::IGNORE_PROPERTY) => {
                        property.read(member.value.get(self.id), None)?
                    }
                    _ => member.value.get(self.id),
                }
            };
            if !callback(&name, member_flags, &value) {
                break;
            }
        }
        Ok(())
    }

    fn is_instance_of(
        &self,
        class: &TjsString,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<bool, ObjectError> {
        self.check_valid()?;
        if class.eq_str("Object") {
            return Ok(true);
        }
        Ok(self.class_names.borrow().contains(class))
    }

    fn object_id(&self) -> Option<u64> {
        Some(self.id)
    }

    fn mirror_generation(&self) -> Option<u64> {
        Some(self.mirror_generation.get())
    }

    #[inline]
    fn call_generation(&self) -> Option<u64> {
        if self.has_fallback.get() || self.invalid.get() {
            return None;
        }
        Some(self.mirror_generation.get())
    }

    fn mirror_changes(
        &self,
        generation: u64,
    ) -> Result<Option<(u64, Vec<(TjsString, Variant)>)>, ObjectError> {
        self.check_valid()?;
        let current = self.mirror_generation.get();
        let mut stored = Vec::new();
        for (name, member) in self.members.borrow().iter() {
            if member.changed > generation {
                stored.push((name.clone(), member.clone()));
            }
        }
        let mut values = Vec::with_capacity(stored.len());
        for (name, member) in stored {
            let value = match member.property {
                Some(property) => property.read(member.value.get(self.id), None)?,
                None => member.value.get(self.id),
            };
            values.push((name, value));
        }
        Ok(Some((current, values)))
    }

    fn fallback(&self) -> Option<Rc<dyn Dispatch>> {
        self.fallback.borrow().clone()
    }

    fn set_fallback(&self, fallback: Option<Rc<dyn Dispatch>>) {
        self.has_fallback.set(fallback.is_some());
        *self.fallback.borrow_mut() = fallback;
    }

    /// A class body's member belongs to this object even when the native base
    /// the class attached holds the same name: the declaration shadows the
    /// base, and a read of the instance answers this object's member.
    fn define_member(
        &self,
        name: &TjsString,
        value: &Variant,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.check_valid()?;
        {
            let mut members = self.members.borrow_mut();
            match members.get_mut(name) {
                Some(member) => {
                    member.value.set(self.id, value);
                    member.property = None;
                    member.flags = MemberFlags::NONE.bits();
                    self.record_change(member);
                }
                None => {
                    members.insert(name.clone(), Member::value(self.id, value.clone()));
                    if let Some(member) = members.get_mut(name) {
                        self.record_change(member);
                    }
                }
            }
        }
        Ok(())
    }

    /// A member whose call runs code is a value the engine cannot hold, so a
    /// named call reaches it here rather than through the member surface. A
    /// property is left to that surface, whose read invokes its getter.
    fn rust_member(&self, name: &TjsString) -> Option<Variant> {
        let members = self.members.borrow();
        let member = members.get(name)?;
        if member.property.is_some() {
            return None;
        }
        let value = member.value.get(self.id);
        match &value {
            Variant::Object(closure)
                if closure
                    .object()
                    .is_some_and(|object| object.context().is_some()) =>
            {
                Some(value)
            }
            _ => None,
        }
    }

    fn class_names(&self) -> Vec<TjsString> {
        self.class_names.borrow().clone()
    }

    fn text_type(&self) -> Option<TjsString> {
        if let Some(text) = self.type_text.borrow().as_ref() {
            return if text.is_empty() {
                None
            } else {
                Some(text.clone())
            };
        }
        if let Some(class) = self.display_class.borrow().as_ref() {
            return Some(TjsString::from(format!("instance of class {class}")));
        }
        let names = self.class_names.borrow();
        Some(match names.first() {
            Some(class) => TjsString::from(format!("instance of class {class}")),
            None => TjsString::from("unknown type"),
        })
    }

    fn add_class_name(&self, name: &TjsString) -> Result<(), ObjectError> {
        self.check_valid()?;
        self.class_names.borrow_mut().push(name.clone());
        Ok(())
    }

    fn set_object_type(&self, text: Option<TjsString>) -> Result<(), ObjectError> {
        self.check_valid()?;
        *self.type_text.borrow_mut() = text;
        Ok(())
    }

    fn set_class_display(&self, name: &TjsString) -> Result<(), ObjectError> {
        self.check_valid()?;
        *self.display_class.borrow_mut() = Some(name.clone());
        Ok(())
    }

    fn set_call_missing(&self) -> Result<(), ObjectError> {
        self.check_valid()?;
        self.call_missing.set(true);
        Ok(())
    }

    fn is_valid(&self) -> bool {
        !self.invalid.get()
    }

    fn invalidate(&self) -> bool {
        if self.invalid.get() {
            return false;
        }
        self.invalid.set(true);
        self.members.borrow_mut().clear();
        for base in self.bases.borrow().iter() {
            base.invalidate();
        }
        self.bump_generation();
        true
    }

    fn calls_finalizer(&self) -> bool {
        !self
            .class_names
            .borrow()
            .iter()
            .any(|name| name.eq_str("Array") || name.eq_str("Dictionary"))
    }

    fn begin_invalidation(&self) -> bool {
        if self.invalidating.get() {
            return false;
        }
        self.invalidating.set(true);
        true
    }

    fn finish_invalidation(&self) {
        self.invalidating.set(false);
    }

    fn func_member(
        &self,
        name: &TjsString,
        objthis: Option<&dyn Dispatch>,
    ) -> Option<Result<Variant, ObjectError>> {
        if let Err(error) = self.check_valid() {
            return Some(Err(error));
        }
        let reached = {
            let members = self.members.borrow();
            members.get(name).map(|member| match &member.property {
                Some(_) => Err(ObjectError::NotImplemented),
                None => Ok(member.value.get(self.id)),
            })
        };
        if let Some(answer) = reached {
            return Some(answer);
        }
        if let Some(fallback) = self.fallback.borrow().clone() {
            match fallback.prop_get(name, MemberFlags::MUST_EXIST, objthis) {
                Ok(value) => return Some(Ok(value)),
                Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist) => {}
                Err(error) => return Some(Err(error)),
            }
        }
        match self.missing_get(name) {
            Ok(Some(value)) => Some(Ok(value)),
            Ok(None) => None,
            Err(error) => Some(Err(error)),
        }
    }

    /// A named call looks the name up and calls the value it reached with no
    /// name of its own, which is the engine's base-object rule. A value whose
    /// call is code is not run here: the caller that has a machine asks
    /// [`Self::func_member`] first.
    fn func_call(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.check_valid()?;
        if name.is_empty() {
            return Err(ObjectError::CallNotServed);
        }
        let Some(member) = self.func_member(name, objthis) else {
            return Err(ObjectError::CallNotServed);
        };
        let member = member?;
        let Variant::Object(closure) = member else {
            return Err(ObjectError::CallNotServed);
        };
        let Some(object) = closure.object() else {
            return Err(ObjectError::CallNotServed);
        };
        if object.context().is_some() {
            let owned_receiver = match objthis {
                Some(receiver) => receiver.owned_handle(),
                None => None,
            };
            let can_call_on_machine = objthis.is_none() || owned_receiver.is_some();
            if can_call_on_machine && let Some(handle) = self.owned_handle() {
                let value = Variant::Object(Closure::new(handle));
                if let Some(answer) =
                    crate::vm::runtime::exec::call::with_active_machine(|machine| {
                        crate::vm::runtime::exec::call::call_named_error(
                            machine,
                            &value,
                            name,
                            argv.unwrap_or(&[]),
                            owned_receiver.as_ref(),
                            true,
                        )
                    })
                {
                    return answer;
                }
            }
        }
        let receiver = match closure.objthis() {
            Some(receiver) => Some(receiver.as_ref()),
            None => objthis,
        };
        object.func_call(&TjsString::new(), argv, receiver)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use super::{CustomObject, Dispatch, MemberFlags, ObjectError, PropertyCall};
    use crate::vm::codegen::context::ContextType;
    use crate::vm::runtime::exec::{Code, ContextObject};
    use crate::vm::runtime::string::TjsString;
    use crate::vm::runtime::variant::Variant;

    // Citations name reference/krkr2/cpp/core/tjs2/tjsObject.cpp unless the
    // line says otherwise.

    /// A name.
    fn name(text: &str) -> TjsString {
        TjsString::from(text)
    }

    /// A getter that answers a fixed integer and counts its calls.
    struct Getter {
        /// What a read answers.
        answer: i64,
        /// How many times the getter ran.
        calls: Rc<Cell<usize>>,
    }

    impl PropertyCall for Getter {
        fn call(
            &self,
            value: Option<&Variant>,
            _objthis: Option<&dyn Dispatch>,
        ) -> Result<Variant, ObjectError> {
            assert!(value.is_none(), "a get is called without a value");
            self.calls.set(self.calls.get() + 1);
            Ok(Variant::from(self.answer))
        }
    }

    /// A setter that records the integer it was given.
    struct Setter {
        /// The last value a write handed over.
        seen: Rc<Cell<i64>>,
    }

    impl PropertyCall for Setter {
        fn call(
            &self,
            value: Option<&Variant>,
            _objthis: Option<&dyn Dispatch>,
        ) -> Result<Variant, ObjectError> {
            match value {
                Some(Variant::Integer(value)) => {
                    self.seen.set(*value);
                    Ok(Variant::Void)
                }
                _ => Err(ObjectError::CallNotServed),
            }
        }
    }

    /// A property that refuses every call.
    struct Refusing;

    impl PropertyCall for Refusing {
        fn call(
            &self,
            _value: Option<&Variant>,
            _objthis: Option<&dyn Dispatch>,
        ) -> Result<Variant, ObjectError> {
            Err(ObjectError::CallNotServed)
        }
    }

    /// The integer a variant holds, for comparing answers without a
    /// `PartialEq` on the variant.
    fn integer(value: &Variant) -> Option<i64> {
        match value {
            Variant::Integer(value) => Some(*value),
            _ => None,
        }
    }

    /// The error a call answered, panicking with what it answered instead.
    ///
    /// The variant has no equality of its own — the language's is `equals` —
    /// so a test that expects an error matches the error and reports the value
    /// it got instead.
    fn error_of<T: std::fmt::Debug>(result: Result<T, ObjectError>) -> ObjectError {
        match result {
            Ok(value) => panic!("the call answered {value:?} instead of an error"),
            Err(error) => error,
        }
    }

    /// The members an object holds, as the enumeration answers them.
    fn names(object: &CustomObject) -> Vec<String> {
        let mut names = Vec::new();
        object
            .enum_members(MemberFlags::ENUM_NO_VALUE, &mut |name, _, _| {
                names.push(name.to_string());
                true
            })
            .expect("the object enumerates");
        names.sort();
        names
    }

    /// A class name appended after the object was built is read by both readers
    /// of the store: the list itself and the class question
    /// (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:2236-2246`).
    #[test]
    fn an_appended_class_name_is_read_by_both_readers() {
        let object = CustomObject::new([TjsString::from("Base")]);
        object
            .add_class_name(&TjsString::from("Added"))
            .expect("the name is added");
        assert_eq!(
            object.class_names(),
            vec![TjsString::from("Base"), TjsString::from("Added")],
            "the list keeps the order the names arrived in"
        );
        assert_eq!(
            object.is_instance_of(&TjsString::from("Added"), None),
            Ok(true)
        );
        assert_eq!(
            object.is_instance_of(&TjsString::from("Base"), None),
            Ok(true)
        );
        assert_eq!(
            object.is_instance_of(&TjsString::from("Missing"), None),
            Ok(false)
        );
    }

    // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1276-1311
    // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1352-1414
    #[test]
    fn a_value_member_is_written_and_read() {
        let object = CustomObject::new(Vec::new());
        assert_eq!(
            object.prop_set(&name("a"), MemberFlags::ENSURE, &Variant::from(1i64), None),
            Ok(())
        );
        assert_eq!(
            object
                .prop_get(&name("a"), MemberFlags::NONE, None)
                .map(|value| integer(&value)),
            Ok(Some(1))
        );
        assert_eq!(
            object
                .prop_get(&name("a"), MemberFlags::IGNORE_PROPERTY, None)
                .map(|value| integer(&value)),
            Ok(Some(1))
        );
    }

    // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1276-1311
    // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1352-1414
    #[test]
    fn a_write_reaches_the_object_that_holds_the_name() {
        let native = Rc::new(CustomObject::new(Vec::new()));
        native
            .prop_set(
                &name("native"),
                MemberFlags::ENSURE,
                &Variant::from(1i64),
                None,
            )
            .expect("the native member is stored");
        let object = CustomObject::new(Vec::new());
        object.set_fallback(Some(native.clone()));
        // a name the engine object holds is written there
        object
            .prop_set(
                &name("native"),
                MemberFlags::NONE,
                &Variant::from(2i64),
                None,
            )
            .expect("the write reaches the engine member");
        assert_eq!(
            object
                .prop_get(&name("native"), MemberFlags::IGNORE_PROPERTY, None)
                .map(|value| integer(&value)),
            Ok(Some(2))
        );
        // a name neither holds is this object's, so a class-body member
        // declared after the base attach does not land on the engine object
        object
            .prop_set(
                &name("script"),
                MemberFlags::ENSURE,
                &Variant::from(3i64),
                None,
            )
            .expect("the member is created on this object");
        assert_eq!(
            object
                .prop_get(&name("script"), MemberFlags::NONE, None)
                .map(|value| integer(&value)),
            Ok(Some(3))
        );
        assert_eq!(
            error_of(native.prop_get(&name("script"), MemberFlags::MUST_EXIST, None)),
            ObjectError::MemberMustExist,
            "the engine object does not hold a name it never had"
        );
        // a plain write does not create: the reference refuses it, and only
        // the ensure flag makes a new member
        assert_eq!(
            object.prop_set(
                &name("assigned"),
                MemberFlags::NONE,
                &Variant::from(4i64),
                None,
            ),
            Err(ObjectError::MemberNotFound)
        );
        object
            .prop_set(
                &name("assigned"),
                MemberFlags::ENSURE,
                &Variant::from(4i64),
                None,
            )
            .expect("the ensure write creates the member on this object");
        assert_eq!(
            object
                .prop_get(&name("assigned"), MemberFlags::MUST_EXIST, None)
                .map(|value| integer(&value)),
            Ok(Some(4))
        );
        assert_eq!(
            error_of(native.prop_get(&name("assigned"), MemberFlags::MUST_EXIST, None)),
            ObjectError::MemberMustExist,
            "the write does not reach the engine object"
        );
    }

    // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1296-1304
    // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1376-1385
    #[test]
    fn a_member_is_created_when_the_flags_allow_it() {
        let object = CustomObject::new(Vec::new());
        assert_eq!(
            error_of(object.prop_get(&name("a"), MemberFlags::NONE, None)),
            ObjectError::MemberNotFound
        );
        // an ensure write creates the member
        assert_eq!(
            object.prop_set(&name("b"), MemberFlags::ENSURE, &Variant::from(7i64), None),
            Ok(())
        );
        assert_eq!(
            object
                .prop_get(&name("b"), MemberFlags::NONE, None)
                .map(|value| integer(&value)),
            Ok(Some(7))
        );
        // an ensure read creates it as the empty value
        assert_eq!(
            object
                .prop_get(&name("c"), MemberFlags::ENSURE, None)
                .map(|value| matches!(value, Variant::Void)),
            Ok(true)
        );
        assert_eq!(
            object
                .prop_get(&name("c"), MemberFlags::NONE, None)
                .map(|value| matches!(value, Variant::Void)),
            Ok(true)
        );
        assert_eq!(names(&object), vec![String::from("b"), String::from("c")]);
    }

    // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1292-1308
    // reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2602-2638
    #[test]
    fn the_three_member_states_stay_apart() {
        let object = CustomObject::new(Vec::new());
        object
            .prop_set(&name("v"), MemberFlags::ENSURE, &Variant::Void, None)
            .expect("the member is stored");
        object
            .prop_set(&name("x"), MemberFlags::ENSURE, &Variant::from(1i64), None)
            .expect("the member is stored");
        // a present member holding the empty variant reads as that variant
        assert!(
            matches!(
                object.prop_get(&name("v"), MemberFlags::NONE, None),
                Ok(Variant::Void)
            ),
            "a void member is present and empty"
        );
        // a present member holding a value reads as its kind
        assert_eq!(
            object
                .prop_get(&name("x"), MemberFlags::NONE, None)
                .map(|value| value.type_name()),
            Ok("Integer")
        );
        // a member that is not there is a failure, not the empty variant
        assert_eq!(
            error_of(object.prop_get(&name("absent"), MemberFlags::NONE, None)),
            ObjectError::MemberNotFound,
            "an absent member is not a void member"
        );
        // the ensure flag still creates it, and then it reads as the empty
        // variant
        assert!(
            matches!(
                object.prop_get(&name("absent"), MemberFlags::ENSURE, None),
                Ok(Variant::Void)
            ),
            "the ensure flag creates the member"
        );
        assert!(
            matches!(
                object.prop_get(&name("absent"), MemberFlags::NONE, None),
                Ok(Variant::Void)
            ),
            "the created member is a void member"
        );
    }

    // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:144-168
    #[test]
    fn the_by_number_default_uses_the_decimal_text() {
        let object = CustomObject::new(Vec::new());
        object
            .prop_set(&name("3"), MemberFlags::ENSURE, &Variant::from(30i64), None)
            .expect("the member is stored");
        // a numeric subscript is the member its decimal text names
        assert_eq!(
            object
                .prop_get_by_num(3, MemberFlags::NONE, None)
                .map(|value| integer(&value)),
            Ok(Some(30))
        );
        assert_eq!(
            object.prop_set_by_num(4, MemberFlags::ENSURE, &Variant::from(40i64), None),
            Ok(())
        );
        assert_eq!(
            object
                .prop_get(&name("4"), MemberFlags::NONE, None)
                .map(|value| integer(&value)),
            Ok(Some(40))
        );
        // a number the object holds no member for is the same miss a name is
        assert_eq!(
            error_of(object.prop_get_by_num(5, MemberFlags::NONE, None)),
            ObjectError::MemberNotFound
        );
    }

    // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1203-1208
    // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1674-1678
    // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:224-244
    #[test]
    fn an_object_that_is_not_a_function_refuses_the_call() {
        let object = CustomObject::new(Vec::new());
        // the base object is not a function and is not a class
        assert_eq!(
            error_of(object.func_call(&TjsString::new(), None, None)),
            ObjectError::CallNotServed
        );
        assert_eq!(
            error_of(object.create_new(&TjsString::new(), None, None)),
            ObjectError::CallNotServed
        );
        // an operator is not served, and that is not a failure
        assert_eq!(
            object.operation(&name("add"), &Variant::from(1i64), None),
            Ok(false)
        );
    }

    // reference/krkr2/cpp/core/tjs2/tjsDictionary.cpp:739-743
    #[test]
    fn a_member_that_must_exist_is_not_created() {
        let object = CustomObject::new(Vec::new());
        assert_eq!(
            object.prop_set(
                &name("a"),
                MemberFlags::MUST_EXIST | MemberFlags::ENSURE,
                &Variant::from(1i64),
                None
            ),
            Err(ObjectError::MemberMustExist)
        );
        assert!(object.is_empty());
        // the same rule on a read
        assert_eq!(
            error_of(object.prop_get(&name("a"), MemberFlags::MUST_EXIST, None)),
            ObjectError::MemberMustExist
        );
        assert!(object.is_empty());
    }

    // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1233-1275
    // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1315-1349
    #[test]
    fn a_property_takes_precedence_over_its_value() {
        let object = CustomObject::new(Vec::new());
        let calls = Rc::new(Cell::new(0));
        let seen = Rc::new(Cell::new(0));
        object
            .define_property(
                name("p"),
                Variant::from(1i64),
                Some(Rc::new(Getter {
                    answer: 41,
                    calls: Rc::clone(&calls),
                })),
                Some(Rc::new(Setter {
                    seen: Rc::clone(&seen),
                })),
            )
            .expect("the property is defined");
        // the getter answers, not the value
        assert_eq!(
            object
                .prop_get(&name("p"), MemberFlags::NONE, None)
                .map(|value| integer(&value)),
            Ok(Some(41))
        );
        assert_eq!(calls.get(), 1);
        // the ignore flag reads the value and never calls the getter
        assert_eq!(
            object
                .prop_get(&name("p"), MemberFlags::IGNORE_PROPERTY, None)
                .map(|value| integer(&value)),
            Ok(Some(1))
        );
        assert_eq!(calls.get(), 1);
        // a write goes to the setter and leaves the value alone
        assert_eq!(
            object.prop_set(&name("p"), MemberFlags::NONE, &Variant::from(9i64), None),
            Ok(())
        );
        assert_eq!(seen.get(), 9);
        assert_eq!(
            object
                .prop_get(&name("p"), MemberFlags::IGNORE_PROPERTY, None)
                .map(|value| integer(&value)),
            Ok(Some(1))
        );
        // a write that ignores the property stores the value
        assert_eq!(
            object.prop_set(
                &name("p"),
                MemberFlags::IGNORE_PROPERTY,
                &Variant::from(5i64),
                None
            ),
            Ok(())
        );
        assert_eq!(seen.get(), 9);
        assert_eq!(
            object
                .prop_get(&name("p"), MemberFlags::IGNORE_PROPERTY, None)
                .map(|value| integer(&value)),
            Ok(Some(5))
        );
        // the write replaced the property object with the stored value
        assert_eq!(
            object
                .prop_get(&name("p"), MemberFlags::NONE, None)
                .map(|value| integer(&value)),
            Ok(Some(5))
        );
    }

    // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1065-1093
    #[test]
    fn a_property_that_declines_falls_back_to_the_value() {
        let object = CustomObject::new(Vec::new());
        object
            .define_property(
                name("p"),
                Variant::from(3i64),
                Some(Rc::new(Refusing)),
                Some(Rc::new(Refusing)),
            )
            .expect("the property is defined");
        assert_eq!(
            object
                .prop_get(&name("p"), MemberFlags::NONE, None)
                .map(|value| integer(&value)),
            Ok(Some(3))
        );
        assert_eq!(
            object.prop_set(&name("p"), MemberFlags::NONE, &Variant::from(8i64), None),
            Ok(())
        );
        assert_eq!(
            object
                .prop_get(&name("p"), MemberFlags::IGNORE_PROPERTY, None)
                .map(|value| integer(&value)),
            Ok(Some(8))
        );
        assert_eq!(
            object
                .prop_get(&name("p"), MemberFlags::NONE, None)
                .map(|value| integer(&value)),
            Ok(Some(8))
        );
    }

    // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1094-1127
    // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1074-1082
    #[test]
    fn the_enumeration_answers_names_flags_and_values() {
        let object = CustomObject::new(Vec::new());
        object
            .prop_set(&name("a"), MemberFlags::ENSURE, &Variant::from(1i64), None)
            .expect("the member is stored");
        object
            .prop_set(
                &name("h"),
                MemberFlags::ENSURE | MemberFlags::HIDDEN,
                &Variant::from(2i64),
                None,
            )
            .expect("the hidden member is stored");
        let calls = Rc::new(Cell::new(0));
        object
            .define_property(
                name("p"),
                Variant::from(0i64),
                Some(Rc::new(Getter {
                    answer: 5,
                    calls: Rc::clone(&calls),
                })),
                None,
            )
            .expect("the property is defined");
        // with values: the property's getter answers, and a hidden member
        // reports its flag
        let mut seen: Vec<(String, u32, Option<i64>)> = Vec::new();
        object
            .enum_members(MemberFlags::NONE, &mut |name, flags, value| {
                seen.push((name.to_string(), flags, integer(value)));
                true
            })
            .expect("the object enumerates");
        assert_eq!(seen.len(), 3);
        assert_eq!(calls.get(), 1);
        assert!(
            seen.iter()
                .any(|(name, flags, _)| { name == "h" && *flags == MemberFlags::HIDDEN.bits() })
        );
        assert!(
            seen.iter()
                .any(|(name, _, value)| name == "p" && *value == Some(5))
        );
        // without values: nothing is retrieved and the getter is not called
        let mut seen_names = Vec::new();
        object
            .enum_members(MemberFlags::ENUM_NO_VALUE, &mut |name, _, value| {
                assert!(matches!(value, Variant::Void));
                seen_names.push(name.to_string());
                true
            })
            .expect("the object enumerates");
        assert_eq!(seen_names.len(), 3);
        assert_eq!(calls.get(), 1);
        // the walk stops when the callback answers false
        let mut one = 0;
        object
            .enum_members(MemberFlags::ENUM_NO_VALUE, &mut |_, _, _| {
                one += 1;
                false
            })
            .expect("the object enumerates");
        assert_eq!(one, 1);
    }

    // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1537-1552
    #[test]
    fn a_deleted_member_is_gone() {
        let object = CustomObject::new(Vec::new());
        object
            .prop_set(&name("a"), MemberFlags::ENSURE, &Variant::from(1i64), None)
            .expect("the member is stored");
        assert_eq!(
            object.delete_member(&name("a"), MemberFlags::NONE, None),
            Ok(())
        );
        assert_eq!(
            error_of(object.prop_get(&name("a"), MemberFlags::NONE, None)),
            ObjectError::MemberNotFound
        );
        assert_eq!(
            object.delete_member(&name("a"), MemberFlags::NONE, None),
            Err(ObjectError::MemberNotFound)
        );
        assert!(object.is_empty());
    }

    // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1759-1785
    #[test]
    fn the_class_names_answer_is_instance_of() {
        let object = CustomObject::new([name("Widget"), name("Thing")]);
        assert_eq!(object.is_instance_of(&name("Object"), None), Ok(true));
        assert_eq!(object.is_instance_of(&name("Widget"), None), Ok(true));
        assert_eq!(object.is_instance_of(&name("Thing"), None), Ok(true));
        assert_eq!(object.is_instance_of(&name("Other"), None), Ok(false));
        assert_eq!(object.class_names(), vec![name("Widget"), name("Thing")]);
    }

    /// An object's type text is its first class name, and a plain object that
    /// carries none is the engine's `unknown type`.
    ///
    /// reference/krkr2/cpp/core/tjs2/tjsVariant.cpp:187-210
    /// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1977-1983
    /// reference/krkr2/cpp/core/tjs2/tjsDebug.cpp:397-417
    #[test]
    fn an_objects_type_text_names_its_first_class_or_unknown() {
        let named = CustomObject::new([name("Widget"), name("Thing")]);
        assert_eq!(named.text_type(), Some(name("instance of class Widget")));
        let unnamed = CustomObject::new(Vec::new());
        assert_eq!(unnamed.text_type(), Some(name("unknown type")));
    }

    /// A context is code, so its text form says it has no class name of its
    /// own even when it is a class.
    ///
    /// reference/krkr2/cpp/core/tjs2/tjsVariant.cpp:187-210
    /// reference/krkr2/cpp/core/tjs2/tjsDebug.cpp:397-417
    #[test]
    fn a_code_contexts_type_text_is_unknown() {
        let class = ContextObject::new(Code::default(), ContextType::Class, "Widget");
        assert_eq!(class.text_type(), Some(name("unknown type")));
        let function = ContextObject::new(Code::default(), ContextType::Function, "run");
        assert_eq!(function.text_type(), Some(name("unknown type")));
    }

    // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1572-1585
    // reference/krkr2/cpp/core/tjs2/tjsObject.h:356
    #[test]
    fn an_invalidated_object_refuses_every_call() {
        let object = CustomObject::new(Vec::new());
        object
            .prop_set(&name("a"), MemberFlags::ENSURE, &Variant::from(1i64), None)
            .expect("the member is stored");
        assert!(object.is_valid());
        assert!(object.invalidate());
        assert!(!object.is_valid());
        // a second invalidation changes nothing
        assert!(!object.invalidate());
        assert_eq!(
            error_of(object.prop_get(&name("a"), MemberFlags::NONE, None)),
            ObjectError::InvalidObject
        );
        assert_eq!(
            object.prop_set(&name("a"), MemberFlags::NONE, &Variant::from(2i64), None),
            Err(ObjectError::InvalidObject)
        );
        assert_eq!(
            object.delete_member(&name("a"), MemberFlags::NONE, None),
            Err(ObjectError::InvalidObject)
        );
        assert_eq!(
            object.enum_members(MemberFlags::NONE, &mut |_, _, _| true),
            Err(ObjectError::InvalidObject)
        );
        assert_eq!(
            object.is_instance_of(&name("Object"), None),
            Err(ObjectError::InvalidObject)
        );
        assert!(object.is_empty());
    }
}
