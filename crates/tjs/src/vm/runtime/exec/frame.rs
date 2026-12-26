//! The frame: one call's register window, and the pages it comes from.
//!
//! The VM has no operand stack. Every context carries a frame size chosen at
//! compile time, and a call allocates that many values as one block, puts the
//! frame base `ra` inside it, and every instruction names registers as a byte
//! offset from `ra`. This module is that block and its layout.
//!
//! # The layout
//!
//! The window has `max_variable_count + variable_reserve_count + 1 +
//! max_frame_count` values, and `ra` sits at
//! `max_variable_count + variable_reserve_count` into it, so the block is
//! divided into a downward run and an upward one:
//!
//! | index | what it holds |
//! |---|---|
//! | `ra[0]` … `ra[max_frame_count]` | the temporaries; `ra[0]` is the discard register, and an operand address of `0` asks for no result |
//! | `ra[-1]` | `this` — the receiver the frame's members are read on |
//! | `ra[-2]` | the objthis-context: the receiver with the global object behind it, which is what a bare name is read through |
//! | `ra[-3]`, `ra[-4]`, … | the declared arguments, in order |
//! | `ra[-3-n]` and below | the local variables, `n` being the name space's index |
//!
//! The last two rows are one run of registers, not two. A declared argument joins
//! the local name space before it is stored, so name-space index `n` is the same
//! register whichever way the name arrived, and
//! `variable_reserve_count` — two for every context kind except a property
//! declaration, which reserves none — is what saves `ra[-1]` and `ra[-2]` from
//! being a local.
//!
//! # The block allocator
//!
//! A call's block is taken from a stack of pages and handed back when the call
//! returns, so a call that repeats reuses one allocation. A block at least as
//! large as a page is not pooled, because pooling it would hold the memory for
//! one call that may never happen again. A block's values are released when it
//! returns to the stack, so a pooled page does not keep an object alive and a
//! register the new call never writes holds the empty value.
//!
//! # The register access
//!
//! The run loop reads or writes a register between one and three times per
//! instruction, and each of those accesses names a slot the decoder resolved and
//! proved before the stream ran: the window it proves against is the block this
//! frame holds, so a bounds check per access repeats a proof that was already
//! made. [`Frame::slot`] and [`Registers`] read and write the block without the
//! check and carry the proof in their safety notes; the debug build keeps the
//! check, so a stream naming a register the block does not hold still fails where
//! the check is cheap.
#![allow(unsafe_code)]

use std::rc::Rc;

use super::Fault;
use super::decode;
use super::instruction::{Argument, Slot, Stream, Window};
use crate::vm::runtime::array::ArrayObject;
use crate::vm::runtime::object::{Dispatch, MemberFlags, ObjectError};
use crate::vm::runtime::string::TjsString;
use crate::vm::runtime::variant::{Closure, Variant};

/// The size of a pooled block, in variants.
///
/// A block at least this large is allocated for its own call and not pooled.
pub const PAGE: usize = 1024;

/// The executable code of one context: the stream, its constant area, and the
/// counts the frame is sized from.
///
/// The counts are the generator's, and the frame trusts them: a context that
/// names a register outside the window it declares is a defect in the stream,
/// and the frame refuses the call rather than reading outside the block.
#[derive(Clone, Debug)]
pub struct Code {
    /// The words of the code stream.
    pub code: Vec<i32>,
    /// The constant area a `CONST` instruction reads.
    pub data: Vec<Variant>,
    /// The greatest number of local variables the context held.
    pub max_variable_count: i32,
    /// The registers the context kind reserves for the receiver: two, or none
    /// for a property declaration.
    pub variable_reserve_count: i32,
    /// The greatest number of temporaries the context needs.
    pub max_frame_count: i32,
    /// The number of the function's declared arguments.
    pub func_decl_arg_count: i32,
    /// The base of the function's collapsed argument, or `-1` for none.
    pub func_decl_collapse_base: i32,
    /// The base of the function's unnamed argument array.
    pub func_decl_unnamed_arg_array_base: i32,
    /// The name of the context, for a message.
    pub name: String,
    /// The instructions the code stream decodes to.
    ///
    /// A context that is run must be decoded first: [`Self::decoded`] is the
    /// step that turns the words into instructions, and a context that never
    /// went through it runs nothing.
    pub stream: Stream,
}

/// A context with nothing declared.
///
/// The collapse base is `-1`, which is the value that names no collapse
/// argument: zero names a real base, the first declared argument, and a default
/// of zero would make every frame build an array nobody asked for.
impl Default for Code {
    fn default() -> Self {
        Self {
            code: Vec::new(),
            data: Vec::new(),
            max_variable_count: 0,
            variable_reserve_count: 0,
            max_frame_count: 0,
            func_decl_arg_count: 0,
            func_decl_collapse_base: -1,
            func_decl_unnamed_arg_array_base: 0,
            name: String::new(),
            stream: Stream::default(),
        }
    }
}

impl Code {
    /// The number of values one call of this context needs.
    ///
    /// A count outside the range a length can hold is refused: a context whose
    /// frame does not fit is a defect in the stream, and there is no substitute
    /// size to guess.
    #[inline(always)]
    pub fn block_len(&self) -> Result<usize, Fault> {
        let counts = [
            self.max_variable_count,
            self.variable_reserve_count,
            self.max_frame_count,
            self.func_decl_arg_count,
        ];
        for count in counts {
            if count < 0 {
                return Err(Fault::Broken("a frame count is negative"));
            }
        }
        let window = self
            .max_variable_count
            .checked_add(self.variable_reserve_count)
            .and_then(|sum| sum.checked_add(1))
            .and_then(|sum| sum.checked_add(self.max_frame_count))
            .ok_or(Fault::Broken("a frame does not fit a length"))?;
        usize::try_from(window).map_err(|_| Fault::Broken("a frame does not fit a length"))
    }

    /// The index of the frame base inside a block of [`Self::block_len`].
    #[inline(always)]
    pub fn frame_base(&self) -> Result<usize, Fault> {
        let base = self
            .max_variable_count
            .checked_add(self.variable_reserve_count)
            .ok_or(Fault::Broken("a frame does not fit a length"))?;
        usize::try_from(base).map_err(|_| Fault::Broken("a frame does not fit a length"))
    }

    /// A value of the constant area.
    ///
    /// The decoder resolved every constant operand against the area this code
    /// carries, so an index an instruction holds is one the area fills; a
    /// stream that names another never reaches the run loop.
    #[inline]
    pub fn value(&self, index: u32) -> &Variant {
        &self.data[index as usize]
    }

