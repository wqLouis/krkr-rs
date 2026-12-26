//! Integration tests for the `Scripts` native class.
//!
//! Raw `exec` / `eval`, `setCallMissing`, `getClassNames`, `getTraceString`,
//! `dump` and the `textEncoding` property are exercised against a bound VM.
//! The storage-backed members (`execStorage` / `evalStorage` /
//! `compileStorage`) are verified to require an attached L2 storage; their
//! end-to-end resolution is covered by the L2 `engine` tests.
//! `evalStorage` is also exercised against a mounted L2 storage: it
//! evaluates an expression-shaped storage and runs a script-shaped one.

mod common;

use common::vm_lock;
use compat::CompatHost;
use tjs::{Tjs2Engine, TjsValue};

thread_local! {
    static CAPTURED_LOGS: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// A `log` sink that records every record on the calling thread.
struct CaptureLogger;

impl log::Log for CaptureLogger {
    fn enabled(&self, _metadata: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        CAPTURED_LOGS.with(|logs| {
            logs.borrow_mut()
                .push(format!("{} {}", record.level(), record.args()));
        });
    }

    fn flush(&self) {}
}

/// Install the capturing sink once per test binary, clear this thread's
/// buffer, run `f`, and return its result plus the thread's log lines.
fn capture_logs<R>(f: impl FnOnce() -> R) -> (R, Vec<String>) {
    static ONCE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    ONCE.get_or_init(|| {
        let _ = log::set_boxed_logger(Box::new(CaptureLogger));
        log::set_max_level(log::LevelFilter::Debug);
    });
    CAPTURED_LOGS.with(|logs| logs.borrow_mut().clear());
    let result = f();
    let logs = CAPTURED_LOGS.with(|logs| logs.borrow().clone());
    (result, logs)
}

/// A bound VM + host.
///
/// The engine is boxed and the host is declared **before** it so that (a) the
/// binding's stored engine address stays valid when `Env` is moved (the `Box`
/// keeps the `Tjs2Engine` on the heap) and (b) the host's `Drop` removes the
/// process-wide binding before the VM is destroyed.
struct Env {
    _host: CompatHost,
    engine: Box<Tjs2Engine>,
}

impl Env {
    fn new() -> Env {
        let engine = Box::new(Tjs2Engine::new().expect("create engine"));
        let mut host = CompatHost::new();
        host.install(&engine).expect("install compat surface");
        common::link_all_builtins(&engine);
        Env {
            _host: host,
            engine,
        }
    }

    fn eval(&self, expression: &str) -> Result<TjsValue, String> {
        self.engine
            .eval(expression, "test")
            .map_err(|error| error.to_string())
    }

    fn eval_ok(&self, expression: &str) -> TjsValue {
        self.eval(expression)
            .unwrap_or_else(|error| panic!("eval {expression:?} failed: {error}"))
    }

    fn error(&self, expression: &str) -> String {
        self.eval(expression)
            .expect_err(&format!("{expression:?} should have raised"))
    }
}

#[test]
fn raw_exec_and_eval_run_in_the_vm() {
    let _lock = vm_lock();
    let env = Env::new();

    // Reference: `Scripts.exec`/`Scripts.eval` compile and run the given text
    // (`reference/cpp/core/base/ScriptMgnIntf.cpp:1385-1438`).
    assert_eq!(env.eval_ok("Scripts.eval('6 * 7')"), TjsValue::Integer(42));
    assert_eq!(
        env.eval_ok("Scripts.eval(\"'a' + 'b'\")"),
        TjsValue::String("ab".into())
    );
    assert_eq!(
        env.eval_ok("Scripts.exec('var raw = 40; raw += 2;')"),
        TjsValue::Void
    );
    assert_eq!(env.eval_ok("raw"), TjsValue::Integer(42));
    // An explicit top-level `return` is the exec result.
    assert_eq!(
        env.eval_ok("Scripts.exec('return 6 * 7;')"),
        TjsValue::Integer(42)
    );
}

#[test]
fn eval_honours_the_callers_result_need() {
    let _lock = vm_lock();
    let env = Env::new();

    // A native method called as a bare statement receives a null `result`
    // (`reference/cpp/core/tjs2/tjsInterCodeExec.cpp:2124-2130` passes
    // `code[1] ? ... : nullptr`), so `Scripts.eval` compiles with
    // `MustReturnResult = false`
    // (`reference/cpp/core/tjs2/tjsScriptCache.cpp:163`). The `swap` operator
    // may then be used even though it produces no value
    // (`reference/cpp/core/tjs2/tjsInterCodeGen.cpp:1211-1216` raises only
    // when the result is required). The Conductor's tag dispatch reaches
    // `Scripts.eval` exactly this way, from `MainWindow.tjs`'s `eval` tag
    // handler.
    env.engine
        .exec_script(
            "var swap_left = 1; var swap_right = 2; \
             Scripts.eval('swap_left <-> swap_right');",
            "test",
        )
        .expect("a discarded Scripts.eval of a swap must not raise");
    assert_eq!(env.eval_ok("swap_left"), TjsValue::Integer(2));
    assert_eq!(env.eval_ok("swap_right"), TjsValue::Integer(1));

    // When the caller does need the value, the reference raises for a
    // resultless `swap`, and so does the port.
    let error = env.error("Scripts.eval('swap_left <-> swap_right')");
    assert!(
        error.contains("Cannot get the value of this expression"),
        "unexpected error: {error}"
    );
}

#[test]
fn eval_returns_a_callable_object() {
    let _lock = vm_lock();
    let env = Env::new();
    // The Action.tjs pattern: evaluate an action string and call the result
    // (`reference/cpp/core/base/ScriptMgnIntf.cpp:1412-1438`).
    env.engine
        .exec_script("var action = 'function(a, b) { return a * b; }';", "test")
        .unwrap();
    env.eval_ok("Scripts.exec(\"var func = Scripts.eval(action); var result = func(6, 7);\")");
    assert_eq!(env.eval_ok("result"), TjsValue::Integer(42));
}

#[test]
fn set_call_missing_installs_a_handler() {
    let _lock = vm_lock();
    let env = Env::new();
    env.engine
        .exec_script(
            "var probe = '';\
             var o = %[missing: function(getorset, name, value) { probe = name; return true; }];",
            "test",
        )
        .unwrap();

    // Before enabling it, the handler does not run.
    let _ = env.eval("o.absentMember");
    assert_eq!(env.eval_ok("probe"), TjsValue::String(String::new()));

    // Reference: `Scripts.setCallMissing` sets the object's
    // `TJS_CII_SET_MISSING` info to the `missing` member
    // (`reference/krkr2/cpp/core/base/ScriptMgnIntf.cpp:1474-1496`;
    // `reference/krkr2/cpp/core/tjs2/tjsObject.cpp:2001-2006`).
    assert_eq!(env.eval_ok("Scripts.setCallMissing(o)"), TjsValue::Void);

    // After enabling it, an absent member read routes through `missing`.
    assert_eq!(env.eval_ok("o.absentMember"), TjsValue::Void);
    assert_eq!(
        env.eval_ok("probe"),
        TjsValue::String("absentMember".into())
    );

    // A non-object argument is rejected rather than silently ignored.
    let message = env.error("Scripts.setCallMissing(42)");
    assert!(
        message.contains("not an object"),
        "unexpected message: {message}"
    );
}

#[test]
fn a_missing_handler_exception_keeps_its_value() {
    let _lock = vm_lock();
    let env = Env::new();
    // Reference: `tTJSCustomObject::CallGetMissing` and `CallSetMissing` call
    // the `missing` member without catching its throw, so a script handler's
    // thrown value reaches the caller's `catch` unchanged
    // (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:413-451`,
    // `:453-490`; the read and write lookups that invoke it are
    // `:1295-1302` and `:1366-1375`).
    env.engine
        .exec_script(
            "var markerObject = new Dictionary();\n\
             markerObject.missing = function(set, name, prop) {\n\
                 throw %[ kind: 'MissingMarker', name: name ];\n\
             };\n\
             Scripts.setCallMissing(markerObject);\n\
             var getClass = '', setClass = '', getMessage = '', setMessage = '';\n\
             try { var ignored = markerObject.absent; } catch (e) { getClass = e.kind; getMessage = e.name; }\n\
             try { markerObject.other = 1; } catch (e) { setClass = e.kind; setMessage = e.name; }",
            "test",
        )
        .unwrap();
    assert_eq!(
        env.eval_ok("getClass"),
        TjsValue::String("MissingMarker".into())
    );
    assert_eq!(env.eval_ok("getMessage"), TjsValue::String("absent".into()));
    assert_eq!(
        env.eval_ok("setClass"),
        TjsValue::String("MissingMarker".into())
    );
    assert_eq!(env.eval_ok("setMessage"), TjsValue::String("other".into()));
}

#[test]
fn set_call_missing_installs_a_handler_on_an_array() {
    let _lock = vm_lock();
    let env = Env::new();
    env.engine
        .exec_script(
            "var probe = '';\
             var a = [];\
             a.missing = function(getorset, name, value) { probe = name; return true; };",
            "test",
        )
        .unwrap();

    // Reference: an array derives from the custom object, so
    // `Scripts.setCallMissing` records `TJS_CII_SET_MISSING` on it
    // (`reference/krkr2/cpp/core/base/ScriptMgnIntf.cpp:1474-1496`;
    // `reference/krkr2/cpp/core/tjs2/tjsArray.h:141-142`;
    // `reference/krkr2/cpp/core/tjs2/tjsObject.cpp:2001-2006`).
    assert_eq!(env.eval_ok("Scripts.setCallMissing(a)"), TjsValue::Void);

    assert_eq!(env.eval_ok("a.absentMember"), TjsValue::Void);
    assert_eq!(
        env.eval_ok("probe"),
        TjsValue::String("absentMember".into())
    );
}

#[test]
fn get_class_names_returns_the_object_class_chain() {
    let _lock = vm_lock();
    let env = Env::new();
    // Reference: `Scripts.getClassNames` walks `TJS_CII_GET` class info into
    // an array, most-derived class first
    // (`reference/cpp/core/base/ScriptMgnIntf.cpp:1497-1535`).
    assert_eq!(
        env.eval_ok(
            "(function(){ var p = new Array(); var n = Scripts.getClassNames(p); return n[0]; })()"
        ),
        TjsValue::String("Array".into())
    );
    let message = env.error("Scripts.getClassNames(42)");
    assert!(
        message.contains("not an object"),
        "unexpected message: {message}"
    );
}

#[test]
fn get_trace_string_and_dump_run() {
    let _lock = vm_lock();
    let env = Env::new();
    // Reference: `Scripts.getTraceString` answers `TJSGetStackTraceString`,
    // which is the empty string when no stack tracer is installed
    // (`reference/krkr2/cpp/core/base/ScriptMgnIntf.cpp:1448-1461`;
    // `reference/krkr2/cpp/core/tjs2/tjsDebug.cpp:685-690`).
    assert_eq!(
        env.eval_ok("Scripts.getTraceString()"),
        TjsValue::String(String::new())
    );
    // Reference: `Scripts.dump` (`reference/krkr2/cpp/core/base/ScriptMgnIntf.cpp:1440-1446`).
    assert_eq!(env.eval_ok("Scripts.dump()"), TjsValue::Void);
}

#[test]
fn text_encoding_property_round_trips_through_dispatch_state() {
    let _lock = vm_lock();
    let env = Env::new();

    // Reference: `Scripts.textEncoding` reads/writes
    // `TVPGetDefaultReadEncoding`/`TVPSetDefaultReadEncoding`
    // (`reference/cpp/core/base/ScriptMgnIntf.cpp:1537-1549`).
    // Default reports UTF-8, like `TVPGetDefaultReadEncoding`.
    assert_eq!(
        env.eval_ok("Scripts.textEncoding"),
        TjsValue::String("UTF-8".into())
    );
    env.eval_ok("Scripts.textEncoding = 'no-such-encoding'");
    assert_eq!(
        env.eval_ok("Scripts.textEncoding"),
        TjsValue::String("no-such-encoding".into())
    );
    // The `sjis` alias maps to `cp932` (reference
    // `TVPSetDefaultReadEncoding`,
    // `reference/cpp/core/base/TextStream.cpp:418-430`).
    env.eval_ok("Scripts.textEncoding = 'SJIS'");
    assert_eq!(
        env.eval_ok("Scripts.textEncoding"),
        TjsValue::String("cp932".into())
    );
    // Any other spelling — including the empty string — is stored verbatim.
    env.eval_ok("Scripts.textEncoding = ''");
    assert_eq!(
        env.eval_ok("Scripts.textEncoding"),
        TjsValue::String("".into())
    );
}

#[test]
fn raw_exec_and_eval_honour_context_and_lineofs() {
    let _lock = vm_lock();
    let env = Env::new();
    env.engine.exec_script("var c = %[x: 5];", "t").unwrap();

    // While `outputErrorLogOnEval` is at its default `true`, `windowEx`'s
    // `Scripts.eval` override delegates to the core eval, so `context` (the
    // fourth argument) becomes the evaluation `this`
    // (`reference/cpp/plugins/windowEx.cpp:1542-1547`,
    // `reference/cpp/core/base/ScriptMgnIntf.cpp:1385-1438`).
    assert_eq!(
        env.eval_ok("Scripts.eval('this.x', '', 0, c)"),
        TjsValue::Integer(5)
    );
    assert_eq!(
        env.eval_ok("Scripts.exec('this.x = 9;', '', 0, c)"),
        TjsValue::Void
    );
    assert_eq!(env.eval_ok("c.x"), TjsValue::Integer(9));

    // `lineofs` (third argument) shifts the reported source line
    // (`reference/cpp/core/base/ScriptMgnIntf.cpp:1390-1396`).
    let line_of = |message: &str| -> i64 {
        let start = message.find("blk(").expect("the block name is reported") + 4;
        let end = message[start..]
            .find(')')
            .expect("the line number is closed")
            + start;
        message[start..end]
            .parse()
            .expect("the reported line is a number")
    };
    let base = env.error("Scripts.eval('1 +', 'blk', 0, null)");
    let shifted = env.error("Scripts.eval('1 +', 'blk', 10, null)");
    assert_eq!(line_of(&shifted) - line_of(&base), 10, "{shifted}");

    // A present, non-object context raises the variant conversion error
    // (`reference/cpp/core/tjs2/tjsVariant.h:694-699`).
    assert!(env.eval("Scripts.eval('1', null, null, 42)").is_err());
}

#[test]
fn stored_scripts_honour_context_and_use_the_storage_basename() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let dir = env.game_dir().expect("game dir");
    std::fs::create_dir_all(dir.join("data")).unwrap();
    std::fs::write(dir.join("data/ctx.tjs"), b"this.x = 7;").unwrap();
    std::fs::write(dir.join("data/boom.tjs"), b"1 +").unwrap();

    // `execStorage`'s third argument is the script's `this`
    // (`reference/cpp/core/base/ScriptMgnIntf.cpp:1314-1354,704-811`).
    env.run("var ctx = %[]; Scripts.execStorage('data/ctx.tjs', '', ctx);");
    assert_eq!(env.eval_ok("ctx.x"), TjsValue::Integer(7));

    // The block name is `TVPExtractStorageName` of the placed path, not the
    // full storage name (`reference/cpp/core/base/ScriptMgnIntf.cpp:720,782`).
    // The exception value carries the failure's own message; the block and
    // line are the log's.
    let (error, logs) = capture_logs(|| env.error("Scripts.execStorage('data/boom.tjs')"));
    assert!(!error.contains("boom.tjs("), "error: {error}");
    let failure = logs
        .iter()
        .find(|line| line.contains("script failure 'data/boom.tjs'"))
        .unwrap_or_else(|| panic!("no failure diagnostic in {logs:?}"));
    assert!(failure.contains("boom.tjs("), "{failure}");
    assert!(!failure.contains("data/boom.tjs("), "{failure}");
}

