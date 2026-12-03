//! The bytecode container against the generator's own code stream.
//!
//! `tests/fixtures/bytecode.txt` holds the `TJS2100` container the engine's
//! writer produced for eight scripts; `crates/tjs/examples/bytecode_oracle.rs`
//! records it. The container is the file a game ships in place of its source,
//! and the reference's loader is the only thing that reads it back
//! (`reference/krkr2/cpp/core/tjs2/tjsByteCodeLoader.cpp:29-64`), so the
//! record is the specification both for a reader and for a writer.
//!
//! The checks below parse the container, walk every instruction with the
//! decoder's own layout table, and compare the result with the code stream the
//! front end generates for the same script: the container's operands are
//! indices, and the stream's are the VM's scaled addresses, so the walk
//! converts them exactly as the loader does
//! (`reference/krkr2/cpp/core/tjs2/tjsByteCodeLoader.cpp:387-743`).
//!
//! A record that holds only the header is a failure, not a pass: the table
//! must be recorded before the check means anything.

use std::fs;
use std::path::PathBuf;

use tjs::vm::codegen::ffi::{WriteOptions, write_image};
use tjs::vm::codegen::opcode::{vm_code_addr, vm_reg_addr};
use tjs::vm::compile;
use tjs::vm::runtime::exec::bytecode;
use tjs::vm::runtime::exec::decode::{self, ArgKind, TailKind};

/// The container's file tag: `TJS2100` and a NUL.
const FILE_TAG: &[u8; 8] = b"TJS2100\0";

/// The tag of the constant-data section.
const DATA_TAG: &[u8; 4] = b"DATA";

/// The tag of the object section.
const OBJS_TAG: &[u8; 4] = b"OBJS";

/// The tag of a context's chunk.
const CODE_TAG: &[u8; 4] = b"TJS2";

/// The tag of the source section.
const SRC_TAG: &[u8; 4] = b"SRCS";

/// The argument-list flag that passes the register's value.
const FAT_NORMAL: i32 = 0;

/// The argument-list flag that splices an array's elements.
const FAT_EXPAND: i32 = 1;

/// One recorded row.
struct Row {
    /// The id the recorder named the probe by.
    id: String,
    /// Whether the compiled block keeps a result register.
    isresult: bool,
    /// Whether the writer embeds the debug information.
    outputdebug: bool,
    /// Whether the script is an expression.
    isexpression: bool,
    /// The label the block carries.
    name: String,
    /// The line-number offset the writer was told to report.
    lineofs: i32,
    /// The script the writer compiled.
    source: String,
    /// The container, as bytes.
    bytes: Vec<u8>,
}

/// One context of the container.
struct Context {
    /// The index of the parent context, or -1.
    parent: i32,
    /// The kind of the context.
    kind: i32,
    /// The number of local variables the context's name space held.
    variable_count: i32,
    /// The number of registers the context reserves for itself.
    variable_reserve_count: i32,
    /// The greatest number of frames the context needs.
    max_frame_count: i32,
    /// The number of arguments the context declares.
    func_arg_count: i32,
    /// The base of the unnamed argument array.
    func_unnamed_arg_base: i32,
    /// The base of the collapsed argument.
    func_collapse_base: i32,
    /// The index of the property's setter context, or -1.
    prop_setter: i32,
    /// The index of the property's getter context, or -1.
    prop_getter: i32,
    /// The index of the super-class proxy context, or -1.
    super_class_getter: i32,
    /// The number of source positions the context carries in the object
    /// section; only a debug container carries them.
    debug_positions: usize,
    /// The code stream, as the container holds it: indices, not addresses.
    code: Vec<i32>,
    /// The constant area's entries: the value's type and its index.
    data: Vec<(i16, i16)>,
    /// The places the super class is evaluated.
    super_class_getters: Vec<i32>,
    /// The members the context contributes: the name's index and the member
    /// context's index.
    properties: Vec<(i32, i32)>,
}

