//! The exception machinery: the protected region, the throw, and the raise.
//!
//! A `try` in this language is **a jump**, not a handler stack and not a nested
//! run of the interpreter. `ENTRY` records the catch's target and the register
//! a failure is handed to; the body keeps running in the same loop. When the
//! body fails, the innermost entry still open in that frame receives the value
//! and the loop resumes at the catch's target. That is why the catch's
//! destination is an ordinary register: once the entry has handed the value
//! over, nothing about the catch's body is special.
//!
//! # The two failures
//!
//! | raised by | carries | what a catch sees |
//! |---|---|---|
//! | a script's `throw` | the value it threw | the value itself |
//! | the engine | a reason with no value | an exception object with a message and a trace |
//!
//! The distinction is kept by the failure *type*, not by a string: a script's
//! failure holds a [`Variant`] and a catch can reach into it, and the engine's
//! holds a [`Raise`] and a catch reads a message. One has a value, the other has
//! a reason, and a catch is allowed to tell them apart.
//!
//! # The silent kind
//!
//! A failure raised while flagging itself silent passes a catch by and is never
//! reported. It exists so that a cancellation is not turned into a script object
//! a catch could inspect, and it passes every entry until something outside the
//! code's own regions deals with it.
//!
//! # The trace
//!
//! One line per frame the failure passed, innermost first. A throw adds the
//! frame it was raised in at the throw instruction, and a call adds the caller's
//! frame at the call instruction as the failure crosses back into it, so the
//! list reads in unwind order. An engine failure adds no line for the frame that
//! raised it; only the frames it later crosses are named. The engine's message
//! carries the lines; a script's thrown value does not — it is the value, and
//! the trace travels beside it for whoever reports it.
//!
//! # Where the trace is kept
//!
//! The machine boundary answers the [`Unwind`] itself, so a caller that reports
//! an uncaught failure reads the same frames a handler inside the code reads.
//! The C interface between this crate and the vendored executor still carries a
//! message only, which is the known seam defect.

use crate::vm::runtime::message::{
    self, TJS_ACCESS_DENIED, TJS_BAD_PARAM_COUNT, TJS_DIVIDE_BY_ZERO, TJS_INTEGER_OUT_OF_RANGE,
    TJS_INVALID_FORMAT_STRING, TJS_INVALID_PARAM, TJS_INVALID_TYPE, TJS_MEMBER_NOT_FOUND,
    TJS_NOT_IMPLEMENTED, TJS_NULL_ACCESS, TJS_RANGE_ERROR, TJS_SPECIFY_ARRAY,
    TJS_UNKNOWN_BIT_STRING_CHARACTER, TJS_UNKNOWN_HEX_STRING_CHARACTER,
    TJS_UNKNOWN_PACK_UNPACK_TEMPLATE, TJS_VARIANT_CONVERT_ERROR,
    TJS_VARIANT_CONVERT_ERROR_TO_OBJECT,
};
use crate::vm::runtime::natives::exception::Exception;
use crate::vm::runtime::object::{MemberFlags, ObjectError};
use crate::vm::runtime::string::TjsString;
use crate::vm::runtime::variant::Variant;

use super::frame::{Argv, Frame};
use super::instruction::Slot;
use super::source::{FrameSource, PlacedFrame};
use super::{ContextObject, Fault, Machine, Raise};
use crate::vm::codegen::context::ContextType;

/// One line of a trace: the frame a failure passed and the place in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameTrace {
    /// The name of the frame's context, when it has one.
    pub name: String,
    /// The code position the failure was at inside it.
    pub position: usize,
    /// The script the frame's code belongs to, when its block has one.
    ///
    /// The source travels with the frame, so a frame of a function another
    /// script declared is placed in that script instead of the caller's.
    source: Option<FrameSource>,
    /// The context kind, when the frame came from a context.
    kind: Option<ContextType>,
}

