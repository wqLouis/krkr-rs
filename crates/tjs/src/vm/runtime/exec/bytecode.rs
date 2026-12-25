//! The compiled-script container: the reader that turns its bytes into the
//! block the executor runs.
//!
//! A script storage may hold text or a compiled block. The block is the
//! container this module reads: the constant pool, the contexts with their
//! code and their constants, and the top-level index. What comes out is a
//! [`Block`] — the same structure the front end's compile produces — so the
//! machine runs a compiled storage through exactly the path it runs a text
//! one: one block type, one executor, one decoder.
//!
//! # The container
//!
//! Every number is little-endian, and every section is introduced by its own
//! four-byte tag:
//!
//! ```text
//! offset 0    8    "TJS2100\0"            the container's tag
//! offset 8    4    u32                    the file's own size
//! offset 12   4    "DATA"                 the constant pool's tag
//! offset 16   4    u32                    the pool's size, its own tag and
//!                                         size field included
//! offset 20   ..   the constant pool
//! offset 12+N 4    "OBJS"                 the object section's tag
//!         +4  4    u32                    the section's size
//!         +8  4    i32                    the top-level object's index
//!         +12 4    u32                    the object count
//!         +16 ..   one record per object
//! ```
//!
//! The pool holds seven arrays in this order: signed bytes, signed shorts,
//! signed integers, signed long integers, reals, strings, and byte strings.
//! Every array starts with its own count. The byte array is padded to a
//! four-byte boundary, the short array to a four-byte boundary (two padding
//! bytes when its count is odd), every string to a four-byte boundary (two
//! padding bytes when its length in code units is odd), and every byte
//! string to a four-byte boundary.
//!
//! An object record starts with the `TJS2` tag and the record's own size,
//! then the twelve context fields, the source positions, the code, the
//! constant slots, the super-class places and the member list. The code is a
//! run of sixteen-bit words, and every register and code operand in it is an
//! *index*: a register number and a word position. [`translate`] scales them
//! into the addresses the decoder and the frame use, which is the one step
//! between the container and the block.
//!
//! # What the container does not carry
//!
//! Two things a text script has are absent, and both are absent from the
//! container itself rather than from this reader:
//!
//! * An object constant — a constant array or a constant dictionary — has no
//!   representation. Its slot is the null object's kind, and a slot of that
//!   kind is the null object, which is what every reader of this container
//!   sees.
//! * The script's text is not stored, so the block has no line table and the
//!   container's source positions name places in a text nobody kept. They are
//!   read and dropped: a failure in a compiled script names its block and its
//!   message, not a line of text it never had.
//!
//! # The order the contexts are built in
//!
//! A context's constant area can name another context: that is the value a
//! declared function is. The value holds the object itself, so the named
//! context must exist first, and the contexts are built from the last to the
//! first. The container is written by a compiler that makes a context before
//! the context that holds it, so a constant always names a later context; one
//! that names its own context or an earlier one has no object to hold and
//! refuses the file.

use std::rc::Rc;

use crate::vm::codegen::context::ContextType;
use crate::vm::codegen::opcode::{vm as opcode, vm_code_addr, vm_reg_addr};
use crate::vm::runtime::object::{Dispatch, ObjectError};
use crate::vm::runtime::octet::Octet;
use crate::vm::runtime::string::TjsString;
use crate::vm::runtime::variant::{Closure, Variant};

use super::Fault;
use super::build::{Block, ContextRecord, Line, Relations};
use super::context::{ContextObject, PropertyAccessors};
use super::decode::{self, ArgKind, TailKind};
use super::frame::Code;
use super::super_class::SuperClass;

/// The tag every compiled script starts with.
pub const TAG: &[u8; 8] = b"TJS2100\0";

/// Whether `bytes` are a compiled script's container.
///
/// The check reads the container's whole tag, so a text script that happens
/// to start with the same four characters is not one.
pub fn is_bytecode(bytes: &[u8]) -> bool {
    bytes.starts_with(TAG)
}

/// The kinds of a constant slot.
///
/// A slot is the two sixteen-bit values the container carries: the kind, and
/// the index of the value in the pool array of that kind.
mod kind {
    /// The empty value.
    pub const VOID: i32 = 0;
    /// The null object.
    pub const OBJECT: i32 = 1;
    /// The object of a context of the block.
    pub const INTER_OBJECT: i32 = 2;
    /// A string.
    pub const STRING: i32 = 3;
    /// A byte string.
    pub const OCTET: i32 = 4;
    /// A real number.
    pub const REAL: i32 = 5;
    /// An integer that fits a signed byte.
    pub const BYTE: i32 = 6;
    /// An integer that fits a signed short.
    pub const SHORT: i32 = 7;
    /// An integer that fits a signed 32-bit value.
    pub const INTEGER: i32 = 8;
    /// An integer that fits a signed 64-bit value.
    pub const LONG: i32 = 9;
}

/// The text every refused container reads as.
const BROKEN_MESSAGE: &str = "Bytecode read error. File is broken or it's not bytecode file.";