#[test]
fn failing_storage_script_logs_its_source_window() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let dir = env.game_dir().expect("game dir");
    std::fs::create_dir_all(dir.join("data")).unwrap();
    std::fs::write(
        dir.join("data/fail.tjs"),
        b"// header\nvar x = 1;\nthrow \"boom\";\nvar y = 2;",
    )
    .unwrap();

    // Reference: a failing `TVPExecuteStorage` surfaces the script exception
    // (`reference/cpp/core/base/ScriptMgnIntf.cpp:713-811`); the debug
    // diagnostic reprints the decoded source around the reported line, with
    // line numbers, so the failure can be read from the log alone.
    let (result, logs) = capture_logs(|| env.error("Scripts.execStorage('data/fail.tjs')"));
    assert!(!result.contains("fail.tjs("), "error: {result}");
    assert!(
        !result.contains("throw \"boom\";"),
        "the exception value carries no statement: {result}"
    );
    // A text throw reports the engine's own exception message, not the value.
    assert!(result.contains("script exception"), "{result}");

    let failure = logs
        .iter()
        .find(|line| line.contains("script failure 'data/fail.tjs'"))
        .unwrap_or_else(|| panic!("no failure diagnostic in {logs:?}"));
    assert!(failure.contains("source lines 1-4 of 4:"), "{failure}");
    assert!(failure.contains("     1| // header"), "{failure}");
    assert!(failure.contains("     3| throw \"boom\";"), "{failure}");
}

/// A failure inside a function another script declared is reported at the
/// declaring script's line, with that script's statement.
#[test]
fn a_failure_in_another_scripts_function_names_its_own_script_and_line() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let dir = env.game_dir().expect("game dir");
    std::fs::create_dir_all(dir.join("data")).unwrap();
    std::fs::write(
        dir.join("data/declarer.tjs"),
        b"function raises_here() {\n    var not_a_function = 1;\n    not_a_function();\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("data/caller.tjs"),
        b"// caller line 1\n// caller line 2\n// caller line 3\n// caller line 4\nraises_here();\n",
    )
    .unwrap();

    env.run("Scripts.execStorage('data/declarer.tjs');");
    let (message, logs) = capture_logs(|| env.error("Scripts.execStorage('data/caller.tjs')"));

    // The exception value is the failure's own message, without a frame or the
    // statement; the log names the block and line and shows that statement.
    assert!(
        message.contains("Cannot convert the variable type"),
        "{message}"
    );
    assert!(!message.contains("declarer.tjs("), "{message}");
    assert!(!message.contains("not_a_function();"), "{message}");

    // A script error carries the block it was raised in and the line there
    // (`reference/krkr2/cpp/core/tjs2/tjsError.cpp:79-92`), and a raise names
    // the raising context's own block (`:191-203`). A declared function is a
    // value of the block that declared it, so its failure belongs to that
    // script, not to the caller's.
    let failure = logs
        .iter()
        .find(|line| line.contains("script failure 'data/caller.tjs'"))
        .unwrap_or_else(|| panic!("no failure diagnostic in {logs:?}"));
    assert!(
        failure.contains("declarer.tjs(3): not_a_function(); — "),
        "{failure}"
    );
    assert!(!failure.contains("caller.tjs("), "{failure}");
}

#[test]
fn successful_storage_script_logs_no_source() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let dir = env.game_dir().expect("game dir");
    std::fs::create_dir_all(dir.join("data")).unwrap();
    std::fs::write(dir.join("data/ok.tjs"), b"var ok_value = 7;").unwrap();

    // A successful `TVPExecuteStorage` is not a failure diagnostic: the debug
    // log keeps the `script read` line and prints no source
    // (`reference/cpp/core/base/ScriptMgnIntf.cpp:713-811`).
    let (_, logs) = capture_logs(|| env.run("Scripts.execStorage('data/ok.tjs');"));
    assert_eq!(env.eval_ok("ok_value"), TjsValue::Integer(7));
    assert!(
        !logs.iter().any(|line| line.contains("script failure")),
        "unexpected failure diagnostic: {logs:?}"
    );
    assert!(
        !logs.iter().any(|line| line.contains("source lines")),
        "unexpected source dump: {logs:?}"
    );

    // The `script read` diagnostic names the script that was read, its byte
    // length and its encoding; it never carries the script's text.
    let read = logs
        .iter()
        .find(|line| line.contains("script read 'data/ok.tjs'"))
        .unwrap_or_else(|| panic!("no script read line in {logs:?}"));
    assert!(read.contains("bytes="), "{read}");
    assert!(read.contains("encoding="), "{read}");
    assert!(
        !read.contains("ok_value"),
        "the read diagnostic carries the script's text: {read}"
    );
}

#[test]
fn failure_source_excerpt_keeps_the_failing_line_when_capped() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let dir = env.game_dir().expect("game dir");
    // Lines far larger than the cap: an excerpt that fills from the start of a
    // window would cut before the failure, so the excerpt must centre on the
    // reported line instead.
    let padding = "// ".to_string() + &"x".repeat(1200);
    let mut script = String::new();
    for _ in 0..59 {
        script.push_str(&padding);
        script.push('\n');
    }
    script.push_str("throw \"boom\";\n");
    script.push_str(&padding);
    std::fs::create_dir_all(dir.join("data")).unwrap();
    std::fs::write(dir.join("data/big.tjs"), &script).unwrap();

    // A huge script cannot flood the log, but the cap must never hide the line
    // it is reporting: the excerpt centres on the failure, cuts the lines
    // before it, and states both the cutoff and the omitted count. The cap is
    // this diagnostic's own bound, so it asserts no reference behaviour; the
    // failure it reports still comes from `execStorage`
    // (`reference/cpp/core/base/ScriptMgnIntf.cpp:713-811`).
    let (result, logs) = capture_logs(|| env.error("Scripts.execStorage('data/big.tjs')"));
    assert!(!result.contains("big.tjs("), "error: {result}");
    let failure = logs
        .iter()
        .find(|line| line.contains("script failure 'data/big.tjs'"))
        .unwrap_or_else(|| panic!("no failure diagnostic in {logs:?}"));
    // The failing line is present and identified, and the earliest lines were
    // the ones cut.
    assert!(failure.contains("    60| throw \"boom\";"), "{failure}");
    assert!(!failure.contains("     1| // "), "{failure}");
    assert!(failure.contains("source lines 55-61 of 61:"), "{failure}");
    assert!(
        failure.contains("excerpt truncated at 8192 bytes"),
        "{failure}"
    );
    assert!(failure.contains("more line(s) not shown"), "{failure}");
}

