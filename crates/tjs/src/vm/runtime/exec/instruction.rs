//! The decoded instruction stream: the instructions a context runs, encoded as
//! bytes with their operands resolved.
//!
//! The code stream is words: an opcode, then operands that are a byte offset
//! into a frame, an offset into a constant area, or a distance to a code
//! position. Every one of them is converted once, when the block is built, into
//! what the arm that runs the instruction needs:
//!
//! | operand | in the stream | here |
//! |---|---|---|
//! | a register | a byte offset from the frame base | a `u16` slot of the frame's block |
//! | a constant | a byte offset into the constant area | a `u32` index into it |
//! | a jump | a distance in code words | a distance in decoded bytes |
//! | an argument list | a count and a tail of registers | a range of one table |
//!
//! The run loop then walks a slice of bytes with a plain position: no address is
//! scaled, no alignment is checked and no operand is proved in range per
//! instruction, because the conversion either produced an in-range value or
//! refused the stream.
//!
//! # Why bytes and not a structure per instruction
//!
//! An instruction is decoded once and run many times, so what the loop walks is
//! a compact encoding: one tag byte, then the operands that tag names, the
//! instructions an executed script spends its time in first. A step of the loop
//! reads a few bytes of one cache line instead of a structure of forty, and the
//! operand a tag names sits in the same line as the tag that named it.
//!
//! The tags, their names and their lengths are one list ([`tag`]). A call is the
//! one instruction whose operands are wider than the stream should carry (a
//! name, an argument range and a code position), so it carries an index into a
//! table of calls beside the stream instead.
//!
//! # What the conversion refuses
//!
//! A word that is not an opcode, a stream that ends inside an instruction, a
//! register outside the frame's window, a constant outside the constant area, a
//! jump outside the stream, an argument flag that is not one, a frame larger than
//! a register slot holds, a member instruction whose flags are not ones the
//! encoding carries, and an instruction whose encoded length is not the one its
//! tag names — each is a defect in the stream and is refused with the failure the
//! encoding names for it. A script cannot reach this: its text compiles into a
//! stream that is in range by construction, and a stream that is not is refused
//! rather than run.

use super::Fault;
use super::decode::{self, Operator, PropertyForm};
use crate::vm::codegen::opcode::vm;
use crate::vm::runtime::cache::MemberSite;
use crate::vm::runtime::object::MemberFlags;

/// A register, as a slot of the frame's block.
///
/// The block index is what the frame indexes with, so the register's byte
/// offset, its alignment and the frame base are spent here and not per
/// instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot(u16);

impl Slot {
    /// The slot an instruction keeps no result in.
    pub const DISCARD: Self = Self(u16::MAX);

    /// The greatest number of values a frame may hold.
    ///
    /// A slot is a `u16` and [`Self::DISCARD`] is the largest value one carries,
    /// so a block of this many values still has a slot for every register and a
    /// value that names none: an index of 65 535 is the discard register. A
    /// stream whose window is larger is refused rather than truncated.
    pub const LIMIT: i32 = u16::MAX as i32;

    /// A slot of the given block index.
    pub(super) fn of(index: u16) -> Self {
        Self(index)
    }

    /// The block index.
    #[inline]
    pub(super) fn index(self) -> usize {
        usize::from(self.0)
    }

    /// The encoded slot: the block index, or the value that names none.
    fn code(self) -> u16 {
        self.0
    }
}

/// Where a member's name comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Name {
    /// The constant area.
    Constant(u32),
    /// A register.
    Register(Slot),
    /// Nowhere: no member is named, and the value itself is the property.
    None,
}

/// Which way a member instruction names its member.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// The name is a constant-area slot.
    Direct,
    /// The name is the value of a register.
    Indirect,
}

/// One entry of an argument list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Argument {
    /// The value the register holds.
    Value(Slot),
    /// The elements of the array the register holds.
    Expand(Slot),
    /// The caller's arguments from the signature's spread base onward.
    ExpandCaller,
}

/// The arguments one call hands its callee.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arguments {
    /// The caller's own list, unchanged.
    Caller,
    /// Entries of the list table, each the value of its register.
    Listed {
        /// The first entry.
        start: u32,
        /// How many entries there are.
        count: u32,
    },
    /// Entries of the list table, each spliced as its flag says.
    Expanded {
        /// The first entry.
        start: u32,
        /// How many entries there are.
        count: u32,
    },
}

/// What one instruction does, and what it does it to.
///
/// This is the decoder's own description, and it is what the encoder walks: the
/// run loop reads the encoded form ([`tag`]), not this. The fields are the ones
/// the arm reads, in the order it reads them, already resolved: a [`Slot`]
/// indexes the frame's block, a `u32` constant is an index into the constant
/// area, a `usize` target is an index into the instruction list the encoder
/// writes, and an [`Arguments`] is a range of the argument table.
#[derive(Clone, Copy, Debug)]
pub enum Op {
    /// Nothing to do.
    Nop,
    /// A place a debugger breaks at.
    Debugger,
    /// `%d = #v`
    Const {
        /// The result register.
        dst: Slot,
        /// The constant-area index.
        value: u32,
    },
    /// `%d = %s`
    Copy {
        /// The result register.
        dst: Slot,
        /// The source register.
        source: Slot,
    },
    /// `%d = void`
    Clear {
        /// The register to clear.
        dst: Slot,
    },
    /// `%d = void` for `count` registers upward.
    ClearRun {
        /// The first register.
        start: Slot,
        /// How many registers.
        count: u32,
    },
    /// The condition flag takes the value's truth.
    Truth {
        /// The value's register.
        source: Slot,
    },
    /// The condition flag takes the value's falsity.
    Falsity {
        /// The value's register.
        source: Slot,
    },
    /// `%l == %r`
    Equal {
        /// The left operand.
        left: Slot,
        /// The right operand.
        right: Slot,
    },
    /// `%l === %r`
    DiscernEqual {
        /// The left operand.
        left: Slot,
        /// The right operand.
        right: Slot,
    },
    /// `%l < %r`
    Less {
        /// The left operand.
        left: Slot,
        /// The right operand.
        right: Slot,
    },
    /// `%l > %r`
    Greater {
        /// The left operand.
        left: Slot,
        /// The right operand.
        right: Slot,
    },
    /// `%d = flag`
    StoreFlag {
        /// The result register.
        dst: Slot,
    },
    /// `%d = !flag`
    StoreNotFlag {
        /// The result register.
        dst: Slot,
    },
    /// `!flag`
    NotFlag,
    /// `%t = !%t`
    LogicalNot {
        /// The register the value is in and the result goes to.
        target: Slot,
    },
    /// `%t = ~%t`
    Complement {
        /// The register the value is in and the result goes to.
        target: Slot,
    },
    /// `%t = -%t`
    Negate {
        /// The register the value is in and the result goes to.
        target: Slot,
    },
    /// `%t = int %t`
    ToInteger {
        /// The register the value is in and the result goes to.
        target: Slot,
    },
    /// `%t = real %t`
    ToReal {
        /// The register the value is in and the result goes to.
        target: Slot,
    },
    /// `%t = string %t`
    ToString {
        /// The register the value is in and the result goes to.
        target: Slot,
    },
    /// `%t = octet %t`
    ToOctet {
        /// The register the value is in and the result goes to.
        target: Slot,
    },
    /// `%t = +%t`
    ToNumber {
        /// The register the value is in and the result goes to.
        target: Slot,
    },
    /// `%t = the character code of %t`
    CharacterCode {
        /// The register the value is in and the result goes to.
        target: Slot,
    },
    /// `%t = the character a code names`
    Character {
        /// The register the value is in and the result goes to.
        target: Slot,
    },
    /// `%t = typeof %t`
    TypeOf {
        /// The register the value is in and the result goes to.
        target: Slot,
    },
    /// `%t = %t instanceof %c`
    InstanceOf {
        /// The register the value is in and the result goes to.
        target: Slot,
        /// The register the class name is in.
        class: Slot,
    },
    /// `%t = %t.valid = false`
    Invalidate {
        /// The register the value is in and the result goes to.
        target: Slot,
    },
    /// `%t = %t.valid`
    IsValid {
        /// The register the value is in and the result goes to.
        target: Slot,
    },
    /// Jump to an instruction of the stream.
    Jump {
        /// The instruction index.
        target: usize,
    },
    /// Jump when the condition flag is set.
    JumpIfFlag {
        /// The instruction index.
        target: usize,
    },
    /// Jump when the condition flag is clear.
    JumpIfNotFlag {
        /// The instruction index.
        target: usize,
    },
    /// The result takes the value.
    Result {
        /// The value's register.
        source: Slot,
    },
    /// Answer the result.
    Return,
    /// Leave the innermost open protected region.
    ExitProtected,
    /// Compile and run the script text a register holds.
    Evaluate {
        /// The register the text is in, and the result goes to.
        text: Slot,
        /// Whether the value the text produced is kept.
        keep: bool,
        /// The instruction's code position, for a trace.
        at: u32,
    },
    /// `%t++` on a register.
    StepReg {
        /// Whether the step is up.
        up: bool,
        /// The register the value is in and the result goes to.
        target: Slot,
    },
    /// `%t++` on a member.
    StepMember {
        /// Whether the step is up.
        up: bool,
        /// The way the member is named.
        form: PropertyForm,
        /// The result register.
        target: Slot,
        /// The register the object is in.
        object: Slot,
        /// The member's name.
        name: Name,
    },
    /// A compound assignment on a register.
    OperateReg {
        /// The operator.
        operator: Operator,
        /// The register the result goes to, and the left operand is in.
        target: Slot,
        /// The register the right operand is in.
        source: Slot,
    },
    /// A compound assignment on a member.
    OperateMember {
        /// The operator.
        operator: Operator,
        /// The way the member is named.
        form: PropertyForm,
        /// The result register.
        target: Slot,
        /// The register the object is in.
        object: Slot,
        /// The member's name.
        name: Name,
        /// The register the right operand is in.
        parameter: Slot,
    },
    /// `%d = %o[@k]` and its indirect form.
    ReadMember {
        /// The way the member is named.
        form: Form,
        /// The flags the read carries.
        flags: MemberFlags,
        /// The result register.
        dst: Slot,
        /// The register the object is in.
        object: Slot,
        /// The member's name.
        name: Name,
    },
    /// `%o[@k] = %v` and its indirect form.
    WriteMember {
        /// The way the member is named.
        form: Form,
        /// The flags the write carries.
        flags: MemberFlags,
        /// The register the object is in.
        object: Slot,
        /// The member's name.
        name: Name,
        /// The register the value is in.
        value: Slot,
    },
    /// `%d = delete %o[@k]` and its indirect form.
    DeleteMember {
        /// The way the member is named.
        form: Form,
        /// The result register, or none.
        dst: Slot,
        /// The register the object is in.
        object: Slot,
        /// The member's name.
        name: Name,
    },
    /// `%d = typeof %o[@k]` and its indirect form.
    TypeOfMember {
        /// The way the member is named.
        form: Form,
        /// The flags the read carries.
        flags: MemberFlags,
        /// The result register.
        dst: Slot,
        /// The register the object is in.
        object: Slot,
        /// The member's name.
        name: Name,
    },
    /// `%d = *%o`: a read through a property object.
    ReadProperty {
        /// The result register.
        dst: Slot,
        /// The register the property object is in.
        object: Slot,
    },
    /// `*%o = %v`: a write through a property object.
    WriteProperty {
        /// The register the property object is in.
        object: Slot,
        /// The register the value is in.
        value: Slot,
    },
    /// A call or a construction.
    Call(Call),
    /// `%d = global`
    Global {
        /// The result register.
        dst: Slot,
    },
    /// `%t` with the receiver taken from another register.
    ChangeThis {
        /// The register the object is in and the result goes to.
        target: Slot,
        /// The register the new receiver is in.
        receiver: Slot,
    },
    /// Publish the context's members onto the frame's receiver.
    PublishMembers,
    /// `%t.addClassName(%n)`
    AddClassName {
        /// The register the object is in.
        target: Slot,
        /// The register the name is in.
        name: Slot,
    },
    /// Open a protected region: a failure inside it resumes at the entry's
    /// target with the value in the entry's register.
    Enter(Protected),
    /// Throw the value a register holds.
    Throw {
        /// The register the value is in.
        value: Slot,
        /// The instruction's code position, for a trace.
        at: u32,
    },
    /// `%d = %s` followed by `%d op= %o`, as one instruction.
    ///
    /// The copy runs first, so the register the operator reads is the one the
    /// copy wrote, whichever registers the two halves share.
    CopyOperateReg {
        /// The register the copy writes, and the operator's left operand.
        dst: Slot,
        /// The register the copy reads.
        source: Slot,
        /// The operator.
        operator: Operator,
        /// The register the operator's right operand is in.
        operand: Slot,
    },
    /// `%l < %r` followed by the jump that reads the flag it set, as one
    /// instruction.
    LessJumpIfNotFlag {
        /// The left operand.
        left: Slot,
        /// The right operand.
        right: Slot,
        /// The instruction index the flag's falsity jumps to.
        target: usize,
    },
    /// `%d = #v` followed by `%l < %r` one of whose operands is `%d`, as one
    /// instruction.
    ///
    /// The constant is stored before the comparison runs, so the register the
    /// comparison reads is the one the store wrote, whichever operand it is.
    ConstLess {
        /// The register the constant is stored in.
        dst: Slot,
        /// The constant-area index.
        value: u32,
        /// The left operand.
        left: Slot,
        /// The right operand.
        right: Slot,
    },
    /// `%t++` followed by the jump that ends a loop, as one instruction.
    StepRegJump {
        /// Whether the step is up.
        up: bool,
        /// The register the value is in and the result goes to.
        register: Slot,
        /// The instruction index the jump goes to.
        target: usize,
    },
    /// `Truth` or `Falsity` followed by the jump that reads the flag it set, as
    /// one instruction.
    FlagJumpIfNotFlag {
        /// Whether the flag takes the value's truth rather than its falsity.
        truth: bool,
        /// The value's register.
        source: Slot,
        /// The instruction index the flag's falsity jumps to.
        target: usize,
    },
    /// `%d = #v`, `%l < %r` one of whose operands is `%d`, and the jump that
    /// reads the flag, as one instruction.
    ///
    /// The constant is stored before the comparison runs, so the register the
    /// comparison reads is the one the store wrote, whichever operand it is.
    ConstLessJumpIfNotFlag {
        /// The register the constant is stored in.
        dst: Slot,
        /// The constant-area index.
        value: u32,
        /// The left operand.
        left: Slot,
        /// The right operand.
        right: Slot,
        /// The instruction index the flag's falsity jumps to.
        target: usize,
    },
    /// `%tmp = %src`, `%tmp op= %rhs`, `%out = %tmp` as one instruction for the
    /// hot arithmetic operators.
    CopyOpCopy {
        /// The temporary register written first.
        tmp: Slot,
        /// The final destination register.
        out: Slot,
        /// The left operand register.
        source: Slot,
        /// The operator (`Add`, `Sub`, `Mul`, or `Mod`).
        operator: Operator,
        /// The right operand register.
        operand: Slot,
    },
    /// `%c = #v`, `%dst = %src`, `%dst op= %c` as one instruction.
    ConstCopyOp {
        /// The register the constant is stored in.
        const_dst: Slot,
        /// The constant-area index.
        value: u32,
        /// The result register.
        dst: Slot,
        /// The left operand register.
        source: Slot,
        /// The operator (`Add`, `Sub`, `Mul`, or `Mod`).
        operator: Operator,
    },
    /// `%c = #v`, `%tmp = %src`, `%tmp op= %c`, `%out = %tmp` as one instruction.
    ConstCopyOpCopy {
        /// The register the constant is stored in.
        const_dst: Slot,
        /// The constant-area index.
        value: u32,
        /// The temporary register.
        tmp: Slot,
        /// The final destination register.
        out: Slot,
        /// The left operand register.
        source: Slot,
        /// The operator (`Add` or `Sub`).
        operator: Operator,
    },
    /// `%dst = #v`, `%dst += %src`, `%out = %dst` as one instruction.
    ConstAddCopy {
        /// The register holding the constant and intermediate sum.
        dst: Slot,
        /// The constant-area index.
        value: u32,
        /// The right operand register.
        source: Slot,
        /// The final destination register.
        out: Slot,
    },
    /// `%d = #v`, a comparison (`<`, `>`, `==`) with optional flag inversion,
    /// and a conditional jump as one instruction.
    ConstCmpJump {
        /// Packed comparison mode (`kind | invert<<2 | jump_on<<3 | const_is_left<<4`).
        mode: u8,
        /// The register the constant is stored in.
        dst: Slot,
        /// The constant-area index.
        value: u32,
        /// The non-constant register operand.
        other: Slot,
        /// The instruction index the jump lands on.
        target: usize,
    },
    /// A comparison (`<`, `>`, `==`) with optional flag inversion and a
    /// conditional jump as one instruction.
    CmpJump {
        /// Packed comparison mode (`kind | invert<<2 | jump_on<<3`).
        mode: u8,
        /// The left operand.
        left: Slot,
        /// The right operand.
        right: Slot,
        /// The instruction index the jump lands on.
        target: usize,
    },
}

