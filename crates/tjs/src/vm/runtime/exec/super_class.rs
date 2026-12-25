//! The base classes of a class object: the proxy that evaluates them, and the
//! member surface that falls through them.
//!
//! A class object answers the members its own store holds and nothing else. A
//! name its store does not hold is answered by the class's bases: the front end
//! compiles one **super-class proxy** per class — the context whose code
//! evaluates the class's `extends` expressions — and records the place in that
//! code where each base class is evaluated. The member surface runs the proxy
//! from each of those places, from the **last** base in source order to the
//! first, and asks the object each one answers for the member. The first base
//! that answers wins, and the last expression of an `extends` list is the one
//! that answers first because it is the base the class was written against most
//! directly.
//!
//! A base that answers "no such member" leaves the walk to the next one, and a
//! walk that runs out answers the miss. Everything else ends it: a value, a
//! refusal the base's own surface made, and — most of all — a raise out of the
//! proxy's own code. A raise is the code's failure and never a miss, so it
//! travels to the caller as it is.
//!
//! # Why the walk is here and not on the class object
//!
//! Running a proxy is running code: its frame comes from the machine's page
//! pool, and a bare name in it resolves through the machine's global object.
//! [`ContextObject`]'s own surface has no machine behind it, so it answers its
//! store only ([`super::ContextObject`]); every member surface entry that has a
//! machine — the member instructions, a named call, a construction and a
//! property operation — reads and writes through [`Machine`] instead.
//!
//! # The property
//!
//! A property object is the one object that answers a *null* member name, and its
//! answer is code: the getter for a read and the setter for a write. That is why
//! the answer is here as well — and why a member whose **value** is a property
//! object is served by it, which is what a plain read or write of a property
//! does. A write finds that value in the same lookup that would have written the
//! member ([`Dispatch::prop_set_through`]), so the test for it costs no second
//! lookup. An operation the property declares no accessor for is the language's
//! access denial, not a miss, so it travels as the raise it is.
//!
//! # The two operations that are not a plain walk
//!
//! A write does not create the member on the class while it looks for a base to
//! take it, and creates it on the class only when the caller asked for that and
//! no base holds it. A read that reaches no base answers the miss, which is
//! what a name that is nowhere is.

use std::rc::Rc;

use crate::vm::codegen::context::ContextType;
use crate::vm::runtime::cache::MemberSite;
use crate::vm::runtime::object::{Dispatch, MemberFlags, ObjectError, property_context};
use crate::vm::runtime::string::TjsString;
use crate::vm::runtime::variant::{Closure, Variant};

use super::frame::Argv;
use super::member;
use super::throw::Unwind;
use super::{ContextObject, Machine, Raise};

/// The proxy that evaluates a class's base classes, and the place in its code
/// each base is evaluated at.
#[derive(Debug)]
pub struct SuperClass {
    /// The context whose code evaluates the base classes.
    getter: Rc<ContextObject>,
    /// The stream offsets where the bases' code starts, in source order.
    places: Vec<usize>,
}

impl SuperClass {
    /// The proxy of a class, with the place of every base class.
    pub(crate) fn new(getter: Rc<ContextObject>, places: Vec<usize>) -> Self {
        Self { getter, places }
    }

    /// The context whose code evaluates the base classes.
    pub fn getter(&self) -> &Rc<ContextObject> {
        &self.getter
    }

    /// The stream offsets where the bases are evaluated, in source order.
    pub fn places(&self) -> &[usize] {
        &self.places
    }
}

/// A member a surface answered, and the receiver the answering object carries.
pub struct Answer {
    /// The value the surface answered.
    pub value: Variant,
    /// The receiver the answering base's closure carries, when it carries one:
    /// it takes the place of the receiver the caller handed over.
    pub objthis: Option<Rc<dyn Dispatch>>,
}

/// The failure of a member surface call.
#[derive(Debug)]
pub enum MemberFault {
    /// The surface's own answer: an absent member, or a refusal.
    Surface(ObjectError),
    /// Code ran and raised: the proxy that reaches a base class, an accessor a
    /// property runs, and the access denial a property without the accessor for
    /// the operation answers.
    Raised(Unwind),
}

impl From<Unwind> for MemberFault {
    fn from(unwind: Unwind) -> Self {
        Self::Raised(unwind)
    }
}

impl MemberFault {
    /// Whether the failure says the member is not there, which is what leaves a
    /// walk to its next base.
    fn is_absent(&self) -> bool {
        match self {
            Self::Surface(error) => is_absent(error),
            Self::Raised(_) => false,
        }
    }
}

