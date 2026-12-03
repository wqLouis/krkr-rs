//! Compiles script files to the engine's bytecode container and loads each
//! container through the runtime reader.
//!
//! ```text
//! cargo run -q -p tjs --example bytecode_roundtrip -- [--execute] [--prelude <script.tjs>] <script.tjs>...
//! cargo run -q -p tjs --example bytecode_roundtrip -- --write [<script.tjs>...]
//! ```
//!
//! A file that already starts with the compiled-script tag is loaded directly.
//! Every other file is decoded as UTF-8 or UTF-16, compiled, and loaded.
//! `--execute` runs each loaded block through the executor and reports the
//! global names it adds. `--prelude` runs one text script in that same global
//! object first. `--write` proves the Rust writer: it compares its bytes with
//! the recorded containers, loads what it wrote through the reader, and runs
//! negative controls. With no paths it walks the corpus.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use tjs::vm::codegen::context::ContextType;
use tjs::vm::codegen::ffi::{
    Image, TJS2_CG_CONTEXT_CLASS, TJS2_CG_CONTEXT_EXPR_FUNCTION, TJS2_CG_CONTEXT_FUNCTION,
    TJS2_CG_CONTEXT_PROPERTY, TJS2_CG_CONTEXT_PROPERTY_GETTER, TJS2_CG_CONTEXT_PROPERTY_SETTER,
    TJS2_CG_CONTEXT_SUPER_CLASS_GETTER, TJS2_CG_CONTEXT_TOP_LEVEL, TJS2_CG_VALUE_ARRAY,
    TJS2_CG_VALUE_CONTEXT, TJS2_CG_VALUE_DICTIONARY, TJS2_CG_VALUE_INTEGER, TJS2_CG_VALUE_NULL,
    TJS2_CG_VALUE_OBJECT, TJS2_CG_VALUE_OCTET, TJS2_CG_VALUE_REAL, TJS2_CG_VALUE_STRING,
    TJS2_CG_VALUE_VOID, WriteOptions, write_image,
};
use tjs::vm::runtime::bridge::global_members;
use tjs::vm::runtime::engine::{
    ScriptOptions, run_loaded_with_members_options, run_with_members_options,
};
use tjs::vm::runtime::exec::build::Block;
use tjs::vm::runtime::exec::bytecode;
use tjs::vm::runtime::variant::Variant;
use tjs::{CompileOptions, Tjs2Engine};

struct Options {
    execute: bool,
    prelude: Option<PathBuf>,
    write: bool,
    paths: Vec<PathBuf>,
}

struct Report {
    contexts: usize,
    execution: Option<String>,
}