impl Op {
    /// The instruction this one jumps to, when it jumps.
    ///
    /// A protected region's target is one: nothing jumps there, but the entry
    /// names an instruction, and an instruction is what the stream must still
    /// start one at.
    fn target(&self) -> Option<usize> {
        match self {
            Self::Jump { target }
            | Self::JumpIfFlag { target }
            | Self::JumpIfNotFlag { target }
            | Self::LessJumpIfNotFlag { target, .. }
            | Self::StepRegJump { target, .. }
            | Self::FlagJumpIfNotFlag { target, .. }
            | Self::ConstLessJumpIfNotFlag { target, .. }
            | Self::ConstCmpJump { target, .. }
            | Self::CmpJump { target, .. } => Some(*target),
            Self::Enter(entry) => Some(entry.target),
            _ => None,
        }
    }

    /// Points the instruction at the instruction the fused list puts it at.
    fn relink(&mut self, map: &[usize]) {
        match self {
            Self::Jump { target }
            | Self::JumpIfFlag { target }
            | Self::JumpIfNotFlag { target }
            | Self::LessJumpIfNotFlag { target, .. }
            | Self::StepRegJump { target, .. }
            | Self::FlagJumpIfNotFlag { target, .. }
            | Self::ConstLessJumpIfNotFlag { target, .. }
            | Self::ConstCmpJump { target, .. }
            | Self::CmpJump { target, .. } => *target = map[*target],
            Self::Enter(entry) => entry.target = map[entry.target],
            _ => {}
        }
    }
}

/// The operands of a call instruction.
#[derive(Clone, Copy, Debug)]
pub struct Call {
    /// Whether the call constructs.
    pub construct: bool,
    /// The member the call names, when it names one.
    pub named: Name,
    /// The result register, or none.
    pub result: Slot,
    /// The register the callee is in.
    pub callee: Slot,
    /// The arguments it hands over.
    pub arguments: Arguments,
    /// The instruction's code position, for a trace.
    pub at: u32,
}

/// The operands of a protected region.
#[derive(Clone, Copy, Debug)]
pub struct Protected {
    /// The stream position the catch's body starts at.
    pub target: usize,
    /// The register the failure is handed to.
    pub register: Slot,
}

/// The tags the decoder writes, by the instruction they introduce.
///
/// The families occupy a run of tags whose low bits are the operand the family
/// varies on — a form, a flag — so the arm that runs one reads the operand back
/// out of the tag instead of out of the stream, and the encoder writes the tag
/// from the operand.
pub mod tag {
    use super::Form;
    use super::decode::PropertyForm;
    use crate::vm::runtime::object::MemberFlags;

    /// The instruction tags: the byte that names an instruction, its name, the
    /// constant that carries its length, and that length.
    ///
    /// The list is the encoding: a tag's position is its value, its name is what
    /// a message and a counter call it, and its length is how many bytes the tag
    /// and its operands take. The list is dense and ordered, which the macro
    /// checks at compile time — a tag is an index into [`SIZES`] and into the
    /// counters, and a gap would shift one of them.
    ///
    /// The order is the frequency the instructions run at: the register copy,
    /// the compound assignment, the constant load and the compare-and-jump of a
    /// loop head come first; the instruction a script runs once (an evaluate, a
    /// throw) comes after them.
    macro_rules! tags {
        ($($value:literal $name:ident $length:ident $label:literal $size:literal),* $(,)?) => {
            $(
                #[doc = concat!("The tag of ", $label, ".")]
                pub const $name: u8 = $value;
            )*
            $(
                #[doc = concat!("The encoded length of ", $label, ", its tag included.")]
                pub const $length: usize = $size;
            )*
            /// The number of instruction tags.
            pub const COUNT: usize = <[()]>::len(&[$({ let _ = $name; }),*]);
            /// The name of each tag, in tag order: what the operation counters
            /// report and what a message spells.
            #[cfg(feature = "op-count")]
            pub const NAMES: [&str; COUNT] = [$($label),*];
            /// The length of each tag's instruction, by tag value: what the
            /// decoder checks the bytes it wrote against. A byte that introduces
            /// no instruction is zero and is never read.
            pub const SIZES: [u8; 256] = {
                let mut table = [0u8; 256];
                $(table[$name as usize] = $size;)*
                table
            };
            const _: () = {
                let mut expected = 0u8;
                $(
                    assert!($name == expected, "the instruction tags are dense and in order");
                    expected += 1;
                )*
            };
        };
    }

    tags![
        // the loop: a copy, a compound assignment, a constant load, a comparison,
        // the flag jump after it and the step of a counted loop
        0  COPY             SIZE_COPY              "Copy"                     5,
        1  OPERATEREG       SIZE_OPERATEREG        "OperateReg"               6,
        2  CONST            SIZE_CONST             "Const"                    7,
        3  JNF              SIZE_JNF               "JumpIfNotFlag"            3,
        4  LESS             SIZE_LESS              "Less"                     5,
        5  EQUAL            SIZE_EQUAL             "Equal"                    5,
        6  STEPREG_UP       SIZE_STEPREG_UP        "StepRegUp"                3,
        7  STEPREG_DOWN     SIZE_STEPREG_DOWN      "StepRegDown"              3,
        8  JMP              SIZE_JMP               "Jump"                     3,
        9  JF               SIZE_JF                "JumpIfFlag"               3,
        10 GREATER          SIZE_GREATER           "Greater"                  5,
        11 DISCRETEQUAL     SIZE_DISCRETEQUAL      "DiscernEqual"             5,
        // the condition flag
        12 TRUTH            SIZE_TRUTH             "Truth"                    3,
        13 FALSITY          SIZE_FALSITY           "Falsity"                  3,
        14 CLEAR            SIZE_CLEAR             "Clear"                    3,
        15 STORE_FLAG       SIZE_STORE_FLAG        "StoreFlag"                3,
        16 STORE_NOT_FLAG   SIZE_STORE_NOT_FLAG    "StoreNotFlag"             3,
        17 NOT_FLAG         SIZE_NOT_FLAG          "NotFlag"                  1,
        // the result and the return
        18 RESULT           SIZE_RESULT            "Result"                   3,
        19 RETURN           SIZE_RETURN            "Return"                   1,
        20 NOP              SIZE_NOP               "Nop"                      1,
        21 DEBUGGER         SIZE_DEBUGGER          "Debugger"                 1,
        // the single-operand operators
        22 LOGICAL_NOT      SIZE_LOGICAL_NOT       "LogicalNot"               3,
        23 COMPLEMENT       SIZE_COMPLEMENT        "Complement"               3,
        24 NEGATE           SIZE_NEGATE            "Negate"                   3,
        25 TO_NUMBER        SIZE_TO_NUMBER         "ToNumber"                 3,
        26 CHARACTER_CODE   SIZE_CHARACTER_CODE    "CharacterCode"            3,
        27 CHARACTER        SIZE_CHARACTER         "Character"                3,
        28 TO_INTEGER       SIZE_TO_INTEGER        "ToInteger"                3,
        29 TO_REAL          SIZE_TO_REAL           "ToReal"                   3,
        30 TO_STRING        SIZE_TO_STRING         "ToString"                 3,
        31 TO_OCTET         SIZE_TO_OCTET          "ToOctet"                  3,
        32 TYPE_OF          SIZE_TYPE_OF           "TypeOf"                   3,
        33 INSTANCE_OF      SIZE_INSTANCE_OF       "InstanceOf"               5,
        34 INVALIDATE       SIZE_INVALIDATE        "Invalidate"               3,
        35 IS_VALID         SIZE_IS_VALID          "IsValid"                  3,
        36 CLEAR_RUN        SIZE_CLEAR_RUN         "ClearRun"                 7,
        // a member read: the low bit is the read's flags and the bit
        // above it the form, the direct form in the low half of each pair; the
        // trailing index names the instruction's own member site
        37 READMEMBER_D     SIZE_READMEMBER_D      "ReadMemberDirect"         11,
        38 READMEMBER_DI    SIZE_READMEMBER_DI     "ReadMemberDirectIgnore"   11,
        39 READMEMBER_I     SIZE_READMEMBER_I      "ReadMemberIndirect"       11,
        40 READMEMBER_II    SIZE_READMEMBER_II     "ReadMemberIndirectIgnore" 11,
        // a member write: the two low bits are the flags it carries and
        // the bit above them its form, so one form's four flag sets are a run;
        // the trailing index names the instruction's own member site
        41 WRITEMEMBER_D    SIZE_WRITEMEMBER_D     "WriteMemberDirect"        11,
        42 WRITEMEMBER_DE   SIZE_WRITEMEMBER_DE    "WriteMemberDirectEnsure"  11,
        43 WRITEMEMBER_DEH  SIZE_WRITEMEMBER_DEH   "WriteMemberDirectHidden"  11,
        44 WRITEMEMBER_DEI  SIZE_WRITEMEMBER_DEI   "WriteMemberDirectIgnore"  11,
        45 WRITEMEMBER_I    SIZE_WRITEMEMBER_I     "WriteMemberIndirect"      11,
        46 WRITEMEMBER_IE   SIZE_WRITEMEMBER_IE    "WriteMemberIndirectEnsure" 11,
        47 WRITEMEMBER_IEH  SIZE_WRITEMEMBER_IEH   "WriteMemberIndirectHidden" 11,
        48 WRITEMEMBER_IEI  SIZE_WRITEMEMBER_IEI   "WriteMemberIndirectIgnore" 11,
        // the other member instructions: the low bit is the form
        49 DELETEMEMBER_D   SIZE_DELETEMEMBER_D    "DeleteMemberDirect"       9,
        50 DELETEMEMBER_I   SIZE_DELETEMEMBER_I    "DeleteMemberIndirect"     9,
        51 TYPEOFMEMBER_D   SIZE_TYPEOFMEMBER_D    "TypeOfMemberDirect"       9,
        52 TYPEOFMEMBER_I   SIZE_TYPEOFMEMBER_I    "TypeOfMemberIndirect"     9,
        53 READPROPERTY     SIZE_READPROPERTY      "ReadProperty"             5,
        54 WRITEPROPERTY    SIZE_WRITEPROPERTY     "WriteProperty"            5,
        // a step on a member: the low bit is the direction and the two
        // above it the form
        55 STEPMEMBER_DU    SIZE_STEPMEMBER_DU     "StepMemberDirectUp"       9,
        56 STEPMEMBER_DD    SIZE_STEPMEMBER_DD     "StepMemberDirectDown"     9,
        57 STEPMEMBER_IU    SIZE_STEPMEMBER_IU     "StepMemberIndirectUp"     9,
        58 STEPMEMBER_ID    SIZE_STEPMEMBER_ID     "StepMemberIndirectDown"   9,
        59 STEPMEMBER_CU    SIZE_STEPMEMBER_CU     "StepMemberClosureUp"      9,
        60 STEPMEMBER_CD    SIZE_STEPMEMBER_CD     "StepMemberClosureDown"    9,
        // a compound assignment on a member, one tag per form
        61 OPERATEMEMBER_D  SIZE_OPERATEMEMBER_D   "OperateMemberDirect"      12,
        62 OPERATEMEMBER_I  SIZE_OPERATEMEMBER_I   "OperateMemberIndirect"    12,
        63 OPERATEMEMBER_C  SIZE_OPERATEMEMBER_C   "OperateMemberClosure"     12,
        // the context instructions
        64 GLOBAL           SIZE_GLOBAL            "Global"                   3,
        65 CHANGE_THIS      SIZE_CHANGE_THIS       "ChangeThis"               5,
        66 PUBLISH_MEMBERS  SIZE_PUBLISH_MEMBERS   "PublishMembers"           1,
        67 ADD_CLASS_NAME   SIZE_ADD_CLASS_NAME    "AddClassName"             5,
        // the exception instructions
        68 ENTER            SIZE_ENTER             "Enter"                    5,
        69 THROW            SIZE_THROW             "Throw"                    7,
        70 EXIT_PROTECTED   SIZE_EXIT_PROTECTED    "ExitProtected"            1,
        // the compile instructions
        71 EVALUATE         SIZE_EVALUATE          "Evaluate"                 7,
        72 EVALUATE_DISCARD SIZE_EVALUATE_DISCARD  "EvaluateDiscard"          7,
        // the escape: a call keeps its operands in the table beside the stream
        73 CALL             SIZE_CALL              "Call"                     3,
        // the wide forms: a jump whose distance does not fit a `i16`, and
        // the entry that opens a region the same way
        74 JMP_WIDE         SIZE_JMP_WIDE          "JumpWide"                 5,
        75 JF_WIDE          SIZE_JF_WIDE           "JumpIfFlagWide"           5,
        76 JNF_WIDE         SIZE_JNF_WIDE          "JumpIfNotFlagWide"        5,
        77 ENTER_WIDE       SIZE_ENTER_WIDE        "EnterWide"                7,
        // the pairs a compiled loop head runs as one instruction each, and the
        // wide forms of the fused jumps
        78 COPY_OPERATEREG  SIZE_COPY_OPERATEREG   "CopyOperateReg"           8,
        79 LESS_JNF         SIZE_LESS_JNF          "LessJumpIfNotFlag"        7,
        80 LESS_JNF_WIDE    SIZE_LESS_JNF_WIDE     "LessJumpIfNotFlagWide"    9,
        81 CONST_LESS       SIZE_CONST_LESS        "ConstLess"                11,
        82 CONST_LESS_JNF   SIZE_CONST_LESS_JNF    "ConstLessJumpIfNotFlag"   13,
        83 CONST_LESS_JNF_WIDE SIZE_CONST_LESS_JNF_WIDE "ConstLessJumpIfNotFlagWide" 15,
        // a step and the jump that ends the loop: the low bit is the
        // direction and the bit above it the distance's width
        84 STEPREG_UP_JMP   SIZE_STEPREG_UP_JMP    "StepRegUpJump"            5,
        85 STEPREG_DOWN_JMP SIZE_STEPREG_DOWN_JMP  "StepRegDownJump"          5,
        86 STEPREG_UP_JMP_WIDE SIZE_STEPREG_UP_JMP_WIDE "StepRegUpJumpWide"    7,
        87 STEPREG_DOWN_JMP_WIDE SIZE_STEPREG_DOWN_JMP_WIDE "StepRegDownJumpWide" 7,
        // a flag and the jump that reads it: the low bit is the flag's value
        // and the bit above it the distance's width
        88 TRUTH_JNF        SIZE_TRUTH_JNF         "TruthJumpIfNotFlag"       5,
        89 FALSITY_JNF      SIZE_FALSITY_JNF       "FalsityJumpIfNotFlag"     5,
        90 TRUTH_JNF_WIDE   SIZE_TRUTH_JNF_WIDE    "TruthJumpIfNotFlagWide"   7,
        91 FALSITY_JNF_WIDE SIZE_FALSITY_JNF_WIDE  "FalsityJumpIfNotFlagWide" 7,
        // fused three-address arithmetic and copy
        92 COPY_ADD_COPY    SIZE_COPY_ADD_COPY     "CopyAddCopy"              9,
        93 COPY_SUB_COPY    SIZE_COPY_SUB_COPY     "CopySubCopy"              9,
        94 COPY_MUL_COPY    SIZE_COPY_MUL_COPY     "CopyMulCopy"              9,
        95 COPY_MOD_COPY    SIZE_COPY_MOD_COPY     "CopyModCopy"              9,
        // fused constant + copy + arithmetic
        96 CONST_COPY_ADD   SIZE_CONST_COPY_ADD    "ConstCopyAdd"            11,
        97 CONST_COPY_SUB   SIZE_CONST_COPY_SUB    "ConstCopySub"            11,
        98 CONST_COPY_MUL   SIZE_CONST_COPY_MUL    "ConstCopyMul"            11,
        99 CONST_COPY_MOD   SIZE_CONST_COPY_MOD    "ConstCopyMod"            11,
        // fused constant + copy + add/sub + copy
        100 CONST_COPY_ADD_COPY SIZE_CONST_COPY_ADD_COPY "ConstCopyAddCopy"  13,
        101 CONST_COPY_SUB_COPY SIZE_CONST_COPY_SUB_COPY "ConstCopySubCopy"  13,
        // fused constant + add + copy
        102 CONST_ADD_COPY  SIZE_CONST_ADD_COPY    "ConstAddCopy"            11,
        // fused comparison + optional invert + conditional jump
        103 CONST_CMP_JMP   SIZE_CONST_CMP_JMP     "ConstCmpJump"            12,
        104 CONST_CMP_JMP_WIDE SIZE_CONST_CMP_JMP_WIDE "ConstCmpJumpWide"    14,
        105 CMP_JMP         SIZE_CMP_JMP           "CmpJump"                  8,
        106 CMP_JMP_WIDE    SIZE_CMP_JMP_WIDE      "CmpJumpWide"             10,
        // sentinel appended after the last instruction so the dispatch loop
        // detects stream end without per-instruction slice bounds checks
        107 END_STREAM      SIZE_END_STREAM        "EndStream"                1,
    ];