// ---------------------------------------------------------------------------
// The bytecode round trip
// ---------------------------------------------------------------------------

/// The scripts that exercise the VM opcodes. Each one leaves its result in a
/// global the test reads back, so the result of the bytecode form can be
/// compared with the result of the source form.
///
/// At the top level of a script a `var` declares a member of `this` and not a
/// local variable: the local branch of the generator needs a namespace level
/// of at least one, and the top level is level zero
/// (`reference/cpp/core/tjs2/tjsInterCodeGen.cpp:2845-2883`). The opcodes of
/// the local variables are therefore reached from inside a function, where
/// the body is a block and the level is one.
///
/// The base opcode of an operator family is the compound assignment of a
/// local variable; `p_locals` reaches the base opcodes, and the entries
/// below reach the member variants.
///
/// The opcodes a script cannot reach are covered by the layout table itself:
/// it has an entry for every opcode, and the build fails when one is
/// missing. The unreachable ones are the class clear (`VM_CCL`) the generator
/// keeps disabled, the octet cast (`VM_OCTET`) the grammar has no operator
/// for, the hidden member set (`VM_SPDEH`) the generator does not emit and
/// the indirect set of a this-proxy (`VM_SPI`), which the grammar never
/// builds: a this-proxy is made for a plain name, and a plain name is a
/// direct access.
const OPCODE_SCRIPTS: &[(&str, &str)] = &[
    // VM_CONST, VM_SPDS, VM_GPD: a constant is stored in a member of `this`
    // and read back from it.
    ("p_const", "var a = 42; var p_const = a;"),
    // VM_GLOBAL, VM_SPDE, VM_CONST: the global object is named and a member
    // of it is written.
    ("p_global", "global.p_global = 7;"),
    // VM_ADDCI, VM_CL, VM_REGMEMBER: the class instance information.
    // VM_NEW: the instance is created. VM_GPD, VM_CALLD, VM_SRV, VM_RET: its
    // method is called.
    (
        "p_class",
        "class K { function m() { return 5; } } var k = new K(); var p_class = k.m();",
    ),
    // VM_NOP: the padding instruction at the end of the super class getter of
    // a class that extends another one.
    (
        "p_extends",
        "class PBase { } class PDerived extends PBase { } var p_extends = typeof PDerived;",
    ),
    // VM_CEQ, VM_SETF: the comparison and its result.
    ("p_ceq", "var p_ceq = (1 == 1);"),
    // VM_CDEQ, VM_SETF: the strict comparison and its result.
    ("p_cdeq", "var p_cdeq = (1 === 1);"),
    // VM_CLT, VM_SETF: the less-than comparison and its result.
    ("p_clt", "var p_clt = (1 < 2);"),
    // VM_CGT, VM_SETF: the greater-than comparison and its result.
    ("p_cgt", "var p_cgt = (2 > 1);"),
    // VM_CEQ, VM_SETNF: the inverted comparison result.
    ("p_setnf", "var p_setnf = (1 != 1);"),
    // VM_LNOT: the logical not.
    ("p_lnot", "var p_lnot = !0;"),
    // VM_JNF, VM_JMP, VM_CP: the conditional operator and the merge of its
    // two branches.
    ("p_cond", "var p_cond = (1 < 2) ? 3 : 4;"),
    // VM_TT, VM_JF, VM_NF, VM_SETF: the logical operator and the inverted
    // condition flag.
    ("p_nf", "var p_nf = (0 || (1 != 1));"),
    // VM_TF: the flag of a value that is not a constant of the script.
    ("p_tf", "var p_tf = (!0) ? 1 : 2;"),
    // VM_CP, VM_INC: the counter of the loop head is a local variable.
    // VM_CLT, VM_JNF, VM_JMP: the loop. VM_GPD, VM_ADD, VM_SPD: its body.
    (
        "p_loop",
        "var s = 0; for (var i = 0; i < 4; i++) { s = s + i; } var p_loop = s;",
    ),
    // VM_INCPD, VM_DECPD: the increment and the decrement of a member of
    // `this`.
    (
        "p_incdec",
        "var i = 1; i++; i--; ++i; --i; var p_incdec = i;",
    ),
    // VM_INCPD, VM_DECPD: the increment and the decrement of a member of an
    // object.
    (
        "p_incdec_pd",
        "var o = %[v: 1]; o.v++; o.v--; ++o.v; --o.v; var p_incdec_pd = o.v;",
    ),
    // VM_INCPI, VM_DECPI: the increment and the decrement of an indexed
    // member.
    (
        "p_incdec_pi",
        "var o = %[v: 1]; var k = 'v'; o[k]++; o[k]--; var p_incdec_pi = o.v;",
    ),
    // VM_CP, VM_CL, VM_INC, VM_DEC: a local variable is declared, counted up
    // and down and assigned. VM_ADD, VM_SUB, VM_MOD, VM_DIV, VM_IDIV, VM_MUL,
    // VM_BOR, VM_BXOR, VM_BAND, VM_SAR, VM_SAL, VM_SR, VM_LOR, VM_LAND: the
    // compound assignment of a local variable, which is the base opcode of
    // each operator family.
    (
        "p_locals",
        "function locals() { var a = 5; var b; a += 2; a -= 1; a *= 2; a %= 5; a /= 2; a \\= 2; a |= 1; a ^= 1; a &= 3; a >>= 1; a <<= 1; a >>>= 1; a ||= 4; a &&= 5; a++; a--; ++a; --a; b = a; return b; } var p_locals = locals();",
    ),
    // VM_ADDPD, VM_ADDPI: the compound assignment of a member and of an
    // indexed member.
    (
        "p_add",
        "var o = %[v: 4]; o.v += 2; var k = 'v'; o[k] += 1; var p_add = o.v;",
    ),
    // VM_SUBPD, VM_SUBPI: the compound assignment of a member and of an
    // indexed member.
    (
        "p_sub",
        "var o = %[v: 4]; o.v -= 2; var k = 'v'; o[k] -= 1; var p_sub = o.v;",
    ),
    // VM_MULPD, VM_MULPI: the compound assignment of a member and of an
    // indexed member.
    (
        "p_mul",
        "var o = %[v: 4]; o.v *= 2; var k = 'v'; o[k] *= 1; var p_mul = o.v;",
    ),
    // VM_DIVPD, VM_DIVPI: the compound assignment of a member and of an
    // indexed member.
    (
        "p_div",
        "var o = %[v: 4]; o.v /= 2; var k = 'v'; o[k] /= 1; var p_div = o.v;",
    ),
    // VM_IDIVPD, VM_IDIVPI: the compound assignment of a member and of an
    // indexed member.
    (
        "p_idiv",
        "var o = %[v: 4]; o.v \\= 2; var k = 'v'; o[k] \\= 1; var p_idiv = o.v;",
    ),
    // VM_MODPD, VM_MODPI: the compound assignment of a member and of an
    // indexed member.
    (
        "p_mod",
        "var o = %[v: 4]; o.v %= 3; var k = 'v'; o[k] %= 1; var p_mod = o.v;",
    ),
    // VM_LORPD, VM_LORPI: the compound assignment of a member and of an
    // indexed member.
    (
        "p_lor",
        "var o = %[v: 4]; o.v ||= 2; var k = 'v'; o[k] ||= 1; var p_lor = o.v;",
    ),
    // VM_LANDPD, VM_LANDPI: the compound assignment of a member and of an
    // indexed member.
    (
        "p_land",
        "var o = %[v: 4]; o.v &&= 2; var k = 'v'; o[k] &&= 1; var p_land = o.v;",
    ),
    // VM_BORPD, VM_BORPI: the compound assignment of a member and of an
    // indexed member.
    (
        "p_bor",
        "var o = %[v: 4]; o.v |= 2; var k = 'v'; o[k] |= 1; var p_bor = o.v;",
    ),
    // VM_BANDPD, VM_BANDPI: the compound assignment of a member and of an
    // indexed member.
    (
        "p_band",
        "var o = %[v: 4]; o.v &= 6; var k = 'v'; o[k] &= 1; var p_band = o.v;",
    ),
    // VM_BXORPD, VM_BXORPI: the compound assignment of a member and of an
    // indexed member.
    (
        "p_bxor",
        "var o = %[v: 4]; o.v ^= 2; var k = 'v'; o[k] ^= 1; var p_bxor = o.v;",
    ),
    // VM_SARPD, VM_SARPI: the compound assignment of a member and of an
    // indexed member.
    (
        "p_sar",
        "var o = %[v: 8]; o.v >>= 2; var k = 'v'; o[k] >>= 1; var p_sar = o.v;",
    ),
    // VM_SALPD, VM_SALPI: the compound assignment of a member and of an
    // indexed member.
    (
        "p_sal",
        "var o = %[v: 8]; o.v <<= 2; var k = 'v'; o[k] <<= 1; var p_sal = o.v;",
    ),
    // VM_SRPD, VM_SRPI: the compound assignment of a member and of an
    // indexed member.
    (
        "p_sr",
        "var o = %[v: 8]; o.v >>>= 2; var k = 'v'; o[k] >>>= 1; var p_sr = o.v;",
    ),
    // VM_BNOT: the bitwise not.
    ("p_bnot", "var p_bnot = ~5;"),
    // VM_ASC: the character code.
    ("p_asc", "var p_asc = #(\"A\");"),
    // VM_CHR: the character.
    ("p_chr", "var p_chr = $65;"),
    // VM_NUM: the numeric conversion.
    ("p_num", "var p_num = +\"12\";"),
    // VM_CHS: the sign change.
    ("p_chs", "var p_chs = -12;"),
    // VM_INV: the invalidation.
    ("p_inv", "var o = []; invalidate o; var p_inv = 1;"),
    // VM_CHKINV: the validity check.
    ("p_chkinv", "var o = %[v: 1]; var p_chkinv = isvalid o;"),
    // VM_TYPEOF: the type name of a value.
    ("p_typeof", "var p_typeof = typeof 1;"),
    // VM_TYPEOFD: the type name of a member.
    ("p_typeofd", "var o = %[v: 1]; var p_typeofd = typeof o.v;"),
    // VM_TYPEOFI: the type name of an indexed member.
    (
        "p_typeofi",
        "var o = %[v: 1]; var k = 'v'; var p_typeofi = typeof o[k];",
    ),
    // VM_EVAL: the evaluation of an expression.
    ("p_eval", "var p_eval = (\"1 + 1\")!;"),
    // VM_EEXP: the evaluation of an expression whose result is not used.
    ("p_eexp", "var p_eexp = 0; \"1 + 1\"!;"),
    // VM_INT: the integer cast.
    ("p_int", "var p_int = int \"12\";"),
    // VM_REAL: the real cast.
    ("p_real", "var p_real = real \"1.5\";"),
    // VM_STR: the string cast.
    ("p_str", "var p_str = string 12;"),
    // VM_CHKINS: the membership test.
    ("p_chkins", "var o = %[v: 1]; var p_chkins = (\"v\" in o);"),
    // VM_CALL: the call of a function value that a local variable names.
    (
        "p_call",
        "function f(a, b) { return a + b; } function call_it() { var g = f; return g(1, 2); } var p_call = call_it();",
    ),
    // VM_CALLD: the call of a member.
    (
        "p_calld",
        "var o = %[m: function(a) { return a + 1; }]; var p_calld = o.m(1);",
    ),
    // VM_CALLI: the call of an indexed member.
    (
        "p_calli",
        "var o = %[m: function(a) { return a + 1; }]; var k = 'm'; var p_calli = o[k](1);",
    ),
    // VM_CALLD: the call that forwards its arguments.
    (
        "p_call_omit",
        "function g(a, b) { return a + b; } function h() { return g(...); } var p_call_omit = h(1, 2);",
    ),
    // VM_GLOBAL, VM_NEW, VM_SPIS, VM_INC: the inline array.
    // VM_CALLD: the call that expands it into the arguments.
    (
        "p_call_expand",
        "function g(a, b) { return a + b; } var arr = [1, 2]; var p_call_expand = g(arr*);",
    ),
    // VM_GPD, VM_GPI: the property read. VM_SPDE, VM_SPIE: the property
    // write.
    (
        "p_prop",
        "var o = %[v: 1]; o.v = 2; o['v'] = 3; var p_prop = o.v + o['v'];",
    ),
    // VM_GPDS, VM_GPIS: the property access that ignores the property operation.
    (
        "p_ignoreprop",
        "var o = %[v: 1]; var d = &o.v; var e = &o['v']; var p_ignoreprop = 1;",
    ),
    // VM_GETP, VM_SETP: the property object access.
    (
        "p_propass",
        "var propvalue; property p1 { setter(v) { propvalue = v; } getter { return propvalue; } } p1 = 5; function proptest() { var pr = &p1; *pr = 30; return (*pr); } var p_propass = proptest();",
    ),
    // The property variants of the operator families: they are the base opcode
    // plus three, and only the property object access reaches them.
    // VM_ADDP, VM_INCP, VM_DECP and the other property variants.
    (
        "p_propvariant",
        "var propvalue; property p1 { setter(v) { propvalue = v; } getter { return propvalue; } } p1 = 5; function proptest() { var pr = &p1; *pr += 2; *pr -= 1; *pr *= 2; *pr %= 5; *pr /= 2; *pr \\= 2; *pr |= 1; *pr ^= 1; *pr &= 3; *pr >>= 1; *pr <<= 1; *pr >>>= 1; *pr ||= 4; *pr &&= 5; (*pr)++; (*pr)--; return (*pr); } var p_propvariant = proptest();",
    ),
    // VM_DELD: the deletion of a member.
    ("p_deld", "var o = %[v: 1]; delete o.v; var p_deld = 1;"),
    // VM_DELI: the deletion of an indexed member.
    (
        "p_deli",
        "var o = %[v: 1]; var k = 'v'; delete o[k]; var p_deli = 1;",
    ),
    // VM_ENTRY, VM_EXTRY: the try block.
    (
        "p_try",
        "var p_try = 0; try { p_try = 1; } catch (e) { p_try = 2; }",
    ),
    // VM_THROW: the throw.
    (
        "p_throw",
        "var p_throw = 0; try { throw 'x'; } catch (e) { p_throw = 1; }",
    ),
    // VM_CHGTHIS: the context change.
    (
        "p_chgthis",
        "var o = %[m: function() { return 1; }]; var p_chgthis = (o.m incontextof o)();",
    ),
    // VM_DEBUGGER: the debugger statement.
    ("p_debugger", "debugger; var p_debugger = 1;"),
];
/// Every script the opcode table names compiles to the reference's container
/// through `Scripts.compileStorage`, and that container runs: the loader reads
/// the writer's own bytes, and the block it builds answers what the text form
/// answers.
///
/// The writer still has to accept every opcode the generator emits, so a
/// source form that fails to compile is a writer finding; and a container the
/// loader cannot read is a loader finding even though the text ran.
#[test]
fn every_opcode_compiles_to_a_runnable_container() {
    let _lock = vm_lock();
    for (name, source) in OPCODE_SCRIPTS {
        let probe = format!("typeof {name}");
        let text = common::Env::with_storage();
        let source_name = format!("data/{name}_src.tjs");
        let compiled = compile_fixture(&text, source, &source_name, &format!("data/{name}.tjsb"));
        text.run(&format!("Scripts.execStorage({source_name:?});"));
        let text_answer = text.eval_ok(&probe);
        let bytes = std::fs::read(text.game_dir().unwrap().join(&compiled)).unwrap();
        assert_eq!(
            &bytes[..8],
            b"TJS2100\0",
            "{name}: the writer must emit the bytecode tag"
        );
        drop(text);

        // the loader reads the bytes the writer wrote
        match tjs::vm::runtime::exec::bytecode::load(&bytes) {
            Ok(_) => {}
            Err(error) => panic!("{name}: the loader refused the container: {error}"),
        }

        let bytecode = common::Env::with_storage();
        let destination = bytecode.game_dir().unwrap().join(&compiled);
        std::fs::create_dir_all(destination.parent().expect("the container's directory"))
            .expect("create the container's directory");
        std::fs::write(&destination, &bytes).unwrap();
        bytecode.run(&format!("Scripts.execStorage({compiled:?});"));
        assert_eq!(
            text_answer,
            bytecode.eval_ok(&probe),
            "{name}: the compiled form answers what the text form answered"
        );
    }
}

