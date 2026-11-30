//! Member access: the instructions that read, write, delete, type and compound a
//! member.
//!
//! A member instruction names a value to reach into and a name to reach for.
//! The value is a register; the name is a slot of the constant area for the
//! direct form and a register for the indirect one. Both outlive the
//! instruction, so the name is read where it lies: a name that is already a
//! text is looked up as it is, and only a name that is another value is
//! converted, once, where a lookup needs text. What the instruction then
//! does depends on the kind of the value, and that is the whole point of this
//! module: a text and a byte string are **their own member surface**, not
//! objects, and the interpreter reaches them before it ever looks for an
//! object.
//!
//! | value | a read | a write |
//! |---|---|---|
//! | a text | its length, or one of its units | refused: a text cannot grow |
//! | a byte string | its length, or one of its bytes | refused |
//! | anything else | the object's member surface | the object's member surface |
//!
//! The diversions are not an optimisation of the object path and must not be
//! merged with it: a text has no member map, its `length` is not a member, and
//! its index is a code unit rather than a position in a container. A port that
//! sent a text to the object path would answer a different value rather than
//! fail, which is worse than a refusal.
//!
//! # The two index rules differ
//!
//! A text's index `n` answers the empty text when `n` is exactly its length,
//! and raises only outside `0 …= length`; a byte string's index raises at
//! `length` as well, because a byte string has no "the end is empty" rule. Both
//! are the engine's, and the asymmetry is real.
//!
//! # The type of a subscripted text
//!
//! The direct form of `typeof` reads the member into the destination and then
//! applies the type, so `typeof s.length` answers `Integer` — and so does the
//! indirect form's byte-string branch. The indirect form's **text** branch is
//! the exception: the engine applies the type to `ra[code[1]]`, which indexes
//! the variant array by a *byte* address rather than by a register number, so
//! it writes somewhere outside the frame and the destination keeps the
//! character it read. `typeof s[1]` is therefore the character, not `String`.
//! That is recorded as `string_subscript_typeof` in the object model's fixture,
//! and computing the type from the value would be more correct than the engine
//! and therefore wrong.

use std::borrow::Cow;
use std::rc::Rc;

use crate::vm::runtime::cache::MemberSite;
use crate::vm::runtime::object::{Dispatch, MemberFlags, ObjectError};
use crate::vm::runtime::octet::Octet;
use crate::vm::runtime::string::TjsString;
use crate::vm::runtime::variant::{Closure, Target, Variant};

use super::Machine;
use super::decode::{Operator, PropertyForm};
use super::frame::{Code, Frame};
use super::instruction::{Form, Name, Slot};
use super::op;
use super::super_class::MemberFault;
use super::throw::Unwind;
use super::{Fault, Raise};

/// The text a value with no text answers when a member instruction names it
/// with one: nothing, so the lookup then answers "no such member" for the empty
/// name.
const NO_NAME: &str = "";

/// The member a text and a byte string answer their count with.
const LENGTH: &str = "length";

/// The operands one member instruction carries: the register that holds the
/// value the member is reached on, the name it reaches for, the form that name
/// takes and the flags the instruction was encoded with.
///
/// The four named-member instructions — a read, a write, a delete and a
/// `typeof` — differ only in what they do with the member once it is reached.
/// Which member it is, is these four values, so they travel as one and the
/// instruction that runs them keeps its own answer slot beside them.
pub struct Operands<'a> {
    /// The register that holds the value the member is reached on.
    pub holder: Slot,
    /// Where the member's name comes from: a constant-area index for the direct
    /// form and a register for the indirect one.
    pub name: &'a Name,
    /// The form the name takes.
    pub form: Form,
    /// The flags the instruction carries. A delete carries none.
    pub flags: MemberFlags,
}

/// A read: `%d = %o[@k]` or `%d = %o[%n]`.
///
/// `site` is the instruction's own member site, when its member is the
/// instruction's constant: the read records where it found the member there and
/// answers from it the next time without the probe. A read the site does not
/// answer is the probe, which is the read this instruction always makes.
pub fn read(
    machine: &Machine,
    code: &Code,
    frame: &mut Frame,
    operands: Operands<'_>,
    destination: Slot,
    site: Option<&MemberSite>,
) -> Result<(), Unwind> {
    let Operands {
        holder,
        name,
        form,
        flags,
    } = operands;
    let name = name_of(machine, code, frame, name);
    let value = frame.slot(holder);
    let answer = match value {
        Variant::String(text) => string_get(text, name)?,
        Variant::Octet(octet) => octet_get(octet, name)?,
        _ => match object_get(machine, value, form, name, flags, frame, site) {
            Ok(read) => read,
            // only a raise builds a failure: it keeps the name the surface
            // answered with and the class of the value it was reached on
            Err(fault) => return Err(read_fault(fault, name, value)),
        },
    };
    frame.store(destination, answer);
    Ok(())
}

/// The failure a member read becomes for the instruction.
#[cold]
#[inline(never)]
fn read_fault(fault: MemberFault, name: MemberName<'_>, value: &Variant) -> Unwind {
    match name.text() {
        Ok(text) => surface_fault(fault, text.as_ref(), value),
        Err(unwind) => unwind,
    }
}

/// A write: `%o[@k] = %v` or `%o[%n] = %v`, and the four spellings that decide
/// whether the member is created, hidden or written through its property.
pub fn write(
    machine: &Machine,
    code: &Code,
    frame: &mut Frame,
    operands: Operands<'_>,
    written: Slot,
    site: Option<&MemberSite>,
) -> Result<(), Unwind> {
    let Operands {
        holder,
        name,
        form,
        flags,
    } = operands;
    let name = name_of(machine, code, frame, name);
    let value = frame.slot(written);
    let target = frame.slot(holder);
    match target {
        // a text and a byte string cannot grow, and the refusal is an access
        // denial rather than a missing member
        Variant::String(_) | Variant::Octet(_) => Err(write_refused(name)),
        _ => {
            let (object, receiver) =
                write_target(target, frame).map_err(|fault| write_fault(fault, name, target))?;
            match object_set(
                machine,
                object,
                form,
                MemberWrite {
                    name,
                    value,
                    flags,
                    receiver,
                    site,
                },
            ) {
                Ok(()) => Ok(()),
                Err(fault) => Err(write_fault(fault, name, target)),
            }
        }
    }
}