impl FrameTrace {
    /// The line as a message carries it.
    pub fn line(&self) -> String {
        let (block, line) = match self.placement() {
            Some(placed) => (placed.name().to_string(), Some(placed.line)),
            None => (String::new(), None),
        };
        let kind = self.kind.map(trace_kind_name);
        match (line, kind) {
            (Some(line), Some(kind)) => {
                let member = match self.kind {
                    Some(ContextType::TopLevel) => "global",
                    _ => self.name.as_str(),
                };
                if member.is_empty() {
                    format!("{block}({line})[({kind})]")
                } else {
                    format!("{block}({line})[({kind}) {member}]")
                }
            }
            _ => {
                if self.name.is_empty() {
                    format!("at code position {}", self.position)
                } else {
                    format!("{} at code position {}", self.name, self.position)
                }
            }
        }
    }

    /// The script and line this frame names, when its code can be placed in the
    /// text it came from.
    pub(crate) fn placement(&self) -> Option<PlacedFrame> {
        self.source.as_ref()?.place(self.position)
    }
}

/// The payload a failure names beside its reason.
///
/// The reason is static, so the data its text names lives here: it is made only
/// when the failure is raised, and it is owned only for as long as the failure
/// takes to reach a handler or the machine boundary.
#[derive(Clone, Debug, Default)]
enum Detail {
    /// Nothing: the reason's text names no argument.
    #[default]
    None,
    /// The name an instruction named, the readable form of the operand a
    /// conversion was asked of, or the front end's own text.
    Text(TjsString),
    /// The value a script threw.
    Thrown(Box<Variant>),
}

/// What a failure carries beside its reason: the payload a message names, and
/// the frames it passed on the way out.
///
/// An instruction answers the loop with a reason and the loop answers a catch
/// with the same reason, so neither part is read on the way between them: both
/// are read only where the failure is reported. They therefore travel together
/// behind one pointer, made at the first part a failure carries, so a failure an
/// instruction hands back is its reason and one word.
#[derive(Clone, Debug, Default)]
struct Carried {
    /// What the failure names beside its reason.
    detail: Detail,
    /// The frames it passed, innermost first.
    trace: Vec<FrameTrace>,
    /// The frame where the failure began.
    origin: Option<FrameTrace>,
}

/// A failure on its way out of the code, and the frames it has passed.
///
/// This is what the run loop and the machine boundary answer with, so that a
/// failure can carry a value and a trace across the frames of the code it
/// unwinds. The reason it names is static; everything the reason's message or a
/// catch needs travels beside it in `Carried`, so nothing is built until the
/// failure happens.
#[derive(Clone, Debug)]
pub struct Unwind {
    /// What failed.
    failure: Fault,
    /// What the failure carries, or nothing.
    ///
    /// A failure that carries nothing holds no allocation: the box is made by
    /// the first payload or the first frame, so a failure an instruction hands
    /// the loop is the reason alone.
    carried: Option<Box<Carried>>,
}

impl Unwind {
    /// A failure that has not passed a frame yet.
    pub fn new(failure: Fault) -> Self {
        Self {
            failure,
            carried: None,
        }
    }

    /// A raise that has not passed a frame yet.
    pub fn raised(raise: Raise) -> Self {
        Self::new(Fault::Raised(raise))
    }

    /// A failure that passes every protected region it meets.
    ///
    /// The silent kind exists so that a cancellation is not turned into a value
    /// a catch could inspect.
    pub fn silent() -> Self {
        Self::new(Fault::Silent)
    }

    /// A failure a script threw.
    ///
    /// A throw is a failure a handler can reach into, so the value travels as
    /// itself rather than as a message.
    pub fn thrown(value: Variant) -> Self {
        let mut unwind = Self::new(Fault::Thrown);
        *unwind.detail_mut() = Detail::Thrown(Box::new(value));
        unwind
    }

    /// The failure with the text its raise names: a member's name, the readable
    /// form of the operand a conversion was asked of, or the front end's own
    /// message.
    #[must_use]
    pub fn with_text(mut self, text: TjsString) -> Self {
        *self.detail_mut() = Detail::Text(text);
        self
    }