    // a family's tags are a run whose width is the packing its encoder uses, so
    // the last tag's value is the first's plus the codes the packing spans
    const _: () = assert!(
        READMEMBER_D + 3 == READMEMBER_II,
        "a read is two forms of two flag sets"
    );
    const _: () = assert!(
        WRITEMEMBER_D + 7 == WRITEMEMBER_IEI,
        "a write is two forms of four flag sets"
    );
    const _: () = assert!(DELETEMEMBER_D + 1 == DELETEMEMBER_I);
    const _: () = assert!(TYPEOFMEMBER_D + 1 == TYPEOFMEMBER_I);
    const _: () = assert!(
        STEPMEMBER_DU + 5 == STEPMEMBER_CD,
        "a step is three forms of two directions"
    );
    const _: () = assert!(OPERATEMEMBER_D + 2 == OPERATEMEMBER_C);
    const _: () = assert!(
        STEPREG_UP_JMP + 3 == STEPREG_DOWN_JMP_WIDE,
        "a step-and-jump is two directions of two widths"
    );
    const _: () = assert!(
        TRUTH_JNF + 3 == FALSITY_JNF_WIDE,
        "a flag-and-jump is two flag values of two widths"
    );

    // a family's tags share a length, because the arm that runs the family
    // advances the position past whichever of them it read
    const _: () = assert!(SIZE_READMEMBER_D == SIZE_READMEMBER_II);
    const _: () = assert!(SIZE_READMEMBER_D == SIZE_READMEMBER_DI);
    const _: () = assert!(SIZE_READMEMBER_D == SIZE_READMEMBER_I);
    const _: () = assert!(SIZE_WRITEMEMBER_D == SIZE_WRITEMEMBER_IEI);
    const _: () = assert!(SIZE_WRITEMEMBER_D == SIZE_WRITEMEMBER_DE);
    const _: () = assert!(SIZE_WRITEMEMBER_D == SIZE_WRITEMEMBER_DEH);
    const _: () = assert!(SIZE_WRITEMEMBER_D == SIZE_WRITEMEMBER_DEI);
    const _: () = assert!(SIZE_WRITEMEMBER_D == SIZE_WRITEMEMBER_I);
    const _: () = assert!(SIZE_WRITEMEMBER_D == SIZE_WRITEMEMBER_IE);
    const _: () = assert!(SIZE_WRITEMEMBER_D == SIZE_WRITEMEMBER_IEH);
    const _: () = assert!(SIZE_DELETEMEMBER_D == SIZE_DELETEMEMBER_I);
    const _: () = assert!(SIZE_TYPEOFMEMBER_D == SIZE_TYPEOFMEMBER_I);
    const _: () = assert!(SIZE_STEPMEMBER_DU == SIZE_STEPMEMBER_CD);
    const _: () = assert!(SIZE_STEPMEMBER_DU == SIZE_STEPMEMBER_DD);
    const _: () = assert!(SIZE_STEPMEMBER_DU == SIZE_STEPMEMBER_IU);
    const _: () = assert!(SIZE_STEPMEMBER_DU == SIZE_STEPMEMBER_ID);
    const _: () = assert!(SIZE_STEPMEMBER_DU == SIZE_STEPMEMBER_CU);
    const _: () = assert!(SIZE_OPERATEMEMBER_D == SIZE_OPERATEMEMBER_C);
    const _: () = assert!(SIZE_OPERATEMEMBER_D == SIZE_OPERATEMEMBER_I);
    const _: () = assert!(SIZE_STEPREG_UP_JMP == SIZE_STEPREG_DOWN_JMP);
    const _: () = assert!(SIZE_STEPREG_UP_JMP_WIDE == SIZE_STEPREG_DOWN_JMP_WIDE);
    const _: () = assert!(SIZE_TRUTH_JNF == SIZE_FALSITY_JNF);
    const _: () = assert!(SIZE_TRUTH_JNF_WIDE == SIZE_FALSITY_JNF_WIDE);
    const _: () = assert!(SIZE_STEPREG_UP_JMP < SIZE_STEPREG_UP + SIZE_JMP);
    const _: () = assert!(SIZE_TRUTH_JNF < SIZE_TRUTH + SIZE_JNF);
    const _: () = assert!(SIZE_CONST_LESS_JNF < SIZE_CONST_LESS + SIZE_JNF);

    /// The flags a member read's code names.
    pub fn read_member_flags_of(code: u8) -> MemberFlags {
        if code & 1 == 0 {
            MemberFlags::NONE
        } else {
            MemberFlags::IGNORE_PROPERTY
        }
    }

    /// The form a member read's code names: the bit above the flags bit.
    pub fn read_member_form_of(code: u8) -> Form {
        if code & 2 == 0 {
            Form::Direct
        } else {
            Form::Indirect
        }
    }

    /// The flags a member write's code names: the low two bits.
    pub fn write_member_flags_of(code: u8) -> MemberFlags {
        match code & 3 {
            0 => MemberFlags::NONE,
            1 => MemberFlags::ENSURE,
            2 => MemberFlags::ENSURE | MemberFlags::HIDDEN,
            _ => MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY,
        }
    }

    /// The form a member write's code names: the bit above the flags.
    pub fn write_member_form_of(code: u8) -> Form {
        if code & 4 == 0 {
            Form::Direct
        } else {
            Form::Indirect
        }
    }

    /// The form a form index names: the direct form is zero, the indirect one
    /// next and the closure form last.
    pub fn form_of(index: u8) -> PropertyForm {
        match index {
            0 => PropertyForm::Direct,
            1 => PropertyForm::Indirect,
            _ => PropertyForm::Closure,
        }
    }

    /// The form index a form names, for the two instructions whose tag carries
    /// it.
    pub fn form_index(form: PropertyForm) -> u8 {
        match form {
            PropertyForm::Direct | PropertyForm::Plain => 0,
            PropertyForm::Indirect => 1,
            PropertyForm::Closure => 2,
        }
    }
}

/// The register window a stream's register operands are resolved against.
#[derive(Clone, Copy, Debug)]
pub struct Window {
    /// The block index of the frame base.
    pub base: i32,
    /// The number of values in the block.
    pub len: i32,
}

/// One jump the encoder wrote, and what it needs once the layout is known.
#[derive(Clone, Copy, Debug)]
struct Jump {
    /// The byte position of the distance operand.
    operand: usize,
    /// The byte position the instruction ends at.
    end: usize,
    /// The instruction index the jump lands on.
    target: usize,
    /// Whether the distance is a `i32` rather than a `i16`.
    wide: bool,
}

/// An instruction the decoder has resolved and the encoder has not written.
#[derive(Clone, Copy, Debug)]
struct Planned {
    /// What it does.
    op: Op,
}

/// The decoded stream of one code area.
///
/// An argument list lives in a table of its own rather than in the instruction,
/// because it has as many entries as the call has arguments: the instruction
/// carries the range and the table the entries. A call's operands live in a
/// second table for the same reason: they are wider than the stream should
/// carry. A member read names its [`MemberSite`] by an index in a third table,
/// which the decoder fills one entry per read as it encodes them.
#[derive(Clone, Debug, Default)]
pub struct Stream {
    /// The instructions, in the order they run: a tag byte and its operands.
    bytes: Vec<u8>,
    /// Every argument list of the stream, in one table.
    arguments: Vec<Argument>,
    /// Every call of the stream, in one table.
    calls: Vec<Call>,
    /// Inline call-site caches, one per entry in [`Self::calls`].
    call_sites: Vec<super::call::CallSite>,
    /// Every member read's or write's site, in one table.
    sites: Vec<MemberSite>,
    /// The word of the code area each instruction was decoded from, in order.
    words: Vec<usize>,
    /// The offset in [`Self::bytes`] where each instruction starts, in order.
    offsets: Vec<usize>,
}

impl Stream {
    /// The encoded instructions, in the order they run (without the trailing
    /// end-of-stream sentinel).
    #[inline]
    pub fn bytes(&self) -> &[u8] {
        if self.bytes.is_empty() {
            &[]
        } else {
            &self.bytes[..self.bytes.len() - 1]
        }
    }

    /// The encoded instructions with the trailing [`tag::END_STREAM`] sentinel
    /// byte included, for the dispatch loop.
    #[inline]
    pub(super) fn raw_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The offset in the stream where the instruction that starts at the code
    /// area's word `word` begins.
    ///
    /// A caller that names a code position rather than a stream position — a
    /// class's super-class places are the code positions the generator
    /// recorded — translates it here, because only the decoder knows which
    /// word each instruction starts at.
    ///
    /// # Errors
    ///
    /// The failure of a word that is no instruction's start: a place inside an
    /// instruction cannot be entered.
    pub(crate) fn entry(&self, word: i32) -> Result<usize, Fault> {
        let word =
            usize::try_from(word).map_err(|_| Fault::Broken("a code position is negative"))?;
        let index = self
            .words
            .binary_search(&word)
            .map_err(|_| Fault::Broken("a code position is not an instruction start"))?;
        self.offsets
            .get(index)
            .copied()
            .ok_or(Fault::Broken("a code position has no stream offset"))
    }

    /// The code-area word an encoded instruction at `offset` came from.
    ///
    /// `None` when `offset` is not the start of an encoded instruction.
    pub(crate) fn word_at(&self, offset: usize) -> Option<usize> {
        let index = self.offsets.binary_search(&offset).ok()?;
        self.words.get(index).copied()
    }

    /// The entries of one argument list.
    #[inline(always)]
    pub fn entries(&self, start: u32, count: u32) -> Result<&[Argument], Fault> {
        let start = start as usize;
        let end = start
            .checked_add(count as usize)
            .ok_or(Fault::Broken("an argument list is out of range"))?;
        self.arguments
            .get(start..end)
            .ok_or(Fault::Broken("an argument list is out of range"))
    }

    /// The call an instruction names.
    #[inline(always)]
    pub fn call(&self, index: u16) -> Result<&Call, Fault> {
        self.calls
            .get(usize::from(index))
            .ok_or(Fault::Broken("a call instruction names no call"))
    }

    /// The inline call site for the call instruction at `index`.
    #[inline(always)]
    pub(super) fn call_site(&self, index: u16) -> &super::call::CallSite {
        &self.call_sites[usize::from(index)]
    }

    /// The member site of the read or write instruction at `index`.
    ///
    /// The index is one the encoder wrote into a read or write instruction, and
    /// the encoder is the only writer: it gives each instruction the place its
    /// own entry takes in the table, so an index an instruction carries names an
    /// entry the table holds.
    #[inline]
    pub fn site(&self, index: u16) -> &MemberSite {
        &self.sites[usize::from(index)]
    }

    /// Decodes a code stream into the instructions it runs.
    ///
    /// # Errors
    ///
    /// The failure the encoding names for the first defect in the stream: a
    /// word that is not an opcode, an instruction that ends past the stream, a
    /// register outside the window, a constant outside the constant area, a
    /// jump outside the stream, an argument flag that is not one, a frame larger
    /// than a register slot holds, or an encoded length that is not the one the
    /// tag names.
    pub fn decode(code: &[i32], window: Window, constants: usize) -> Result<Self, Fault> {
        if window.len > Slot::LIMIT {
            return Err(Fault::Broken(
                "a frame is larger than a register slot holds",
            ));
        }
        let mut starts = Vec::new();
        let mut at = 0;
        while at < code.len() {
            starts.push(at);
            at += decode::length(code, at)?;
        }
        let mut index_of = vec![u32::MAX; code.len() + 1];
        for (index, start) in starts.iter().enumerate() {
            let index = u32::try_from(index).map_err(|_| {
                Fault::Broken("a code stream has more instructions than a jump holds")
            })?;
            index_of[*start] = index;
        }
        let mut stream = Self::default();
        let mut planned = Vec::with_capacity(starts.len());
        for start in &starts {
            let op = stream.operation(code, *start, &index_of, window, constants)?;
            planned.push(Planned { op });
        }
        let (planned, reached) = fused(planned);
        let offsets = stream.write(&planned)?;
        stream.record_entries(&starts, &reached, &offsets);
        Ok(stream)
    }

