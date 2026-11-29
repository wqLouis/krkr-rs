//! Records the two bridge entries a native method uses to talk back to its
//! caller: whether the caller wants the answer, and the caller's argument
//! slots.
//!
//! `result_needed` tells a native method whether the VM will keep its result.
//! A member call that stands alone as a statement has no result slot; one
//! whose value the script uses has. A native records what it saw, and this
//! recorder reads the flag after each call, so the answer is the flag itself
//! rather than a value the script would have to keep.
//!
//! `set_arg` writes the caller's argument slot. A script that passes a
//! variable hands the native the slot that holds it; a script that passes a
//! member's value hands it a temporary. The recorder asks a native to stamp
//! every argument it was given with that argument's index as text, and then
//! reads the variable the script passed: the answer says whether the write
//! reached it.
//!
//! The record is written to `tests/fixtures/frame_bridge.txt` atomically: the
//! whole table is written beside the fixture and renamed over it, so a failed
//! run leaves the old record in place.
//!
//! ```sh
//! cargo run -p tjs --example frame_bridge_oracle
//! ```

use std::cell::Cell;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::fs;
use std::path::PathBuf;
use std::ptr;

use tjs::{NativeClassBuilder, NativeMethodDef, Tjs2Engine, TjsValue, VAL_INTEGER, Value};

/// The fixture's first line, so that regenerating the record keeps the file
/// self-describing.
const HEADER: &str = "# the engine's answers, recorded by `crates/tjs/examples/frame_bridge_oracle.rs`; regenerate with the command in the example's docs";

/// The script that builds the calls the probes run.
const SETUP: &str = r#"function stampVariable() {
    var v = 7;
    Bridge.stamp(v);
    return "" + v;
}
function stampParameter() {
    function inner(x) {
        Bridge.stamp(x);
        return "" + x;
    }
    return inner(1);
}
function stampThree() {
    var a = 1, b = 2, c = 3;
    Bridge.stamp(a, b, c);
    return "" + a + b + c;
}
function stampMember() {
    var o = %[];
    o.v = 5;
    Bridge.stamp(o.v);
    return "" + o.v;
}
function stampNone() {
    Bridge.stamp();
    return "no-write";
}
function outOfRange() {
    try {
        Bridge.outOfRange();
        return "no-raise";
    } catch (e) {
        return e.message;
    }
}
function neededAsMemberWrite() {
    var o = %[];
    o.v = Bridge.needed();
    return "done";
}
"#;

/// One probe: the id, the script that runs, and where the observation comes
/// from.
struct Probe {
    /// The id the record names the probe by.
    id: &'static str,
    /// The script the recorder runs.
    script: &'static str,
    /// Whether the script is an expression or a statement script.
    expression: bool,
    /// What the probe reads after the script.
    reads: Reading,
}

