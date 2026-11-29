//! A global member that holds a closure keeps the receiver the closure carries
//! when a later script reads it.
//!
//! A closure is an object and a receiver; the engine stores both in the value
//! (`reference/krkr2/cpp/core/tjs2/tjsVariant.h:179-199`, `tTJSVariantClosure`)
//! and a member read answers the stored value
//! (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1276-1311`,
//! `tTJSCustomObject::PropGet`). The receiver is what a property's getter runs
//! on, so the `require` a getter calls is the class instance's member.
//!
//! The engine's answer is recorded first, and the Rust executor must answer the
//! same when the property is read from a second script.

use std::rc::Rc;
use std::sync::{Mutex, MutexGuard};

use tjs::vm::runtime::bridge::global_members;
use tjs::vm::runtime::engine::run_with_members;
use tjs::vm::runtime::variant::Variant;
use tjs::{Tjs2Engine, TjsValue};

/// The C++ TJS2 VM is single-threaded; serialize the tests.
static VM_LOCK: Mutex<()> = Mutex::new(());

fn vm_lock() -> MutexGuard<'static, ()> {
    VM_LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Defines the class, makes a property bound to its instance, and stores the
/// property in a global member.
const DEFINE: &str = r#"
class C {
    function require(x) { return "required:" + x; }
    function make(context = this) {
        var unnamed = %[];
        var text = @"property _ { getter { return require('pad'); } }";
        (function (body) { body!; } incontextof unnamed)(text);
        return (&unnamed._) incontextof context;
    }
}
global.C = new C();
global.P = C.make();
"#;

/// Reads the property from a script run after the one that made it.
const PROBE: &str = "return global.P;";

/// The engine's answer, recorded before the Rust executor runs the pair.
const ENGINE_ANSWER: &str = "required:pad";

#[test]
fn a_global_property_keeps_its_receiver_across_scripts() {
    let _lock = vm_lock();
    {
        let engine = Tjs2Engine::new().expect("the engine starts");
        engine
            .exec_script_discard_cpp(DEFINE, "global_bound_member_engine_setup")
            .expect("the engine defines the property");
        let answer = engine
            .exec_script_cpp(PROBE, "global_bound_member_engine_probe")
            .expect("the engine reads the property");
        assert_eq!(
            answer,
            TjsValue::String(ENGINE_ANSWER.to_string()),
            "the recorded engine answer"
        );
    }
    let engine = Rc::new(Tjs2Engine::new().expect("the engine starts"));
    let globals = global_members();
    run_with_members(
        Rc::clone(&engine),
        DEFINE,
        "global_bound_member_rust_setup",
        Rc::clone(&globals),
    )
    .unwrap_or_else(|failure| {
        panic!(
            "the Rust executor did not define the property: {}",
            failure.diagnostic()
        )
    });
    let answer = run_with_members(
        Rc::clone(&engine),
        PROBE,
        "global_bound_member_rust_probe",
        globals,
    )
    .unwrap_or_else(|failure| {
        panic!(
            "the Rust executor did not read the property: {}",
            failure.diagnostic()
        )
    });
    match answer {
        Variant::String(text) => assert_eq!(
            text.to_string(),
            ENGINE_ANSWER,
            "the Rust executor answers what the engine answers"
        ),
        other => panic!("the Rust executor answered {other:?}"),
    }
}