    /// Records the stream offset of every code area word an instruction
    /// starts at.
    ///
    /// Two code area words can become one instruction: a fused pair is one
    /// instruction in the stream and two in the code area. The first word of
    /// the pair starts the instruction and the second one is no place to enter
    /// the stream at, so it is left out rather than pointed at the pair's own
    /// start, which would run the pair's first half as well.
    fn record_entries(&mut self, words: &[usize], reached: &[usize], offsets: &[usize]) {
        self.words.clear();
        self.offsets.clear();
        for (index, word) in words.iter().enumerate() {
            let started = reached.get(index).and_then(|entry| offsets.get(*entry));
            let fused_second = reached.get(index + 1) == reached.get(index);
            if let (Some(offset), false) = (started, fused_second) {
                self.words.push(*word);
                self.offsets.push(*offset);
            }
        }
    }

    /// Writes the encoded stream and the tables beside it, and answers where
    /// each written instruction starts.
    ///
    /// A jump's distance is written once the layout is known, because a jump may
    /// reach an instruction the layout has not placed yet. A jump that cannot
    /// reach its target within a `i16` distance is written wide, which makes the
    /// stream longer than the narrow layout, so the layout is computed again
    /// until every narrow jump reaches and the widths stop changing.
    fn write(&mut self, planned: &[Planned]) -> Result<Vec<usize>, Fault> {
        let mut wide = vec![false; planned.len()];
        let mut scratch_sites = Vec::new();
        let offsets = loop {
            let mut scratch = Vec::new();
            let mut scratch_calls = Vec::new();
            let mut scratch_jumps = Vec::new();
            let mut lengths = Vec::with_capacity(planned.len());
            for (index, item) in planned.iter().enumerate() {
                scratch.clear();
                // one instruction's own sites, so the measured length is the
                // length the table of all of them gives
                scratch_sites.clear();
                encode(
                    &item.op,
                    wide[index],
                    &mut scratch,
                    &mut scratch_calls,
                    &mut scratch_jumps,
                    &mut scratch_sites,
                )?;
                lengths.push(scratch.len());
            }
            let mut offsets = Vec::with_capacity(planned.len());
            let mut cursor = 0usize;
            for length in &lengths {
                offsets.push(cursor);
                cursor = cursor.checked_add(*length).ok_or(Fault::Broken(
                    "a decoded stream is longer than a jump holds",
                ))?;
            }
            let mut widened = false;
            for (index, item) in planned.iter().enumerate() {
                if wide[index] {
                    continue;
                }
                let Some(target) = item.op.target() else {
                    continue;
                };
                let end = offsets[index] + lengths[index];
                let distance = offsets[target] as i64 - end as i64;
                if i16::try_from(distance).is_err() {
                    wide[index] = true;
                    widened = true;
                }
            }
            if !widened {
                break offsets;
            }
        };
        let mut out = Vec::new();
        let mut calls = Vec::new();
        let mut jumps = Vec::new();
        let mut sites = Vec::new();
        for (index, item) in planned.iter().enumerate() {
            let start = out.len();
            if start != offsets[index] {
                return Err(Fault::Broken("the decoded layout moved"));
            }
            encode(
                &item.op,
                wide[index],
                &mut out,
                &mut calls,
                &mut jumps,
                &mut sites,
            )?;
            let tag = out[start];
            let length = usize::from(tag::SIZES[usize::from(tag)]);
            if out.len() - start != length {
                return Err(Fault::Broken(
                    "an instruction is not the length its tag names",
                ));
            }
        }
        for jump in &jumps {
            let distance = offsets[jump.target] as i64 - jump.end as i64;
            if jump.wide {
                let distance = i32::try_from(distance)
                    .map_err(|_| Fault::Broken("a jump is longer than its operand holds"))?;
                out[jump.operand..jump.operand + 4].copy_from_slice(&distance.to_le_bytes());
            } else {
                let distance = i16::try_from(distance)
                    .map_err(|_| Fault::Broken("a jump is longer than its operand holds"))?;
                out[jump.operand..jump.operand + 2].copy_from_slice(&distance.to_le_bytes());
            }
        }
        if !out.is_empty() {
            out.push(tag::END_STREAM);
        }
        self.bytes = out;
        self.call_sites = vec![super::call::CallSite::default(); calls.len()];
        self.calls = calls;
        self.sites = sites;
        Ok(offsets)
    }

    /// The instruction at a word position, decoded.
    fn operation(
        &mut self,
        code: &[i32],
        at: usize,
        index_of: &[u32],
        window: Window,
        constants: usize,
    ) -> Result<Op, Fault> {
        let opcode = decode::word(code, at)?;
        let reg = |slot: usize| register(code, at, slot, window);
        let value = |slot: usize| constant(code, at, slot, constants);
        let member =
            |slot: usize, form: PropertyForm| name(code, at, slot, form, window, constants);
        let jump = |slot: usize| target(code, at, slot, index_of);
        // an instruction that keeps no result names the discard register with
        // an address of zero
        let kept = |slot: usize| match decode::word(code, at + slot)? {
            0 => Ok(Slot::DISCARD),
            _ => reg(slot),
        };
        // a member write's operands are the object, the name and the value
        let write = |form: Form, flags: MemberFlags| -> Result<Op, Fault> {
            Ok(Op::WriteMember {
                form,
                flags,
                object: reg(1)?,
                name: member(
                    2,
                    match form {
                        Form::Direct => PropertyForm::Direct,
                        Form::Indirect => PropertyForm::Indirect,
                    },
                )?,
                value: reg(3)?,
            })
        };
        // the two families are the step and the operator rows, four forms of
        // one behaviour each
        if let Some((up, form)) = decode::step_of(opcode) {
            // a member form keeps no result when the target is address zero,
            // and the plain form writes the register it names
            let target = match form {
                PropertyForm::Plain => reg(1)?,
                _ => kept(1)?,
            };
            return Ok(match form {
                PropertyForm::Plain => Op::StepReg { up, target },
                _ => Op::StepMember {
                    up,
                    form,
                    target,
                    object: reg(2)?,
                    name: member(3, form)?,
                },
            });
        }
        if let Some((operator, form)) = decode::operator_of(opcode) {
            let target = match form {
                PropertyForm::Plain => reg(1)?,
                _ => kept(1)?,
            };
            return Ok(match form {
                PropertyForm::Plain => Op::OperateReg {
                    operator,
                    target,
                    source: reg(2)?,
                },
                _ => Op::OperateMember {
                    operator,
                    form,
                    target,
                    object: reg(2)?,
                    name: member(3, form)?,
                    parameter: reg(if form == PropertyForm::Closure { 3 } else { 4 })?,
                },
            });
        }
        let op = match opcode {
            vm::NOP => Op::Nop,
            vm::DEBUGGER => Op::Debugger,
            vm::CONST => Op::Const {
                dst: reg(1)?,
                value: value(2)?,
            },
            vm::CP => Op::Copy {
                dst: reg(1)?,
                source: reg(2)?,
            },
            vm::CL => Op::Clear { dst: reg(1)? },
            vm::CCL => Op::ClearRun {
                start: reg(1)?,
                count: count(code, at, 2)?,
            },
            vm::TT => Op::Truth { source: reg(1)? },
            vm::TF => Op::Falsity { source: reg(1)? },
            vm::CEQ => Op::Equal {
                left: reg(1)?,
                right: reg(2)?,
            },
            vm::CDEQ => Op::DiscernEqual {
                left: reg(1)?,
                right: reg(2)?,
            },
            vm::CLT => Op::Less {
                left: reg(1)?,
                right: reg(2)?,
            },
            vm::CGT => Op::Greater {
                left: reg(1)?,
                right: reg(2)?,
            },
            vm::SETF => Op::StoreFlag { dst: reg(1)? },
            vm::SETNF => Op::StoreNotFlag { dst: reg(1)? },
            vm::LNOT => Op::LogicalNot { target: reg(1)? },
            vm::NF => Op::NotFlag,
            vm::JF => Op::JumpIfFlag { target: jump(1)? },
            vm::JNF => Op::JumpIfNotFlag { target: jump(1)? },
            vm::JMP => Op::Jump { target: jump(1)? },
            vm::SRV => Op::Result { source: reg(1)? },
            vm::RET => Op::Return,
            vm::BNOT => Op::Complement { target: reg(1)? },
            vm::TYPEOF => Op::TypeOf { target: reg(1)? },
            vm::TYPEOFD => Op::TypeOfMember {
                form: Form::Direct,
                flags: MemberFlags::MUST_EXIST,
                dst: reg(1)?,
                object: reg(2)?,
                name: member(3, PropertyForm::Direct)?,
            },
            vm::TYPEOFI => Op::TypeOfMember {
                form: Form::Indirect,
                flags: MemberFlags::MUST_EXIST,
                dst: reg(1)?,
                object: reg(2)?,
                name: member(3, PropertyForm::Indirect)?,
            },
            vm::EVAL => Op::Evaluate {
                text: reg(1)?,
                keep: true,
                at: position(at)?,
            },
            vm::EEXP => Op::Evaluate {
                text: reg(1)?,
                keep: false,
                at: position(at)?,
            },
            vm::CHKINS => Op::InstanceOf {
                target: reg(1)?,
                class: reg(2)?,
            },
            vm::ASC => Op::CharacterCode { target: reg(1)? },
            vm::CHR => Op::Character { target: reg(1)? },
            vm::NUM => Op::ToNumber { target: reg(1)? },
            vm::CHS => Op::Negate { target: reg(1)? },
            vm::INV => Op::Invalidate { target: reg(1)? },
            vm::CHKINV => Op::IsValid { target: reg(1)? },
            vm::INT => Op::ToInteger { target: reg(1)? },
            vm::REAL => Op::ToReal { target: reg(1)? },
            vm::STR => Op::ToString { target: reg(1)? },
            vm::OCTET => Op::ToOctet { target: reg(1)? },
            vm::GPD => Op::ReadMember {
                form: Form::Direct,
                flags: MemberFlags::NONE,
                dst: reg(1)?,
                object: reg(2)?,
                name: member(3, PropertyForm::Direct)?,
            },
            vm::GPDS => Op::ReadMember {
                form: Form::Direct,
                flags: MemberFlags::IGNORE_PROPERTY,
                dst: reg(1)?,
                object: reg(2)?,
                name: member(3, PropertyForm::Direct)?,
            },
            vm::GPI => Op::ReadMember {
                form: Form::Indirect,
                flags: MemberFlags::NONE,
                dst: reg(1)?,
                object: reg(2)?,
                name: member(3, PropertyForm::Indirect)?,
            },
            vm::GPIS => Op::ReadMember {
                form: Form::Indirect,
                flags: MemberFlags::IGNORE_PROPERTY,
                dst: reg(1)?,
                object: reg(2)?,
                name: member(3, PropertyForm::Indirect)?,
            },
            vm::SPD => write(Form::Direct, MemberFlags::NONE)?,
            vm::SPDE => write(Form::Direct, MemberFlags::ENSURE)?,
            vm::SPDEH => write(Form::Direct, MemberFlags::ENSURE | MemberFlags::HIDDEN)?,
            vm::SPDS => write(
                Form::Direct,
                MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY,
            )?,
            vm::SPI => write(Form::Indirect, MemberFlags::NONE)?,
            vm::SPIE => write(Form::Indirect, MemberFlags::ENSURE)?,
            vm::SPIS => write(
                Form::Indirect,
                MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY,
            )?,
            vm::SETP => Op::WriteProperty {
                object: reg(1)?,
                value: reg(2)?,
            },
            vm::GETP => Op::ReadProperty {
                dst: reg(1)?,
                object: reg(2)?,
            },
            vm::DELD => Op::DeleteMember {
                form: Form::Direct,
                dst: kept(1)?,
                object: reg(2)?,
                name: member(3, PropertyForm::Direct)?,
            },
            vm::DELI => Op::DeleteMember {
                form: Form::Indirect,
                dst: kept(1)?,
                object: reg(2)?,
                name: member(3, PropertyForm::Indirect)?,
            },
            vm::CALL => Op::Call(Call {
                construct: false,
                named: Name::None,
                result: kept(1)?,
                callee: reg(2)?,
                arguments: self.argument_list(code, at, 3, window)?,
                at: position(at)?,
            }),
            vm::NEW => Op::Call(Call {
                construct: true,
                named: Name::None,
                result: kept(1)?,
                callee: reg(2)?,
                arguments: self.argument_list(code, at, 3, window)?,
                at: position(at)?,
            }),
            vm::CALLD => Op::Call(Call {
                construct: false,
                named: Name::Constant(value(3)?),
                result: kept(1)?,
                callee: reg(2)?,
                arguments: self.argument_list(code, at, 4, window)?,
                at: position(at)?,
            }),
            vm::CALLI => Op::Call(Call {
                construct: false,
                named: Name::Register(reg(3)?),
                result: kept(1)?,
                callee: reg(2)?,
                arguments: self.argument_list(code, at, 4, window)?,
                at: position(at)?,
            }),
            vm::ENTRY => Op::Enter(Protected {
                target: jump(1)?,
                register: reg(2)?,
            }),
            vm::EXTRY => Op::ExitProtected,
            vm::THROW => Op::Throw {
                value: reg(1)?,
                at: position(at)?,
            },
            vm::CHGTHIS => Op::ChangeThis {
                target: reg(1)?,
                receiver: reg(2)?,
            },
            vm::GLOBAL => Op::Global { dst: reg(1)? },
            vm::ADDCI => Op::AddClassName {
                target: reg(1)?,
                name: reg(2)?,
            },
            vm::REGMEMBER => Op::PublishMembers,
            _ => return Err(Fault::InvalidOpcode(opcode)),
        };
        Ok(op)
    }

    /// The argument list a call instruction hands over.
    fn argument_list(
        &mut self,
        code: &[i32],
        at: usize,
        start: usize,
        window: Window,
    ) -> Result<Arguments, Fault> {
        let count = decode::word(code, at + start)?;
        if count == -1 {
            // the caller's own list, unchanged
            return Ok(Arguments::Caller);
        }
        if count != -2 {
            let count = count_of(count, "an argument count is neither a list nor a marker")?;
            let first = self.push_list(code, at, start + 1, count, window)?;
            return Ok(Arguments::Listed {
                start: first,
                count,
            });
        }
        let pairs = decode::word(code, at + start + 1)?;
        let pairs = count_of(
            pairs,
            "an expanded argument list names a negative pair count",
        )?;
        let first = u32::try_from(self.arguments.len())
            .map_err(|_| Fault::Broken("an argument table is longer than a range holds"))?;
        for pair in 0..pairs as usize {
            let flag = decode::word(code, at + start + 2 + pair * 2)?;
            let register = register(code, at, start + 3 + pair * 2, window)?;
            let argument = match flag {
                FLAG_NORMAL => Argument::Value(register),
                FLAG_EXPAND => Argument::Expand(register),
                FLAG_UNNAMED_EXPAND => Argument::ExpandCaller,
                _ => {
                    return Err(Fault::Broken(
                        "an argument flag is neither normal nor an expansion",
                    ));
                }
            };
            self.arguments.push(argument);
        }
        Ok(Arguments::Expanded {
            start: first,
            count: pairs,
        })
    }

    /// The registers of a listed argument list, appended to the table.
    fn push_list(
        &mut self,
        code: &[i32],
        at: usize,
        start: usize,
        count: u32,
        window: Window,
    ) -> Result<u32, Fault> {
        let first = u32::try_from(self.arguments.len())
            .map_err(|_| Fault::Broken("an argument table is longer than a range holds"))?;
        for index in 0..count as usize {
            let register = register(code, at, start + index, window)?;
            self.arguments.push(Argument::Value(register));
        }
        Ok(first)
    }
}