    /// The context with its code stream decoded into instructions.
    ///
    /// The register window is this context's own, so every register operand is
    /// resolved to a slot of the block the frame will be laid out in, and a
    /// register the window does not hold refuses the context instead of
    /// reaching the run loop.
    ///
    /// # Errors
    ///
    /// The failure the encoding names for the first defect in the stream; see
    /// [`Stream::decode`].
    pub fn decoded(mut self) -> Result<Self, Fault> {
        let base = i32::try_from(self.frame_base()?)
            .map_err(|_| Fault::Broken("a frame is larger than a register slot holds"))?;
        let len = i32::try_from(self.block_len()?)
            .map_err(|_| Fault::Broken("a frame is larger than a register slot holds"))?;
        self.stream = Stream::decode(&self.code, Window { base, len }, self.data.len())?;
        Ok(self)
    }

    /// The offset in the decoded stream where the instruction at the code
    /// area's word `word` begins.
    ///
    /// # Errors
    ///
    /// The failure of a word that is no instruction's start; see
    /// [`Stream::entry`].
    pub(crate) fn entry(&self, word: i32) -> Result<usize, Fault> {
        self.stream.entry(word)
    }
}

/// The pages a call's block comes from.
///
/// The page is the unit of reuse: a call of a pooled size takes the page the
/// previous call of that size gave back, so a call in a loop allocates once.
#[derive(Debug, Default)]
pub struct BlockStack {
    /// The pages that are free to be handed out, most recently returned last.
    pages: Vec<Vec<Variant>>,
    /// How many pages have ever been made, for the measurement.
    made: usize,
}

impl BlockStack {
    /// A stack with no page.
    pub fn new() -> Self {
        Self::default()
    }

    /// The number of pages the stack holds.
    pub fn pages(&self) -> usize {
        self.pages.len()
    }

    /// The number of pages that have ever been made.
    ///
    /// A call that repeats the same size makes one page and reuses it, which is
    /// what this counter proves.
    pub fn made(&self) -> usize {
        self.made
    }

    /// A block of `len` values, reusing a page when there is one.
    ///
    /// A block at least as large as a page is not pooled: it is made for its own
    /// call and dropped when the call returns.
    pub fn allocate(&mut self, len: usize) -> Vec<Variant> {
        if len >= PAGE {
            return vec![Variant::Void; len];
        }
        let mut block = match self.pages.pop() {
            Some(page) => page,
            None => {
                self.made += 1;
                Vec::with_capacity(PAGE)
            }
        };
        // A handed-back page holds only empty values. Only the length has to
        // be the one this call declares, so a page of another size grows or is
        // cut back, and a page of the same size costs nothing.
        if block.len() != len {
            block.resize(len, Variant::Void);
        }
        block
    }

    /// Releases the values a block held and takes it back, to be handed to the
    /// next call of a pooled size.
    ///
    /// Clearing before the page is kept is what drops the objects a finished
    /// call held, so a pooled page cannot keep a native instance alive.
    pub fn release(&mut self, mut block: Vec<Variant>) {
        if block.len() >= PAGE || block.capacity() < PAGE {
            return;
        }
        for value in &mut block {
            value.replace(Variant::Void);
        }
        self.pages.push(block);
    }
}

/// The objthis-context: the receiver a frame's own scope looks in, with the
/// global object behind it.
///
/// The two are one view, and a member the receiver does not hold is looked for
/// in the global object. Only a lookup that answers "no such member" falls
/// through; any other failure is the receiver's answer and travels unchanged.
/// The walk does not run when the two name one object, because that would look
/// twice in the same place.
pub struct ObjThisContext {
    /// The receiver the frame acts on.
    primary: Rc<dyn Dispatch>,
    /// The object the lookup continues into.
    fallback: Option<Rc<dyn Dispatch>>,
}

impl ObjThisContext {
    /// The view over `primary`, continuing into `fallback`.
    pub fn new(primary: Rc<dyn Dispatch>, fallback: Option<Rc<dyn Dispatch>>) -> Self {
        Self { primary, fallback }
    }

    /// The fallback, when it is a different object than the primary.
    fn second(&self) -> Option<&Rc<dyn Dispatch>> {
        match &self.fallback {
            Some(fallback) if !Rc::ptr_eq(fallback, &self.primary) => Some(fallback),
            _ => None,
        }
    }

    /// The receiver to pass to the primary: the caller's own when it named one,
    /// and otherwise the primary itself.
    fn receiver<'a>(&'a self, objthis: Option<&'a dyn Dispatch>) -> Option<&'a dyn Dispatch> {
        match objthis {
            Some(objthis) => Some(objthis),
            None => Some(self.primary.as_ref()),
        }
    }

    /// The receiver to pass to the fallback.
    fn second_receiver<'a>(
        &'a self,
        objthis: Option<&'a dyn Dispatch>,
        second: &'a Rc<dyn Dispatch>,
    ) -> Option<&'a dyn Dispatch> {
        match objthis {
            Some(objthis) => Some(objthis),
            None => Some(second.as_ref()),
        }
    }
}

impl Dispatch for ObjThisContext {
    fn object_id(&self) -> Option<u64> {
        self.primary.object_id()
    }

    fn prop_get(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        let answer = self.primary.prop_get(name, flags, self.receiver(objthis));
        match answer {
            Err(ObjectError::MemberNotFound) => match self.second() {
                Some(second) => second.prop_get(name, flags, self.second_receiver(objthis, second)),
                None => Err(ObjectError::MemberNotFound),
            },
            other => other,
        }
    }