    /// The failure itself.
    ///
    /// The answer is a copy: a fault can carry the engine's own message as
    /// owned text.
    pub fn fault(&self) -> Fault {
        self.failure.clone()
    }

    /// The frames the failure has passed.
    pub fn trace(&self) -> &[FrameTrace] {
        match &self.carried {
            Some(carried) => &carried.trace,
            None => &[],
        }
    }

    /// What the failure names beside its reason, when it names anything.
    fn detail(&self) -> Option<&Detail> {
        self.carried.as_deref().map(|carried| &carried.detail)
    }

    /// The text the failure names, when it names one: the member an instruction
    /// named, the readable form of the operand a conversion was asked of, or the
    /// front end's own message.
    pub fn text(&self) -> Option<&TjsString> {
        match self.detail() {
            Some(Detail::Text(text)) => Some(text),
            _ => None,
        }
    }

    /// The value a script threw, when the failure is a throw.
    pub fn thrown_value(&self) -> Option<&Variant> {
        match self.detail() {
            Some(Detail::Thrown(value)) => Some(value),
            _ => None,
        }
    }

    /// The frame where the failure began, when an instruction placed it.
    pub(crate) fn origin(&self) -> Option<&FrameTrace> {
        self.carried
            .as_deref()
            .and_then(|carried| carried.origin.as_ref())
    }

    /// Records the first instruction that raised an engine failure.
    pub(super) fn raise_at(&mut self, context: Option<&ContextObject>, ip: usize) {
        if matches!(self.failure, Fault::Raised(_)) && self.origin().is_none() {
            self.carried_mut().origin = Some(line_of(context, ip));
        }
    }

    /// Records the site of a new script exception at a throw instruction.
    pub(super) fn thrown_at(&mut self, context: Option<&ContextObject>, ip: usize) {
        if matches!(self.failure, Fault::Thrown) {
            self.carried_mut().origin = Some(line_of(context, ip));
        }
    }

    /// Adds the frame the failure has just left.
    ///
    /// `context` and `ip` are the caller's: a call boundary records the call
    /// instruction, not the callee's throw.
    pub fn add_frame(&mut self, context: Option<&ContextObject>, ip: usize) {
        self.push(line_of(context, ip));
    }

    /// Adds a frame the failure passed.
    fn push(&mut self, frame: FrameTrace) {
        self.carried_mut().trace.push(frame);
    }

    /// What the failure names beside its reason, to be replaced.
    fn detail_mut(&mut self) -> &mut Detail {
        &mut self.carried_mut().detail
    }

    /// What the failure carries, made by the first part it carries.
    fn carried_mut(&mut self) -> &mut Carried {
        self.carried.get_or_insert_default()
    }

    /// Whether the failure must pass a protected region by.
    pub(super) fn is_silent(&self) -> bool {
        matches!(self.failure, Fault::Silent)
    }
}

impl std::fmt::Display for Unwind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.failure.fmt(formatter)
    }
}

impl std::error::Error for Unwind {}

impl From<Fault> for Unwind {
    fn from(failure: Fault) -> Self {
        Self::new(failure)
    }
}

impl From<Raise> for Unwind {
    fn from(raise: Raise) -> Self {
        Self::raised(raise)
    }
}

impl From<ObjectError> for Unwind {
    fn from(error: ObjectError) -> Self {
        match error {
            // The engine's own entry reported this, and its message is the one
            // the engine's own VM raises: the script reads that text rather
            // than a summary of the refusal.
            ObjectError::Engine(text) => Self::raised(Raise::ScriptError).with_text(text),
            other => Self::new(Fault::from(other)),
        }
    }
}

/// The raise of a conversion the value refuses, naming the kind it was asked
/// for.
///
/// The message quotes the value in its readable form, so the operand that could
/// not convert is the one the script reads.
pub fn conversion_refused(to: &'static str, value: &Variant) -> Unwind {
    Unwind::raised(Raise::Convert { to }).with_text(value.readable())
}