/// The instructions, with the runs that execute as one fused.
///
/// A run is fused only when the instruction that runs second is not the target
/// of a jump or of a protected region: that instruction must stay one the stream
/// can start at, and fusing deletes it. The instruction that runs first keeps its
/// position, so a target of it still names the fused instruction. A run of three
/// is fused only when neither of its later instructions is a target.
///
/// # The instructions that are not fused
///
/// * `ReadMember` then `Call`: the call takes its receiver from the member it
///   names only when the call names one, and a plain call's receiver is the
///   frame's. Fusing would have to prove the two receiver rules equal for every
///   callee kind, and the call's own work dominates the one dispatch the fuse
///   would save.
/// * `OperateReg` then `JumpIfNotFlag`: the operator raises on a value it cannot
///   convert, so the fused instruction would have to keep its own effect and
///   report the failure of its second half — and the flag the jump reads is not
///   the operator's.
/// * `Const` then `OperateReg`: the constant's register is the operator's left
///   operand only in a shape the generator does not emit, and the shape it does
///   emit — a constant the comparison reads — is the one `ConstLess` covers.
fn fused(planned: Vec<Planned>) -> (Vec<Planned>, Vec<usize>) {
    let mut targeted = vec![false; planned.len()];
    for item in &planned {
        if let Some(target) = item.op.target() {
            targeted[target] = true;
        }
    }
    let mut out: Vec<Planned> = Vec::with_capacity(planned.len());
    let mut map = vec![0usize; planned.len()];
    let mut cursor = 0;
    while cursor < planned.len() {
        let first = planned[cursor];
        let next1 = match planned.get(cursor + 1) {
            Some(next) if !targeted[cursor + 1] => Some(&next.op),
            _ => None,
        };
        let next2 = if next1.is_some() {
            match planned.get(cursor + 2) {
                Some(next) if !targeted[cursor + 2] => Some(&next.op),
                _ => None,
            }
        } else {
            None
        };
        let next3 = if next2.is_some() {
            match planned.get(cursor + 3) {
                Some(next) if !targeted[cursor + 3] => Some(&next.op),
                _ => None,
            }
        } else {
            None
        };
        let run = match next1 {
            Some(second) => fused_run(&first.op, second, next2, next3),
            None => None,
        };
        match run {
            Some((op, width)) => {
                for entry in &mut map[cursor..cursor + width] {
                    *entry = out.len();
                }
                out.push(Planned { op });
                cursor += width;
            }
            None => {
                map[cursor] = out.len();
                out.push(first);
                cursor += 1;
            }
        }
    }
    for item in &mut out {
        item.op.relink(&map);
    }
    (out, map)
}

/// Packed comparison kind bits for [`Op::ConstCmpJump`] and [`Op::CmpJump`].
fn cmp_kind(op: &Op) -> Option<(u8, Slot, Slot)> {
    match *op {
        Op::Less { left, right } => Some((0, left, right)),
        Op::Greater { left, right } => Some((1, left, right)),
        Op::Equal { left, right } => Some((2, left, right)),
        _ => None,
    }
}

/// Conditional jump target and `jump_on` bit (`false` for `JNF`, `true` for `JF`).
fn cond_jump(op: &Op) -> Option<(bool, usize)> {
    match *op {
        Op::JumpIfNotFlag { target } => Some((false, target)),
        Op::JumpIfFlag { target } => Some((true, target)),
        _ => None,
    }
}

/// Whether `operator` is one of the four hot arithmetic operators with
/// dedicated fused tags.
fn is_hot_arith(operator: Operator) -> bool {
    matches!(
        operator,
        Operator::Add | Operator::Sub | Operator::Mul | Operator::Mod
    )
}

/// The one instruction a run of two to four instructions becomes, when the run
/// is one the encoding carries, and how many instructions the run consumes.
fn fused_run(
    first: &Op,
    second: &Op,
    third: Option<&Op>,
    fourth: Option<&Op>,
) -> Option<(Op, usize)> {
    // 4-instruction patterns first
    if let (Some(third), Some(fourth)) = (third, fourth) {
        // `Copy(tmp, src); Const(c, v); Add/Sub(tmp, c); Copy(out, tmp)`
        if let (
            Op::Copy { dst: tmp, source },
            Op::Const {
                dst: const_dst,
                value,
            },
            Op::OperateReg {
                operator,
                target,
                source: operand,
            },
            Op::Copy {
                dst: out,
                source: copied,
            },
        ) = (first, second, third, fourth)
            && matches!(operator, Operator::Add | Operator::Sub)
            && tmp == target
            && const_dst == operand
            && tmp == copied
            && const_dst != source
            && const_dst != tmp
            && const_dst != out
            && tmp != source
        {
            return Some((
                Op::ConstCopyOpCopy {
                    const_dst: *const_dst,
                    value: *value,
                    tmp: *tmp,
                    out: *out,
                    source: *source,
                    operator: *operator,
                },
                4,
            ));
        }
        // `Const(c, v); Copy(tmp, src); Add/Sub(tmp, c); Copy(out, tmp)`
        if let (
            Op::Const {
                dst: const_dst,
                value,
            },
            Op::Copy { dst: tmp, source },
            Op::OperateReg {
                operator,
                target,
                source: operand,
            },
            Op::Copy {
                dst: out,
                source: copied,
            },
        ) = (first, second, third, fourth)
            && matches!(operator, Operator::Add | Operator::Sub)
            && tmp == target
            && const_dst == operand
            && tmp == copied
            && const_dst != source
            && const_dst != tmp
            && const_dst != out
            && tmp != source
        {
            return Some((
                Op::ConstCopyOpCopy {
                    const_dst: *const_dst,
                    value: *value,
                    tmp: *tmp,
                    out: *out,
                    source: *source,
                    operator: *operator,
                },
                4,
            ));
        }
        // `Const(dst, v); Cmp(l, r); NotFlag; JNF/JF(target)`
        if let Op::Const { dst, value } = first
            && let Some((kind, left, right)) = cmp_kind(second)
            && matches!(third, Op::NotFlag)
            && let Some((jump_on, target)) = cond_jump(fourth)
            && (*dst == left || *dst == right)
            && left != right
        {
            let const_is_left = *dst == left;
            let other = if const_is_left { right } else { left };
            let mode = kind | (1 << 2) | (u8::from(jump_on) << 3) | (u8::from(const_is_left) << 4);
            return Some((
                Op::ConstCmpJump {
                    mode,
                    dst: *dst,
                    value: *value,
                    other,
                    target,
                },
                4,
            ));
        }
    }

    // 3-instruction patterns
    if let Some(third) = third {
        // `Copy(dst, src); Const(c, v); Add/Sub/Mul/Mod(dst, c)`
        if let (
            Op::Copy { dst, source },
            Op::Const {
                dst: const_dst,
                value,
            },
            Op::OperateReg {
                operator,
                target,
                source: operand,
            },
        ) = (first, second, third)
            && is_hot_arith(*operator)
            && dst == target
            && const_dst == operand
            && const_dst != source
            && const_dst != dst
            && dst != source
        {
            return Some((
                Op::ConstCopyOp {
                    const_dst: *const_dst,
                    value: *value,
                    dst: *dst,
                    source: *source,
                    operator: *operator,
                },
                3,
            ));
        }
        // `Const(c, v); Copy(dst, src); Add/Sub/Mul/Mod(dst, c)`
        if let (
            Op::Const {
                dst: const_dst,
                value,
            },
            Op::Copy { dst, source },
            Op::OperateReg {
                operator,
                target,
                source: operand,
            },
        ) = (first, second, third)
            && is_hot_arith(*operator)
            && dst == target
            && const_dst == operand
            && const_dst != source
            && const_dst != dst
            && dst != source
        {
            return Some((
                Op::ConstCopyOp {
                    const_dst: *const_dst,
                    value: *value,
                    dst: *dst,
                    source: *source,
                    operator: *operator,
                },
                3,
            ));
        }
        // `Const(dst, v); Add(dst, src); Copy(out, dst)`
        if let (
            Op::Const { dst, value },
            Op::OperateReg {
                operator: Operator::Add,
                target,
                source,
            },
            Op::Copy {
                dst: out,
                source: copied,
            },
        ) = (first, second, third)
            && dst == target
            && dst == copied
            && dst != source
        {
            return Some((
                Op::ConstAddCopy {
                    dst: *dst,
                    value: *value,
                    source: *source,
                    out: *out,
                },
                3,
            ));
        }
        // `Copy(tmp, src); Add/Sub/Mul/Mod(tmp, rhs); Copy(out, tmp)`
        if let (
            Op::Copy { dst: tmp, source },
            Op::OperateReg {
                operator,
                target,
                source: operand,
            },
            Op::Copy {
                dst: out,
                source: copied,
            },
        ) = (first, second, third)
            && is_hot_arith(*operator)
            && tmp == target
            && tmp == copied
            && tmp != source
            && tmp != operand
        {
            return Some((
                Op::CopyOpCopy {
                    tmp: *tmp,
                    out: *out,
                    source: *source,
                    operator: *operator,
                    operand: *operand,
                },
                3,
            ));
        }
        // `Const(dst, v); Cmp(l, r); JNF/JF(target)`
        if let Op::Const { dst, value } = first
            && let Some((kind, left, right)) = cmp_kind(second)
            && let Some((jump_on, target)) = cond_jump(third)
            && (*dst == left || *dst == right)
        {
            if kind == 0 && !jump_on {
                return Some((
                    Op::ConstLessJumpIfNotFlag {
                        dst: *dst,
                        value: *value,
                        left,
                        right,
                        target,
                    },
                    3,
                ));
            }
            if left != right {
                let const_is_left = *dst == left;
                let other = if const_is_left { right } else { left };
                let mode = kind | (u8::from(jump_on) << 3) | (u8::from(const_is_left) << 4);
                return Some((
                    Op::ConstCmpJump {
                        mode,
                        dst: *dst,
                        value: *value,
                        other,
                        target,
                    },
                    3,
                ));
            }
        }
        // `Cmp(l, r); NotFlag; JNF/JF(target)`
        if let Some((kind, left, right)) = cmp_kind(first)
            && matches!(second, Op::NotFlag)
            && let Some((jump_on, target)) = cond_jump(third)
        {
            let mode = kind | (1 << 2) | (u8::from(jump_on) << 3);
            return Some((
                Op::CmpJump {
                    mode,
                    left,
                    right,
                    target,
                },
                3,
            ));
        }
    }

    // 2-instruction patterns
    match (first, second) {
        // the copy writes the register the operator reads first
        (
            Op::Copy { dst, source },
            Op::OperateReg {
                operator,
                target,
                source: operand,
            },
        ) if dst == target => Some((
            Op::CopyOperateReg {
                dst: *dst,
                source: *source,
                operator: *operator,
                operand: *operand,
            },
            2,
        )),
        // the comparison sets the flag the jump reads, and nothing runs between
        (Op::Less { left, right }, Op::JumpIfNotFlag { target }) => Some((
            Op::LessJumpIfNotFlag {
                left: *left,
                right: *right,
                target: *target,
            },
            2,
        )),
        (first, second) if cmp_kind(first).is_some() && cond_jump(second).is_some() => {
            let (kind, left, right) = cmp_kind(first)?;
            let (jump_on, target) = cond_jump(second)?;
            let mode = kind | (u8::from(jump_on) << 3);
            Some((
                Op::CmpJump {
                    mode,
                    left,
                    right,
                    target,
                },
                2,
            ))
        }
        // the constant is one of the comparison's operands
        (Op::Const { dst, value }, Op::Less { left, right }) if dst == left || dst == right => {
            Some((
                Op::ConstLess {
                    dst: *dst,
                    value: *value,
                    left: *left,
                    right: *right,
                },
                2,
            ))
        }
        // the step writes the register, then the jump runs with no condition
        (
            Op::StepReg {
                up,
                target: register,
            },
            Op::Jump { target },
        ) => Some((
            Op::StepRegJump {
                up: *up,
                register: *register,
                target: *target,
            },
            2,
        )),
        // the flag takes the value's truth or falsity, and the jump reads it
        (Op::Truth { source }, Op::JumpIfNotFlag { target }) => Some((
            Op::FlagJumpIfNotFlag {
                truth: true,
                source: *source,
                target: *target,
            },
            2,
        )),
        (Op::Falsity { source }, Op::JumpIfNotFlag { target }) => Some((
            Op::FlagJumpIfNotFlag {
                truth: false,
                source: *source,
                target: *target,
            },
            2,
        )),
        _ => None,
    }
}

