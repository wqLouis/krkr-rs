//! Compiles script files to the engine's bytecode container and loads each
//! container through the runtime reader.
//!
//! ```text
//! cargo run -q -p tjs --example bytecode_roundtrip -- <script.tjs>...
//! ```
//!
//! A file that already starts with the compiled-script tag is loaded directly.
//! Every other file is decoded as UTF-8 or UTF-16, compiled, and loaded.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use tjs::vm::runtime::exec::bytecode;
use tjs::{CompileOptions, Tjs2Engine};

fn main() -> ExitCode {
    let paths: Vec<OsString> = std::env::args_os().skip(1).collect();
    if paths.is_empty() {
        eprintln!("bytecode_roundtrip <script.tjs>...");
        return ExitCode::from(2);
    }
    let engine = match Tjs2Engine::new() {
        Ok(engine) => engine,
        Err(error) => {
            eprintln!("bytecode_roundtrip: the engine did not start: {error}");
            return ExitCode::FAILURE;
        }
    };
    let nonce = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos(),
        Err(error) => {
            eprintln!("bytecode_roundtrip: the clock is before the epoch: {error}");
            return ExitCode::FAILURE;
        }
    };
    let mut failed = false;
    for (index, path) in paths.iter().enumerate() {
        let path = PathBuf::from(path);
        let output = std::env::temp_dir().join(format!(
            "krkr-bytecode-roundtrip-{}-{nonce}-{index}.tjsb",
            std::process::id()
        ));
        match probe(&engine, &path, &output) {
            Ok(contexts) => println!("ok\t{}\t{contexts} contexts", path.display()),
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

fn probe(engine: &Tjs2Engine, path: &Path, output: &Path) -> Result<usize, String> {
    let bytes = fs::read(path).map_err(|error| format!("the script is not readable: {error}"))?;
    if bytecode::is_bytecode(&bytes) {
        return load(&bytes);
    }
    let source = decode(&bytes)?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "the script's file name is not UTF-8".to_string())?;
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
    loaded
}

fn load(bytes: &[u8]) -> Result<usize, String> {
    let block =
        bytecode::load(bytes).map_err(|error| format!("the bytecode does not load: {error}"))?;
    Ok(block.contexts().len())
}

fn fail_with_cleanup(output: &Path, message: String) -> Result<usize, String> {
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