/// The failure a throw instruction raises.
pub fn raise(frame: &Frame, context: Option<&ContextObject>, value: Slot, at: usize) -> Unwind {
    let mut unwind = Unwind::thrown(frame.slot(value).clone());
    unwind.push(line_of(context, at));
    unwind
}

/// Hands a failure to the catch's register.
///
/// A script's thrown value goes there as itself. The engine's own failure becomes
/// an exception object carrying the message and the trace, because that is what a
/// handler reads. A failure that is neither — a defective code stream, say —
/// leaves the register empty, which is what the engine's own catch-all does.
pub(super) fn deliver(
    unwind: &Unwind,
    frame: &mut Frame,
    register: Slot,
    machine: &Machine,
) -> Result<(), Unwind> {
    let value = match unwind.thrown_value() {
        Some(value) => value.clone(),
        None => match unwind.fault() {
            Fault::Raised(_) => exception_object(machine, &message_of(unwind), unwind.trace())?,
            _ => Variant::Void,
        },
    };
    frame.store(register, value);
    Ok(())
}

/// The exception object a handler reads.
///
/// The class comes from the global name `Exception`; the object is made with
/// the message as its first constructor argument and then given the trace when
/// the failure carried one.
fn exception_object(
    machine: &Machine,
    message_text: &str,
    trace: &[FrameTrace],
) -> Result<Variant, Unwind> {
    let message_string = TjsString::from(message_text);
    if let Some(value) =
        crate::vm::runtime::natives::exception::take_pending_thrown(&message_string)
    {
        return Ok(value);
    }
    let Some(global) = machine.global.as_ref() else {
        let lines: Vec<String> = trace.iter().map(FrameTrace::line).collect();
        let exception = Exception::raised(
            Variant::String(TjsString::from(message_text)),
            Variant::String(TjsString::from(lines.join(" <-- "))),
        );
        return exception.object().map_err(Unwind::from);
    };
    let class_name = TjsString::from("Exception");
    let class = match global.prop_get(&class_name, MemberFlags::NONE, Some(global.as_ref())) {
        Ok(value) => value,
        Err(_) => return Err(exception_not_found()),
    };
    let Variant::Object(closure) = &class else {
        return Err(conversion_refused("Object", &class));
    };
    let Some(object) = closure.object() else {
        return Err(Raise::NullAccess.into());
    };
    let argument = Variant::String(message_string);
    let instance = if let Some(context) = object.context() {
        if context.kind() != ContextType::Class {
            return Err(exception_not_found());
        }
        context.construct_from(machine, Argv::values(std::slice::from_ref(&argument)))?
    } else {
        let empty = machine.empty_name();
        match object.create_new(
            empty,
            Some(std::slice::from_ref(&argument)),
            closure.objthis().map(|receiver| &**receiver),
        ) {
            Ok(value) => value,
            Err(ObjectError::Engine(text)) => {
                return Err(Unwind::raised(Raise::ScriptError).with_text(text));
            }
            Err(_) => return Err(exception_not_found()),
        }
    };
    if !trace.is_empty() {
        let lines: Vec<String> = trace.iter().map(FrameTrace::line).collect();
        let Variant::Object(closure) = &instance else {
            return Ok(instance);
        };
        let Some(object) = closure.object() else {
            return Ok(instance);
        };
        let trace_name = TjsString::from("trace");
        let trace_value = Variant::String(TjsString::from(lines.join(" <-- ")));
        object
            .prop_set(
                &trace_name,
                MemberFlags::ENSURE,
                &trace_value,
                Some(object.as_ref()),
            )
            .map_err(Unwind::from)?;
    }
    Ok(instance)
}

/// The raise a handler gets when the global `Exception` cannot be made.
fn exception_not_found() -> Unwind {
    Unwind::raised(Raise::ScriptError)
        .with_text(TjsString::from(required("TJSExceptionNotFound", &[])))
}