/// Writes one instruction's tag and operands.
fn encode(
    op: &Op,
    wide: bool,
    out: &mut Vec<u8>,
    calls: &mut Vec<Call>,
    jumps: &mut Vec<Jump>,
    sites: &mut Vec<MemberSite>,
) -> Result<(), Fault> {
    match op {
        Op::Nop => push_tag(out, tag::NOP),
        Op::Debugger => push_tag(out, tag::DEBUGGER),
        Op::Const { dst, value } => {
            push_tag(out, tag::CONST);
            push_slot(out, *dst);
            push_word(out, *value);
        }
        Op::Copy { dst, source } => {
            push_tag(out, tag::COPY);
            push_slot(out, *dst);
            push_slot(out, *source);
        }
        Op::Clear { dst } => {
            push_tag(out, tag::CLEAR);
            push_slot(out, *dst);
        }
        Op::ClearRun { start, count } => {
            push_tag(out, tag::CLEAR_RUN);
            push_slot(out, *start);
            push_word(out, *count);
        }
        Op::Truth { source } => {
            push_tag(out, tag::TRUTH);
            push_slot(out, *source);
        }
        Op::Falsity { source } => {
            push_tag(out, tag::FALSITY);
            push_slot(out, *source);
        }
        Op::Equal { left, right } => {
            push_tag(out, tag::EQUAL);
            push_slot(out, *left);
            push_slot(out, *right);
        }
        Op::DiscernEqual { left, right } => {
            push_tag(out, tag::DISCRETEQUAL);
            push_slot(out, *left);
            push_slot(out, *right);
        }
        Op::Less { left, right } => {
            push_tag(out, tag::LESS);
            push_slot(out, *left);
            push_slot(out, *right);
        }
        Op::Greater { left, right } => {
            push_tag(out, tag::GREATER);
            push_slot(out, *left);
            push_slot(out, *right);
        }
        Op::StoreFlag { dst } => {
            push_tag(out, tag::STORE_FLAG);
            push_slot(out, *dst);
        }
        Op::StoreNotFlag { dst } => {
            push_tag(out, tag::STORE_NOT_FLAG);
            push_slot(out, *dst);
        }
        Op::NotFlag => push_tag(out, tag::NOT_FLAG),
        Op::LogicalNot { target } => {
            push_tag(out, tag::LOGICAL_NOT);
            push_slot(out, *target);
        }
        Op::Complement { target } => {
            push_tag(out, tag::COMPLEMENT);
            push_slot(out, *target);
        }
        Op::Negate { target } => {
            push_tag(out, tag::NEGATE);
            push_slot(out, *target);
        }
        Op::ToInteger { target } => {
            push_tag(out, tag::TO_INTEGER);
            push_slot(out, *target);
        }
        Op::ToReal { target } => {
            push_tag(out, tag::TO_REAL);
            push_slot(out, *target);
        }
        Op::ToString { target } => {
            push_tag(out, tag::TO_STRING);
            push_slot(out, *target);
        }
        Op::ToOctet { target } => {
            push_tag(out, tag::TO_OCTET);
            push_slot(out, *target);
        }
        Op::ToNumber { target } => {
            push_tag(out, tag::TO_NUMBER);
            push_slot(out, *target);
        }
        Op::CharacterCode { target } => {
            push_tag(out, tag::CHARACTER_CODE);
            push_slot(out, *target);
        }
        Op::Character { target } => {
            push_tag(out, tag::CHARACTER);
            push_slot(out, *target);
        }
        Op::TypeOf { target } => {
            push_tag(out, tag::TYPE_OF);
            push_slot(out, *target);
        }
        Op::InstanceOf { target, class } => {
            push_tag(out, tag::INSTANCE_OF);
            push_slot(out, *target);
            push_slot(out, *class);
        }
        Op::Invalidate { target } => {
            push_tag(out, tag::INVALIDATE);
            push_slot(out, *target);
        }
        Op::IsValid { target } => {
            push_tag(out, tag::IS_VALID);
            push_slot(out, *target);
        }
        Op::Jump { target } => {
            let tag = if wide { tag::JMP_WIDE } else { tag::JMP };
            push_tag(out, tag);
            jumps.push(push_distance(out, wide, *target));
        }
        Op::JumpIfFlag { target } => {
            let tag = if wide { tag::JF_WIDE } else { tag::JF };
            push_tag(out, tag);
            jumps.push(push_distance(out, wide, *target));
        }
        Op::JumpIfNotFlag { target } => {
            let tag = if wide { tag::JNF_WIDE } else { tag::JNF };
            push_tag(out, tag);
            jumps.push(push_distance(out, wide, *target));
        }
        Op::Result { source } => {
            push_tag(out, tag::RESULT);
            push_slot(out, *source);
        }
        Op::Return => push_tag(out, tag::RETURN),
        Op::ExitProtected => push_tag(out, tag::EXIT_PROTECTED),
        Op::Evaluate { text, keep, at } => {
            let tag = if *keep {
                tag::EVALUATE
            } else {
                tag::EVALUATE_DISCARD
            };
            push_tag(out, tag);
            push_slot(out, *text);
            push_word(out, *at);
        }
        Op::StepReg { up, target } => {
            let tag = if *up {
                tag::STEPREG_UP
            } else {
                tag::STEPREG_DOWN
            };
            push_tag(out, tag);
            push_slot(out, *target);
        }
        Op::StepMember {
            up,
            form,
            target,
            object,
            name,
        } => {
            let offset = tag::form_index(*form) * 2 + u8::from(*up);
            push_tag(out, tag::STEPMEMBER_DU + offset);
            push_slot(out, *target);
            push_slot(out, *object);
            push_name(out, name);
        }
        Op::OperateReg {
            operator,
            target,
            source,
        } => {
            push_tag(out, tag::OPERATEREG);
            push_byte(out, operator.code());
            push_slot(out, *target);
            push_slot(out, *source);
        }
        Op::OperateMember {
            operator,
            form,
            target,
            object,
            name,
            parameter,
        } => {
            let offset = tag::form_index(*form);
            push_tag(out, tag::OPERATEMEMBER_D + offset);
            push_byte(out, operator.code());
            push_slot(out, *target);
            push_slot(out, *object);
            push_name(out, name);
            push_slot(out, *parameter);
        }
        Op::ReadMember {
            form,
            flags,
            dst,
            object,
            name,
        } => {
            let offset = read_member_offset(*flags)?
                + match form {
                    Form::Direct => 0,
                    Form::Indirect => 2,
                };
            push_tag(out, tag::READMEMBER_D + offset);
            push_slot(out, *dst);
            push_slot(out, *object);
            push_name(out, name);
            push_site(out, sites)?;
        }
        Op::WriteMember {
            form,
            flags,
            object,
            name,
            value,
        } => {
            let offset = write_member_offset(*flags)?
                + match form {
                    Form::Direct => 0,
                    Form::Indirect => 4,
                };
            push_tag(out, tag::WRITEMEMBER_D + offset);
            push_slot(out, *object);
            push_name(out, name);
            push_slot(out, *value);
            push_site(out, sites)?;
        }
        Op::DeleteMember {
            form,
            dst,
            object,
            name,
        } => {
            let offset = match form {
                Form::Direct => 0,
                Form::Indirect => 1,
            };
            push_tag(out, tag::DELETEMEMBER_D + offset);
            push_slot(out, *dst);
            push_slot(out, *object);
            push_name(out, name);
        }
        Op::TypeOfMember {
            form,
            flags,
            dst,
            object,
            name,
        } => {
            if *flags != MemberFlags::MUST_EXIST {
                return Err(Fault::Broken("a member type names flags it cannot carry"));
            }
            let offset = match form {
                Form::Direct => 0,
                Form::Indirect => 1,
            };
            push_tag(out, tag::TYPEOFMEMBER_D + offset);
            push_slot(out, *dst);
            push_slot(out, *object);
            push_name(out, name);
        }
        Op::ReadProperty { dst, object } => {
            push_tag(out, tag::READPROPERTY);
            push_slot(out, *dst);
            push_slot(out, *object);
        }
        Op::WriteProperty { object, value } => {
            push_tag(out, tag::WRITEPROPERTY);
            push_slot(out, *object);
            push_slot(out, *value);
        }
        Op::Call(call) => {
            let index = u16::try_from(calls.len())
                .map_err(|_| Fault::Broken("a stream holds more calls than a call index holds"))?;
            calls.push(*call);
            push_tag(out, tag::CALL);
            push_index(out, index);
        }
        Op::Global { dst } => {
            push_tag(out, tag::GLOBAL);
            push_slot(out, *dst);
        }
        Op::ChangeThis { target, receiver } => {
            push_tag(out, tag::CHANGE_THIS);
            push_slot(out, *target);
            push_slot(out, *receiver);
        }
        Op::PublishMembers => push_tag(out, tag::PUBLISH_MEMBERS),
        Op::AddClassName { target, name } => {
            push_tag(out, tag::ADD_CLASS_NAME);
            push_slot(out, *target);
            push_slot(out, *name);
        }
        Op::Enter(entry) => {
            let tag = if wide { tag::ENTER_WIDE } else { tag::ENTER };
            push_tag(out, tag);
            let operand = out.len();
            push_gap(out, if wide { 4 } else { 2 });
            push_slot(out, entry.register);
            jumps.push(Jump {
                operand,
                end: out.len(),
                target: entry.target,
                wide,
            });
        }
        Op::CopyOperateReg {
            dst,
            source,
            operator,
            operand,
        } => {
            push_tag(out, tag::COPY_OPERATEREG);
            push_slot(out, *dst);
            push_slot(out, *source);
            push_byte(out, operator.code());
            push_slot(out, *operand);
        }
        Op::LessJumpIfNotFlag {
            left,
            right,
            target,
        } => {
            let tag = if wide {
                tag::LESS_JNF_WIDE
            } else {
                tag::LESS_JNF
            };
            push_tag(out, tag);
            push_slot(out, *left);
            push_slot(out, *right);
            jumps.push(push_distance(out, wide, *target));
        }
        Op::ConstLess {
            dst,
            value,
            left,
            right,
        } => {
            push_tag(out, tag::CONST_LESS);
            push_slot(out, *dst);
            push_word(out, *value);
            push_slot(out, *left);
            push_slot(out, *right);
        }
        Op::ConstLessJumpIfNotFlag {
            dst,
            value,
            left,
            right,
            target,
        } => {
            let tag = if wide {
                tag::CONST_LESS_JNF_WIDE
            } else {
                tag::CONST_LESS_JNF
            };
            push_tag(out, tag);
            push_slot(out, *dst);
            push_word(out, *value);
            push_slot(out, *left);
            push_slot(out, *right);
            jumps.push(push_distance(out, wide, *target));
        }
        Op::StepRegJump {
            up,
            register,
            target,
        } => {
            let code = u8::from(!*up) + if wide { 2 } else { 0 };
            push_tag(out, tag::STEPREG_UP_JMP + code);
            push_slot(out, *register);
            jumps.push(push_distance(out, wide, *target));
        }
        Op::FlagJumpIfNotFlag {
            truth,
            source,
            target,
        } => {
            let code = u8::from(!*truth) + if wide { 2 } else { 0 };
            push_tag(out, tag::TRUTH_JNF + code);
            push_slot(out, *source);
            jumps.push(push_distance(out, wide, *target));
        }
        Op::CopyOpCopy {
            tmp,
            out: final_dst,
            source,
            operator,
            operand,
        } => {
            let tag = match operator {
                Operator::Add => tag::COPY_ADD_COPY,
                Operator::Sub => tag::COPY_SUB_COPY,
                Operator::Mul => tag::COPY_MUL_COPY,
                Operator::Mod => tag::COPY_MOD_COPY,
                _ => return Err(Fault::Broken("unsupported fused arithmetic operator")),
            };
            push_tag(out, tag);
            push_slot(out, *tmp);
            push_slot(out, *final_dst);
            push_slot(out, *source);
            push_slot(out, *operand);
        }
        Op::ConstCopyOp {
            const_dst,
            value,
            dst,
            source,
            operator,
        } => {
            let tag = match operator {
                Operator::Add => tag::CONST_COPY_ADD,
                Operator::Sub => tag::CONST_COPY_SUB,
                Operator::Mul => tag::CONST_COPY_MUL,
                Operator::Mod => tag::CONST_COPY_MOD,
                _ => return Err(Fault::Broken("unsupported fused const arithmetic operator")),
            };
            push_tag(out, tag);
            push_slot(out, *const_dst);
            push_word(out, *value);
            push_slot(out, *dst);
            push_slot(out, *source);
        }
        Op::ConstCopyOpCopy {
            const_dst,
            value,
            tmp,
            out: final_dst,
            source,
            operator,
        } => {
            let tag = match operator {
                Operator::Add => tag::CONST_COPY_ADD_COPY,
                Operator::Sub => tag::CONST_COPY_SUB_COPY,
                _ => return Err(Fault::Broken("unsupported fused const copy operator")),
            };
            push_tag(out, tag);
            push_slot(out, *const_dst);
            push_word(out, *value);
            push_slot(out, *tmp);
            push_slot(out, *final_dst);
            push_slot(out, *source);
        }
        Op::ConstAddCopy {
            dst,
            value,
            source,
            out: final_dst,
        } => {
            push_tag(out, tag::CONST_ADD_COPY);
            push_slot(out, *dst);
            push_word(out, *value);
            push_slot(out, *source);
            push_slot(out, *final_dst);
        }
        Op::ConstCmpJump {
            mode,
            dst,
            value,
            other,
            target,
        } => {
            let tag = if wide {
                tag::CONST_CMP_JMP_WIDE
            } else {
                tag::CONST_CMP_JMP
            };
            push_tag(out, tag);
            push_byte(out, *mode);
            push_slot(out, *dst);
            push_word(out, *value);
            push_slot(out, *other);
            jumps.push(push_distance(out, wide, *target));
        }
        Op::CmpJump {
            mode,
            left,
            right,
            target,
        } => {
            let tag = if wide {
                tag::CMP_JMP_WIDE
            } else {
                tag::CMP_JMP
            };
            push_tag(out, tag);
            push_byte(out, *mode);
            push_slot(out, *left);
            push_slot(out, *right);
            jumps.push(push_distance(out, wide, *target));
        }
        Op::Throw { value, at } => {
            push_tag(out, tag::THROW);
            push_slot(out, *value);
            push_word(out, *at);
        }
    }
    Ok(())
}

/// Writes a jump's distance operand and answers the jump to patch.
///
/// The distance is filled once the layout is known. What it lands on is the
/// instruction's own end plus the distance, so the run loop advances its position
/// past the instruction and adds the distance to that.
fn push_distance(out: &mut Vec<u8>, wide: bool, target: usize) -> Jump {
    let operand = out.len();
    push_gap(out, if wide { 4 } else { 2 });
    Jump {
        operand,
        end: out.len(),
        target,
        wide,
    }
}

/// The one-bit offset a member read's flags are carried in.
fn read_member_offset(flags: MemberFlags) -> Result<u8, Fault> {
    if flags == MemberFlags::NONE {
        Ok(0)
    } else if flags == MemberFlags::IGNORE_PROPERTY {
        Ok(1)
    } else {
        Err(Fault::Broken("a member read names flags it cannot carry"))
    }
}

/// The two-bit offset a member write's flags are carried in.
fn write_member_offset(flags: MemberFlags) -> Result<u8, Fault> {
    let offset = if flags == MemberFlags::NONE {
        0
    } else if flags == MemberFlags::ENSURE {
        1
    } else if flags == (MemberFlags::ENSURE | MemberFlags::HIDDEN) {
        2
    } else if flags == (MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY) {
        3
    } else {
        return Err(Fault::Broken("a member write names flags it cannot carry"));
    };
    Ok(offset)
}

/// One tag byte.
fn push_tag(out: &mut Vec<u8>, tag: u8) {
    out.push(tag);
}

/// One operand byte.
fn push_byte(out: &mut Vec<u8>, byte: u8) {
    out.push(byte);
}

/// One slot: its block index, or the value that names none.
fn push_slot(out: &mut Vec<u8>, slot: Slot) {
    push_index(out, slot.code());
}

/// One two-byte index.
fn push_index(out: &mut Vec<u8>, index: u16) {
    out.extend_from_slice(&index.to_le_bytes());
}

/// One four-byte word.
fn push_word(out: &mut Vec<u8>, word: u32) {
    out.extend_from_slice(&word.to_le_bytes());
}

/// A member's name, in the four bytes every member instruction spends on it.
///
/// The form decides what the four bytes hold: a constant-area index is all four,
/// a register is the first two and the last two are the zero the encoder writes
/// for the form that does not read them, and an instruction that names no member
/// fills none of them.
fn push_name(out: &mut Vec<u8>, name: &Name) {
    match name {
        Name::Constant(index) => push_word(out, *index),
        Name::Register(slot) => {
            push_slot(out, *slot);
            push_gap(out, 2);
        }
        Name::None => push_gap(out, 4),
    }
}

/// Zero bytes, for an operand the encoder fills once the layout is known.
fn push_gap(out: &mut Vec<u8>, len: usize) {
    out.resize(out.len() + len, 0);
}

/// One member site, which takes the entry's own place in the stream's table.
///
/// The index is the entry's place, so a read or write instruction carries the
/// index the table answers it at, and the entry starts empty: the first lookup
/// of the instruction is the one that records where its member sits.
fn push_site(out: &mut Vec<u8>, sites: &mut Vec<MemberSite>) -> Result<(), Fault> {
    let index = u16::try_from(sites.len())
        .map_err(|_| Fault::Broken("a stream holds more member sites than a site index holds"))?;
    sites.push(MemberSite::default());
    push_index(out, index);
    Ok(())
}

/// The flag a call instruction writes before an argument that passes the
/// register's value: `fatNormal`.
const FLAG_NORMAL: i32 = 0;

/// The flag that splices the elements of the array a register holds:
/// `fatExpand`.
const FLAG_EXPAND: i32 = 1;

/// The flag that splices the caller's surplus arguments: `fatUnnamedExpand`.
const FLAG_UNNAMED_EXPAND: i32 = 2;

/// The `slot`-th operand of the instruction at `at`.
fn operand(code: &[i32], at: usize, slot: usize) -> Result<i32, Fault> {
    let index = at
        .checked_add(slot)
        .ok_or(Fault::Broken("an instruction's operand is out of range"))?;
    decode::word(code, index)
}