/// The failure a member write becomes for the instruction.
#[cold]
#[inline(never)]
fn write_fault(fault: MemberFault, name: MemberName<'_>, target: &Variant) -> Unwind {
    match name.text() {
        Ok(text) => surface_fault(fault, text.as_ref(), target),
        Err(unwind) => unwind,
    }
}

/// A read through a property object: `%d = *%s`.
///
/// The member name is the null one the engine passes, which this surface spells
/// as the empty text. A property object answers it with its getter, run with the
/// receiver the surface is handed — the value's own, or the frame's while the
/// value carries none; an object that is not a property declares no accessor for
/// it and refuses, and a script sees a raise either way.
pub fn read_property(
    machine: &Machine,
    frame: &mut Frame,
    destination: Slot,
    holder: Slot,
) -> Result<(), Unwind> {
    let target = frame.slot(holder);
    let name = machine.empty_name();
    let answer = match object_get(
        machine,
        target,
        Form::Direct,
        MemberName::Empty(name),
        MemberFlags::NONE,
        frame,
        None,
    ) {
        Ok(read) => read,
        Err(fault) => return Err(surface_fault(fault, name, target)),
    };
    frame.store(destination, answer);
    Ok(())
}

/// A write through a property object: `*%o = %v`.
///
/// The value reaches the surface with the receiver a read gets: the value's own,
/// or the frame's while the value carries none.
pub fn write_property(
    machine: &Machine,
    frame: &mut Frame,
    holder: Slot,
    written: Slot,
) -> Result<(), Unwind> {
    let target = frame.slot(holder);
    let value = frame.slot(written);
    let name = machine.empty_name();
    let (object, receiver) =
        write_target(target, frame).map_err(|fault| surface_fault(fault, name, target))?;
    object_set(
        machine,
        object,
        Form::Direct,
        MemberWrite {
            name: MemberName::Empty(name),
            value,
            flags: MemberFlags::NONE,
            receiver,
            site: None,
        },
    )
    .map_err(|fault| surface_fault(fault, name, target))
}

/// A compound operation on a member: a read, the operation, and the write back.
///
/// The named forms take the member's current value through the object surface,
/// apply the operation into an answer of its own, and write the answer back
/// through the same surface a plain write uses. The left-operand read keeps the
/// object's own missing-member rule and ensures a name that reads as void before
/// the operation runs. The closure form names no member: it asks the object's own
/// `operation` entry first, because an object that serves the operator has
/// already applied it to its default member, and one that answers that it does
/// not serve it takes the same three steps on the default member, which is what
/// a property object's accessors are.
///
/// # Why the named forms do not consult the object's own entry
///
/// The surface the operation would reach through is the object's name-kind
/// entry, which this runtime's object surface does not have: it takes the
/// operator and the right operand only. So a named member takes the base
/// object's path. Every object that does not override the entry behaves
/// identically; an object that does override it is reached by the closure form.
pub(super) fn operate(
    machine: &Machine,
    code: &Code,
    frame: &mut Frame,
    call: OperationCall<'_>,
) -> Result<(), Unwind> {
    let OperationCall {
        what,
        form,
        target,
        object,
        name,
        parameter,
    } = call;
    let reached = frame.slot(object);
    let closure = as_closure(reached)?;
    let holder = match closure.object() {
        Some(holder) => holder,
        None => return Err(null_object()),
    };
    // the receiver the surface is handed: the value's own, and the frame's
    // while the value carries none
    let receiver = closure.objthis().or_else(|| frame.receiver_ref());
    let void = Variant::Void;
    let parameter = match parameter {
        Some(slot) => frame.slot(slot),
        None => &void,
    };
    let name = name_of(machine, code, frame, name);
    let text = name.text()?;
    if form == PropertyForm::Closure {
        let operator = match what {
            Operation::Operator(operator) => operator.name(),
            Operation::Step(up) => {
                if up {
                    "inc"
                } else {
                    "dec"
                }
            }
        };
        let operator = TjsString::from(operator);
        let served = holder.operation(&operator, parameter, receiver.map(|handle| &**handle))?;
        if !served {
            let current = machine
                .default_member_get(holder.as_ref(), receiver)
                .map_err(|fault| surface_fault(fault, machine.empty_name(), reached))?
                .value;
            let mut answer = Variant::Void;
            apply_operation(what, &current, parameter, &mut answer)?;
            machine
                .default_member_set(holder.as_ref(), receiver, &answer)
                .map_err(|fault| surface_fault(fault, machine.empty_name(), reached))?;
            frame.store(target, answer);
            return Ok(());
        }
        // the object applied the operation to its own default member, and that
        // member is what the instruction answers with
        let answer = machine
            .default_member_get(holder.as_ref(), receiver)
            .map_err(|fault| surface_fault(fault, machine.empty_name(), reached))?;
        frame.store(target, answer.value);
        return Ok(());
    }
    let current = operation_operand(machine, holder.as_ref(), &text, receiver, reached)?;
    let mut answer = Variant::Void;
    apply_operation(what, &current, parameter, &mut answer)?;
    machine
        .member_set(holder.as_ref(), &text, MemberFlags::NONE, &answer, receiver)
        .map_err(|fault| surface_fault(fault, &text, reached))?;
    frame.store(target, answer);
    Ok(())
}

/// Reads a compound operation's left operand through the object's own surface.
///
/// An object that refuses an absent name raises here. An object that answers the
/// name as void has the member ensured before the operation, with property
/// invocation disabled so a present property's getter still runs exactly once.
fn operation_operand(
    machine: &Machine,
    holder: &dyn Dispatch,
    name: &TjsString,
    receiver: Option<&Rc<dyn Dispatch>>,
    reached: &Variant,
) -> Result<Variant, Unwind> {
    let current = machine
        .member_get(holder, name, MemberFlags::NONE, receiver, None)
        .map_err(|fault| surface_fault(fault, name, reached))?;
    if !name.is_empty() && matches!(&current.value, Variant::Void) {
        machine
            .member_get(
                holder,
                name,
                MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY,
                receiver,
                None,
            )
            .map_err(|fault| surface_fault(fault, name, reached))?;
    }
    Ok(current.value)
}

