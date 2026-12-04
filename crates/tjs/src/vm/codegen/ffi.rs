//! The image of a script block: its shape, and the builder that makes it.
//!
//! The **image** is the Rust side's description of a compiled script
//! block: the code stream of every context, the constant area, the
//! labels and the line table. The records below are its shape: every
//! field is a plain C type, and every pointer is owned by the image.
//!
//! The C interface the tree ships is the compile entry, at the module
//! root (`crate::vm`): it compiles script text and hands the image back.
//! This module holds the image the entry hands back — the records, and
//! the one builder that makes it.
//!
//! # The unsafe code
//!
//! The module allows `unsafe` because a C string is cut at its first
//! zero byte, and the cut is the transformation the caller can see.

#![allow(unsafe_code)]

use std::ffi::{CString, c_int};
use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::vm::codegen::Generator;
use crate::vm::codegen::context::ContextType;
use crate::vm::codegen::opcode::{VARIANT_SIZE, vm_code_from_addr, vm_reg_from_addr};
use crate::vm::codegen::value::Value;
use crate::vm::runtime::exec::bytecode::TAG;
use crate::vm::runtime::exec::decode::{self, ArgKind, TailKind};

/// The image's number for the top-level context.
pub const TJS2_CG_CONTEXT_TOP_LEVEL: c_int = 0;
/// The image's number for a function's context.
pub const TJS2_CG_CONTEXT_FUNCTION: c_int = 1;
/// The image's number for a function expression's context.
pub const TJS2_CG_CONTEXT_EXPR_FUNCTION: c_int = 2;
/// The image's number for a property's context.
pub const TJS2_CG_CONTEXT_PROPERTY: c_int = 3;
/// The image's number for a property setter's context.
pub const TJS2_CG_CONTEXT_PROPERTY_SETTER: c_int = 4;
/// The image's number for a property getter's context.
pub const TJS2_CG_CONTEXT_PROPERTY_GETTER: c_int = 5;
/// The image's number for a class's context.
pub const TJS2_CG_CONTEXT_CLASS: c_int = 6;
/// The image's number for a class's super-class proxy context.
pub const TJS2_CG_CONTEXT_SUPER_CLASS_GETTER: c_int = 7;

/// The image's number for the void constant.
pub const TJS2_CG_VALUE_VOID: c_int = 0;
/// The image's number for the integer constant.
pub const TJS2_CG_VALUE_INTEGER: c_int = 1;
/// The image's number for the real constant.
pub const TJS2_CG_VALUE_REAL: c_int = 2;
/// The image's number for the string constant.
pub const TJS2_CG_VALUE_STRING: c_int = 3;
/// The image's number for the byte-string constant.
pub const TJS2_CG_VALUE_OCTET: c_int = 4;
/// The image's number for the object constant.
pub const TJS2_CG_VALUE_OBJECT: c_int = 5;
/// The image's number for the null constant.
pub const TJS2_CG_VALUE_NULL: c_int = 6;
/// The image's number for the context constant.
pub const TJS2_CG_VALUE_CONTEXT: c_int = 7;
/// The image's number for the constant inline array.
///
/// A constant inline array is the object the `(const)[...]` form builds
/// while it is parsed, one element at a time. The generator cannot build
/// a live object, so the image carries the elements and the side that has
/// the object builds it.
pub const TJS2_CG_VALUE_ARRAY: c_int = 8;
/// The image's number for the constant inline dictionary.
///
/// A constant inline dictionary is the object the `(const)%[...]` form
/// builds while it is parsed, one member at a time.
pub const TJS2_CG_VALUE_DICTIONARY: c_int = 9;

/// A value of the constant area.
///
/// The kind says which of the payload fields holds the value.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct tjs2_codegen_value {
    /// The kind of the value.
    pub kind: c_int,
    /// The value, when it is an integer.
    pub integer: i64,
    /// The value, when it is a real.
    pub real: f64,
    /// The value, when it is a string.
    pub string: *const u16,
    /// The length of the string, in code units.
    pub string_length: c_int,
    /// The value, when it is a byte string.
    pub octet: *const u8,
    /// The length of the byte string.
    pub octet_length: c_int,
    /// The identity of the value, when it is an object.
    pub object: u64,
}

/// One constant object of the block: a constant inline array or a constant
/// inline dictionary.
///
/// The grammar builds the object while it parses it; the Rust side cannot
/// build a live object, so the image carries the kind, the elements and
/// their number, and the native side builds the object.
#[repr(C)]
pub struct tjs2_codegen_object {
    /// The values of the elements.
    pub values: *const tjs2_codegen_value,
    /// The number of elements.
    pub element_count: i32,
    /// The keys of the elements: the value the member name is made of. It
    /// is null for the elements of an array.
    pub keys: *const tjs2_codegen_value,
}

/// A place in the script, and the place in the code it names.
#[repr(C)]
pub struct tjs2_codegen_source_pos {
    /// The place in the code stream.
    pub code_pos: i32,
    /// The place in the script.
    pub source_pos: i32,
}

/// One line of the script.
#[repr(C)]
pub struct tjs2_codegen_line {
    /// The place in the script the line starts at.
    pub position: i32,
    /// The length of the line, in code units.
    pub length: i32,
}

/// The image of one context.
/// The lines of a script.
///
/// The text is split on `\r` and `\n`, a `\r\n` counts as one break, and
/// every line contributes its start offset and its length in code units,
/// without the break.
pub(crate) fn line_table(units: &[u16]) -> Vec<tjs2_codegen_line> {
    let mut lines = Vec::with_capacity(units.len() / 32 + 4);
    let cr = u16::from(b'\r');
    let nl = u16::from(b'\n');
    let mut start = 0usize;
    let len = units.len();
    while start < len {
        let rest = &units[start..];
        let Some(rel) = rest.iter().position(|&unit| unit == nl || unit == cr) else {
            lines.push(tjs2_codegen_line {
                position: start as c_int,
                length: (len - start) as c_int,
            });
            break;
        };
        let end = start + rel;
        lines.push(tjs2_codegen_line {
            position: start as c_int,
            length: rel as c_int,
        });
        let mut next = end + 1;
        if units[end] == cr && next < len && units[next] == nl {
            next += 1;
        }
        start = next;
    }
    lines
}