fn main() -> ExitCode {
    let options = match read_options() {
        Ok(options) => options,
        Err(error) => {
            eprintln!("bytecode_roundtrip: {error}");
            eprintln!("bytecode_roundtrip [--execute] [--prelude <script.tjs>] <script.tjs>...");
            eprintln!("bytecode_roundtrip --write [<script.tjs>...]");
            return ExitCode::from(2);
        }
    };
    if options.write {
        return writer_proof(&options.paths);
    }
    let engine = match Tjs2Engine::new() {
        Ok(engine) => Rc::new(engine),
        Err(error) => {
            eprintln!("bytecode_roundtrip: the engine did not start: {error}");
            return ExitCode::FAILURE;
        }
    };
    let globals = global_members();
    if let Some(path) = options.prelude.as_deref()
        && let Err(error) = run_prelude(Rc::clone(&engine), Rc::clone(&globals), path)
    {
        eprintln!("FAIL\t{}\t{error}", path.display());
        return ExitCode::FAILURE;
    }
    let nonce = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos(),
        Err(error) => {
            eprintln!("bytecode_roundtrip: the clock is before the epoch: {error}");
            return ExitCode::FAILURE;
        }
    };
    let mut failed = false;
    for (index, path) in options.paths.iter().enumerate() {
        let output = std::env::temp_dir().join(format!(
            "krkr-bytecode-roundtrip-{}-{nonce}-{index}.tjsb",
            std::process::id()
        ));
        match probe(
            Rc::clone(&engine),
            Rc::clone(&globals),
            path,
            &output,
            options.execute,
        ) {
            Ok(report) => {
                print!("ok\t{}\t{} contexts", path.display(), report.contexts);
                if let Some(execution) = report.execution {
                    print!("\t{execution}");
                }
                println!();
            }
            Err(error) => {
                failed = true;
                eprintln!("FAIL\t{}\t{error}", path.display());
            }
        }
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn read_options() -> Result<Options, String> {
    let mut execute = false;
    let mut prelude = None;
    let mut write = false;
    let mut paths = Vec::new();
    let mut arguments = std::env::args_os().skip(1);
    while let Some(argument) = arguments.next() {
        if argument == "--execute" {
            execute = true;
        } else if argument == "--write" {
            write = true;
        } else if argument == "--prelude" {
            let path = arguments
                .next()
                .ok_or_else(|| "--prelude needs a script path".to_string())?;
            prelude = Some(PathBuf::from(path));
        } else if argument.to_string_lossy().starts_with('-') {
            return Err(format!("unknown option {}", argument.to_string_lossy()));
        } else {
            paths.push(PathBuf::from(argument));
        }
    }
    if !write && paths.is_empty() {
        return Err("at least one script path is required".to_string());
    }
    if write && (execute || prelude.is_some()) {
        return Err("--write does not take --execute or --prelude".to_string());
    }
    if prelude.is_some() && !execute {
        return Err("--prelude requires --execute".to_string());
    }
    Ok(Options {
        execute,
        prelude,
        write,
        paths,
    })
}

fn run_prelude(
    engine: Rc<Tjs2Engine>,
    globals: tjs::vm::runtime::bridge::SharedGlobals,
    path: &Path,
) -> Result<(), String> {
    let bytes = fs::read(path).map_err(|error| format!("the prelude is not readable: {error}"))?;
    let source = decode(&bytes)?;
    run_with_members_options(
        engine,
        &source,
        "bytecode_roundtrip_prelude",
        globals,
        script_options(),
    )
    .map_err(|error| format!("the prelude does not run: {}", error.diagnostic()))
    .map(|_| ())
}

fn probe(
    engine: Rc<Tjs2Engine>,
    globals: tjs::vm::runtime::bridge::SharedGlobals,
    path: &Path,
    output: &Path,
    execute: bool,
) -> Result<Report, String> {
    let bytes = fs::read(path).map_err(|error| format!("the script is not readable: {error}"))?;
    let block = if bytecode::is_bytecode(&bytes) {
        load(&bytes)?
    } else {
        let source = decode(&bytes)?;
        let name = file_name(path)?;
        let output_name = output
            .to_str()
            .ok_or_else(|| "the temporary output path is not UTF-8".to_string())?;
        let compiled = engine.compile_script(
            &source,
            output_name,
            CompileOptions {
                isresult: false,
                outputdebug: false,
                isexpression: false,
                name,
                lineofs: 0,
            },
        );
        let container = match compiled {
            Ok(()) => match fs::read(output) {
                Ok(bytes) => bytes,
                Err(error) => {
                    return fail_with_cleanup(
                        output,
                        format!("the compiled container is not readable: {error}"),
                    );
                }
            },
            Err(error) => {
                return fail_with_cleanup(output, format!("the script does not compile: {error}"));
            }
        };
        let loaded = load(&container);
        if let Err(error) = remove_output(output) {
            return Err(format!(
                "the temporary container cannot be removed: {error}"
            ));
        }
        loaded?
    };
    let contexts = block.contexts().len();
    let execution = if execute {
        Some(execute_block(engine, globals, block, file_name(path)?)?)
    } else {
        None
    };
    Ok(Report {
        contexts,
        execution,
    })
}

fn file_name(path: &Path) -> Result<&str, String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "the script's file name is not UTF-8".to_string())
}

fn load(bytes: &[u8]) -> Result<Block, String> {
    bytecode::load(bytes).map_err(|error| format!("the bytecode does not load: {error:?}"))
}