    /// The view's member for a call, so a name the front object does not hold is
    /// still reached through the object behind it.
    fn func_member(
        &self,
        name: &TjsString,
        objthis: Option<&dyn Dispatch>,
    ) -> Option<Result<Variant, ObjectError>> {
        match self.primary.func_member(name, self.receiver(objthis)) {
            Some(Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist)) => self
                .second()
                .and_then(|second| second.func_member(name, self.second_receiver(objthis, second))),
            other => other,
        }
    }

    fn prop_set(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        let answer = self
            .primary
            .prop_set(name, flags, value, self.receiver(objthis));
        match answer {
            // A write the front object refuses because it must already hold the
            // name is one the scope chain still answers: the name lives on the
            // object behind it, and a bare assignment in a receiver's scope
            // reaches that object's member, not the receiver's.
            Err(error @ (ObjectError::MemberNotFound | ObjectError::MemberMustExist)) => {
                match self.second() {
                    Some(second) => {
                        second.prop_set(name, flags, value, self.second_receiver(objthis, second))
                    }
                    None => Err(error),
                }
            }
            other => other,
        }
    }

    fn delete_member(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        let answer = self
            .primary
            .delete_member(name, flags, self.receiver(objthis));
        match answer {
            Err(ObjectError::MemberNotFound) => match self.second() {
                Some(second) => {
                    second.delete_member(name, flags, self.second_receiver(objthis, second))
                }
                None => Err(ObjectError::MemberNotFound),
            },
            other => other,
        }
    }

    /// A member walk is not served.
    ///
    /// The view exists to look a name up, not to enumerate two objects as one,
    /// so a walk of it is not served.
    fn enum_members(
        &self,
        _flags: MemberFlags,
        _callback: &mut dyn FnMut(&TjsString, u32, &Variant) -> bool,
    ) -> Result<(), ObjectError> {
        Err(ObjectError::CallNotServed)
    }

    fn is_instance_of(
        &self,
        class: &TjsString,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<bool, ObjectError> {
        let answer = self.primary.is_instance_of(class, self.receiver(objthis));
        match answer {
            Err(ObjectError::MemberNotFound) => match self.second() {
                Some(second) => second.is_instance_of(class, self.second_receiver(objthis, second)),
                None => Err(ObjectError::MemberNotFound),
            },
            other => other,
        }
    }

    /// The view carries the primary's class names.
    fn class_names(&self) -> Vec<TjsString> {
        self.primary.class_names()
    }

    /// A name added to the view is added to the object it stands in front of.
    fn add_class_name(&self, name: &TjsString) -> Result<(), ObjectError> {
        self.primary.add_class_name(name)
    }

    /// The view is usable while the primary is.
    fn is_valid(&self) -> bool {
        self.primary.is_valid()
    }

    /// The view's handle is the object it stands in front of, so a function
    /// member read through it binds to that object.
    fn owned_handle(&self) -> Option<Rc<dyn Dispatch>> {
        self.primary.owned_handle()
    }

    /// An invalidation reaches the primary and nothing else.
    fn invalidate(&self) -> bool {
        self.primary.invalidate()
    }

    /// A view that stands in front of a context is the same call: the code a call
    /// runs is the primary's, and the name is looked up through the view, so an
    /// object behind the context answers a name the context does not hold.
    fn context(&self) -> Option<&super::ContextObject> {
        self.primary.context()
    }

    /// The view crosses as the object it stands in front of.
    fn engine_id(&self) -> Option<crate::Tjs2ValueId> {
        self.primary
            .engine_id()
            .or_else(|| self.second().and_then(|second| second.engine_id()))
    }

    /// A member the engine cannot hold is the primary's, then the fallback's.
    fn rust_member(&self, name: &TjsString) -> Option<Variant> {
        self.primary
            .rust_member(name)
            .or_else(|| self.second().and_then(|second| second.rust_member(name)))
    }

    fn func_call(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        let answer = self.primary.func_call(name, argv, self.receiver(objthis));
        match answer {
            Err(ObjectError::MemberNotFound) => match self.second() {
                Some(second) => second.func_call(name, argv, self.second_receiver(objthis, second)),
                None => Err(ObjectError::MemberNotFound),
            },
            other => other,
        }
    }

    fn create_new(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        let answer = self.primary.create_new(name, argv, self.receiver(objthis));
        match answer {
            Err(ObjectError::MemberNotFound) => match self.second() {
                Some(second) => {
                    second.create_new(name, argv, self.second_receiver(objthis, second))
                }
                None => Err(ObjectError::MemberNotFound),
            },
            other => other,
        }
    }

    fn operation(
        &self,
        op: &TjsString,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<bool, ObjectError> {
        let answer = self.primary.operation(op, value, self.receiver(objthis));
        match answer {
            Err(ObjectError::MemberNotFound) => match self.second() {
                Some(second) => second.operation(op, value, self.second_receiver(objthis, second)),
                None => Err(ObjectError::MemberNotFound),
            },
            other => other,
        }
    }

    fn prop_get_by_num(
        &self,
        index: i64,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        let answer = self
            .primary
            .prop_get_by_num(index, flags, self.receiver(objthis));
        match answer {
            Err(ObjectError::MemberNotFound) => match self.second() {
                Some(second) => {
                    second.prop_get_by_num(index, flags, self.second_receiver(objthis, second))
                }
                None => Err(ObjectError::MemberNotFound),
            },
            other => other,
        }
    }

    fn prop_set_by_num(
        &self,
        index: i64,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        let answer = self
            .primary
            .prop_set_by_num(index, flags, value, self.receiver(objthis));
        match answer {
            Err(ObjectError::MemberNotFound) => match self.second() {
                Some(second) => second.prop_set_by_num(
                    index,
                    flags,
                    value,
                    self.second_receiver(objthis, second),
                ),
                None => Err(ObjectError::MemberNotFound),
            },
            other => other,
        }
    }
}

impl std::fmt::Debug for ObjThisContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ObjThisContext")
            .field("primary", &Rc::as_ptr(&self.primary))
            .field("fallback", &self.second().map(Rc::as_ptr))
            .finish()
    }
}

/// The arguments a call hands the frame it enters.
///
/// A written list of registers is not gathered into a buffer: the values stay
/// where they lie in the caller's frame, and the window takes each one as it
/// lays it down, which is one copy per argument. The other two lists — the
/// caller's own, passed through unchanged, and the buffer a splice built — are
/// slices of values; a spliced list also records the caller register each value
/// came from, which is where a native member's writeback lands.
#[derive(Clone, Copy, Debug)]
pub enum Argv<'a> {
    /// The values where they lie.
    Values(&'a [Variant]),
    /// The caller's registers, named by the instruction's argument entries.
    Listed {
        /// The frame the registers belong to.
        frame: &'a Frame,
        /// The entries, each the register of one argument.
        entries: &'a [Argument],
    },
    /// A list a splice gathered, and the caller register each value came from.
    Spliced {
        /// The values, in the order the call hands them over.
        values: &'a [Variant],
        /// The register each value was read from, when it was read from one.
        origins: &'a [Option<Slot>],
    },
}

impl<'a> Argv<'a> {
    /// A list whose values lie elsewhere.
    pub fn values(values: &'a [Variant]) -> Self {
        Self::Values(values)
    }

    /// The registers the instruction's listed entries name.
    pub(super) fn listed(frame: &'a Frame, entries: &'a [Argument]) -> Self {
        Self::Listed { frame, entries }
    }

    /// The values a splice gathered, and where each of them came from.
    pub(super) fn spliced(values: &'a [Variant], origins: &'a [Option<Slot>]) -> Self {
        Self::Spliced { values, origins }
    }

    /// The number of arguments.
    pub fn len(&self) -> usize {
        match self {
            Self::Values(values) | Self::Spliced { values, .. } => values.len(),
            Self::Listed { entries, .. } => entries.len(),
        }
    }