/// The image of one context.
///
/// Every pointer is owned by the generator and stays valid until the
/// generator is freed or the context is released; the caller must not
/// free them.
#[repr(C)]
pub struct tjs2_codegen_context {
    /// The code stream.
    pub code: *const i32,
    /// The number of words in the code stream.
    pub code_size: i32,
    /// The constant area.
    pub constants: *const tjs2_codegen_value,
    /// The number of values in the constant area.
    pub constant_count: i32,
    /// The number of local variables the context's name space held.
    pub variable_count: i32,
    /// The number of registers the context reserves for itself.
    pub variable_reserve_count: i32,
    /// The greatest number of frames the context needs.
    pub max_frame_count: i32,
    /// The number of arguments the context declares.
    pub func_arg_count: i32,
    /// The base of the unnamed argument array.
    pub func_unnamed_arg_base: i32,
    /// The base of the collapsed argument.
    pub func_collapse_base: i32,
    /// The labels: the places in the script the code names.
    pub labels: *const tjs2_codegen_source_pos,
    /// The number of labels.
    pub label_count: i32,
    /// The kind of the context.
    pub kind: c_int,
    /// The name of the context.
    pub name: *const u16,
    /// The length of the name, in code units.
    pub name_length: i32,
    /// The index of the parent context; -1 for none.
    pub parent: i32,
    /// The index of the property's setter context; -1 for none.
    pub prop_setter: i32,
    /// The index of the property's getter context; -1 for none.
    pub prop_getter: i32,
    /// The index of the super-class proxy context; -1 for none.
    pub super_class_getter: i32,
    /// The places in the super-class proxy's own code where the super
    /// class is evaluated.
    pub super_class_getter_pointer: *const i32,
    /// The number of those places.
    pub super_class_getter_pointer_count: i32,
    /// The members this context contributes to its parent object.
    pub properties: *const tjs2_codegen_property,
    /// The number of member registrations.
    pub property_count: i32,
}

/// One conditional-compilation value: a name and the whole number it
/// holds.
#[repr(C)]
pub struct tjs2_pp_value {
    /// The name of the value, in UTF-16.
    pub name: *const u16,
    /// The length of the name, in code units.
    pub name_length: c_int,
    /// The value the name holds.
    pub integer: i64,
}

/// The conditional-compilation values that go into a compile and come
/// back out of it.
#[repr(C)]
pub struct tjs2_pp_values {
    /// The values.
    pub values: *const tjs2_pp_value,
    /// The number of values.
    pub count: c_int,
}

/// One member registration: the name of a member and the context it
/// holds.
#[repr(C)]
pub struct tjs2_codegen_property {
    /// The name of the member.
    pub name: *const u16,
    /// The length of the name, in code units.
    pub name_length: i32,
    /// The index of the context the member holds.
    pub member: i32,
}

/// The image of a whole script block.
#[repr(C)]
pub struct tjs2_codegen_block {
    /// The contexts of the block.
    pub contexts: *const tjs2_codegen_context,
    /// The number of contexts.
    pub context_count: i32,
    /// The line table of the block.
    pub lines: *const tjs2_codegen_line,
    /// The number of lines.
    pub line_count: i32,
    /// The index of the top-level context; -1 when there is none.
    pub top_level: c_int,
    /// The constant objects of the block: the constant inline arrays and
    /// the constant inline dictionaries the constant areas hold.
    pub objects: *const tjs2_codegen_object,
    /// The number of constant objects.
    pub object_count: i32,
}

/// The image of a script block, and the generator that owns its code.
///
/// The image holds the areas its records point at: the contexts, the
/// constants, the labels, the lines, the strings, the octets, the names,
/// the constant objects and the member registrations. Every pointer in the
/// image points into one of them, so they live as long as the image does.
pub struct Image {
    /// The generator, which owns the code the image points at.
    pub generator: Generator,
    /// The image of the script block.
    pub block: Option<tjs2_codegen_block>,
    /// The contexts of the image.
    pub contexts: Vec<tjs2_codegen_context>,
    /// The constants of the image.
    pub constants: Vec<tjs2_codegen_value>,
    /// The labels of the image.
    pub labels: Vec<tjs2_codegen_source_pos>,
    /// The lines of the image.
    pub lines: Vec<tjs2_codegen_line>,
    /// The strings the image points at, packed into one contiguous buffer.
    pub strings: Box<[u16]>,
    /// The byte strings the image points at, packed into one contiguous buffer.
    pub octets: Box<[u8]>,
    /// The names the image points at, packed into one contiguous buffer.
    pub names: Box<[u16]>,
    /// The constant objects of the image.
    pub objects: Vec<tjs2_codegen_object>,
    /// The values of the constant objects' elements, packed into one buffer.
    pub object_values: Box<[tjs2_codegen_value]>,
    /// The keys of the constant objects' elements, packed into one buffer.
    pub object_keys: Box<[tjs2_codegen_value]>,
    /// The member registrations of the image.
    pub properties: Vec<tjs2_codegen_property>,
}

impl Default for Image {
    fn default() -> Self {
        Self {
            generator: Generator::new(),
            block: None,
            contexts: Vec::new(),
            constants: Vec::new(),
            labels: Vec::new(),
            lines: Vec::new(),
            strings: Box::default(),
            octets: Box::default(),
            names: Box::default(),
            objects: Vec::new(),
            object_values: Box::default(),
            object_keys: Box::default(),
            properties: Vec::new(),
        }
    }
}

/// The text of a panic.
pub(crate) fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "the front end panicked".to_string()
    }
}

/// A C string cannot hold a zero byte, so the text is cut at the first
/// one: the reason a failure carries is at the beginning of its text, and
/// the cut is a transformation the caller can see.
pub(crate) fn c_string(text: &str) -> CString {
    let end = text.find('\0').unwrap_or(text.len());
    let mut bytes = text.as_bytes()[..end].to_vec();
    bytes.push(0);
    // SAFETY: the bytes hold no zero byte before the one just added, so
    // the buffer is a C string.
    unsafe { CString::from_vec_unchecked(bytes) }
}

/// Encodes UTF-8 `text` into `out` in UTF-16 code units, returning `(offset, len)`.
#[inline]
fn push_str_utf16(out: &mut Vec<u16>, text: &str) -> (usize, usize) {
    let offset = out.len();
    if text.is_ascii() {
        out.reserve(text.len());
        out.extend(text.bytes().map(u16::from));
    } else {
        out.extend(text.encode_utf16());
    }
    (offset, out.len() - offset)
}

#[derive(Clone, Copy)]
enum ValueSlot {
    Constant(usize),
    ObjectValue(usize),
    ObjectKey(usize),
}

struct ImageBuilder<'a> {
    places: &'a [Option<usize>],
    constants: Vec<tjs2_codegen_value>,
    str_buf: Vec<u16>,
    oct_buf: Vec<u8>,
    objects: Vec<tjs2_codegen_object>,
    obj_vals_buf: Vec<tjs2_codegen_value>,
    obj_keys_buf: Vec<tjs2_codegen_value>,
    str_fixups: Vec<(ValueSlot, usize)>,
    oct_fixups: Vec<(ValueSlot, usize)>,
    obj_ranges: Vec<(usize, bool, usize)>,
}

impl<'a> ImageBuilder<'a> {
    fn zero_value() -> tjs2_codegen_value {
        tjs2_codegen_value {
            kind: TJS2_CG_VALUE_VOID,
            integer: 0,
            real: 0.0,
            string: std::ptr::null(),
            string_length: 0,
            octet: std::ptr::null(),
            octet_length: 0,
            object: 0,
        }
    }