impl Machine {
    /// Reads `name` from `object`, with the base classes of a class object
    /// answering the names its own store does not hold.
    ///
    /// The null member name is not a name: a read of it reaches the object's
    /// default member, and [`Self::default_member_get`] answers it. A member
    /// whose value is a property object is served by that object, which is what
    /// a plain read of a property is. The receiver travels as a handle because
    /// running the getter is running code, and the accessor runs with the
    /// receiver the read was handed.
    ///
    /// `site` is the member site of the instruction the read belongs to, when it
    /// has one: the object's own store answers the read from the site instead of
    /// the probe when the site names it, and the site is otherwise what the probe
    /// records. `None` is a read no instruction names, and it is the probe.
    #[inline(always)]
    pub(crate) fn member_get(
        &self,
        object: &dyn Dispatch,
        name: &TjsString,
        flags: MemberFlags,
        receiver: Option<&Rc<dyn Dispatch>>,
        site: Option<&MemberSite>,
    ) -> Result<Answer, MemberFault> {
        if name.is_empty() {
            return self.default_member_get(object, receiver);
        }
        let objthis = receiver.map(|handle| &**handle);
        match object.prop_get_with(site, name, flags, objthis) {
            Ok(value) => {
                if flags.contains(MemberFlags::IGNORE_PROPERTY) {
                    return Ok(Answer {
                        value,
                        objthis: None,
                    });
                }
                self.value_answer(value, receiver)
            }
            Err(error) => self.member_get_miss(object, name, flags, receiver, site, error),
        }
    }

    /// Reads the value a member store answered, serving a property object when
    /// the store left one as the member value.
    ///
    /// A script property member is stored as its property object, and the store
    /// answers that object rather than running the getter. A native property
    /// object's default member answers its getter, and the getter's own result
    /// is the value: only the object the store or native property answered is
    /// served, never a property object the getter deliberately returned.
    fn value_answer(
        &self,
        mut value: Variant,
        receiver: Option<&Rc<dyn Dispatch>>,
    ) -> Result<Answer, MemberFault> {
        let mut reached = receiver.cloned();
        let mut last_id = None;
        loop {
            let (held, own_receiver) = match &value {
                Variant::Object(closure) => match closure.object() {
                    Some(held) => (Rc::clone(held), closure.objthis().cloned()),
                    None => {
                        return Ok(Answer {
                            value,
                            objthis: None,
                        });
                    }
                },
                _ => {
                    return Ok(Answer {
                        value,
                        objthis: None,
                    });
                }
            };
            let receiver = own_receiver.or(reached);
            if let Some(property) = property_context(held.as_ref()) {
                return self.property_read(property, receiver.as_ref());
            }
            if held.is_property_object() {
                let id = held.object_id();
                if id.is_some() && id == last_id {
                    return Ok(Answer {
                        value,
                        objthis: None,
                    });
                }
                last_id = id;
                value = held
                    .prop_get_default(receiver.as_ref().map(|handle| handle.as_ref()))
                    .map_err(MemberFault::Surface)?;
                reached = receiver;
                continue;
            }
            return Ok(Answer {
                value,
                objthis: None,
            });
        }
    }

    /// Cold path for a member read that missed the object's own store.
    #[cold]
    #[inline(never)]
    pub(super) fn member_get_miss(
        &self,
        object: &dyn Dispatch,
        name: &TjsString,
        flags: MemberFlags,
        receiver: Option<&Rc<dyn Dispatch>>,
        site: Option<&MemberSite>,
        error: ObjectError,
    ) -> Result<Answer, MemberFault> {
        if !is_absent(&error) {
            return Err(MemberFault::Surface(error));
        }
        let Some(proxy) = class_with_bases(object) else {
            return Err(MemberFault::Surface(error));
        };
        let answer = self.base_answer(&proxy, &mut |base| {
            let held = base_object(base)?;
            let reached = base.objthis().cloned().or_else(|| receiver.cloned());
            let mut answer = self.member_get(held, name, flags, reached.as_ref(), site)?;
            answer.objthis = answer.objthis.or(reached);
            Ok(answer)
        })?;
        if !flags.contains(MemberFlags::IGNORE_PROPERTY)
            && let Variant::Object(closure) = &answer.value
            && let Some(property) = closure
                .object()
                .and_then(|held| property_context(held.as_ref()))
        {
            let reached = closure.objthis().cloned().or_else(|| receiver.cloned());
            return self.property_read(property, reached.as_ref());
        }
        Ok(answer)
    }