/// The message a raise reads as.
///
/// The text is read from [`message`] now, not fixed when the raising code was
/// written, so an assignment made before the raise changes what a handler
/// prints. The value or the name the text carries is the one the failure was
/// raised with.
pub fn message_of(unwind: &Unwind) -> String {
    let Fault::Raised(raise) = unwind.failure else {
        return unwind.failure.to_string();
    };
    match raise {
        Raise::Convert { to } => {
            // a conversion raise is built with the operand it was asked of, in
            // the readable form its message quotes, so no condition a script can
            // reach decides which operand is named
            let readable = match unwind.text() {
                Some(value) => value.to_string(),
                None => panic!("a conversion raise carries the operand it was asked of"),
            };
            if to == "Object" {
                required(TJS_VARIANT_CONVERT_ERROR_TO_OBJECT, &[readable.as_str()])
            } else {
                required(TJS_VARIANT_CONVERT_ERROR, &[readable.as_str(), to])
            }
        }
        Raise::DivideByZero => required(TJS_DIVIDE_BY_ZERO, &[]),
        Raise::IntegerOutOfRange => required(TJS_INTEGER_OUT_OF_RANGE, &[]),
        Raise::NullAccess => required(TJS_NULL_ACCESS, &[]),
        Raise::InvalidObject => required("TJSInvalidObject", &[]),
        Raise::UnknownPackTemplate => required(TJS_UNKNOWN_PACK_UNPACK_TEMPLATE, &[]),
        Raise::UnknownBitString => required(TJS_UNKNOWN_BIT_STRING_CHARACTER, &[]),
        Raise::UnknownHexString => required(TJS_UNKNOWN_HEX_STRING_CHARACTER, &[]),
        Raise::MemberNotFound => {
            let name = match unwind.text() {
                Some(name) => name.to_string(),
                None => panic!("a member raise carries the name it was raised on"),
            };
            required(TJS_MEMBER_NOT_FOUND, &[name.as_str()])
        }
        Raise::AccessDenied => required(TJS_ACCESS_DENIED, &[]),
        Raise::RangeError => required(TJS_RANGE_ERROR, &[]),
        Raise::NotCallable => required(TJS_INVALID_TYPE, &[]),
        Raise::ParameterCount => required(TJS_BAD_PARAM_COUNT, &[]),
        Raise::InvalidParameter => required(TJS_INVALID_PARAM, &[]),
        Raise::FormatString => required(TJS_INVALID_FORMAT_STRING, &[]),
        Raise::NotAnArray => required(TJS_SPECIFY_ARRAY, &[]),
        // A front end failure carries its own text rather than an id: the
        // message already names what the parse failed on, and there is no
        // registered text to read instead. The one text that is a registered
        // entry is the declaration failure, whose message names TJSNotImplemented.
        Raise::ScriptError => {
            let text = match unwind.text() {
                Some(text) => text.to_string(),
                None => panic!("a compile raise carries the front end's own text"),
            };
            match message::default_text(TJS_NOT_IMPLEMENTED) {
                Some(default) if text == default => required(TJS_NOT_IMPLEMENTED, &[]),
                _ => text,
            }
        }
    }
}

/// The text a failure reports when it crosses a native callback.
///
/// A thrown value is a script exception and reads as its payload's message; a
/// raise keeps the registered text of the reason it was raised with.
pub fn boundary_message(unwind: &Unwind) -> String {
    if matches!(unwind.fault(), Fault::Thrown) {
        crate::vm::runtime::engine::thrown_message(unwind)
    } else {
        message_of(unwind)
    }
}

/// The text of a registered id, with this raise's arguments substituted.
///
/// The id is one of this module's message-table constants, so a miss is a
/// defect in the pairing rather than a condition a script can reach.
fn required(id: &str, arguments: &[&str]) -> String {
    match message::format(id, arguments) {
        Some(text) => text,
        None => panic!("the message id {id} is not registered"),
    }
}