    fn write_value(&mut self, value: &Value, slot: ValueSlot) {
        let mut record = Self::zero_value();
        match value {
            Value::Void => {}
            Value::Integer(number) => {
                record.kind = TJS2_CG_VALUE_INTEGER;
                record.integer = *number;
            }
            Value::Real(number) => {
                record.kind = TJS2_CG_VALUE_REAL;
                record.real = *number;
            }
            Value::String(text) => {
                let (offset, len) = push_str_utf16(&mut self.str_buf, text);
                record.kind = TJS2_CG_VALUE_STRING;
                record.string_length = len as c_int;
                self.str_fixups.push((slot, offset));
            }
            Value::Octet(bytes) => {
                let offset = self.oct_buf.len();
                self.oct_buf.extend_from_slice(bytes);
                record.kind = TJS2_CG_VALUE_OCTET;
                record.octet_length = bytes.len() as c_int;
                self.oct_fixups.push((slot, offset));
            }
            Value::Object(id) => {
                record.kind = TJS2_CG_VALUE_OBJECT;
                record.object = id.0;
            }
            Value::Context(index) => {
                record.kind = TJS2_CG_VALUE_CONTEXT;
                record.object = self
                    .places
                    .get(*index)
                    .and_then(|place| *place)
                    .unwrap_or(*index) as u64;
            }
            Value::ConstArray {
                elements: items, ..
            } => {
                record.kind = TJS2_CG_VALUE_ARRAY;
                let obj_idx = self.objects.len();
                let val_start = self.obj_vals_buf.len();
                self.obj_vals_buf
                    .resize(val_start + items.len(), Self::zero_value());
                self.objects.push(tjs2_codegen_object {
                    values: std::ptr::null(),
                    element_count: items.len() as c_int,
                    keys: std::ptr::null(),
                });
                self.obj_ranges.push((val_start, false, 0));
                for (i, item) in items.iter().enumerate() {
                    self.write_value(item, ValueSlot::ObjectValue(val_start + i));
                }
                record.object = obj_idx as u64;
            }
            Value::ConstDictionary { entries, .. } => {
                record.kind = TJS2_CG_VALUE_DICTIONARY;
                let obj_idx = self.objects.len();
                let val_start = self.obj_vals_buf.len();
                let key_start = self.obj_keys_buf.len();
                self.obj_vals_buf
                    .resize(val_start + entries.len(), Self::zero_value());
                self.obj_keys_buf
                    .resize(key_start + entries.len(), Self::zero_value());
                self.objects.push(tjs2_codegen_object {
                    values: std::ptr::null(),
                    element_count: entries.len() as c_int,
                    keys: std::ptr::null(),
                });
                self.obj_ranges.push((val_start, true, key_start));
                for (i, (key, item)) in entries.iter().enumerate() {
                    self.write_value(key, ValueSlot::ObjectKey(key_start + i));
                    self.write_value(item, ValueSlot::ObjectValue(val_start + i));
                }
                record.object = obj_idx as u64;
            }
        }
        match slot {
            ValueSlot::Constant(idx) => self.constants[idx] = record,
            ValueSlot::ObjectValue(idx) => self.obj_vals_buf[idx] = record,
            ValueSlot::ObjectKey(idx) => self.obj_keys_buf[idx] = record,
        }
    }
}