    /// Writes `name` on `object`, with the base classes of a class object
    /// taking the write its own store does not hold.
    ///
    /// The class's own store is asked first, and not with the member-ensuring
    /// flag: creating the member on the class would shadow the base that holds
    /// it. When no base holds it either and the caller asked for the member to
    /// be ensured, the class creates it, which is what the flag means.
    ///
    /// A write of a property object's null member name runs its setter, and a
    /// member whose value is a property object takes the write through that
    /// object's setter, which is what a plain write of a property is. The object
    /// answers that value with the write it could not take, so the test and the
    /// write share one lookup of the member.
    ///
    /// The null member name is not a name: a write of it reaches the object's
    /// default member, and [`Self::default_member_set`] takes it.
    #[inline(always)]
    pub(crate) fn member_set(
        &self,
        object: &dyn Dispatch,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        receiver: Option<&Rc<dyn Dispatch>>,
        site: Option<&MemberSite>,
    ) -> Result<(), MemberFault> {
        if name.is_empty() {
            return self.default_member_set(object, receiver, value);
        }
        let reach = reach_flags(flags);
        match self.write_member(object, site, name, reach, value, receiver) {
            Ok(()) => Ok(()),
            Err(fault) => self.member_set_miss(object, name, flags, value, receiver, fault),
        }
    }

    /// Cold path for a member write that missed the object's own store.
    #[cold]
    #[inline(never)]
    pub(super) fn member_set_miss(
        &self,
        object: &dyn Dispatch,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        receiver: Option<&Rc<dyn Dispatch>>,
        fault: MemberFault,
    ) -> Result<(), MemberFault> {
        if !fault.is_absent() {
            return Err(fault);
        }
        let reach = reach_flags(flags);
        let objthis = receiver.map(|handle| &**handle);
        if let Some(proxy) = class_with_bases(object) {
            let taken = self.base_answer(&proxy, &mut |base| {
                let held = base_object(base)?;
                let reached = base.objthis().cloned().or_else(|| receiver.cloned());
                self.member_set(held, name, reach, value, reached.as_ref(), None)
            });
            match taken {
                Ok(()) => return Ok(()),
                Err(base_fault)
                    if base_fault.is_absent() && flags.contains(MemberFlags::ENSURE) =>
                {
                    return object
                        .prop_set(name, flags, value, objthis)
                        .map_err(MemberFault::Surface);
                }
                Err(base_fault) => return Err(base_fault),
            }
        }
        if flags.contains(MemberFlags::ENSURE) {
            return object
                .prop_set(name, flags, value, objthis)
                .map_err(MemberFault::Surface);
        }
        Err(fault)
    }

    /// Writes `name` on `object`, and hands the write to the property object the
    /// member holds when it holds one.
    ///
    /// A member whose value is a property object is written through that object's
    /// setter, which is what a plain write of a property is: the object answers
    /// the value it could not write, and the receiver it takes is the one its own
    /// closure carries, or the one the write was handed while it carries none.
    /// Runs the setter of a property object returned by a through-write.
    #[cold]
    #[inline(never)]
    pub(super) fn write_held_property(
        &self,
        held: Closure,
        receiver: Option<&Rc<dyn Dispatch>>,
        value: &Variant,
    ) -> Result<(), MemberFault> {
        let reached = held.objthis().cloned().or_else(|| receiver.cloned());
        let Some(property) = held
            .object()
            .and_then(|object| property_context(object.as_ref()))
        else {
            return Err(not_a_property());
        };
        self.property_write(property, reached.as_ref(), value)
    }

    #[inline(always)]
    fn write_member(
        &self,
        object: &dyn Dispatch,
        site: Option<&MemberSite>,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        receiver: Option<&Rc<dyn Dispatch>>,
    ) -> Result<(), MemberFault> {
        let objthis = receiver.map(|handle| &**handle);
        match object.prop_set_through_with(site, name, flags, value, objthis) {
            Ok(None) => Ok(()),
            Ok(Some(held)) => self.write_held_property(held, receiver, value),
            Err(error) => Err(MemberFault::Surface(error)),
        }
    }

    /// Removes `name` from `object`, with the base classes of a class object
    /// removing it from the base that holds it.
    pub(crate) fn member_delete(
        &self,
        object: &dyn Dispatch,
        name: &TjsString,
        flags: MemberFlags,
        receiver: Option<&Rc<dyn Dispatch>>,
    ) -> Result<(), MemberFault> {
        let objthis = receiver.map(|handle| &**handle);
        match object.delete_member(name, flags, objthis) {
            Ok(()) => Ok(()),
            Err(absent) if is_absent(&absent) => match class_with_bases(object) {
                Some(proxy) => self.base_answer(&proxy, &mut |base| {
                    let held = base_object(base)?;
                    let reached = base.objthis().cloned().or_else(|| receiver.cloned());
                    self.member_delete(held, name, flags, reached.as_ref())
                }),
                None => Err(MemberFault::Surface(absent)),
            },
            Err(error) => Err(MemberFault::Surface(error)),
        }
    }

