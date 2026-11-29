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
//! # The two operations that are not a plain walk
//!
//! A write does not create the member on the class while it looks for a base to
//! take it, and creates it on the class only when the caller asked for that and
//! no base holds it. A read that reaches no base answers the miss, which is
//! what a name that is nowhere is.

use std::rc::Rc;

use crate::vm::codegen::context::ContextType;
use crate::vm::runtime::object::{Dispatch, MemberFlags, ObjectError};
use crate::vm::runtime::string::TjsString;
use crate::vm::runtime::variant::{Closure, Variant};

use super::frame::Argv;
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
    /// The code that was run to reach the base raised.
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
    pub(crate) fn member_get(
        &self,
        object: &dyn Dispatch,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Answer, MemberFault> {
        match object.prop_get(name, flags, objthis) {
            Ok(value) => Ok(Answer {
                value,
                objthis: None,
            }),
            Err(absent) if is_absent(&absent) => match class_with_bases(object) {
                Some(proxy) => self.base_answer(&proxy, &mut |base| {
                    let held = base_object(base)?;
                    // the base's own receiver wins, and the caller's applies
                    // when the base carries none
                    let receiver = base.objthis().cloned();
                    let mut answer =
                        self.member_get(held, name, flags, receiver.as_deref().or(objthis))?;
                    answer.objthis = answer.objthis.or(receiver);
                    Ok(answer)
                }),
                None => Err(MemberFault::Surface(absent)),
            },
            Err(error) => Err(MemberFault::Surface(error)),
        }
    }

    /// Writes `name` on `object`, with the base classes of a class object
    /// taking the write its own store does not hold.
    ///
    /// The class's own store is asked first, and not with the member-ensuring
    /// flag: creating the member on the class would shadow the base that holds
    /// it. When no base holds it either and the caller asked for the member to
    /// be ensured, the class creates it, which is what the flag means.
    pub(crate) fn member_set(
        &self,
        object: &dyn Dispatch,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), MemberFault> {
        let Some(proxy) = class_with_bases(object) else {
            return object
                .prop_set(name, flags, value, objthis)
                .map_err(MemberFault::Surface);
        };
        let reach = reach_flags(flags);
        match object.prop_set(name, reach, value, objthis) {
            Ok(()) => return Ok(()),
            Err(error) if is_absent(&error) => {}
            Err(error) => return Err(MemberFault::Surface(error)),
        }
        let taken = self.base_answer(&proxy, &mut |base| {
            let held = base_object(base)?;
            let receiver = base.objthis().cloned();
            self.member_set(held, name, reach, value, receiver.as_deref().or(objthis))
        });
        match taken {
            Ok(()) => Ok(()),
            Err(fault) if fault.is_absent() && flags.contains(MemberFlags::ENSURE) => object
                .prop_set(name, flags, value, objthis)
                .map_err(MemberFault::Surface),
            Err(fault) => Err(fault),
        }
    }

    /// Removes `name` from `object`, with the base classes of a class object
    /// removing it from the base that holds it.
    pub(crate) fn member_delete(
        &self,
        object: &dyn Dispatch,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), MemberFault> {
        match object.delete_member(name, flags, objthis) {
            Ok(()) => Ok(()),
            Err(absent) if is_absent(&absent) => match class_with_bases(object) {
                Some(proxy) => self.base_answer(&proxy, &mut |base| {
                    let held = base_object(base)?;
                    let receiver = base.objthis().cloned();
                    self.member_delete(held, name, flags, receiver.as_deref().or(objthis))
                }),
                None => Err(MemberFault::Surface(absent)),
            },
            Err(error) => Err(MemberFault::Surface(error)),
        }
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
        let global: Rc<dyn Dispatch> = Rc::new(GlobalObject::new());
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