/// The reason a compiled script could not become a block.
///
/// Every branch says which field of the container could not be used, and the
/// text is the one failure a refused container reads as. A container that is
/// not the one this reader knows is refused here rather than decoded into
/// something else: no field is guessed, and no constant is substituted.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BytecodeError {
    /// The file does not start with the container's tag.
    #[error("{}", BROKEN_MESSAGE)]
    NotBytecode,

    /// The size the file declares is not the size it has.
    #[error("{}", BROKEN_MESSAGE)]
    Size {
        /// The size the file declares.
        declared: u32,
        /// The size the file has.
        actual: usize,
    },

    /// A section's tag is not where the layout puts it.
    #[error("{}", BROKEN_MESSAGE)]
    Tag {
        /// The section whose tag was read.
        section: &'static str,
        /// The tag the layout puts there.
        expected: &'static str,
        /// The four bytes the file holds.
        found: [u8; 4],
    },

    /// The file ends before a value the layout requires.
    #[error("{}", BROKEN_MESSAGE)]
    Truncated {
        /// What the reader was reading.
        what: &'static str,
    },

    /// A count, a length or an index is outside what the file can hold.
    #[error("{}", BROKEN_MESSAGE)]
    Invalid {
        /// The field that cannot be used.
        what: &'static str,
    },

    /// A constant names an entry its pool does not hold.
    #[error("{}", BROKEN_MESSAGE)]
    ConstantIndex {
        /// The pool the constant reads.
        constant: &'static str,
        /// The index the slot holds.
        index: i32,
        /// The number of entries the pool holds.
        count: usize,
    },

    /// A constant slot's kind is not one the container carries.
    #[error("{}", BROKEN_MESSAGE)]
    ConstantKind {
        /// The kind the slot holds.
        kind: i32,
    },

    /// A constant or a relation names a context the block does not hold.
    #[error("{}", BROKEN_MESSAGE)]
    ContextIndex {
        /// The index the value holds.
        index: i32,
        /// The number of contexts the block holds.
        count: usize,
    },

    /// A constant or a relation names a context the block does not hold, or one
    /// that is not built yet.
    ///
    /// A context's constant area holds the objects of the contexts it
    /// declares, and the container lists a context before the contexts it
    /// holds. A constant that names its own context or an earlier one is a
    /// container no compiler of this format writes.
    #[error("{}", BROKEN_MESSAGE)]
    ContextNotBuilt {
        /// The context the constant names.
        index: usize,
    },

    /// A member names a context the block does not hold.
    #[error("{}", BROKEN_MESSAGE)]
    MemberIndex {
        /// The context whose member list it is.
        context: usize,
        /// The context the member names.
        member: i32,
        /// The number of contexts the block holds.
        count: usize,
    },

    /// A context contributes members but no parent to contribute them to.
    #[error("{}", BROKEN_MESSAGE)]
    MemberWithoutParent {
        /// The context whose member list it is.
        context: usize,
    },

    /// The container has no top-level context.
    #[error("{}", BROKEN_MESSAGE)]
    NoTopLevel,

    /// The container holds more than one top-level context.
    #[error("{}", BROKEN_MESSAGE)]
    TopLevels {
        /// The number of top-level contexts the block holds.
        count: usize,
    },

    /// The top-level index does not name the context the block's top level is.
    #[error("{}", BROKEN_MESSAGE)]
    TopLevel {
        /// The index the container holds.
        index: i32,
        /// The index of the context that is the block's top level.
        expected: usize,
    },

    /// A context's code stream does not decode.
    ///
    /// An operand is outside the frame's window, a jump is outside the
    /// stream, or an instruction does not fit the words it occupies.
    #[error("{}", BROKEN_MESSAGE)]
    Stream {
        /// The context whose stream it is.
        context: usize,
        /// The failure the decode reported.
        #[source]
        error: Fault,
    },

    /// The object surface refused a member the container registers.
    #[error("{}", BROKEN_MESSAGE)]
    Object(#[from] ObjectError),
}

/// The padding that follows `count` one-byte elements.
fn pad_bytes(count: usize) -> usize {
    count.next_multiple_of(4) - count
}

/// The padding that follows `count` two-byte elements.
///
/// Such an array is padded to a four-byte boundary as well, so an odd count
/// is followed by **two** bytes and not one: one byte would leave the reader
/// one byte short of the next array, and every value after it would be read
/// from the wrong place.
fn pad_words(count: usize) -> usize {
    if count.is_multiple_of(2) { 0 } else { 2 }
}

/// Reads the container's bytes.
struct Reader<'a> {
    /// The whole file.
    bytes: &'a [u8],
    /// How far the reader has got.
    position: usize,
}

impl<'a> Reader<'a> {
    /// A reader at the start of `bytes`.
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    /// How far the reader has got.
    fn position(&self) -> usize {
        self.position
    }

