//! A value a Rust-executed script writes at the top level is the engine's.
//!
//! The scope's global object owns its members and asks the engine's global
//! object as one source, so a write of an ordinary name crosses into the
//! engine ([`tjs::vm::runtime::global`]). An object the Rust object model owns
//! has no engine id, so the write publishes it behind an engine dictionary
//! anchor instead of keeping it beside the engine; the engine's own code then
//! reads the same name the scope reads.
//!
//! # Where the expectations come from
//!
//! Each case first records the engine's own answer for the same text, then runs
//! the text on the Rust executor and asks the engine what it sees. The reference
//! lines sit above the assertion they pin; the engine answer is the oracle for
//! the value, not a reading of the C++.

use std::rc::Rc;
use std::sync::{Mutex, MutexGuard};

use tjs::Tjs2Engine;
use tjs::TjsValue;
use tjs::vm::runtime::bridge::{SharedGlobals, global_members};
use tjs::vm::runtime::engine::run_with_members;
use tjs::vm::runtime::variant::Variant;

/// The C++ TJS2 VM is single-threaded; serialize the tests.
static VM_LOCK: Mutex<()> = Mutex::new(());

fn vm_lock() -> MutexGuard<'static, ()> {
    VM_LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn engine() -> Rc<Tjs2Engine> {
    Rc::new(Tjs2Engine::new().expect("the engine starts"))
}

/// Runs one script in `globals`'s scope, answering the value it produced.
fn run_scope(engine: &Rc<Tjs2Engine>, globals: &SharedGlobals, script: &str) -> Variant {
    run_with_members(
        Rc::clone(engine),
        script,
        "global_anchor",
        Rc::clone(globals),
    )
    .unwrap_or_else(|failure| {
        panic!(
            "the script did not run: {} — {}\n{script}",
            failure.diagnostic(),
            failure.message()
        )
    })
}

/// The integer a script value holds.
fn integer(value: Variant) -> i64 {
    match value {
        Variant::Integer(value) => value,
        other => panic!("the answer is not an integer: {other:?}"),
    }
}

/// The text a script value holds.
fn text(value: Variant) -> String {
    match value {
        Variant::String(value) => value.to_string(),
        other => panic!("the answer is not a text: {other:?}"),
    }
}

/// The integer the engine evaluates `expression` to.
fn engine_int(engine: &Tjs2Engine, expression: &str) -> i64 {
    match engine.eval(expression, "global_anchor") {
        Ok(TjsValue::Integer(value)) => value,
        Ok(other) => panic!("the engine answered {other:?} for {expression}"),
        Err(error) => panic!("the engine failed on {expression}: {error}"),
    }
}

/// The text the engine evaluates `expression` to.
fn engine_text(engine: &Tjs2Engine, expression: &str) -> String {
    match engine.eval(expression, "global_anchor") {
        Ok(TjsValue::String(value)) => value,
        Ok(other) => panic!("the engine answered {other:?} for {expression}"),
        Err(error) => panic!("the engine failed on {expression}: {error}"),
    }
}

/// A dictionary literal a Rust-executed script leaves at the top level is read
/// by the engine's own code, nested members included.
///
/// reference/krkr2/cpp/core/tjs2/tjs.cpp:178-190 — the global object is where a
/// top-level declaration puts the name;
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1352-1398 — a write with the
/// ensuring flag creates the member and stores the value;
/// reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.cpp:2049-2056 — a top-level
/// `var` names the global object's member.
#[test]
fn a_top_level_dictionary_is_read_by_the_engine() {
    let _lock = vm_lock();
    // the engine's own answer for the same text
    {
        let engine = engine();
        engine
            .exec_script_cpp("var d = %[a: %[b: 3]];", "global_anchor")
            .expect("the engine runs its own script");
        assert_eq!(
            engine_int(&engine, "d.a.b"),
            3,
            "the engine's own dictionary literal reads back"
        );
    }

    // the same text on the Rust executor publishes the dictionary to the engine
    let engine = engine();
    let globals = global_members();
    run_scope(&engine, &globals, "var d = %[a: %[b: 3]];");
    assert_eq!(
        engine_int(&engine, "d.a.b"),
        3,
        "the engine reads the dictionary a Rust-executed script created"
    );
    assert_eq!(
        integer(run_scope(&engine, &globals, "return d.a.b;")),
        3,
        "the scope reads its own dictionary through the engine member"
    );
}

/// An array literal and a function value a Rust-executed script leaves at the
/// top level are read by the engine, and the function is still callable by the
/// Rust executor.
///
/// reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.cpp:886-949 — a declared
/// function is registered on the object that holds it, which at the top level is
/// the global object;
/// reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2186-2192 — a call of the
/// function value runs its code.
#[test]
fn a_top_level_array_and_function_are_read_by_the_engine() {
    let _lock = vm_lock();
    // the engine's own answers for the same text
    {
        let engine = engine();
        engine
            .exec_script_cpp(
                "var a = [10, 20]; function next(x) { return x + 1; }",
                "global_anchor",
            )
            .expect("the engine runs its own script");
        assert_eq!(
            engine_int(&engine, "a[1]"),
            20,
            "the engine's own array literal reads back"
        );
        assert_eq!(
            engine_int(&engine, "next(41)"),
            42,
            "the engine's own function value runs"
        );
    }

    // the same text on the Rust executor
    let engine = engine();
    let globals = global_members();
    run_scope(
        &engine,
        &globals,
        "var a = [10, 20]; function next(x) { return x + 1; }",
    );
    assert_eq!(
        engine_int(&engine, "a[1]"),
        20,
        "the engine reads the array a Rust-executed script created"
    );
    assert_eq!(
        engine_text(&engine, "typeof next"),
        "Object",
        "the engine reads the function value a Rust-executed script created"
    );
    assert_eq!(
        integer(run_scope(&engine, &globals, "return next(41);")),
        42,
        "the Rust executor calls the function through the engine anchor"
    );
}