/// Applies the operation to the member's current value and the right operand,
/// writing the answer where the caller keeps it.
fn apply_operation(
    what: Operation,
    current: &Variant,
    parameter: &Variant,
    answer: &mut Variant,
) -> Result<(), Unwind> {
    match what {
        Operation::Operator(operator) => op::apply_into(operator, current, parameter, answer),
        Operation::Step(up) => {
            *answer = if up {
                op::step_up(current)?
            } else {
                op::step_down(current)?
            };
            Ok(())
        }
    }
}

/// One compound member operation, as the instruction spells it.
pub(super) struct OperationCall<'a> {
    /// The operation the instruction applies.
    pub(super) what: Operation,
    /// The form the instruction takes.
    pub(super) form: PropertyForm,
    /// The slot the result goes to, or none.
    pub(super) target: Slot,
    /// The slot that holds the object.
    pub(super) object: Slot,
    /// Where the member's name comes from.
    pub(super) name: &'a Name,
    /// The slot that holds the right operand, when there is one.
    pub(super) parameter: Option<Slot>,
}

/// The operation a compound member instruction applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Operation {
    /// A compound assignment.
    Operator(Operator),
    /// An increment or a decrement; the flag says which.
    Step(bool),
}

/// A delete: `%d = delete %o[@k]` and its indirect form.
///
/// A failure answers a false rather than raising, and the destination may be
/// the discard register, which asks for no answer.
pub fn delete(
    machine: &Machine,
    code: &Code,
    frame: &mut Frame,
    operands: Operands<'_>,
    destination: Slot,
) -> Result<(), Unwind> {
    let Operands {
        holder, name, form, ..
    } = operands;
    let name = name_of(machine, code, frame, name);
    let value = frame.slot(holder);
    let closure = as_closure(value)?;
    let object = closure.object().ok_or_else(null_object)?;
    let text = name.text()?;
    // the direct form hands the delete the frame's own receiver and the
    // indirect one the closure's
    let receiver = match form {
        Form::Direct => frame.receiver_ref(),
        Form::Indirect => closure.objthis().or_else(|| frame.receiver_ref()),
    };
    let answer = match machine.member_delete(object.as_ref(), &text, MemberFlags::NONE, receiver) {
        Ok(()) => Variant::Integer(1),
        // a refusal is the answer, not a failure the instruction reports; a
        // raise out of the code that reaches a base class is the code's own
        Err(MemberFault::Raised(unwind)) => return Err(unwind),
        Err(MemberFault::Surface(_refused)) => Variant::Integer(0),
    };
    frame.store(destination, answer);
    Ok(())
}

/// The type of a member: `%d = typeof %o[@k]` and its indirect form.
///
/// The forms do not answer a refusal alike. The indirect form's text branch
/// answers the text `undefined` for every refusal of the read, because the
/// engine writes that text without asking what the read failed with; the direct
/// form and the by-number branch answer it for an absent member alone and raise
/// anything else.
pub fn type_of(
    machine: &Machine,
    code: &Code,
    frame: &mut Frame,
    operands: Operands<'_>,
    destination: Slot,
) -> Result<(), Unwind> {
    let Operands {
        holder,
        name,
        form,
        flags,
    } = operands;
    let name = name_of(machine, code, frame, name);
    let value = frame.slot(holder);
    let answer = match value {
        Variant::String(text) => {
            let character = string_get(text, name)?;
            // the indirect form's text branch never reaches its destination, so
            // the character it read is the answer
            match form {
                Form::Direct => type_of_value(&character),
                Form::Indirect => character,
            }
        }
        // the byte string's branch applies the type in both forms
        Variant::Octet(octet) => type_of_value(&octet_get(octet, name)?),
        _ => match object_get(machine, value, form, name, flags, frame, None) {
            Ok(read) => type_of_value(&read),
            Err(fault) => {
                // an absent member is the text `undefined` in every form, and
                // the indirect form's text branch answers that text for every
                // refusal the read made
                let absent = matches!(
                    &fault,
                    MemberFault::Surface(
                        ObjectError::MemberNotFound | ObjectError::MemberMustExist
                    )
                );
                let indirect_text =
                    form == Form::Indirect && !matches!(name.value(), Some(Variant::Integer(_)));
                if absent || (indirect_text && is_refusal(&fault)) {
                    Variant::String(TjsString::from("undefined"))
                } else {
                    return Err(surface_fault(fault, name.text()?.as_ref(), value));
                }
            }
        },
    };
    frame.store(destination, answer);
    Ok(())
}

/// The type of a value: its kind, in the language's spelling.
fn type_of_value(value: &Variant) -> Variant {
    Variant::String(TjsString::from(value.type_name()))
}

/// Whether a failed member read is a refusal rather than code that failed.
///
/// A property that declares no accessor for the operation refuses it without
/// running anything, which is a refusal; a getter that ran and failed is code
/// that failed, and that travels however the instruction reads it.
fn is_refusal(fault: &MemberFault) -> bool {
    match fault {
        MemberFault::Surface(_) => true,
        MemberFault::Raised(unwind) => matches!(unwind.fault(), Fault::Raised(Raise::AccessDenied)),
    }
}