/// One parsed container.
struct Container {
    /// The size the header names.
    file_size: u32,
    /// The index of the top-level context, or -1.
    toplevel: i32,
    /// The contexts, in the container's order.
    contexts: Vec<Context>,
    /// Whether the container carries the source section.
    has_source_section: bool,
}

#[test]
fn every_container_is_the_file_the_loader_reads() {
    let rows = record();
    for row in &rows {
        assert_eq!(
            row.lineofs, 0,
            "{}: the record names no line offset",
            row.id
        );
        // The front end's plain entry compiles without a result and without
        // expression mode, which is the option set the record was written
        // with; a row that asked for another set would not be comparable.
        assert!(
            !row.isresult && !row.isexpression,
            "{}: the record uses an option set the check does not rebuild",
            row.id
        );
        let container = parse(&row.id, &row.bytes);
        for context in &container.contexts {
            println!("{}: {}", row.id, mnemonics(&context.code));
        }
        assert_eq!(
            usize::try_from(container.file_size).unwrap_or(usize::MAX),
            row.bytes.len(),
            "{}: the header's size is the file's",
            row.id
        );
        assert!(
            container.toplevel >= 0
                && usize::try_from(container.toplevel).unwrap_or(usize::MAX)
                    < container.contexts.len(),
            "{}: the top-level index {} names no context",
            row.id,
            container.toplevel
        );
        assert!(
            !container.contexts.is_empty(),
            "{}: the container holds no context",
            row.id
        );
        // Every instruction is walkable and every operand slot exists: this is
        // the loader's own check (`tjsByteCodeLoader.cpp:389-391`), and it is
        // what a writer that registered only a family's base opcode would
        // break.
        for (index, context) in container.contexts.iter().enumerate() {
            let mut ip = 0usize;
            while ip < context.code.len() {
                let length = decode::length(&context.code, ip).unwrap_or_else(|fault| {
                    panic!(
                        "{}: context {index} is unreadable at {ip}: {fault} ({:?})",
                        row.id, context.code
                    )
                });
                assert!(
                    length > 0,
                    "{}: context {index} has an empty instruction at {ip}",
                    row.id
                );
                ip += length;
            }
            assert_eq!(
                ip,
                context.code.len(),
                "{}: context {index} ends inside an instruction",
                row.id
            );
        }
        // The container holds the positions in the object section exactly when
        // the writer was asked for the debug information, and the source
        // section carries the text either way
        // (`tjsScriptBlock.cpp:922-1040`).
        if row.outputdebug {
            assert!(
                container
                    .contexts
                    .iter()
                    .any(|context| context.debug_positions > 0),
                "{}: a debug container holds no source position",
                row.id
            );
        } else {
            assert!(
                container
                    .contexts
                    .iter()
                    .all(|context| context.debug_positions == 0),
                "{}: a container without debug information holds source positions",
                row.id
            );
        }
        assert!(
            container.has_source_section,
            "{}: the container has no source section",
            row.id
        );
    }
}