/// The register slot the `slot`-th operand names.
fn register(code: &[i32], at: usize, slot: usize, window: Window) -> Result<Slot, Fault> {
    let address = operand(code, at, slot)?;
    let register = decode::register(address)?;
    let index = i64::from(window.base) + i64::from(register);
    if index < 0 || index >= i64::from(window.len) {
        return Err(Fault::RegisterOutOfWindow { address });
    }
    u16::try_from(index)
        .map(Slot::of)
        .map_err(|_| Fault::RegisterOutOfWindow { address })
}

/// The constant-area index the `slot`-th operand names.
fn constant(code: &[i32], at: usize, slot: usize, constants: usize) -> Result<u32, Fault> {
    let address = operand(code, at, slot)?;
    let constant = decode::register(address)?;
    let index = usize::try_from(constant)
        .map_err(|_| Fault::Broken("a constant slot is outside the constant area"))?;
    if index >= constants {
        return Err(Fault::Broken(
            "a constant slot is outside the constant area",
        ));
    }
    u32::try_from(index).map_err(|_| Fault::Broken("a constant area is longer than an index holds"))
}

/// The member's name, from the constant area or from a register.
fn name(
    code: &[i32],
    at: usize,
    slot: usize,
    form: PropertyForm,
    window: Window,
    constants: usize,
) -> Result<Name, Fault> {
    match form {
        PropertyForm::Direct => constant(code, at, slot, constants).map(Name::Constant),
        PropertyForm::Indirect => register(code, at, slot, window).map(Name::Register),
        _ => Ok(Name::None),
    }
}

/// The instruction index a jump's distance names.
fn target(code: &[i32], at: usize, slot: usize, index_of: &[u32]) -> Result<usize, Fault> {
    let distance = operand(code, at, slot)?;
    let offset = decode::code_position(distance)?;
    let position = i64::try_from(at)
        .map_err(|_| Fault::Broken("a code position does not fit an address"))?
        .checked_add(i64::from(offset))
        .ok_or(Fault::Broken("a jump target is out of range"))?;
    if position < 0 {
        return Err(Fault::Broken("a jump target is before the code stream"));
    }
    let position =
        usize::try_from(position).map_err(|_| Fault::Broken("a jump target is out of range"))?;
    match index_of.get(position) {
        Some(index) if *index != u32::MAX => Ok(*index as usize),
        _ => Err(Fault::Broken("a jump target is not an instruction")),
    }
}

/// The count a plain operand names.
fn count(code: &[i32], at: usize, slot: usize) -> Result<u32, Fault> {
    let count = operand(code, at, slot)?;
    count_of(count, "a count is negative")
}

/// A non-negative operand, as a count.
fn count_of(count: i32, negative: &'static str) -> Result<u32, Fault> {
    u32::try_from(count).map_err(|_| Fault::Broken(negative))
}