/// The member surface of an object, read.
///
/// A class object's base classes answer a name its own store does not hold, so
/// the read goes through the machine, which is what runs their proxies. The
/// receiver is the one the value's own closure carries and, when it carries
/// none, the frame's: a member surface is always handed a receiver, and an
/// unbound value takes the one the instruction runs for. Both are read here,
/// from the one closure the read already holds.
///
/// `site` is the instruction's own member site, when the instruction names its
/// member by a constant; see [`Machine::member_get`].
#[inline(always)]
fn object_get(
    machine: &Machine,
    value: &Variant,
    form: Form,
    name: MemberName<'_>,
    flags: MemberFlags,
    frame: &Frame,
    site: Option<&MemberSite>,
) -> Result<Variant, MemberFault> {
    let closure = as_closure(value)?;
    let object = closure.object().ok_or_else(null_object)?;
    let objthis = closure.objthis().or_else(|| frame.receiver_ref());
    match (form, name.value()) {
        // the indirect form takes an integer subscript to the by-number entry
        (Form::Indirect, Some(Variant::Integer(index))) => object
            .prop_get_by_num(*index, flags, objthis.map(|handle| &**handle))
            .map_err(MemberFault::Surface),
        _ => {
            let text = name.text()?;
            Ok(machine
                .member_get(object.as_ref(), &text, flags, objthis, site)?
                .value)
        }
    }
}

/// One write through an object's member surface.
struct MemberWrite<'a> {
    /// The member's name.
    name: MemberName<'a>,
    /// The value being written.
    value: &'a Variant,
    /// The flags the write carries.
    flags: MemberFlags,
    /// The receiver the write is handed.
    receiver: Option<&'a Rc<dyn Dispatch>>,
    /// The instruction's member site, when it has one.
    site: Option<&'a MemberSite>,
}

/// The object a write reaches and the receiver it is handed.
type WriteTarget<'a> = (&'a dyn Dispatch, Option<&'a Rc<dyn Dispatch>>);

/// Resolves the object a write reaches and the receiver it is handed.
#[inline(always)]
fn write_target<'a>(value: &'a Variant, frame: &'a Frame) -> Result<WriteTarget<'a>, MemberFault> {
    let closure = as_closure(value)?;
    let object = closure.object().ok_or_else(null_object)?;
    let receiver = closure.objthis().or_else(|| frame.receiver_ref());
    Ok((object.as_ref(), receiver))
}

/// The member surface of an object, written.
///
/// The receiver is the one the value's own closure carries and, when it carries
/// none, the frame's, which is the receiver every member surface call is handed.
#[inline(always)]
fn object_set(
    machine: &Machine,
    object: &dyn Dispatch,
    form: Form,
    write: MemberWrite<'_>,
) -> Result<(), MemberFault> {
    let MemberWrite {
        name,
        value,
        flags,
        receiver,
        site,
    } = write;
    match (form, name.value()) {
        (Form::Indirect, Some(Variant::Integer(index))) => object
            .prop_set_by_num(*index, flags, value, receiver.map(|handle| &**handle))
            .map_err(MemberFault::Surface),
        _ => {
            let text = name.text()?;
            match site {
                Some(site) => {
                    machine.member_set(&SiteWrite { object, site }, &text, flags, value, receiver)
                }
                None => machine.member_set(object, &text, flags, value, receiver),
            }
        }
    }
}

/// A write target that carries an instruction's site through the one member
/// write path.
///
/// The machine owns base-class traversal and property dispatch. This view leaves
/// both in place and changes only the store call, which receives the site.
struct SiteWrite<'a> {
    object: &'a dyn Dispatch,
    site: &'a MemberSite,
}