#[test]
fn the_container_is_the_generators_own_code() {
    let rows = record();
    let mut problems = Vec::new();
    for row in &rows {
        let container = parse(&row.id, &row.bytes);
        // The writer compiles with the options the recorded row names; the
        // front end's plain entry is the same script with no result and no
        // debug information.
        let image = match compile(&row.source, &row.name) {
            Ok(image) => image,
            Err(error) => {
                problems.push(format!(
                    "{}: the front end refused the script: {error}",
                    row.id
                ));
                continue;
            }
        };
        let block = match &image.block {
            Some(block) => block,
            None => {
                problems.push(format!("{}: the image holds no block", row.id));
                continue;
            }
        };
        if block.top_level != container.toplevel {
            problems.push(format!(
                "{}: the container's top level is {}, the image's is {}",
                row.id, container.toplevel, block.top_level
            ));
        }
        let contexts = match usize::try_from(block.context_count) {
            Ok(count) => count,
            Err(_) => {
                problems.push(format!("{}: the image's context count is negative", row.id));
                continue;
            }
        };
        if contexts != container.contexts.len() {
            problems.push(format!(
                "{}: the container holds {} contexts, the image {}",
                row.id,
                container.contexts.len(),
                contexts
            ));
            continue;
        }
        // The members a context registers: the image carries the list on the
        // parent, and the container carries one entry on each member's own
        // context (`tjsScriptBlock.cpp:391-405`, `:735-760`), so the two are
        // compared as the set of member indices they name.
        let mut image_members: Vec<i32> = Vec::new();
        for image_context in &image.contexts {
            if image_context.property_count <= 0 {
                continue;
            }
            // SAFETY: the image owns the array for the count it names.
            let properties = unsafe {
                std::slice::from_raw_parts(
                    image_context.properties,
                    usize::try_from(image_context.property_count).unwrap_or(0),
                )
            };
            image_members.extend(properties.iter().map(|property| property.member));
        }
        let mut container_members: Vec<i32> = container
            .contexts
            .iter()
            .flat_map(|context| context.properties.iter().map(|(_, member)| *member))
            .collect();
        image_members.sort_unstable();
        container_members.sort_unstable();
        if container_members != image_members {
            problems.push(format!(
                "{}: the container's members are {container_members:?}, the image's {image_members:?}",
                row.id
            ));
        }
        for (index, container_context) in container.contexts.iter().enumerate() {
            let image_context = match image.contexts.get(index) {
                Some(context) => context,
                None => {
                    problems.push(format!("{}: the image has no context {index}", row.id));
                    continue;
                }
            };
            // The fields the container's header carries, in the order the
            // writer writes them (`tjsInterCodeContext.cpp:341-352`).
            for (name, left, right) in [
                ("parent", container_context.parent, image_context.parent),
                ("kind", container_context.kind, image_context.kind),
                (
                    "variable_count",
                    container_context.variable_count,
                    image_context.variable_count,
                ),
                (
                    "variable_reserve_count",
                    container_context.variable_reserve_count,
                    image_context.variable_reserve_count,
                ),
                (
                    "max_frame_count",
                    container_context.max_frame_count,
                    image_context.max_frame_count,
                ),
                (
                    "func_arg_count",
                    container_context.func_arg_count,
                    image_context.func_arg_count,
                ),
                (
                    "func_unnamed_arg_base",
                    container_context.func_unnamed_arg_base,
                    image_context.func_unnamed_arg_base,
                ),
                (
                    "func_collapse_base",
                    container_context.func_collapse_base,
                    image_context.func_collapse_base,
                ),
                (
                    "prop_setter",
                    container_context.prop_setter,
                    image_context.prop_setter,
                ),
                (
                    "prop_getter",
                    container_context.prop_getter,
                    image_context.prop_getter,
                ),
                (
                    "super_class_getter",
                    container_context.super_class_getter,
                    image_context.super_class_getter,
                ),
            ] {
                if left != right {
                    problems.push(format!(
                        "{}: context {index} {name} is {left} in the container and {right} in the image",
                        row.id
                    ));
                }
            }
            // The code: the container's indices converted the way the loader
            // converts them, against the image's own words.
            let image_code = match usize::try_from(image_context.code_size) {
                Ok(size) if !image_context.code.is_null() => {
                    // SAFETY: the image owns the code stream for `code_size`
                    // words, and it outlives this slice.
                    unsafe { std::slice::from_raw_parts(image_context.code, size) }
                }
                _ => {
                    problems.push(format!("{}: context {index} has no code", row.id));
                    continue;
                }
            };
            // The constant area: the container's entries against the image's
            // constants (the types are the reference's, the indices are the
            // container's).
            if container_context.data.len()
                != usize::try_from(image_context.constant_count).unwrap_or(usize::MAX)
            {
                problems.push(format!(
                    "{}: context {index} holds {} constants, the image {}",
                    row.id,
                    container_context.data.len(),
                    image_context.constant_count
                ));
            }
            // The places the super class is evaluated, and the members the
            // context registers on its parent: the name is a constant index in
            // the container, so only the member's context index is comparable.
            let image_super = if image_context.super_class_getter_pointer_count > 0 {
                // SAFETY: the image owns the array for the count it names.
                Some(unsafe {
                    std::slice::from_raw_parts(
                        image_context.super_class_getter_pointer,
                        usize::try_from(image_context.super_class_getter_pointer_count)
                            .unwrap_or(0),
                    )
                })
            } else {
                None
            };
            if container_context.super_class_getters.as_slice() != image_super.unwrap_or(&[]) {
                problems.push(format!(
                    "{}: context {index} super-class places are {:?}, the image's {:?}",
                    row.id, container_context.super_class_getters, image_super
                ));
            }
            let _ = &container_context.properties;
            match to_loader_addresses(&container_context.code) {
                Ok(converted) => {
                    if converted != image_code {
                        problems.push(format!(
                            "{}: context {index} code differs\n    container: {:?}\n    image:     {:?}",
                            row.id,
                            mnemonics(&converted),
                            mnemonics(image_code)
                        ));
                    }
                }
                Err(reason) => problems.push(format!("{}: context {index}: {reason}", row.id)),
            }
        }
    }
    assert!(
        problems.is_empty(),
        "the container is not the generator's own code:\n  {}",
        problems.join("\n  ")
    );
}