// ---------------------------------------------------------------------------
// A script property
// ---------------------------------------------------------------------------

/// One shape a script `property` can take: the script that exercises it, the
/// global it leaves its answer in, and the answer the engine recorded.
struct PropertyProbe {
    /// The probe's name, for the script's storage file and for a failure.
    name: &'static str,
    /// The script, run once in the engine and once through the executor.
    script: &'static str,
    /// The global the script leaves its answer in.
    probe: &'static str,
    /// The answer, spelled the way [`answer_of`] spells it.
    answer: &'static str,
}

/// The engine's answers for a script `property`, recorded before the executor
/// served the property object.
///
/// A `property` declaration compiles to a code context of its own kind, and that
/// object answers the *null* member name with its getter or its setter, run with
/// the receiver as `this`; a property that declares no accessor for the
/// operation answers the engine's access denial rather than a missing member
/// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2830-2858`, `:2862-2880`).
/// A member whose *value* is such an object is served by that object and falls
/// back to the member itself only when the object refuses the name as a type
/// (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1233-1266`, `:1315-1350`), so a
/// plain read and a plain write of the property run the accessor too. The
/// property object's own operators read and write through it with the same null
/// name (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1464-1487`), and a
/// compound assignment is the read, the operator and the write
/// (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:224-252`).
///
/// A getter's raise travels as the value it threw, not as a miss and not as an
/// empty value; the denial's text is the message table's
/// `TJS_E_ACCESS_DENIED` entry (`crates/tjs/src/vm/runtime/message.rs`).
const PROPERTY_PROBES: &[PropertyProbe] = &[
    // a getter-only property: a plain read runs the getter, `typeof` reports the
    // getter's value, and the property object itself is reached only through `&`
    PropertyProbe {
        name: "getter_read",
        script: "var g = 7; property p { getter { return g; } } var probe = p;",
        probe: "probe",
        answer: "integer|7",
    },
    PropertyProbe {
        name: "getter_typeof",
        script: "var g = 7; property p { getter { return g; } } var probe = typeof p;",
        probe: "probe",
        answer: "string|Integer",
    },
    // the property object as a value: `&p` is the object, and it stays the
    // object through a variable
    PropertyProbe {
        name: "object_typeof",
        script: "var g = 7; property p { getter { return g; } } function f() { return typeof (&p); } var probe = f();",
        probe: "probe",
        answer: "string|Object",
    },
    PropertyProbe {
        name: "object_typeof_variable",
        script: "var g = 7; property p { getter { return g; } } function f() { var pr = &p; return typeof pr; } var probe = f();",
        probe: "probe",
        answer: "string|Object",
    },
    // reading through the property object runs the getter
    PropertyProbe {
        name: "read_through_object",
        script: "var g = 7; property p { getter { return g; } } function f() { var pr = &p; return *pr; } var probe = f();",
        probe: "probe",
        answer: "integer|7",
    },
    // a setter-only property: writing through the property object runs the
    // setter
    PropertyProbe {
        name: "write_through_object",
        script: "var v = 0; property p { setter(x) { v = x; } } function f() { var pr = &p; *pr = 30; } f(); var probe = v;",
        probe: "probe",
        answer: "integer|30",
    },
    // both accessors: the write goes to the setter and the read to the getter,
    // through the property object and through a plain read alike
    PropertyProbe {
        name: "roundtrip_through_object",
        script: "var v; property p { setter(x) { v = x; } getter { return v; } } p = 5; function f() { var pr = &p; *pr = 30; return *pr; } var probe = f();",
        probe: "probe",
        answer: "integer|30",
    },
    PropertyProbe {
        name: "roundtrip_plain_read",
        script: "var v; property p { setter(x) { v = x; } getter { return v; } } p = 5; function f() { var pr = &p; *pr = 30; } f(); var probe = p;",
        probe: "probe",
        answer: "integer|30",
    },
    // a getter that raises: the raise is the value the getter threw
    PropertyProbe {
        name: "getter_raises_plain_read",
        script: "property p { getter { throw \"boom\"; } } var caught = \"none\"; try { var probe = p; } catch (e) { caught = \"caught:\" + e; }",
        probe: "caught",
        answer: "string|caught:boom",
    },
    PropertyProbe {
        name: "getter_raises_through_object",
        script: "property p { getter { throw \"boom\"; } } var caught = \"none\"; try { function f() { var pr = &p; return *pr; } var probe = f(); } catch (e) { caught = \"caught:\" + e; }",
        probe: "caught",
        answer: "string|caught:boom",
    },
    // a property with no accessor for the operation is a denial, not a miss:
    // writing a getter-only property and reading a setter-only one, through the
    // object and through a plain access
    PropertyProbe {
        name: "write_getter_only",
        script: "property p { getter { return 7; } } var caught = \"none\"; try { function f() { var pr = &p; *pr = 5; } f(); } catch (e) { caught = e.message; }",
        probe: "caught",
        answer: "string|Invalid operation for Read-only or Write-only property",
    },
    PropertyProbe {
        name: "write_getter_only_plain",
        script: "property p { getter { return 7; } } var caught = \"none\"; try { p = 5; } catch (e) { caught = e.message; }",
        probe: "caught",
        answer: "string|Invalid operation for Read-only or Write-only property",
    },
    PropertyProbe {
        name: "read_setter_only",
        script: "var v = 0; property p { setter(x) { v = x; } } var caught = \"none\"; try { function f() { var pr = &p; return *pr; } var probe = f(); } catch (e) { caught = e.message; }",
        probe: "caught",
        answer: "string|Invalid operation for Read-only or Write-only property",
    },
    PropertyProbe {
        name: "read_setter_only_plain",
        script: "var v = 0; property p { setter(x) { v = x; } } var caught = \"none\"; try { var probe = p; } catch (e) { caught = e.message; }",
        probe: "caught",
        answer: "string|Invalid operation for Read-only or Write-only property",
    },
    PropertyProbe {
        name: "typeof_setter_only",
        script: "var v = 0; property p { setter(x) { v = x; } } var caught = \"none\"; try { var probe = typeof p; } catch (e) { caught = e.message; }",
        probe: "caught",
        answer: "string|Invalid operation for Read-only or Write-only property",
    },
    // the same denial on a class instance's property
    PropertyProbe {
        name: "class_write_getter_only_plain",
        script: "class C { property q { getter { return 7; } } } var c = new C(); var caught = \"none\"; try { c.q = 5; } catch (e) { caught = e.message; }",
        probe: "caught",
        answer: "string|Invalid operation for Read-only or Write-only property",
    },
    PropertyProbe {
        name: "class_write_getter_only",
        script: "class C { property q { getter { return 7; } } } var c = new C(); var caught = \"none\"; try { function f() { var pr = &c.q; *pr = 5; } f(); } catch (e) { caught = e.message; }",
        probe: "caught",
        answer: "string|Invalid operation for Read-only or Write-only property",
    },
    // the accessor runs with the receiver as `this`
    PropertyProbe {
        name: "setter_this",
        script: "class C { property q { setter(x) { this.seen = x; } } } var c = new C(); function f() { var pr = &c.q; *pr = 33; } f(); var probe = c.seen;",
        probe: "probe",
        answer: "integer|33",
    },
    PropertyProbe {
        name: "getter_this",
        script: "class C { property q { getter { return this.base; } } } var c = new C(); c.base = 44; var probe = c.q;",
        probe: "probe",
        answer: "integer|44",
    },
    // a compound assignment through the property object reads, operates and
    // writes back, which is the getter, the operator and the setter
    PropertyProbe {
        name: "compound",
        script: "var v; property p { setter(x) { v = x; } getter { return v; } } p = 5; function f() { var pr = &p; *pr += 2; return *pr; } var probe = f();",
        probe: "probe",
        answer: "integer|7",
    },
    // every compound the opcode table's property scripts use, in the order they
    // use them
    PropertyProbe {
        name: "compound_all",
        script: "var v; property p { setter(x) { v = x; } getter { return v; } } p = 5; function f() { var pr = &p; *pr += 2; *pr -= 1; *pr *= 2; *pr %= 5; *pr /= 2; *pr \\= 2; *pr |= 1; *pr ^= 1; *pr &= 3; *pr >>= 1; *pr <<= 1; *pr >>>= 1; *pr ||= 4; *pr &&= 5; (*pr)++; (*pr)--; return (*pr); } var probe = f();",
        probe: "probe",
        answer: "integer|1",
    },
    // the opcode table's two property scripts, whose names the opcode check
    // still excepts
    PropertyProbe {
        name: "propass",
        script: "var propvalue; property p1 { setter(v) { propvalue = v; } getter { return propvalue; } } p1 = 5; function proptest() { var pr = &p1; *pr = 30; return (*pr); } var probe = proptest();",
        probe: "probe",
        answer: "integer|30",
    },
    PropertyProbe {
        name: "propvariant",
        script: "var propvalue; property p1 { setter(v) { propvalue = v; } getter { return propvalue; } } p1 = 5; function proptest() { var pr = &p1; *pr += 2; *pr -= 1; *pr *= 2; *pr %= 5; *pr /= 2; *pr \\= 2; *pr |= 1; *pr ^= 1; *pr &= 3; *pr >>= 1; *pr <<= 1; *pr >>>= 1; *pr ||= 4; *pr &&= 5; (*pr)++; (*pr)--; return (*pr); } var probe = proptest();",
        probe: "probe",
        answer: "integer|1",
    },
];