/// What a probe reads once its script has run.
#[derive(Clone, Copy)]
enum Reading {
    /// The flag the native observed last.
    Needed,
    /// The text a global holds after the script.
    Global(&'static str),
}

/// The probes, in the order they run.
const PROBES: &[Probe] = &[
    // the caller keeps the answer
    Probe {
        id: "needed_expression",
        script: "Bridge.needed()",
        expression: true,
        reads: Reading::Needed,
    },
    Probe {
        id: "needed_assignment",
        script: "var kept = Bridge.needed();",
        expression: false,
        reads: Reading::Needed,
    },
    Probe {
        id: "needed_argument",
        script: "function take(value) { return value; } var kept = take(Bridge.needed());",
        expression: false,
        reads: Reading::Needed,
    },
    Probe {
        id: "needed_condition",
        script: "if (Bridge.needed() == 1) { var kept = 1; }",
        expression: false,
        reads: Reading::Needed,
    },
    Probe {
        id: "needed_member_write",
        script: "neededAsMemberWrite();",
        expression: false,
        reads: Reading::Needed,
    },
    Probe {
        id: "needed_array_element",
        script: "var kept = [Bridge.needed()];",
        expression: false,
        reads: Reading::Needed,
    },
    // the caller discards the answer
    Probe {
        id: "needed_statement",
        script: "Bridge.needed();",
        expression: false,
        reads: Reading::Needed,
    },
    Probe {
        id: "needed_in_function_statement",
        script: "function callIt() { Bridge.needed(); } callIt();",
        expression: false,
        reads: Reading::Needed,
    },
    Probe {
        id: "needed_void",
        script: "void Bridge.needed();",
        expression: false,
        reads: Reading::Needed,
    },
    // the write reaches the slot the script passed
    Probe {
        id: "stamp_variable",
        script: "var result = stampVariable();",
        expression: false,
        reads: Reading::Global("result"),
    },
    Probe {
        id: "stamp_parameter",
        script: "var result = stampParameter();",
        expression: false,
        reads: Reading::Global("result"),
    },
    Probe {
        id: "stamp_three_variables",
        script: "var result = stampThree();",
        expression: false,
        reads: Reading::Global("result"),
    },
    Probe {
        id: "stamp_member_value",
        script: "var result = stampMember();",
        expression: false,
        reads: Reading::Global("result"),
    },
    Probe {
        id: "stamp_no_arguments",
        script: "var result = stampNone();",
        expression: false,
        reads: Reading::Global("result"),
    },
    // the range rule
    Probe {
        id: "stamp_out_of_range",
        script: "var result = outOfRange();",
        expression: false,
        reads: Reading::Global("result"),
    },
];

fn main() {
    let engine = match Tjs2Engine::new() {
        Ok(engine) => engine,
        Err(error) => fail(format_args!("the engine did not start: {error}")),
    };
    HANDLE.with(|handle| handle.set(&engine as *const Tjs2Engine));
    let class = NativeClassBuilder {
        name: "Bridge",
        methods: vec![
            NativeMethodDef {
                name: "needed",
                f: native_needed,
            },
            NativeMethodDef {
                name: "stamp",
                f: native_stamp,
            },
            NativeMethodDef {
                name: "outOfRange",
                f: native_out_of_range,
            },
        ],
        properties: vec![],
    };
    if let Err(error) = engine.register_native_class(&class) {
        fail(format_args!("the engine refused the probe class: {error}"));
    }
    if let Err(error) = engine.exec_script_discard_cpp(SETUP, "frame_bridge") {
        fail(format_args!("the engine rejected the setup: {error}"));
    }
    let mut table = String::new();
    table.push_str(HEADER);
    table.push('\n');
    // The flag outside a native call: the engine's own initial value.
    table.push_str(&format!(
        "outside_call\t-\tfalse\tok\t{}\n",
        i64::from(engine.result_needed())
    ));
    // The setter's own range rule, with no call for the slot to belong to.
    let no_frame = match engine.set_arg(0, &TjsValue::Integer(1)) {
        Ok(()) => String::from("no-error"),
        Err(error) => error,
    };
    table.push_str(&format!(
        "set_arg_without_call\t-\tfalse\tok\t{}\n",
        escaped(&no_frame)
    ));
    for probe in PROBES {
        if let Err(message) = compiles(probe.script, probe.expression) {
            table.push_str(&format!(
                "{}\t{}\t{}\t!compile\t{}\n",
                probe.id,
                escaped(probe.script),
                probe.expression,
                escaped(&message)
            ));
            continue;
        }
        OBSERVED.with(|observed| observed.set(-1));
        store(&engine, "kept", &TjsValue::Void);
        store(&engine, "result", &TjsValue::Void);
        let outcome = if probe.expression {
            engine.eval(probe.script, "frame_bridge_probe")
        } else {
            engine.exec_script_cpp(probe.script, "frame_bridge_probe")
        };
        if let Err(error) = outcome {
            table.push_str(&format!(
                "{}\t{}\t{}\t!raise\t{}\n",
                probe.id,
                escaped(probe.script),
                probe.expression,
                escaped(&error.to_string())
            ));
            continue;
        }
        let answer = match probe.reads {
            Reading::Needed => OBSERVED.with(Cell::get).to_string(),
            Reading::Global(name) => match engine.eval(name, "frame_bridge_read") {
                Ok(TjsValue::String(text)) => text,
                Ok(TjsValue::Integer(value)) => value.to_string(),
                Ok(other) => fail(format_args!(
                    "probe {}: {name} is not a scalar: {other:?}",
                    probe.id
                )),
                Err(error) => fail(format_args!(
                    "probe {}: reading {name} failed: {error}",
                    probe.id
                )),
            },
        };
        table.push_str(&format!(
            "{}\t{}\t{}\tok\t{}\n",
            probe.id,
            escaped(probe.script),
            probe.expression,
            escaped(&answer)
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

/// The fixture the record is written to and the check reads.
fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/frame_bridge.txt")
}

thread_local! {
    /// The flag the native method observed last.
    static OBSERVED: Cell<i64> = const { Cell::new(-1) };
    /// The recorder's own handle, where a native callback can reach it.
    ///
    /// A callback receives the raw engine pointer; the crate's handle methods
    /// take a [`Tjs2Engine`], and there is no way to build one from the raw
    /// pointer. The recorder therefore keeps the handle it made, on the thread
    /// that owns the engine, and the callback borrows it.
    static HANDLE: Cell<*const Tjs2Engine> = const { Cell::new(ptr::null()) };
}

/// Runs `read` on the recorder's handle, which must be the engine the callback
/// was called on.
fn with_handle<R>(engine: *mut c_void, read: impl FnOnce(&Tjs2Engine) -> R) -> Result<R, String> {
    let handle = HANDLE.with(Cell::get);
    if handle.is_null() {
        return Err(String::from("the recorder has no engine handle"));
    }
    // SAFETY: the handle names the recorder's own engine, which outlives every
    // callback the engine makes on this thread, and its methods only read.
    let handle = unsafe { &*handle };
    let _ = engine;
    Ok(read(handle))
}

/// Writes `value` into the global `name`, so a probe starts from a known one.
fn store(engine: &Tjs2Engine, name: &str, value: &TjsValue) {
    let global = match engine.global_object() {
        Ok(global) => global,
        Err(error) => fail(format_args!("the global object is not reachable: {error}")),
    };
    if let Err(error) = engine.set_member(global.raw_id(), name, value) {
        fail(format_args!("the global {name} is not writable: {error}"));
    }
}

/// `Bridge.needed()`: the flag the caller's call site set.
extern "C" fn native_needed(
    engine: *mut c_void,
    _argc: c_int,
    _argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    match with_handle(engine, Tjs2Engine::result_needed) {
        Ok(needed) => {
            let flag = i64::from(needed);
            OBSERVED.with(|observed| observed.set(flag));
            // SAFETY: the result slot is valid for the call.
            unsafe {
                (*out).ty = VAL_INTEGER;
                (*out).integer = flag;
                (*out).real = 0.0;
                (*out).string = ptr::null();
                (*out).array = ptr::null();
                (*out).array_count = 0;
                (*out).retained = 0;
            }
            0
        }
        Err(error) => {
            report(out_error, &error);
            1
        }
    }
}

/// `Bridge.stamp(...)`: writes each argument's index back into its slot.
extern "C" fn native_stamp(
    engine: *mut c_void,
    argc: c_int,
    _argv: *const Value,
    _out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let count = match usize::try_from(argc) {
        Ok(count) => count,
        Err(error) => {
            report(
                out_error,
                &format!("the argument count is negative: {error}"),
            );
            return 1;
        }
    };
    let result = with_handle(engine, |handle| {
        for index in 0..count {
            handle.set_arg(index, &TjsValue::String(index.to_string()))?;
        }
        Ok(())
    });
    match result {
        Ok(Ok(())) => 0,
        Ok(Err(error)) | Err(error) => {
            report(out_error, &error);
            1
        }
    }
}

/// `Bridge.outOfRange()`: asks for one argument past the ones it received.
extern "C" fn native_out_of_range(
    engine: *mut c_void,
    argc: c_int,
    _argv: *const Value,
    _out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let past = match usize::try_from(argc) {
        Ok(count) => count,
        Err(error) => {
            report(
                out_error,
                &format!("the argument count is negative: {error}"),
            );
            return 1;
        }
    };
    let result = with_handle(engine, |handle| handle.set_arg(past, &TjsValue::Integer(1)));
    match result {
        Ok(Ok(())) => 0,
        Ok(Err(error)) | Err(error) => {
            report(out_error, &error);
            1
        }
    }
}

/// Hands the engine the message of a failing probe: a NUL-terminated string
/// the engine frees.
fn report(out_error: *mut *mut c_char, message: &str) {
    if out_error.is_null() {
        return;
    }
    let length = message.len() + 1;
    // SAFETY: the allocator is the engine's own, and the copy is
    // NUL-terminated.
    unsafe {
        let buffer = tjs::tjs2_malloc(length).cast::<c_char>();
        if buffer.is_null() {
            return;
        }
        ptr::copy_nonoverlapping(message.as_ptr().cast::<c_char>(), buffer, message.len());
        *buffer.add(message.len()) = 0;
        *out_error = buffer;
    }
}

/// Whether the front end compiles the probe, and why it does not.
fn compiles(script: &str, expression: bool) -> Result<(), String> {
    let units: Vec<u16> = script.encode_utf16().collect();
    let length = u32::try_from(units.len()).map_err(|_| String::from("script too long"))?;
    // SAFETY: the units are readable for `length` code units, the null values
    // pointer means "no conditional-compilation values", and the handle is
    // freed before this returns.
    unsafe {
        let handle = tjs::vm::tjs2_script_compile(
            units.as_ptr(),
            length,
            i32::from(expression),
            1,
            ptr::null(),
        );
        if handle.is_null() {
            return Err(String::from("the front end answered no handle"));
        }
        let status = tjs::vm::tjs2_script_status(handle);
        if status == tjs::vm::TJS2_SCRIPT_OK {
            tjs::vm::tjs2_script_free(handle);
            return Ok(());
        }
        let message = tjs::vm::tjs2_script_error_message(handle);
        let message = if message.is_null() {
            String::from("the front end gave no message")
        } else {
            // SAFETY: the handle owns a NUL-terminated message, live until the
            // handle is freed below.
            CStr::from_ptr(message).to_string_lossy().into_owned()
        };
        tjs::vm::tjs2_script_free(handle);
        Err(message)
    }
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
    eprintln!("frame_bridge_oracle: {message}");
    std::process::exit(1)
}