fn execute_block(
    engine: Rc<Tjs2Engine>,
    globals: tjs::vm::runtime::bridge::SharedGlobals,
    block: Block,
    name: &str,
) -> Result<String, String> {
    let before = member_names(&engine)?;
    let answer =
        run_loaded_with_members_options(Rc::clone(&engine), block, globals, name, script_options())
            .map_err(|error| format!("the bytecode does not run: {}", error.diagnostic()))?;
    let after = member_names(&engine)?;
    let added: Vec<String> = after
        .into_iter()
        .filter(|member| !before.contains(member))
        .collect();
    let global = engine
        .global_object()
        .map_err(|error| format!("the global object is not reachable: {error}"))?;
    let mut described = Vec::with_capacity(added.len());
    for member in added {
        let value = engine
            .member(global.raw_id(), &member)
            .map_err(|error| format!("the global member {member} is not readable: {error}"))?;
        described.push(format!("{member}:{value:?}"));
    }
    Ok(format!("answer={answer:?}; added={described:?}"))
}

fn script_options() -> ScriptOptions {
    ScriptOptions {
        result_needed: true,
        ..ScriptOptions::default()
    }
}

fn member_names(engine: &Tjs2Engine) -> Result<Vec<String>, String> {
    let global = engine
        .global_object()
        .map_err(|error| format!("the global object is not reachable: {error}"))?;
    let mut names = engine
        .enum_members(global.raw_id())
        .map_err(|error| format!("the global members are not readable: {error}"))?;
    names.sort();
    Ok(names)
}

fn fail_with_cleanup(output: &Path, message: String) -> Result<Report, String> {
    match remove_output(output) {
        Ok(()) => Err(message),
        Err(error) => Err(format!(
            "{message}; the temporary container cannot be removed: {error}"
        )),
    }
}

fn remove_output(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

fn decode(bytes: &[u8]) -> Result<String, String> {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8(rest.to_vec())
            .map_err(|error| format!("the script is not UTF-8: {error}"));
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return utf16(rest, true);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return utf16(rest, false);
    }
    if !bytes.contains(&0) {
        return String::from_utf8(bytes.to_vec())
            .map_err(|error| format!("the script is neither UTF-8 nor UTF-16: {error}"));
    }
    let little = utf16(bytes, true);
    let big = utf16(bytes, false);
    match (little, big) {
        (Ok(little), Ok(big)) => {
            if ascii_score(&little) >= ascii_score(&big) {
                Ok(little)
            } else {
                Ok(big)
            }
        }
        (Ok(text), Err(_)) => Ok(text),
        (Err(_), Ok(text)) => Ok(text),
        (Err(little), Err(big)) => Err(format!(
            "the script is neither UTF-16LE ({little}) nor UTF-16BE ({big})"
        )),
    }
}

fn utf16(bytes: &[u8], little_endian: bool) -> Result<String, String> {
    if !bytes.len().is_multiple_of(2) {
        return Err("the script has an odd UTF-16 byte count".to_string());
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            if little_endian {
                u16::from_le_bytes(*pair)
            } else {
                u16::from_be_bytes(*pair)
            }
        })
        .collect();
    String::from_utf16(&units).map_err(|error| format!("the script is not UTF-16: {error}"))
}

fn ascii_score(text: &str) -> usize {
    text.chars()
        .filter(|character| character.is_ascii())
        .count()
}

/// One row of the recorded original-side containers.
struct Fixture {
    id: String,
    outputdebug: bool,
    source: String,
    bytes: Vec<u8>,
}