/// The two directions read the same name: a value the engine wrote is the
/// scope's, and a value the scope wrote is the engine's.
///
/// reference/krkr2/cpp/core/tjs2/tjs.cpp:178-190 — the engine sets the names its
/// scripts read on the global object itself;
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1276-1311 — a read answers the
/// member the object holds.
#[test]
fn a_name_written_on_either_side_is_read_on_the_other() {
    let _lock = vm_lock();
    let engine = engine();
    let globals = global_members();
    engine
        .exec_script_cpp("var fromEngine = %[x: 9];", "global_anchor")
        .expect("the engine writes its own value");
    assert_eq!(
        integer(run_scope(&engine, &globals, "return fromEngine.x;")),
        9,
        "the scope reads the engine's value"
    );
    run_scope(&engine, &globals, "var fromRust = %[x: 11];");
    assert_eq!(
        engine_int(&engine, "fromRust.x"),
        11,
        "the engine reads the scope's value"
    );
    assert_eq!(
        integer(run_scope(&engine, &globals, "return fromRust.x;")),
        11,
        "the scope reads its own value back through the engine"
    );
}

/// A write replaces the value the engine holds: the scope does not keep a copy
/// that would answer the old value.
///
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1352-1398 — a write on an object
/// stores the value in the member it names;
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1537-1571 — a delete removes the
/// member it names.
#[test]
fn a_second_write_replaces_the_engines_value() {
    let _lock = vm_lock();
    let engine = engine();
    let globals = global_members();
    run_scope(&engine, &globals, "var d = %[x: 1];");
    assert_eq!(engine_int(&engine, "d.x"), 1);
    run_scope(&engine, &globals, "d = %[x: 2];");
    assert_eq!(
        engine_int(&engine, "d.x"),
        2,
        "the engine sees the value the second write stored"
    );
    assert_eq!(
        integer(run_scope(&engine, &globals, "return d.x;")),
        2,
        "the scope sees the same value"
    );

    // the engine's delete removes the only copy, so the scope does not answer
    // a value from a store beside it
    engine
        .exec_script_cpp("delete global.d;", "global_anchor")
        .expect("the engine deletes the name");
    assert_eq!(
        text(run_scope(&engine, &globals, "return typeof this.d;")),
        "undefined",
        "the scope does not hold a second copy of the engine's member"
    );
}

/// A method on an instance the Rust executor owns is reached through the
/// instance's anchor and still runs its code.
///
/// reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2117-2131 — a named call
/// looks the member up and calls the value it reached;
/// reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2186-2192 — a call of the
/// function value runs its code.
#[test]
fn a_method_on_a_rust_instance_is_called() {
    let _lock = vm_lock();
    let script = "class C { function m() { return 1; } } var c = new C();";
    {
        let engine = engine();
        engine
            .exec_script_cpp(script, "global_anchor")
            .expect("the engine runs its own class");
        assert_eq!(
            engine_int(&engine, "c.m()"),
            1,
            "the engine calls the instance method it made"
        );
    }

    let engine = engine();
    let globals = global_members();
    run_scope(&engine, &globals, script);
    assert_eq!(
        integer(run_scope(&engine, &globals, "return c.m();")),
        1,
        "the Rust executor calls the method through the instance's anchor"
    );
}

/// A method reference crosses as an argument to an engine call, and the anchor
/// it is stored as recovers the function when it is read back.
///
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1276-1311 — a method read answers
/// the member's function value;
/// reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2117-2131 — the call
/// hands that value to the member it calls.
#[test]
fn a_method_reference_crosses_as_an_argument() {
    let _lock = vm_lock();
    let script = "class D { function onCleaning() { return 7; } } \
                  var d = new D(); var a = new Array(); a.add(d.onCleaning);";
    {
        let engine = engine();
        engine
            .exec_script_cpp(script, "global_anchor")
            .expect("the engine runs its own class");
        assert_eq!(
            engine_int(&engine, "a[0]()"),
            7,
            "the engine calls the method reference it stored"
        );
    }

    let engine = engine();
    let globals = global_members();
    run_scope(&engine, &globals, script);
    assert_eq!(
        engine_text(&engine, "typeof a[0]"),
        "Object",
        "the engine reads the argument the Rust executor passed"
    );
    assert_eq!(
        integer(run_scope(&engine, &globals, "return a[0]();")),
        7,
        "the anchor read back from the engine recovers the method value"
    );
}