    /// Reads the null member name from `object`: the value's default member.
    ///
    /// A property object answers it with its getter, and every other object with
    /// the default-member entry of its own surface — which for an object that
    /// declares no default member is the language's type failure, not an absent
    /// name. The name is not looked up, so no base class is asked and nothing is
    /// created, and the receiver is the value's own closure's or the caller's.
    pub(super) fn default_member_get(
        &self,
        object: &dyn Dispatch,
        receiver: Option<&Rc<dyn Dispatch>>,
    ) -> Result<Answer, MemberFault> {
        if let Some(property) = property_context(object) {
            return self.property_read(property, receiver);
        }
        let objthis = receiver.map(|handle| &**handle);
        let value = object
            .prop_get_default(objthis)
            .map_err(MemberFault::Surface)?;
        if object.is_property_object() {
            return self.value_answer(value, receiver);
        }
        Ok(Answer {
            value,
            objthis: None,
        })
    }

    /// Writes the null member name on `object`: the value's default member; see
    /// [`Self::default_member_get`].
    pub(super) fn default_member_set(
        &self,
        object: &dyn Dispatch,
        receiver: Option<&Rc<dyn Dispatch>>,
        value: &Variant,
    ) -> Result<(), MemberFault> {
        if let Some(property) = property_context(object) {
            return self.property_write(property, receiver, value);
        }
        let objthis = receiver.map(|handle| &**handle);
        object
            .prop_set_default(value, objthis)
            .map_err(MemberFault::Surface)
    }

    /// Reads a property object's null member name: its getter, run with the
    /// receiver the read was handed.
    ///
    /// A property that declares no getter answers the language's access denial,
    /// which is not a miss: the property is there and the read is not allowed.
    pub(super) fn property_read(
        &self,
        property: &ContextObject,
        receiver: Option<&Rc<dyn Dispatch>>,
    ) -> Result<Answer, MemberFault> {
        let Some(getter) = property
            .accessors()
            .and_then(|accessors| accessors.getter.clone())
        else {
            return Err(MemberFault::Raised(member::access_denied()));
        };
        let value = self
            .call_context_traced(&getter, receiver.cloned(), Argv::values(&[]))
            .map_err(MemberFault::Raised)?;
        Ok(Answer {
            value,
            objthis: None,
        })
    }

    /// Writes a property object's null member name: its setter, run with the
    /// value and the receiver the write was handed.
    ///
    /// A property that declares no setter answers the language's access denial.
    fn property_write(
        &self,
        property: &ContextObject,
        receiver: Option<&Rc<dyn Dispatch>>,
        value: &Variant,
    ) -> Result<(), MemberFault> {
        let Some(setter) = property
            .accessors()
            .and_then(|accessors| accessors.setter.clone())
        else {
            return Err(MemberFault::Raised(member::access_denied()));
        };
        self.call_context_traced(
            &setter,
            receiver.cloned(),
            Argv::values(std::slice::from_ref(value)),
        )
        .map(|_answer| ())
        .map_err(MemberFault::Raised)
    }

    /// Asks each base class a proxy evaluates, from the last one in source
    /// order to the first, and answers the first answer that is not the miss of
    /// an absent member.
    ///
    /// A raise out of the proxy's own code ends the walk: the code that names
    /// the base failed, which is not the same thing as a base that has no such
    /// member.
    fn base_answer<T>(
        &self,
        proxy: &SuperClass,
        ask: &mut dyn FnMut(&Closure) -> Result<T, MemberFault>,
    ) -> Result<T, MemberFault> {
        for place in proxy.places().iter().rev() {
            let value = self
                .run_context_at(proxy.getter(), *place, None, Argv::values(&[]))
                .map_err(MemberFault::Raised)?;
            let base = base_closure(value)?;
            match ask(&base) {
                Err(fault) if fault.is_absent() => {}
                other => return other,
            }
        }
        Err(MemberFault::Surface(ObjectError::MemberNotFound))
    }
}

/// The failure a write answers with when the value it was told to write through
/// is not a property object at all.
///
/// A store answers only a value its own member held, so this is a store that
/// broke its word rather than a script's failure: it raises where it happened.
#[cold]
#[inline(never)]
fn not_a_property() -> MemberFault {
    MemberFault::Raised(
        super::Fault::Broken("a write answered a value that is not a property").into(),
    )
}