/// The kind and the text of an answer, so a table can hold one string.
fn answer_of(env: &common::Env, probe: &str) -> String {
    match env.eval(probe) {
        Ok(TjsValue::Void) => "void|".to_string(),
        Ok(TjsValue::Integer(value)) => format!("integer|{value}"),
        Ok(TjsValue::Real(value)) => format!("real|{value}"),
        Ok(TjsValue::String(text)) => format!("string|{text}"),
        Ok(TjsValue::Octet(bytes)) => format!("octet|{bytes:?}"),
        Ok(TjsValue::Object) => "object|".to_string(),
        Ok(TjsValue::Retained(id)) => format!("retained|{id}"),
        Err(error) => format!("raised|{error}"),
    }
}

/// A script `property` runs its getter and its setter, in the engine and through
/// the executor, and every shape of the recorded table answers the same.
///
/// The engine's answers are the table's, and the executor answers them too: the
/// property object carries the accessor pair its relations name, and the member
/// surface that has the machine runs it.
#[test]
fn a_script_property_runs_its_getter_and_its_setter() {
    let _lock = vm_lock();
    // the record: every row still answers what the engine answered
    for probe in PROPERTY_PROBES {
        let engine = common::Env::with_storage();
        engine.run_cpp(probe.script);
        assert_eq!(
            answer_of(&engine, probe.probe),
            probe.answer,
            "{}: the engine's own answer",
            probe.name
        );
    }
    // the executor: the same scripts answer the same through the storage path
    for probe in PROPERTY_PROBES {
        let executor = common::Env::with_storage();
        let file = format!("data/property_{}.tjs", probe.name);
        let destination = executor.game_dir().expect("game dir").join(&file);
        std::fs::create_dir_all(destination.parent().expect("the file's directory"))
            .expect("create the file's directory");
        std::fs::write(&destination, probe.script).expect("write the script");
        executor.run(&format!(
            "var property_failure = \"none\"; try {{ Scripts.execStorage({file:?}); }} catch (e) {{ property_failure = e.message; }}"
        ));
        assert_eq!(
            answer_of(&executor, "property_failure"),
            "string|none",
            "{}: the executor raised where the engine ran",
            probe.name
        );
        assert_eq!(
            answer_of(&executor, probe.probe),
            probe.answer,
            "{}: the executor's answer",
            probe.name
        );
    }
}

// ---------------------------------------------------------------------------
// Precompiled bytecode
// ---------------------------------------------------------------------------

/// The message the loader raises for every compiled-script container it
/// refuses.
///
/// (`reference/cpp/core/tjs2/tjsScriptCache.cpp:206-212` raises
/// `TJSByteCodeBroken` for every container the loader refuses, and
/// `reference/cpp/core/tjs2/tjsError.h:332-334` holds its text.)
const BYTECODE_BROKEN: &str = "Bytecode read error. File is broken or it's not bytecode file.";

/// Compile `source` (written at `source_name`) to `compiled_name` with the
/// VM's own `Scripts.compileStorage`, and return the compiled storage name.
fn compile_fixture(
    env: &common::Env,
    source: &str,
    source_name: &str,
    compiled_name: &str,
) -> String {
    let dir = env.game_dir().expect("game dir").clone();
    let source_path = dir.join(source_name);
    if let Some(parent) = source_path.parent() {
        std::fs::create_dir_all(parent).expect("create source dir");
    }
    std::fs::write(&source_path, source).expect("write source");
    let output_path = dir.join(compiled_name);
    env.run(&format!(
        "Scripts.compileStorage({source_name:?}, {:?});",
        output_path.to_string_lossy()
    ));
    assert!(
        output_path.is_file(),
        "compileStorage did not write {compiled_name}"
    );
    compiled_name.to_string()
}

/// Compiles one source with both mode flags and returns the compiled storage
/// name, or the message `compileStorage` raised.
fn compile_flagged(
    env: &common::Env,
    source: &str,
    source_name: &str,
    compiled_name: &str,
    isresult: bool,
    isexpression: bool,
) -> Result<String, String> {
    let dir = env.game_dir().expect("game dir").clone();
    let source_path = dir.join(source_name);
    if let Some(parent) = source_path.parent() {
        std::fs::create_dir_all(parent).expect("create source dir");
    }
    std::fs::write(&source_path, source).expect("write source");
    let output_path = dir.join(compiled_name);
    let call = format!(
        "Scripts.compileStorage({source_name:?}, {:?}, {isresult}, false, {isexpression});",
        output_path.to_string_lossy()
    );
    match env.eval(&call) {
        Ok(_) => {
            assert!(
                output_path.is_file(),
                "compileStorage did not write {compiled_name}"
            );
            Ok(compiled_name.to_string())
        }
        Err(error) => {
            assert!(
                !output_path.exists(),
                "a refused compile wrote {compiled_name}"
            );
            Err(error)
        }
    }
}

/// The expression flag selects the expression program: an unterminated
/// expression is a valid expression and an invalid statement script.
///
/// `reference/krkr2/cpp/core/tjs2/tjsScriptBlock.cpp:594-627` passes the
/// flags to `Parse`, which hands them to the lexer
/// (`reference/krkr2/cpp/core/tjs2/tjsScriptBlock.cpp:421-434`); expression
/// mode appends the terminating semicolon
/// (`reference/krkr2/cpp/core/tjs2/tjsLex.cpp:992-1010`), while the statement
/// program requires one (`reference/krkr2/cpp/core/tjs2/bison/tjs.y:195-225`).
#[test]
fn compile_storage_expression_flag_selects_the_expression_program() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let compiled = compile_flagged(
        &env,
        "6 * 7",
        "data/expr_mode_src.tjs",
        "data/expr_mode.tjsb",
        true,
        true,
    )
    .expect("expression mode compiles an expression without a semicolon");
    assert_eq!(
        env.eval_ok(&format!("Scripts.execStorage({compiled:?})")),
        TjsValue::Integer(42),
        "the compiled expression runs through execStorage"
    );

    let refusal = compile_flagged(
        &env,
        "6 * 7",
        "data/expr_mode_src.tjs",
        "data/expr_mode_no_flag.tjsb",
        false,
        false,
    )
    .expect_err("the same source is not a statement script");
    assert!(
        refusal.contains("Scripts.compileStorage"),
        "the refusal names the member: {refusal}"
    );
}

