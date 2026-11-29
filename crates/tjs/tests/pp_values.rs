//! The conditional-compilation values outlive one compilation.
//!
//! `@set` writes a value the next script's `@if` reads: the engine keeps the
//! values on the VM, not in the analyser
//! (`reference/cpp/core/tjs2/bison/tjspp.y:91`, where `@set` calls
//! `SetPPValue`, and `:113`, where `@if` calls `GetPPValue`;
//! `reference/cpp/core/tjs2/tjs.cpp:482-488`). The engine's answer is recorded
//! first; the Rust executor must answer the same.

use std::rc::Rc;
use std::sync::{Mutex, MutexGuard};

use tjs::Tjs2Engine;
use tjs::TjsValue;
use tjs::vm::runtime::bridge::global_members;
use tjs::vm::runtime::engine::run_with_members;
use tjs::vm::runtime::variant::Variant;

/// The C++ TJS2 VM is single-threaded; serialize the tests.
static VM_LOCK: Mutex<()> = Mutex::new(());

fn vm_lock() -> MutexGuard<'static, ()> {
    VM_LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// The first compilation: a value the second one reads.
const SET: &str = "@set(marker=1)";

/// The second compilation: the value, through both spellings of the test.
const PROBE: &str = r#"
@if(marker)
return "set";
@endif
@if(!marker)
return "clear";
@endif
return "none";
"#;

/// The text the engine answers for `script`.
fn engine_text(engine: &Tjs2Engine, script: &str) -> String {
    match engine
        .exec_script_cpp(script, "pp_values_engine")
        .unwrap_or_else(|error| panic!("the engine failed: {error}"))
    {
        TjsValue::String(text) => text,
        other => panic!("the engine answered {other:?}, expected a text"),
    }
}

/// The text the Rust executor answers for `script` on `engine`.
fn rust_text(engine: &Rc<Tjs2Engine>, script: &str) -> String {
    match run_with_members(
        Rc::clone(engine),
        script,
        "pp_values_rust",
        global_members(),
    )
    .unwrap_or_else(|failure| panic!("the Rust executor failed: {}", failure.diagnostic()))
    {
        Variant::String(text) => text.to_string(),
        other => panic!("the Rust executor answered {other:?}, expected a text"),
    }
}

/// A value `@set` wrote in one compilation is read by the next, and a name
/// nobody set stays zero.
#[test]
fn a_set_value_is_visible_to_the_next_compilation() {
    let _lock = vm_lock();

    // the engine's own answer: the probe is clear before the set, set after it
    {
        let engine = Tjs2Engine::new().expect("the engine starts");
        assert_eq!(engine_text(&engine, PROBE), "clear");
        engine
            .exec_script_cpp(SET, "pp_values_engine")
            .expect("the engine runs the set");
        assert_eq!(engine_text(&engine, PROBE), "set");
    }

    // the same text on the Rust executor, across two compilations and two
    // separate global scopes: the values belong to the VM, not to a compile
    let engine = Rc::new(Tjs2Engine::new().expect("the engine starts"));
    assert_eq!(rust_text(&engine, PROBE), "clear");
    run_with_members(Rc::clone(&engine), SET, "pp_values_rust", global_members())
        .unwrap_or_else(|failure| panic!("the Rust set failed: {}", failure.diagnostic()));
    assert_eq!(rust_text(&engine, PROBE), "set");
}