/// Builds the image of the script block.
///
/// The image holds the code stream of every context, the constant area,
/// the labels and the line table.
///
/// A panic in the builder is caught, and the panic's text is the error.
pub(crate) fn build_image(image: &mut Image) -> Result<(), String> {
    match catch_unwind(AssertUnwindSafe(|| {
        let gen_contexts = image.generator.contexts();
        let mut places: Vec<Option<usize>> = Vec::with_capacity(gen_contexts.len());
        let mut live = 0usize;
        let mut total_constants = 0usize;
        let mut total_labels = 0usize;
        let mut total_properties = 0usize;
        for context in gen_contexts {
            if context.removed {
                places.push(None);
            } else {
                places.push(Some(live));
                live += 1;
                total_constants += context.data().len();
                total_labels += context.source_positions().len();
                total_properties += context.properties().len();
            }
        }

        let mut builder = ImageBuilder {
            places: &places,
            constants: vec![ImageBuilder::zero_value(); total_constants],
            str_buf: Vec::with_capacity(total_constants * 8),
            oct_buf: Vec::new(),
            objects: Vec::new(),
            obj_vals_buf: Vec::new(),
            obj_keys_buf: Vec::new(),
            str_fixups: Vec::new(),
            oct_fixups: Vec::new(),
            obj_ranges: Vec::new(),
        };

        let mut labels: Vec<tjs2_codegen_source_pos> = Vec::with_capacity(total_labels);
        let mut context_constants: Vec<(usize, usize)> = Vec::with_capacity(gen_contexts.len());
        let mut context_labels: Vec<(usize, usize)> = Vec::with_capacity(gen_contexts.len());
        let mut next_constant = 0usize;

        for context in gen_contexts {
            if context.removed {
                context_constants.push((0, 0));
                context_labels.push((0, 0));
                continue;
            }
            let constant_base = next_constant;
            for value in context.data() {
                let slot = next_constant;
                next_constant += 1;
                builder.write_value(value, ValueSlot::Constant(slot));
            }
            context_constants.push((constant_base, next_constant - constant_base));

            let label_base = labels.len();
            for label in context.source_positions() {
                labels.push(tjs2_codegen_source_pos {
                    code_pos: label.code_pos,
                    source_pos: label.source_pos,
                });
            }
            context_labels.push((label_base, labels.len() - label_base));
        }

        let strings = builder.str_buf.into_boxed_slice();
        let octets = builder.oct_buf.into_boxed_slice();
        let mut constants = builder.constants;
        let mut objects = builder.objects;
        let mut object_values = builder.obj_vals_buf.into_boxed_slice();
        let mut object_keys = builder.obj_keys_buf.into_boxed_slice();

        let str_base = strings.as_ptr();
        for (slot, offset) in builder.str_fixups {
            // SAFETY: `offset < strings.len()` or `len == 0` with `offset <= strings.len()`.
            let ptr = unsafe { str_base.add(offset) };
            match slot {
                ValueSlot::Constant(i) => constants[i].string = ptr,
                ValueSlot::ObjectValue(i) => object_values[i].string = ptr,
                ValueSlot::ObjectKey(i) => object_keys[i].string = ptr,
            }
        }
        let oct_base = octets.as_ptr();
        for (slot, offset) in builder.oct_fixups {
            // SAFETY: `offset <= octets.len()`.
            let ptr = unsafe { oct_base.add(offset) };
            match slot {
                ValueSlot::Constant(i) => constants[i].octet = ptr,
                ValueSlot::ObjectValue(i) => object_values[i].octet = ptr,
                ValueSlot::ObjectKey(i) => object_keys[i].octet = ptr,
            }
        }
        let val_base = object_values.as_ptr();
        let key_base = object_keys.as_ptr();
        for (obj_idx, (val_start, has_keys, key_start)) in
            builder.obj_ranges.into_iter().enumerate()
        {
            // SAFETY: `val_start` stays within the frozen `object_values` buffer.
            objects[obj_idx].values = unsafe { val_base.add(val_start) };
            if has_keys {
                // SAFETY: `key_start` stays within the frozen `object_keys` buffer.
                objects[obj_idx].keys = unsafe { key_base.add(key_start) };
            }
        }

        // Pack member property names and context names into one contiguous `names` buffer.
        let mut name_buf: Vec<u16> = Vec::with_capacity((total_properties + live) * 12);
        let mut properties: Vec<tjs2_codegen_property> = Vec::with_capacity(total_properties);
        let mut prop_name_offsets: Vec<usize> = Vec::with_capacity(total_properties);
        let mut property_places: Vec<(usize, usize)> = Vec::with_capacity(gen_contexts.len());

        for context in gen_contexts {
            if context.removed {
                property_places.push((0, 0));
                continue;
            }
            let base = properties.len();
            for property in context.properties() {
                let (offset, len) = push_str_utf16(&mut name_buf, &property.name);
                prop_name_offsets.push(offset);
                properties.push(tjs2_codegen_property {
                    name: std::ptr::null(),
                    name_length: len as c_int,
                    member: places[property.member].unwrap_or(0) as c_int,
                });
            }
            property_places.push((base, properties.len() - base));
        }

        let mut ctx_name_offsets: Vec<usize> = Vec::with_capacity(live);
        let mut ctx_name_lengths: Vec<c_int> = Vec::with_capacity(live);
        for context in gen_contexts {
            if context.removed {
                continue;
            }
            let (offset, len) = match context.name.as_deref() {
                Some(name) => push_str_utf16(&mut name_buf, name),
                None => (name_buf.len(), 0),
            };
            ctx_name_offsets.push(offset);
            ctx_name_lengths.push(len as c_int);
        }

        let names = name_buf.into_boxed_slice();
        let name_base = names.as_ptr();
        for (i, property) in properties.iter_mut().enumerate() {
            // SAFETY: `prop_name_offsets[i] <= names.len()`.
            property.name = unsafe { name_base.add(prop_name_offsets[i]) };
        }

        let mut contexts = Vec::with_capacity(live);
        let mut live_idx = 0usize;
        for (index, context) in gen_contexts.iter().enumerate() {
            if context.removed {
                continue;
            }
            let (constant_base, constant_count) = context_constants[index];
            let (label_base, label_count) = context_labels[index];
            // SAFETY: `ctx_name_offsets[live_idx] <= names.len()`.
            let name_ptr = unsafe { name_base.add(ctx_name_offsets[live_idx]) };
            let name_length = ctx_name_lengths[live_idx];
            live_idx += 1;
            contexts.push(tjs2_codegen_context {
                code: context.code().as_ptr(),
                code_size: context.code().len() as c_int,
                constants: constants.as_ptr().wrapping_add(constant_base),
                constant_count: constant_count as c_int,
                variable_count: context.max_variable_count,
                variable_reserve_count: context.kind.variable_reserve_count(),
                max_frame_count: context.max_frame_count,
                func_arg_count: context.func_decl_arg_count,
                func_unnamed_arg_base: context.func_decl_unnamed_arg_array_base,
                func_collapse_base: context.func_decl_collapse_base,
                labels: labels.as_ptr().wrapping_add(label_base),
                label_count: label_count as c_int,
                kind: context_kind(context.kind),
                name: name_ptr,
                name_length,
                parent: context
                    .parent
                    .and_then(|parent| places[parent])
                    .map(|parent| parent as c_int)
                    .unwrap_or(-1),
                prop_setter: context
                    .prop_setter
                    .and_then(|setter| places[setter])
                    .map(|setter| setter as c_int)
                    .unwrap_or(-1),
                prop_getter: context
                    .prop_getter
                    .and_then(|getter| places[getter])
                    .map(|getter| getter as c_int)
                    .unwrap_or(-1),
                super_class_getter: context
                    .super_class_getter
                    .and_then(|getter| places[getter])
                    .map(|getter| getter as c_int)
                    .unwrap_or(-1),
                super_class_getter_pointer: context.super_class_getter_pointer.as_ptr(),
                super_class_getter_pointer_count: context.super_class_getter_pointer.len() as c_int,
                properties: properties.as_ptr().wrapping_add(property_places[index].0),
                property_count: property_places[index].1 as c_int,
            });
        }

        image.contexts = contexts;
        image.constants = constants;
        image.labels = labels;
        image.strings = strings;
        image.octets = octets;
        image.names = names;
        image.objects = objects;
        image.object_values = object_values;
        image.object_keys = object_keys;
        image.properties = properties;

        let top_level = image
            .generator
            .contexts()
            .iter()
            .position(|context| context.kind == ContextType::TopLevel)
            .map(|index| index as c_int)
            .unwrap_or(-1);
        let block = tjs2_codegen_block {
            contexts: image.contexts.as_ptr(),
            context_count: image.contexts.len() as c_int,
            lines: image.lines.as_ptr(),
            line_count: image.lines.len() as c_int,
            top_level,
            // the constant objects: the constant inline arrays and the
            // constant inline dictionaries the constant areas hold
            objects: image.objects.as_ptr(),
            object_count: image.objects.len() as c_int,
        };
        image.block = Some(block);
    })) {
        Ok(()) => Ok(()),
        Err(payload) => Err(panic_message(payload)),
    }
}

/// The number of a kind of context.
fn context_kind(kind: ContextType) -> c_int {
    match kind {
        ContextType::TopLevel => TJS2_CG_CONTEXT_TOP_LEVEL,
        ContextType::Function => TJS2_CG_CONTEXT_FUNCTION,
        ContextType::ExprFunction => TJS2_CG_CONTEXT_EXPR_FUNCTION,
        ContextType::Property => TJS2_CG_CONTEXT_PROPERTY,
        ContextType::PropertySetter => TJS2_CG_CONTEXT_PROPERTY_SETTER,
        ContextType::PropertyGetter => TJS2_CG_CONTEXT_PROPERTY_GETTER,
        ContextType::Class => TJS2_CG_CONTEXT_CLASS,
        ContextType::SuperClassGetter => TJS2_CG_CONTEXT_SUPER_CLASS_GETTER,
    }
}

/// The container's constant-data section's tag.
const DATA_TAG: &[u8; 4] = b"DATA";
/// The container's object section's tag.
const OBJECTS_TAG: &[u8; 4] = b"OBJS";
/// One context's record tag.
const CONTEXT_TAG: &[u8; 4] = b"TJS2";
/// The container's source section's tag.
const SOURCE_TAG: &[u8; 4] = b"SRCS";