/// The result flag puts the expression's value in the top level's return.
///
/// In expression mode with a result needed the lexer emits `return` as the
/// first token (`reference/krkr2/cpp/core/tjs2/tjsLex.cpp:1676-1681`); without
/// it the expression is parsed as a discarded statement expression
/// (`reference/krkr2/cpp/core/tjs2/bison/tjs.y:223-225`).
#[test]
fn compile_storage_result_flag_keeps_the_expression_value() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let with_result = compile_flagged(
        &env,
        "6 * 7",
        "data/expr_result_src.tjs",
        "data/expr_result.tjsb",
        true,
        true,
    )
    .expect("result-needed expression compiles");
    let without_result = compile_flagged(
        &env,
        "6 * 7",
        "data/expr_result_src.tjs",
        "data/expr_result_discarded.tjsb",
        false,
        true,
    )
    .expect("discarded expression compiles");

    assert_eq!(
        env.eval_ok(&format!("Scripts.execStorage({with_result:?})")),
        TjsValue::Integer(42),
        "the result-needed container answers the expression's value"
    );
    assert_eq!(
        env.eval_ok(&format!("Scripts.execStorage({without_result:?})")),
        TjsValue::Void,
        "the discarded-result container has no top-level value"
    );
    assert_eq!(
        env.eval_ok("Scripts.eval('6 * 7')"),
        TjsValue::Integer(42),
        "running the source directly agrees with the result-needed container"
    );
}

/// `Scripts.compileStorage` writes the reference's container, and
/// `Scripts.execStorage` runs it: the storage defines its own member.
#[test]
fn exec_storage_runs_compiled_bytecode() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let compiled = compile_fixture(
        &env,
        "var bytecode_ran = 42;",
        "data/bytecode_src.tjs",
        "data/bytecode.tjsb",
    );
    let bytes = std::fs::read(env.game_dir().unwrap().join(&compiled)).unwrap();
    // The writer emits the container's own tag.
    assert_eq!(&bytes[..8], b"TJS2100\0", "compiled bytecode tag");

    env.run(&format!("Scripts.execStorage({compiled:?});"));
    assert_eq!(env.eval_ok("bytecode_ran"), TjsValue::Integer(42));
}

/// A compiled storage runs once and its members outlive the call: the block's
/// top level registers its declarations on the same global object a text
/// script registers them on.
#[test]
fn a_compiled_script_declares_on_the_global_object() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let compiled = compile_fixture(
        &env,
        "function compiled_answer() { return 6 * 7; } var compiled_value = compiled_answer();",
        "data/decl_src.tjs",
        "data/decl.tjsb",
    );
    env.run(&format!("Scripts.execStorage({compiled:?});"));
    assert_eq!(env.eval_ok("compiled_value"), TjsValue::Integer(42));
    assert_eq!(env.eval_ok("compiled_answer()"), TjsValue::Integer(42));
}

/// A compiled storage that raises reports its failure with no source excerpt:
/// the container carries no text, so the diagnostic names the bytecode path
/// instead of dumping decoded nonsense.
#[test]
fn a_failing_compiled_script_logs_no_source_excerpt() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let compiled = compile_fixture(
        &env,
        "throw \"bytecode boom\";",
        "data/bytecode_boom_src.tjs",
        "data/bytecode_boom.tjsb",
    );
    let bytes = std::fs::read(env.game_dir().unwrap().join(&compiled)).unwrap();
    assert_eq!(&bytes[..8], b"TJS2100\0", "compiled bytecode tag");

    let (result, logs) = capture_logs(|| env.error(&format!("Scripts.execStorage({compiled:?})")));
    assert!(
        result.contains("script exception"),
        "the failure names the engine's message, not the value: {result}"
    );
    let failure = logs
        .iter()
        .find(|line| line.contains("script failure"))
        .unwrap_or_else(|| panic!("no failure diagnostic in {logs:?}"));
    assert!(failure.contains("precompiled bytecode"), "{failure}");
    assert!(failure.contains("no source to show"), "{failure}");
    assert!(!failure.contains("source lines"), "{failure}");
}

/// A storage without the compiled-script tag runs as text through the Rust
/// executor.
#[test]
fn exec_storage_still_runs_plain_text() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let dir = env.game_dir().unwrap();
    std::fs::write(dir.join("plain.tjs"), b"var text_path_ran = 7;").unwrap();
    env.run("Scripts.execStorage('plain.tjs');");
    assert_eq!(env.eval_ok("text_path_ran"), TjsValue::Integer(7));
}

/// A container whose constant pool's tag is not the one the layout puts there
/// is refused with the loader's own message, never decoded as text.
///
/// (`reference/cpp/core/tjs2/tjsByteCodeLoader.cpp:53-56`: the tag is checked
/// before the pool is read, and `tjsScriptCache.cpp:206-212` raises the
/// loader's one refusal for it.)
#[test]
fn corrupt_bytecode_is_refused_with_the_loaders_message() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let compiled = compile_fixture(
        &env,
        "var corrupt_probe = 1;",
        "data/corrupt_src.tjs",
        "data/corrupt.tjsb",
    );
    let path = env.game_dir().unwrap().join(&compiled);
    let mut bytes = std::fs::read(&path).unwrap();
    // Flip the DATA tag at offset 12 while keeping the `TJS2100` header: the
    // file's size is unchanged, so the loader reaches the pool's tag.
    bytes[12] ^= 0xFF;
    std::fs::write(&path, &bytes).unwrap();

    let message = env.error(&format!("Scripts.execStorage({compiled:?})"));
    assert!(message.contains(BYTECODE_BROKEN), "{message}");
    assert_eq!(
        env.eval_ok("typeof global.corrupt_probe"),
        TjsValue::String("undefined".to_string()),
        "nothing of the refused container ran"
    );
}

/// A container that was cut short is refused with the loader's own message:
/// the size it declares is not the size it has, so no section is read.
#[test]
fn truncated_bytecode_is_refused_with_the_loaders_message() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let compiled = compile_fixture(
        &env,
        "var trunc_probe = 1;",
        "data/trunc_src.tjs",
        "data/trunc.tjsb",
    );
    let path = env.game_dir().unwrap().join(&compiled);
    let mut bytes = std::fs::read(&path).unwrap();
    let declared = bytes.len();
    // Keep the header and cut the payload: the declared size no longer
    // matches the buffer, which the loader rejects before the data area.
    bytes.truncate(bytes.len() / 2);
    std::fs::write(&path, &bytes).unwrap();

    let message = env.error(&format!("Scripts.execStorage({compiled:?})"));
    assert!(message.contains(BYTECODE_BROKEN), "{message}");
    assert!(
        declared > bytes.len(),
        "the header declared more than the cut file holds"
    );
}

/// A file whose header looks like the container is handled as one and is not
/// run as text: the loader's refusal names the broken container, not the text
/// lexer.
#[test]
fn magic_prefixed_text_is_refused_as_bytecode_not_run_as_text() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let dir = env.game_dir().unwrap();
    // `TJS2100\0` (the container's tag, version included) followed by a
    // bogus declared size and text.
    let mut bytes = b"TJS2100\0".to_vec();
    bytes.extend_from_slice(&0x7fff_ffffu32.to_le_bytes());
    bytes.extend_from_slice(b"this is text, not bytecode, but it is long enough");
    std::fs::write(dir.join("fake.tjsb"), &bytes).unwrap();

    let message = env.error("Scripts.execStorage('fake.tjsb')");
    assert!(message.contains(BYTECODE_BROKEN), "{message}");
    assert!(
        !message.contains("syntax error"),
        "the bytes are not compiled to text: {message}"
    );
}

/// A magic-prefixed blob shorter than the container's fixed header is refused
/// as a broken container, not read as platform text.
#[test]
fn short_magic_prefixed_blob_is_refused_as_truncated() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let dir = env.game_dir().unwrap();
    for (name, bytes) in [
        ("head8.tjsb", b"TJS2100\0".to_vec()),
        ("head11.tjsb", b"TJS2100\0\x01\x02\x03".to_vec()),
        ("head19.tjsb", {
            let mut bytes = b"TJS2100\0".to_vec();
            bytes.extend_from_slice(&[0u8; 11]);
            bytes
        }),
    ] {
        std::fs::write(dir.join(name), &bytes).unwrap();
        let message = env.error(&format!("Scripts.execStorage({name:?})"));
        assert!(message.contains(BYTECODE_BROKEN), "{name}: {message}");
    }
}

#[test]
fn storage_backed_members_require_an_attached_storage() {
    let _lock = vm_lock();
    let env = Env::new();
    // Reference: the storage-backed members resolve through
    // `TVPExecuteStorage` and require a storage
    // (`reference/cpp/core/base/ScriptMgnIntf.cpp:1314-1383`).
    for expression in [
        "Scripts.execStorage('x.tjs')",
        "Scripts.evalStorage('x.tjs')",
        "Scripts.compileStorage('x.tjs', 'out.tjsb')",
    ] {
        let message = env.error(expression);
        assert!(
            message.contains("no storage"),
            "{expression:?} should report the missing storage, got: {message}"
        );
    }
}

#[test]
fn eval_storage_evaluates_an_expression_shaped_storage() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let dir = env.game_dir().expect("the temp game directory");
    // The KAG's save data is a `(const) %[...]` literal and the KAG reads it
    // back through `Scripts.evalStorage`
    // (`reference/cpp/core/base/ScriptMgnIntf.cpp:1348-1350`).
    std::fs::write(dir.join("datasc.ksd"), "(const) %[\"chSpeed\" => 30]\n")
        .expect("write the storage");
    let value = env.eval_ok("Scripts.evalStorage('datasc.ksd')");
    assert!(
        matches!(value, TjsValue::Object),
        "the evaluated storage should be the dictionary, got {value:?}"
    );
}

/// `evalStorage` runs an expression once. A text that compiles as an
/// expression and then raises has already run, so its failure is the
/// storage's failure; the script mode is only for a text that fails to
/// compile as an expression.
///
/// Reference: `TVPExecuteStorage` calls `EvalExpression` once for an
/// expression-shaped storage (`reference/cpp/core/base/ScriptMgnIntf.cpp:803-807`).
#[test]
fn eval_storage_does_not_run_a_failing_expression_twice() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let dir = env.game_dir().expect("the temp game directory");
    std::fs::write(
        dir.join("once.tjs"),
        "(global.eval_storage_runs = global.eval_storage_runs + 1) \\ 0",
    )
    .expect("write the storage");
    env.run("global.eval_storage_runs = 0;");
    let error = env.error("Scripts.evalStorage('once.tjs');");
    assert!(!error.is_empty(), "the expression must raise");
    assert_eq!(
        env.eval_ok("global.eval_storage_runs"),
        TjsValue::Integer(1),
        "the expression must have run exactly once"
    );
}