    /// Whether the list holds no argument.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The value of the argument at `index`, or `None` when the list holds
    /// fewer than that.
    ///
    /// # Errors
    ///
    /// A listed entry that names no register, which a stream the decoder read
    /// cannot hold.
    pub fn get(&self, index: usize) -> Result<Option<&'a Variant>, Fault> {
        match *self {
            Self::Values(values) | Self::Spliced { values, .. } => Ok(values.get(index)),
            Self::Listed { frame, entries } => match entries.get(index) {
                None => Ok(None),
                Some(Argument::Value(slot)) => Ok(Some(frame.slot(*slot))),
                Some(Argument::Expand(_) | Argument::ExpandCaller) => {
                    Err(Fault::Broken("a listed argument is not a register"))
                }
            },
        }
    }

    /// The value of the argument at `index`, which the list holds.
    ///
    /// # Errors
    ///
    /// An index past the end of the list, and a listed entry that names no
    /// register.
    pub(super) fn at(&self, index: usize) -> Result<&'a Variant, Fault> {
        self.get(index)?.ok_or(Fault::Broken(
            "an argument is not the value its index names",
        ))
    }

    /// The caller register the argument at `index` was read from, when it names
    /// one.
    ///
    /// A list the call was handed names none: its values are what the caller
    /// received, and the registers behind them are not this call's to write.
    pub(super) fn origin(&self, index: usize) -> Option<Slot> {
        let slot = match *self {
            Self::Values(_) => None,
            Self::Spliced { origins, .. } => origins.get(index).copied().flatten(),
            Self::Listed { entries, .. } => match entries.get(index) {
                Some(Argument::Value(slot)) => Some(*slot),
                Some(Argument::Expand(_) | Argument::ExpandCaller) | None => None,
            },
        };
        // the discard register names no slot a call can write
        slot.filter(|slot| *slot != Slot::DISCARD)
    }

    /// The values as a slice, with a register list copied into `buffer` first.
    ///
    /// The object surfaces take the values themselves and not a view of a
    /// frame, so a call that reaches one gathers its register list. The list
    /// the machine keeps between calls is the buffer for it.
    ///
    /// # Errors
    ///
    /// A listed entry that names no register, which a stream the decoder read
    /// cannot hold.
    pub(super) fn gathered<'b>(&self, buffer: &'b mut Vec<Variant>) -> Result<&'b [Variant], Fault>
    where
        'a: 'b,
    {
        match *self {
            Self::Values(values) | Self::Spliced { values, .. } => Ok(values),
            Self::Listed { .. } => {
                buffer.clear();
                for index in 0..self.len() {
                    buffer.push(self.at(index)?.clone());
                }
                Ok(buffer)
            }
        }
    }
}

/// The registers of a frame, for a run loop that names many of them.
///
/// The block a frame lays out is never resized or moved while the stream runs,
/// so its base is the frame's for the whole call: a loop takes it once
/// ([`Frame::registers`]) and names its registers through it, instead of
/// reaching the block through the frame for every operand.
///
/// The invariants are the frame's: the slot was resolved against the frame's
/// window by the decoder, and the frame refused a block of another length. What
/// the type adds is that a value read through it is valid only until the frame
/// it came from is changed, which is how an instruction already reads one: it
/// clones the operand, or hands it to a rule that reads nothing else, before it
/// writes a register.
#[derive(Clone, Copy, Debug)]
pub(super) struct Registers {
    /// The first value of the block.
    base: *mut Variant,
    /// The number of values the block holds.
    len: usize,
}

impl Registers {
    /// The value a decoded slot names.
    #[inline(always)]
    pub(super) fn slot<'a>(self, slot: Slot) -> &'a Variant {
        debug_assert!(
            slot.index() < self.len,
            "a decoded slot names a register the block holds"
        );
        // SAFETY: the proof is `Frame::slot`'s — the decoder resolved every
        // register operand against the frame's own window and refused the stream
        // when one was outside it, and `Frame::new` refused a block whose length
        // is not the `block_len` that window was built from — and the block is
        // where the frame laid it out, because no instruction resizes it. The
        // caller reads the value before the frame changes.
        unsafe { &*self.base.add(slot.index()) }
    }

    /// The value a decoded slot names, for change.
    #[inline(always)]
    pub(super) fn slot_mut<'a>(self, slot: Slot) -> &'a mut Variant {
        debug_assert!(
            slot.index() < self.len,
            "a decoded slot names a register the block holds"
        );
        // SAFETY: the proof is `slot`'s, and `store` passes no place for the
        // discard value, so the index it reaches this with is one the block
        // holds.
        unsafe { &mut *self.base.add(slot.index()) }
    }

    /// Writes a decoded slot, and nothing when the instruction keeps no result.
    ///
    /// The value is either the one the instruction holds or the one it names
    /// elsewhere; [`Written`] is the one write either of them takes.
    #[inline(always)]
    pub(super) fn store(self, slot: Slot, value: impl Written) {
        if slot == Slot::DISCARD {
            value.discard();
            return;
        }
        // the slot writes the new value and then releases the value it held
        value.write(self.slot_mut(slot));
    }
}

/// The value a register write takes: the value the instruction holds, or the
/// value it names where that value lies.
///
/// An instruction that made its result writes the value it holds; one that
/// copies a register or a constant writes the value it named, and the register
/// takes a copy of it. Both end in [`Variant::replace`], which is the one write:
/// the value the register held is released there, and a copy a text, an octet or
/// an object takes is the increment of the handle it carries.
pub(super) trait Written {
    /// Writes the value into the register.
    fn write(self, place: &mut Variant);

    /// Releases the value when no register keeps the result.
    fn discard(self);
}

impl Written for Variant {
    #[inline(always)]
    fn write(self, place: &mut Variant) {
        place.replace(self);
    }

    #[inline(always)]
    fn discard(self) {
        // no register keeps the result, so the value the instruction made is
        // released here
        self.clear();
    }
}

impl Written for &Variant {
    #[inline(always)]
    fn write(self, place: &mut Variant) {
        // a value the instruction only named stays where it lies: the register
        // takes a copy of it
        place.replace(self.clone());
    }

    #[inline(always)]
    fn discard(self) {}
}

/// One call's register window.
///
/// The window borrows nothing: it owns its block, which the [`BlockStack`] takes
/// back when the call returns.
#[derive(Debug)]
pub struct Frame {
    /// The values of the window, in the order the block holds them.
    block: Vec<Variant>,
    /// The index of the frame base inside the block.
    base: usize,
    /// What a register below the window reads as when no caller filled it.
    absent: Variant,
}

impl Frame {
    /// The window for one call of `code`, with its receiver, its receiver's
    /// fallback, and the arguments the caller passed.
    ///
    /// The order is: place the base, build the objthis-context, set the
    /// receiver, clear the discard register, copy the declared arguments, and
    /// build the collapse array from the surplus ones.
    pub fn new(
        block: Vec<Variant>,
        code: &Code,
        receiver: Option<Rc<dyn Dispatch>>,
        fallback: Option<Rc<dyn Dispatch>>,
        argv: Argv<'_>,
    ) -> Result<Self, Fault> {
        Self::new_borrowed(block, code, receiver.as_ref(), fallback.as_ref(), argv)
    }