/// Proves the Rust writer against the recorded containers, the reader, and
/// three perturbations of one container.
fn writer_proof(paths: &[PathBuf]) -> ExitCode {
    let fixture_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bytecode.txt");
    let rows = match fixture_rows(&fixture_path) {
        Ok(rows) => rows,
        Err(error) => {
            eprintln!("FAIL\tfixture\t{error}");
            return ExitCode::FAILURE;
        }
    };
    let mut failed = false;
    let mut exact = 0usize;
    for row in &rows {
        match written_fixture(row) {
            Ok(bytes) if bytes == row.bytes => {
                exact += 1;
                println!("ok\tfixture\t{}\t{} bytes", row.id, bytes.len());
            }
            Ok(bytes) => {
                failed = true;
                eprintln!(
                    "FAIL\tfixture\t{}: wrote {} bytes, the record holds {}",
                    row.id,
                    bytes.len(),
                    row.bytes.len()
                );
                let common = bytes
                    .iter()
                    .zip(&row.bytes)
                    .take_while(|(left, right)| left == right)
                    .count();
                eprintln!("FAIL\tfixture\t{}: first difference at {common}", row.id);
            }
            Err(error) => {
                failed = true;
                eprintln!("FAIL\tfixture\t{}: {error}", row.id);
            }
        }
    }
    let mut rejected = 0usize;
    let original = &rows[0].bytes;
    for (name, changed) in [
        ("version-tag", tag_perturbation(original)),
        ("file-size", size_perturbation(original)),
        ("instruction-count", count_perturbation(original)),
    ] {
        match changed {
            Ok(bytes) if bytecode::load(&bytes).is_err() => {
                rejected += 1;
                println!("ok\tnegative\t{name}\trefused");
            }
            Ok(_) => {
                failed = true;
                eprintln!("FAIL\tnegative\t{name}\tthe reader accepted it");
            }
            Err(error) => {
                failed = true;
                eprintln!("FAIL\tnegative\t{name}\t{error}");
            }
        }
    }

    let scripts = if paths.is_empty() {
        match corpus_scripts() {
            Ok(scripts) => scripts,
            Err(error) => {
                eprintln!("FAIL\tcorpus\t{error}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        paths.to_vec()
    };
    let mut round_trips = 0usize;
    let mut compiled = 0usize;
    for path in &scripts {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) => {
                failed = true;
                eprintln!("FAIL\t{}\tnot readable: {error}", path.display());
                continue;
            }
        };
        let source = match decode(&bytes) {
            Ok(source) => source,
            Err(error) => {
                failed = true;
                eprintln!("FAIL\t{}\t{error}", path.display());
                continue;
            }
        };
        let image = match tjs::vm::compile(&source, "global") {
            Ok(image) => image,
            Err(error) => {
                println!("skip\t{}\tdoes not compile: {error}", path.display());
                continue;
            }
        };
        compiled += 1;
        match write_image(&image, WriteOptions::new(&source)) {
            Ok(bytes) => match bytecode::load(&bytes) {
                Ok(block) => match compare(&image, &block) {
                    Ok(contexts) => {
                        round_trips += 1;
                        println!("ok\t{}\t{contexts} contexts", path.display());
                    }
                    Err(error) => {
                        failed = true;
                        eprintln!("FAIL\t{}\tcomparison: {error}", path.display());
                    }
                },
                Err(error) => {
                    failed = true;
                    eprintln!("FAIL\t{}\tthe reader refused: {error:?}", path.display());
                }
            },
            Err(error) => {
                failed = true;
                eprintln!("FAIL\t{}\tthe writer refused: {error}", path.display());
            }
        }
    }
    println!(
        "proof\texact={exact}/{}\tnegative={rejected}/3\tcompiled={compiled}\tround_trips={round_trips}/{}",
        rows.len(),
        scripts.len()
    );
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// The source and bytes of one recorded row.
fn fixture_rows(path: &Path) -> Result<Vec<Fixture>, String> {
    let text = fs::read_to_string(path)
        .map_err(|error| format!("{} is not readable: {error}", path.display()))?;
    let mut rows = Vec::new();
    for (line_number, line) in text.lines().enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split('\t');
        let mut next = |name: &str| -> Result<String, String> {
            fields
                .next()
                .map(str::to_owned)
                .ok_or_else(|| format!("line {} has no {name}", line_number + 1))
        };
        let id = next("id")?;
        let _isresult = next("isresult")?;
        let outputdebug = next("outputdebug")? == "1";
        let _isexpression = next("isexpression")?;
        let _name = next("name")?;
        let _lineofs = next("lineofs")?;
        let source = next("source")?;
        let bytes = hex_bytes(&next("hex")?, line_number + 1)?;
        if fields.next().is_some() {
            return Err(format!("line {} has extra fields", line_number + 1));
        }
        rows.push(Fixture {
            id,
            outputdebug,
            source,
            bytes,
        });
    }
    if rows.is_empty() {
        return Err("the fixture holds no row".to_string());
    }
    Ok(rows)
}

/// The bytes a fixture's hexadecimal field spells.
fn hex_bytes(text: &str, line: usize) -> Result<Vec<u8>, String> {
    if !text.len().is_multiple_of(2) {
        return Err(format!("line {line} holds an odd number of hex digits"));
    }
    let mut bytes = Vec::with_capacity(text.len() / 2);
    for pair in text.as_bytes().as_chunks::<2>().0 {
        let pair = std::str::from_utf8(pair)
            .map_err(|error| format!("line {line} holds non-UTF-8 hex: {error}"))?;
        bytes.push(
            u8::from_str_radix(pair, 16)
                .map_err(|error| format!("line {line} holds {pair:?}: {error}"))?,
        );
    }
    Ok(bytes)
}

/// Writes one fixture with the options its record names.
fn written_fixture(row: &Fixture) -> Result<Vec<u8>, String> {
    let image = tjs::vm::compile(&row.source, "global")
        .map_err(|error| format!("the front end refused the script: {error}"))?;
    let options = if row.outputdebug {
        WriteOptions::with_debug(&row.source)
    } else {
        WriteOptions::new(&row.source)
    };
    write_image(&image, options).map_err(|error| format!("the writer refused: {error}"))
}

/// Changes one byte of the file tag.
fn tag_perturbation(original: &[u8]) -> Result<Vec<u8>, String> {
    let mut bytes = original.to_vec();
    *bytes.first_mut().ok_or("the fixture is empty")? = b'X';
    Ok(bytes)
}

/// Changes the file's declared size.
fn size_perturbation(original: &[u8]) -> Result<Vec<u8>, String> {
    let mut bytes = original.to_vec();
    let at = bytes
        .get_mut(8..12)
        .ok_or("the fixture has no size field")?;
    at[0] ^= 1;
    Ok(bytes)
}

/// Changes the first context's instruction count.
fn count_perturbation(original: &[u8]) -> Result<Vec<u8>, String> {
    let mut bytes = original.to_vec();
    let data_size = u32::from_le_bytes(
        bytes
            .get(16..20)
            .ok_or("the fixture has no pool size")?
            .try_into()
            .map_err(|_| "the pool size is not four bytes".to_string())?,
    ) as usize;
    let objects = data_size.checked_add(12).ok_or("the pool size overflows")?;
    if bytes.get(objects..objects + 4) != Some(b"OBJS".as_slice()) {
        return Err("the fixture's object section is not where the size says".to_string());
    }
    let at = objects
        .checked_add(76)
        .ok_or("the context offset overflows")?;
    let field = bytes
        .get_mut(at..at + 4)
        .ok_or("the fixture has no code-count field")?;
    field.copy_from_slice(&0u32.to_le_bytes());
    Ok(bytes)
}

/// Every corpus script, in a stable order.
fn corpus_scripts() -> Result<Vec<PathBuf>, String> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/corpus");
    let mut paths = Vec::new();
    collect_scripts(&root, &mut paths)?;
    paths.sort();
    Ok(paths)
}