#[test]
fn the_compound_and_increment_forms_are_the_references() {
    let rows = record();
    // A compound assignment on a property emits the property's own form of the
    // operation: the base opcode plus one for the direct property form
    // (`reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.cpp:2071-2093`).
    let member = row(&rows, "member_add_eq");
    let member_codes = codes(member);
    assert!(
        has(&member_codes, "ADDPD"),
        "a member's `+=` emits ADDPD, the file holds {}",
        mnemonics(&member_codes)
    );
    // A name at a script's top level is a member of the top-level object, so
    // its `+=` is the same direct-property form as a member's: the variable's
    // path is for a register, which a function's own local variable is
    // (`reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.cpp:2211-2229`).
    let top = row(&rows, "x_add_eq");
    let top_codes = codes(top);
    assert!(
        has(&top_codes, "ADDPD"),
        "a top-level name's `+=` emits ADDPD, the file holds {}",
        mnemonics(&top_codes)
    );
    // A function's local variable is a register, and its `+=` is the base
    // opcode with the variable's register and the value's register
    // (`reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.cpp:2211-2229`).
    let local = row(&rows, "local_add_eq");
    let local_codes = codes(local);
    assert!(
        has(&local_codes, "ADD") && !has(&local_codes, "ADDPD"),
        "a local variable's `+=` emits ADD, the file holds {}",
        mnemonics(&local_codes)
    );
    let local_inc = row(&rows, "local_post_inc");
    let local_inc_codes = codes(local_inc);
    assert!(
        has(&local_inc_codes, "INC") && !has(&local_inc_codes, "INCPD"),
        "a local variable's `++` emits INC, the file holds {}",
        mnemonics(&local_inc_codes)
    );
    // Every property form the record holds is the family's form: the increment
    // families have their own PD opcode too
    // (`tjsVMCodes.h` orders a family as the base, PD, PI, P).
    for (id, family) in [
        ("x_post_inc", "INCPD"),
        ("x_pre_inc", "INCPD"),
        ("x_post_dec", "DECPD"),
        ("x_pre_dec", "DECPD"),
    ] {
        let codes = codes(row(&rows, id));
        assert!(
            has(&codes, family),
            "{id}: the file holds {}",
            mnemonics(&codes)
        );
    }
    // With the result discarded, the post-positioning form is the
    // pre-positioning form's instruction: the copy that keeps the old value is
    // emitted only when the value is needed
    // (`reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.cpp:2231-2270`).
    let post = codes(row(&rows, "x_post_inc"));
    let pre = codes(row(&rows, "x_pre_inc"));
    assert_eq!(
        mnemonics(&post),
        mnemonics(&pre),
        "with the value discarded, `x++` and `++x` are the same code"
    );
    // A class's methods are contexts of their own, and the container names
    // them.
    let class = row(&rows, "class_methods");
    let container = parse(&class.id, &class.bytes);
    assert!(
        container.contexts.len() > 1,
        "a class's methods are contexts of their own"
    );
}