/// The context kind name the engine's trace uses.
fn trace_kind_name(kind: ContextType) -> &'static str {
    match kind {
        ContextType::TopLevel => "top level script",
        ContextType::Function => "function",
        ContextType::ExprFunction => "function expression",
        ContextType::Property => "property",
        ContextType::PropertySetter => "property setter",
        ContextType::PropertyGetter => "property getter",
        ContextType::Class => "class",
        ContextType::SuperClassGetter => "super class getter proxy",
    }
}

/// The trace line for the frame at `ip`.
fn line_of(context: Option<&ContextObject>, ip: usize) -> FrameTrace {
    let name = match context {
        Some(context) => context.name().to_string(),
        None => String::new(),
    };
    FrameTrace {
        name,
        position: ip,
        source: context.and_then(ContextObject::frame_source),
        kind: context.map(ContextObject::kind),
    }
}

#[cfg(test)]
mod tests {
    use super::super::frame::Code;
    use super::*;
    use crate::vm::codegen::opcode::vm;
    use std::rc::Rc;

    use crate::vm::runtime::object::{CustomObject, Dispatch, MemberFlags};
    use crate::vm::runtime::octet::Octet;
    use crate::vm::runtime::variant::{Closure, Target};

    fn text(value: &str) -> TjsString {
        TjsString::from(value)
    }

    /// The raise a refused conversion of `value` makes.
    fn conversion(value: Variant, target: Target) -> Unwind {
        Unwind::raised(Raise::Convert { to: target.name() }).with_text(value.readable())
    }

    fn same(left: &Variant, right: &Variant) -> bool {
        super::super::op::discern_equals(left, right)
    }

    fn register(number: i32) -> i32 {
        crate::vm::codegen::opcode::vm_reg_addr(number)
    }

    fn code_of(words: Vec<i32>, data: Vec<Variant>) -> Code {
        Code {
            code: words,
            data,
            variable_reserve_count: 2,
            max_frame_count: 6,
            ..Code::default()
        }
        .decoded()
        .expect("the stream decodes")
    }

    /// A thrown value reaches the catch's register as itself, and the catch's
    /// body runs from the entry's distance
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1336-1395`).
    #[test]
    fn a_throw_hands_the_caught_value_to_the_catch() {
        let thrown: Rc<dyn Dispatch> = Rc::new(CustomObject::new([text("Thrown")]));
        let code = code_of(
            vec![
                vm::ENTRY,
                crate::vm::codegen::opcode::vm_code_addr(12),
                register(1),
                vm::CONST,
                register(2),
                register(0),
                vm::THROW,
                register(2),
                vm::SRV,
                register(2),
                vm::RET,
                vm::NOP,
                vm::CONST,
                register(3),
                register(1),
                vm::SRV,
                register(3),
                vm::RET,
            ],
            vec![
                Variant::Object(Closure::new(thrown.clone())),
                Variant::Integer(7),
            ],
        );
        let mut machine = super::super::Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        assert!(
            same(&answer, &Variant::Integer(7)),
            "the catch's body answered, so the throw was caught"
        );
    }

    /// A failure of the engine becomes an exception object whose message a
    /// handler reads (`reference/krkr2/cpp/core/tjs2/tjsError.cpp:26-54`,
    /// `TJSGetExceptionObject`).
    #[test]
    fn a_raise_becomes_an_exception_with_a_message() {
        let code = code_of(
            vec![
                vm::ENTRY,
                crate::vm::codegen::opcode::vm_code_addr(15),
                register(1),
                vm::CONST,
                register(2),
                register(0),
                vm::CONST,
                register(3),
                register(1),
                vm::IDIV,
                register(2),
                register(3),
                vm::SRV,
                register(2),
                vm::RET,
                vm::CONST,
                register(4),
                register(2),
                vm::GPI,
                register(5),
                register(1),
                register(4),
                vm::SRV,
                register(5),
                vm::RET,
            ],
            vec![
                Variant::Integer(7),
                Variant::Integer(0),
                Variant::String(text("message")),
            ],
        );
        let mut machine = super::super::Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        let Variant::String(message) = answer else {
            panic!("the catch did not read a message");
        };
        assert!(
            message.to_string().contains("ivision by zero"),
            "the handler reads the reason: {message}"
        );
    }

    /// Leaving a protected region keeps the result and continues after the
    /// handler, which the ordinary shape jumps past
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.cpp:3521-3553`: the
    /// `EXTRY` and the `JMP` that skips the handler).
    #[test]
    fn an_exit_leaves_the_protected_region() {
        let code = code_of(
            vec![
                vm::ENTRY,
                crate::vm::codegen::opcode::vm_code_addr(17),
                register(1),
                vm::CONST,
                register(2),
                register(0),
                vm::SRV,
                register(2),
                vm::EXTRY,
                vm::JMP,
                crate::vm::codegen::opcode::vm_code_addr(13),
                vm::CONST,
                register(2),
                register(1),
                vm::SRV,
                register(2),
                vm::RET,
                vm::CONST,
                register(2),
                register(2),
                vm::SRV,
                register(2),
                vm::RET,
            ],
            vec![
                Variant::Integer(1),
                Variant::Integer(2),
                Variant::Integer(3),
            ],
        );
        let mut machine = super::super::Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        assert!(
            same(&answer, &Variant::Integer(1)),
            "the exit answered the value stored before it"
        );
    }

