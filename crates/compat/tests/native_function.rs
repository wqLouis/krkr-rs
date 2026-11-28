//! A Rust function installed into the engine is a callable value.
//!
//! The engine's own code calls members of native classes, so a script function
//! stored on one has to survive the crossing as a function object, not as a
//! dictionary that cannot be invoked. This is the shape the game's
//! `Window.tjs` uses when it installs its `add` hook on the engine's `Layer`
//! class and the engine's construction path calls it.

mod common;

use common::{Env, vm_lock};

/// A function a Rust-side script installed on a native class member is called
/// by the engine's own script.
///
/// Reference: a call evaluates the callee and invokes its default member
/// (`reference/cpp/core/tjs2/tjsInterCodeExec.cpp:2119`, `CallFunction`),
/// whether the callee is a script closure or a native function object.
#[test]
fn a_script_function_on_a_native_class_member_is_callable_from_the_engine() {
    let _lock = vm_lock();
    let env = Env::new();

    env.run(
        "var twice = Scripts.eval('(function(v) { return v * 2; })'); \
         Layer.twice = twice;",
    );

    assert_eq!(
        env.eval_int("Layer.twice(21)"),
        42,
        "the engine calls the Rust function installed on its Layer class"
    );
}

/// A class a Rust-side script declared on a native class member is
/// constructible by the engine's own script.
///
/// Reference: `new` reaches the callee's `CreateNew` and answers the object it
/// made (`reference/cpp/core/tjs2/tjsInterCodeExec.cpp:2126`), and a class
/// context's construction runs its code in the new object before its
/// constructor (`reference/cpp/core/tjs2/tjsInterCodeExec.cpp:2917`).
#[test]
fn a_rust_class_on_a_native_class_member_is_constructible_from_the_engine() {
    let _lock = vm_lock();
    let env = Env::new();

    env.run(
        "Scripts.exec('class EngineMadeClass { \
             function EngineMadeClass(v) { this.value = v; } \
         }'); \
         Layer.EngineMadeClass = global.EngineMadeClass;",
    );
    env.run("var made = new Layer.EngineMadeClass(7);");

    assert_eq!(
        env.eval_int("made.value"),
        7,
        "the engine constructs the Rust class stored on its Layer class"
    );
}