#[test]
fn the_writer_reproduces_the_recorded_containers() {
    // reference/krkr2/cpp/core/tjs2/tjsScriptBlock.cpp:922-1023: the file's
    // tag, sections, context records and source section are the writer's
    // contract, and a record that differs from it is a format divergence.
    for row in record() {
        // The recorded block names its top-level context `global`; the
        // record's `name` field is the diagnostic label, not that name.
        let image = match compile(&row.source, "global") {
            Ok(image) => image,
            Err(error) => panic!("{}: the front end refused the script: {error}", row.id),
        };
        let options = if row.outputdebug {
            WriteOptions::with_debug(&row.source)
        } else {
            WriteOptions::new(&row.source)
        };
        let bytes = match write_image(&image, options) {
            Ok(bytes) => bytes,
            Err(error) => panic!("{}: the writer refused: {error}", row.id),
        };
        assert_eq!(bytes, row.bytes, "{}: the container differs", row.id);
    }
}

#[test]
fn a_perturbed_container_is_refused() {
    // reference/krkr2/cpp/core/tjs2/tjsByteCodeLoader.cpp:29-64: a file whose
    // tag, size or code count disagrees with its contents is not a container.
    let recorded = record();
    let row = row(&recorded, "x_add_eq");
    let mut tag = row.bytes.clone();
    tag[0] = b'X';
    assert!(bytecode::load(&tag).is_err(), "a changed tag is refused");

    let mut size = row.bytes.clone();
    size[8] ^= 1;
    assert!(
        bytecode::load(&size).is_err(),
        "a changed file size is refused"
    );

    let data_size =
        u32::from_le_bytes([row.bytes[16], row.bytes[17], row.bytes[18], row.bytes[19]]);
    let objects = match usize::try_from(data_size) {
        Ok(size) => size + 12,
        Err(error) => panic!("the recorded pool size is not a length: {error}"),
    };
    assert_eq!(&row.bytes[objects..objects + 4], b"OBJS");
    let mut count = row.bytes.clone();
    let at = objects + 76;
    count[at..at + 4].copy_from_slice(&0u32.to_le_bytes());
    assert!(
        bytecode::load(&count).is_err(),
        "a changed instruction count is refused"
    );
}

/// One recorded row by id.
fn row<'a>(rows: &'a [Row], id: &str) -> &'a Row {
    rows.iter()
        .find(|row| row.id == id)
        .unwrap_or_else(|| panic!("the record holds no {id} row"))
}

/// Every context's code, concatenated, for a mnemonic check.
fn codes(row: &Row) -> Vec<i32> {
    let container = parse(&row.id, &row.bytes);
    container
        .contexts
        .into_iter()
        .flat_map(|context| context.code)
        .collect()
}

/// Whether the code holds an instruction with this mnemonic.
fn has(code: &[i32], mnemonic: &str) -> bool {
    let mut ip = 0usize;
    while ip < code.len() {
        if decode::mnemonic(code[ip]) == mnemonic {
            return true;
        }
        match decode::length(code, ip) {
            Ok(length) => ip += length,
            Err(_) => return false,
        }
    }
    false
}

