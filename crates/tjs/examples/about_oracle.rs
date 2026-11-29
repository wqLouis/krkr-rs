//! Records the exact text of the engine's own version and build stamp, and
//! what a script-visible dump of a live script block looks like.
//!
//! `System.versionInformation` prints the engine version, the TJS2 version and
//! the build date and time; the first two are constants and the last two are
//! the bytes of the translation unit the engine was compiled in. The only
//! check the tree has is that the member exists, so this recorder keeps the
//! values themselves.
//!
//! The dump is the engine's own listing of the script blocks that are still
//! alive: a header naming the version and one entry per block, each with the
//! block's disassembly. The entry carries an object address, which is not the
//! same from one run to the next; the record writes such an address as
//! `0x<address>` and keeps every other character, so the format is recorded
//! and the address is not.
//!
//! The record is written to `tests/fixtures/about.txt` atomically: the whole
//! table is written beside the fixture and renamed over it, so a failed run
//! leaves the old record in place.
//!
//! ```sh
//! cargo run -p tjs --example about_oracle
//! ```

use std::cell::RefCell;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::fs;
use std::path::PathBuf;
use std::ptr;

use tjs::{RetainedValue, Tjs2Engine};

/// The fixture's first line, so that regenerating the record keeps the file
/// self-describing.
const HEADER: &str = "# the engine's answers, recorded by `crates/tjs/examples/about_oracle.rs`; regenerate with the command in the example's docs";

/// The script whose block the dump lists. It returns an object, so the block
/// stays alive while the record is taken and its disassembly is part of the
/// answer.
const DUMPED_SCRIPT: &str = r#"class DumpProbe {
    function method(value) {
        return value + 1;
    }
}
return new DumpProbe();
"#;

fn main() {
    let engine = match Tjs2Engine::new() {
        Ok(engine) => engine,
        Err(error) => fail(format_args!("the engine did not start: {error}")),
    };
    let mut table = String::new();
    table.push_str(HEADER);
    table.push('\n');
    table.push_str(&format!("version\t{}\n", engine.tjs_version_string()));
    let (date, time) = engine.compile_date_time();
    table.push_str(&format!("compile_date\t{}\n", escaped(&date)));
    table.push_str(&format!("compile_time\t{}\n", escaped(&time)));
    // The dump goes through the engine's console output.
    let retained = match engine.exec_script_retained_cpp_with_context(
        DUMPED_SCRIPT,
        "bytecode_probe",
        tjs::Tjs2ValueId::null(),
        0,
    ) {
        Ok(RetainedValue::Object(retained)) => retained,
        Ok(RetainedValue::Value(other)) => fail(format_args!(
            "the dumped script answered a scalar, so its block is not kept: {other:?}"
        )),
        Err(error) => fail(format_args!("the dumped script did not run: {error}")),
    };
    // SAFETY: the callback only appends to a buffer on this thread, and it
    // outlives the dump call.
    unsafe {
        engine.set_log_cb(Some(capture_log), ptr::null_mut());
    }
    if let Err(error) = engine.dump() {
        fail(format_args!("the engine refused the dump: {error}"));
    }
    let lines = LOG.with(|log| log.borrow().clone());
    if lines.is_empty() {
        fail(format_args!(
            "the engine dumped no line: the block did not stay alive"
        ));
    }
    for (index, line) in lines.iter().enumerate() {
        table.push_str(&format!("dump.{index}\t{}\n", escaped(&redact(line))));
    }
    drop(retained);
    let path = fixture_path();
    let temporary = path.with_extension("txt.tmp");
    if let Err(error) = fs::write(&temporary, table) {
        fail(format_args!(
            "the temporary record {} is not writable: {error}",
            temporary.display()
        ));
    }
    if let Err(error) = fs::rename(&temporary, &path) {
        fail(format_args!(
            "the record could not be renamed to {}: {error}",
            path.display()
        ));
    }
    println!("wrote {}", path.display());
}

/// The fixture the record is written to and the check reads.
fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/about.txt")
}

thread_local! {
    /// The lines the dump printed.
    static LOG: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// The console output callback: one line per message.
extern "C" fn capture_log(_level: c_int, message: *const c_char, _user: *mut c_void) {
    if message.is_null() {
        return;
    }
    // SAFETY: the engine passes a NUL-terminated string live for the call.
    let line = unsafe { CStr::from_ptr(message) }
        .to_string_lossy()
        .into_owned();
    LOG.with(|log| log.borrow_mut().push(line));
}

/// Replaces every `0x` address in the text with the word `0x<address>`.
///
/// The address is an object's, which differs between runs; everything else in
/// the dump is the format the record keeps.
fn redact(text: &str) -> String {
    let mut redacted = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'0' && index + 1 < bytes.len() && bytes[index + 1] == b'x' {
            let start = index;
            index += 2;
            while index < bytes.len() && bytes[index].is_ascii_hexdigit() {
                index += 1;
            }
            if index > start + 2 {
                redacted.push_str("0x<address>");
            } else {
                redacted.push_str("0x");
            }
        } else {
            let character = text[index..]
                .chars()
                .next()
                .expect("an index inside the text starts a character");
            redacted.push(character);
            index += character.len_utf8();
        }
    }
    redacted
}

/// The text escaped so that one probe stays on one line.
fn escaped(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\t' => escaped.push_str("\\t"),
            '\n' => escaped.push_str("\\n"),
            '\\' => escaped.push_str("\\\\"),
            character if character < ' ' => {
                escaped.push_str(&format!("\\x{:02x}", u32::from(character)));
            }
            character => escaped.push(character),
        }
    }
    escaped
}

/// Reports the failure and exits without writing a record.
fn fail(message: std::fmt::Arguments<'_>) -> ! {
    eprintln!("about_oracle: {message}");
    std::process::exit(1)
}