/// Walks one directory for scripts, refusing an unreadable one.
fn collect_scripts(directory: &Path, paths: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = fs::read_dir(directory)
        .map_err(|error| format!("{} is not readable: {error}", directory.display()))?;
    for entry in entries {
        let entry = entry
            .map_err(|error| format!("{} has an unreadable entry: {error}", directory.display()))?;
        let path = entry.path();
        if path.is_dir() {
            collect_scripts(&path, paths)?;
        } else if path.extension().is_some_and(|extension| extension == "tjs") {
            paths.push(path);
        }
    }
    Ok(())
}

/// Compares every field the reader keeps with the image the writer took.
fn compare(image: &Image, block: &Block) -> Result<usize, String> {
    let count = block.contexts().len();
    if count != image.contexts.len() {
        return Err(format!(
            "the reader built {count} contexts, the image has {}",
            image.contexts.len()
        ));
    }
    for (index, context) in image.contexts.iter().enumerate() {
        let record = block
            .context(index)
            .ok_or_else(|| format!("the reader has no context {index}"))?;
        // SAFETY: `context` is borrowed from `image`, which owns the code area
        // its pointer names and keeps it unchanged for this borrow.
        let code = unsafe { slice(context.code, context.code_size, "code")? };
        if code != record.object().code().code.as_slice() {
            return Err(format!("context {index}: the code streams differ"));
        }
        let expected_kind = context_type(context.kind)?;
        if record.object().kind() != expected_kind {
            return Err(format!("context {index}: the context kinds differ"));
        }
        let name = if context.name.is_null() {
            String::new()
        } else {
            // SAFETY: `context.name` names an area `image` owns and keeps
            // unchanged for this borrow; `slice` rejects a negative count.
            String::from_utf16_lossy(unsafe { slice(context.name, context.name_length, "name")? })
        };
        let actual_name = String::from_utf16_lossy(record.object().name().as_utf16());
        if name != actual_name {
            return Err(format!("context {index}: {name:?} became {actual_name:?}"));
        }
        let code_object = record.object().code();
        for (field, left, right) in [
            (
                "variable_count",
                context.variable_count,
                code_object.max_variable_count,
            ),
            (
                "variable_reserve_count",
                context.variable_reserve_count,
                code_object.variable_reserve_count,
            ),
            (
                "func_arg_count",
                context.func_arg_count,
                code_object.func_decl_arg_count,
            ),
            (
                "func_unnamed_arg_base",
                context.func_unnamed_arg_base,
                code_object.func_decl_unnamed_arg_array_base,
            ),
            (
                "func_collapse_base",
                context.func_collapse_base,
                code_object.func_decl_collapse_base,
            ),
        ] {
            if left != right {
                return Err(format!(
                    "context {index}: {field} is {left} in the image and {right} in the block"
                ));
            }
        }
        if code_object.max_frame_count < context.max_frame_count {
            return Err(format!(
                "context {index}: the frame shrank from {} to {}",
                context.max_frame_count, code_object.max_frame_count
            ));
        }
        let relations = record.relations();
        for (field, left, right) in [
            ("parent", context.parent, relation_index(relations.parent)),
            (
                "prop_setter",
                context.prop_setter,
                relation_index(relations.setter),
            ),
            (
                "prop_getter",
                context.prop_getter,
                relation_index(relations.getter),
            ),
        ] {
            if left != right {
                return Err(format!(
                    "context {index}: {field} is {left} in the image and {right} in the block"
                ));
            }
        }
        // SAFETY: the constants area belongs to `image`, which stays borrowed
        // and unmodified through this call.
        let constants = unsafe { slice(context.constants, context.constant_count, "constants")? };
        if constants.len() != code_object.data.len() {
            return Err(format!(
                "context {index}: {} constants became {}",
                constants.len(),
                code_object.data.len()
            ));
        }
        for (slot, (value, actual)) in constants.iter().zip(&code_object.data).enumerate() {
            let expected = value_description(value, block)?;
            let found = variant_description(actual, block)?;
            if expected != found {
                return Err(format!(
                    "context {index} constant {slot}: {expected} became {found}"
                ));
            }
        }
    }
    Ok(count)
}