/// The mnemonics of a code stream, for a failure's text.
fn mnemonics(code: &[i32]) -> String {
    let mut names = Vec::new();
    let mut ip = 0usize;
    while ip < code.len() {
        names.push(decode::mnemonic(code[ip]));
        match decode::length(code, ip) {
            Ok(length) => ip += length,
            Err(_) => {
                names.push(String::from("<unreadable>"));
                break;
            }
        }
    }
    names.join(" ")
}

/// Converts the container's index operands to the VM's scaled addresses, the
/// way the loader does.
fn to_loader_addresses(code: &[i32]) -> Result<Vec<i32>, String> {
    let mut converted = code.to_vec();
    let mut ip = 0usize;
    while ip < code.len() {
        let opcode = code[ip];
        let layout = decode::layout_of(opcode)
            .ok_or_else(|| format!("the opcode {opcode} at {ip} has no layout"))?;
        let mut slot = ip + 1;
        for kind in layout.fixed.iter().take(layout.fixed_count) {
            *converted
                .get_mut(slot)
                .ok_or_else(|| format!("the operand {slot} is outside the code"))? = match kind {
                ArgKind::Reg => vm_reg_addr(*code.get(slot).unwrap_or(&0)),
                ArgKind::Code => vm_code_addr(*code.get(slot).unwrap_or(&0)),
                ArgKind::Plain => *code.get(slot).unwrap_or(&0),
            };
            slot += 1;
        }
        if layout.tail == TailKind::RegList {
            let count = code
                .get(slot)
                .copied()
                .ok_or_else(|| format!("the argument count at {slot} is outside the code"))?;
            slot += 1;
            if count == -1 {
                // the caller's own arguments, unchanged
            } else if count == -2 {
                let pairs = code
                    .get(slot)
                    .copied()
                    .ok_or_else(|| format!("the pair count at {slot} is outside the code"))?;
                slot += 1;
                if pairs < 0 {
                    return Err(format!("the pair count at {slot} is {pairs}"));
                }
                for _ in 0..pairs {
                    let flag = code
                        .get(slot)
                        .copied()
                        .ok_or_else(|| format!("the flag at {slot} is outside the code"))?;
                    if flag == FAT_NORMAL || flag == FAT_EXPAND {
                        let value = code.get(slot + 1).copied().ok_or_else(|| {
                            format!("the operand at {} is outside the code", slot + 1)
                        })?;
                        if let Some(word) = converted.get_mut(slot + 1) {
                            *word = vm_reg_addr(value);
                        }
                    }
                    slot += 2;
                }
            } else if count < 0 {
                return Err(format!("the argument count at {slot} is {count}"));
            } else {
                for _ in 0..count {
                    let value = code
                        .get(slot)
                        .copied()
                        .ok_or_else(|| format!("the operand at {slot} is outside the code"))?;
                    if let Some(word) = converted.get_mut(slot) {
                        *word = vm_reg_addr(value);
                    }
                    slot += 1;
                }
            }
        }
        if slot > code.len() {
            return Err(format!("the instruction at {ip} runs past the code"));
        }
        ip = slot;
    }
    Ok(converted)
}

