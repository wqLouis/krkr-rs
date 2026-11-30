//! Compiles script files to the engine's bytecode container and loads each
//! container through the runtime reader.
//!
//! ```text
//! cargo run -q -p tjs --example bytecode_roundtrip -- [--execute] [--prelude <script.tjs>] <script.tjs>...
//! ```
//!
//! A file that already starts with the compiled-script tag is loaded directly.
//! Every other file is decoded as UTF-8 or UTF-16, compiled, and loaded.
//! `--execute` runs each loaded block through the executor and reports the
//! global names it adds. `--prelude` runs one text script in that same global
//! object first.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use tjs::vm::runtime::bridge::global_members;
use tjs::vm::runtime::engine::{
    ScriptOptions, run_loaded_with_members_options, run_with_members_options,
};
use tjs::vm::runtime::exec::build::Block;
use tjs::vm::runtime::exec::bytecode;
use tjs::{CompileOptions, Tjs2Engine};

struct Options {
    execute: bool,
    prelude: Option<PathBuf>,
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
            return ExitCode::from(2);
        }
    };
    let engine = match Tjs2Engine::new() {
        Ok(engine) => Rc::new(engine),
        Err(error) => {
            eprintln!("bytecode_roundtrip: the engine did not start: {error}");
            return ExitCode::FAILURE;
        }
    };
    let globals = global_members();
    if let Some(path) = options.prelude.as_deref() {
        if let Err(error) = run_prelude(Rc::clone(&engine), Rc::clone(&globals), path) {
            eprintln!("FAIL\t{}\t{error}", path.display());
            return ExitCode::FAILURE;
        }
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
    let mut paths = Vec::new();
    let mut arguments = std::env::args_os().skip(1);
    while let Some(argument) = arguments.next() {
        if argument == OsString::from("--execute") {
            execute = true;
        } else if argument == OsString::from("--prelude") {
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
    if paths.is_empty() {
        return Err("at least one script path is required".to_string());
    }
    if prelude.is_some() && !execute {
        return Err("--prelude requires --execute".to_string());
    }
    Ok(Options {
        execute,
        prelude,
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
