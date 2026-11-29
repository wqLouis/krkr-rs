//! Which side owns a global name, and what the other side reads.
//!
//! The engine's global object and the scope's global object are two objects,
//! so a name belongs to exactly one of them: a name a Rust-run script creates
//! is the scope's, and the engine's copy is a projection of it; a name the
//! engine creates stays the engine's. What each side writes, the other side
//! reads — including the case the projection alone cannot cover, an engine
//! write over a name the scope owns.
//!
//! # Where the expectations come from
//!
//! Each case drives the real surfaces: the Rust executor through
//! [`run_with_members`], the engine's own machine through [`Tjs2Engine::eval`]
//! and [`Tjs2Engine::exec_script_cpp`]. The reference lines sit above the assertion
//! they pin.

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
        "global_owner",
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

/// The integer the engine evaluates `expression` to.
fn engine_int(engine: &Tjs2Engine, expression: &str) -> i64 {
    match engine.eval(expression, "global_owner") {
        Ok(TjsValue::Integer(value)) => value,
        Ok(other) => panic!("the engine answered {other:?} for {expression}"),
        Err(error) => panic!("the engine failed on {expression}: {error}"),
    }
}

/// The text the engine evaluates `expression` to.
fn engine_text(engine: &Tjs2Engine, expression: &str) -> String {
    match engine.eval(expression, "global_owner") {
        Ok(TjsValue::String(value)) => value,
        Ok(other) => panic!("the engine answered {other:?} for {expression}"),
        Err(error) => panic!("the engine failed on {expression}: {error}"),
    }
}

/// A name the scope owns is written through to the engine, and an engine write
/// over it is the value the scope reads next.
///
/// reference/krkr2/cpp/core/tjs2/tjs.cpp:178-190 — the global object holds the
/// names its scripts declare;
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1352-1398 — a write stores the
/// value in the member it names;
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1276-1311 — a read answers the
/// member the object holds.
#[test]
fn an_engine_write_reaches_a_member_the_scope_owns() {
    let _lock = vm_lock();
    let engine = engine();
    let globals = global_members();
    run_scope(&engine, &globals, "var shared = 1;");
    assert_eq!(
        engine_int(&engine, "shared"),
        1,
        "the engine reads the value the scope projected"
    );

    engine
        .exec_script_cpp("shared = 2;", "global_owner")
        .expect("the engine writes the name");
    assert_eq!(
        integer(run_scope(&engine, &globals, "return shared;")),
        2,
        "the scope reads the value the engine stored over its own"
    );
    assert_eq!(
        integer(run_scope(&engine, &globals, "return shared;")),
        2,
        "the adopted value is the one the scope answers afterwards"
    );

    // a second engine write is seen again: the scope does not keep the first
    // adopted value for the life of the member
    engine
        .exec_script_cpp("shared = 3;", "global_owner")
        .expect("the engine writes the name again");
    assert_eq!(
        integer(run_scope(&engine, &globals, "return shared;")),
        3,
        "the scope reads the second engine write"
    );
    assert_eq!(
        engine_int(&engine, "shared"),
        3,
        "the engine still holds the value the scope read"
    );
}

/// A name the engine owns is read through the engine and written through it,
/// so the engine's own code never reads a copy the scope kept.
///
/// reference/krkr2/cpp/core/tjs2/tjs.cpp:178-190 — the global object holds the
/// names its scripts declare;
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1352-1398 — a write reaches the
/// member the object holds;
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1276-1311 — a read answers that
/// member.
#[test]
fn a_scope_write_reaches_a_member_the_engine_owns() {
    let _lock = vm_lock();
    let engine = engine();
    let globals = global_members();
    engine
        .exec_script_cpp("var mine = %[x: 1];", "global_owner")
        .expect("the engine creates the name");
    assert_eq!(
        integer(run_scope(&engine, &globals, "return mine.x;")),
        1,
        "the scope reads the engine's member"
    );

    run_scope(&engine, &globals, "mine = %[x: 2];");
    assert_eq!(
        engine_int(&engine, "mine.x"),
        2,
        "the engine reads the value the scope wrote over its member"
    );
    assert_eq!(
        integer(run_scope(&engine, &globals, "return mine.x;")),
        2,
        "the scope reads the value it wrote"
    );

    // the engine's delete removes the name both sides read, so the scope keeps
    // no copy that would answer the value the engine dropped
    engine
        .exec_script_cpp("delete global.mine;", "global_owner")
        .expect("the engine deletes the name");
    assert_eq!(
        engine_text(&engine, "typeof global.mine"),
        "undefined",
        "the engine's member is gone"
    );
    assert_eq!(
        engine_text(&engine, "typeof this.mine"),
        "undefined",
        "the scope answers no copy of the deleted name"
    );
}

/// A global that holds a function is the same function value on both sides: the
/// engine's own machine calls it, and the Rust executor calls it.
///
/// reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2173-2188 — a call runs
/// the value the member reached;
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1276-1311 — a read answers the
/// member's function value;
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1352-1398 — a write stores the
/// value in the member it names.
#[test]
fn a_global_function_is_called_from_both_sides() {
    let _lock = vm_lock();
    let engine = engine();
    let globals = global_members();
    engine
        .exec_script_cpp("function double(x) { return x * 2; }", "global_owner")
        .expect("the engine declares the function");
    assert_eq!(
        engine_int(&engine, "double(21)"),
        42,
        "the engine calls its own function value"
    );
    assert_eq!(
        integer(run_scope(&engine, &globals, "return double(21);")),
        42,
        "the scope calls the engine's function value through the bridge"
    );

    // the scope replaces the name with a function of its own: the engine reads
    // the value the scope declared, and the scope calls it
    run_scope(&engine, &globals, "function triple(x) { return x * 3; }");
    assert_eq!(
        engine_text(&engine, "typeof triple"),
        "Object",
        "the engine reads the function value the scope declared"
    );
    assert_eq!(
        integer(run_scope(&engine, &globals, "return triple(2);")),
        6,
        "the scope calls the function value it declared"
    );
}