    /// Builds a frame window from borrowed receiver and fallback handles,
    /// avoiding handle-count churn when the pooled block already holds the
    /// same reserved registers.
    #[inline]
    pub(super) fn new_borrowed(
        mut block: Vec<Variant>,
        code: &Code,
        receiver: Option<&Rc<dyn Dispatch>>,
        fallback: Option<&Rc<dyn Dispatch>>,
        argv: Argv<'_>,
    ) -> Result<Self, Fault> {
        let base = code.frame_base()?;
        if block.len() != code.block_len()? || base >= block.len() {
            return Err(Fault::Broken("a block is not the size its code asks for"));
        }
        // ra[-2]: the objthis-context. Keep the existing slot value when the
        // reused page already carries the exact target object.
        if let Some(context_index) = base.checked_sub(2) {
            match (receiver, fallback) {
                (Some(receiver), Some(fallback)) if !Rc::ptr_eq(receiver, fallback) => {
                    let context: Rc<dyn Dispatch> = Rc::new(ObjThisContext::new(
                        Rc::clone(receiver),
                        Some(Rc::clone(fallback)),
                    ));
                    // The view carries no receiver of its own: a member operation
                    // on it hands the frame's receiver to it.
                    block[context_index].replace(Variant::Object(Closure::new(context)));
                }
                _ => {
                    let target = receiver.or(fallback);
                    if !holds_bound(&block[context_index], target) {
                        block[context_index].replace(object_or_null(target.map(Rc::clone)));
                    }
                }
            }
        }
        // ra[-1]: the receiver itself, bound to itself.
        if let Some(this_index) = base.checked_sub(1)
            && !holds_bound(&block[this_index], receiver)
        {
            block[this_index].replace(object_or_null(receiver.map(Rc::clone)));
        }
        // ra[0]: the discard register, cleared.
        if !matches!(block[base], Variant::Void) {
            block[base].replace(Variant::Void);
        }
        // The declared arguments, into ra[-3] downwards, the missing ones empty.
        let declared = usize::try_from(code.func_decl_arg_count)
            .map_err(|_| Fault::Broken("a declared argument count is negative"))?;
        for index in 0..declared {
            let value = argv.get(index)?;
            let Some(slot_index) = base.checked_sub(3 + index) else {
                continue;
            };
            match value {
                Some(Variant::Integer(n)) => block[slot_index].store_integer(*n),
                Some(Variant::Real(n)) => block[slot_index].store_real(*n),
                Some(other) => block[slot_index].replace(other.clone()),
                None => {
                    if !matches!(block[slot_index], Variant::Void) {
                        block[slot_index].replace(Variant::Void);
                    }
                }
            }
        }
        let mut frame = Self {
            block,
            base,
            absent: Variant::Void,
        };
        // the named collapse argument: an array of the surplus arguments
        if code.func_decl_collapse_base >= 0 {
            frame.build_collapse(code, argv)?;
        }
        Ok(frame)
    }

    /// Builds the array a named collapse argument receives.
    fn build_collapse(&mut self, code: &Code, argv: Argv<'_>) -> Result<(), Fault> {
        let index = usize::try_from(code.func_decl_collapse_base)
            .map_err(|_| Fault::Broken("a collapse base is negative"))?;
        let array = Rc::new(ArrayObject::new());
        for at in index..argv.len() {
            array
                .append(argv.at(at)?.clone())
                .map_err(|_| Fault::Broken("a collapse array does not fit a length"))?;
        }
        let handle = array as Rc<dyn Dispatch>;
        let index =
            i64::try_from(index).map_err(|_| Fault::Broken("a collapse base is too large"))?;
        let base = i64::try_from(self.base)
            .map_err(|_| Fault::Broken("a frame base does not fit an address"))?;
        self.put(base - 3 - index, Variant::Object(Closure::bound(handle)));
        Ok(())
    }

    /// Writes the register at a block index, tolerating the registers that
    /// belong to the caller.
    ///
    /// This is the frame setup's writer: an argument past the window's low end
    /// was the caller's to place, and a frame with no caller places nothing, so
    /// the register stays absent rather than the call failing.
    fn put(&mut self, index: i64, value: impl Written) {
        // a register below the base belongs to the caller, and a frame with no
        // caller places nothing, so the write is skipped rather than failed
        let Some(index) = usize::try_from(index).ok() else {
            return;
        };
        if let Some(cell) = self.block.get_mut(index) {
            value.write(cell);
        }
    }

    /// The block slot a register address names, when the window holds it.
    ///
    /// `Ok(None)` is a register below the frame base: those belong to the
    /// caller, which wrote the arguments into its own stack, so a frame with no
    /// caller has nothing there. A register above the window is a defect in the
    /// stream and is refused.
    fn locate(&self, address: i32) -> Result<Option<usize>, Fault> {
        // an instruction's address is an offset in bytes from the base register,
        // so a negative one names the caller's registers below it
        let offset = decode::register(address)?;
        let index = i64::try_from(self.base)
            .map_err(|_| Fault::Broken("a frame base does not fit an address"))?
            .checked_add(i64::from(offset))
            .ok_or(Fault::Broken("a register address is out of range"))?;
        if index < 0 {
            return Ok(None);
        }
        let index = usize::try_from(index).map_err(|_| Fault::RegisterOutOfWindow { address })?;
        if index >= self.block.len() {
            return Err(Fault::RegisterOutOfWindow { address });
        }
        Ok(Some(index))
    }

    /// The value a register address names.
    ///
    /// A register below the base reads as the absent value: no caller filled it,
    /// and reading it is not an error.
    pub fn reg(&self, address: i32) -> Result<&Variant, Fault> {
        match self.locate(address)? {
            Some(index) => self
                .block
                .get(index)
                .ok_or(Fault::RegisterOutOfWindow { address }),
            None => Ok(&self.absent),
        }
    }

    /// The value a register address names, for change.
    ///
    /// An instruction never writes below its own frame: the registers there are
    /// the caller's, so a write to one is a defect and is refused.
    pub fn reg_mut(&mut self, address: i32) -> Result<&mut Variant, Fault> {
        match self.locate(address)? {
            Some(index) => self
                .block
                .get_mut(index)
                .ok_or(Fault::RegisterOutOfWindow { address }),
            None => Err(Fault::RegisterOutOfWindow { address }),
        }
    }

    /// The value a decoded slot names.
    ///
    /// The slot came out of the decoder's own window, and the window is the
    /// block this frame holds, so a slot a read names is always inside it: a
    /// stream whose register a read cannot reach never decodes, and the discard
    /// register names no read.
    #[inline(always)]
    pub(super) fn slot(&self, slot: Slot) -> &Variant {
        debug_assert!(
            slot.index() < self.block.len(),
            "a decoded slot names a register the block holds"
        );
        // SAFETY: `Stream::decode` resolved every register operand against the
        // window `(base, len)` of its own context and refused the stream when one
        // was outside it, and `Frame::new` refused a block whose length is not the
        // `block_len` that window was built from, so `slot.index()` is below the
        // block's length. It is also never the discard value: the decoder writes
        // that only into an instruction's result register, which every arm passes
        // to `store` and no arm reads.
        unsafe { self.block.get_unchecked(slot.index()) }
    }

