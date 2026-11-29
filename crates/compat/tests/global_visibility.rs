//! `Scripts.exec` / `Scripts.eval` write to the engine's global scope, and
//! `Env::eval` sees the value.
//!
//! The scripting entries run the Rust executor in the compatibility surface's
//! one scope (`compat::natives::scripts`); that scope's global object asks the
//! engine's global object as its fallback source. An object the Rust object
//! model owns is published behind an engine dictionary anchor, so the engine's
//! own code reads the name the script wrote instead of a store beside it.
//!
//! The reference lines sit above the assertion they pin. The first assertion of
//! each case records what the engine itself answers for the same text.

mod common;

use common::{Env, vm_lock};
use tjs::TjsValue;

/// A dictionary the Rust executor leaves at the top level is the engine's
/// global member, `imageTagLayerType`'s shape included.
///
/// reference/krkr2/cpp/core/base/ScriptMgnIntf.cpp:1385-1438 — `Scripts.exec`
/// runs the text in the global scope;
/// reference/krkr2/cpp/core/tjs2/tjs.cpp:178-190 — a top-level declaration is a
/// member of the global object;
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1352-1398 — a write stores the
/// value in the member it names.
#[test]
fn scripts_exec_publishes_a_dictionary_to_the_engine() {
    let _lock = vm_lock();
    let env = Env::new();
    // the engine's own answer for the same shape
    env.run_cpp("var plain = %[a: %[b: 3]];");
    assert_eq!(
        env.eval_int("plain.a.b"),
        3,
        "the engine's own dictionary literal reads back"
    );

    env.run("Scripts.exec('var d = %[a: %[b: 3]];');");
    assert_eq!(
        env.eval_int("d.a.b"),
        3,
        "the engine reads the dictionary the Rust executor created"
    );

    // the reported defect's shape: a top-level script replaces an existing
    // global dictionary, and the engine's own code reads the new one
    env.run("Scripts.exec('plain = %[alpha: %[type: 99]];');");
    assert_eq!(
        env.eval_int("plain.alpha.type"),
        99,
        "the engine reads the dictionary written over the engine's own"
    );
}

/// An array and a function value the Rust executor leaves at the top level are
/// the engine's global members too.
///
/// reference/krkr2/cpp/core/base/ScriptMgnIntf.cpp:1385-1438 — `Scripts.exec`
/// runs the text in the global scope;
/// reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.cpp:886-949 — a declared
/// function is registered on the object that holds it.
#[test]
fn scripts_exec_publishes_an_array_and_a_function_to_the_engine() {
    let _lock = vm_lock();
    let env = Env::new();
    env.run("Scripts.exec('var a = [10, 20]; function next(x) { return x + 1; }');");
    assert_eq!(
        env.eval_int("a[1]"),
        20,
        "the engine reads the array the Rust executor created"
    );
    match env.eval_ok("typeof next") {
        TjsValue::String(kind) => assert_eq!(
            kind, "Object",
            "the engine reads the function value the Rust executor created"
        ),
        other => panic!("typeof next answered {other:?}"),
    }
    assert_eq!(
        env.eval_int("Scripts.eval('next(41)')"),
        42,
        "the Rust executor calls the function through the engine anchor"
    );
}

/// A value written by `Env::eval` is read by `Scripts.eval`, and the reverse.
///
/// reference/krkr2/cpp/core/base/ScriptMgnIntf.cpp:1385-1438 — both scripting
/// entries run in the global scope;
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1276-1311 — a read answers the
/// member the object holds.
#[test]
fn the_two_script_entries_share_the_global_scope() {
    let _lock = vm_lock();
    let env = Env::new();
    env.run_cpp("var fromEngine = %[x: 9];");
    assert_eq!(
        env.eval_int("Scripts.eval('fromEngine.x')"),
        9,
        "Scripts.eval reads the value Env::eval created"
    );
    env.run("Scripts.exec('var fromRust = %[x: 11];');");
    assert_eq!(
        env.eval_int("fromRust.x"),
        11,
        "Env::eval reads the value Scripts.exec created"
    );
}

/// A value written from a context object inside a call is still there after the
/// call returns, for both the engine and the Rust executor.
///
/// reference/krkr2/cpp/core/base/ScriptMgnIntf.cpp:1385-1438 — the fourth
/// argument is the evaluation's `this`;
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1352-1398 — the write is the
/// receiver's member.
#[test]
fn a_context_write_outlives_the_call() {
    let _lock = vm_lock();
    let env = Env::new();
    env.run_cpp("var c = %[x: 5];");
    env.run("Scripts.exec('this.d = %[y: 7];', '', 0, c);");
    assert_eq!(
        env.eval_int("c.d.y"),
        7,
        "the engine reads the receiver's member after the call"
    );
    assert_eq!(
        env.eval_int("Scripts.eval('this.d.y', '', 0, c)"),
        7,
        "the Rust executor reads the same member after the call"
    );
}

/// A method reference is an argument an engine constructor can take, the same
/// way a global function is.
///
/// reference/krkr2/cpp/core/base/ScriptMgnIntf.cpp:1385-1438 — `Scripts.exec`
/// runs the text in the global scope;
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1276-1311 — a method read answers
/// the member's function value;
/// reference/krkr2/cpp/core/base/EventIntf.h:208-237 — the trigger's action is
/// the value its constructor receives.
#[test]
fn a_method_reference_crosses_as_an_async_trigger_argument() {
    let _lock = vm_lock();
    let env = Env::new();
    // the engine's own answer for the same construction
    env.run_cpp(
        "class D { function onCleaning() { } } var d = new D(); \
         var t = new AsyncTrigger(d.onCleaning, '');",
    );
    assert_eq!(
        env.eval_int("typeof t === 'Object' ? 1 : 0"),
        1,
        "the engine builds the trigger from its own method reference"
    );

    env.run(
        "Scripts.exec('class D2 { function onCleaning() { } } var d2 = new D2(); \
         var t2 = new AsyncTrigger(d2.onCleaning, \"\");');",
    );
    assert_eq!(
        env.eval_int("typeof t2 === 'Object' ? 1 : 0"),
        1,
        "the engine constructor takes the method reference the Rust executor passes"
    );
}