impl Dispatch for SiteWrite<'_> {
    fn object_id(&self) -> Option<u64> {
        self.object.object_id()
    }

    fn prop_get(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.object.prop_get(name, flags, objthis)
    }

    fn prop_set(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.object.prop_set(name, flags, value, objthis)
    }

    fn prop_set_through(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Option<Closure>, ObjectError> {
        self.object
            .prop_set_through_with(Some(self.site), name, flags, value, objthis)
    }

    fn delete_member(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.object.delete_member(name, flags, objthis)
    }

    fn enum_members(
        &self,
        flags: MemberFlags,
        callback: &mut dyn FnMut(&TjsString, u32, &Variant) -> bool,
    ) -> Result<(), ObjectError> {
        self.object.enum_members(flags, callback)
    }

    fn is_instance_of(
        &self,
        class: &TjsString,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<bool, ObjectError> {
        self.object.is_instance_of(class, objthis)
    }

    fn class_names(&self) -> Vec<TjsString> {
        self.object.class_names()
    }

    fn add_class_name(&self, name: &TjsString) -> Result<(), ObjectError> {
        self.object.add_class_name(name)
    }

    fn is_valid(&self) -> bool {
        self.object.is_valid()
    }

    fn invalidate(&self) -> bool {
        self.object.invalidate()
    }

    fn context(&self) -> Option<&crate::vm::runtime::exec::ContextObject> {
        self.object.context()
    }
}

/// A text's member read.
///
/// A name that is a number is an index; the name `length` answers the number of
/// units; a name that starts with a digit is a decimal index; anything else is
/// not there.
fn string_get(text: &TjsString, name: MemberName<'_>) -> Result<Variant, Unwind> {
    if let Some(index) = index_of(name) {
        return string_index(text, index);
    }
    let name = diversion_name(name)?;
    if name.eq_str(LENGTH) {
        return Ok(Variant::Integer(length_of(text)?));
    }
    if starts_with_digit(&name) {
        return string_index(text, decimal_prefix(&name));
    }
    Err(member_not_found(&name))
}

/// A text's member write: every name is refused, and the two that name a
/// position or the count are refused *as an access* rather than as a missing
/// member.
#[cold]
#[inline(never)]
fn write_refused(name: MemberName<'_>) -> Unwind {
    if index_of(name).is_some() {
        return access_denied();
    }
    let name = match diversion_name(name) {
        Ok(name) => name,
        Err(fault) => return fault,
    };
    if name.eq_str(LENGTH) || starts_with_digit(&name) {
        return access_denied();
    }
    member_not_found(&name)
}

/// The raise a member surface answers when it refuses the operation the
/// instruction asked of it.
///
/// A refusal is not a miss: the member is there and the operation is not allowed,
/// which a script can tell apart from a name that is nowhere. A text and a byte
/// string cannot be written, so their surface refuses every write this way
/// rather than as a name they do not hold.
pub(super) fn access_denied() -> Unwind {
    Raise::AccessDenied.into()
}

/// One unit of a text.
///
/// An index exactly at the length answers the empty text, and anything outside
/// `0 …= length` is a range error.
fn string_index(text: &TjsString, index: i64) -> Result<Variant, Unwind> {
    let length = i64::try_from(text.len()).map_err(|_| Fault::Broken("a text is too long"))?;
    if index == length {
        return Ok(Variant::String(TjsString::new()));
    }
    if index < 0 || index > length {
        return Err(Raise::RangeError.into());
    }
    let position = usize::try_from(index).map_err(|_| Raise::RangeError)?;
    match text.as_utf16().get(position) {
        Some(unit) => Ok(Variant::String(TjsString::from(&[*unit][..]))),
        None => Err(Raise::RangeError.into()),
    }
}

/// A byte string's member read.
fn octet_get(octet: &Octet, name: MemberName<'_>) -> Result<Variant, Unwind> {
    if let Some(index) = index_of(name) {
        return octet_index(octet, index);
    }
    let name = diversion_name(name)?;
    if name.eq_str(LENGTH) {
        return Ok(Variant::Integer(length_of_usize(octet.len())?));
    }
    if starts_with_digit(&name) {
        return octet_index(octet, decimal_prefix(&name));
    }
    Err(member_not_found(&name))
}

/// One byte of a byte string.
///
/// An index at the length is a range error: a byte string has no rule that the
/// end is empty.
fn octet_index(octet: &Octet, index: i64) -> Result<Variant, Unwind> {
    let length =
        i64::try_from(octet.len()).map_err(|_| Fault::Broken("a byte string is too long"))?;
    if index < 0 || index >= length {
        return Err(Raise::RangeError.into());
    }
    let position = usize::try_from(index).map_err(|_| Raise::RangeError)?;
    match octet.as_slice().get(position) {
        Some(byte) => Ok(Variant::Integer(i64::from(*byte))),
        None => Err(Raise::RangeError.into()),
    }
}

/// The index a name spells, when the name is a number.
///
/// A real converts with a truncating cast; a text is not a number here even
/// when it reads as one, because the diversion tests the variant's kind.
fn index_of(name: MemberName<'_>) -> Option<i64> {
    match name.value()? {
        Variant::Integer(index) => Some(*index),
        // the engine casts a real with `(tjs_int)`; a value outside the range a
        // 64-bit integer holds saturates rather than stopping the process
        Variant::Real(real) => Some(*real as i64),
        _ => None,
    }
}

/// The name a diversion reads, or the "no such member" failure a value with no
/// text answers.
fn diversion_name(name: MemberName<'_>) -> Result<Cow<'_, TjsString>, Unwind> {
    name.text()
        // a name with no text names no member of a diversion's own surface
        .map_err(|_| member_not_found(&TjsString::from(NO_NAME)))
}

/// The name a member instruction reaches for.
///
/// The direct form names a constant-area slot and the indirect one a register,
/// and both outlive the instruction, so a name is read where the instruction
/// keeps it rather than copied. A name that is already a text is the one the
/// lookup reads; every other value is converted where a lookup needs text. An
/// instruction that names no member at all reaches for the empty name.
#[derive(Clone, Copy)]
enum MemberName<'a> {
    /// The value the instruction names the member with.
    Value(&'a Variant),
    /// No member is named: the empty name.
    Empty(&'a TjsString),
}

impl<'a> MemberName<'a> {
    /// The value the instruction names the member with, or none when it names
    /// no member at all.
    fn value(self) -> Option<&'a Variant> {
        match self {
            Self::Value(value) => Some(value),
            Self::Empty(_) => None,
        }
    }

    /// The text the name stands for: the text it is, or the conversion the
    /// value needs.
    fn text(self) -> Result<Cow<'a, TjsString>, Unwind> {
        match self {
            Self::Value(value) => text_of(value),
            Self::Empty(text) => Ok(Cow::Borrowed(text)),
        }
    }
}

/// The name a member instruction reaches for: a constant-area slot for the
/// direct form and a register for the indirect one.
fn name_of<'a>(
    machine: &'a Machine,
    code: &'a Code,
    frame: &'a Frame,
    name: &Name,
) -> MemberName<'a> {
    match name {
        Name::Constant(index) => MemberName::Value(code.value(*index)),
        Name::Register(slot) => MemberName::Value(frame.slot(*slot)),
        Name::None => MemberName::Empty(machine.empty_name()),
    }
}

/// The text a name value stands for, or the conversion failure a value with no
/// text raises.
///
/// A text is the name itself, so a lookup reads the constant the instruction
/// already holds; every other value is converted here and nowhere else, and an
/// octet is the one value with no text at all.
pub(super) fn text_of(value: &Variant) -> Result<Cow<'_, TjsString>, Unwind> {
    match value {
        Variant::String(text) => Ok(Cow::Borrowed(text)),
        value => converted(value),
    }
}

/// The text a value that is not one converts to, which is the only place a name
/// is built.
#[cold]
#[inline(never)]
fn converted(value: &Variant) -> Result<Cow<'_, TjsString>, Unwind> {
    value
        .to_string()
        .map(Cow::Owned)
        .map_err(|error| op::refused_conversion(error, value))
}

/// Whether the name begins with a decimal digit, which is the test for a
/// subscript.
fn starts_with_digit(name: &TjsString) -> bool {
    matches!(name.as_utf16().first(), Some(unit) if (u16::from(b'0')..=u16::from(b'9')).contains(unit))
}

/// The integer a name's leading digits read as.
///
/// The engine's `TJS_atoi` stops at the first unit that is not a digit; a run
/// too long for the range saturates, which then fails the index check rather
/// than wrapping to a position that exists.
fn decimal_prefix(name: &TjsString) -> i64 {
    let mut value: i64 = 0;
    for unit in name.as_utf16() {
        let digit = match u32::from(*unit).checked_sub(u32::from(b'0')) {
            Some(digit) if digit <= 9 => i64::from(digit),
            _ => break,
        };
        // a run that does not fit saturates, which then fails the index check
        // rather than wrapping to a position that exists
        value = match value
            .checked_mul(10)
            .and_then(|value| value.checked_add(digit))
        {
            Some(next) => next,
            None => return i64::MAX,
        };
    }
    value
}

