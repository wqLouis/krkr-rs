//! The interpreter: the frame a call runs in, and the instructions it runs.
//!
//! The front end compiles script text into code streams; this module executes
//! one. A call takes a block from the page stack, lays the frame out in it, and
//! the run loop reads one decoded instruction at a time.
//!
//! # What this part executes
//!
//! Every one of the 128 opcodes. The stream a context runs is encoded once, when
//! the block is built ([`instruction`]): a tag byte, then the operands the tag
//! names — a slot of the frame's block, a constant-area index, a jump distance in
//! decoded bytes, a range of the argument table — so the loop does no arithmetic
//! per operand and no operand is proved in range per instruction. A word that is
//! not an opcode, an operand that is outside the frame's window or a jump outside
//! the stream refuses the block there, before any instruction of it runs.
//!
//! # The operand reads
//!
//! The loop reads the operands of the instruction it stands on — a slot, a
//! constant index, a jump distance, an operator byte — and every one of them is
//! a value the decoder wrote and checked before the stream ran: an instruction
//! is the length its tag names, and every position the loop reaches is either
//! an instruction start or the end of the stream. The readers below make those
//! reads without the bounds check a slice index makes, and `operand` carries
//! that proof in its safety note; the debug build keeps the check, so a stream
//! that disagrees with its own tags still fails where the check is cheap. The
//! tag byte itself is read through the slice, because the position after the
//! last instruction has run off the end of the stream and that read is what
//! reports it.
//!
//! # The member seam
//!
//! A member read, write, delete, type or compound operation stops at the member
//! part ([`member`]), a call at the call part ([`call`]), a protected region at
//! the exception part ([`throw`]) and a context instruction at the context part
//! ([`context`]): each takes the operands the stream already resolved and
//! answers the failure of its own rule. A compound operation reads, applies and
//! writes through the same object surface a plain access uses, and the closure
//! form asks the object's `operation` entry instead.
//!
//! # The compile instructions
//!
//! A compile instruction holds script text and not a value: the text is compiled
//! into a block of its own and run in this machine, so the text sees the frame's
//! receiver and the machine's global object. The block it makes belongs to the
//! instruction, which is why the text's own declared functions do not outlive the
//! statement that evaluated it.

#![allow(unsafe_code)]

use std::cell::{Ref, RefCell};
use std::rc::Rc;

use crate::vm::codegen::context::ContextType;
use crate::vm::runtime::cache::MemberSite;
use crate::vm::runtime::number::Number;
use crate::vm::runtime::object::{Dispatch, MemberFlags, ObjectError, property_context};
use crate::vm::runtime::string::TjsString;
use crate::vm::runtime::variant::Variant;

pub mod build;
pub mod bytecode;
pub mod call;
pub mod context;
#[cfg(feature = "op-count")]
pub mod counters;
pub mod decode;
pub mod frame;
pub mod instruction;
pub mod member;
pub mod op;
pub(crate) mod source;
pub mod super_class;
pub mod throw;

pub use context::ContextObject;
pub use decode::{Operator, PropertyForm};
pub use frame::{Argv, BlockStack, Code, Frame, ObjThisContext};
pub use instruction::{Form, Name, Protected, Slot, Stream, tag};
pub use super_class::{MemberFault, SuperClass};

use self::frame::Registers;

/// The reason a raise names.
///
/// A reason is static: the text it reads is an entry of the message table, and
/// the value or the name that text carries travels beside the reason, in the
/// [`Unwind`] the raise becomes. That is what keeps the executor's error type
/// free of owned data, so a suspended operation that cannot raise costs nothing
/// and a raise that happens pays for its data once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Raise {
    /// A value has no conversion of the kind the operation asked for.
    Convert {
        /// The kind the conversion asked for, in the target word.
        to: &'static str,
    },
    /// A divisor of zero.
    DivideByZero,
    /// An integer result does not fit a 64-bit integer.
    IntegerOutOfRange,
    /// A member the instruction named is not there.
    ///
    /// The name travels in the [`Unwind`], because the engine's own message
    /// carries it.
    MemberNotFound,
    /// A member is reached on a null object.
    ///
    /// The engine reads a null closure before it reads anything else, so this is
    /// the failure of every operation on one, whatever member it named.
    NullAccess,
    /// A member is reached on an object that has been invalidated.
    InvalidObject,
    /// A pack or unpack template names no kind it reads.
    UnknownPackTemplate,
    /// A bit run of a template holds a character that is not a bit.
    UnknownBitString,
    /// A hex run of a template holds a character that is not a hex digit.
    UnknownHexString,
    /// A member the instruction named cannot be written: a text's or a byte
    /// string's surface is read-only, and a write to it is an access denial
    /// rather than a missing member.
    AccessDenied,
    /// A subscript is outside the value it indexes.
    RangeError,
    /// A value is not a function of the kind the instruction reached for: a call
    /// it cannot serve, or a default member it does not declare. The engine
    /// answers this as the language's own failure rather than as a refusal of
    /// the object surface, so a script sees it.
    NotCallable,
    /// A member's call gives a number of parameters it does not accept.
    ParameterCount,
    /// A member's call gives a parameter the rule cannot use.
    InvalidParameter,
    /// A member's format string is not one it can read.
    FormatString,
    /// A call expands a value that is not an array.
    NotAnArray,
    /// The text a compile instruction holds does not compile.
    ///
    /// The message is the front end's own, so it travels in the [`Unwind`]: a
    /// handler that reads it reads what the parse failed on rather than a
    /// summary of it.
    ScriptError,
}

/// The reason an instruction did not answer.
///
/// Every branch is a distinct outcome, because a caller has to tell them apart:
/// the code raised, the code stream is defective, or a register or a value is
/// outside what the instruction can use. A fault names its cause; the reason is
/// static and the one text a fault can carry is a shared string, so a fault is
/// its reason and one pointer.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Fault {
    /// The code raised: a conversion, a divisor, or an integer that did not fit.
    Raised(Raise),
    /// The code stream does not hold an opcode at this position.
    InvalidOpcode(i32),
    /// The code stream ends in the middle of an instruction.
    Truncated,
    /// The code stream does something the encoding does not allow.
    Broken(&'static str),
    /// A register address is not a multiple of the size of a variant.
    MisalignedRegister(i32),
    /// A code address is not a multiple of the size of a word.
    MisalignedCode(i32),
    /// A register address is outside the frame's window.
    RegisterOutOfWindow {
        /// The address the instruction named.
        address: i32,
    },
    /// The object surface refused a call the instruction needed.
    Object(ObjectError),
    /// A script threw a value.
    ///
    /// It is its own kind and not a reason, because a catch can reach into the
    /// value and a handler has to be able to tell a script's failure from the
    /// engine's. The value itself travels in the [`Unwind`].
    Thrown,
    /// The failure is silent: it passes every protected region by.
    ///
    /// A cancellation is not a value a handler may inspect, so it is not turned
    /// into one.
    Silent,
}

impl std::fmt::Display for Fault {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Raised(_) => formatter.write_str("the code raised"),
            Self::InvalidOpcode(word) => write!(formatter, "the word {word} is not an opcode"),
            Self::Truncated => formatter.write_str("the code stream ends inside an instruction"),
            Self::Broken(why) => write!(formatter, "the code stream is defective: {why}"),
            Self::MisalignedRegister(address) => write!(
                formatter,
                "the register address {address} is not a variant boundary"
            ),
            Self::MisalignedCode(address) => {
                write!(
                    formatter,
                    "the code address {address} is not a word boundary"
                )
            }
            Self::RegisterOutOfWindow { address } => {
                write!(
                    formatter,
                    "the register address {address} is outside the frame"
                )
            }
            Self::Object(error) => write!(formatter, "the object surface failed: {error}"),
            Self::Thrown => formatter.write_str("the script threw a value"),
            Self::Silent => formatter.write_str("the code cancelled silently"),
        }
    }
}

impl std::error::Error for Fault {}

impl From<ObjectError> for Fault {
    fn from(error: ObjectError) -> Self {
        match error {
            ObjectError::InvalidObject => Self::Raised(Raise::InvalidObject),
            other => Self::Object(other),
        }
    }
}

// A script that does not compile is the language's own failure and a script can
// catch it; the two failures after it are defects of the front end, and no
// script can see them.
impl From<build::CompileError> for throw::Unwind {
    fn from(error: build::CompileError) -> Self {
        match error {
            build::CompileError::Syntax { message } => {
                Self::raised(Raise::ScriptError).with_text(message)
            }
            build::CompileError::Image(_) | build::CompileError::Build(_) => {
                Fault::Broken("the compiled script does not describe a block").into()
            }
        }
    }
}

/// The interpreter: the pages a call's block comes from, and the global object
/// its scope falls back to.
#[derive(Default)]
pub struct Machine {
    /// The pages blocks are taken from.
    ///
    /// The pool is behind a cell because running a call does not change what the
    /// machine is: it takes a page and gives it back. An instruction that runs a
    /// block of its own — a compiled text — therefore enters the same machine
    /// while the call that reads the instruction is still borrowing it.
    blocks: RefCell<BlockStack>,
    /// The empty text a call that names no member passes.
    empty_name: TjsString,
    /// The lists the arguments of a call are built in.
    ///
    /// The lists are behind a cell for the reason the pages are: a call takes
    /// one and gives it back, and a call instruction runs a callee while it is
    /// itself borrowing the machine.
    arguments: RefCell<call::ArgumentStack>,
    /// The object a frame's scope falls back to, when there is one.
    global: Option<Rc<dyn Dispatch>>,
}

impl std::fmt::Debug for Machine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Machine")
            .field("blocks", &self.blocks)
            .field("global", &self.global.is_some())
            .finish()
    }
}

/// Formats a surface error from an integer-indexed indirect member access.
#[cold]
#[inline(never)]
fn index_surface_fault(error: ObjectError, number: i64) -> throw::Unwind {
    let text = TjsString::from(&Number::Integer(number));
    member::surface_fault(MemberFault::Surface(error), &text)
}

/// Delivers an instruction's failure to the innermost open protected region,
/// returning the catch target pc or propagating the unwind out of the frame.
#[cold]
#[inline(never)]
fn deliver_unwind(
    machine: &Machine,
    code: &Code,
    frame: &mut Frame,
    context: Option<&ContextObject>,
    protected: &mut Vec<Protected>,
    at: usize,
    mut unwind: throw::Unwind,
) -> Result<usize, throw::Unwind> {
    if let Some(position) = code.stream.word_at(at) {
        unwind.raise_at(context, position);
    }
    loop {
        if unwind.is_silent() {
            return Err(unwind);
        }
        let Some(entry) = protected.pop() else {
            return Err(unwind);
        };
        match throw::deliver(&unwind, frame, entry.register, machine) {
            Ok(()) => {
                crate::vm::runtime::engine::emit_log(
                    crate::LOG_DEBUG as i32,
                    &throw::boundary_message(&unwind),
                );
                return Ok(entry.target);
            }
            Err(next) => unwind = next,
        }
    }
}

/// Copies `src` into `dst`, updating scalar payloads in place without calling
/// drop glue when `dst` already holds the same scalar kind.
#[inline(always)]
fn copy_into(dst: &mut Variant, src: &Variant) {
    match src {
        Variant::Integer(value) => dst.store_integer(*value),
        Variant::Real(value) => dst.store_real(*value),
        Variant::Void => dst.replace(Variant::Void),
        _ => dst.replace(src.clone()),
    }
}

/// Reads a constant-area value whose index was proved in bounds at decode time.
#[inline(always)]
fn code_value(constants: &[Variant], index: u32) -> &Variant {
    debug_assert!(
        (index as usize) < constants.len(),
        "a decoded constant index lies inside the constant area"
    );
    // SAFETY: `Stream::decode` validated every constant index against
    // `code.data.len()` before producing the stream, and `code.data` is
    // immutable while the frame runs.
    unsafe { constants.get_unchecked(index as usize) }
}

/// Evaluates a packed comparison mode (`kind: 0=Lt, 1=Gt, 2=Eq`, `bit 2 = invert`)
/// and returns the resulting condition flag.
#[inline(always)]
fn eval_cmp(mode: u8, left: &Variant, right: &Variant) -> Result<bool, throw::Unwind> {
    let raw = match mode & 3 {
        0 => match (left, right) {
            (Variant::Integer(l), Variant::Integer(r)) => *l < *r,
            (Variant::Real(l), Variant::Real(r)) => *l < *r,
            _ => op::less(left, right)?,
        },
        1 => match (left, right) {
            (Variant::Integer(l), Variant::Integer(r)) => *l > *r,
            (Variant::Real(l), Variant::Real(r)) => *l > *r,
            _ => op::greater(left, right)?,
        },
        _ => left.equals(right),
    };
    Ok(if mode & 4 != 0 { !raw } else { raw })
}

/// The object an operand reads when the instruction asks about validity.
///
/// Both instructions read the value as an object first, so a null closure
/// raises the null access before either answers; a value with no object form
/// keeps the answer the instruction gives it.
fn object_of(value: &Variant) -> Result<Option<&Rc<dyn Dispatch>>, throw::Unwind> {
    match value {
        Variant::Object(closure) => match closure.object() {
            Some(object) => Ok(Some(object)),
            None => Err(Raise::NullAccess.into()),
        },
        _ => Ok(None),
    }
}

/// The slot an instruction's operand names.
///
/// The operand is two bytes at a fixed offset of the instruction, and the
/// decoder wrote the block index there: a stream whose operand is not a slot
/// the frame holds never becomes one, so the read is the decoder's own value.
#[inline]
fn slot(bytes: &[u8], at: usize) -> Slot {
    Slot::of(index(bytes, at))
}

/// The operand bytes an instruction spends at `at`.
///
/// The operand is a value the decoder wrote into the instruction and checked,
/// so a bounds check per read repeats a proof that was already made; this is the
/// one place the read is made without it.
#[inline]
fn operand<const N: usize>(bytes: &[u8], at: usize) -> [u8; N] {
    debug_assert!(
        at + N <= bytes.len(),
        "a decoded operand lies inside the stream"
    );
    // SAFETY: the decoder checked both facts this read depends on before the
    // stream ran. `Stream::write` refuses a stream whose instruction is not the
    // length its tag names, so a tag's instruction is exactly the bytes that tag
    // reserves and its operands lie inside it. And `Stream::decode` refuses a
    // jump or an entry target that is not an instruction start, so a position
    // the loop reached holds an instruction. The only position that is not a
    // start is the one after the last instruction — the end of the stream — and
    // the tag read refuses that before an operand is read. The debug build
    // re-checks the bound above.
    unsafe { bytes.as_ptr().add(at).cast::<[u8; N]>().read_unaligned() }
}