/// The word position of the instruction at `at`.
fn position(at: usize) -> Result<u32, Fault> {
    u32::try_from(at).map_err(|_| Fault::Broken("a code stream is longer than a trace holds"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::codegen::opcode::{VARIANT_SIZE, vm_code_addr, vm_reg_addr};

    /// The window a context with two reserved registers and four temporaries
    /// lays out: the base sits after the reserve, and the block is the reserve,
    /// the discard register and the temporaries.
    fn window() -> Window {
        Window { base: 2, len: 7 }
    }

    /// A decoded stream's bytes.
    fn emitted(words: &[i32]) -> Vec<u8> {
        Stream::decode(words, window(), 1)
            .expect("the stream decodes")
            .bytes()
            .to_vec()
    }

    /// The two bytes at `at`, as a slot.
    fn slot_of(bytes: &[u8], at: usize) -> u16 {
        u16::from_le_bytes([bytes[at], bytes[at + 1]])
    }

    /// The four bytes at `at`, as a word.
    fn word_of(bytes: &[u8], at: usize) -> u32 {
        u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
    }

    /// A register operand is a slot of the block, so the byte offset, its
    /// alignment and the frame base are spent once and not per instruction
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.h:35`, where a register
    /// address is the register number times the size of a variant).
    #[test]
    fn a_register_operand_becomes_a_slot_of_the_block() {
        let bytes = emitted(&[vm::CONST, vm_reg_addr(1), vm_reg_addr(0)]);
        assert_eq!(bytes[0], tag::CONST);
        assert_eq!(slot_of(&bytes, 1), 3, "register 1 is the base plus one");
        assert_eq!(word_of(&bytes, 3), 0, "the constant-area index");
        assert_eq!(bytes.len(), tag::SIZE_CONST);
        assert_eq!(VARIANT_SIZE, 20, "the address the slot replaced");
    }

    /// A register the window does not hold refuses the block instead of reaching
    /// the run loop, and so does a constant the constant area does not hold
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1300`).
    #[test]
    fn an_operand_outside_the_window_or_the_constants_is_refused() {
        let outside = [vm::CL, vm_reg_addr(6)];
        assert!(matches!(
            Stream::decode(&outside, window(), 0),
            Err(Fault::RegisterOutOfWindow { .. })
        ));
        let below = [vm::CL, vm_reg_addr(-3)];
        assert!(matches!(
            Stream::decode(&below, window(), 0),
            Err(Fault::RegisterOutOfWindow { .. })
        ));
        let constant = [vm::CONST, vm_reg_addr(1), vm_reg_addr(2)];
        assert!(matches!(
            Stream::decode(&constant, window(), 2),
            Err(Fault::Broken(_))
        ));
    }

    /// A window larger than a slot holds is refused rather than truncated: the
    /// largest value a slot carries names the discard register.
    #[test]
    fn a_frame_larger_than_a_slot_holds_is_refused() {
        let words = [vm::RET];
        let too_wide = Window {
            base: 0,
            len: Slot::LIMIT + 1,
        };
        assert!(matches!(
            Stream::decode(&words, too_wide, 0),
            Err(Fault::Broken(_))
        ));
        let widest = Window {
            base: 0,
            len: Slot::LIMIT,
        };
        assert!(Stream::decode(&words, widest, 0).is_ok());
    }

    /// A jump is a distance in code words, and it becomes a distance in decoded
    /// bytes from the end of the jump instruction
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.h:34`, the code address,
    /// and `tjsInterCodeExec.cpp:952-970`, the jump from the instruction's own
    /// position).
    #[test]
    fn a_jump_becomes_a_distance_from_the_end_of_its_instruction() {
        // JNF over one instruction: the jump is two words, so the second
        // instruction is its target. The jump is three bytes and the clear it
        // lands on starts three bytes in, so the distance is zero.
        let words = [vm::JNF, vm_code_addr(2), vm::CL, vm_reg_addr(1), vm::RET];
        let bytes = emitted(&words);
        assert_eq!(bytes[0], tag::JNF);
        assert_eq!(i16::from_le_bytes([bytes[1], bytes[2]]), 0);
        assert_eq!(bytes[3], tag::CLEAR, "the jump lands on the clear");
        assert_eq!(bytes[6], tag::RETURN);
        assert_eq!(
            bytes.len(),
            tag::SIZE_JNF + tag::SIZE_CLEAR + tag::SIZE_RETURN
        );
        // a jump over the clear lands six bytes in, so the distance is three
        let words = [vm::JNF, vm_code_addr(4), vm::CL, vm_reg_addr(1), vm::RET];
        let bytes = emitted(&words);
        assert_eq!(i16::from_le_bytes([bytes[1], bytes[2]]), 3);
        // a jump that lands between two instructions is not one
        let words = [vm::JNF, vm_code_addr(1), vm::RET];
        assert!(matches!(
            Stream::decode(&words, window(), 0),
            Err(Fault::Broken(_))
        ));
    }

    /// A distance that does not fit a `i16` is written wide, and the wide form
    /// still lands on the instruction the narrow one could not reach.
    #[test]
    fn a_long_jump_is_written_wide() {
        let mut words = vec![vm::JNF, 0];
        // 30 000 clears: more decoded bytes than a `i16` distance reaches
        for _ in 0..30_000 {
            words.push(vm::CL);
            words.push(vm_reg_addr(1));
        }
        let last = i32::try_from(words.len()).expect("a short stream");
        words.push(vm::RET);
        words[1] = vm_code_addr(last);
        let bytes = emitted(&words);
        assert_eq!(bytes[0], tag::JNF_WIDE);
        let distance = i32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]);
        assert_eq!(
            usize::try_from(distance).expect("a forward jump"),
            bytes.len() - tag::SIZE_RETURN - tag::SIZE_JNF_WIDE,
            "the jump lands on the return after the last clear"
        );
        assert_eq!(*bytes.last().expect("a return"), tag::RETURN);
    }

    /// An argument list becomes a range of one table, and the call it belongs to
    /// lives in the table beside the stream
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1994-2098`).
    #[test]
    fn an_argument_list_becomes_a_range_of_the_table() {
        // call %2 %1 with two registers
        let listed = [
            vm::CALL,
            vm_reg_addr(2),
            vm_reg_addr(1),
            2,
            vm_reg_addr(3),
            vm_reg_addr(4),
            vm::RET,
        ];
        let stream = Stream::decode(&listed, window(), 0).expect("the stream decodes");
        assert_eq!(stream.bytes()[0], tag::CALL);
        let call = stream
            .call(slot_of(stream.bytes(), 1))
            .expect("the call is there");
        assert!(!call.construct);
        assert_eq!(call.named, Name::None);
        assert_eq!(call.result, Slot::of(4), "the call's first operand");
        assert_eq!(call.callee, Slot::of(3), "the register the callee is in");
        let Arguments::Listed { start, count } = call.arguments else {
            panic!("the list is not a listed one");
        };
        assert_eq!(count, 2);
        let entries = stream.entries(start, count).expect("the list is there");
        assert_eq!(
            entries,
            [Argument::Value(Slot::of(5)), Argument::Value(Slot::of(6))]
        );
        // the same call with the caller's own list
        let spread = [vm::CALL, vm_reg_addr(2), vm_reg_addr(1), -1, vm::RET];
        let stream = Stream::decode(&spread, window(), 0).expect("the stream decodes");
        let call = stream
            .call(slot_of(stream.bytes(), 1))
            .expect("the call is there");
        assert_eq!(call.arguments, Arguments::Caller);
        // and with one value, one expansion and the caller's surplus
        let expanded = [
            vm::CALL,
            vm_reg_addr(2),
            vm_reg_addr(1),
            -2,
            3,
            0,
            vm_reg_addr(3),
            1,
            vm_reg_addr(4),
            2,
            0,
            vm::RET,
        ];
        let stream = Stream::decode(&expanded, window(), 0).expect("the stream decodes");
        let call = stream
            .call(slot_of(stream.bytes(), 1))
            .expect("the call is there");
        let Arguments::Expanded { start, count } = call.arguments else {
            panic!("the list is not an expanded one");
        };
        assert_eq!(count, 3);
        let entries = stream.entries(start, count).expect("the list is there");
        assert_eq!(
            entries,
            [
                Argument::Value(Slot::of(5)),
                Argument::Expand(Slot::of(6)),
                Argument::ExpandCaller,
            ]
        );
    }

    /// A member instruction names its member in the constant area or in a
    /// register, and the tag records which
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.h:42`, the four forms of
    /// a family).
    #[test]
    fn a_member_instruction_names_its_member_by_constant_or_register() {
        let direct = [vm::GPD, vm_reg_addr(1), vm_reg_addr(2), vm_reg_addr(0)];
        let bytes = emitted(&direct);
        assert_eq!(bytes[0], tag::READMEMBER_D);
        assert_eq!(slot_of(&bytes, 1), 3, "the result register");
        assert_eq!(slot_of(&bytes, 3), 4, "the object register");
        assert_eq!(word_of(&bytes, 5), 0, "the constant-area name");
        assert_eq!(slot_of(&bytes, 9), 0, "the read's own member site");
        assert_eq!(
            usize::from(tag::SIZES[usize::from(tag::READMEMBER_D)]),
            bytes.len()
        );
        let indirect = [vm::GPI, vm_reg_addr(1), vm_reg_addr(2), vm_reg_addr(3)];
        let bytes = emitted(&indirect);
        assert_eq!(bytes[0], tag::READMEMBER_I);
        assert_eq!(slot_of(&bytes, 5), 5, "the name register");
        // the ignore flag is the low bit of the tag and moves no operand
        let ignoring = [vm::GPDS, vm_reg_addr(1), vm_reg_addr(2), vm_reg_addr(0)];
        assert_eq!(emitted(&ignoring)[0], tag::READMEMBER_DI);
        // a write's flags are the low two bits and its form the bit above them
        let write = [vm::SPDEH, vm_reg_addr(2), vm_reg_addr(0), vm_reg_addr(3)];
        let stream = Stream::decode(&write, window(), 1).expect("the stream decodes");
        assert_eq!(stream.bytes()[0], tag::WRITEMEMBER_DEH);
        assert_eq!(slot_of(stream.bytes(), 7), 5, "the value register");
        assert_eq!(slot_of(stream.bytes(), 9), 0, "the write's own member site");
        assert_eq!(stream.bytes().len(), 11);
        let write = [vm::SPI, vm_reg_addr(2), vm_reg_addr(3), vm_reg_addr(1)];
        let stream = Stream::decode(&write, window(), 0).expect("the stream decodes");
        assert_eq!(stream.bytes()[0], tag::WRITEMEMBER_I);
        assert_eq!(
            slot_of(stream.bytes(), 9),
            0,
            "the indirect write still carries a site index"
        );
        assert_eq!(stream.bytes().len(), 11);
    }

    /// The five instructions a script spends its time in are the five shortest,
    /// and a call is one index into its table whatever its operands hold.
    #[test]
    fn the_frequent_instructions_are_the_shortest() {
        assert_eq!(tag::SIZES[usize::from(tag::COPY)], 5, "tag and two slots");
        assert_eq!(
            tag::SIZES[usize::from(tag::OPERATEREG)],
            6,
            "and an operator"
        );
        assert_eq!(
            tag::SIZES[usize::from(tag::CONST)],
            7,
            "and a constant index"
        );
        assert_eq!(tag::SIZES[usize::from(tag::JNF)], 3, "tag and a distance");
        assert_eq!(tag::SIZES[usize::from(tag::JMP)], 3);
        assert_eq!(
            tag::SIZES[usize::from(tag::CALL)],
            3,
            "tag and a call index"
        );
        assert_eq!(tag::SIZES[usize::from(tag::STEPREG_UP)], 3);
        assert_eq!(tag::SIZES[usize::from(tag::LESS)], 5);
        assert_eq!(tag::SIZES[usize::from(tag::EQUAL)], 5);
        assert_eq!(tag::SIZES[usize::from(tag::RETURN)], 1);
        assert!(
            tag::SIZES[usize::from(tag::COPY)] * 4 <= 20,
            "four copies fit in the space one decoded structure took"
        );
        // a fused pair is shorter than the two instructions it replaces; the
        // comparison is between constants, so it is made at compile time
        const _: () = assert!(tag::SIZE_COPY_OPERATEREG < tag::SIZE_COPY + tag::SIZE_OPERATEREG);
        const _: () = assert!(tag::SIZE_LESS_JNF < tag::SIZE_LESS + tag::SIZE_JNF);
        const _: () = assert!(tag::SIZE_CONST_LESS < tag::SIZE_CONST + tag::SIZE_LESS);
    }

    /// A copy into the register an operator reads and that operator are one
    /// instruction, and the copy runs before the operator reads it
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1010-1043`, the
    /// operator's left operand, and `:869-880`, the copy).
    #[test]
    fn a_copy_and_the_operator_it_feeds_are_one_instruction() {
        let words = [
            vm::CP,
            vm_reg_addr(1),
            vm_reg_addr(2),
            vm::ADD,
            vm_reg_addr(1),
            vm_reg_addr(3),
            vm::RET,
        ];
        let bytes = emitted(&words);
        assert_eq!(bytes[0], tag::COPY_OPERATEREG);
        assert_eq!(slot_of(&bytes, 1), 3, "the register the copy writes");
        assert_eq!(slot_of(&bytes, 3), 4, "the register the copy reads");
        assert_eq!(bytes[5], 8, "the operator is the addition");
        assert_eq!(slot_of(&bytes, 6), 5, "the register the operator reads");
        assert_eq!(bytes.len(), tag::SIZE_COPY_OPERATEREG + tag::SIZE_RETURN);
        assert_eq!(bytes[8], tag::RETURN);
    }

    /// A pair is not fused when its second half is the target of a jump: that
    /// position must stay one the stream can start at.
    #[test]
    fn a_pair_is_not_fused_when_its_second_half_is_a_target() {
        // the jump lands on the operator, which is the copy's second half
        let words = [
            vm::CP,
            vm_reg_addr(1),
            vm_reg_addr(2),
            vm::ADD,
            vm_reg_addr(1),
            vm_reg_addr(3),
            vm::JMP,
            vm_code_addr(-3),
            vm::RET,
        ];
        let bytes = emitted(&words);
        assert_eq!(bytes[0], tag::COPY);
        assert_eq!(bytes[tag::SIZE_COPY], tag::OPERATEREG);
    }

    /// A comparison and the jump that reads its flag are one instruction, and
    /// the distance still lands on the instruction the jump named
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:898-970`).
    #[test]
    fn a_comparison_and_the_jump_it_feeds_are_one_instruction() {
        // the jump lands on the return after it
        let words = [
            vm::CLT,
            vm_reg_addr(1),
            vm_reg_addr(2),
            vm::JNF,
            vm_code_addr(2),
            vm::RET,
        ];
        let bytes = emitted(&words);
        assert_eq!(bytes[0], tag::LESS_JNF);
        assert_eq!(slot_of(&bytes, 1), 3);
        assert_eq!(slot_of(&bytes, 3), 4);
        assert_eq!(i16::from_le_bytes([bytes[5], bytes[6]]), 0);
        assert_eq!(bytes.len(), tag::SIZE_LESS_JNF + tag::SIZE_RETURN);
        assert_eq!(bytes[tag::SIZE_LESS_JNF], tag::RETURN);
    }

    /// A constant and the comparison that reads its register are one
    /// instruction, and the constant keeps its slot
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1244-1252`).
    #[test]
    fn a_constant_and_the_comparison_it_feeds_are_one_instruction() {
        let words = [
            vm::CONST,
            vm_reg_addr(1),
            vm_reg_addr(0),
            vm::CLT,
            vm_reg_addr(1),
            vm_reg_addr(2),
            vm::RET,
        ];
        let bytes = emitted(&words);
        assert_eq!(bytes[0], tag::CONST_LESS);
        assert_eq!(slot_of(&bytes, 1), 3);
        assert_eq!(word_of(&bytes, 3), 0, "the constant-area index");
        assert_eq!(slot_of(&bytes, 7), 3, "the comparison's left operand");
        assert_eq!(slot_of(&bytes, 9), 4, "the comparison's right operand");
        assert_eq!(bytes.len(), tag::SIZE_CONST_LESS + tag::SIZE_RETURN);
    }

    /// A constant, the comparison that reads its register and the jump that
    /// reads the flag are one instruction, and the jump still lands on the
    /// instruction it named
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:898-970` and
    /// `:1244-1252`). The generator loads the bound into the comparison's right
    /// operand, so that is the shape the test writes.
    #[test]
    fn a_constant_comparison_and_the_jump_it_feeds_are_one_instruction() {
        let words = [
            vm::CONST,
            vm_reg_addr(2),
            vm_reg_addr(0),
            vm::CLT,
            vm_reg_addr(1),
            vm_reg_addr(2),
            vm::JNF,
            vm_code_addr(2),
            vm::RET,
        ];
        let bytes = emitted(&words);
        assert_eq!(bytes[0], tag::CONST_LESS_JNF);
        assert_eq!(
            slot_of(&bytes, 1),
            4,
            "the register the constant is stored in"
        );
        assert_eq!(word_of(&bytes, 3), 0, "the constant-area index");
        assert_eq!(slot_of(&bytes, 7), 3, "the comparison's left operand");
        assert_eq!(slot_of(&bytes, 9), 4, "the comparison's right operand");
        assert_eq!(i16::from_le_bytes([bytes[11], bytes[12]]), 0);
        assert_eq!(bytes.len(), tag::SIZE_CONST_LESS_JNF + tag::SIZE_RETURN);
        assert_eq!(bytes[tag::SIZE_CONST_LESS_JNF], tag::RETURN);
    }

    /// A step of a counted loop and the jump back to its head are one
    /// instruction, and the tag names the step's direction
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:869-880` and
    /// `:952-970`).
    #[test]
    fn a_step_and_the_jump_that_ends_the_loop_are_one_instruction() {
        for (step, expected) in [
            (vm::INC, tag::STEPREG_UP_JMP),
            (vm::DEC, tag::STEPREG_DOWN_JMP),
        ] {
            let words = [step, vm_reg_addr(1), vm::JMP, vm_code_addr(2), vm::RET];
            let bytes = emitted(&words);
            assert_eq!(bytes[0], expected);
            assert_eq!(slot_of(&bytes, 1), 3, "the register the step writes");
            assert_eq!(i16::from_le_bytes([bytes[3], bytes[4]]), 0);
            assert_eq!(bytes.len(), tag::SIZE_STEPREG_UP_JMP + tag::SIZE_RETURN);
            assert_eq!(bytes[tag::SIZE_STEPREG_UP_JMP], tag::RETURN);
        }
    }

    /// The truth or falsity of a value and the jump that reads the flag are one
    /// instruction, and the tag names which flag the first half sets
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:898-970`).
    #[test]
    fn a_flag_and_the_jump_it_feeds_are_one_instruction() {
        for (flag, expected) in [(vm::TT, tag::TRUTH_JNF), (vm::TF, tag::FALSITY_JNF)] {
            let words = [flag, vm_reg_addr(1), vm::JNF, vm_code_addr(2), vm::RET];
            let bytes = emitted(&words);
            assert_eq!(bytes[0], expected);
            assert_eq!(slot_of(&bytes, 1), 3, "the register the flag reads");
            assert_eq!(i16::from_le_bytes([bytes[3], bytes[4]]), 0);
            assert_eq!(bytes.len(), tag::SIZE_TRUTH_JNF + tag::SIZE_RETURN);
            assert_eq!(bytes[tag::SIZE_TRUTH_JNF], tag::RETURN);
        }
    }

    /// Points the jump whose distance operand is the last word of `words` at a
    /// return past a run long enough that its distance does not fit a `i16`.
    fn point_past_a_long_run(words: &mut Vec<i32>, jump_at: usize) {
        let operand = words.len() - 1;
        for _ in 0..30_000 {
            words.push(vm::CL);
            words.push(vm_reg_addr(1));
        }
        let target = i32::try_from(words.len()).expect("a short stream");
        words.push(vm::RET);
        let jump_at = i32::try_from(jump_at).expect("a short stream");
        words[operand] = vm_code_addr(target - jump_at);
    }

    /// Each fused pair whose jump is out of a `i16` distance is written wide,
    /// and the wide distance still lands on the instruction the jump named.
    #[test]
    fn a_long_fused_jump_of_each_pair_is_written_wide() {
        // the step and the jump that ends the loop
        let mut words = vec![vm::INC, vm_reg_addr(1), vm::JMP, 0];
        point_past_a_long_run(&mut words, 2);
        let bytes = emitted(&words);
        assert_eq!(bytes[0], tag::STEPREG_UP_JMP_WIDE);
        let distance = i32::from_le_bytes([bytes[3], bytes[4], bytes[5], bytes[6]]);
        assert_eq!(
            usize::try_from(distance).expect("a forward jump"),
            bytes.len() - tag::SIZE_RETURN - tag::SIZE_STEPREG_UP_JMP_WIDE
        );
        // the flag and the jump that reads it
        let mut words = vec![vm::TT, vm_reg_addr(1), vm::JNF, 0];
        point_past_a_long_run(&mut words, 2);
        let bytes = emitted(&words);
        assert_eq!(bytes[0], tag::TRUTH_JNF_WIDE);
        let distance = i32::from_le_bytes([bytes[3], bytes[4], bytes[5], bytes[6]]);
        assert_eq!(
            usize::try_from(distance).expect("a forward jump"),
            bytes.len() - tag::SIZE_RETURN - tag::SIZE_TRUTH_JNF_WIDE
        );
        // the constant comparison and the jump that reads the flag
        let mut words = vec![
            vm::CONST,
            vm_reg_addr(2),
            vm_reg_addr(0),
            vm::CLT,
            vm_reg_addr(1),
            vm_reg_addr(2),
            vm::JNF,
            0,
        ];
        point_past_a_long_run(&mut words, 6);
        let bytes = emitted(&words);
        assert_eq!(bytes[0], tag::CONST_LESS_JNF_WIDE);
        let distance = i32::from_le_bytes([bytes[11], bytes[12], bytes[13], bytes[14]]);
        assert_eq!(
            usize::try_from(distance).expect("a forward jump"),
            bytes.len() - tag::SIZE_RETURN - tag::SIZE_CONST_LESS_JNF_WIDE
        );
    }

    /// A fused compare-and-jump whose target is out of a `i16` distance is
    /// written wide.
    #[test]
    fn a_long_fused_jump_is_written_wide() {
        let mut words = vec![vm::CLT, vm_reg_addr(1), vm_reg_addr(2), vm::JNF, 0];
        for _ in 0..30_000 {
            words.push(vm::CL);
            words.push(vm_reg_addr(1));
        }
        let last = i32::try_from(words.len()).expect("a short stream");
        words.push(vm::RET);
        // the jump sits at word 3, so the distance is the return's word less it
        words[4] = vm_code_addr(last - 3);
        let bytes = emitted(&words);
        assert_eq!(bytes[0], tag::LESS_JNF_WIDE);
        let distance = i32::from_le_bytes([bytes[5], bytes[6], bytes[7], bytes[8]]);
        assert_eq!(
            usize::try_from(distance).expect("a forward jump"),
            bytes.len() - tag::SIZE_RETURN - tag::SIZE_LESS_JNF_WIDE
        );
    }

    /// Every member instruction the decoder can produce encodes to a tag of its
    /// own family, and the tag names back the form, the flags and the direction
    /// it was built from. The tag is the packing, so a family that is one tag
    /// short puts its last combination in the next family — with the same
    /// length, which is why nothing else notices.
    #[test]
    fn a_member_tag_names_the_form_and_flags_it_was_built_from() {
        let operator = Operator::Add;
        let slot = Slot::of(3);
        let name = Name::Constant(0);
        // one case per member instruction: the tag it writes, the family's
        // bounds, and what the tag names back
        let cases: Vec<(Op, u8, u8)> = vec![
            (
                Op::ReadMember {
                    form: Form::Direct,
                    flags: MemberFlags::NONE,
                    dst: slot,
                    object: slot,
                    name,
                },
                tag::READMEMBER_D,
                tag::READMEMBER_II,
            ),
            (
                Op::ReadMember {
                    form: Form::Indirect,
                    flags: MemberFlags::IGNORE_PROPERTY,
                    dst: slot,
                    object: slot,
                    name,
                },
                tag::READMEMBER_D,
                tag::READMEMBER_II,
            ),
            (
                Op::DeleteMember {
                    form: Form::Indirect,
                    dst: slot,
                    object: slot,
                    name,
                },
                tag::DELETEMEMBER_D,
                tag::DELETEMEMBER_I,
            ),
            (
                Op::TypeOfMember {
                    form: Form::Indirect,
                    flags: MemberFlags::MUST_EXIST,
                    dst: slot,
                    object: slot,
                    name,
                },
                tag::TYPEOFMEMBER_D,
                tag::TYPEOFMEMBER_I,
            ),
            (
                Op::StepMember {
                    up: true,
                    form: PropertyForm::Closure,
                    target: slot,
                    object: slot,
                    name,
                },
                tag::STEPMEMBER_DU,
                tag::STEPMEMBER_CD,
            ),
            (
                Op::OperateMember {
                    operator,
                    form: PropertyForm::Indirect,
                    target: slot,
                    object: slot,
                    name,
                    parameter: slot,
                },
                tag::OPERATEMEMBER_D,
                tag::OPERATEMEMBER_C,
            ),
        ];
        for (op, first, last) in cases {
            let mut out = Vec::new();
            encode(
                &op,
                false,
                &mut out,
                &mut Vec::new(),
                &mut Vec::new(),
                &mut Vec::new(),
            )
            .expect("the encoding carries the instruction");
            let value = out[0];
            assert!(
                (first..=last).contains(&value),
                "tag {value} is outside its family {first}..={last}"
            );
            assert_eq!(
                usize::from(tag::SIZES[usize::from(value)]),
                out.len(),
                "the tag's length is the instruction's"
            );
        }
        // a write: every form of every flag set, and the tag names both back
        for form in [Form::Direct, Form::Indirect] {
            for flags in [
                MemberFlags::NONE,
                MemberFlags::ENSURE,
                MemberFlags::ENSURE | MemberFlags::HIDDEN,
                MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY,
            ] {
                let op = Op::WriteMember {
                    form,
                    flags,
                    object: slot,
                    name,
                    value: slot,
                };
                let mut out = Vec::new();
                encode(
                    &op,
                    false,
                    &mut out,
                    &mut Vec::new(),
                    &mut Vec::new(),
                    &mut Vec::new(),
                )
                .expect("the encoding carries the write");
                let value = out[0];
                assert!(
                    (tag::WRITEMEMBER_D..=tag::WRITEMEMBER_IEI).contains(&value),
                    "the write's tag {value} is outside its family"
                );
                let code = value - tag::WRITEMEMBER_D;
                assert_eq!(tag::write_member_form_of(code), form);
                assert_eq!(tag::write_member_flags_of(code), flags);
                assert_eq!(usize::from(tag::SIZES[usize::from(value)]), out.len());
            }
        }
        // a read names its form and its flags back too
        for form in [Form::Direct, Form::Indirect] {
            for flags in [MemberFlags::NONE, MemberFlags::IGNORE_PROPERTY] {
                let op = Op::ReadMember {
                    form,
                    flags,
                    dst: slot,
                    object: slot,
                    name,
                };
                let mut out = Vec::new();
                encode(
                    &op,
                    false,
                    &mut out,
                    &mut Vec::new(),
                    &mut Vec::new(),
                    &mut Vec::new(),
                )
                .expect("the encoding carries the read");
                let code = out[0] - tag::READMEMBER_D;
                assert_eq!(tag::read_member_form_of(code), form);
                assert_eq!(tag::read_member_flags_of(code), flags);
            }
        }
    }

    /// Every tag introduces one instruction of the length it names.
    #[test]
    fn every_tag_introduces_one_instruction_of_the_length_it_names() {
        for value in 0..tag::COUNT {
            let value = u8::try_from(value).expect("a tag is a byte");
            assert_ne!(
                tag::SIZES[usize::from(value)],
                0,
                "tag {value} introduces no instruction"
            );
        }
    }
}