/// A text's length as a value.
fn length_of(text: &TjsString) -> Result<i64, Fault> {
    i64::try_from(text.len()).map_err(|_| Fault::Broken("a text is too long"))
}

/// A length as a value.
fn length_of_usize(length: usize) -> Result<i64, Fault> {
    i64::try_from(length).map_err(|_| Fault::Broken("a byte string is too long"))
}

/// The object a value is reached through.
fn as_closure(value: &Variant) -> Result<&Closure, Unwind> {
    match value {
        Variant::Object(closure) => Ok(closure),
        _ => Err(not_an_object(value)),
    }
}

/// The failure a value that is not an object raises when a member is reached
/// through it.
#[cold]
#[inline(never)]
fn not_an_object(value: &Variant) -> Unwind {
    Unwind::raised(Raise::Convert {
        to: Target::Object.name(),
    })
    .with_value(value)
}

/// The failure that says the value names no object to reach into.
///
/// The engine reaches every member through the value's closure, and a null
/// closure refuses before it reads anything: the failure is the null access,
/// whatever member the instruction named.
#[cold]
#[inline(never)]
fn null_object() -> Unwind {
    Raise::NullAccess.into()
}

/// The raise a member surface failure becomes for the instruction.
///
/// A surface refusal keeps the member's name in the message; a raise out of the
/// code that reaches a base class is the code's own failure and travels as it
/// is, because the code that names a base class failed and the base is not
/// thereby absent.
#[cold]
#[inline(never)]
pub(super) fn surface_fault(fault: MemberFault, name: &TjsString, receiver: &Variant) -> Unwind {
    match fault {
        MemberFault::Raised(unwind) => unwind,
        MemberFault::Surface(error) => member_fault(error, name, receiver),
    }
}

/// The raise a failed member call becomes, keeping the name the engine's own
/// message carries and the class of the object the member was reached on.
#[cold]
#[inline(never)]
fn member_fault(error: ObjectError, name: &TjsString, receiver: &Variant) -> Unwind {
    match error {
        ObjectError::MemberNotFound | ObjectError::MemberMustExist => {
            Unwind::raised(Raise::MemberNotFound).with_text(name.clone())
        }
        // the null member name: the value is not a function and declares no
        // default method or property, which the language reports as its own type
        // failure rather than as a name it could not find
        ObjectError::InvalidType => Unwind::raised(Raise::NotCallable),
        other => {
            let text = match receiver_class(receiver) {
                Some(class) if name.is_empty() => {
                    TjsString::from(format!("a member (receiver class {class})"))
                }
                Some(class) => TjsString::from(format!("{name} (receiver class {class})")),
                None => name.clone(),
            };
            Unwind::from(other).with_text(text)
        }
    }
}

/// The most-derived class name the object a member was reached on carries.
#[cold]
#[inline(never)]
fn receiver_class(receiver: &Variant) -> Option<TjsString> {
    let closure = match receiver {
        Variant::Object(closure) => closure,
        _ => return None,
    };
    let object = closure.object()?;
    object
        .class_names()
        .into_iter()
        .find(|name| !name.is_empty())
}

