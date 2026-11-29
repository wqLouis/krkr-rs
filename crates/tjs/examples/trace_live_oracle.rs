//! Records the stack trace of a call that is still running.
//!
//! `Scripts.getTraceString` asks the engine for the frames that are on the
//! stack at the moment of the call. The only trace the tree's tests hold today
//! is the one a failed call carries, so this recorder takes the trace from a
//! call that is still running: at the top level, one, two and three calls
//! deep, from inside a native method a script called, from inside a `try`
//! block, from a class's method and from an anonymous function, and with the
//! depth limit the caller passes.
//!
//! A native method is registered so the trace can be read from script: the
//! method answers the string the engine gives for the limit it is passed. The
//! frame of the native call itself is not part of the record, because the
//! trace is the script frames.
//!
//! The trace is written to `tests/fixtures/trace_live.txt` atomically: the
//! whole table is written beside the fixture and renamed over it, so a failed
//! run leaves the old record in place.
//!
//! The trace exists only in a build that enables the engine's debugging
//! support: the stack tracer is created only then, and a release build answers
//! an empty trace. This recorder must therefore be run as a development
//! build.
//!
//! ```sh
//! cargo run -p tjs --example trace_live_oracle
//! ```

use std::ffi::{CStr, c_void};
use std::fs;
use std::path::PathBuf;
use std::ptr;

use tjs::{
    Engine, NativeClassBuilder, NativeMethodDef, Tjs2Engine, TjsValue, VAL_INTEGER, VAL_STRING,
    Value,
};

/// The fixture's first line, so that regenerating the record keeps the file
/// self-describing.
const HEADER: &str = "# the engine's answers, recorded by `crates/tjs/examples/trace_live_oracle.rs`; regenerate with the command in the example's docs";

/// The script that builds the calls the probes make.
///
/// The functions are named because a script cannot declare one inside an
/// anonymous body; the class's method and the anonymous function are the two
/// other kinds of context a call can run in.
const SETUP: &str = r#"function traceFrame(limit) {
    return Probe.trace(limit);
}
function traceThird(limit) {
    return traceFrame(limit);
}
function traceSecond(limit) {
    return traceThird(limit);
}
function traceFirst(limit) {
    return traceSecond(limit);
}
function traceInTry(limit) {
    try {
        return Probe.trace(limit);
    } catch (e) {
        return "raised";
    }
}
class TraceHolder {
    function method(limit) {
        return Probe.trace(limit);
    }
}
var traceHolder = new TraceHolder();
var traceAnonymous = function (limit) {
    return Probe.trace(limit);
};
"#;

/// One probe: the id, the expression, and what the probe runs.
struct Probe {
    /// The id the record names the probe by.
    id: &'static str,
    /// The expression the recorder evaluates.
    expression: &'static str,
}

/// The probes, in the order they run.
const PROBES: &[Probe] = &[
    Probe {
        id: "top",
        expression: "Probe.trace(0)",
    },
    Probe {
        id: "top_limit_1",
        expression: "Probe.trace(1)",
    },
    Probe {
        id: "top_limit_beyond",
        expression: "Probe.trace(8)",
    },
    Probe {
        id: "top_limit_negative",
        expression: "Probe.trace(-1)",
    },
    Probe {
        id: "one_call",
        expression: "traceFrame(0)",
    },
    Probe {
        id: "one_call_limit_1",
        expression: "traceFrame(1)",
    },
    Probe {
        id: "two_calls",
        expression: "traceSecond(0)",
    },
    Probe {
        id: "two_calls_limit_2",
        expression: "traceSecond(2)",
    },
    Probe {
        id: "three_calls",
        expression: "traceFirst(0)",
    },
    Probe {
        id: "three_calls_limit_2",
        expression: "traceFirst(2)",
    },
    Probe {
        id: "in_try",
        expression: "traceInTry(0)",
    },
    Probe {
        id: "class_method",
        expression: "traceHolder.method(0)",
    },
    Probe {
        id: "anonymous_function",
        expression: "traceAnonymous(0)",
    },
    Probe {
        id: "after_the_calls",
        expression: "(\"\" + Probe.trace(0))",
    },
];

