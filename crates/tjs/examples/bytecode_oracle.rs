//! Records the bytecode the engine writes for one script.
//!
//! `Scripts.compileStorage` hands a script to the engine's writer, which
//! produces the `TJS2100` container a game ships in place of its source. This
//! recorder compiles one script at a time and keeps the container as hex, so
//! the writer's output is a committed record: the container is the
//! specification a reader has to accept, and the words it holds are the
//! specification a writer has to produce.
//!
//! The scripts are the ones a mistranslation would show in: the compound
//! assignment, the four increment and decrement forms, a compound assignment
//! on a member, a loop, and a class with two methods. One row is the same
//! compound assignment with the debug information the writer can embed, so the
//! two shapes of the container are both held.
//!
//! Each row records the options the writer was given and the script text; the
//! bytes are lowercase hex, one character pair per byte, with no separators.
//!
//! The record is written to `tests/fixtures/bytecode.txt` atomically: the
//! whole table is written beside the fixture and renamed over it, so a failed
//! run leaves the old record in place.
//!
//! ```sh
//! cargo run -p tjs --example bytecode_oracle
//! ```

use std::fs;
use std::path::PathBuf;

use tjs::{CompileOptions, Tjs2Engine};

/// The fixture's first line, so that regenerating the record keeps the file
/// self-describing.
const HEADER: &str = "# the engine's bytecode, recorded by `crates/tjs/examples/bytecode_oracle.rs`; regenerate with the command in the example's docs";

/// The name every compiled block carries, so the record does not hold a
/// generated label.
const BLOCK_NAME: &str = "bytecode_probe";

/// One probe: the script and the writer's options.
struct Probe {
    /// The id the record names the probe by.
    id: &'static str,
    /// The script the writer compiles.
    source: &'static str,
    /// Whether the compiled block keeps a result register.
    isresult: bool,
    /// Whether the writer embeds the debug information.
    outputdebug: bool,
    /// Whether the script is an expression.
    isexpression: bool,
}

/// The probes, in the order they run.
const PROBES: &[Probe] = &[
    Probe {
        id: "x_add_eq",
        source: "var x = 0; x += 1;",
        isresult: false,
        outputdebug: false,
        isexpression: false,
    },
    Probe {
        id: "x_post_inc",
        source: "var x = 0; x++;",
        isresult: false,
        outputdebug: false,
        isexpression: false,
    },
    Probe {
        id: "x_pre_inc",
        source: "var x = 0; ++x;",
        isresult: false,
        outputdebug: false,
        isexpression: false,
    },
    Probe {
        id: "x_post_dec",
        source: "var x = 0; x--;",
        isresult: false,
        outputdebug: false,
        isexpression: false,
    },
    Probe {
        id: "x_pre_dec",
        source: "var x = 0; --x;",
        isresult: false,
        outputdebug: false,
        isexpression: false,
    },
    Probe {
        id: "local_add_eq",
        source: "function localAdd() { var x = 0; x += 1; }",
        isresult: false,
        outputdebug: false,
        isexpression: false,
    },
    Probe {
        id: "local_post_inc",
        source: "function localPost() { var x = 0; x++; }",
        isresult: false,
        outputdebug: false,
        isexpression: false,
    },
    Probe {
        id: "member_add_eq",
        source: "var a = %[]; a.b = 0; a.b += 1;",
        isresult: false,
        outputdebug: false,
        isexpression: false,
    },
    Probe {
        id: "loop",
        source: "var s = 0; for (var i = 0; i < 3; i++) { s += i; }",
        isresult: false,
        outputdebug: false,
        isexpression: false,
    },
    Probe {
        id: "class_methods",
        source: "class C { function m() { return 1; } function n() { return 2; } } var c = new C();",
        isresult: false,
        outputdebug: false,
        isexpression: false,
    },
    Probe {
        id: "x_add_eq_debug",
        source: "var x = 0; x += 1;",
        isresult: false,
        outputdebug: true,
        isexpression: false,
    },
];

fn main() {
    let engine = match Tjs2Engine::new() {
        Ok(engine) => engine,
        Err(error) => fail(format_args!("the engine did not start: {error}")),
    };
    let directory = match fs::create_dir_all(temp_directory()) {
        Ok(()) => temp_directory(),
        Err(error) => fail(format_args!(
            "the temporary directory {} is not creatable: {error}",
            temp_directory().display()
        )),
    };
    let mut table = String::new();
    table.push_str(HEADER);
    table.push('\n');
    for probe in PROBES {
        let path = directory.join(format!("{}.tjsb", probe.id));
        let options = CompileOptions {
            isresult: probe.isresult,
            outputdebug: probe.outputdebug,
            isexpression: probe.isexpression,
            name: BLOCK_NAME,
            lineofs: 0,
        };
        let path_text = match path.to_str() {
            Some(text) => text,
            None => fail(format_args!(
                "the temporary path {} is not text",
                path.display()
            )),
        };
        if let Err(error) = engine.compile_script(probe.source, path_text, options) {
            fail(format_args!(
                "probe {}: the writer refused the script: {error}",
                probe.id
            ));
        }
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => fail(format_args!(
                "probe {}: the container {} is not readable: {error}",
                probe.id,
                path.display()
            )),
        };
        if let Err(error) = fs::remove_file(&path) {
            fail(format_args!(
                "probe {}: the container {} is not removable: {error}",
                probe.id,
                path.display()
            ));
        }
        if bytes.is_empty() {
            fail(format_args!(
                "probe {}: the writer wrote no bytes",
                probe.id
            ));
        }
        table.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\t0\t{}\t{}\n",
            probe.id,
            i32::from(probe.isresult),
            i32::from(probe.outputdebug),
            i32::from(probe.isexpression),
            BLOCK_NAME,
            escaped(probe.source),
            hex(&bytes)
        ));
    }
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

/// The directory the writer's containers are staged in.
fn temp_directory() -> PathBuf {
    std::env::temp_dir().join("krkr-bytecode-oracle")
}

/// The fixture the record is written to and the check reads.
fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bytecode.txt")
}

/// The bytes as lowercase hex, one character pair per byte.
fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push_str(&format!("{byte:02x}"));
    }
    text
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
    eprintln!("bytecode_oracle: {message}");
    std::process::exit(1)
}