/// The base classes `object` answers members through, when `object` is a class
/// whose base classes can answer for it.
fn class_with_bases(object: &dyn Dispatch) -> Option<Rc<SuperClass>> {
    let class = object.context()?;
    if class.kind() != ContextType::Class {
        return None;
    }
    class.super_class()
}

/// Whether a surface's error says the member is not there.
fn is_absent(error: &ObjectError) -> bool {
    matches!(
        error,
        ObjectError::MemberNotFound | ObjectError::MemberMustExist
    )
}

/// The flags a write uses while it looks for the member: every flag the caller
/// gave, except that a member is not created unless properties are ignored.
///
/// The engine's rule is that a write looks for the member it writes and only
/// creates it for the object the write named; `ignore property` names the write
/// that goes straight to the member, so it keeps the creating flag as it is.
fn reach_flags(flags: MemberFlags) -> MemberFlags {
    if flags.contains(MemberFlags::IGNORE_PROPERTY) {
        flags
    } else {
        MemberFlags::from_bits(flags.bits() & !MemberFlags::ENSURE.bits())
    }
}

/// The object one base class's expression answered.
fn base_closure(value: Variant) -> Result<Closure, MemberFault> {
    match value {
        Variant::Object(closure) if closure.object().is_some() => Ok(closure),
        // a base class that is not an object is a member read on a null
        // closure, which is the failure the engine raises for one
        _ => Err(MemberFault::Raised(Raise::NullAccess.into())),
    }
}

/// The object a base's closure names.
fn base_object(base: &Closure) -> Result<&dyn Dispatch, MemberFault> {
    match base.object() {
        Some(object) => Ok(object.as_ref()),
        None => Err(MemberFault::Raised(Raise::NullAccess.into())),
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use crate::vm::runtime::global::GlobalObject;
    use crate::vm::runtime::string::TjsString;
    use crate::vm::runtime::variant::Variant;

    use super::super::build::compile;
    use super::super::throw::Unwind;
    use super::*;

    /// Runs one script in the Rust executor, with the engine's global object
    /// as the only object the script can name.
    fn run(script: &str) -> Result<Variant, Unwind> {
        let block = compile(&TjsString::from(script), false, true).expect("the script compiles");
        let global: Rc<dyn Dispatch> = GlobalObject::new_rc();
        let mut machine = Machine::with_global(global);
        let top = block.top_level().expect("the block has a top level");
        machine.run_context(top.object(), None, &[])
    }

    /// The text a script answered.
    fn answer(script: &str) -> String {
        match run(script) {
            Ok(value) => value
                .to_string()
                .expect("the answer is a value")
                .to_string(),
            Err(unwind) => panic!(
                "the script raised: {}",
                super::super::throw::message_of(&unwind)
            ),
        }
    }

    /// A class answers a member its own store does not hold from its base
    /// classes, the last one in source order first; a member only a further
    /// base holds is still found
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2755-2762`,
    /// `:2843-2851`).
    #[test]
    fn the_nearer_base_answers_first_and_a_further_base_still_answers() {
        assert_eq!(
            answer(
                r#"
class Far {
    function who() { return "far"; }
    function farOnly() { return 7; }
}
class Near {
    function who() { return "near"; }
}
class Both extends Far, Near {
    function own() { return "own"; }
}
return Both.own() + "|" + Both.who() + "|" + Both.farOnly();
"#
            ),
            "own|near|7"
        );
    }

    /// A member no class in the chain holds is the miss it would be without a
    /// base class at all, and a native class at the end of the chain serves its
    /// members like a script one
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2755-2762`,
    /// `:2843-2851`).
    #[test]
    fn a_native_base_at_the_end_of_the_chain_serves_its_members() {
        assert_eq!(
            answer(
                r#"
class First {
    function first() { return 1; }
}
class Second {
    function second() { return 2; }
}
class Chain extends First, Second, Array {
}
return Chain.first() + "|" + Chain.second() + "|" + typeof Chain.push + "|" + typeof Chain.nothing;
"#
            ),
            "1|2|Object|undefined"
        );
    }

    /// A raise out of the code that evaluates a base class is the raise, not a
    /// miss: the class has no base to fall back to, and the script sees the
    /// failure the expression made
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2761`).
    #[test]
    fn a_raise_out_of_the_proxy_is_not_a_miss() {
        let failure = run(r#"
class Missing extends noSuchClass {
}
return Missing.anything;
"#)
        .expect_err("the base class does not exist");
        assert_eq!(
            super::super::throw::message_of(&failure),
            "Member \"noSuchClass\" does not exist"
        );
    }
}