/// Parses one container, refusing a file the loader would refuse.
fn parse(id: &str, bytes: &[u8]) -> Container {
    let mut reader = Reader { bytes, at: 0 };
    reader.expect(id, FILE_TAG);
    let file_size = reader.u32(id);
    reader.expect(id, DATA_TAG);
    // A section's size counts its own tag and size fields from the tag's
    // first byte (`tjsScriptBlock.cpp:925-947`; the reference's loader reads
    // the next section at `12 + size`, `tjsByteCodeLoader.cpp:51-53`).
    let data_size = usize::try_from(reader.u32(id)).unwrap_or(usize::MAX);
    reader.skip(id, data_size.saturating_sub(8));
    reader.expect(id, OBJS_TAG);
    let objects_size = usize::try_from(reader.u32(id)).unwrap_or(usize::MAX);
    let objects_end = reader
        .at
        .checked_add(objects_size.saturating_sub(8))
        .unwrap_or(reader.at);
    let toplevel = reader.i32(id);
    let count = reader.u32(id);
    let mut contexts = Vec::new();
    for _ in 0..count {
        reader.expect(id, CODE_TAG);
        let size = usize::try_from(reader.u32(id)).unwrap_or(usize::MAX);
        let end = reader.at.checked_add(size).unwrap_or(reader.at);
        contexts.push(read_context(id, &mut reader, end));
        reader.at = end;
    }
    reader.at = objects_end;
    let has_source_section = if reader.at + 4 <= bytes.len() {
        let tag = &bytes[reader.at..reader.at + 4];
        tag == SRC_TAG
    } else {
        false
    };
    Container {
        file_size,
        toplevel,
        contexts,
        has_source_section,
    }
}

/// Reads one context's chunk.
fn read_context(id: &str, reader: &mut Reader<'_>, end: usize) -> Context {
    let parent = reader.i32(id);
    let _name = reader.i32(id);
    let kind = reader.i32(id);
    let variable_count = reader.i32(id);
    let variable_reserve_count = reader.i32(id);
    let max_frame_count = reader.i32(id);
    let func_arg_count = reader.i32(id);
    let func_unnamed_arg_base = reader.i32(id);
    let func_collapse_base = reader.i32(id);
    let prop_setter = reader.i32(id);
    let prop_getter = reader.i32(id);
    let super_class_getter = reader.i32(id);
    let debug_positions = usize::try_from(reader.u32(id)).unwrap_or(usize::MAX);
    reader.skip(id, debug_positions.saturating_mul(8));
    let code_count = usize::try_from(reader.u32(id)).unwrap_or(usize::MAX);
    let mut code = Vec::with_capacity(code_count);
    for _ in 0..code_count {
        code.push(i32::from(reader.i16(id)));
    }
    if code_count % 2 == 1 {
        reader.skip(id, 2);
    }
    let data_count = usize::try_from(reader.u32(id)).unwrap_or(usize::MAX);
    let mut data = Vec::with_capacity(data_count);
    for _ in 0..data_count {
        data.push((reader.i16(id), reader.i16(id)));
    }
    let super_count = usize::try_from(reader.u32(id)).unwrap_or(usize::MAX);
    let mut super_class_getters = Vec::with_capacity(super_count);
    for _ in 0..super_count {
        super_class_getters.push(reader.i32(id));
    }
    let property_count = usize::try_from(reader.u32(id)).unwrap_or(usize::MAX);
    let mut properties = Vec::with_capacity(property_count);
    for _ in 0..property_count {
        properties.push((reader.i32(id), reader.i32(id)));
    }
    assert!(
        reader.at <= end,
        "{id}: the context runs past its chunk: {} > {end}",
        reader.at
    );
    Context {
        parent,
        kind,
        variable_count,
        variable_reserve_count,
        max_frame_count,
        func_arg_count,
        func_unnamed_arg_base,
        func_collapse_base,
        prop_setter,
        prop_getter,
        super_class_getter,
        debug_positions,
        code,
        data,
        super_class_getters,
        properties,
    }
}

/// A cursor over one container.
struct Reader<'a> {
    /// The bytes.
    bytes: &'a [u8],
    /// The position.
    at: usize,
}