/// The two-byte index an instruction's operand names.
#[inline]
fn index(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(operand(bytes, at))
}

/// The four-byte word an instruction's operand names.
#[inline]
fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(operand(bytes, at))
}

/// The jump distance an instruction's operand names, in decoded bytes from the
/// end of the instruction.
#[inline]
fn distance(bytes: &[u8], at: usize) -> isize {
    isize::from(i16::from_le_bytes(operand(bytes, at)))
}

/// The wide jump distance an instruction's operand names.
#[inline]
fn far_distance(bytes: &[u8], at: usize) -> isize {
    i32::from_le_bytes(operand(bytes, at)) as isize
}

/// The byte of an operand that names an operator, or a flag the encoding keeps
/// in one byte.
#[inline]
fn operand_byte(bytes: &[u8], at: usize) -> u8 {
    operand::<1>(bytes, at)[0]
}

/// The stream position a jump from `end` by `distance` lands on.
///
/// The decoder proved the position is one the stream holds, so the sum is never
/// negative and the conversion cannot lose a bit.
#[inline]
fn landed(end: usize, distance: isize) -> usize {
    (end as isize + distance) as usize
}

/// The operator a decoded operand byte names.
#[inline]
fn operator_of(code: u8) -> Result<Operator, throw::Unwind> {
    Operator::from_code(code).ok_or_else(|| Fault::Broken("an operator is not one").into())
}

/// The value one operand of a fused compare reads.
///
/// The fused compare writes a constant into a register and compares that
/// register, so the operand that names it is the constant itself: the compare
/// does not read back out of the window the constant was just written to.
#[inline(always)]
fn compared(registers: Registers, operand: Slot, dst: Slot, constant: &Variant) -> &Variant {
    if operand == dst {
        constant
    } else {
        registers.slot(operand)
    }
}

/// The member's name, in the four bytes every member instruction spends on it.
#[inline]
fn form_name(bytes: &[u8], at: usize, form: Form) -> Name {
    match form {
        Form::Direct => Name::Constant(word(bytes, at)),
        Form::Indirect => Name::Register(slot(bytes, at)),
    }
}

/// The member's name, for the two instructions whose form may name none.
#[inline]
fn member_name(bytes: &[u8], at: usize, form: PropertyForm) -> Name {
    match form {
        PropertyForm::Direct => Name::Constant(word(bytes, at)),
        PropertyForm::Indirect => Name::Register(slot(bytes, at)),
        PropertyForm::Plain | PropertyForm::Closure => Name::None,
    }
}

/// The member site a read or write instruction records its lookups at, when the
/// instruction names its member the one way a site can keep.
///
/// Only the direct form consults a site: its member is the instruction's own
/// constant, so every read of the instruction asks for the one name. The
/// indirect form's name is the value a register happens to hold, and a site
/// remembers one answer about one name.
#[inline]
fn member_site<'a>(code: &'a Code, bytes: &[u8], at: usize, form: Form) -> Option<&'a MemberSite> {
    match form {
        Form::Direct => Some(code.stream.site(index(bytes, at))),
        Form::Indirect => None,
    }
}

impl Machine {
    /// A machine with no global object.
    pub fn new() -> Self {
        Self::default()
    }

    /// A machine whose frames fall back to `global`.
    pub fn with_global(global: Rc<dyn Dispatch>) -> Self {
        Self {
            blocks: RefCell::new(BlockStack::new()),
            empty_name: TjsString::new(),
            arguments: RefCell::new(call::ArgumentStack::new()),
            global: Some(global),
        }
    }