/// The container's kind of a byte constant.
const CONTAINER_BYTE: i16 = 6;
/// The container's kind of a short constant.
const CONTAINER_SHORT: i16 = 7;
/// The container's kind of a 32-bit integer constant.
const CONTAINER_INTEGER: i16 = 8;
/// The container's kind of a 64-bit integer constant.
const CONTAINER_LONG: i16 = 9;
/// The container's kind of a real constant.
const CONTAINER_REAL: i16 = 5;
/// The container's kind of a string constant.
const CONTAINER_STRING: i16 = 3;
/// The container's kind of a byte-string constant.
const CONTAINER_OCTET: i16 = 4;
/// The container's kind of an object constant.
const CONTAINER_OBJECT: i16 = 1;
/// The container's kind of a context's object.
const CONTAINER_CONTEXT: i16 = 2;
/// The container's kind of the empty value.
const CONTAINER_VOID: i16 = 0;

/// The options a write is made with.
#[derive(Clone, Copy, Debug)]
pub struct WriteOptions<'source> {
    /// The text the block was compiled from.
    ///
    /// The container carries this text in its source section; an image alone
    /// holds only the line table, not the characters.
    pub source: &'source str,
    /// Whether the contexts carry their source positions, and the source
    /// section carries only the text.
    pub outputdebug: bool,
}

impl<'source> WriteOptions<'source> {
    /// Writes a container without source positions in the contexts.
    pub fn new(source: &'source str) -> Self {
        Self {
            source,
            outputdebug: false,
        }
    }

    /// Writes a container with the source positions in the contexts.
    pub fn with_debug(source: &'source str) -> Self {
        Self {
            source,
            outputdebug: true,
        }
    }
}