    /// The base of the register window, for a run loop that names many
    /// registers.
    ///
    /// The block is laid out once, before the stream runs, and no instruction
    /// resizes it, so its base is the frame's for the whole run.
    #[inline(always)]
    pub(super) fn registers(&mut self) -> Registers {
        Registers {
            base: self.block.as_mut_ptr(),
            len: self.block.len(),
        }
    }

    /// Writes a decoded slot, and nothing when the instruction keeps no result.
    #[inline(always)]
    pub(super) fn store(&mut self, slot: Slot, value: impl Written) {
        self.registers().store(slot, value);
    }

    /// The receiver the frame acts on, when it has one.
    pub fn receiver(&self) -> Option<Rc<dyn Dispatch>> {
        self.receiver_ref().cloned()
    }

    /// The receiver the frame acts on, borrowed from the frame.
    #[inline(always)]
    pub fn receiver_ref(&self) -> Option<&Rc<dyn Dispatch>> {
        let index = self.base.checked_sub(1)?;
        match self.block.get(index) {
            Some(Variant::Object(closure)) => closure.object(),
            _ => None,
        }
    }

    /// The objthis-context: what a bare name in this frame is read through.
    pub fn context(&self) -> Option<Rc<dyn Dispatch>> {
        match self.reg(REG_CONTEXT) {
            Ok(Variant::Object(closure)) => closure.object().cloned(),
            _ => None,
        }
    }

    /// The number of values in the window.
    pub fn len(&self) -> usize {
        self.block.len()
    }

    /// Whether the window holds no value.
    pub fn is_empty(&self) -> bool {
        self.block.is_empty()
    }

    /// The index of the frame base.
    pub fn base(&self) -> usize {
        self.base
    }

    /// The block, to be handed back to the [`BlockStack`].
    pub fn into_block(self) -> Vec<Variant> {
        self.block
    }

    /// Clears `count` slots from `start` upward.
    ///
    /// The consecutive clear, which the generator does not emit and a bytecode
    /// block can carry.
    pub(super) fn clear_run(&mut self, start: Slot, count: u32) -> Result<(), Fault> {
        let start = start.index();
        let end = start
            .checked_add(count as usize)
            .ok_or(Fault::Broken("a clear run is too long"))?;
        let run = self
            .block
            .get_mut(start..end)
            .ok_or(Fault::Broken("a clear run is outside the frame"))?;
        for value in run {
            value.replace(Variant::Void);
        }
        Ok(())
    }
}

/// The register address of the receiver.
pub const REG_THIS: i32 = -crate::vm::codegen::opcode::VARIANT_SIZE;

/// The register address of the objthis-context.
pub const REG_CONTEXT: i32 = -2 * crate::vm::codegen::opcode::VARIANT_SIZE;

/// The register address the `index`-th declared argument is stored at.
///
/// The first argument is at `ra[-3]`, so the argument's own register is
/// `-3 - index`.
pub fn address_of_argument(index: usize) -> Result<i32, Fault> {
    let index = i32::try_from(index)
        .map_err(|_| Fault::Broken("a declared argument count is too large"))?;
    index
        .checked_add(3)
        .and_then(|offset| offset.checked_neg())
        .and_then(|register| register.checked_mul(crate::vm::codegen::opcode::VARIANT_SIZE))
        .ok_or(Fault::Broken(
            "a declared argument register is out of range",
        ))
}

/// The object a handle names, or the null object when there is none.
fn object_or_null(handle: Option<Rc<dyn Dispatch>>) -> Variant {
    match handle {
        Some(handle) => Variant::Object(Closure::bound(handle)),
        None => Variant::Object(Closure::null()),
    }
}