/// The context type an image number names.
fn context_type(kind: i32) -> Result<ContextType, String> {
    match kind {
        TJS2_CG_CONTEXT_TOP_LEVEL => Ok(ContextType::TopLevel),
        TJS2_CG_CONTEXT_FUNCTION => Ok(ContextType::Function),
        TJS2_CG_CONTEXT_EXPR_FUNCTION => Ok(ContextType::ExprFunction),
        TJS2_CG_CONTEXT_PROPERTY => Ok(ContextType::Property),
        TJS2_CG_CONTEXT_PROPERTY_SETTER => Ok(ContextType::PropertySetter),
        TJS2_CG_CONTEXT_PROPERTY_GETTER => Ok(ContextType::PropertyGetter),
        TJS2_CG_CONTEXT_CLASS => Ok(ContextType::Class),
        TJS2_CG_CONTEXT_SUPER_CLASS_GETTER => Ok(ContextType::SuperClassGetter),
        _ => Err(format!("the image names unknown context kind {kind}")),
    }
}

/// A relation as the signed number the image holds.
fn relation_index(index: Option<usize>) -> i32 {
    match index {
        Some(index) => match i32::try_from(index) {
            Ok(value) => value,
            Err(_) => panic!("a context relation is not a signed index"),
        },
        None => -1,
    }
}