#[test]
fn eval_storage_runs_a_script_shaped_storage() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let dir = env.game_dir().expect("the temp game directory");
    // A game loads its own class definitions through the same member
    // (`reference/cpp/core/base/ScriptMgnIntf.cpp:713-729`). The TJS2's
    // expression mode compiles the text as `return <text>;`
    // (`reference/cpp/core/tjs2/tjsLex.cpp:1676-1681`), so a script-shaped
    // storage — a class or a function definition — is a grammar error there
    // and has to run as a script.
    std::fs::write(
        dir.join("macro_SliderLayer.tjs"),
        "class SKN_Slider { var value; }\n",
    )
    .expect("write the storage");
    env.eval_ok("Scripts.evalStorage('macro_SliderLayer.tjs')");
    // The later script is a compatibility script, so it runs through the Rust
    // executor that shares the global store the declaration wrote.
    assert_eq!(
        env.eval_ok("Scripts.eval('typeof SKN_Slider')"),
        TjsValue::String("Object".into())
    );
}

/// A storage that starts with the serialized-dictionary signature holds a
/// binary value, not TJS text: the loader answers the value, and both
/// storage entries hand it back.
///
/// Reference: `TVPExecuteStorage` tries `LoadByteCode` before reading text
/// (`reference/cpp/core/base/ScriptMgnIntf.cpp:711-760`), and that loader
/// reads a `KBAD100` body through `tTJSBinarySerializer`
/// (`reference/cpp/core/tjs2/tjs.cpp:512-557`).
#[test]
fn eval_and_exec_storage_answer_a_binary_dictionary() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let dir = env.game_dir().expect("the temp game directory");
    let mut bytes = b"KBAD100\0".to_vec();
    // one-entry fixed map: "x" => 42
    bytes.extend_from_slice(&[0x81, 0xA1, b'x', 0, 42]);
    std::fs::write(dir.join("ctxfontprefs.ksd"), &bytes).expect("write the storage");
    assert_eq!(
        env.eval_ok("(Scripts.evalStorage('ctxfontprefs.ksd')).x"),
        TjsValue::Integer(42)
    );
    assert_eq!(
        env.eval_ok("(Scripts.execStorage('ctxfontprefs.ksd')).x"),
        TjsValue::Integer(42)
    );
}

/// Add the `KBAD100\0` header to a binary structure body.
fn binary_bytes(body: &[u8]) -> Vec<u8> {
    let mut bytes = b"KBAD100\0".to_vec();
    bytes.extend_from_slice(body);
    bytes
}

/// Append a fixed-length UTF-16 text to a binary structure body.
fn push_binary_text(out: &mut Vec<u8>, text: &str) {
    let units: Vec<u16> = text.encode_utf16().collect();
    assert!(units.len() <= 31, "helper encodes short texts only");
    out.push(0xA0 + u8::try_from(units.len()).expect("short text length fits"));
    for unit in units {
        out.extend_from_slice(&unit.to_le_bytes());
    }
}

/// Encrypt text as the `FE FE 00` mode-0 container.
fn fefe_mode0(text: &str) -> Vec<u8> {
    let mut out = vec![0xFE, 0xFE, 0x00, 0xFF, 0xFE];
    for unit in text.encode_utf16() {
        let encrypted = if unit >= 0x20 {
            unit ^ (((unit & 0xfe) << 8) ^ 1)
        } else {
            unit
        };
        out.extend_from_slice(&encrypted.to_le_bytes());
    }
    out
}

/// A binary structure storage answers scalar roots, arrays, nested maps and
/// octets, and ignores bytes after the root value.
///
/// Reference: `LoadByteCode` reads a `KBAD100` body through
/// `tTJSBinarySerializer::Read` and returns its value before the text path
/// (`reference/cpp/core/tjs2/tjs.cpp:512-557`,
/// `reference/cpp/core/tjs2/tjsBinarySerializer.cpp:147-429`).
#[test]
fn storage_binary_structures_decode_scalars_and_containers() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let dir = env.game_dir().expect("the temp game directory");

    let mut nested = Vec::new();
    nested.push(0x8A);
    push_binary_text(&mut nested, "int");
    nested.push(42);
    push_binary_text(&mut nested, "neg");
    nested.extend_from_slice(&[0xD0, 0xFF]);
    push_binary_text(&mut nested, "real");
    nested.push(0xCB);
    nested.extend_from_slice(&1.5f64.to_le_bytes());
    push_binary_text(&mut nested, "text");
    push_binary_text(&mut nested, "hello");
    push_binary_text(&mut nested, "str8");
    nested.extend_from_slice(&[0xC4, 4]);
    for unit in "long".encode_utf16() {
        nested.extend_from_slice(&unit.to_le_bytes());
    }
    push_binary_text(&mut nested, "octet");
    nested.extend_from_slice(&[0xD6, 0x01, 0xFE]);
    push_binary_text(&mut nested, "array");
    nested.extend_from_slice(&[0x93, 1]);
    push_binary_text(&mut nested, "two");
    nested.push(0x81);
    push_binary_text(&mut nested, "k");
    nested.push(3);
    push_binary_text(&mut nested, "voidval");
    nested.push(0xC1);
    push_binary_text(&mut nested, "nullval");
    nested.push(0xC0);
    push_binary_text(&mut nested, "wide");
    nested.extend_from_slice(&[0xCD, 0x2C, 0x01]);

    let mut nested_file = binary_bytes(&nested);
    nested_file.extend_from_slice(&[0xDE, 0xAD]);
    std::fs::write(dir.join("nested.ksd"), &nested_file).expect("write nested binary");

    std::fs::write(dir.join("root_int.ksd"), binary_bytes(&[42])).expect("write int root");
    let mut real_root = binary_bytes(&[0xCB]);
    real_root.extend_from_slice(&1.5f64.to_le_bytes());
    std::fs::write(dir.join("root_real.ksd"), real_root).expect("write real root");
    let mut text_root = binary_bytes(&[]);
    push_binary_text(&mut text_root, "hi");
    std::fs::write(dir.join("root_text.ksd"), text_root).expect("write text root");
    std::fs::write(
        dir.join("root_octet.ksd"),
        binary_bytes(&[0xD6, 0x01, 0x02]),
    )
    .expect("write octet root");
    std::fs::write(dir.join("root_array.ksd"), binary_bytes(&[0x92, 1, 2]))
        .expect("write array root");
    std::fs::write(dir.join("root_null.ksd"), binary_bytes(&[0xC0])).expect("write null root");
    std::fs::write(dir.join("root_void.ksd"), binary_bytes(&[0xC1])).expect("write void root");

    env.run("global.bin_nested = Scripts.evalStorage('nested.ksd');");
    assert_eq!(env.eval_int("bin_nested.int"), 42);
    assert_eq!(env.eval_int("bin_nested.neg"), -1);
    assert_eq!(env.eval_ok("bin_nested.real"), TjsValue::Real(1.5));
    assert_eq!(
        env.eval_ok("bin_nested.text"),
        TjsValue::String("hello".into())
    );
    assert_eq!(
        env.eval_ok("bin_nested.str8"),
        TjsValue::String("long".into())
    );
    assert_eq!(env.eval_int("bin_nested.octet.length"), 2);
    assert_eq!(env.eval_int("bin_nested.array.count"), 3);
    assert_eq!(env.eval_int("bin_nested.array[0]"), 1);
    assert_eq!(
        env.eval_ok("bin_nested.array[1]"),
        TjsValue::String("two".into())
    );
    assert_eq!(env.eval_int("bin_nested.array[2].k"), 3);
    assert_eq!(
        env.eval_ok("typeof bin_nested.voidval"),
        TjsValue::String("void".into())
    );
    assert_eq!(env.eval_int("bin_nested.nullval === null"), 1);
    assert_eq!(env.eval_int("bin_nested.wide"), 300);
    assert_eq!(env.eval_int("(Scripts.execStorage('nested.ksd')).int"), 42);

    assert_eq!(
        env.eval_ok("Scripts.evalStorage('root_int.ksd')"),
        TjsValue::Integer(42)
    );
    assert_eq!(
        env.eval_ok("Scripts.evalStorage('root_real.ksd')"),
        TjsValue::Real(1.5)
    );
    assert_eq!(
        env.eval_ok("Scripts.evalStorage('root_text.ksd')"),
        TjsValue::String("hi".into())
    );
    assert_eq!(
        env.eval_ok("Scripts.evalStorage('root_octet.ksd')"),
        TjsValue::Octet(vec![0x01, 0x02])
    );
    assert_eq!(
        env.eval_ok("Scripts.evalStorage('root_void.ksd')"),
        TjsValue::Void
    );
    env.run("var bin_root_array = Scripts.evalStorage('root_array.ksd');");
    assert_eq!(env.eval_int("bin_root_array.count"), 2);
    assert_eq!(env.eval_int("bin_root_array[1]"), 2);
    env.run("var bin_root_null = Scripts.evalStorage('root_null.ksd');");
    assert_eq!(env.eval_int("bin_root_null === null"), 1);
}

/// Malformed or truncated binary structures raise the serializer's read error
/// rather than falling back to text.
///
/// Reference: `ReadBasicType`/`ReadArray`/`ReadDictionary` reject a short
/// body, an unknown tag and a non-text dictionary name with `TJSReadError`
/// (`reference/cpp/core/tjs2/tjsBinarySerializer.cpp:147-429`).
#[test]
fn malformed_binary_structures_are_read_errors() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let dir = env.game_dir().expect("the temp game directory");
    let cases = [
        ("empty.ksd", binary_bytes(&[])),
        ("truncated_text.ksd", binary_bytes(&[0xA3, b'A'])),
        ("unknown_tag.ksd", binary_bytes(&[0xC7])),
        ("non_text_name.ksd", binary_bytes(&[0x81, 0x2A, 0x01])),
        ("missing_value.ksd", binary_bytes(&[0x81, 0xA1, b'x', 0])),
        ("truncated_array.ksd", binary_bytes(&[0x92, 0x01])),
    ];
    for (name, bytes) in &cases {
        std::fs::write(dir.join(name), bytes).expect("write malformed binary");
    }
    for (name, _) in &cases {
        let message = env.error(&format!("Scripts.evalStorage({name:?})"));
        assert!(message.contains("Read error"), "{name}: {message}");
    }
    let message = env.error("Scripts.execStorage('unknown_tag.ksd')");
    assert!(message.contains("Read error"), "{message}");
}