/// The reason an image could not become a container.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WriteError {
    /// The image holds no block.
    #[error("the script block has no image")]
    NoImage,
    /// The image's block and its contexts disagree about their count.
    #[error("the block names {named} contexts and the image holds {actual}")]
    ContextCount {
        /// The count the block names.
        named: usize,
        /// The count the image holds.
        actual: usize,
    },
    /// The image's block and the image disagree about their line table.
    #[error("the block names {named} lines and the image holds {actual}")]
    LineCount {
        /// The count the block names.
        named: usize,
        /// The count the image holds.
        actual: usize,
    },
    /// A count a pointer claims cannot be a length.
    #[error("{0} is negative")]
    Negative(&'static str),
    /// A pointer the image needs is absent.
    #[error("{0} is null")]
    Null(&'static str),
    /// A value cannot be named in the field the container gives it.
    #[error("{0} is outside the field that names it")]
    TooLarge(&'static str),
    /// A context relation names no context of the block.
    #[error("{what} names context {index} of {count}")]
    ContextIndex {
        /// The relation that was read.
        what: &'static str,
        /// The index it holds.
        index: i32,
        /// The number of contexts the block holds.
        count: usize,
    },
    /// An instruction ends past the code stream.
    #[error("a code stream ends inside an instruction")]
    Truncated,
    /// An instruction has no encoding in the layout.
    #[error("the opcode {0} at word {1} has no encoding")]
    InvalidOpcode(i32, usize),
    /// A register address does not name a whole register.
    #[error("the register address {0} is misaligned")]
    MisalignedRegister(i32),
    /// A code address does not name a whole word.
    #[error("the code address {0} is misaligned")]
    MisalignedCode(i32),
    /// An argument list the image holds cannot be written.
    #[error("a code stream holds {0}")]
    Broken(&'static str),
    /// A value's kind is not one the image defines.
    #[error("a constant of kind {0} has no container form")]
    ConstantKind(c_int),
    /// A live object has no slot in the constant pool.
    #[error("a live object constant has no container form")]
    LiveObject,
}

/// Writes an image as the compiled-script container.
///
/// The instruction operands are turned from VM addresses back into the indices
/// the container holds with the decoder's own layout: the writer does not keep
/// a second table of operand widths. The source section carries the text the
/// image's line table came from, and the positions live either in that section
/// or in the contexts, as the options say.
///
/// # Errors
///
/// [`WriteError`] names any field of the image that cannot be represented in
/// the container. No unrepresentable value is truncated or replaced.
pub fn write_image(image: &Image, options: WriteOptions<'_>) -> Result<Vec<u8>, WriteError> {
    let block = image.block.as_ref().ok_or(WriteError::NoImage)?;
    let count = count_of(block.context_count, "the block's context count")?;
    if count != image.contexts.len() {
        return Err(WriteError::ContextCount {
            named: count,
            actual: image.contexts.len(),
        });
    }
    let lines = count_of(block.line_count, "the block's line count")?;
    if lines != image.lines.len() {
        return Err(WriteError::LineCount {
            named: lines,
            actual: image.lines.len(),
        });
    }
    let top = count_of(block.top_level, "the top-level context")?;
    if top >= count {
        return Err(WriteError::ContextIndex {
            what: "the top-level context",
            index: i32::try_from(top).map_err(|_| WriteError::TooLarge("the top-level context"))?,
            count,
        });
    }

    let registrations = member_registrations(image, count)?;
    let mut pool = Pool::default();
    let mut bodies = Vec::with_capacity(count);
    let mut objects_size = 16usize;
    for (index, context) in image.contexts.iter().enumerate() {
        let body = write_context(
            context,
            count,
            image.objects.len(),
            &registrations[index],
            &mut pool,
            options.outputdebug,
        )?;
        objects_size = objects_size
            .checked_add(
                body.len()
                    .checked_add(8)
                    .ok_or(WriteError::TooLarge("a context's record"))?,
            )
            .ok_or(WriteError::TooLarge("the object section"))?;
        bodies.push((index, body));
    }
    let data = pool.export()?;
    let data_size = data
        .len()
        .checked_add(8)
        .ok_or(WriteError::TooLarge("the constant pool"))?;
    let source = write_source(options.source, options.outputdebug, &image.contexts)?;
    let source_size = source
        .len()
        .checked_add(8)
        .ok_or(WriteError::TooLarge("the source section"))?;
    let file_size = data_size
        .checked_add(objects_size)
        .and_then(|size| size.checked_add(source_size))
        .and_then(|size| size.checked_add(12))
        .ok_or(WriteError::TooLarge("the compiled script"))?;

    let mut out = Output::default();
    out.bytes(TAG);
    out.u32(as_u32(file_size, "the compiled script's size")?);
    out.bytes(DATA_TAG);
    out.u32(as_u32(data_size, "the constant pool's size")?);
    out.bytes(&data);
    out.bytes(OBJECTS_TAG);
    out.u32(as_u32(objects_size, "the object section's size")?);
    out.i32(as_i32(top, "the top-level context")?);
    out.u32(as_u32(count, "the object count")?);
    for (_index, body) in &bodies {
        out.bytes(CONTEXT_TAG);
        out.u32(as_u32(body.len(), "a context's size")?);
        out.bytes(body);
    }
    out.bytes(SOURCE_TAG);
    out.u32(as_u32(source.len(), "the source section's size")?);
    out.bytes(&source);
    Ok(out.0)
}

/// Writes one context's record, filling the constant pool in the order the
/// fields are written.
fn write_context(
    context: &tjs2_codegen_context,
    count: usize,
    objects: usize,
    registrations: &[MemberRegistration],
    pool: &mut Pool,
    outputdebug: bool,
) -> Result<Vec<u8>, WriteError> {
    let mut out = Output::default();
    out.i32(relation(context.parent, count, "a context's parent")?);
    let name = if context.name.is_null() {
        -1
    } else {
        let units = units(context.name, context.name_length, "a context's name")?;
        pool.put_string(&units)?
    };
    out.i32(i32::from(name));
    out.i32(context.kind);
    out.i32(context.variable_count);
    out.i32(context.variable_reserve_count);
    out.i32(context.max_frame_count);
    out.i32(context.func_arg_count);
    out.i32(context.func_unnamed_arg_base);
    out.i32(context.func_collapse_base);
    out.i32(relation(
        context.prop_setter,
        count,
        "a context's property setter",
    )?);
    out.i32(relation(
        context.prop_getter,
        count,
        "a context's property getter",
    )?);
    out.i32(relation(
        context.super_class_getter,
        count,
        "a context's super-class getter",
    )?);

    let labels = view(
        context.labels,
        context.label_count,
        "a context's source positions",
    )?;
    if outputdebug {
        out.u32(as_u32(labels.len(), "a context's source-position count")?);
        for label in labels {
            out.i32(label.code_pos);
        }
        for label in labels {
            out.i32(label.source_pos);
        }
    } else {
        out.u32(0);
    }

    let code = view(context.code, context.code_size, "a context's code")?;
    let words = to_indices(code)?;
    out.u32(as_u32(words.len(), "a context's code size")?);
    for word in &words {
        out.i16(as_i16(i64::from(*word), "a code word")?);
    }
    if words.len() % 2 == 1 {
        out.u16(0);
    }

    let constants = view(
        context.constants,
        context.constant_count,
        "a context's constants",
    )?;
    out.u32(as_u32(constants.len(), "a context's constant count")?);
    for value in constants {
        let (kind, index) = pool.put_value(value, count, objects)?;
        out.i16(kind);
        out.i16(index);
    }

    let places = view(
        context.super_class_getter_pointer,
        context.super_class_getter_pointer_count,
        "a context's super-class places",
    )?;
    out.u32(as_u32(places.len(), "a context's super-class-place count")?);
    for place in places {
        out.i32(*place);
    }

    out.u32(as_u32(registrations.len(), "a context's member count")?);
    for property in registrations {
        out.i32(i32::from(pool.put_string(&property.name)?));
        out.i32(property.member);
    }
    Ok(out.0)
}

/// One member registration, written on the member's own context.
struct MemberRegistration {
    /// The name the member is registered under.
    name: Vec<u16>,
    /// The index of the member's context.
    member: i32,
}

/// Turns the parent-side registrations of the image into the child-side
/// registrations the container writes.
///
/// A function or a class contributes its members to the parent object, and the
/// container records that contribution on each member's own context. A
/// registration made by any other kind of parent has no record in the object
/// section.
fn member_registrations(
    image: &Image,
    count: usize,
) -> Result<Vec<Vec<MemberRegistration>>, WriteError> {
    let mut registrations: Vec<Vec<MemberRegistration>> = (0..count).map(|_| Vec::new()).collect();
    for parent in &image.contexts {
        let properties = view(
            parent.properties,
            parent.property_count,
            "a context's members",
        )?;
        for property in properties {
            let name = units(
                property.name,
                property.name_length,
                "a member registration's name",
            )?;
            let member = relation(property.member, count, "a member's context")?;
            let index =
                usize::try_from(member).map_err(|_| WriteError::TooLarge("a member's context"))?;
            let member_context = image
                .contexts
                .get(index)
                .ok_or(WriteError::TooLarge("a member's context"))?;
            let member_name = if member_context.name.is_null() {
                Vec::new()
            } else {
                units(
                    member_context.name,
                    member_context.name_length,
                    "a member's name",
                )?
            };
            if name != member_name {
                return Err(WriteError::Broken(
                    "a member registration names a context differently",
                ));
            }
            if parent.kind == TJS2_CG_CONTEXT_FUNCTION || parent.kind == TJS2_CG_CONTEXT_CLASS {
                registrations[index].push(MemberRegistration { name, member });
            }
        }
    }
    Ok(registrations)
}

/// Writes the source section: the text, and the source positions when the
/// contexts do not hold them.
fn write_source(
    source: &str,
    outputdebug: bool,
    contexts: &[tjs2_codegen_context],
) -> Result<Vec<u8>, WriteError> {
    let mut out = Output::default();
    out.i32(if outputdebug { 0 } else { 1 });
    let units: Vec<u16> = source.encode_utf16().collect();
    out.u32(as_u32(units.len(), "the source's length")?);
    for unit in &units {
        out.u16(*unit);
    }
    if outputdebug {
        return Ok(out.0);
    }
    out.u32(as_u32(
        contexts.len(),
        "the source section's context count",
    )?);
    for context in contexts {
        let labels = view(
            context.labels,
            context.label_count,
            "a context's source positions",
        )?;
        out.u32(as_u32(labels.len(), "a context's source-position count")?);
        for label in labels {
            out.i32(label.code_pos);
        }
        for label in labels {
            out.i32(label.source_pos);
        }
    }
    Ok(out.0)
}

/// The container's seven arrays, in the order the reader takes them.
#[derive(Default)]
struct Pool {
    bytes: Vec<i8>,
    shorts: Vec<i16>,
    integers: Vec<i32>,
    longs: Vec<i64>,
    doubles: Vec<u64>,
    strings: Vec<Vec<u16>>,
    octets: Vec<Vec<u8>>,
}

impl Pool {
    /// Adds a string and returns the index the constant slots hold.
    fn put_string(&mut self, text: &[u16]) -> Result<i16, WriteError> {
        if let Some(index) = self.strings.iter().position(|held| held == text) {
            return index_of(index, "a string constant");
        }
        self.strings.push(text.to_vec());
        index_of(self.strings.len() - 1, "a string constant")
    }

    /// Adds a byte string and returns the index the constant slots hold.
    fn put_octet(&mut self, bytes: &[u8]) -> Result<i16, WriteError> {
        if let Some(index) = self.octets.iter().position(|held| held == bytes) {
            return index_of(index, "a byte-string constant");
        }
        self.octets.push(bytes.to_vec());
        index_of(self.octets.len() - 1, "a byte-string constant")
    }

    /// Adds a double, with the one zero spelling the container needs.
    fn put_double(&mut self, number: f64) -> Result<i16, WriteError> {
        let mut bits = number.to_bits();
        if bits == (1u64 << 63) {
            bits = 0;
        }
        if let Some(index) = self.doubles.iter().position(|held| *held == bits) {
            return index_of(index, "a real constant");
        }
        self.doubles.push(bits);
        index_of(self.doubles.len() - 1, "a real constant")
    }

    /// Adds an integer in the narrowest signed form that holds it.
    ///
    /// The form is chosen by range, so the conversion in each arm cannot
    /// truncate: a value outside a form's range takes the next wider one, and
    /// a value outside every narrow range is a long.
    fn put_integer(&mut self, number: i64) -> Result<(i16, i16), WriteError> {
        if (i64::from(i8::MIN)..=i64::from(i8::MAX)).contains(&number) {
            let index = self.put_byte(number as i8)?;
            Ok((CONTAINER_BYTE, index))
        } else if (i64::from(i16::MIN)..=i64::from(i16::MAX)).contains(&number) {
            self.put_short(number as i16)
        } else if (i64::from(i32::MIN)..=i64::from(i32::MAX)).contains(&number) {
            self.put_integer32(number as i32)
        } else {
            self.put_long(number)
        }
    }

    /// Adds a short and answers its slot in the container.
    fn put_short(&mut self, narrow: i16) -> Result<(i16, i16), WriteError> {
        if let Some(index) = self.shorts.iter().position(|held| *held == narrow) {
            return Ok((CONTAINER_SHORT, index_of(index, "a short constant")?));
        }
        self.shorts.push(narrow);
        Ok((
            CONTAINER_SHORT,
            index_of(self.shorts.len() - 1, "a short constant")?,
        ))
    }

    /// Adds a 32-bit integer and answers its slot in the container.
    fn put_integer32(&mut self, narrow: i32) -> Result<(i16, i16), WriteError> {
        if let Some(index) = self.integers.iter().position(|held| *held == narrow) {
            return Ok((CONTAINER_INTEGER, index_of(index, "an integer constant")?));
        }
        self.integers.push(narrow);
        Ok((
            CONTAINER_INTEGER,
            index_of(self.integers.len() - 1, "an integer constant")?,
        ))
    }

    /// Adds a long and answers its slot in the container.
    fn put_long(&mut self, number: i64) -> Result<(i16, i16), WriteError> {
        if let Some(index) = self.longs.iter().position(|held| *held == number) {
            return Ok((CONTAINER_LONG, index_of(index, "a long constant")?));
        }
        self.longs.push(number);
        Ok((
            CONTAINER_LONG,
            index_of(self.longs.len() - 1, "a long constant")?,
        ))
    }

    /// Adds a value of the narrowest signed byte form.
    fn put_byte(&mut self, number: i8) -> Result<i16, WriteError> {
        if let Some(index) = self.bytes.iter().position(|held| *held == number) {
            return index_of(index, "a byte constant");
        }
        self.bytes.push(number);
        index_of(self.bytes.len() - 1, "a byte constant")
    }

    /// The kind and pool index of one image value.
    fn put_value(
        &mut self,
        value: &tjs2_codegen_value,
        count: usize,
        objects: usize,
    ) -> Result<(i16, i16), WriteError> {
        match value.kind {
            TJS2_CG_VALUE_VOID => Ok((CONTAINER_VOID, 0)),
            TJS2_CG_VALUE_INTEGER => self.put_integer(value.integer),
            TJS2_CG_VALUE_REAL => Ok((CONTAINER_REAL, self.put_double(value.real)?)),
            TJS2_CG_VALUE_STRING => {
                let text = units(value.string, value.string_length, "a string constant")?;
                Ok((CONTAINER_STRING, self.put_string(&text)?))
            }
            TJS2_CG_VALUE_OCTET => {
                let bytes = bytes(value.octet, value.octet_length, "a byte-string constant")?;
                Ok((CONTAINER_OCTET, self.put_octet(&bytes)?))
            }
            TJS2_CG_VALUE_NULL => Ok((CONTAINER_OBJECT, 0)),
            TJS2_CG_VALUE_OBJECT => {
                if value.object == 0 {
                    Ok((CONTAINER_OBJECT, 0))
                } else {
                    Err(WriteError::LiveObject)
                }
            }
            TJS2_CG_VALUE_CONTEXT => {
                let index = relation_u64(value.object, count, "a context constant")?;
                Ok((
                    CONTAINER_CONTEXT,
                    as_i16(i64::from(index), "a context constant")?,
                ))
            }
            TJS2_CG_VALUE_ARRAY | TJS2_CG_VALUE_DICTIONARY => {
                let index = usize::try_from(value.object)
                    .map_err(|_| WriteError::TooLarge("a constant object's index"))?;
                if index >= objects {
                    return Err(WriteError::TooLarge("a constant object's index"));
                }
                Ok((CONTAINER_OBJECT, -1))
            }
            kind => Err(WriteError::ConstantKind(kind)),
        }
    }

    /// The constant pool's bytes, with every array padded as the reader walks
    /// it.
    fn export(&self) -> Result<Vec<u8>, WriteError> {
        let mut out = Output::default();
        out.u32(as_u32(self.bytes.len(), "the byte-constant count")?);
        for number in &self.bytes {
            out.u8(number.cast_unsigned());
        }
        out.zeros(padding(self.bytes.len()));

        out.u32(as_u32(self.shorts.len(), "the short-constant count")?);
        for number in &self.shorts {
            out.i16(*number);
        }
        if self.shorts.len() % 2 == 1 {
            out.zeros(2);
        }

        out.u32(as_u32(self.integers.len(), "the integer-constant count")?);
        for number in &self.integers {
            out.i32(*number);
        }

        out.u32(as_u32(self.longs.len(), "the long-constant count")?);
        for number in &self.longs {
            out.i64(*number);
        }

        out.u32(as_u32(self.doubles.len(), "the real-constant count")?);
        for bits in &self.doubles {
            out.i64(bits.cast_signed());
        }

        out.u32(as_u32(self.strings.len(), "the string-constant count")?);
        for text in &self.strings {
            out.u32(as_u32(text.len(), "a string's length")?);
            for unit in text {
                out.u16(*unit);
            }
            if text.len() % 2 == 1 {
                out.u16(0);
            }
        }

        out.u32(as_u32(self.octets.len(), "the byte-string count")?);
        for octet in &self.octets {
            out.u32(as_u32(octet.len(), "a byte string's length")?);
            out.bytes(octet);
            out.zeros(padding(octet.len()));
        }
        Ok(out.0)
    }
}

/// The padding after `count` one-byte elements.
fn padding(count: usize) -> usize {
    count.next_multiple_of(4) - count
}

/// A byte buffer that writes every field in the little-endian order the reader
/// takes.
#[derive(Default)]
struct Output(Vec<u8>);

impl Output {
    /// Appends raw bytes.
    fn bytes(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }

    /// Appends zero bytes.
    fn zeros(&mut self, count: usize) {
        for _ in 0..count {
            self.u8(0);
        }
    }

    /// Appends one unsigned byte.
    fn u8(&mut self, value: u8) {
        self.0.push(value);
    }

    /// Appends one signed sixteen-bit value.
    fn i16(&mut self, value: i16) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    /// Appends one unsigned sixteen-bit value.
    fn u16(&mut self, value: u16) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    /// Appends one signed thirty-two-bit value.
    fn i32(&mut self, value: i32) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    /// Appends one unsigned thirty-two-bit value.
    fn u32(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    /// Appends one signed sixty-four-bit value.
    fn i64(&mut self, value: i64) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }
}

/// Turns the image's VM addresses into the indices the container holds, using
/// the operand layout the reader uses.
fn to_indices(code: &[i32]) -> Result<Vec<i32>, WriteError> {
    let mut indices = code.to_vec();
    let mut at = 0usize;
    while at < code.len() {
        let opcode = *code.get(at).ok_or(WriteError::Truncated)?;
        let layout = decode::layout_of(opcode).ok_or(WriteError::InvalidOpcode(opcode, at))?;
        let length = decode::length(code, at).map_err(|_| WriteError::Truncated)?;
        let mut slot = at.checked_add(1).ok_or(WriteError::Truncated)?;
        for kind in layout.fixed.iter().take(layout.fixed_count) {
            let word = indices.get_mut(slot).ok_or(WriteError::Truncated)?;
            to_index(word, *kind)?;
            slot = slot.checked_add(1).ok_or(WriteError::Truncated)?;
        }
        if layout.tail == TailKind::RegList {
            let count = *code.get(slot).ok_or(WriteError::Truncated)?;
            slot = slot.checked_add(1).ok_or(WriteError::Truncated)?;
            if count == -1 {
                // the caller's own arguments, unchanged
            } else if count == -2 {
                let pairs = *code.get(slot).ok_or(WriteError::Truncated)?;
                slot = slot.checked_add(1).ok_or(WriteError::Truncated)?;
                let pairs = count_of(pairs, "an expanded argument list")?;
                for _ in 0..pairs {
                    let flag = *code.get(slot).ok_or(WriteError::Truncated)?;
                    if flag != 0 && flag != 1 {
                        return Err(WriteError::Broken(
                            "an expanded argument names an unknown flag",
                        ));
                    }
                    let register = slot.checked_add(1).ok_or(WriteError::Truncated)?;
                    let word = indices.get_mut(register).ok_or(WriteError::Truncated)?;
                    to_index(word, ArgKind::Reg)?;
                    slot = register.checked_add(1).ok_or(WriteError::Truncated)?;
                }
            } else if count < 0 {
                return Err(WriteError::Broken(
                    "an argument count is neither a list nor a marker",
                ));
            } else {
                let count = count_of(count, "an argument list")?;
                for _ in 0..count {
                    let word = indices.get_mut(slot).ok_or(WriteError::Truncated)?;
                    to_index(word, ArgKind::Reg)?;
                    slot = slot.checked_add(1).ok_or(WriteError::Truncated)?;
                }
            }
        }
        if slot != at.checked_add(length).ok_or(WriteError::Truncated)? {
            return Err(WriteError::Broken(
                "the operands do not span the instruction the layout measures",
            ));
        }
        at += length;
    }
    Ok(indices)
}

/// Turns one operand from an address into an index.
fn to_index(word: &mut i32, kind: ArgKind) -> Result<(), WriteError> {
    match kind {
        ArgKind::Plain => Ok(()),
        ArgKind::Reg => {
            if word.checked_rem(VARIANT_SIZE) != Some(0) {
                return Err(WriteError::MisalignedRegister(*word));
            }
            *word = vm_reg_from_addr(*word);
            let narrowed = as_i16(i64::from(*word), "a register index")?;
            *word = i32::from(narrowed);
            Ok(())
        }
        ArgKind::Code => {
            if word.checked_rem(4) != Some(0) {
                return Err(WriteError::MisalignedCode(*word));
            }
            *word = vm_code_from_addr(*word);
            let narrowed = as_i16(i64::from(*word), "a code index")?;
            *word = i32::from(narrowed);
            Ok(())
        }
    }
}

/// A count or a nonnegative field as a length.
fn count_of(value: i32, what: &'static str) -> Result<usize, WriteError> {
    usize::try_from(value).map_err(|_| WriteError::Negative(what))
}

/// A non-negative index into the block's contexts.
fn relation(value: i32, count: usize, what: &'static str) -> Result<i32, WriteError> {
    if value == -1 {
        return Ok(value);
    }
    let index = count_of(value, what)?;
    if index >= count {
        return Err(WriteError::ContextIndex {
            what,
            index: value,
            count,
        });
    }
    Ok(value)
}

/// A non-negative index held as an unsigned value.
fn relation_u64(value: u64, count: usize, what: &'static str) -> Result<i32, WriteError> {
    let index = usize::try_from(value).map_err(|_| WriteError::TooLarge(what))?;
    if index >= count {
        return Err(WriteError::ContextIndex {
            what,
            index: as_i32(index, what)?,
            count,
        });
    }
    as_i32(index, what)
}

/// A length as an index the pool's slots can hold.
fn index_of(index: usize, what: &'static str) -> Result<i16, WriteError> {
    let index = i32::try_from(index).map_err(|_| WriteError::TooLarge(what))?;
    as_i16(i64::from(index), what)
}

/// A number as the container's signed sixteen-bit field.
fn as_i16(value: i64, what: &'static str) -> Result<i16, WriteError> {
    i16::try_from(value).map_err(|_| WriteError::TooLarge(what))
}

/// A length as the container's signed thirty-two-bit field.
fn as_i32(value: usize, what: &'static str) -> Result<i32, WriteError> {
    i32::try_from(value).map_err(|_| WriteError::TooLarge(what))
}

/// A length as the container's unsigned thirty-two-bit field.
fn as_u32(value: usize, what: &'static str) -> Result<u32, WriteError> {
    u32::try_from(value).map_err(|_| WriteError::TooLarge(what))
}

/// The characters a pointer names, copied so the caller does not hold the
/// image's pointer.
fn units(pointer: *const u16, length: i32, what: &'static str) -> Result<Vec<u16>, WriteError> {
    Ok(view(pointer, length, what)?.to_vec())
}

/// The bytes a pointer names, copied so the caller does not hold the image's
/// pointer.
fn bytes(pointer: *const u8, length: i32, what: &'static str) -> Result<Vec<u8>, WriteError> {
    Ok(view(pointer, length, what)?.to_vec())
}

/// A slice of an area the image owns.
///
/// The image holds every area it points at until it is dropped, so a slice
/// made here is valid for as long as the image is borrowed.
fn view<'a, T>(pointer: *const T, count: i32, what: &'static str) -> Result<&'a [T], WriteError> {
    if count < 0 {
        return Err(WriteError::Negative(what));
    }
    if count == 0 {
        return Ok(&[]);
    }
    if pointer.is_null() {
        return Err(WriteError::Null(what));
    }
    let length = usize::try_from(count).map_err(|_| WriteError::TooLarge(what))?;
    // SAFETY: the image owns this area and keeps it alive while it is borrowed;
    // `length` is the count the image records for it.
    Ok(unsafe { std::slice::from_raw_parts(pointer, length) })
}