impl Reader<'_> {
    /// The next four bytes as an unsigned number.
    fn u32(&mut self, id: &str) -> u32 {
        let bytes = self.take(id, 4);
        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    }

    /// The next four bytes as a signed number.
    fn i32(&mut self, id: &str) -> i32 {
        self.u32(id).cast_signed()
    }

    /// The next two bytes as a signed number.
    fn i16(&mut self, id: &str) -> i16 {
        let bytes = self.take(id, 2);
        i16::from_le_bytes([bytes[0], bytes[1]])
    }

    /// The next `count` bytes.
    fn take(&mut self, id: &str, count: usize) -> &[u8] {
        let end = match self.at.checked_add(count) {
            Some(end) if end <= self.bytes.len() => end,
            _ => panic!("{id}: the container ends at {}", self.at),
        };
        let taken = &self.bytes[self.at..end];
        self.at = end;
        taken
    }

    /// Skips `count` bytes.
    fn skip(&mut self, id: &str, count: usize) {
        let end = match self.at.checked_add(count) {
            Some(end) if end <= self.bytes.len() => end,
            _ => panic!("{id}: the container ends at {}", self.at),
        };
        self.at = end;
    }

    /// Refuses a section that does not carry `tag`.
    fn expect(&mut self, id: &str, tag: &[u8]) {
        let at = self.at;
        let found = self.take(id, tag.len());
        assert_eq!(
            found,
            tag,
            "{id}: the section at {at} does not carry {:?}",
            String::from_utf8_lossy(tag)
        );
    }
}

/// The fixture the check reads.
fn record() -> Vec<Row> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bytecode.txt");
    let text = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("the record {} is not readable: {error}", path.display()));
    let mut rows = Vec::new();
    for (number, line) in text.lines().enumerate() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let mut fields = line.split('\t');
        let mut next = |name: &str| -> String {
            match fields.next() {
                Some(field) => unescaped(field),
                None => panic!("line {} has no {name} column: {line:?}", number + 1),
            }
        };
        let row = Row {
            id: next("id"),
            isresult: next("isresult") == "1",
            outputdebug: next("outputdebug") == "1",
            isexpression: next("isexpression") == "1",
            name: next("name"),
            lineofs: next("lineofs")
                .parse()
                .unwrap_or_else(|_| panic!("line {}: the line offset is not a number", number + 1)),
            source: next("source"),
            bytes: hex(&next("hex"), number + 1),
        };
        assert!(
            fields.next().is_none(),
            "line {} has more columns than the record defines: {line:?}",
            number + 1
        );
        rows.push(row);
    }
    assert!(
        !rows.is_empty(),
        "the record {} holds no row",
        path.display()
    );
    rows
}

/// The bytes a record's hex row names.
fn hex(text: &str, line: usize) -> Vec<u8> {
    assert!(
        text.len().is_multiple_of(2),
        "line {line}: the hex has an odd length: {text:?}"
    );
    let mut bytes = Vec::with_capacity(text.len() / 2);
    let mut characters = text.chars();
    while let (Some(high), Some(low)) = (characters.next(), characters.next()) {
        let high = high.to_digit(16).unwrap_or_else(|| {
            panic!("line {line}: the hex holds {high:?}");
        });
        let low = low.to_digit(16).unwrap_or_else(|| {
            panic!("line {line}: the hex holds {low:?}");
        });
        bytes.push(u8::try_from(high * 16 + low).unwrap_or_else(|_| {
            panic!("line {line}: the hex holds a byte above 255");
        }));
    }
    bytes
}

/// The text as the record writes it.
fn unescaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        if character != '\\' {
            out.push(character);
            continue;
        }
        match characters.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('\\') => out.push('\\'),
            Some('x') => {
                let high = characters.next().and_then(|c| c.to_digit(16));
                let low = characters.next().and_then(|c| c.to_digit(16));
                match (high, low) {
                    (Some(high), Some(low)) => {
                        let code = high * 16 + low;
                        match char::from_u32(code) {
                            Some(character) => out.push(character),
                            None => panic!("the record holds a broken escape: {text:?}"),
                        }
                    }
                    _ => panic!("the record holds a broken escape: {text:?}"),
                }
            }
            Some(other) => panic!("the record holds a broken escape: \\{other} in {text:?}"),
            None => panic!("the record ends inside an escape: {text:?}"),
        }
    }
    out
}