fn main() {
    let engine = match Tjs2Engine::new() {
        Ok(engine) => engine,
        Err(error) => fail(format_args!("the engine did not start: {error}")),
    };
    // Only the method the probes call: everything else the class would carry
    // belongs to no probe.
    let class = NativeClassBuilder {
        name: "Probe",
        methods: vec![NativeMethodDef {
            name: "trace",
            f: native_trace,
        }],
        properties: vec![],
    };
    if let Err(error) = engine.register_native_class(&class) {
        fail(format_args!("the engine refused the probe class: {error}"));
    }
    if let Err(error) = engine.exec_script_discard_cpp(SETUP, "trace_live") {
        fail(format_args!("the engine rejected the setup: {error}"));
    }
    // A build without the debugging support has no tracer, and every probe
    // would record an empty answer: say so instead of recording nothing.
    match engine.eval("Probe.trace(0)", "trace_live_probe") {
        Ok(TjsValue::String(trace)) if trace.is_empty() => fail(format_args!(
            "the engine answered an empty trace: this build has no stack tracer (a release build has none)"
        )),
        Ok(TjsValue::String(_)) => {}
        Ok(other) => fail(format_args!("the trace is not a string: {other:?}")),
        Err(error) => fail(format_args!("the trace raised: {error}")),
    }
    let mut table = String::new();
    table.push_str(HEADER);
    table.push('\n');
    for probe in PROBES {
        let answer = match engine.eval(probe.expression, "trace_live_probe") {
            Ok(TjsValue::String(trace)) => trace,
            Ok(other) => fail(format_args!(
                "probe {}: the answer is not a string: {other:?}",
                probe.id
            )),
            Err(error) => fail(format_args!("probe {}: raised: {error}", probe.id)),
        };
        table.push_str(&format!(
            "{}\t{}\t{}\n",
            probe.id,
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
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/trace_live.txt")
}

thread_local! {
    /// The buffer the answer string lives in until the engine has copied it.
    ///
    /// A native callback answers a pointer, and the engine copies the text
    /// before the callback returns, so one buffer per thread is long enough.
    static TRACE_OUT: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// `Probe.trace(limit)`: the trace of the call that is running.
extern "C" fn native_trace(
    engine: *mut c_void,
    argc: std::ffi::c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut std::ffi::c_char,
) -> std::ffi::c_int {
    let limit = if argc >= 1 && !argv.is_null() {
        // SAFETY: the engine passes `argc` readable argument values for the
        // duration of the call.
        let first = unsafe { &*argv };
        if first.ty == VAL_INTEGER {
            match i32::try_from(first.integer) {
                Ok(limit) => limit,
                Err(error) => {
                    report(out_error, &format!("the depth limit does not fit: {error}"));
                    return 1;
                }
            }
        } else {
            0
        }
    } else {
        0
    };
    // SAFETY: `engine` is the live engine the callback was called on, and the
    // answer is a string this process frees below.
    let pointer = unsafe { tjs::tjs2_get_stack_trace_string(engine.cast::<Engine>(), limit) };
    if pointer.is_null() {
        return 1;
    }
    // SAFETY: the engine answers a NUL-terminated string it owns until the
    // free below.
    let text = unsafe { CStr::from_ptr(pointer) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: the pointer came from the engine's allocator.
    unsafe { tjs::tjs2_free_string(pointer) };
    TRACE_OUT.with(|buffer| {
        let mut buffer = buffer.borrow_mut();
        buffer.clear();
        buffer.extend_from_slice(text.as_bytes());
        buffer.push(0);
        // SAFETY: the caller's result slot is valid for the call, and the
        // buffer outlives the callback because the engine copies the text
        // before it returns.
        unsafe {
            (*out).ty = VAL_STRING;
            (*out).integer = 0;
            (*out).real = 0.0;
            (*out).string = buffer.as_ptr().cast();
            (*out).array = ptr::null();
            (*out).array_count = 0;
            (*out).retained = 0;
        }
    });
    0
}

/// Hands the engine the message of a failing probe: a NUL-terminated string
/// the engine frees.
fn report(out_error: *mut *mut std::ffi::c_char, message: &str) {
    if out_error.is_null() {
        return;
    }
    // SAFETY: the allocator is the engine's own, and the copy is
    // NUL-terminated.
    unsafe {
        let buffer = tjs::tjs2_malloc(message.len() + 1).cast::<std::ffi::c_char>();
        if buffer.is_null() {
            return;
        }
        std::ptr::copy_nonoverlapping(
            message.as_ptr().cast::<std::ffi::c_char>(),
            buffer,
            message.len(),
        );
        *buffer.add(message.len()) = 0;
        *out_error = buffer;
    }
}

/// The text escaped so that one probe stays on one line.
///
/// A tab, a newline and a backslash are written as their two-character
/// escapes, and a code unit below `0x20` is written as `\xNN`.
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
    eprintln!("trace_live_oracle: {message}");
    std::process::exit(1)
}