    /// The silent kind passes the catch by
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1359-1360`).
    #[test]
    fn a_silent_failure_passes_the_catch() {
        let mut unwind = Unwind::silent();
        unwind.push(line_of(None, 5));
        assert!(unwind.is_silent());
        assert_eq!(unwind.trace().len(), 1);
        assert!(matches!(unwind.fault(), Fault::Silent));
    }

    /// The trace is innermost first, one line per entry the failure crossed
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1306-1308`).
    #[test]
    fn the_trace_is_in_unwind_order() {
        let mut unwind = Unwind::new(Fault::Raised(Raise::RangeError));
        unwind.push(FrameTrace {
            name: String::from("inner"),
            position: 3,
            source: None,
            kind: None,
        });
        unwind.push(FrameTrace {
            name: String::from("outer"),
            position: 9,
            source: None,
            kind: None,
        });
        let names: Vec<&str> = unwind
            .trace()
            .iter()
            .map(|line| line.name.as_str())
            .collect();
        assert_eq!(names, vec!["inner", "outer"]);
        assert!(unwind.trace()[0].line().contains("inner"));
    }

    /// A failure that no protected region catches leaves the machine as its own
    /// fault, with the value still in it
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1266-1270`).
    #[test]
    fn an_uncaught_throw_leaves_as_its_value() {
        let code = code_of(
            vec![vm::CONST, register(1), 0, vm::THROW, register(1), vm::RET],
            vec![Variant::String(text("uncaught"))],
        );
        let mut machine = super::super::Machine::new();
        match machine.run(&code, None, &[]) {
            Err(unwind) => {
                assert_eq!(unwind.fault(), Fault::Thrown);
                let value = unwind.thrown_value().expect("the thrown value");
                assert!(same(value, &Variant::String(text("uncaught"))));
            }
            Ok(answer) => panic!("expected the thrown value, got {answer:?}"),
        }
    }

    /// The exception object carries the class name a handler asks about, the
    /// trace as a text and the class's finalizer
    /// (`reference/krkr2/cpp/core/tjs2/tjsError.cpp:47-51`,
    /// `reference/krkr2/cpp/core/tjs2/tjsException.cpp:26`).
    #[test]
    fn the_exception_object_carries_its_trace() {
        let trace = [
            FrameTrace {
                name: String::from("inner"),
                position: 1,
                source: None,
                kind: None,
            },
            FrameTrace {
                name: String::from("outer"),
                position: 2,
                source: None,
                kind: None,
            },
        ];
        let value = exception_object(&Machine::new(), "boom", &trace).expect("the object builds");
        let Variant::Object(closure) = value else {
            panic!("the exception is not an object");
        };
        let object = closure.object().cloned().expect("an object");
        // reference/cpp/core/tjs2/tjsNative.cpp:318-325 - a native construction
        // adds the class name, so the text "Exception" names the instance; the
        // class *object* does not, because the operator compares texts
        assert_eq!(object.is_instance_of(&text("Exception"), None), Ok(true));
        let message = object
            .prop_get(&text("message"), MemberFlags::NONE, None)
            .expect("the message");
        assert!(same(&message, &Variant::String(text("boom"))));
        let trace = object
            .prop_get(&text("trace"), MemberFlags::NONE, None)
            .expect("the trace");
        let Variant::String(trace) = trace else {
            panic!("the trace is not a text");
        };
        let trace = trace.to_string();
        assert_eq!(trace.split(" <-- ").count(), 2, "trace: {trace}");
        let finalize = object
            .prop_get(&text("finalize"), MemberFlags::NONE, None)
            .expect("the finalizer");
        assert!(matches!(finalize, Variant::Object(_)));
    }

    /// The message a handler reads is the engine's own text.
    ///
    /// reference/cpp/core/tjs2/tjsError.h:250-253 (the conversion message),
    /// :294 (the range), :295-296 (the access), :307 (the format),
    /// reference/cpp/core/tjs2/tjsError.h:267-268 (the parameter messages),
    /// :276 (the array), :308 (the division).
    #[test]
    fn the_message_table_is_the_engines() {
        let null = Variant::Object(Closure::null());
        let octet = Variant::from(Octet::from_slice(&[1]));
        for (unwind, message) in [
            (
                conversion(null, Target::Real),
                "Cannot convert the variable type ((object)(object 0x0:0x0) to real)",
            ),
            (
                conversion(octet, Target::Text),
                "Cannot convert the variable type ((octet)<% 01 %> to string)",
            ),
            (
                conversion(Variant::Integer(1), Target::Octet),
                "Cannot convert the variable type ((int)1 to octet)",
            ),
            (
                Raise::AccessDenied.into(),
                "Invalid operation for Read-only or Write-only property",
            ),
            (Raise::RangeError.into(), "The value is out of the range"),
            (Raise::FormatString.into(), "Invalid format string"),
            (Raise::ParameterCount.into(), "Invalid argument count"),
            (Raise::InvalidParameter.into(), "Invalid argument"),
            (Raise::NotAnArray.into(), "Specify an Array object"),
            (Raise::DivideByZero.into(), "Division by zero"),
        ] {
            assert_eq!(message_of(&unwind), message);
        }
    }

    /// A rethrow crossing back to the compiled engine keeps the value's
    /// message (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:823-844`,
    /// `reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1365-1367`).
    #[test]
    fn a_rethrown_exception_keeps_its_message_at_the_native_boundary() {
        let _vm_lock = crate::vm::runtime::test_support::vm_lock();
        let engine = crate::Tjs2Engine::new().expect("create engine");
        engine
            .exec_script(
                "function rethrowNative() { \
                 try { var unused = null.k; } catch (e) { throw e; } \
                 } \
                 function rethrowNamed() { \
                 try { throw new Exception('payload-text'); } \
                 catch (e) { throw e; } \
                 }",
                "rethrow",
            )
            .expect("install the functions");
        let native = engine
            .eval_retained("rethrowNative()", "call")
            .err()
            .expect("the native raise reaches the caller");
        assert!(
            native.to_string().contains("Accessing to nullptr object"),
            "the rethrown native raise lost its message: {native}"
        );
        let named = engine
            .eval_retained("rethrowNamed()", "call")
            .err()
            .expect("the named exception reaches the caller");
        assert!(
            named.to_string().contains("payload-text"),
            "the rethrown exception lost its message: {named}"
        );
    }
}