/// Whether `cell` already holds `target` bound to itself (or null when `None`).
#[inline(always)]
fn holds_bound(cell: &Variant, target: Option<&Rc<dyn Dispatch>>) -> bool {
    let Variant::Object(closure) = cell else {
        return false;
    };
    match target {
        Some(target) => {
            let Some(object) = closure.object() else {
                return false;
            };
            let Some(objthis) = closure.objthis() else {
                return false;
            };
            Rc::ptr_eq(object, target) && Rc::ptr_eq(objthis, target)
        }
        None => closure.is_null(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::runtime::object::CustomObject;

    fn object() -> Rc<dyn Dispatch> {
        Rc::new(CustomObject::new(Vec::new()))
    }

    fn block_of(code: &Code) -> Vec<Variant> {
        vec![Variant::Void; code.block_len().expect("the frame fits")]
    }

    /// A context that names no local and no argument still has its receiver and
    /// its receiver's fallback, and the window is the four values the counts
    /// name: two reserved registers, the discard register and no temporary
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:653-657`).
    #[test]
    fn the_window_is_the_counts_and_the_base_sits_inside_it() {
        let code = Code {
            variable_reserve_count: 2,
            ..Code::default()
        }
        .decoded()
        .expect("the stream decodes");
        assert_eq!(code.block_len(), Ok(3));
        assert_eq!(code.frame_base(), Ok(2));
        let frame =
            Frame::new(block_of(&code), &code, None, None, Argv::values(&[])).expect("a frame");
        assert_eq!(frame.base(), 2);
        assert_eq!(frame.len(), 3);
    }

    /// The receiver is `ra[-1]` and the objthis-context is `ra[-2]`; with no
    /// object behind the receiver the two name it
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:659-707`).
    #[test]
    fn the_receiver_and_its_context_are_the_two_registers_below_the_base() {
        let code = Code {
            variable_reserve_count: 2,
            ..Code::default()
        }
        .decoded()
        .expect("the stream decodes");
        let this = object();
        let frame = Frame::new(
            block_of(&code),
            &code,
            Some(this.clone()),
            None,
            Argv::values(&[]),
        )
        .expect("a frame");
        assert!(matches!(frame.reg(REG_THIS), Ok(Variant::Object(_))));
        assert!(matches!(frame.reg(REG_CONTEXT), Ok(Variant::Object(_))));
        let receiver = frame.receiver().expect("a receiver");
        assert!(
            Rc::ptr_eq(&receiver, &this),
            "ra[-1] is the receiver itself"
        );
        let context = frame.context().expect("a context");
        assert!(
            Rc::ptr_eq(&context, &this),
            "ra[-2] is the receiver when no object stands behind it"
        );
        // %-3 is past the reserved pair on a context with no local, so it names
        // a register no caller filled: it reads as the absent value, and reading
        // it is not an error
        assert!(matches!(
            frame.reg(address_of_argument(0).expect("an address")),
            Ok(Variant::Void)
        ));
    }

    /// A receiver with an object behind it is reached through the view, so a
    /// member the receiver lacks is the object behind it's
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:659-707`).
    #[test]
    fn a_receiver_with_an_object_behind_it_is_a_view() {
        let code = Code {
            variable_reserve_count: 2,
            ..Code::default()
        }
        .decoded()
        .expect("the stream decodes");
        let this: Rc<dyn Dispatch> = Rc::new(CustomObject::new(Vec::new()));
        let global: Rc<dyn Dispatch> = Rc::new(CustomObject::new(Vec::new()));
        global
            .prop_set(
                &TjsString::from("g"),
                MemberFlags::ENSURE,
                &Variant::Integer(9),
                None,
            )
            .expect("the global member is stored");
        let frame = Frame::new(
            block_of(&code),
            &code,
            Some(this.clone()),
            Some(global),
            Argv::values(&[]),
        )
        .expect("a frame");
        let context = frame.context().expect("a context");
        assert!(
            !Rc::ptr_eq(&context, &this),
            "ra[-2] is a view of a receiver with an object behind it"
        );
        let found = context
            .prop_get(&TjsString::from("g"), MemberFlags::NONE, None)
            .expect("the object behind the receiver answers");
        assert!(matches!(found, Variant::Integer(9)));
    }

    /// The discard register is `ra[0]` and it is cleared
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:708`).
    #[test]
    fn the_discard_register_is_the_base_itself() {
        let code = Code {
            variable_reserve_count: 2,
            max_frame_count: 2,
            ..Code::default()
        }
        .decoded()
        .expect("the stream decodes");
        let frame =
            Frame::new(block_of(&code), &code, None, None, Argv::values(&[])).expect("a frame");
        assert!(matches!(frame.reg(0), Ok(Variant::Void)));
        // the window is the base and the temporaries above it: two registers of
        // reserve, the discard register and two temporaries - so a third
        // temporary is past the end
        assert!(matches!(
            frame.reg(60),
            Err(Fault::RegisterOutOfWindow { address: 60 })
        ));
    }

    /// The declared arguments go into `ra[-3]` downwards, the ones the caller did
    /// not pass are empty, and the surplus ones are dropped when the signature
    /// declares none to collapse them into
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:711-731`).
    #[test]
    fn the_declared_arguments_are_copied_downwards() {
        let code = Code {
            variable_reserve_count: 2,
            max_variable_count: 2,
            max_frame_count: 1,
            func_decl_arg_count: 2,
            ..Code::default()
        }
        .decoded()
        .expect("the stream decodes");
        let argv = [Variant::Integer(7)];
        let frame =
            Frame::new(block_of(&code), &code, None, None, Argv::values(&argv)).expect("a frame");
        assert!(matches!(
            frame.reg(address_of_argument(0).expect("an address")),
            Ok(Variant::Integer(7))
        ));
        assert!(
            matches!(
                frame.reg(address_of_argument(1).expect("an address")),
                Ok(Variant::Void)
            ),
            "an argument the caller did not pass is empty"
        );
        assert!(
            matches!(
                frame.reg(address_of_argument(2).expect("an address")),
                Ok(Variant::Void)
            ),
            "an argument below the window is the caller's, and no caller filled it"
        );
    }

    /// The named collapse argument receives an array of the surplus arguments
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:734-750`).
    #[test]
    fn the_collapse_argument_receives_the_surplus() {
        let code = Code {
            variable_reserve_count: 2,
            max_variable_count: 2,
            max_frame_count: 1,
            func_decl_arg_count: 1,
            func_decl_collapse_base: 1,
            ..Code::default()
        }
        .decoded()
        .expect("the stream decodes");
        let argv = [
            Variant::Integer(1),
            Variant::Integer(2),
            Variant::Integer(3),
        ];
        let frame =
            Frame::new(block_of(&code), &code, None, None, Argv::values(&argv)).expect("a frame");
        let collapse = frame
            .reg(address_of_argument(1).expect("an address"))
            .expect("the collapse register");
        let Variant::Object(closure) = collapse else {
            panic!("the collapse argument is not an object");
        };
        let array = closure.object().cloned().expect("an array");
        let length = array
            .prop_get(&TjsString::from("length"), MemberFlags::NONE, None)
            .expect("the array answers its length");
        assert!(
            matches!(length, Variant::Integer(2)),
            "the two surplus arguments"
        );
        let second = array
            .prop_get_by_num(1, MemberFlags::NONE, None)
            .expect("the second element");
        assert!(matches!(second, Variant::Integer(3)));
    }

    /// The block allocator grows one page and then reuses it, and a block at
    /// least as large as a page is not pooled
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:566-610`).
    #[test]
    fn the_block_allocator_grows_once_and_reuses() {
        let mut stack = BlockStack::new();
        assert_eq!(stack.pages(), 0);
        let first = stack.allocate(8);
        assert_eq!(first.len(), 8);
        assert_eq!(stack.made(), 1);
        stack.release(first);
        assert_eq!(stack.pages(), 1);
        let second = stack.allocate(8);
        assert_eq!(second.len(), 8);
        assert_eq!(stack.made(), 1, "the second call reused the page");
        stack.release(second);
        let big = stack.allocate(PAGE);
        assert_eq!(big.len(), PAGE);
        assert_eq!(stack.made(), 1, "a large block is not pooled");
        stack.release(big);
        assert_eq!(stack.pages(), 1, "and it is not kept");
    }

    /// A released block drops the values it held, so a page cannot keep an object
    /// alive.
    ///
    /// reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:530-545 clears the
    /// unused slots of the variant array stack, and
    /// reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:566-610 is the
    /// allocator whose page is reused.
    #[test]
    fn a_released_block_drops_its_values() {
        let mut stack = BlockStack::new();
        let mut block = stack.allocate(3);
        let object: Rc<dyn Dispatch> = Rc::new(CustomObject::new(Vec::new()));
        let held = Rc::downgrade(&object);
        block[1] = Variant::Object(Closure::bound(object));
        stack.release(block);
        assert!(
            held.upgrade().is_none(),
            "a released block drops the values it held"
        );
        let reused = stack.allocate(3);
        for value in &reused {
            assert!(matches!(value, Variant::Void));
        }
    }

    /// A register address outside the window is refused, never read.
    #[test]
    fn the_low_registers_are_absent_and_the_high_ones_are_refused() {
        let code = Code {
            variable_reserve_count: 2,
            max_frame_count: 0,
            ..Code::default()
        }
        .decoded()
        .expect("the stream decodes");
        let mut frame =
            Frame::new(block_of(&code), &code, None, None, Argv::values(&[])).expect("a frame");
        assert!(matches!(
            frame.reg(20),
            Err(Fault::RegisterOutOfWindow { address: 20 })
        ));
        assert!(
            matches!(frame.reg(-60), Ok(Variant::Void)),
            "below the base is the caller's, and no caller filled it"
        );
        assert!(matches!(frame.reg(3), Err(Fault::MisalignedRegister(3))));
        assert!(matches!(
            frame.reg_mut(-60),
            Err(Fault::RegisterOutOfWindow { address: -60 })
        ));
    }

    /// The consecutive clear empties the run it names
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1388-1396`).
    #[test]
    fn the_consecutive_clear_empties_a_run() {
        let code = Code {
            variable_reserve_count: 2,
            max_frame_count: 3,
            ..Code::default()
        }
        .decoded()
        .expect("the stream decodes");
        let mut frame =
            Frame::new(block_of(&code), &code, None, None, Argv::values(&[])).expect("a frame");
        frame
            .reg_mut(0)
            .expect("a register")
            .replace(Variant::Integer(1));
        frame
            .reg_mut(20)
            .expect("a register")
            .replace(Variant::Integer(2));
        frame
            .reg_mut(40)
            .expect("a register")
            .replace(Variant::Integer(3));
        let start = Slot::of(u16::try_from(frame.base()).expect("a frame base is a slot"));
        frame
            .clear_run(start, 3)
            .expect("the run is inside the window");
        assert!(matches!(frame.reg(0), Ok(Variant::Void)));
        assert!(matches!(frame.reg(20), Ok(Variant::Void)));
        assert!(matches!(frame.reg(40), Ok(Variant::Void)));
        assert!(
            frame.clear_run(start, 9).is_err(),
            "the run leaves the window"
        );
    }

    /// The objthis-context falls back to the global object on a member the
    /// receiver does not hold, and on nothing else
    /// (`crates/tjs/cpp/tjs2/tjsInterCodeExec.cpp:264-271`).
    #[test]
    fn the_context_falls_back_only_for_a_missing_member() {
        let this = Rc::new(CustomObject::new(Vec::new())) as Rc<dyn Dispatch>;
        let global = Rc::new(CustomObject::new(Vec::new())) as Rc<dyn Dispatch>;
        global
            .prop_set(
                &TjsString::from("g"),
                MemberFlags::ENSURE,
                &Variant::Integer(9),
                None,
            )
            .expect("the global member is stored");
        let context = ObjThisContext::new(this.clone(), Some(global.clone()));
        let found = context
            .prop_get(&TjsString::from("g"), MemberFlags::NONE, None)
            .expect("the fallback answers");
        assert!(matches!(found, Variant::Integer(9)));
        let missing = context.prop_get(&TjsString::from("nope"), MemberFlags::NONE, None);
        assert!(matches!(missing, Err(ObjectError::MemberNotFound)));
    }

    /// A name added to the view is added to the object the view stands in front
    /// of (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:237-238`,
    /// `OBJ1`).
    #[test]
    fn the_context_forwards_a_class_name_to_its_receiver() {
        let primary = Rc::new(CustomObject::new(Vec::new()));
        let handle: Rc<dyn Dispatch> = primary.clone();
        let context = ObjThisContext::new(handle, None);
        context
            .add_class_name(&TjsString::from("Added"))
            .expect("the name is added");
        assert_eq!(primary.class_names(), vec![TjsString::from("Added")]);
    }

    /// The context does not look twice in one object.
    #[test]
    fn the_context_does_not_fall_back_into_itself() {
        let this = Rc::new(CustomObject::new(Vec::new())) as Rc<dyn Dispatch>;
        let context = ObjThisContext::new(this.clone(), Some(this));
        assert!(context.second().is_none());
        assert!(matches!(
            context.prop_get(&TjsString::from("nope"), MemberFlags::NONE, None),
            Err(ObjectError::MemberNotFound)
        ));
    }

    /// The view a receiver with a global behind it builds carries no receiver
    /// of its own: the variant holds the proxy alone, while the fallback pair
    /// names the receiver and the global
    /// (`reference/krkr2/cpp/core/tjs2/tjsVariant.cpp:524-532`,
    /// `reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:659-672`).
    #[test]
    fn a_receiver_with_an_object_behind_it_stores_an_unbound_view() {
        let code = Code {
            variable_reserve_count: 2,
            ..Code::default()
        }
        .decoded()
        .expect("the stream decodes");
        let this: Rc<dyn Dispatch> = Rc::new(CustomObject::new(Vec::new()));
        let global: Rc<dyn Dispatch> = Rc::new(CustomObject::new(Vec::new()));
        let frame = Frame::new(
            block_of(&code),
            &code,
            Some(this),
            Some(global),
            Argv::values(&[]),
        )
        .expect("a frame");
        let Variant::Object(closure) = frame.reg(REG_CONTEXT).expect("a context") else {
            panic!("ra[-2] is not an object");
        };
        assert!(
            closure.object().is_some(),
            "ra[-2] holds the this-context view"
        );
        assert!(
            closure.objthis().is_none(),
            "the view carries no receiver of its own; a member operation on it passes the frame's receiver"
        );
    }

    /// A closure a member stores while its receiver is a this-context view keeps
    /// the object the view stands in front of as its receiver after the view is
    /// gone: the view is not the receiver the function belongs to.
    #[test]
    fn a_member_stored_with_a_view_receiver_binds_the_object_behind_it() {
        let holder = Rc::new(CustomObject::new(Vec::new()));
        holder.set_self(&holder);
        let holder_handle: Rc<dyn Dispatch> = holder.clone();
        let global: Rc<dyn Dispatch> = Rc::new(CustomObject::new(Vec::new()));
        let view: Rc<dyn Dispatch> = Rc::new(ObjThisContext::new(
            holder_handle.clone(),
            Some(global.clone()),
        ));
        let stored = Variant::Object(Closure::bound(view));
        holder
            .define_member(&TjsString::from("m"), &stored, None)
            .expect("the member is stored");
        let read = holder
            .prop_get(&TjsString::from("m"), MemberFlags::NONE, None)
            .expect("the member is read");
        let Variant::Object(closure) = read else {
            panic!("the member is not an object");
        };
        assert!(closure.object().is_some());
        assert!(
            closure
                .objthis()
                .is_some_and(|receiver| Rc::ptr_eq(&receiver, &holder_handle)),
            "the receiver is the object behind the view, not the view"
        );
    }

    /// A member walk of the view is not served
    /// (`crates/tjs/cpp/tjs2/tjsInterCodeExec.cpp:328-331`).
    #[test]
    fn the_context_does_not_enumerate() {
        let this = Rc::new(CustomObject::new(Vec::new())) as Rc<dyn Dispatch>;
        let context = ObjThisContext::new(this, None);
        let answer = context.enum_members(MemberFlags::NONE, &mut |_, _, _| true);
        assert_eq!(answer, Err(ObjectError::CallNotServed));
    }
}