    /// The pages the machine has handed out and taken back.
    pub fn blocks(&self) -> Ref<'_, BlockStack> {
        self.blocks.borrow()
    }

    /// The empty text a call that names no member passes.
    fn empty_name(&self) -> &TjsString {
        &self.empty_name
    }

    /// A list for one call's arguments.
    fn take_argument_list(&self) -> Vec<Variant> {
        self.arguments.borrow_mut().take()
    }

    /// Takes a call's argument list back, to be handed to the next call.
    fn give_argument_list(&self, list: Vec<Variant>) {
        self.arguments.borrow_mut().give(list);
    }

    /// Runs one call of `code` with `receiver` as its `this` and `argv` as the
    /// arguments the caller passed, and answers the result the code stored.
    ///
    /// The block is taken from the page stack before the call and given back
    /// after it, so a call in a loop allocates once.
    pub fn run(
        &mut self,
        code: &Code,
        receiver: Option<Rc<dyn Dispatch>>,
        argv: &[Variant],
    ) -> Result<Variant, throw::Unwind> {
        self.run_frame(code, None, receiver, Argv::values(argv), 0)
    }

    /// Runs one call of a context object's own code.
    ///
    /// This is the entry a context object is invoked through: the object's code
    /// runs with `receiver` as its `this`, and the object itself is the context
    /// the member registration publishes. A top-level context that is handed no
    /// receiver runs with the machine's global object, which is the scope a
    /// script's own body runs in.
    pub fn run_context(
        &mut self,
        context: &ContextObject,
        receiver: Option<Rc<dyn Dispatch>>,
        argv: &[Variant],
    ) -> Result<Variant, throw::Unwind> {
        self.call_context(context, receiver, Argv::values(argv))
    }

    /// Runs one call of a context object's code from `place` in its decoded
    /// stream.
    ///
    /// A context whose body has several pieces of code — the proxy that
    /// evaluates a class's base classes has one piece per base class — is
    /// entered where the piece starts rather than at the block's own start.
    /// The receiver and the arguments are the call's, exactly as they are for
    /// [`Self::run_context_traced`].
    pub(crate) fn run_context_at(
        &self,
        context: &ContextObject,
        place: usize,
        receiver: Option<Rc<dyn Dispatch>>,
        argv: Argv<'_>,
    ) -> Result<Variant, throw::Unwind> {
        self.run_frame(context.code(), Some(context), receiver, argv, place)
    }

    /// Runs one call of a context object's own code, keeping the trace.
    ///
    /// The caller that reports an uncaught failure needs the frames it passed,
    /// and every entry answers them: a failure crosses the boundary as the
    /// [`throw::Unwind`] it already is.
    pub fn run_context_traced(
        &mut self,
        context: &ContextObject,
        receiver: Option<Rc<dyn Dispatch>>,
        argv: &[Variant],
    ) -> Result<Variant, throw::Unwind> {
        self.run_frame(
            context.code(),
            Some(context),
            receiver,
            Argv::values(argv),
            0,
        )
    }

    /// Runs one call of a context object's code from inside this machine,
    /// keeping the trace.
    ///
    /// A call instruction runs the code of the value it calls while it is itself
    /// borrowing the machine, so the entry it reaches borrows the machine: the
    /// page pool is behind a cell and nothing else about it changes.
    pub(crate) fn call_context_traced(
        &self,
        context: &ContextObject,
        receiver: Option<Rc<dyn Dispatch>>,
        argv: Argv<'_>,
    ) -> Result<Variant, throw::Unwind> {
        self.run_frame(context.code(), Some(context), receiver, argv, 0)
    }

    /// Runs one call of a context object's code from inside this machine.
    ///
    /// A call instruction uses [`Self::call_context_traced`], and the two are
    /// the same entry: a failure keeps the frames it crossed either way.
    fn call_context(
        &self,
        context: &ContextObject,
        receiver: Option<Rc<dyn Dispatch>>,
        argv: Argv<'_>,
    ) -> Result<Variant, throw::Unwind> {
        self.call_context_traced(context, receiver, argv)
    }

    /// Runs one call of `code` in a frame of its own, starting at `place`.
    ///
    /// `context` is the context object the call is the code of, when it is one:
    /// it is what a member registration publishes and what a trace names. The
    /// pool is behind a cell, so an instruction that runs a block of its own — a
    /// compiled text — enters here without taking the machine for change.
    fn run_frame(
        &self,
        code: &Code,
        context: Option<&ContextObject>,
        receiver: Option<Rc<dyn Dispatch>>,
        argv: Argv<'_>,
        place: usize,
    ) -> Result<Variant, throw::Unwind> {
        self.run_frame_borrowed(code, context, receiver.as_ref(), argv, place)
    }

    /// Runs one call of `code` in a frame of its own from a borrowed receiver,
    /// avoiding handle-count updates when the pooled block already holds it.
    #[inline]
    pub(super) fn run_frame_borrowed(
        &self,
        code: &Code,
        context: Option<&ContextObject>,
        receiver: Option<&Rc<dyn Dispatch>>,
        argv: Argv<'_>,
        place: usize,
    ) -> Result<Variant, throw::Unwind> {
        // the scope a context's own code runs in: the receiver the call hands it,
        // and the global object when a top-level context is handed none
        let top_level = context.is_some_and(|context| context.kind() == ContextType::TopLevel);
        let receiver = match receiver {
            None if top_level => self.global.as_ref(),
            receiver => receiver,
        };
        let block = self.blocks.borrow_mut().allocate(code.block_len()?);
        let mut frame = Frame::new_borrowed(block, code, receiver, self.global.as_ref(), argv)?;
        let _machine = call::enter_active_machine(self);
        let answer = self.execute(code, &mut frame, argv, context, place);
        self.blocks.borrow_mut().release(frame.into_block());
        answer
    }

    /// Runs the code stream to its return.
    ///
    /// The stream is the decoder's byte encoding, so one step of the loop reads
    /// the tag at the position and advances past the instruction it names. A
    /// protected region is an entry the loop records, not a nested run: the body
    /// keeps running, and a failure that unwinds out of it is delivered to the
    /// innermost entry still open in this frame, which resumes the loop at the
    /// entry's target. A call is the one nested run, and its failure reaches this
    /// loop like any other.
    pub(super) fn execute(
        &self,
        code: &Code,
        frame: &mut Frame,
        argv: Argv<'_>,
        context: Option<&ContextObject>,
        start: usize,
    ) -> Result<Variant, throw::Unwind> {
        let bytes = code.stream.raw_bytes();
        // A block with no code has nothing to truncate: it answers the empty
        // value, as an evaluation of empty text does.
        if bytes.is_empty() {
            return Ok(Variant::Void);
        }
        let constants = code.data.as_slice();
        let registers = frame.registers();
        let mut pc = start;
        let mut flag = false;
        let mut result = Variant::Void;
        let mut protected = Vec::new();
        macro_rules! raise {
            ($at:expr, $unwind:expr) => {{
                pc = deliver_unwind(self, code, frame, context, &mut protected, $at, $unwind)?;
                continue;
            }};
        }
        macro_rules! try_op {
            ($at:expr, $expr:expr) => {
                match $expr {
                    Ok(value) => value,
                    Err(unwind) => raise!($at, unwind),
                }
            };
        }
        loop {
            // the instruction's own offset, kept outside the body so a fault
            // can name the instruction that raised
            let at = pc;
            debug_assert!(
                at < bytes.len(),
                "a stream position lies inside the sentinel-terminated stream"
            );
            // SAFETY: `Stream::write` appends `tag::END_STREAM` after the last
            // encoded instruction and validates every jump target against
            // instruction starts, so `at` always indexes inside `bytes`.
            let tag_byte = unsafe { *bytes.get_unchecked(at) };
            // the operands start after the tag
            let base = at + 1;
            #[cfg(feature = "op-count")]
            counters::bump(tag_byte);
            match tag_byte {
                // the instructions with nothing to do
                tag::NOP => pc = at + tag::SIZE_NOP,
                tag::DEBUGGER => pc = at + tag::SIZE_DEBUGGER,
                // the constant area
                tag::CONST => {
                    let dst = slot(bytes, base);
                    let value = word(bytes, base + 2);
                    pc = at + tag::SIZE_CONST;
                    if dst != Slot::DISCARD {
                        copy_into(registers.slot_mut(dst), code_value(constants, value));
                    }
                }
                tag::COPY => {
                    let dst = slot(bytes, base);
                    let source = slot(bytes, base + 2);
                    pc = at + tag::SIZE_COPY;
                    if dst != Slot::DISCARD && dst != source {
                        copy_into(registers.slot_mut(dst), registers.slot(source));
                    }
                }
                tag::CLEAR => {
                    let dst = slot(bytes, base);
                    pc = at + tag::SIZE_CLEAR;
                    registers.store(dst, Variant::Void);
                }
                tag::CLEAR_RUN => {
                    let start = slot(bytes, base);
                    let count = word(bytes, base + 2);
                    pc = at + tag::SIZE_CLEAR_RUN;
                    try_op!(
                        at,
                        frame.clear_run(start, count).map_err(throw::Unwind::from)
                    );
                }
                // the condition flag
                tag::TRUTH => {
                    let source = slot(bytes, base);
                    pc = at + tag::SIZE_TRUTH;
                    flag = try_op!(at, op::truth(registers.slot(source)));
                }
                tag::FALSITY => {
                    let source = slot(bytes, base);
                    pc = at + tag::SIZE_FALSITY;
                    flag = !try_op!(at, op::truth(registers.slot(source)));
                }
                tag::EQUAL => {
                    let left = slot(bytes, base);
                    let right = slot(bytes, base + 2);
                    pc = at + tag::SIZE_EQUAL;
                    flag = registers.slot(left).equals(registers.slot(right));
                }
                tag::DISCRETEQUAL => {
                    let left = slot(bytes, base);
                    let right = slot(bytes, base + 2);
                    pc = at + tag::SIZE_DISCRETEQUAL;
                    flag = op::discern_equals(registers.slot(left), registers.slot(right));
                }
                tag::LESS => {
                    let left = slot(bytes, base);
                    let right = slot(bytes, base + 2);
                    pc = at + tag::SIZE_LESS;
                    flag = try_op!(at, op::less(registers.slot(left), registers.slot(right)));
                }
                tag::GREATER => {
                    let left = slot(bytes, base);
                    let right = slot(bytes, base + 2);
                    pc = at + tag::SIZE_GREATER;
                    flag = try_op!(at, op::greater(registers.slot(left), registers.slot(right)));
                }
                tag::STORE_FLAG => {
                    let dst = slot(bytes, base);
                    pc = at + tag::SIZE_STORE_FLAG;
                    if dst != Slot::DISCARD {
                        registers.slot_mut(dst).store_integer(i64::from(flag));
                    }
                }
                tag::STORE_NOT_FLAG => {
                    let dst = slot(bytes, base);
                    pc = at + tag::SIZE_STORE_NOT_FLAG;
                    if dst != Slot::DISCARD {
                        registers.slot_mut(dst).store_integer(i64::from(!flag));
                    }
                }
                tag::NOT_FLAG => {
                    pc = at + tag::SIZE_NOT_FLAG;
                    flag = !flag;
                }
                // the single-operand operators
                tag::LOGICAL_NOT => {
                    let target = slot(bytes, base);
                    pc = at + tag::SIZE_LOGICAL_NOT;
                    let answer = try_op!(at, op::logical_not(registers.slot(target)));
                    registers.store(target, answer);
                }
                tag::COMPLEMENT => {
                    let target = slot(bytes, base);
                    pc = at + tag::SIZE_COMPLEMENT;
                    let answer = try_op!(at, op::complement(registers.slot(target)));
                    registers.store(target, answer);
                }
                tag::NEGATE => {
                    let target = slot(bytes, base);
                    pc = at + tag::SIZE_NEGATE;
                    let answer = try_op!(at, op::negate(registers.slot(target)));
                    registers.store(target, answer);
                }
                tag::TO_NUMBER => {
                    let target = slot(bytes, base);
                    pc = at + tag::SIZE_TO_NUMBER;
                    let answer = try_op!(at, op::to_number(registers.slot(target)));
                    registers.store(target, answer);
                }
                tag::CHARACTER_CODE => {
                    let target = slot(bytes, base);
                    pc = at + tag::SIZE_CHARACTER_CODE;
                    let answer = try_op!(at, op::character_code(registers.slot(target)));
                    registers.store(target, answer);
                }
                tag::CHARACTER => {
                    let target = slot(bytes, base);
                    pc = at + tag::SIZE_CHARACTER;
                    let answer = try_op!(at, op::character_from(registers.slot(target)));
                    registers.store(target, answer);
                }
                tag::TO_INTEGER => {
                    let target = slot(bytes, base);
                    pc = at + tag::SIZE_TO_INTEGER;
                    let value = registers.slot(target);
                    let integer = try_op!(at, value.to_integer().map_err(op::refused_conversion));
                    if target != Slot::DISCARD {
                        registers.slot_mut(target).store_integer(integer);
                    }
                }
                tag::TO_REAL => {
                    let target = slot(bytes, base);
                    pc = at + tag::SIZE_TO_REAL;
                    let value = registers.slot(target);
                    let real = try_op!(at, value.to_real().map_err(op::refused_conversion));
                    if target != Slot::DISCARD {
                        registers.slot_mut(target).store_real(real);
                    }
                }
                tag::TO_STRING => {
                    let target = slot(bytes, base);
                    pc = at + tag::SIZE_TO_STRING;
                    let value = registers.slot(target);
                    let text = try_op!(at, value.to_string().map_err(op::refused_conversion));
                    registers.store(target, Variant::String(text));
                }
                tag::TO_OCTET => {
                    let target = slot(bytes, base);
                    pc = at + tag::SIZE_TO_OCTET;
                    let value = registers.slot(target);
                    let octet = try_op!(at, value.to_octet().map_err(op::refused_conversion));
                    registers.store(target, Variant::Octet(octet));
                }
                tag::TYPE_OF => {
                    let target = slot(bytes, base);
                    pc = at + tag::SIZE_TYPE_OF;
                    let name = TjsString::from(registers.slot(target).type_name());
                    registers.store(target, Variant::String(name));
                }
                tag::INSTANCE_OF => {
                    let target = slot(bytes, base);
                    let class = slot(bytes, base + 2);
                    pc = at + tag::SIZE_INSTANCE_OF;
                    let class = try_op!(at, op::class_name(registers.slot(class)));
                    let belongs = try_op!(
                        at,
                        instance_of(registers.slot(target), &class).map_err(throw::Unwind::from)
                    );
                    if target != Slot::DISCARD {
                        registers.slot_mut(target).store_integer(i64::from(belongs));
                    }
                }
                tag::INVALIDATE => {
                    let target = slot(bytes, base);
                    pc = at + tag::SIZE_INVALIDATE;
                    let value = registers.slot(target).clone();
                    let object = try_op!(at, object_of(&value));
                    let invalidated = match object {
                        Some(object) => try_op!(at, call::invalidate_object(self, object)),
                        None => false,
                    };
                    if target != Slot::DISCARD {
                        registers
                            .slot_mut(target)
                            .store_integer(i64::from(invalidated));
                    }
                }
                tag::IS_VALID => {
                    let target = slot(bytes, base);
                    pc = at + tag::SIZE_IS_VALID;
                    let object = try_op!(at, object_of(registers.slot(target)));
                    let valid = match object {
                        Some(object) => object.is_valid(),
                        None => true,
                    };
                    if target != Slot::DISCARD {
                        registers.slot_mut(target).store_integer(i64::from(valid));
                    }
                }
                // the jumps: a distance is resolved against the end of the
                // jump instruction
                tag::JMP => {
                    let dist = distance(bytes, base);
                    pc = landed(at + tag::SIZE_JMP, dist);
                }
                tag::JMP_WIDE => {
                    let dist = far_distance(bytes, base);
                    pc = landed(at + tag::SIZE_JMP_WIDE, dist);
                }
                tag::JF => {
                    let dist = distance(bytes, base);
                    pc = at + tag::SIZE_JF;
                    if flag {
                        pc = landed(pc, dist);
                    }
                }
                tag::JF_WIDE => {
                    let dist = far_distance(bytes, base);
                    pc = at + tag::SIZE_JF_WIDE;
                    if flag {
                        pc = landed(pc, dist);
                    }
                }
                tag::JNF => {
                    let dist = distance(bytes, base);
                    pc = at + tag::SIZE_JNF;
                    if !flag {
                        pc = landed(pc, dist);
                    }
                }
                tag::JNF_WIDE => {
                    let dist = far_distance(bytes, base);
                    pc = at + tag::SIZE_JNF_WIDE;
                    if !flag {
                        pc = landed(pc, dist);
                    }
                }
                // the result and the return
                tag::RESULT => {
                    let source = slot(bytes, base);
                    pc = at + tag::SIZE_RESULT;
                    copy_into(&mut result, registers.slot(source));
                }
                tag::RETURN => return Ok(result),
                tag::EXIT_PROTECTED => {
                    pc = at + tag::SIZE_EXIT_PROTECTED;
                    if protected.pop().is_none() {
                        raise!(
                            at,
                            Fault::Broken("a protected region ends without an open entry").into()
                        );
                    }
                }
                // the compile instructions: the text a register holds, compiled
                // and run as an expression of its own
                tag::EVALUATE | tag::EVALUATE_DISCARD => {
                    let text = slot(bytes, base);
                    let at_word = word(bytes, base + 2);
                    let keep = tag_byte == tag::EVALUATE;
                    pc = at
                        + if keep {
                            tag::SIZE_EVALUATE
                        } else {
                            tag::SIZE_EVALUATE_DISCARD
                        };
                    let answer = match self.evaluate(frame, frame.slot(text), keep) {
                        Ok(answer) => answer,
                        Err(mut unwind) => {
                            unwind.add_frame(context, at_word as usize);
                            raise!(at, unwind);
                        }
                    };
                    if let Some(answer) = answer {
                        registers.store(text, answer);
                    }
                }
                // the step instructions
                tag::STEPREG_UP => {
                    let target = slot(bytes, base);
                    pc = at + tag::SIZE_STEPREG_UP;
                    let cell = registers.slot_mut(target);
                    match cell {
                        Variant::Integer(value) => *value = value.wrapping_add(1),
                        Variant::Real(value) => *value += 1.0,
                        _ => {
                            let answer = try_op!(at, op::step_up(cell));
                            cell.replace(answer);
                        }
                    }
                }
                tag::STEPREG_DOWN => {
                    let target = slot(bytes, base);
                    pc = at + tag::SIZE_STEPREG_DOWN;
                    let cell = registers.slot_mut(target);
                    match cell {
                        Variant::Integer(value) => *value = value.wrapping_sub(1),
                        Variant::Real(value) => *value -= 1.0,
                        _ => {
                            let answer = try_op!(at, op::step_down(cell));
                            cell.replace(answer);
                        }
                    }
                }
                tag @ (tag::STEPMEMBER_DU..=tag::STEPMEMBER_CD) => {
                    let target = slot(bytes, base);
                    let object = slot(bytes, base + 2);
                    let form = tag::form_of((tag - tag::STEPMEMBER_DU) >> 1);
                    let up = (tag - tag::STEPMEMBER_DU) & 1 != 0;
                    let name = member_name(bytes, base + 4, form);
                    pc = at + tag::SIZE_STEPMEMBER_DU;
                    try_op!(
                        at,
                        member::operate(
                            self,
                            code,
                            frame,
                            member::OperationCall {
                                what: member::Operation::Step(up),
                                form,
                                target,
                                object,
                                name: &name,
                                parameter: None,
                            },
                        )
                    );
                }
                // the two-operand operators
                tag::OPERATEREG => {
                    let operator = try_op!(at, operator_of(operand_byte(bytes, base)));
                    let target = slot(bytes, base + 1);
                    let source = slot(bytes, base + 3);
                    pc = at + tag::SIZE_OPERATEREG;
                    match (operator, registers.slot(target), registers.slot(source)) {
                        (Operator::Add, Variant::Integer(l), Variant::Integer(r)) => {
                            let sum = l.wrapping_add(*r);
                            registers.slot_mut(target).store_integer(sum);
                            continue;
                        }
                        (Operator::Sub, Variant::Integer(l), Variant::Integer(r)) => {
                            let diff = l.wrapping_sub(*r);
                            registers.slot_mut(target).store_integer(diff);
                            continue;
                        }
                        (Operator::Mul, Variant::Integer(l), Variant::Integer(r)) => {
                            let prod = l.wrapping_mul(*r);
                            registers.slot_mut(target).store_integer(prod);
                            continue;
                        }
                        (Operator::Add, Variant::Real(l), Variant::Real(r)) => {
                            let sum = *l + *r;
                            registers.slot_mut(target).store_real(sum);
                            continue;
                        }
                        (Operator::Sub, Variant::Real(l), Variant::Real(r)) => {
                            let diff = *l - *r;
                            registers.slot_mut(target).store_real(diff);
                            continue;
                        }
                        (Operator::Mul, Variant::Real(l), Variant::Real(r)) => {
                            let prod = *l * *r;
                            registers.slot_mut(target).store_real(prod);
                            continue;
                        }
                        _ => {}
                    }
                    let left = registers.slot(target).clone();
                    let right = if target == source {
                        &left
                    } else {
                        registers.slot(source)
                    };
                    try_op!(
                        at,
                        op::apply_into(operator, &left, right, registers.slot_mut(target))
                    );
                }
                tag @ (tag::OPERATEMEMBER_D..=tag::OPERATEMEMBER_C) => {
                    let operator = try_op!(at, operator_of(operand_byte(bytes, base)));
                    let target = slot(bytes, base + 1);
                    let object = slot(bytes, base + 3);
                    let form = tag::form_of(tag - tag::OPERATEMEMBER_D);
                    let name = member_name(bytes, base + 5, form);
                    let parameter = slot(bytes, base + 9);
                    pc = at + tag::SIZE_OPERATEMEMBER_D;
                    try_op!(
                        at,
                        member::operate(
                            self,
                            code,
                            frame,
                            member::OperationCall {
                                what: member::Operation::Operator(operator),
                                form,
                                target,
                                object,
                                name: &name,
                                parameter: Some(parameter),
                            },
                        )
                    );
                }
                // the member instructions
                tag::READMEMBER_D => {
                    let dst = slot(bytes, base);
                    let object = slot(bytes, base + 2);
                    let name_idx = word(bytes, base + 4);
                    let site = code.stream.site(index(bytes, base + 8));
                    pc = at + tag::SIZE_READMEMBER_D;
                    if let (Variant::Object(closure), Variant::String(text)) =
                        (registers.slot(object), code_value(constants, name_idx))
                        && !text.is_empty()
                        && let Some(holder) = closure.object()
                    {
                        let receiver = closure.objthis().or_else(|| frame.receiver_ref());
                        let objthis = receiver.map(|handle| &**handle);
                        let value = match holder.prop_get_with(
                            Some(site),
                            text,
                            MemberFlags::NONE,
                            objthis,
                        ) {
                            Ok(Variant::Integer(n)) => {
                                if dst != Slot::DISCARD {
                                    registers.slot_mut(dst).store_integer(n);
                                }
                                continue;
                            }
                            Ok(Variant::Real(n)) => {
                                if dst != Slot::DISCARD {
                                    registers.slot_mut(dst).store_real(n);
                                }
                                continue;
                            }
                            Ok(value) => {
                                if let Variant::Object(ref prop_closure) = value
                                    && let Some(property) = prop_closure
                                        .object()
                                        .and_then(|held| property_context(held.as_ref()))
                                {
                                    let reached = prop_closure
                                        .objthis()
                                        .cloned()
                                        .or_else(|| receiver.cloned());
                                    try_op!(
                                        at,
                                        self.property_read(property, reached.as_ref())
                                            .map(|answer| answer.value)
                                            .map_err(|fault| member::surface_fault(fault, text))
                                    )
                                } else {
                                    value
                                }
                            }
                            Err(error) => try_op!(
                                at,
                                self.member_get_miss(
                                    holder.as_ref(),
                                    text,
                                    MemberFlags::NONE,
                                    receiver,
                                    Some(site),
                                    error,
                                )
                                .map(|answer| answer.value)
                                .map_err(|fault| member::surface_fault(fault, text))
                            ),
                        };
                        registers.store(dst, value);
                        continue;
                    }
                    let name = Name::Constant(name_idx);
                    try_op!(
                        at,
                        member::read(
                            self,
                            code,
                            frame,
                            member::Operands {
                                holder: object,
                                name: &name,
                                form: Form::Direct,
                                flags: MemberFlags::NONE,
                            },
                            dst,
                            Some(site),
                        )
                    );
                }
                tag::READMEMBER_I => {
                    let dst = slot(bytes, base);
                    let object = slot(bytes, base + 2);
                    let name_slot = slot(bytes, base + 4);
                    pc = at + tag::SIZE_READMEMBER_I;
                    if let Variant::Object(closure) = registers.slot(object)
                        && let Some(holder) = closure.object()
                    {
                        match registers.slot(name_slot) {
                            Variant::Integer(number) => {
                                let idx = i64::from(*number as i32);
                                let receiver = closure.objthis().or_else(|| frame.receiver_ref());
                                let objthis = receiver.map(|handle| &**handle);
                                match holder.prop_get_by_num(idx, MemberFlags::NONE, objthis) {
                                    Ok(Variant::Integer(n)) => {
                                        if dst != Slot::DISCARD {
                                            registers.slot_mut(dst).store_integer(n);
                                        }
                                        continue;
                                    }
                                    Ok(Variant::Real(n)) => {
                                        if dst != Slot::DISCARD {
                                            registers.slot_mut(dst).store_real(n);
                                        }
                                        continue;
                                    }
                                    Ok(value) => {
                                        registers.store(dst, value);
                                        continue;
                                    }
                                    Err(error) => {
                                        raise!(at, index_surface_fault(error, *number));
                                    }
                                }
                            }
                            Variant::String(text) if !text.is_empty() => {
                                let receiver = closure.objthis().or_else(|| frame.receiver_ref());
                                let objthis = receiver.map(|handle| &**handle);
                                let value = match holder.prop_get_with(
                                    None,
                                    text,
                                    MemberFlags::NONE,
                                    objthis,
                                ) {
                                    Ok(Variant::Integer(n)) => {
                                        if dst != Slot::DISCARD {
                                            registers.slot_mut(dst).store_integer(n);
                                        }
                                        continue;
                                    }
                                    Ok(Variant::Real(n)) => {
                                        if dst != Slot::DISCARD {
                                            registers.slot_mut(dst).store_real(n);
                                        }
                                        continue;
                                    }
                                    Ok(value) => {
                                        if let Variant::Object(ref prop_closure) = value
                                            && let Some(property) = prop_closure
                                                .object()
                                                .and_then(|held| property_context(held.as_ref()))
                                        {
                                            let reached = prop_closure
                                                .objthis()
                                                .cloned()
                                                .or_else(|| receiver.cloned());
                                            try_op!(
                                                at,
                                                self.property_read(property, reached.as_ref())
                                                    .map(|answer| answer.value)
                                                    .map_err(|fault| {
                                                        member::surface_fault(fault, text)
                                                    })
                                            )
                                        } else {
                                            value
                                        }
                                    }
                                    Err(error) => try_op!(
                                        at,
                                        self.member_get_miss(
                                            holder.as_ref(),
                                            text,
                                            MemberFlags::NONE,
                                            receiver,
                                            None,
                                            error,
                                        )
                                        .map(|answer| answer.value)
                                        .map_err(|fault| member::surface_fault(fault, text))
                                    ),
                                };
                                registers.store(dst, value);
                                continue;
                            }
                            _ => {}
                        }
                    }
                    let name = Name::Register(name_slot);
                    try_op!(
                        at,
                        member::read(
                            self,
                            code,
                            frame,
                            member::Operands {
                                holder: object,
                                name: &name,
                                form: Form::Indirect,
                                flags: MemberFlags::NONE,
                            },
                            dst,
                            None,
                        )
                    );
                }
                tag @ (tag::READMEMBER_DI | tag::READMEMBER_II) => {
                    let code_of = tag - tag::READMEMBER_D;
                    let form = tag::read_member_form_of(code_of);
                    let flags = tag::read_member_flags_of(code_of);
                    let dst = slot(bytes, base);
                    let object = slot(bytes, base + 2);
                    let name = form_name(bytes, base + 4, form);
                    let site = member_site(code, bytes, base + 8, form);
                    pc = at + tag::SIZE_READMEMBER_D;
                    try_op!(
                        at,
                        member::read(
                            self,
                            code,
                            frame,
                            member::Operands {
                                holder: object,
                                name: &name,
                                form,
                                flags,
                            },
                            dst,
                            site,
                        )
                    );
                }
                tag @ (tag::WRITEMEMBER_D | tag::WRITEMEMBER_DE) => {
                    let flags = if tag == tag::WRITEMEMBER_DE {
                        MemberFlags::ENSURE
                    } else {
                        MemberFlags::NONE
                    };
                    let object = slot(bytes, base);
                    let name_idx = word(bytes, base + 2);
                    let value = slot(bytes, base + 6);
                    let site = code.stream.site(index(bytes, base + 8));
                    pc = at + tag::SIZE_WRITEMEMBER_D;
                    if let (Variant::Object(closure), Variant::String(text)) =
                        (registers.slot(object), code_value(constants, name_idx))
                        && !text.is_empty()
                        && let Some(holder) = closure.object()
                    {
                        let receiver = closure.objthis().or_else(|| frame.receiver_ref());
                        let objthis = receiver.map(|handle| &**handle);
                        let written = registers.slot(value);
                        match holder.prop_set_through_with(
                            Some(site),
                            text,
                            MemberFlags::NONE,
                            written,
                            objthis,
                        ) {
                            Ok(None) => continue,
                            Ok(Some(held)) => {
                                try_op!(
                                    at,
                                    self.write_held_property(held, receiver, written)
                                        .map_err(|fault| member::surface_fault(fault, text))
                                );
                                continue;
                            }
                            Err(error) => {
                                try_op!(
                                    at,
                                    self.member_set_miss(
                                        holder.as_ref(),
                                        text,
                                        flags,
                                        written,
                                        receiver,
                                        MemberFault::Surface(error),
                                    )
                                    .map_err(|fault| member::surface_fault(fault, text))
                                );
                                continue;
                            }
                        }
                    }
                    let name = Name::Constant(name_idx);
                    try_op!(
                        at,
                        member::write(
                            self,
                            code,
                            frame,
                            member::Operands {
                                holder: object,
                                name: &name,
                                form: Form::Direct,
                                flags,
                            },
                            value,
                            Some(site),
                        )
                    );
                }
                tag @ (tag::WRITEMEMBER_I | tag::WRITEMEMBER_IE) => {
                    let flags = if tag == tag::WRITEMEMBER_IE {
                        MemberFlags::ENSURE
                    } else {
                        MemberFlags::NONE
                    };
                    let object = slot(bytes, base);
                    let name_slot = slot(bytes, base + 2);
                    let value = slot(bytes, base + 6);
                    pc = at + tag::SIZE_WRITEMEMBER_I;
                    if let Variant::Object(closure) = registers.slot(object)
                        && let Some(holder) = closure.object()
                    {
                        match registers.slot(name_slot) {
                            Variant::Integer(number) => {
                                let idx = i64::from(*number as i32);
                                let receiver = closure.objthis().or_else(|| frame.receiver_ref());
                                let objthis = receiver.map(|handle| &**handle);
                                match holder.prop_set_by_num(
                                    idx,
                                    flags,
                                    registers.slot(value),
                                    objthis,
                                ) {
                                    Ok(()) => continue,
                                    Err(error) => {
                                        raise!(at, index_surface_fault(error, *number));
                                    }
                                }
                            }
                            Variant::String(text) if !text.is_empty() => {
                                let receiver = closure.objthis().or_else(|| frame.receiver_ref());
                                let objthis = receiver.map(|handle| &**handle);
                                let written = registers.slot(value);
                                match holder.prop_set_through_with(
                                    None,
                                    text,
                                    MemberFlags::NONE,
                                    written,
                                    objthis,
                                ) {
                                    Ok(None) => continue,
                                    Ok(Some(held)) => {
                                        try_op!(
                                            at,
                                            self.write_held_property(held, receiver, written)
                                                .map_err(|fault| member::surface_fault(
                                                    fault, text
                                                ))
                                        );
                                        continue;
                                    }
                                    Err(error) => {
                                        try_op!(
                                            at,
                                            self.member_set_miss(
                                                holder.as_ref(),
                                                text,
                                                flags,
                                                written,
                                                receiver,
                                                MemberFault::Surface(error),
                                            )
                                            .map_err(|fault| member::surface_fault(fault, text))
                                        );
                                        continue;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    let name = Name::Register(name_slot);
                    try_op!(
                        at,
                        member::write(
                            self,
                            code,
                            frame,
                            member::Operands {
                                holder: object,
                                name: &name,
                                form: Form::Indirect,
                                flags,
                            },
                            value,
                            None,
                        )
                    );
                }
                tag @ (tag::WRITEMEMBER_DEH
                | tag::WRITEMEMBER_DEI
                | tag::WRITEMEMBER_IEH
                | tag::WRITEMEMBER_IEI) => {
                    let code_of = tag - tag::WRITEMEMBER_D;
                    let form = tag::write_member_form_of(code_of);
                    let flags = tag::write_member_flags_of(code_of);
                    let object = slot(bytes, base);
                    let value = slot(bytes, base + 6);
                    let name = form_name(bytes, base + 2, form);
                    let site = member_site(code, bytes, base + 8, form);
                    pc = at + tag::SIZE_WRITEMEMBER_D;
                    try_op!(
                        at,
                        member::write(
                            self,
                            code,
                            frame,
                            member::Operands {
                                holder: object,
                                name: &name,
                                form,
                                flags,
                            },
                            value,
                            site,
                        )
                    );
                }
                tag::DELETEMEMBER_D..=tag::DELETEMEMBER_I => {
                    let form = if tag_byte == tag::DELETEMEMBER_D {
                        Form::Direct
                    } else {
                        Form::Indirect
                    };
                    let dst = slot(bytes, base);
                    let object = slot(bytes, base + 2);
                    let name = form_name(bytes, base + 4, form);
                    pc = at + tag::SIZE_DELETEMEMBER_D;
                    try_op!(
                        at,
                        member::delete(
                            self,
                            code,
                            frame,
                            member::Operands {
                                holder: object,
                                name: &name,
                                form,
                                flags: MemberFlags::NONE,
                            },
                            dst,
                        )
                    );
                }
                tag::TYPEOFMEMBER_D..=tag::TYPEOFMEMBER_I => {
                    let form = if tag_byte == tag::TYPEOFMEMBER_D {
                        Form::Direct
                    } else {
                        Form::Indirect
                    };
                    let dst = slot(bytes, base);
                    let object = slot(bytes, base + 2);
                    let name = form_name(bytes, base + 4, form);
                    pc = at + tag::SIZE_TYPEOFMEMBER_D;
                    try_op!(
                        at,
                        member::type_of(
                            self,
                            code,
                            frame,
                            member::Operands {
                                holder: object,
                                name: &name,
                                form,
                                flags: MemberFlags::MUST_EXIST,
                            },
                            dst,
                        )
                    );
                }
                tag::READPROPERTY => {
                    let dst = slot(bytes, base);
                    let object = slot(bytes, base + 2);
                    pc = at + tag::SIZE_READPROPERTY;
                    try_op!(at, member::read_property(self, frame, dst, object));
                }
                tag::WRITEPROPERTY => {
                    let object = slot(bytes, base);
                    let value = slot(bytes, base + 2);
                    pc = at + tag::SIZE_WRITEPROPERTY;
                    try_op!(at, member::write_property(self, frame, object, value));
                }
                // the calls
                tag::CALL => {
                    let idx = index(bytes, base);
                    pc = at + tag::SIZE_CALL;
                    let call = try_op!(at, code.stream.call(idx).map_err(throw::Unwind::from));
                    let site = code.stream.call_site(idx);
                    match call::execute_at(self, code, frame, argv, call, site) {
                        Ok(()) => {}
                        Err(mut unwind) => {
                            unwind.add_frame(context, call.at as usize);
                            raise!(at, unwind);
                        }
                    }
                }
                // the context instructions
                tag::GLOBAL => {
                    let dst = slot(bytes, base);
                    pc = at + tag::SIZE_GLOBAL;
                    try_op!(at, context::global(frame, self.global.as_ref(), dst));
                }
                tag::CHANGE_THIS => {
                    let target = slot(bytes, base);
                    let receiver = slot(bytes, base + 2);
                    pc = at + tag::SIZE_CHANGE_THIS;
                    try_op!(at, context::change_this(frame, target, receiver));
                }
                tag::PUBLISH_MEMBERS => {
                    pc = at + tag::SIZE_PUBLISH_MEMBERS;
                    try_op!(at, context::publish_members(context, frame));
                }
                tag::ADD_CLASS_NAME => {
                    let target = slot(bytes, base);
                    let name = slot(bytes, base + 2);
                    pc = at + tag::SIZE_ADD_CLASS_NAME;
                    try_op!(at, context::add_class_name(frame, target, name));
                }
                // the exception instructions
                tag::ENTER | tag::ENTER_WIDE => {
                    let wide = tag_byte == tag::ENTER_WIDE;
                    let dist = if wide {
                        far_distance(bytes, base)
                    } else {
                        distance(bytes, base)
                    };
                    let width = if wide { 4 } else { 2 };
                    let register = slot(bytes, base + width);
                    pc = at
                        + if wide {
                            tag::SIZE_ENTER_WIDE
                        } else {
                            tag::SIZE_ENTER
                        };
                    protected.push(Protected {
                        target: landed(pc, dist),
                        register,
                    });
                }
                tag::THROW => {
                    let value = slot(bytes, base);
                    let at_word = word(bytes, base + 2);
                    pc = at + tag::SIZE_THROW;
                    let mut unwind = throw::raise(frame, context, value, at_word as usize);
                    if let Some(position) = code.stream.word_at(pc) {
                        unwind.thrown_at(context, position);
                    }
                    raise!(at, unwind);
                }
                // the fused pairs
                tag::COPY_OPERATEREG => {
                    let dst = slot(bytes, base);
                    let source = slot(bytes, base + 2);
                    let operator = try_op!(at, operator_of(operand_byte(bytes, base + 4)));
                    let operand = slot(bytes, base + 5);
                    pc = at + tag::SIZE_COPY_OPERATEREG;
                    if dst == source {
                        let value = registers.slot(source).clone();
                        let right = if dst == operand {
                            &value
                        } else {
                            registers.slot(operand)
                        };
                        match op::apply_into(operator, &value, right, registers.slot_mut(dst)) {
                            Ok(()) => {}
                            Err(unwind) => {
                                registers.store(dst, value);
                                raise!(at, unwind);
                            }
                        }
                    } else {
                        let left = registers.slot(source);
                        let right = if dst == operand {
                            left
                        } else {
                            registers.slot(operand)
                        };
                        match op::apply_into(operator, left, right, registers.slot_mut(dst)) {
                            Ok(()) => {}
                            Err(unwind) => {
                                registers.store(dst, left);
                                raise!(at, unwind);
                            }
                        }
                    }
                }
                tag::LESS_JNF | tag::LESS_JNF_WIDE => {
                    let left = slot(bytes, base);
                    let right = slot(bytes, base + 2);
                    let wide = tag_byte == tag::LESS_JNF_WIDE;
                    let dist = if wide {
                        far_distance(bytes, base + 4)
                    } else {
                        distance(bytes, base + 4)
                    };
                    pc = at
                        + if wide {
                            tag::SIZE_LESS_JNF_WIDE
                        } else {
                            tag::SIZE_LESS_JNF
                        };
                    let l = registers.slot(left);
                    let r = registers.slot(right);
                    flag = match (l, r) {
                        (Variant::Integer(lv), Variant::Integer(rv)) => *lv < *rv,
                        (Variant::Real(lv), Variant::Real(rv)) => *lv < *rv,
                        _ => try_op!(at, op::less(l, r)),
                    };
                    if !flag {
                        pc = landed(pc, dist);
                    }
                }
                tag::CONST_LESS => {
                    let dst = slot(bytes, base);
                    let value = word(bytes, base + 2);
                    let left = slot(bytes, base + 6);
                    let right = slot(bytes, base + 8);
                    pc = at + tag::SIZE_CONST_LESS;
                    let c = code_value(constants, value);
                    let l = compared(registers, left, dst, c);
                    let r = compared(registers, right, dst, c);
                    let answer = op::less(l, r);
                    if dst != Slot::DISCARD {
                        copy_into(registers.slot_mut(dst), c);
                    }
                    flag = try_op!(at, answer);
                }
                tag::CONST_LESS_JNF => {
                    let dst = slot(bytes, base);
                    let value = word(bytes, base + 2);
                    let left = slot(bytes, base + 6);
                    let right = slot(bytes, base + 8);
                    let dist = distance(bytes, base + 10);
                    pc = at + tag::SIZE_CONST_LESS_JNF;
                    let c = code_value(constants, value);
                    if right == dst
                        && left != dst
                        && let (Variant::Integer(lv), Variant::Integer(rv)) =
                            (registers.slot(left), c)
                    {
                        registers.slot_mut(dst).store_integer(*rv);
                        flag = *lv < *rv;
                        if !flag {
                            pc = landed(pc, dist);
                        }
                        continue;
                    }
                    let l = compared(registers, left, dst, c);
                    let r = compared(registers, right, dst, c);
                    let answer = op::less(l, r);
                    if dst != Slot::DISCARD {
                        copy_into(registers.slot_mut(dst), c);
                    }
                    flag = try_op!(at, answer);
                    if !flag {
                        pc = landed(pc, dist);
                    }
                }
                tag::CONST_LESS_JNF_WIDE => {
                    let dst = slot(bytes, base);
                    let value = word(bytes, base + 2);
                    let left = slot(bytes, base + 6);
                    let right = slot(bytes, base + 8);
                    let dist = far_distance(bytes, base + 10);
                    pc = at + tag::SIZE_CONST_LESS_JNF_WIDE;
                    let c = code_value(constants, value);
                    let l = compared(registers, left, dst, c);
                    let r = compared(registers, right, dst, c);
                    let answer = op::less(l, r);
                    if dst != Slot::DISCARD {
                        copy_into(registers.slot_mut(dst), c);
                    }
                    flag = try_op!(at, answer);
                    if !flag {
                        pc = landed(pc, dist);
                    }
                }
                tag::STEPREG_UP_JMP => {
                    let target = slot(bytes, base);
                    let dist = distance(bytes, base + 2);
                    let cell = registers.slot_mut(target);
                    match cell {
                        Variant::Integer(value) => *value = value.wrapping_add(1),
                        Variant::Real(value) => *value += 1.0,
                        _ => {
                            let answer = try_op!(at, op::step_up(cell));
                            cell.replace(answer);
                        }
                    }
                    pc = landed(at + tag::SIZE_STEPREG_UP_JMP, dist);
                }
                tag @ (tag::STEPREG_DOWN_JMP
                | tag::STEPREG_UP_JMP_WIDE
                | tag::STEPREG_DOWN_JMP_WIDE) => {
                    let packed = tag - tag::STEPREG_UP_JMP;
                    let up = packed & 1 == 0;
                    let wide = packed & 2 != 0;
                    let target = slot(bytes, base);
                    let dist = if wide {
                        far_distance(bytes, base + 2)
                    } else {
                        distance(bytes, base + 2)
                    };
                    pc = at
                        + if wide {
                            tag::SIZE_STEPREG_UP_JMP_WIDE
                        } else {
                            tag::SIZE_STEPREG_UP_JMP
                        };
                    let cell = registers.slot_mut(target);
                    let answer = if up {
                        try_op!(at, op::step_up(cell))
                    } else {
                        try_op!(at, op::step_down(cell))
                    };
                    cell.replace(answer);
                    pc = landed(pc, dist);
                }
                tag @ (tag::TRUTH_JNF
                | tag::FALSITY_JNF
                | tag::TRUTH_JNF_WIDE
                | tag::FALSITY_JNF_WIDE) => {
                    let packed = tag - tag::TRUTH_JNF;
                    let truth = packed & 1 == 0;
                    let wide = packed & 2 != 0;
                    let source = slot(bytes, base);
                    let dist = if wide {
                        far_distance(bytes, base + 2)
                    } else {
                        distance(bytes, base + 2)
                    };
                    pc = at
                        + if wide {
                            tag::SIZE_TRUTH_JNF_WIDE
                        } else {
                            tag::SIZE_TRUTH_JNF
                        };
                    let value = try_op!(at, op::truth(registers.slot(source)));
                    flag = if truth { value } else { !value };
                    if !flag {
                        pc = landed(pc, dist);
                    }
                }
                tag::COPY_ADD_COPY => {
                    let tmp = slot(bytes, base);
                    let out = slot(bytes, base + 2);
                    let src = slot(bytes, base + 4);
                    let rhs = slot(bytes, base + 6);
                    pc = at + tag::SIZE_COPY_ADD_COPY;
                    let left = registers.slot(src);
                    let right = registers.slot(rhs);
                    match (left, right) {
                        (Variant::Integer(l), Variant::Integer(r)) => {
                            let sum = l.wrapping_add(*r);
                            registers.slot_mut(tmp).store_integer(sum);
                            registers.slot_mut(out).store_integer(sum);
                        }
                        (Variant::Real(l), Variant::Real(r)) => {
                            let sum = *l + *r;
                            registers.slot_mut(tmp).store_real(sum);
                            registers.slot_mut(out).store_real(sum);
                        }
                        (Variant::Integer(l), Variant::Real(r)) => {
                            let sum = *l as f64 + *r;
                            registers.slot_mut(tmp).store_real(sum);
                            registers.slot_mut(out).store_real(sum);
                        }
                        (Variant::Real(l), Variant::Integer(r)) => {
                            let sum = *l + *r as f64;
                            registers.slot_mut(tmp).store_real(sum);
                            registers.slot_mut(out).store_real(sum);
                        }
                        _ => {
                            match left
                                .add_into(right, registers.slot_mut(tmp))
                                .map_err(op::refused_conversion)
                            {
                                Ok(()) => {
                                    if out != tmp {
                                        copy_into(registers.slot_mut(out), registers.slot(tmp));
                                    }
                                }
                                Err(unwind) => {
                                    copy_into(registers.slot_mut(tmp), left);
                                    raise!(at, unwind);
                                }
                            }
                        }
                    }
                }
                tag::COPY_SUB_COPY => {
                    let tmp = slot(bytes, base);
                    let out = slot(bytes, base + 2);
                    let src = slot(bytes, base + 4);
                    let rhs = slot(bytes, base + 6);
                    pc = at + tag::SIZE_COPY_SUB_COPY;
                    let left = registers.slot(src);
                    let right = registers.slot(rhs);
                    match (left, right) {
                        (Variant::Integer(l), Variant::Integer(r)) => {
                            let diff = l.wrapping_sub(*r);
                            registers.slot_mut(tmp).store_integer(diff);
                            registers.slot_mut(out).store_integer(diff);
                        }
                        (Variant::Real(l), Variant::Real(r)) => {
                            let diff = *l - *r;
                            registers.slot_mut(tmp).store_real(diff);
                            registers.slot_mut(out).store_real(diff);
                        }
                        _ => {
                            match left
                                .subtract_into(right, registers.slot_mut(tmp))
                                .map_err(op::refused_conversion)
                            {
                                Ok(()) => {
                                    if out != tmp {
                                        copy_into(registers.slot_mut(out), registers.slot(tmp));
                                    }
                                }
                                Err(unwind) => {
                                    copy_into(registers.slot_mut(tmp), left);
                                    raise!(at, unwind);
                                }
                            }
                        }
                    }
                }
                tag::COPY_MUL_COPY => {
                    let tmp = slot(bytes, base);
                    let out = slot(bytes, base + 2);
                    let src = slot(bytes, base + 4);
                    let rhs = slot(bytes, base + 6);
                    pc = at + tag::SIZE_COPY_MUL_COPY;
                    let left = registers.slot(src);
                    let right = registers.slot(rhs);
                    match (left, right) {
                        (Variant::Integer(l), Variant::Integer(r)) => {
                            let prod = l.wrapping_mul(*r);
                            registers.slot_mut(tmp).store_integer(prod);
                            registers.slot_mut(out).store_integer(prod);
                        }
                        (Variant::Real(l), Variant::Real(r)) => {
                            let prod = *l * *r;
                            registers.slot_mut(tmp).store_real(prod);
                            registers.slot_mut(out).store_real(prod);
                        }
                        _ => {
                            match left
                                .multiply_into(right, registers.slot_mut(tmp))
                                .map_err(op::refused_conversion)
                            {
                                Ok(()) => {
                                    if out != tmp {
                                        copy_into(registers.slot_mut(out), registers.slot(tmp));
                                    }
                                }
                                Err(unwind) => {
                                    copy_into(registers.slot_mut(tmp), left);
                                    raise!(at, unwind);
                                }
                            }
                        }
                    }
                }
                tag::COPY_MOD_COPY => {
                    let tmp = slot(bytes, base);
                    let out = slot(bytes, base + 2);
                    let src = slot(bytes, base + 4);
                    let rhs = slot(bytes, base + 6);
                    pc = at + tag::SIZE_COPY_MOD_COPY;
                    let left = registers.slot(src);
                    let right = registers.slot(rhs);
                    match left
                        .remainder_into(right, registers.slot_mut(tmp))
                        .map_err(op::refused_conversion)
                    {
                        Ok(()) => {
                            if out != tmp {
                                copy_into(registers.slot_mut(out), registers.slot(tmp));
                            }
                        }
                        Err(unwind) => {
                            copy_into(registers.slot_mut(tmp), left);
                            raise!(at, unwind);
                        }
                    }
                }
                tag::CONST_COPY_ADD => {
                    let c_reg = slot(bytes, base);
                    let value = word(bytes, base + 2);
                    let dst = slot(bytes, base + 6);
                    let src = slot(bytes, base + 8);
                    pc = at + tag::SIZE_CONST_COPY_ADD;
                    let c = code_value(constants, value);
                    copy_into(registers.slot_mut(c_reg), c);
                    let left = registers.slot(src);
                    match left
                        .add_into(c, registers.slot_mut(dst))
                        .map_err(op::refused_conversion)
                    {
                        Ok(()) => {}
                        Err(unwind) => {
                            copy_into(registers.slot_mut(dst), left);
                            raise!(at, unwind);
                        }
                    }
                }
                tag::CONST_COPY_SUB => {
                    let c_reg = slot(bytes, base);
                    let value = word(bytes, base + 2);
                    let dst = slot(bytes, base + 6);
                    let src = slot(bytes, base + 8);
                    pc = at + tag::SIZE_CONST_COPY_SUB;
                    let c = code_value(constants, value);
                    copy_into(registers.slot_mut(c_reg), c);
                    let left = registers.slot(src);
                    match left
                        .subtract_into(c, registers.slot_mut(dst))
                        .map_err(op::refused_conversion)
                    {
                        Ok(()) => {}
                        Err(unwind) => {
                            copy_into(registers.slot_mut(dst), left);
                            raise!(at, unwind);
                        }
                    }
                }
                tag::CONST_COPY_MUL => {
                    let c_reg = slot(bytes, base);
                    let value = word(bytes, base + 2);
                    let dst = slot(bytes, base + 6);
                    let src = slot(bytes, base + 8);
                    pc = at + tag::SIZE_CONST_COPY_MUL;
                    let c = code_value(constants, value);
                    copy_into(registers.slot_mut(c_reg), c);
                    let left = registers.slot(src);
                    match left
                        .multiply_into(c, registers.slot_mut(dst))
                        .map_err(op::refused_conversion)
                    {
                        Ok(()) => {}
                        Err(unwind) => {
                            copy_into(registers.slot_mut(dst), left);
                            raise!(at, unwind);
                        }
                    }
                }
                tag::CONST_COPY_MOD => {
                    let c_reg = slot(bytes, base);
                    let value = word(bytes, base + 2);
                    let dst = slot(bytes, base + 6);
                    let src = slot(bytes, base + 8);
                    pc = at + tag::SIZE_CONST_COPY_MOD;
                    let c = code_value(constants, value);
                    copy_into(registers.slot_mut(c_reg), c);
                    let left = registers.slot(src);
                    match left
                        .remainder_into(c, registers.slot_mut(dst))
                        .map_err(op::refused_conversion)
                    {
                        Ok(()) => {}
                        Err(unwind) => {
                            copy_into(registers.slot_mut(dst), left);
                            raise!(at, unwind);
                        }
                    }
                }
                tag::CONST_COPY_ADD_COPY => {
                    let c_reg = slot(bytes, base);
                    let value = word(bytes, base + 2);
                    let tmp = slot(bytes, base + 6);
                    let out = slot(bytes, base + 8);
                    let src = slot(bytes, base + 10);
                    pc = at + tag::SIZE_CONST_COPY_ADD_COPY;
                    let c = code_value(constants, value);
                    let left = registers.slot(src);
                    if let (Variant::Integer(l), Variant::Integer(r)) = (left, c) {
                        registers.slot_mut(c_reg).store_integer(*r);
                        let sum = l.wrapping_add(*r);
                        registers.slot_mut(tmp).store_integer(sum);
                        registers.slot_mut(out).store_integer(sum);
                    } else {
                        copy_into(registers.slot_mut(c_reg), c);
                        match left
                            .add_into(c, registers.slot_mut(tmp))
                            .map_err(op::refused_conversion)
                        {
                            Ok(()) => {
                                if out != tmp {
                                    copy_into(registers.slot_mut(out), registers.slot(tmp));
                                }
                            }
                            Err(unwind) => {
                                copy_into(registers.slot_mut(tmp), left);
                                raise!(at, unwind);
                            }
                        }
                    }
                }
                tag::CONST_COPY_SUB_COPY => {
                    let c_reg = slot(bytes, base);
                    let value = word(bytes, base + 2);
                    let tmp = slot(bytes, base + 6);
                    let out = slot(bytes, base + 8);
                    let src = slot(bytes, base + 10);
                    pc = at + tag::SIZE_CONST_COPY_SUB_COPY;
                    let c = code_value(constants, value);
                    let left = registers.slot(src);
                    if let (Variant::Integer(l), Variant::Integer(r)) = (left, c) {
                        registers.slot_mut(c_reg).store_integer(*r);
                        let diff = l.wrapping_sub(*r);
                        registers.slot_mut(tmp).store_integer(diff);
                        registers.slot_mut(out).store_integer(diff);
                    } else {
                        copy_into(registers.slot_mut(c_reg), c);
                        match left
                            .subtract_into(c, registers.slot_mut(tmp))
                            .map_err(op::refused_conversion)
                        {
                            Ok(()) => {
                                if out != tmp {
                                    copy_into(registers.slot_mut(out), registers.slot(tmp));
                                }
                            }
                            Err(unwind) => {
                                copy_into(registers.slot_mut(tmp), left);
                                raise!(at, unwind);
                            }
                        }
                    }
                }
                tag::CONST_ADD_COPY => {
                    let dst = slot(bytes, base);
                    let value = word(bytes, base + 2);
                    let src = slot(bytes, base + 6);
                    let out = slot(bytes, base + 8);
                    pc = at + tag::SIZE_CONST_ADD_COPY;
                    let c = code_value(constants, value);
                    let right = registers.slot(src);
                    match c
                        .add_into(right, registers.slot_mut(dst))
                        .map_err(op::refused_conversion)
                    {
                        Ok(()) => {
                            if out != dst {
                                copy_into(registers.slot_mut(out), registers.slot(dst));
                            }
                        }
                        Err(unwind) => {
                            copy_into(registers.slot_mut(dst), c);
                            raise!(at, unwind);
                        }
                    }
                }
                tag::CONST_CMP_JMP => {
                    let mode = operand_byte(bytes, base);
                    let dst = slot(bytes, base + 1);
                    let value = word(bytes, base + 3);
                    let other = slot(bytes, base + 7);
                    let dist = distance(bytes, base + 9);
                    pc = at + tag::SIZE_CONST_CMP_JMP;
                    let c = code_value(constants, value);
                    let reg = registers.slot(other);
                    let (left, right) = if mode & 16 != 0 { (c, reg) } else { (reg, c) };
                    let answer = eval_cmp(mode, left, right);
                    if dst != Slot::DISCARD {
                        copy_into(registers.slot_mut(dst), c);
                    }
                    flag = try_op!(at, answer);
                    let jump_on = mode & 8 != 0;
                    if flag == jump_on {
                        pc = landed(pc, dist);
                    }
                }
                tag::CONST_CMP_JMP_WIDE => {
                    let mode = operand_byte(bytes, base);
                    let dst = slot(bytes, base + 1);
                    let value = word(bytes, base + 3);
                    let other = slot(bytes, base + 7);
                    let dist = far_distance(bytes, base + 9);
                    pc = at + tag::SIZE_CONST_CMP_JMP_WIDE;
                    let c = code_value(constants, value);
                    let reg = registers.slot(other);
                    let (left, right) = if mode & 16 != 0 { (c, reg) } else { (reg, c) };
                    let answer = eval_cmp(mode, left, right);
                    if dst != Slot::DISCARD {
                        copy_into(registers.slot_mut(dst), c);
                    }
                    flag = try_op!(at, answer);
                    let jump_on = mode & 8 != 0;
                    if flag == jump_on {
                        pc = landed(pc, dist);
                    }
                }
                tag::CMP_JMP => {
                    let mode = operand_byte(bytes, base);
                    let left = slot(bytes, base + 1);
                    let right = slot(bytes, base + 3);
                    let dist = distance(bytes, base + 5);
                    pc = at + tag::SIZE_CMP_JMP;
                    flag = try_op!(
                        at,
                        eval_cmp(mode, registers.slot(left), registers.slot(right))
                    );
                    let jump_on = mode & 8 != 0;
                    if flag == jump_on {
                        pc = landed(pc, dist);
                    }
                }
                tag::CMP_JMP_WIDE => {
                    let mode = operand_byte(bytes, base);
                    let left = slot(bytes, base + 1);
                    let right = slot(bytes, base + 3);
                    let dist = far_distance(bytes, base + 5);
                    pc = at + tag::SIZE_CMP_JMP_WIDE;
                    flag = try_op!(
                        at,
                        eval_cmp(mode, registers.slot(left), registers.slot(right))
                    );
                    let jump_on = mode & 8 != 0;
                    if flag == jump_on {
                        pc = landed(pc, dist);
                    }
                }
                tag::END_STREAM => {
                    raise!(at, Fault::Truncated.into());
                }
                _ => {
                    raise!(
                        at,
                        Fault::Broken("the decoded stream holds no such instruction").into()
                    );
                }
            }
        }
    }

    /// Compiles and runs the script text a compile instruction holds.
    ///
    /// The text is an expression of its own: it is compiled the way the compile
    /// entry compiles an expression, and its top-level context runs in this
    /// machine, with this frame's receiver as its `this` and the machine's global
    /// object behind it. The answer is the value the expression produced when the
    /// instruction keeps a result, and empty when it does not.
    fn evaluate(
        &self,
        frame: &Frame,
        value: &Variant,
        result_needed: bool,
    ) -> Result<Option<Variant>, throw::Unwind> {
        let text = value.to_string().map_err(op::refused_conversion)?;
        // a text with nothing in it is nothing to run, and the register a result
        // would be kept in is left empty
        if text.is_empty() {
            return Ok(result_needed.then_some(Variant::Void));
        }
        let block = build::compile(&text, true, result_needed)?;
        let top = block
            .top_level()
            .ok_or(Fault::Broken("an evaluated script has no top level"))?;
        // the scope the text runs in is this frame's receiver, which the frame
        // entry turns into the global object when the frame has none
        let answer = self.run_frame(
            top.object().code(),
            Some(top.object()),
            frame.receiver(),
            Argv::values(&[]),
            0,
        )?;
        Ok(result_needed.then_some(answer))
    }
}

/// Whether `value` belongs to the class `class` names.
///
/// The empty value belongs to nothing, not even to `"Object"`. Every other
/// value belongs to `"Object"` and to the one name its kind carries: an integer
/// and a real are `"Number"`, a text is `"String"` and an octet is `"Octet"`.
/// No other name is a kind's, so a number is neither an `"Integer"` nor a
/// `"Real"`. An object answers through the class names it carries, and a value
/// whose object handle is absent belongs to nothing beyond the name already
/// answered.
fn instance_of(value: &Variant, class: &TjsString) -> Result<bool, Fault> {
    match value {
        Variant::Void => Ok(false),
        _ if class.eq_str("Object") => Ok(true),
        Variant::Integer(_) | Variant::Real(_) => Ok(class.eq_str("Number")),
        Variant::String(_) => Ok(class.eq_str("String")),
        Variant::Octet(_) => Ok(class.eq_str("Octet")),
        Variant::Object(closure) => match closure.object() {
            Some(handle) => {
                // A failed instance test raises with the invalidated-object
                // message and reaches a handler as an exception, not as an
                // empty value.
                if !handle.is_valid() {
                    return Err(Fault::Raised(Raise::InvalidObject));
                }
                handle
                    .is_instance_of(class, closure.objthis().map(|handle| &**handle))
                    .map_err(Fault::from)
            }
            None => Ok(false),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::codegen::opcode::vm;
    use crate::vm::runtime::object::CustomObject;
    use crate::vm::runtime::variant::Closure;

    /// A context with nothing declared, and a code stream to run.
    fn code_of(words: &[i32], data: &[Variant]) -> Code {
        Code {
            code: words.to_vec(),
            data: data.to_vec(),
            variable_reserve_count: 2,
            max_frame_count: 4,
            ..Code::default()
        }
        .decoded()
        .expect("the stream decodes")
    }

    fn register(number: i32) -> i32 {
        crate::vm::codegen::opcode::vm_reg_addr(number)
    }

    /// A value that declares a default member: what a property object is to the
    /// instructions that reach one through `*`.
    ///
    /// The value keeps the member, so a stream that reads, operates and writes it
    /// back shows in it; every named member is refused, which is what an object
    /// with no member store does.
    struct DefaultMember {
        value: std::cell::Cell<i64>,
    }

    impl DefaultMember {
        fn new(value: i64) -> Self {
            Self {
                value: std::cell::Cell::new(value),
            }
        }
    }

    impl Dispatch for DefaultMember {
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

        fn prop_get_default(
            &self,
            _objthis: Option<&dyn Dispatch>,
        ) -> Result<Variant, ObjectError> {
            Ok(Variant::Integer(self.value.get()))
        }

        fn prop_set_default(
            &self,
            value: &Variant,
            _objthis: Option<&dyn Dispatch>,
        ) -> Result<(), ObjectError> {
            let Variant::Integer(value) = value else {
                return Err(ObjectError::InvalidType);
            };
            self.value.set(*value);
            Ok(())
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
            _class: &TjsString,
            _objthis: Option<&dyn Dispatch>,
        ) -> Result<bool, ObjectError> {
            Ok(false)
        }

        fn class_names(&self) -> Vec<TjsString> {
            Vec::new()
        }

        fn add_class_name(&self, _name: &TjsString) -> Result<(), ObjectError> {
            Ok(())
        }

        fn is_valid(&self) -> bool {
            true
        }

        fn invalidate(&self) -> bool {
            false
        }
    }

    /// The milestone: a hand-built stream answers the constant it stores
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1244-1252`: the
    /// result is copied to the caller and the return answers it).
    #[test]
    fn the_milestone_stream_answers_the_constant_it_stores() {
        let code = code_of(
            &[
                vm::CONST,
                register(1),
                register(0),
                vm::SRV,
                register(1),
                vm::RET,
            ],
            &[Variant::Integer(3)],
        );
        let mut machine = Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        assert!(
            op::discern_equals(&answer, &Variant::Integer(3)),
            "the stream answers three"
        );
    }

    /// A stream that stores nothing answers the empty variant, because the
    /// result starts empty (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1244`).
    #[test]
    fn a_stream_without_a_result_answers_void() {
        let code = code_of(&[vm::RET], &[]);
        let mut machine = Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        assert!(matches!(answer, Variant::Void));
    }

    /// The flag survives the instructions between the compare and the jump, and
    /// a taken jump lands where the distance names
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:898-970`). The
    /// comparison answers whether the *other* operand is greater, which is the
    /// same question as whether this one is less, so `CLT` is `<` even though
    /// the comparison's own name reads the other way.
    #[test]
    fn the_flag_carries_across_an_instruction_and_the_jump_lands() {
        // if (2 < 9) %1 = #2 else %1 = #9, then answer %1. The jump sits at
        // position 11 and must land on position 19, so the distance is 8 words.
        let code = code_of(
            &[
                vm::CONST,
                register(2),
                register(0),
                vm::CONST,
                register(3),
                register(1),
                vm::CLT,
                register(2),
                register(3),
                vm::TT,
                register(2),
                vm::JNF,
                crate::vm::codegen::opcode::vm_code_addr(8),
                vm::CONST,
                register(1),
                register(0),
                vm::SRV,
                register(1),
                vm::RET,
                vm::CONST,
                register(1),
                register(1),
                vm::SRV,
                register(1),
                vm::RET,
            ],
            &[Variant::Integer(2), Variant::Integer(9)],
        );
        let mut machine = Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        assert!(
            op::discern_equals(&answer, &Variant::Integer(2)),
            "the taken branch stores the first constant"
        );
    }

    /// A copy and the operator it feeds run as one instruction, and the copy is
    /// what the operator reads: `%3 = %1` then `%3 += %2` answers the sum
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:869-880` for the
    /// copy and `:1010-1043` for the operator).
    #[test]
    fn a_fused_copy_and_operator_answers_the_sum() {
        let code = code_of(
            &[
                vm::CONST,
                register(1),
                register(0),
                vm::CONST,
                register(2),
                register(1),
                vm::CP,
                register(3),
                register(1),
                vm::ADD,
                register(3),
                register(2),
                vm::SRV,
                register(3),
                vm::RET,
            ],
            &[Variant::Integer(2), Variant::Integer(3)],
        );
        let mut machine = Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        assert!(
            op::discern_equals(&answer, &Variant::Integer(5)),
            "the copy put two in the register the operator added three to"
        );
    }

    /// A fused copy and operator read the copied value even when the operator's
    /// right operand is the register the copy wrote.
    #[test]
    fn a_fused_copy_and_operator_reads_the_copied_value() {
        let code = code_of(
            &[
                vm::CONST,
                register(1),
                register(0),
                vm::CP,
                register(3),
                register(1),
                vm::ADD,
                register(3),
                register(3),
                vm::SRV,
                register(3),
                vm::RET,
            ],
            &[Variant::Integer(4)],
        );
        let mut machine = Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        assert!(
            op::discern_equals(&answer, &Variant::Integer(8)),
            "the operator read the register the copy had just written"
        );
    }

    /// A register operation reads the destination before it writes it: the
    /// destination is the left operand, and its old value is the sum's left
    /// term (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1010-1043`).
    #[test]
    fn a_register_operation_reads_its_destination_before_writing_it() {
        let code = code_of(
            &[
                vm::CONST,
                register(1),
                register(0),
                vm::CONST,
                register(2),
                register(1),
                vm::ADD,
                register(1),
                register(2),
                vm::SRV,
                register(1),
                vm::RET,
            ],
            &[Variant::Integer(2), Variant::Integer(1)],
        );
        let mut machine = Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        assert!(
            op::discern_equals(&answer, &Variant::Integer(3)),
            "the destination's old value is the sum's left term"
        );
    }

    /// A register operation whose two operands are the destination reads the
    /// value once, before it writes the destination
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1010-1043`).
    #[test]
    fn a_register_operation_reads_one_register_twice() {
        let code = code_of(
            &[
                vm::CONST,
                register(1),
                register(0),
                vm::ADD,
                register(1),
                register(1),
                vm::SRV,
                register(1),
                vm::RET,
            ],
            &[Variant::Integer(3)],
        );
        let mut machine = Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        assert!(
            op::discern_equals(&answer, &Variant::Integer(6)),
            "the destination doubled its old value"
        );
    }

    /// A fused copy and operator whose copy writes its own source reads the
    /// source before the operator writes it
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:869-880` for the
    /// copy and `:1010-1043` for the operator).
    #[test]
    fn a_fused_copy_and_operator_writes_its_own_source() {
        let code = code_of(
            &[
                vm::CONST,
                register(1),
                register(0),
                vm::CONST,
                register(2),
                register(1),
                vm::CP,
                register(1),
                register(1),
                vm::ADD,
                register(1),
                register(2),
                vm::SRV,
                register(1),
                vm::RET,
            ],
            &[Variant::Integer(4), Variant::Integer(5)],
        );
        let mut machine = Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        assert!(
            op::discern_equals(&answer, &Variant::Integer(9)),
            "the copy kept the source's value for the operator"
        );
    }

    /// A fused copy and operator whose destination is the operator's right
    /// operand reads the value the copy made, not the destination's old value
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:869-880` for the
    /// copy and `:1010-1043` for the operator).
    #[test]
    fn a_fused_copy_and_operator_reads_the_copied_right_operand() {
        let code = code_of(
            &[
                vm::CONST,
                register(1),
                register(0),
                vm::CONST,
                register(2),
                register(1),
                vm::CP,
                register(1),
                register(2),
                vm::ADD,
                register(1),
                register(1),
                vm::SRV,
                register(1),
                vm::RET,
            ],
            &[Variant::Integer(100), Variant::Integer(7)],
        );
        let mut machine = Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        assert!(
            op::discern_equals(&answer, &Variant::Integer(14)),
            "the operator read the copied value, not the destination's old value"
        );
    }

    /// A fused copy and operator that raises leaves the copied value in the
    /// destination, whichever register the copy wrote
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:869-880` for the
    /// copy and `:1010-1043` for the operator).
    #[test]
    fn a_fused_copy_and_operator_keeps_the_copy_when_the_operator_raises() {
        let octet = Variant::Octet(crate::vm::runtime::octet::Octet::from_slice(&[1]));
        // the destination is the copy's own source
        let same = code_of(
            &[
                vm::ENTRY,
                crate::vm::codegen::opcode::vm_code_addr(18),
                register(3),
                vm::CONST,
                register(1),
                register(0),
                vm::CONST,
                register(2),
                register(1),
                vm::CP,
                register(1),
                register(1),
                vm::ADD,
                register(1),
                register(2),
                vm::SRV,
                register(1),
                vm::RET,
                vm::SRV,
                register(1),
                vm::RET,
            ],
            &[Variant::Integer(4), octet.clone()],
        );
        // the destination is another register than the copy's source
        let other = code_of(
            &[
                vm::ENTRY,
                crate::vm::codegen::opcode::vm_code_addr(21),
                register(3),
                vm::CONST,
                register(1),
                register(0),
                vm::CONST,
                register(2),
                register(1),
                vm::CONST,
                register(4),
                register(2),
                vm::CP,
                register(1),
                register(2),
                vm::ADD,
                register(1),
                register(4),
                vm::SRV,
                register(1),
                vm::RET,
                vm::SRV,
                register(1),
                vm::RET,
            ],
            &[Variant::Integer(100), Variant::Integer(4), octet],
        );
        let mut machine = Machine::new();
        let same = machine.run(&same, None, &[]).expect("the catch runs");
        let other = machine.run(&other, None, &[]).expect("the catch runs");
        assert!(
            op::discern_equals(&same, &Variant::Integer(4)),
            "the destination kept the value the copy made"
        );
        assert!(
            op::discern_equals(&other, &Variant::Integer(4)),
            "the destination kept the value the copy made from the source"
        );
    }

    /// The fused constant comparison compares the stored constant in either
    /// operand, not the value the register held before the store
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:898-970`).
    #[test]
    fn a_fused_constant_comparison_substitutes_the_constant_for_either_operand() {
        // the destination is the left operand: 2 < 9 is true, where the old
        // nine in the register would compare false
        let left = code_of(
            &[
                vm::CONST,
                register(2),
                register(0),
                vm::CONST,
                register(1),
                register(0),
                vm::CONST,
                register(1),
                register(1),
                vm::CLT,
                register(1),
                register(2),
                vm::SETF,
                register(3),
                vm::SRV,
                register(3),
                vm::RET,
            ],
            &[Variant::Integer(9), Variant::Integer(2)],
        );
        // the destination is the right operand: 5 < 2 is false, where the old
        // nine in the register would compare true
        let right = code_of(
            &[
                vm::CONST,
                register(2),
                register(0),
                vm::CONST,
                register(1),
                register(1),
                vm::CONST,
                register(2),
                register(2),
                vm::CLT,
                register(1),
                register(2),
                vm::SETF,
                register(3),
                vm::SRV,
                register(3),
                vm::RET,
            ],
            &[
                Variant::Integer(9),
                Variant::Integer(5),
                Variant::Integer(2),
            ],
        );
        let mut machine = Machine::new();
        let left = machine.run(&left, None, &[]).expect("the stream runs");
        let right = machine.run(&right, None, &[]).expect("the stream runs");
        assert!(
            op::discern_equals(&left, &Variant::Integer(1)),
            "the comparison read the stored constant as the left operand"
        );
        assert!(
            op::discern_equals(&right, &Variant::Integer(0)),
            "the comparison read the stored constant as the right operand"
        );
    }

    /// A constant the comparison reads, and the comparison-and-jump the loop
    /// head runs, both keep the answer the separate instructions gave
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:898-970`).
    #[test]
    fn a_fused_constant_comparison_keeps_the_branch() {
        // if (9 < 2) %2 = #9 else %2 = #2, then answer %2. The comparison and
        // the jump after it are one instruction, and the jump lands on the
        // else branch's constant, so the answer is the second constant.
        let code = code_of(
            &[
                vm::CONST,
                register(1),
                register(0),
                vm::CONST,
                register(2),
                register(1),
                vm::CLT,
                register(1),
                register(2),
                vm::JNF,
                crate::vm::codegen::opcode::vm_code_addr(8),
                vm::CONST,
                register(2),
                register(0),
                vm::SRV,
                register(2),
                vm::RET,
                vm::CONST,
                register(2),
                register(1),
                vm::SRV,
                register(2),
                vm::RET,
            ],
            &[Variant::Integer(9), Variant::Integer(2)],
        );
        let mut machine = Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        assert!(
            op::discern_equals(&answer, &Variant::Integer(2)),
            "9 < 2 is false, so the jump is taken and the second constant stays"
        );
    }

    /// A constant, the comparison that reads its register and the jump that
    /// reads the flag are one instruction, and the constant is stored before the
    /// comparison runs: the register holds an octet, which the comparison cannot
    /// convert, and the stored constant is what it reads
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:898-970` and
    /// `:1244-1252`). The generator loads the bound into the comparison's right
    /// operand, so that is the register the constant is written to.
    #[test]
    fn a_fused_constant_comparison_and_jump_reads_the_stored_constant() {
        // if (9 < 9) %3 = #1 else %3 = #2, then answer %3: the octet the
        // second constant leaves in the right operand would raise if the
        // comparison read it.
        let code = code_of(
            &[
                vm::CONST,
                register(1),
                register(0),
                vm::CONST,
                register(2),
                register(1),
                vm::CONST,
                register(2),
                register(2),
                vm::CLT,
                register(1),
                register(2),
                vm::JNF,
                crate::vm::codegen::opcode::vm_code_addr(8),
                vm::CONST,
                register(3),
                register(3),
                vm::SRV,
                register(3),
                vm::RET,
                vm::CONST,
                register(3),
                register(4),
                vm::SRV,
                register(3),
                vm::RET,
            ],
            &[
                Variant::Integer(9),
                Variant::Octet(crate::vm::runtime::octet::Octet::from_slice(&[1])),
                Variant::Integer(9),
                Variant::Integer(1),
                Variant::Integer(2),
            ],
        );
        let mut machine = Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        assert!(
            op::discern_equals(&answer, &Variant::Integer(2)),
            "the constant was stored before the comparison read it, so the jump is taken"
        );
    }

    /// A step and the jump that ends the loop run as one instruction, and the
    /// loop counts to its bound
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:869-880` and
    /// `:952-970`).
    #[test]
    fn a_fused_step_and_jump_runs_the_counted_loop() {
        let code = code_of(
            &[
                vm::CONST,
                register(1),
                register(0),
                vm::CONST,
                register(2),
                register(1),
                vm::CLT,
                register(1),
                register(2),
                vm::JNF,
                crate::vm::codegen::opcode::vm_code_addr(6),
                vm::INC,
                register(1),
                vm::JMP,
                crate::vm::codegen::opcode::vm_code_addr(-10),
                vm::SRV,
                register(1),
                vm::RET,
            ],
            &[Variant::Integer(0), Variant::Integer(3)],
        );
        let mut machine = Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        assert!(
            op::discern_equals(&answer, &Variant::Integer(3)),
            "the fused step and jump ran the loop three times"
        );
    }

    /// The truth or falsity of a value and the jump that reads the flag run as
    /// one instruction, and their two halves set the flag each name
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:898-970`).
    #[test]
    fn a_fused_flag_and_jump_takes_the_branch_it_names() {
        for (flag, expected) in [(vm::TT, Variant::Integer(1)), (vm::TF, Variant::Integer(2))] {
            let code = code_of(
                &[
                    vm::CONST,
                    register(1),
                    register(0),
                    flag,
                    register(1),
                    vm::JNF,
                    crate::vm::codegen::opcode::vm_code_addr(8),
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
                &[
                    Variant::Integer(1),
                    Variant::Integer(1),
                    Variant::Integer(2),
                ],
            );
            let mut machine = Machine::new();
            let answer = machine.run(&code, None, &[]).expect("the stream runs");
            assert!(
                op::discern_equals(&answer, &expected),
                "the flag instruction set the flag its tag names"
            );
        }
    }

    /// The strict comparison tells apart what the plain one holds equal
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:908-918`).
    #[test]
    fn the_two_comparisons_disagree_where_the_kinds_differ() {
        let plain = code_of(
            &[
                vm::CONST,
                register(1),
                register(0),
                vm::CONST,
                register(2),
                register(1),
                vm::CEQ,
                register(1),
                register(2),
                vm::SETF,
                register(3),
                vm::SRV,
                register(3),
                vm::RET,
            ],
            &[Variant::Integer(0), Variant::Void],
        );
        let strict = code_of(
            &[
                vm::CONST,
                register(1),
                register(0),
                vm::CONST,
                register(2),
                register(1),
                vm::CDEQ,
                register(1),
                register(2),
                vm::SETF,
                register(3),
                vm::SRV,
                register(3),
                vm::RET,
            ],
            &[Variant::Integer(0), Variant::Void],
        );
        let mut machine = Machine::new();
        let plain = machine.run(&plain, None, &[]).expect("the stream runs");
        let strict = machine.run(&strict, None, &[]).expect("the stream runs");
        assert!(op::discern_equals(&plain, &Variant::Integer(1)));
        assert!(op::discern_equals(&strict, &Variant::Integer(0)));
    }

    /// The arithmetic on registers is the variant's operator
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1010-1043`).
    #[test]
    fn the_register_arithmetic_is_the_variants() {
        let code = code_of(
            &[
                vm::CONST,
                register(1),
                register(0),
                vm::CONST,
                register(2),
                register(1),
                vm::ADD,
                register(1),
                register(2),
                vm::SRV,
                register(1),
                vm::RET,
            ],
            &[Variant::Integer(2), Variant::Integer(3)],
        );
        let mut machine = Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        assert!(op::discern_equals(&answer, &Variant::Integer(5)));
    }

    /// The unsigned shift is the unsigned one, where the arithmetic shift keeps
    /// the sign (`reference/krkr2/cpp/core/tjs2/tjsVariant.cpp:958-963`).
    #[test]
    fn the_shift_instructions_are_the_right_shifts() {
        let shifted = |opcode: i32| {
            code_of(
                &[
                    vm::CONST,
                    register(1),
                    register(0),
                    vm::CONST,
                    register(2),
                    register(1),
                    opcode,
                    register(1),
                    register(2),
                    vm::SRV,
                    register(1),
                    vm::RET,
                ],
                &[Variant::Integer(-1), Variant::Integer(1)],
            )
        };
        let mut machine = Machine::new();
        let unsigned = machine
            .run(&shifted(vm::SR), None, &[])
            .expect("the stream runs");
        let arithmetic = machine
            .run(&shifted(vm::SAR), None, &[])
            .expect("the stream runs");
        assert!(op::discern_equals(
            &unsigned,
            &Variant::Integer(0x7fff_ffff_ffff_ffff)
        ));
        assert!(op::discern_equals(&arithmetic, &Variant::Integer(-1)));
    }

    /// The consecutive clear empties a run of registers, and it is one of the two
    /// instructions the generator cannot emit
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:893`, `:1388-1396`).
    #[test]
    fn the_consecutive_clear_executes() {
        let code = code_of(
            &[
                vm::CONST,
                register(1),
                register(0),
                vm::CCL,
                register(1),
                3,
                vm::SRV,
                register(3),
                vm::RET,
            ],
            &[Variant::Integer(5)],
        );
        let mut machine = Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        assert!(
            matches!(answer, Variant::Void),
            "the run is cleared before it is read"
        );
    }

    /// The compile instruction compiles the text its register holds and runs it
    /// in this machine, and the result register receives what the expression
    /// answered
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1129-1142`,
    /// `:2638-2658`).
    #[test]
    fn the_compile_instruction_runs_the_text_it_holds() {
        let code = code_of(
            &[
                vm::CONST,
                register(1),
                register(0),
                vm::EVAL,
                register(1),
                vm::SRV,
                register(1),
                vm::RET,
            ],
            &[Variant::String(TjsString::from("1 + 2"))],
        );
        let mut machine = Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        assert!(
            op::discern_equals(&answer, &Variant::Integer(3)),
            "the evaluated text answered three"
        );
    }

    /// The text runs in the frame's scope: a name the frame's receiver holds is
    /// the value the expression sees
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1130-1134`: the
    /// evaluation context is the frame's receiver).
    #[test]
    fn the_evaluated_text_sees_the_frame_receiver() {
        let receiver = Rc::new(CustomObject::new(Vec::new()));
        receiver
            .prop_set(
                &TjsString::from("x"),
                MemberFlags::ENSURE,
                &Variant::Integer(5),
                None,
            )
            .expect("the receiver holds the member");
        let handle: Rc<dyn Dispatch> = receiver;
        let code = code_of(
            &[
                vm::CONST,
                register(1),
                register(0),
                vm::EVAL,
                register(1),
                vm::SRV,
                register(1),
                vm::RET,
            ],
            &[Variant::String(TjsString::from("x + 1"))],
        );
        let mut machine = Machine::new();
        let answer = machine
            .run(&code, Some(handle), &[])
            .expect("the stream runs");
        assert!(
            op::discern_equals(&answer, &Variant::Integer(6)),
            "the receiver's member is five"
        );
    }

    /// A name the frame's receiver does not hold falls back to the machine's
    /// global object, which is the scope a frame's lookup continues into
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:670-683`).
    #[test]
    fn the_evaluated_text_falls_back_to_the_global_object() {
        let global = Rc::new(CustomObject::new([TjsString::from("global")]));
        global
            .prop_set(
                &TjsString::from("x"),
                MemberFlags::ENSURE,
                &Variant::Integer(9),
                None,
            )
            .expect("the global holds the member");
        let handle: Rc<dyn Dispatch> = global.clone();
        let code = code_of(
            &[
                vm::CONST,
                register(1),
                register(0),
                vm::EVAL,
                register(1),
                vm::SRV,
                register(1),
                vm::RET,
            ],
            &[Variant::String(TjsString::from("x + 1"))],
        );
        let mut machine = Machine::with_global(handle);
        let receiver = Rc::new(CustomObject::new(Vec::new())) as Rc<dyn Dispatch>;
        let answer = machine
            .run(&code, Some(receiver), &[])
            .expect("the stream runs");
        assert!(
            op::discern_equals(&answer, &Variant::Integer(10)),
            "the global's member is nine"
        );
    }

    /// The expression form keeps no result, so the register holds the text it
    /// read
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2638-2652`: the
    /// register is written only when the result is needed).
    #[test]
    fn the_expression_form_leaves_the_register_alone() {
        let code = code_of(
            &[
                vm::CONST,
                register(1),
                register(0),
                vm::EEXP,
                register(1),
                vm::SRV,
                register(1),
                vm::RET,
            ],
            &[Variant::String(TjsString::from("1 + 2"))],
        );
        let mut machine = Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        assert!(
            op::discern_equals(&answer, &Variant::String(TjsString::from("1 + 2"))),
            "the register still holds the text"
        );
    }

    /// A text that does not compile raises the front end's own failure, and the
    /// caller's protected region catches it like any other
    /// (`reference/krkr2/cpp/core/tjs2/tjsScriptBlock.cpp:441-443`: a compile
    /// failure throws the script's error).
    #[test]
    fn a_text_that_does_not_compile_raises() {
        let code = code_of(
            &[
                vm::ENTRY,
                crate::vm::codegen::opcode::vm_code_addr(11),
                register(1),
                vm::CONST,
                register(2),
                register(0),
                vm::EVAL,
                register(2),
                vm::SRV,
                register(2),
                vm::RET,
                vm::CONST,
                register(3),
                register(1),
                vm::SRV,
                register(3),
                vm::RET,
            ],
            &[Variant::String(TjsString::from("1 +")), Variant::Integer(7)],
        );
        let mut machine = Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the catch runs");
        assert!(
            op::discern_equals(&answer, &Variant::Integer(7)),
            "the catch's own value is the answer"
        );
    }

    /// A value the instruction cannot read as text raises, and the reason is the
    /// conversion's own
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2643`: the text is
    /// the value converted, and an octet has no conversion, `tjsVariant.cpp:434-436`).
    #[test]
    fn a_value_that_cannot_be_read_as_text_raises() {
        let code = code_of(
            &[
                vm::CONST,
                register(1),
                register(0),
                vm::EVAL,
                register(1),
                vm::RET,
            ],
            &[Variant::Octet(
                crate::vm::runtime::octet::Octet::from_slice(&[1]),
            )],
        );
        let mut machine = Machine::new();
        let answer = machine.run(&code, None, &[]);
        assert!(matches!(
            answer,
            Err(unwind) if unwind.fault() == Fault::Raised(Raise::Convert { to: "string" })
        ));
    }

    /// `typeof` answers the language's spellings
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2601-2637`).
    #[test]
    fn the_type_of_a_value_is_the_languages_spelling() {
        for (value, expected) in [
            (Variant::Void, "void"),
            (Variant::Integer(1), "Integer"),
            (Variant::Real(1.0), "Real"),
            (Variant::String(TjsString::from("x")), "String"),
        ] {
            let code = code_of(
                &[
                    vm::CONST,
                    register(1),
                    register(0),
                    vm::TYPEOF,
                    register(1),
                    vm::SRV,
                    register(1),
                    vm::RET,
                ],
                std::slice::from_ref(&value),
            );
            let mut machine = Machine::new();
            let answer = machine.run(&code, None, &[]).expect("the stream runs");
            assert!(
                op::discern_equals(&answer, &Variant::String(TjsString::from(expected))),
                "expected {expected}"
            );
        }
    }

    /// `int`, `real`, `string` and `octet` are the conversions the variant owns,
    /// and a conversion it refuses raises
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1094-1113`).
    #[test]
    fn the_conversion_instructions_convert_and_refuse() {
        let converted = |opcode: i32, value: Variant| {
            code_of(
                &[
                    vm::CONST,
                    register(1),
                    register(0),
                    opcode,
                    register(1),
                    vm::SRV,
                    register(1),
                    vm::RET,
                ],
                &[value],
            )
        };
        let mut machine = Machine::new();
        let integer = machine
            .run(&converted(vm::INT, Variant::Real(3.75)), None, &[])
            .expect("the stream runs");
        assert!(op::discern_equals(&integer, &Variant::Integer(3)));
        let text = machine
            .run(&converted(vm::STR, Variant::Integer(12)), None, &[])
            .expect("the stream runs");
        assert!(op::discern_equals(
            &text,
            &Variant::String(TjsString::from("12"))
        ));
        let refused = machine.run(
            &converted(
                vm::INT,
                Variant::Object(crate::vm::runtime::variant::Closure::null()),
            ),
            None,
            &[],
        );
        assert!(matches!(
            refused,
            Err(unwind) if matches!(unwind.fault(), Fault::Raised(Raise::Convert { .. }))
        ));
    }

    /// The property access reaches an object that is not there through the
    /// surface's own failure rather than a refusal, because the instruction
    /// executes: a register holding no object has no default member
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1468-1491`).
    #[test]
    fn the_property_object_access_executes_and_refuses_a_non_object() {
        let code = code_of(&[vm::SETP, register(1), register(0), vm::RET], &[]);
        let mut machine = Machine::new();
        let answer = machine.run(&code, None, &[]);
        // the register holds no object, so the surface refuses the conversion
        match answer {
            Err(unwind) if unwind.fault() == Fault::Raised(Raise::Convert { to: "Object" }) => {}
            other => panic!("expected a refused conversion, got {other:?}"),
        }
    }

    /// The hidden write is the other instruction the generator cannot emit, and a
    /// stream that carries it decodes it and creates a hidden member
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1186-1191`).
    #[test]
    fn the_hidden_write_decodes_and_writes() {
        assert_eq!(decode::length(&[vm::SPDEH, 0, 20, 40], 0), Ok(4));
        // %2 = a plain object, %3 = #5, then spdeh %2.#m, %3 and answer the
        // member's own value through a read that ignores the property. The
        // name operand of a direct form is a constant-area index, not a
        // register address.
        let object: Rc<dyn Dispatch> = Rc::new(CustomObject::new(Vec::new()));
        let code = Code {
            code: vec![
                vm::CONST,
                register(2),
                register(0),
                vm::CONST,
                register(3),
                register(1),
                vm::SPDEH,
                register(2),
                register(2),
                register(3),
                vm::GPDS,
                register(4),
                register(2),
                register(2),
                vm::SRV,
                register(4),
                vm::RET,
            ],
            data: vec![
                Variant::Object(crate::vm::runtime::variant::Closure::bound(object)),
                Variant::Integer(5),
                Variant::String(TjsString::from("m")),
            ],
            variable_reserve_count: 2,
            max_frame_count: 4,
            ..Code::default()
        }
        .decoded()
        .expect("the stream decodes");
        let mut machine = Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        assert!(op::discern_equals(&answer, &Variant::Integer(5)));
    }

    /// An empty block runs to the empty value rather than to a fault
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2645-2655`).
    #[test]
    fn an_empty_stream_answers_void() {
        let code = Code::default().decoded().expect("the stream decodes");
        let mut machine = Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        assert!(matches!(answer, Variant::Void));
    }

    /// A code stream that ends inside an instruction is refused when the block
    /// is built, so no instruction of it runs
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1300`).
    #[test]
    fn a_truncated_stream_is_refused() {
        let code = Code {
            code: vec![vm::CONST, register(1)],
            variable_reserve_count: 2,
            max_frame_count: 4,
            ..Code::default()
        };
        assert!(matches!(code.decoded(), Err(Fault::Truncated)));
    }

    /// A jump before the first instruction or past the last is refused when the
    /// block is built.
    #[test]
    fn a_jump_outside_the_stream_is_refused() {
        let out_of_stream = |distance: i32| {
            Code {
                code: vec![vm::JMP, crate::vm::codegen::opcode::vm_code_addr(distance)],
                variable_reserve_count: 2,
                max_frame_count: 4,
                ..Code::default()
            }
            .decoded()
        };
        assert!(matches!(out_of_stream(-4), Err(Fault::Broken(_))));
        assert!(matches!(out_of_stream(4), Err(Fault::Broken(_))));
    }

    /// A member operation in the closure form asks the object for the operator
    /// and, when the object does not serve it, reads the value's default member,
    /// applies the operation and writes the result back
    /// (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:224-252`; the form itself is
    /// `reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1686-1706`).
    #[test]
    fn a_closure_form_operation_reads_applies_and_writes_when_it_is_not_served() {
        let holder = Rc::new(DefaultMember::new(5));
        let object: Rc<dyn Dispatch> = holder.clone();
        let code = code_of(
            &[
                vm::CONST,
                register(1),
                register(0),
                vm::CONST,
                register(2),
                register(1),
                vm::ADD_P,
                register(3),
                register(1),
                register(2),
                vm::SRV,
                register(3),
                vm::RET,
            ],
            &[
                Variant::Object(Closure::new(Rc::clone(&object))),
                Variant::Integer(2),
            ],
        );
        let mut machine = Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        assert!(
            op::discern_equals(&answer, &Variant::Integer(7)),
            "the answer is the operated value"
        );
        assert_eq!(holder.value.get(), 7, "the default member holds the answer");
    }

    /// The step form of the closure reads, steps and writes the same way
    /// (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:224-252`; the form is
    /// `reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:975-1008`).
    #[test]
    fn a_closure_form_step_reads_steps_and_writes_when_it_is_not_served() {
        let holder = Rc::new(DefaultMember::new(5));
        let object: Rc<dyn Dispatch> = holder.clone();
        let code = code_of(
            &[
                vm::CONST,
                register(1),
                register(0),
                vm::INC_P,
                register(2),
                register(1),
                vm::SRV,
                register(2),
                vm::RET,
            ],
            &[Variant::Object(Closure::new(Rc::clone(&object)))],
        );
        let mut machine = Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        assert!(
            op::discern_equals(&answer, &Variant::Integer(6)),
            "the answer is the stepped value"
        );
        assert_eq!(holder.value.get(), 6, "the default member holds the answer");
    }

    /// The frame's receiver is reachable from the code
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:707`).
    #[test]
    fn the_receiver_is_the_frame_this() {
        let this: Rc<dyn Dispatch> = Rc::new(CustomObject::new(Vec::new()));
        let code = Code {
            code: vec![vm::SRV, register(-1), vm::RET],
            variable_reserve_count: 2,
            ..Code::default()
        }
        .decoded()
        .expect("the stream decodes");
        let mut machine = Machine::new();
        let answer = machine
            .run(&code, Some(this.clone()), &[])
            .expect("the stream runs");
        let Variant::Object(closure) = answer else {
            panic!("the answer is not an object");
        };
        let answer = closure.object().cloned().expect("an object");
        assert!(Rc::ptr_eq(&answer, &this));
    }

    /// A value that is not an object answers by its kind: one name per kind and
    /// `"Object"` for every kind but the empty value. An integer and a real are
    /// both `"Number"`, a text is `"String"`, an octet is `"Octet"`, and the
    /// `typeof` spellings `"Integer"` and `"Real"` name no instance
    /// (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1712-1756`).
    #[test]
    fn a_kind_answers_the_names_it_carries() {
        let number = TjsString::from("Number");
        let text_value = TjsString::from("String");
        let octet_name = TjsString::from("Octet");
        let object_name = TjsString::from("Object");
        let integer_name = TjsString::from("Integer");
        let real_name = TjsString::from("Real");
        let cases = [
            (Variant::Integer(1), &number),
            (Variant::Real(1.5), &number),
            (Variant::from("a"), &text_value),
            (
                Variant::Octet(crate::vm::runtime::octet::Octet::new()),
                &octet_name,
            ),
        ];
        for (value, kind) in cases {
            assert_eq!(instance_of(&value, kind), Ok(true), "the kind's own name");
            assert_eq!(
                instance_of(&value, &object_name),
                Ok(true),
                "every kind but the empty value is an Object"
            );
            assert_eq!(
                instance_of(&value, &integer_name),
                Ok(false),
                "a typeof spelling names no instance"
            );
            assert_eq!(
                instance_of(&value, &real_name),
                Ok(false),
                "a typeof spelling names no instance"
            );
        }
        assert_eq!(
            instance_of(&Variant::Integer(1), &text_value),
            Ok(false),
            "a number is no text"
        );
        assert_eq!(
            instance_of(&Variant::from("a"), &number),
            Ok(false),
            "a text is no number"
        );
        assert_eq!(
            instance_of(&Variant::Void, &object_name),
            Ok(false),
            "the empty value belongs to nothing, the object name included"
        );
        assert_eq!(
            instance_of(&Variant::Void, &TjsString::from("void")),
            Ok(false),
            "the empty value answers no typeof spelling either"
        );
    }
}