/// The raise for a name that is not there.
pub(super) fn member_not_found(name: &TjsString) -> Unwind {
    Unwind::raised(Raise::MemberNotFound).with_text(name.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Tjs2Engine;
    use crate::vm::runtime::object::CustomObject;
    use crate::vm::runtime::test_support::vm_lock;
    use std::rc::Rc;

    /// Equality over every kind, which a variant does not carry.
    fn same(left: &Variant, right: &Variant) -> bool {
        super::op::discern_equals(left, right)
    }

    /// Whether the answer is the raise named.
    fn refused<T>(answer: Result<T, Unwind>, raise: Raise) -> bool {
        matches!(answer, Err(unwind) if unwind.fault() == Fault::Raised(raise))
    }

    fn text(value: &str) -> Variant {
        Variant::String(TjsString::from(value))
    }

    fn integer(value: i64) -> Variant {
        Variant::Integer(value)
    }

    /// The name a test reaches a member with.
    fn named(value: &Variant) -> MemberName<'_> {
        MemberName::Value(value)
    }

    /// A text's length is its number of units
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:57-63`).
    #[test]
    fn a_texts_length_is_its_units() {
        assert!(same(
            &string_get(&TjsString::from("abc"), named(&text("length"))).expect("a length"),
            &integer(3)
        ));
        assert!(same(
            &string_get(&TjsString::from(""), named(&text("length"))).expect("a length"),
            &integer(0)
        ));
    }

    /// A text's index answers one unit, the end is empty, and outside the range
    /// is a range error
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:64-84`).
    #[test]
    fn a_texts_index_answers_a_unit_and_the_end_is_empty() {
        let source = TjsString::from("abc");
        assert!(same(
            &string_get(&source, named(&integer(1))).expect("the second unit"),
            &text("b")
        ));
        assert!(same(
            &string_get(&source, named(&text("1"))).expect("a decimal name"),
            &text("b")
        ));
        assert!(same(
            &string_get(&source, named(&integer(3))).expect("the end"),
            &text("")
        ));
        assert!(refused(
            string_get(&source, named(&integer(4))),
            Raise::RangeError
        ));
        assert!(refused(
            string_get(&source, named(&integer(-1))),
            Raise::RangeError
        ));
    }

    /// A text has no member that is not its length or a unit
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:86-87`).
    #[test]
    fn a_text_answers_no_other_member() {
        assert!(refused(
            string_get(&TjsString::from("abc"), named(&text("nope"))),
            Raise::MemberNotFound
        ));
    }

    /// A text cannot be written, and the refusal is an access rather than a
    /// missing member (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:110-122`).
    #[test]
    fn a_text_write_is_a_refused_access() {
        assert_eq!(
            write_refused(named(&text("length"))).fault(),
            Fault::Raised(Raise::AccessDenied)
        );
        assert_eq!(
            write_refused(named(&text("1"))).fault(),
            Fault::Raised(Raise::AccessDenied)
        );
        assert_eq!(
            write_refused(named(&integer(1))).fault(),
            Fault::Raised(Raise::AccessDenied)
        );
        assert_eq!(
            write_refused(named(&text("nope"))).fault(),
            Fault::Raised(Raise::MemberNotFound)
        );
    }

    /// A byte string's length and index answer numbers, and its end is a range
    /// error (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:138-155`).
    #[test]
    fn a_byte_strings_index_answers_a_byte() {
        let source = Octet::from_slice(b"ABC");
        assert!(same(
            &octet_get(&source, named(&text("length"))).expect("a length"),
            &integer(3)
        ));
        assert!(same(
            &octet_get(&source, named(&integer(1))).expect("the second byte"),
            &integer(66)
        ));
        assert!(same(
            &octet_get(&source, named(&text("2"))).expect("a decimal name"),
            &integer(67)
        ));
        assert!(
            refused(octet_get(&source, named(&integer(3))), Raise::RangeError),
            "a byte string has no empty end"
        );
        assert!(refused(
            octet_get(&source, named(&integer(-1))),
            Raise::RangeError
        ));
    }

    /// A byte string cannot be written either
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:169-186`).
    #[test]
    fn a_byte_string_write_is_a_refused_access() {
        assert_eq!(
            write_refused(named(&text("length"))).fault(),
            Fault::Raised(Raise::AccessDenied)
        );
        assert_eq!(
            write_refused(named(&integer(0))).fault(),
            Fault::Raised(Raise::AccessDenied)
        );
    }

    /// The type of a value is the language's spelling, so the direct form of a
    /// text's `length` answers `Integer`
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1876-1882`).
    #[test]
    fn the_direct_type_of_a_texts_length_is_integer() {
        let length = string_get(&TjsString::from("abc"), named(&text("length"))).expect("a length");
        assert!(same(&type_of_value(&length), &text("Integer")));
    }

    /// The indirect form of a text's subscript answers the character, because
    /// the engine's type step indexes the register array by a byte address and
    /// never reaches the destination
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1927`, and the
    /// object model's recorded `string_subscript_typeof`).
    #[test]
    fn the_indirect_type_of_a_texts_subscript_is_the_character() {
        let character = string_get(&TjsString::from("abc"), named(&integer(1))).expect("a unit");
        assert!(same(&character, &text("b")));
        assert!(
            !same(&type_of_value(&character), &text("b")),
            "the type step would answer String, which is not the recorded answer"
        );
    }

    /// The byte string's indirect type does apply the type, which is the
    /// asymmetry the two branches carry
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1931-1937`).
    #[test]
    fn the_indirect_type_of_a_byte_strings_subscript_is_integer() {
        let byte = octet_get(&Octet::from_slice(b"ABC"), named(&integer(1))).expect("a byte");
        assert!(same(&type_of_value(&byte), &text("Integer")));
    }

    /// A leading digit is a decimal subscript, and the run stops at the first
    /// unit that is not one (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:66`,
    /// `TJS_atoi`).
    #[test]
    fn a_decimal_name_is_its_leading_digits() {
        assert_eq!(decimal_prefix(&TjsString::from("12abc")), 12);
        assert_eq!(decimal_prefix(&TjsString::from("0")), 0);
        assert!(starts_with_digit(&TjsString::from("9x")));
        assert!(!starts_with_digit(&TjsString::from("x9")));
        assert!(!starts_with_digit(&TjsString::from("")));
        assert_eq!(
            decimal_prefix(&TjsString::from("99999999999999999999")),
            i64::MAX
        );
    }

    /// The null member name reaches a value's default member, which an object
    /// that declares none answers as its own type failure rather than as a name
    /// it could not find — and a write cannot create it either, because there is
    /// no name to hold
    /// (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1285-1290`, `tTJSCustomObject::PropGet`
    /// and `:1363-1368`, `tTJSCustomObject::PropSet`).
    #[test]
    fn an_object_without_a_default_member_refuses_the_null_name() {
        let object: Rc<dyn Dispatch> = Rc::new(CustomObject::new(vec![TjsString::from("Object")]));
        let machine = Machine::new();
        let name = TjsString::new();
        assert!(matches!(
            machine.member_get(object.as_ref(), &name, MemberFlags::NONE, None, None),
            Err(MemberFault::Surface(ObjectError::InvalidType))
        ));
        // the ensuring flag asks for a member to create, and the null name is
        // no member: the write is the same refusal
        assert!(matches!(
            machine.member_set(
                object.as_ref(),
                &name,
                MemberFlags::ENSURE,
                &integer(7),
                None
            ),
            Err(MemberFault::Surface(ObjectError::InvalidType))
        ));
        // the refused write created nothing: the read still refuses
        assert!(matches!(
            machine.member_get(object.as_ref(), &name, MemberFlags::NONE, None, None),
            Err(MemberFault::Surface(ObjectError::InvalidType))
        ));
    }

    /// Runs a script on both executors and compares the Rust answer with the
    /// compiled engine's live answer.
    fn assert_script_answer(script: &str) {
        let engine = Tjs2Engine::new().expect("the compiled engine starts");
        let compiled = engine
            .exec_script_cpp(script, "compound_member")
            .map_err(|error| error.to_string());
        drop(engine);

        let engine = Tjs2Engine::new().expect("the Rust engine starts");
        let rust = engine
            .exec_script_rust(script, "compound_member")
            .map_err(|error| error.to_string());
        assert_eq!(rust, compiled, "the Rust executor's live answer");
    }

    /// A host-facing engine failure names the block and the instruction that
    /// raised it. A catch still receives the unprefixed message, including when
    /// it rethrows the exception object.
    ///
    /// `reference/krkr2/cpp/core/tjs2/tjsError.cpp:84-91` and
    /// `reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1304-1329`.
    #[test]
    fn host_faults_name_the_raising_line_without_prefixing_caught_messages() {
        let _lock = vm_lock();
        for script in [
            "var a = new Array();\na[0] = 1;\na.erase(9);",
            "function fail(raise) {\n    var a = new Array();\n    a[0] = 1;\n    if (raise) a.erase(9);\n}\nfail(false);\nfail(true);",
            "function fail() {\n    try {\n        var a = new Array();\n        a[0] = 1;\n        a.erase(9);\n    } catch (e) {\n        throw e;\n    }\n}\nfail();",
        ] {
            assert_script_answer(script);
        }
        for script in [
            "try {\n    var a = new Array();\n    a[0] = 1;\n    a.erase(9);\n} catch (e) {\n    return e.message;\n}",
            "try {\n    try {\n        var a = new Array();\n        a[0] = 1;\n        a.erase(9);\n    } catch (e) {\n        throw e;\n    }\n} catch (e) {\n    return e.message;\n}",
        ] {
            assert_script_answer(script);
        }
    }

    /// A dictionary and a plain object read an absent member as void, then the
    /// compound operation creates it with the answer. A class instance and an
    /// instance whose base class also lacks the name raise before creating it.
    ///
    /// `reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:970-1006` dispatches
    /// the member operation; `reference/krkr2/cpp/core/tjs2/tjsObject.cpp:224-244`
    /// reads, operates and writes through the object's surface, and
    /// `reference/krkr2/cpp/core/tjs2/tjsDictionary.cpp:732-777` supplies the
    /// dictionary's absent-as-void read and ensuring retry.
    #[test]
    fn compound_members_use_the_objects_absent_member_rule() {
        let _lock = vm_lock();
        for setup in [
            "var d = new Dictionary();",
            "var d = %[];",
            "class A { } var d = new A();",
            "class A { } class B extends A { } var d = new B();",
        ] {
            for (operation, tail) in [
                ("d.k += w(2);", "return d.k;"),
                ("d.k -= w(2);", "return d.k;"),
                ("var old = d.k++;", r#"return old + ":" + d.k;"#),
                ("var old = ++d.k;", r#"return old + ":" + d.k;"#),
            ] {
                let script = format!("function w(x) {{ return x; }} {setup} {operation} {tail}");
                assert_script_answer(&script);
            }
        }
    }

    /// An explicit read keeps the object's rule: dictionaries and plain objects
    /// answer void, while a class instance and its base-class chain raise.
    ///
    /// `reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:110-122` and
    /// `reference/krkr2/cpp/core/tjs2/tjsDictionary.cpp:732-743`.
    #[test]
    fn explicit_absent_member_reads_keep_the_objects_rule() {
        let _lock = vm_lock();
        for setup in ["var d = new Dictionary();", "var d = %[];"] {
            let script = format!("{setup} var value = d.k; return typeof value;");
            assert_script_answer(&script);
        }
        for setup in [
            "class A { } var d = new A();",
            "class A { } class B extends A { } var d = new B();",
        ] {
            let script = format!("{setup} return d.k;");
            assert_script_answer(&script);
        }
    }

    /// A present property runs its getter for the operation's left operand and
    /// its setter for the answer, including when a base class declares it.
    ///
    /// `reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1856-1927` and
    /// `reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:970-1006`.
    #[test]
    fn compound_members_run_present_property_accessors() {
        let _lock = vm_lock();
        for base in [
            "class A { property k { getter { global.gets++; return 4; } setter(v) { global.sets++; global.stored = v; } } } var a = new A();",
            "class A { property k { getter { global.gets++; return 4; } setter(v) { global.sets++; global.stored = v; } } } class B extends A { } var a = new B();",
        ] {
            let prefix = format!(
                "function w(x) {{ return x; }} global.gets = 0; global.sets = 0; global.stored = void; {base}"
            );
            let script = format!(
                r#"{prefix} a.k += w(2); return global.gets + ":" + global.sets + ":" + global.stored;"#
            );
            assert_script_answer(&script);
            let script = format!(
                r#"{prefix} var old = a.k++; return old + ":" + global.gets + ":" + global.sets + ":" + global.stored;"#
            );
            assert_script_answer(&script);
        }
    }

    /// A property whose getter answers void is still a present member: its
    /// getter runs once and the ensuring read neither invokes it again nor
    /// calls its setter before the operation.
    ///
    /// `reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1883-1927` and
    /// `reference/krkr2/cpp/core/tjs2/tjsDictionary.cpp:759-775`.
    #[test]
    fn a_void_property_getter_runs_once_for_a_compound_member() {
        let _lock = vm_lock();
        let script = r#"
function w(x) { return x; }
global.gets = 0; global.sets = 0; global.stored = void;
class A { property k { getter { global.gets++; return void; } setter(v) { global.sets++; global.stored = v; } } }
var a = new A(); a.k += w(2);
return global.gets + ":" + global.sets + ":" + global.stored;
"#;
        assert_script_answer(script);
    }

    /// A present name that holds a property object follows the engine's
    /// compound-operation rule through both the named and forced forms.
    ///
    /// `reference/krkr2/cpp/core/tjs2/tjsObject.cpp:224-244` and
    /// `reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1468-1535`.
    #[test]
    fn held_property_compounds_match_engine() {
        let _lock = vm_lock();
        let prefix = r#"
function w(x) { return x; }
global.gets = 0; global.sets = 0; global.stored = void;
class A { property k { getter { global.gets++; return 4; } setter(v) { global.sets++; global.stored = v; } } }
var a = new A();
var d = new Dictionary(); d.p = (&a.k);
var p = (&a.k);
"#;
        for (operation, tail) in [
            ("d.p += w(2);", ""),
            ("(*p) += w(2);", ""),
            ("var old = d.p++;", r#"old + ":" + "#),
            ("var old = (*p)++;", r#"old + ":" + "#),
        ] {
            let script = format!(
                r#"{prefix} {operation} return {tail}global.gets + ":" + global.sets + ":" + global.stored;"#
            );
            assert_script_answer(&script);
        }
    }

    /// A value that is not an object has no member surface of its own
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1416-1420`).
    #[test]
    fn a_value_that_is_not_an_object_cannot_be_reached_into() {
        assert!(refused(
            as_closure(&integer(3)).map(|closure| Variant::Object(closure.clone())),
            Raise::Convert { to: "Object" }
        ));
        let object: Rc<dyn Dispatch> = Rc::new(CustomObject::new(Vec::new()));
        let closure = Closure::new(object);
        assert!(as_closure(&Variant::Object(closure)).is_ok());
    }
}