/// A comparable spelling of an image value, resolved through the block for a
/// context constant.
fn value_description(
    value: &tjs::vm::codegen::ffi::tjs2_codegen_value,
    block: &Block,
) -> Result<String, String> {
    match value.kind {
        TJS2_CG_VALUE_VOID => Ok("void".to_string()),
        TJS2_CG_VALUE_INTEGER => Ok(format!("integer:{}", value.integer)),
        TJS2_CG_VALUE_REAL => {
            let bits = if value.real.to_bits() == 1u64 << 63 {
                0
            } else {
                value.real.to_bits()
            };
            Ok(format!("real:{bits:016x}"))
        }
        TJS2_CG_VALUE_STRING => {
            // SAFETY: `value` is borrowed from the image's constant area, so
            // its string units are owned by that image and outlive this read.
            let units = unsafe { slice(value.string, value.string_length, "string")? };
            let end = match units.iter().position(|unit| *unit == 0) {
                Some(end) => end,
                None => units.len(),
            };
            Ok(format!(
                "string:{}",
                String::from_utf16_lossy(&units[..end])
            ))
        }
        TJS2_CG_VALUE_OCTET => {
            // SAFETY: `value` is borrowed from the image's constant area, so
            // its octet bytes are owned by that image and outlive this read.
            let bytes = unsafe { slice(value.octet, value.octet_length, "octet")? };
            Ok(format!("octet:{}", hex_of(bytes)))
        }
        TJS2_CG_VALUE_NULL | TJS2_CG_VALUE_OBJECT => Ok("null".to_string()),
        TJS2_CG_VALUE_ARRAY | TJS2_CG_VALUE_DICTIONARY => Ok("null".to_string()),
        TJS2_CG_VALUE_CONTEXT => {
            let index = usize::try_from(value.object)
                .map_err(|_| "a context constant is not an index".to_string())?;
            block
                .context(index)
                .ok_or_else(|| format!("a context constant names {index}"))?;
            Ok(format!("context:{index}"))
        }
        kind => Err(format!("unknown constant kind {kind}")),
    }
}

/// A comparable spelling of a value the reader built.
fn variant_description(value: &Variant, block: &Block) -> Result<String, String> {
    match value {
        Variant::Void => Ok("void".to_string()),
        Variant::Integer(number) => Ok(format!("integer:{number}")),
        Variant::Real(number) => Ok(format!("real:{:016x}", number.to_bits())),
        Variant::String(text) => Ok(format!(
            "string:{}",
            String::from_utf16_lossy(text.as_utf16())
        )),
        Variant::Octet(bytes) => Ok(format!("octet:{}", hex_of(bytes.as_slice()))),
        Variant::Object(closure) => match closure.object() {
            None => Ok("null".to_string()),
            Some(object) => {
                for (index, record) in block.contexts().iter().enumerate() {
                    let held: std::rc::Rc<dyn tjs::vm::runtime::object::Dispatch> =
                        record.object().clone();
                    if std::rc::Rc::ptr_eq(&held, object) {
                        return Ok(format!("context:{index}"));
                    }
                }
                Ok("object".to_string())
            }
        },
    }
}

/// A slice of an area the image owns.
///
/// # Safety
///
/// `pointer` must name `count` initialized elements of an area an `Image`
/// owns, or be null when `count` is zero; the image must stay alive and its
/// areas unchanged for the returned slice's lifetime `'a`.
unsafe fn slice<'a, T>(pointer: *const T, count: i32, what: &str) -> Result<&'a [T], String> {
    if count < 0 {
        return Err(format!("{what} has a negative count"));
    }
    if count == 0 {
        return Ok(&[]);
    }
    if pointer.is_null() {
        return Err(format!("{what} is null"));
    }
    let length = usize::try_from(count).map_err(|_| format!("{what} is too long"))?;
    // SAFETY: the image owns every area its pointers name and keeps it alive
    // while the image is borrowed here.
    Ok(unsafe { std::slice::from_raw_parts(pointer, length) })
}

/// The bytes as hexadecimal.
fn hex_of(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}