    /// The number of bytes left in the file.
    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.position)
    }

    /// Take the next `count` bytes.
    fn take(&mut self, count: usize, what: &'static str) -> Result<&'a [u8], BytecodeError> {
        let end = self
            .position
            .checked_add(count)
            .ok_or(BytecodeError::Invalid { what })?;
        let slice = self
            .bytes
            .get(self.position..end)
            .ok_or(BytecodeError::Truncated { what })?;
        self.position = end;
        Ok(slice)
    }

    /// Skip the next `count` bytes.
    fn skip(&mut self, count: usize, what: &'static str) -> Result<(), BytecodeError> {
        self.take(count, what).map(|_| ())
    }

    /// The next byte.
    fn u8(&mut self, what: &'static str) -> Result<u8, BytecodeError> {
        Ok(self.take(1, what)?[0])
    }

    /// The next signed byte.
    fn i8(&mut self, what: &'static str) -> Result<i8, BytecodeError> {
        Ok(i8::from_le_bytes([self.u8(what)?]))
    }

    /// The next sixteen-bit value.
    fn u16(&mut self, what: &'static str) -> Result<u16, BytecodeError> {
        let bytes = self.take(2, what)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    /// The next signed sixteen-bit value.
    fn i16(&mut self, what: &'static str) -> Result<i16, BytecodeError> {
        let bytes = self.take(2, what)?;
        Ok(i16::from_le_bytes([bytes[0], bytes[1]]))
    }

    /// The next thirty-two-bit value.
    fn u32(&mut self, what: &'static str) -> Result<u32, BytecodeError> {
        let bytes = self.take(4, what)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    /// The next signed thirty-two-bit value.
    fn i32(&mut self, what: &'static str) -> Result<i32, BytecodeError> {
        let bytes = self.take(4, what)?;
        Ok(i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    /// The next signed sixty-four-bit value.
    fn i64(&mut self, what: &'static str) -> Result<i64, BytecodeError> {
        let bytes = self.take(8, what)?;
        Ok(i64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    /// The next real value.
    fn f64(&mut self, what: &'static str) -> Result<f64, BytecodeError> {
        let bytes = self.take(8, what)?;
        Ok(f64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    /// The next count, as a number of elements this file can hold.
    ///
    /// Every counted element takes at least one byte, so a count larger than
    /// what is left names a truncated file; the check also keeps the
    /// allocation a count asks for inside the file's own size.
    fn count(&mut self, what: &'static str) -> Result<usize, BytecodeError> {
        let count = self.u32(what)?;
        let count = usize::try_from(count).map_err(|_| BytecodeError::Invalid { what })?;
        if count > self.remaining() {
            return Err(BytecodeError::Truncated { what });
        }
        Ok(count)
    }

    /// The next four-byte value as a context index, or no context for `-1`.
    fn relation(&mut self, what: &'static str) -> Result<Option<usize>, BytecodeError> {
        let index = self.i32(what)?;
        match index {
            -1 => Ok(None),
            index => usize::try_from(index)
                .map(Some)
                .map_err(|_| BytecodeError::Invalid { what }),
        }
    }
}

/// One entry of a pool, by the index a slot holds.
fn pool_entry<'pool, T>(
    pool: &'pool [T],
    index: i16,
    constant: &'static str,
) -> Result<&'pool T, BytecodeError> {
    let place = usize::try_from(index).map_err(|_| BytecodeError::ConstantIndex {
        constant,
        index: i32::from(index),
        count: pool.len(),
    })?;
    pool.get(place).ok_or(BytecodeError::ConstantIndex {
        constant,
        index: i32::from(index),
        count: pool.len(),
    })
}

/// The container's constant pool.
///
/// A slot names one entry of one array, so the arrays are kept apart and a
/// slot is read by its kind. The strings and the byte strings are values
/// already, because every slot that names one shares it.
#[derive(Default)]
struct Pool {
    /// The signed-byte constants.
    bytes: Vec<i8>,
    /// The signed-short constants, widened to the runtime's integer.
    shorts: Vec<i32>,
    /// The signed 32-bit constants, widened to the runtime's integer.
    integers: Vec<i64>,
    /// The signed 64-bit constants.
    longs: Vec<i64>,
    /// The real constants.
    reals: Vec<f64>,
    /// The string constants.
    strings: Vec<TjsString>,
    /// The byte-string constants.
    octets: Vec<Octet>,
}

impl Pool {
    /// Reads the pool, leaving the reader at the object section.
    fn read(reader: &mut Reader<'_>) -> Result<Self, BytecodeError> {
        let mut pool = Self::default();

        let count = reader.count("the byte-constant count")?;
        for _ in 0..count {
            pool.bytes.push(reader.i8("a byte constant")?);
        }
        reader.skip(pad_bytes(count), "the byte constants' padding")?;

        let count = reader.count("the short-constant count")?;
        for _ in 0..count {
            pool.shorts.push(i32::from(reader.i16("a short constant")?));
        }
        reader.skip(pad_words(count), "the short constants' padding")?;

        let count = reader.count("the integer-constant count")?;
        for _ in 0..count {
            pool.integers
                .push(i64::from(reader.i32("an integer constant")?));
        }

        let count = reader.count("the long-constant count")?;
        for _ in 0..count {
            pool.longs.push(reader.i64("a long constant")?);
        }

        let count = reader.count("the real-constant count")?;
        for _ in 0..count {
            pool.reals.push(reader.f64("a real constant")?);
        }

        let count = reader.count("the string-constant count")?;
        for _ in 0..count {
            let length = reader.count("a string's length")?;
            let mut units = Vec::with_capacity(length);
            for _ in 0..length {
                units.push(reader.u16("a string's character")?);
            }
            reader.skip(pad_words(length), "a string's padding")?;
            pool.strings.push(TjsString::from(units));
        }

        let count = reader.count("the byte-string count")?;
        for _ in 0..count {
            let length = reader.count("a byte string's length")?;
            let bytes = reader.take(length, "a byte string's bytes")?;
            reader.skip(pad_bytes(length), "a byte string's padding")?;
            pool.octets.push(Octet::from_slice(bytes));
        }

        Ok(pool)
    }

    /// The string a name index names.
    fn string(&self, index: i32) -> Result<TjsString, BytecodeError> {
        let index = i16::try_from(index).map_err(|_| BytecodeError::ConstantIndex {
            constant: "string",
            index,
            count: self.strings.len(),
        })?;
        Ok(pool_entry(&self.strings, index, "string")?.clone())
    }

    /// The value a slot holds.
    ///
    /// The one kind this is not for is [`kind::INTER_OBJECT`], whose value is
    /// another context's object, and the caller resolves that itself.
    fn value(&self, kind: i32, index: i16) -> Result<Variant, BytecodeError> {
        match kind {
            // neither slot reads its index: the empty value has one spelling,
            // and every object constant is the null object
            kind::VOID => Ok(Variant::Void),
            kind::OBJECT => Ok(Variant::Object(Closure::null())),
            kind::STRING => Ok(Variant::String(
                pool_entry(&self.strings, index, "string")?.clone(),
            )),
            kind::OCTET => Ok(Variant::Octet(
                pool_entry(&self.octets, index, "byte-string")?.clone(),
            )),
            kind::REAL => Ok(Variant::Real(*pool_entry(&self.reals, index, "real")?)),
            kind::BYTE => Ok(Variant::Integer(i64::from(*pool_entry(
                &self.bytes,
                index,
                "byte",
            )?))),
            kind::SHORT => Ok(Variant::Integer(i64::from(*pool_entry(
                &self.shorts,
                index,
                "short",
            )?))),
            kind::INTEGER => Ok(Variant::Integer(*pool_entry(
                &self.integers,
                index,
                "integer",
            )?)),
            kind::LONG => Ok(Variant::Integer(*pool_entry(&self.longs, index, "long")?)),
            kind => Err(BytecodeError::ConstantKind { kind }),
        }
    }
}

/// One context of the container, as the file describes it.
struct RawContext {
    /// The index of the context that holds this one.
    parent: Option<usize>,
    /// The name the context is registered under.
    name: Option<TjsString>,
    /// The kind of the context.
    kind: ContextType,
    /// The greatest number of local variables the context held.
    max_variable_count: i32,
    /// The registers the context kind reserves for the receiver.
    variable_reserve_count: i32,
    /// The greatest number of temporaries the context needs.
    max_frame_count: i32,
    /// The number of the function's declared arguments.
    func_decl_arg_count: i32,
    /// The base of the function's unnamed argument array.
    func_decl_unnamed_arg_array_base: i32,
    /// The base of the function's collapsed argument, or `-1` for none.
    func_decl_collapse_base: i32,
    /// The index of the context of the property's setter.
    prop_setter: Option<usize>,
    /// The index of the context of the property's getter.
    prop_getter: Option<usize>,
    /// The index of the context of the super-class proxy.
    super_class_getter: Option<usize>,
    /// The code stream, still in the container's index form.
    code: Vec<i32>,
    /// The constant slots, as a kind and a pool index.
    data: Vec<(i16, i16)>,
    /// The places in the super-class proxy's own code where the super class
    /// is evaluated.
    super_class_places: Vec<i32>,
    /// The members the context contributes to its parent, as the member's
    /// name and the context it holds.
    members: Vec<(TjsString, i32)>,
}

/// The whole container, read and checked.
struct Container {
    /// The constant pool.
    pool: Pool,
    /// The contexts, in the container's order.
    contexts: Vec<RawContext>,
    /// The index of the top-level context.
    top_level: usize,
}

/// Reads a compiled script into the block the executor runs.
///
/// # Errors
///
/// [`BytecodeError`]: a file that is not this container, a field the layout
/// cannot use, a constant that names something the file does not hold, and a
/// code stream the decoder refuses. No field is guessed and no constant is
/// substituted, so a file this entry accepts is a file the machine can run.
pub fn load(bytes: &[u8]) -> Result<Block, BytecodeError> {
    Container::read(bytes)?.build()
}

impl Container {
    /// Reads the container's sections.
    fn read(bytes: &[u8]) -> Result<Self, BytecodeError> {
        let mut reader = Reader::new(bytes);
        // the writer emits one eight-byte file tag, and the file's size
        // follows it
        let tag = reader.take(TAG.len(), "the container's tag")?;
        if tag != TAG {
            return Err(BytecodeError::NotBytecode);
        }
        let declared = reader.u32("the file's size")?;
        match usize::try_from(declared) {
            Ok(size) if size == bytes.len() => {}
            _ => {
                return Err(BytecodeError::Size {
                    declared,
                    actual: bytes.len(),
                });
            }
        }

        let tag = reader.take(4, "the constant pool's tag")?;
        if tag != b"DATA" {
            return Err(BytecodeError::Tag {
                section: "constant pool",
                expected: "DATA",
                found: [tag[0], tag[1], tag[2], tag[3]],
            });
        }
        let pool_size = reader.u32("the constant pool's size")?;
        let pool = Pool::read(&mut reader)?;
        // the pool's size counts its own tag and its size field
        let expected_end = 12usize
            .checked_add(
                usize::try_from(pool_size).map_err(|_| BytecodeError::Invalid {
                    what: "the constant pool's size",
                })?,
            )
            .ok_or(BytecodeError::Invalid {
                what: "the constant pool's size",
            })?;
        if reader.position() != expected_end {
            return Err(BytecodeError::Invalid {
                what: "the constant pool's size",
            });
        }

        // the section's size counts from its own tag, so the tag's place is
        // what the size measures
        let section_start = reader.position();
        let tag = reader.take(4, "the object section's tag")?;
        if tag != b"OBJS" {
            return Err(BytecodeError::Tag {
                section: "object",
                expected: "OBJS",
                found: [tag[0], tag[1], tag[2], tag[3]],
            });
        }
        let section_size = reader.u32("the object section's size")?;
        let section_end = section_start
            .checked_add(
                usize::try_from(section_size).map_err(|_| BytecodeError::Invalid {
                    what: "the object section's size",
                })?,
            )
            .ok_or(BytecodeError::Invalid {
                what: "the object section's size",
            })?;
        if section_end > bytes.len() {
            return Err(BytecodeError::Truncated {
                what: "the object section",
            });
        }

        let top_level = reader.i32("the top-level index")?;
        let count = reader.count("the object count")?;
        let mut contexts = Vec::with_capacity(count);
        for _ in 0..count {
            contexts.push(read_context(&mut reader, &pool)?);
        }

        let top_level = top_level_context(&contexts, top_level)?;
        Ok(Self {
            pool,
            contexts,
            top_level,
        })
    }

    /// Builds the block the container describes.
    fn build(self) -> Result<Block, BytecodeError> {
        let Self {
            pool,
            contexts,
            top_level,
        } = self;

        // the objects, from the last context to the first: a constant names
        // the object of a context the compiler made after its own
        let mut objects: Vec<Option<Rc<ContextObject>>> = vec![None; contexts.len()];
        for (index, raw) in contexts.iter().enumerate().rev() {
            let code = code_of(&pool, raw, index, &objects)?;
            let name = raw.name.clone().unwrap_or_default();
            let object = Rc::new(ContextObject::new(code, raw.kind, name));
            object.set_self(&object);
            objects[index] = Some(object);
        }

        // the parent links, now that every object exists
        for (index, raw) in contexts.iter().enumerate() {
            let Some(parent) = raw.parent else {
                continue;
            };
            object_of(&objects, index)?.set_parent(object_of(&objects, parent)?);
        }

        // the members each context registers on the object that holds it
        for (index, raw) in contexts.iter().enumerate() {
            if raw.members.is_empty() {
                continue;
            }
            let parent = raw
                .parent
                .ok_or(BytecodeError::MemberWithoutParent { context: index })?;
            let host = object_of(&objects, parent)?;
            for (name, member) in &raw.members {
                let member = usize::try_from(*member).map_err(|_| BytecodeError::MemberIndex {
                    context: index,
                    member: *member,
                    count: contexts.len(),
                })?;
                host.define(name, context_value(object_of(&objects, member)?))?;
            }
        }

        // the records, in the container's order, and the base classes a class
        // answers through
        let mut records = Vec::with_capacity(contexts.len());
        let mut proxies: Vec<Option<usize>> = vec![None; contexts.len()];
        for (index, raw) in contexts.iter().enumerate() {
            let object = object_of(&objects, index)?.clone();
            if let Some(getter) = raw.super_class_getter {
                proxies[index] = Some(getter);
            }
            records.push(ContextRecord::new(
                object,
                Relations {
                    parent: raw.parent,
                    setter: raw.prop_setter,
                    getter: raw.prop_getter,
                },
            ));
        }

        // the base classes, now that every object exists: the places are the
        // proxy's own code positions, and only its decoded stream can translate
        // them
        for (index, proxy) in proxies.iter().enumerate() {
            let Some(getter) = proxy else {
                continue;
            };
            let getter_object = object_of(&objects, *getter)?;
            let places = contexts
                .get(*getter)
                .ok_or(BytecodeError::ContextNotBuilt { index: *getter })?
                .super_class_places
                .clone();
            let mut starts = Vec::with_capacity(places.len());
            for place in places {
                let start =
                    getter_object
                        .code()
                        .entry(place)
                        .map_err(|error| BytecodeError::Stream {
                            context: *getter,
                            error,
                        })?;
                starts.push(start);
            }
            records[index]
                .object()
                .set_super_class(SuperClass::new(Rc::clone(getter_object), starts));
        }

        // the accessor pairs, now that every context is a record: a property
        // answers a read and a write with the two contexts its relations name
        for record in &records {
            if record.object().kind() != ContextType::Property {
                continue;
            }
            let relations = *record.relations();
            let accessor =
                |named: Option<usize>| -> Result<Option<Rc<ContextObject>>, BytecodeError> {
                    let Some(named) = named else {
                        return Ok(None);
                    };
                    let held = records
                        .get(named)
                        .ok_or(BytecodeError::ContextNotBuilt { index: named })?;
                    Ok(Some(Rc::clone(held.object())))
                };
            record.object().set_accessors(PropertyAccessors {
                getter: accessor(relations.getter)?,
                setter: accessor(relations.setter)?,
            });
        }

        Ok(Block::from_parts(
            records,
            Some(top_level),
            Vec::<Line>::new(),
        ))
    }
}

/// The index of the context that is the block's top level.
///
/// The container names it, and the context it names must be the block's only
/// top-level context: a block has one, and a file that disagrees with itself
/// is refused rather than run from the wrong one.
fn top_level_context(contexts: &[RawContext], index: i32) -> Result<usize, BytecodeError> {
    let count = contexts.len();
    let named = usize::try_from(index).map_err(|_| BytecodeError::ContextIndex { index, count })?;
    let mut tops = contexts
        .iter()
        .enumerate()
        .filter(|(_, context)| context.kind == ContextType::TopLevel)
        .map(|(index, _)| index);
    let Some(top) = tops.next() else {
        return Err(BytecodeError::NoTopLevel);
    };
    if tops.next().is_some() {
        return Err(BytecodeError::TopLevels {
            count: contexts
                .iter()
                .filter(|context| context.kind == ContextType::TopLevel)
                .count(),
        });
    }
    if named != top {
        return Err(BytecodeError::TopLevel {
            index,
            expected: top,
        });
    }
    Ok(top)
}

/// The object at `index`, or the failure that says the build left it out.
fn object_of(
    built: &[Option<Rc<ContextObject>>],
    index: usize,
) -> Result<&Rc<ContextObject>, BytecodeError> {
    built
        .get(index)
        .and_then(Option::as_ref)
        .ok_or(BytecodeError::ContextNotBuilt { index })
}

/// The value a context is: its object, with no receiver.
///
/// A value with no receiver takes the receiver of the frame that calls it,
/// which is what a function value and a member that holds one both do.
fn context_value(object: &Rc<ContextObject>) -> Variant {
    let object: Rc<dyn Dispatch> = object.clone();
    Variant::Object(Closure::new(object))
}

/// The code of one context: its stream in address form, its constants, and
/// the counts the frame is sized from.
fn code_of(
    pool: &Pool,
    raw: &RawContext,
    context: usize,
    built: &[Option<Rc<ContextObject>>],
) -> Result<Code, BytecodeError> {
    let mut words = raw.code.clone();
    let required_frame_count =
        translate(&mut words).map_err(|error| BytecodeError::Stream { context, error })?;
    if raw.max_frame_count < 0 {
        return Err(BytecodeError::Invalid {
            what: "a context's frame count",
        });
    }
    let max_frame_count = raw.max_frame_count.max(required_frame_count);
    let mut data = Vec::with_capacity(raw.data.len());
    for &(slot, index) in &raw.data {
        let value = match i32::from(slot) {
            kind::INTER_OBJECT => {
                let named = usize::try_from(index).map_err(|_| BytecodeError::ContextIndex {
                    index: i32::from(index),
                    count: built.len(),
                })?;
                context_value(object_of(built, named)?)
            }
            which => pool.value(which, index)?,
        };
        data.push(value);
    }
    let code = Code {
        code: words,
        data,
        max_variable_count: raw.max_variable_count,
        variable_reserve_count: raw.variable_reserve_count,
        max_frame_count,
        func_decl_arg_count: raw.func_decl_arg_count,
        func_decl_collapse_base: raw.func_decl_collapse_base,
        func_decl_unnamed_arg_array_base: raw.func_decl_unnamed_arg_array_base,
        name: raw
            .name
            .as_ref()
            .map(|name| String::from_utf16_lossy(name.as_utf16()))
            .unwrap_or_default(),
        ..Code::default()
    };
    code.decoded()
        .map_err(|error| BytecodeError::Stream { context, error })
}

/// Reads one context's record.
fn read_context(reader: &mut Reader<'_>, pool: &Pool) -> Result<RawContext, BytecodeError> {
    let tag = reader.take(4, "a context's tag")?;
    if tag != b"TJS2" {
        return Err(BytecodeError::Tag {
            section: "context",
            expected: "TJS2",
            found: [tag[0], tag[1], tag[2], tag[3]],
        });
    }
    // the record's own size is the compiler's estimate of what follows, and
    // no reader needs it: every field below says how far it reaches
    reader.u32("a context's size")?;
    let parent = reader.relation("a context's parent")?;
    let name = reader.i32("a context's name")?;
    let kind = context_kind(reader.i32("a context's kind")?)?;
    let max_variable_count = reader.i32("a context's variable count")?;
    let variable_reserve_count = reader.i32("a context's reserved-register count")?;
    let max_frame_count = reader.i32("a context's frame count")?;
    let func_decl_arg_count = reader.i32("a context's argument count")?;
    let func_decl_unnamed_arg_array_base = reader.i32("a context's unnamed-argument base")?;
    let func_decl_collapse_base = reader.i32("a context's collapse base")?;
    let prop_setter = reader.relation("a context's property setter")?;
    let prop_getter = reader.relation("a context's property getter")?;
    let super_class_getter = reader.relation("a context's super-class getter")?;

    let count = reader.count("a context's source-position count")?;
    for _ in 0..count {
        reader.skip(4, "a context's code position")?;
    }
    for _ in 0..count {
        reader.skip(4, "a context's source position")?;
    }

    let count = reader.count("a context's code size")?;
    let mut code = Vec::with_capacity(count);
    for _ in 0..count {
        code.push(i32::from(reader.i16("a code word")?));
    }
    reader.skip(pad_words(count), "the code's padding")?;

    let count = reader.count("a context's constant count")?;
    let mut data = Vec::with_capacity(count);
    for _ in 0..count {
        let kind = reader.i16("a constant's kind")?;
        let index = reader.i16("a constant's index")?;
        data.push((kind, index));
    }

    let count = reader.count("a context's super-class-place count")?;
    let mut super_class_places = Vec::with_capacity(count);
    for _ in 0..count {
        super_class_places.push(reader.i32("a super-class place")?);
    }

    let count = reader.count("a context's member count")?;
    let mut members = Vec::with_capacity(count);
    for _ in 0..count {
        let name = reader.i32("a member's name")?;
        let member = reader.i32("a member's context")?;
        members.push((pool.string(name)?, member));
    }

    let name = match name {
        -1 => None,
        index => Some(pool.string(index)?),
    };

    Ok(RawContext {
        parent,
        name,
        kind,
        max_variable_count,
        variable_reserve_count,
        max_frame_count,
        func_decl_arg_count,
        func_decl_unnamed_arg_array_base,
        func_decl_collapse_base,
        prop_setter,
        prop_getter,
        super_class_getter,
        code,
        data,
        super_class_places,
        members,
    })
}

/// The kind of context an index names.
fn context_kind(kind: i32) -> Result<ContextType, BytecodeError> {
    match kind {
        0 => Ok(ContextType::TopLevel),
        1 => Ok(ContextType::Function),
        2 => Ok(ContextType::ExprFunction),
        3 => Ok(ContextType::Property),
        4 => Ok(ContextType::PropertySetter),
        5 => Ok(ContextType::PropertyGetter),
        6 => Ok(ContextType::Class),
        7 => Ok(ContextType::SuperClassGetter),
        _ => Err(BytecodeError::Invalid {
            what: "a context's kind",
        }),
    }
}

/// Turns the container's index operands into the addresses the machine uses.
///
/// A register operand is a register number and names a byte offset from the
/// frame base; a code operand is a word position and names a byte offset from
/// the start of the stream. Every other operand — an argument count, a
/// register count, a member's kind — is a value and is left as it is.
///
/// The stride of each instruction is the decoder's own, so a stream this
/// function accepts is a stream [`Stream`](super::instruction::Stream)
/// decodes: the operand walk is checked against the decoder's stride, and a
/// disagreement refuses the stream instead of running a misaligned one. The
/// result is the highest positive frame register the stream uses; constant-slot
/// operands are scaled but do not occupy a frame register.
fn translate(words: &mut [i32]) -> Result<i32, Fault> {
    let mut required_frame_count = 0;
    let mut at = 0;
    while at < words.len() {
        let length = decode::length(words, at)?;
        let opcode = decode::word(words, at)?;
        let layout = decode::layout_of(opcode).ok_or(Fault::InvalidOpcode(opcode))?;
        let mut slot = at + 1;
        for (operand_index, kind) in layout.fixed.iter().take(layout.fixed_count).enumerate() {
            let word = operand(words, slot)?;
            match kind {
                // a register number and a word position are both signed
                // sixteen-bit values in the container, so the scaled address
                // cannot leave a thirty-two-bit integer
                ArgKind::Reg => {
                    if is_frame_register(opcode, operand_index) {
                        required_frame_count = required_frame_count.max(word);
                    }
                    words[slot] = vm_reg_addr(word);
                }
                ArgKind::Code => words[slot] = vm_code_addr(word),
                ArgKind::Plain => {}
            }
            slot += 1;
        }
        if layout.tail == TailKind::RegList {
            let count = operand(words, slot)?;
            slot += 1;
            match count {
                // the caller's own arguments, unchanged
                -1 => {}
                // a count and that many (kind, register) pairs; the kind is
                // not an address and the register is
                -2 => {
                    let pairs = operand(words, slot)?;
                    slot += 1;
                    let pairs = usize::try_from(pairs).map_err(|_| {
                        Fault::Broken("an expanded argument list names a negative pair count")
                    })?;
                    for pair in 0..pairs {
                        let register = pair
                            .checked_mul(2)
                            .and_then(|pair| pair.checked_add(1))
                            .and_then(|offset| slot.checked_add(offset))
                            .ok_or(Fault::Broken("an argument list is too long"))?;
                        let word = operand(words, register)?;
                        required_frame_count = required_frame_count.max(word);
                        words[register] = vm_reg_addr(word);
                    }
                    slot = pairs
                        .checked_mul(2)
                        .and_then(|words| slot.checked_add(words))
                        .ok_or(Fault::Broken("an argument list is too long"))?;
                }
                count => {
                    let count = usize::try_from(count).map_err(|_| {
                        Fault::Broken("an argument count is neither a list nor a marker")
                    })?;
                    for offset in 0..count {
                        let register = slot
                            .checked_add(offset)
                            .ok_or(Fault::Broken("an argument list is too long"))?;
                        let word = operand(words, register)?;
                        required_frame_count = required_frame_count.max(word);
                        words[register] = vm_reg_addr(word);
                    }
                    slot = slot
                        .checked_add(count)
                        .ok_or(Fault::Broken("an argument list is too long"))?;
                }
            }
        }
        if slot != at + length {
            return Err(Fault::Broken(
                "the operands do not span the instruction the decoder measured",
            ));
        }
        at += length;
    }
    Ok(required_frame_count)
}

/// Whether a register-shaped operand names a frame register rather than a
/// constant slot. The container scales both, but only one occupies the frame.
fn is_frame_register(opcode: i32, operand: usize) -> bool {
    match opcode {
        opcode::CONST => operand != 1,
        opcode::GPD | opcode::GPDS | opcode::DELD | opcode::TYPEOFD => operand != 2,
        opcode::SPD | opcode::SPDE | opcode::SPDEH | opcode::SPDS => operand != 1,
        opcode::CALLD | opcode::CALLI => operand != 2,
        _ => true,
    }
}

/// The word at `slot`, or the failure that says the stream ended.
fn operand(words: &[i32], slot: usize) -> Result<i32, Fault> {
    words.get(slot).copied().ok_or(Fault::Truncated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::codegen::opcode::vm;

    /// The reader refuses a file that is not the container before it reads a
    /// section, and one whose size field disagrees with its length.
    #[test]
    fn a_file_that_is_not_the_container_is_refused() {
        assert!(!is_bytecode(b"not a compiled script"));
        assert!(is_bytecode(b"TJS2100\0"));
        assert!(matches!(
            load(b"not a compiled script").err(),
            Some(BytecodeError::NotBytecode)
        ));

        let mut sized = TAG.to_vec();
        sized.extend_from_slice(&7u32.to_le_bytes());
        assert!(matches!(
            load(&sized).err(),
            Some(BytecodeError::Size {
                declared: 7,
                actual: 12
            })
        ));
    }

    /// Every refused container reads as the same bytecode-read failure,
    /// whichever field the reader could not use.
    ///
    /// (`reference/cpp/core/tjs2/tjsScriptCache.cpp:206-212` raises
    /// `TJSByteCodeBroken` for every container the loader refuses, and
    /// `reference/cpp/core/tjs2/tjsError.h:332-334` holds its text.)
    #[test]
    fn every_refused_container_reads_as_the_bytecode_read_error() {
        const MESSAGE: &str = "Bytecode read error. File is broken or it's not bytecode file.";

        let mut wrong_file_tag = b"TJS2101\0".to_vec();
        wrong_file_tag.extend_from_slice(&12u32.to_le_bytes());

        let mut wrong_size = TAG.to_vec();
        wrong_size.extend_from_slice(&7u32.to_le_bytes());

        let mut wrong_tag = b"TJS2100\0".to_vec();
        wrong_tag.extend_from_slice(&20u32.to_le_bytes());
        wrong_tag.extend_from_slice(b"NOPE");

        for bytes in [
            b"not a compiled script".as_slice(),
            &wrong_file_tag,
            &wrong_size,
            b"TJS2100\0",
            &wrong_tag,
        ] {
            let reason = match load(bytes) {
                Ok(_) => panic!("the container must be refused"),
                Err(error) => error.to_string(),
            };
            assert_eq!(reason, MESSAGE);
        }
    }

    /// The container's padding rules: an array of one-byte elements is padded
    /// to four bytes, and one of two-byte elements is padded by two bytes
    /// when its count is odd.
    #[test]
    fn the_paddings_are_the_containers() {
        assert_eq!(pad_bytes(0), 0);
        assert_eq!(pad_bytes(1), 3);
        assert_eq!(pad_bytes(3), 1);
        assert_eq!(pad_bytes(4), 0);
        assert_eq!(pad_words(0), 0);
        assert_eq!(pad_words(1), 2);
        assert_eq!(pad_words(2), 0);
        assert_eq!(pad_words(3), 2);
    }

    /// A register operand is scaled by the size of a variant and every other
    /// operand is left as it is.
    #[test]
    fn the_translation_scales_a_register() {
        // %2 = #0, then answer %2
        let mut words = vec![vm::CONST, 2, 0, vm::SRV, 2, vm::RET];
        assert_eq!(translate(&mut words).expect("the stream translates"), 2);
        assert_eq!(words[1], vm_reg_addr(2));
        assert_eq!(words[2], vm_reg_addr(0));
        assert_eq!(words[4], vm_reg_addr(2));
        assert_eq!(words[3], vm::SRV);
        assert_eq!(words[5], vm::RET);

        let mut constant_slot = vec![vm::CONST, 1, 15, vm::SRV, 1, vm::RET];
        assert_eq!(
            translate(&mut constant_slot).expect("the stream translates"),
            1,
            "a constant slot does not enlarge the temporary frame"
        );
    }

    /// A jump operand is a word position and is scaled to a code address.
    #[test]
    fn the_translation_scales_a_jump() {
        let mut words = vec![vm::JMP, 3];
        assert_eq!(translate(&mut words).expect("the stream translates"), 0);
        assert_eq!(words[1], vm_code_addr(3));
    }

    /// A call's argument list is a list of register operands, and its count
    /// is not an address.
    #[test]
    fn the_translation_scales_a_call_list() {
        // the result register, the object register, three arguments
        let mut words = vec![vm::CALL, 1, 2, 3, 3, 4, 5];
        assert_eq!(translate(&mut words).expect("the stream translates"), 5);
        assert_eq!(words[1], vm_reg_addr(1));
        assert_eq!(words[2], vm_reg_addr(2));
        assert_eq!(words[3], 3, "the argument count is a value");
        assert_eq!(words[4], vm_reg_addr(3));
        assert_eq!(words[5], vm_reg_addr(4));
        assert_eq!(words[6], vm_reg_addr(5));
    }

    /// A call that forwards its own arguments carries no register list, so
    /// nothing after the marker is an address.
    #[test]
    fn the_translation_leaves_a_forwarding_call_alone() {
        let mut words = vec![vm::CALL, 1, 2, -1];
        assert_eq!(translate(&mut words).expect("the stream translates"), 2);
        assert_eq!(words[1], vm_reg_addr(1));
        assert_eq!(words[2], vm_reg_addr(2));
        assert_eq!(words[3], -1, "the forwarding marker is a value");
    }

    /// An expanded argument list is a count of (kind, register) pairs: the
    /// kind is not an address and the register is.
    #[test]
    fn the_translation_scales_an_expanded_list() {
        // two pairs: (0, register 4) and (1, register 5)
        let mut words = vec![vm::CALL, 1, 2, -2, 2, 0, 4, 1, 5];
        assert_eq!(translate(&mut words).expect("the stream translates"), 5);
        assert_eq!(words[3], -2, "the expansion marker is a value");
        assert_eq!(words[4], 2, "the pair count is a value");
        assert_eq!(words[5], 0, "a pair's kind is a value");
        assert_eq!(words[6], vm_reg_addr(4));
        assert_eq!(words[7], 1, "a pair's kind is a value");
        assert_eq!(words[8], vm_reg_addr(5));
    }

    /// A container can declare fewer temporary registers than its stream uses;
    /// the stream's highest positive register is the frame size execution needs.
    ///
    /// reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.cpp:264-285 sets the class
    /// frame minimum before the extends expression is emitted;
    /// reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:640-648 lays the frame
    /// base out from the context counts.
    #[test]
    fn a_stream_sizes_its_frame_from_the_registers_it_uses() {
        let raw = RawContext {
            parent: None,
            name: None,
            kind: ContextType::Function,
            max_variable_count: 0,
            variable_reserve_count: 2,
            max_frame_count: 1,
            func_decl_arg_count: 0,
            func_decl_unnamed_arg_array_base: 0,
            func_decl_collapse_base: -1,
            prop_setter: None,
            prop_getter: None,
            super_class_getter: None,
            code: vec![vm::CP, 2, 1, vm::RET],
            data: Vec::new(),
            super_class_places: Vec::new(),
            members: Vec::new(),
        };
        let code = code_of(&Pool::default(), &raw, 0, &[None])
            .expect("the underreported frame is sized from its stream");
        assert_eq!(code.max_frame_count, 2);

        let negative = RawContext {
            max_frame_count: -1,
            ..raw
        };
        assert!(matches!(
            code_of(&Pool::default(), &negative, 0, &[None]),
            Err(BytecodeError::Invalid {
                what: "a context's frame count"
            })
        ));
    }

    /// A stream that ends inside an instruction is refused rather than
    /// translated past its end.
    #[test]
    fn a_truncated_stream_is_refused() {
        let mut words = vec![vm::CONST, 2];
        assert_eq!(
            translate(&mut words),
            Err(Fault::Truncated),
            "the constant's second operand is missing"
        );
    }
}