/// The mode's `oN` byte offset applies before a container or text is
/// recognized, and an offset past the end is refused instead of clamped.
///
/// Reference: `TVPExecuteStorage` opens both the binary and the text stream
/// with the caller's mode (`reference/cpp/core/base/ScriptMgnIntf.cpp:716-724`,
/// `:783-785`), and `TVPCreateBinaryStreamForRead` / `tTVPTextReadStream`
/// seek to `parseModeNumber(mode, 'o', 255, 0)`
/// (`reference/cpp/core/base/BinaryStream.cpp:27-48`,
/// `reference/cpp/core/base/TextStream.cpp:72-78`).
#[test]
fn storage_mode_offset_applies_before_container_or_text_detection() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let dir = env.game_dir().expect("the temp game directory");
    std::fs::write(dir.join("prefix_text.tjs"), b"PREFIXreturn \"offset ok\";")
        .expect("write prefixed text");
    std::fs::write(dir.join("prefix_expr.tjs"), b"PREFIX6 * 7").expect("write prefixed expression");
    let mut offset_binary = b"JUNK".to_vec();
    offset_binary.extend_from_slice(&binary_bytes(&[0x81, 0xA1, b'x', 0, 42]));
    std::fs::write(dir.join("prefix_binary.ksd"), &offset_binary).expect("write prefixed binary");
    std::fs::write(
        dir.join("plain_binary.ksd"),
        binary_bytes(&[0x81, 0xA1, b'x', 0, 42]),
    )
    .expect("write plain binary");

    assert_eq!(
        env.eval_ok("Scripts.execStorage('prefix_text.tjs', 'o6')"),
        TjsValue::String("offset ok".into())
    );
    assert_eq!(
        env.eval_ok("Scripts.evalStorage('prefix_expr.tjs', 'o6')"),
        TjsValue::Integer(42)
    );
    assert_eq!(
        env.eval_ok("(Scripts.evalStorage('prefix_binary.ksd', 'o4')).x"),
        TjsValue::Integer(42)
    );
    assert_eq!(
        env.eval_ok("(Scripts.evalStorage('plain_binary.ksd', 'ox')).x"),
        TjsValue::Integer(42)
    );
    let malformed = env.error("Scripts.execStorage('prefix_text.tjs', 'ox')");
    assert!(malformed.contains("mode"), "{malformed}");

    let beyond = env.error("Scripts.execStorage('prefix_text.tjs', 'o99')");
    assert!(beyond.contains("offset 99"), "{beyond}");
    let huge = format!("o{}", "9".repeat(300));
    let too_large = env.error(&format!("Scripts.execStorage('prefix_text.tjs', {huge:?})"));
    assert!(too_large.contains("offset"), "{too_large}");
}

/// `evalStorage` passes the caller's result need to the evaluator, so a
/// resultless expression such as `swap` is allowed in a statement context and
/// raises only where the value is required.
///
/// Reference: the native member passes its `result` pointer to
/// `TVPExecuteStorage` (`reference/cpp/core/base/ScriptMgnIntf.cpp:1343-1350`),
/// which hands it to `EvalExpression`
/// (`reference/cpp/core/base/ScriptMgnIntf.cpp:803-808`); a bare statement
/// passes a null result pointer
/// (`reference/cpp/core/tjs2/tjsInterCodeExec.cpp:2124-2130`), and
/// `tTJSScriptCache::EvalExpression` compiles with
/// `MustReturnResult = result != nullptr`
/// (`reference/cpp/core/tjs2/tjsScriptCache.cpp:156-164`).
#[test]
fn eval_storage_honours_the_callers_result_need() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let dir = env.game_dir().expect("the temp game directory");
    std::fs::write(
        dir.join("swap.tjs"),
        b"swap_storage_left <-> swap_storage_right",
    )
    .expect("write swap expression");
    env.run(
        "global.swap_storage_left = 1; global.swap_storage_right = 2; \
         Scripts.evalStorage('swap.tjs');",
    );
    assert_eq!(env.eval_int("swap_storage_left"), 2);
    assert_eq!(env.eval_int("swap_storage_right"), 1);
    // Requiring the value refuses the resultless expression; the port's
    // script-shaped fallback then reports its own compile failure.
    let error = env.error("Scripts.evalStorage('swap.tjs')");
    assert!(!error.is_empty(), "the result-required call must raise");
}

/// `evalStorage` passes its context as `this` for an expression and for the
/// script-mode fallback, and a script-shaped storage still runs as a script.
///
/// Reference: `TVPExecuteStorage` forwards the context to both
/// `ExecScript` and `EvalExpression`
/// (`reference/cpp/core/base/ScriptMgnIntf.cpp:711-811`), and the native
/// member converts the third argument with `AsObjectNoAddRef`
/// (`reference/cpp/core/base/ScriptMgnIntf.cpp:1338-1350`).
#[test]
fn eval_storage_honours_context_for_expressions_and_script_fallback() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let dir = env.game_dir().expect("the temp game directory");
    std::fs::write(dir.join("ctx_expr.tjs"), b"this.base + 1").expect("write context expression");
    std::fs::write(
        dir.join("ctx_script.tjs"),
        b"var storage_ctx_declared = 1;\nthis.assigned = 9;\n",
    )
    .expect("write context script");
    env.run("var storage_eval_ctx = %[base: 4];");
    assert_eq!(
        env.eval_ok("Scripts.evalStorage('ctx_expr.tjs', '', storage_eval_ctx)"),
        TjsValue::Integer(5)
    );
    assert_eq!(
        env.eval_ok("Scripts.evalStorage('ctx_script.tjs', '', storage_eval_ctx)"),
        TjsValue::Void
    );
    assert_eq!(env.eval_int("storage_eval_ctx.assigned"), 9);
}

/// A compiled script storage runs through `evalStorage` as its compiled
/// top level, honors the context argument, and retains an object result.
///
/// Reference: `LoadByteCode` ignores the storage entry's expression flag and
/// executes the block's top level with the caller's context
/// (`reference/cpp/core/base/ScriptMgnIntf.cpp:711-744`,
/// `reference/cpp/core/tjs2/tjs.cpp:512-529`,
/// `reference/cpp/core/tjs2/tjsScriptCache.cpp:199-212`); the header check
/// reads from the mode offset, then the container is loaded from position 0
/// (`reference/cpp/core/tjs2/tjs.cpp:517-527`).
#[test]
fn bytecode_storage_paths_honour_entry_flags_and_context() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let dir = env.game_dir().expect("the temp game directory");

    let script_bytecode = compile_flagged(
        &env,
        "var bytecode_eval_ran = 11;",
        "data/bc_eval_src.tjs",
        "data/bc_eval.tjsb",
        true,
        false,
    )
    .expect("script bytecode compiles");
    assert_eq!(
        env.eval_ok(&format!("Scripts.evalStorage({script_bytecode:?})")),
        TjsValue::Void
    );
    assert_eq!(env.eval_int("bytecode_eval_ran"), 11);

    let script_bytes = std::fs::read(dir.join(&script_bytecode)).expect("read compiled script");
    let mut prefixed_bytecode = b"PREFIX".to_vec();
    prefixed_bytecode.extend_from_slice(&script_bytes);
    std::fs::write(dir.join("data/bc_prefixed.tjsb"), prefixed_bytecode)
        .expect("write prefixed bytecode");
    let error = env.error("Scripts.execStorage('data/bc_prefixed.tjsb', 'o6')");
    assert!(error.contains("Bytecode read error"), "{error}");

    let expression_bytecode = compile_flagged(
        &env,
        "%[answer: 42]",
        "data/bc_expr_src.tjs",
        "data/bc_expr.tjsb",
        true,
        true,
    )
    .expect("expression bytecode compiles");
    env.run(&format!(
        "global.bc_expr_result = Scripts.evalStorage({expression_bytecode:?});"
    ));
    assert_eq!(env.eval_int("bc_expr_result.answer"), 42);

    let context_bytecode = compile_flagged(
        &env,
        "this.bytecode_ctx = 21;",
        "data/bc_ctx_src.tjs",
        "data/bc_ctx.tjsb",
        true,
        false,
    )
    .expect("context bytecode compiles");
    env.run("var bc_store_ctx = %[];");
    env.run(&format!(
        "Scripts.execStorage({context_bytecode:?}, '', bc_store_ctx);"
    ));
    assert_eq!(env.eval_int("bc_store_ctx.bytecode_ctx"), 21);
}

/// `compileStorage` reads its source through the storage text decoder, so a
/// `FE FE` container or a UTF-16 byte-order mark compiles like plain text.
///
/// Reference: `TVPCompileStorage` opens the source with
/// `TVPCreateTextStreamForRead(place, "")`
/// (`reference/cpp/core/base/ScriptMgnIntf.cpp:813-837`), whose decoder
/// handles the `FE FE` container and a byte-order mark
/// (`reference/cpp/core/base/TextStream.cpp:72-140`).
#[test]
fn compile_storage_decodes_container_and_bom_sources_as_text() {
    let _lock = vm_lock();
    let env = common::Env::with_storage();
    let dir = env.game_dir().expect("the temp game directory");
    std::fs::create_dir_all(dir.join("data")).expect("create data dir");
    std::fs::write(dir.join("data/fefe_src.tjs"), fefe_mode0("return 6 * 7;"))
        .expect("write cipher source");
    let mut utf16 = vec![0xFF, 0xFE];
    utf16.extend("return 8 * 9;".encode_utf16().flat_map(u16::to_le_bytes));
    std::fs::write(dir.join("data/utf16_src.tjs"), utf16).expect("write utf16 source");
    for (source, compiled) in [
        ("data/fefe_src.tjs", "data/fefe.tjsb"),
        ("data/utf16_src.tjs", "data/utf16.tjsb"),
    ] {
        let output = dir.join(compiled);
        env.run(&format!(
            "Scripts.compileStorage({source:?}, {:?});",
            output.to_string_lossy()
        ));
        assert!(output.is_file(), "compileStorage did not write {compiled}");
    }
    assert_eq!(
        env.eval_ok("Scripts.execStorage('data/fefe.tjsb')"),
        TjsValue::Integer(42)
    );
    assert_eq!(
        env.eval_ok("Scripts.execStorage('data/utf16.tjsb')"),
        TjsValue::Integer(72)
    );
}

#[test]
fn missing_arguments_are_reported() {
    let _lock = vm_lock();
    let env = Env::new();
    // Reference: each native returns `TJS_E_BADPARAMCOUNT` when a required
    // argument is missing (`reference/cpp/core/base/ScriptMgnIntf.cpp:1314-1535`).
    for expression in [
        "Scripts.exec()",
        "Scripts.eval()",
        "Scripts.execStorage()",
        "Scripts.compileStorage()",
        "Scripts.setCallMissing()",
    ] {
        let message = env.error(expression);
        assert!(
            message.contains("requires"),
            "{expression:?} should report a missing argument, got: {message}"
        );
    }
}
