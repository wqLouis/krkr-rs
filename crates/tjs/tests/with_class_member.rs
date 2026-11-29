//! A `with` block over an instance reaches the members its class body declares,
//! including a member that overrides one a native base class holds.
//!
//! A construction makes the object, runs the class's code in it, and installs
//! every non-static class member on that object with its receiver rebound to it
//! (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2916-2931`,
//! `:2708-2745`). The class's declaration owns the name: a base class's native
//! member with the same name is shadowed, and a `with` block reaches the
//! instance's member (`reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.cpp:2518-2530`).
//! A member read hands the call the receiver the member carries, not the frame's
//! (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1400-1428`,
//! `:2100-2136`), so the method reads the class body's member even when the call
//! is written as a `.name(...)` inside the block.
//!
//! The engine's answer is recorded first, and the Rust executor must answer the
//! same.

use std::rc::Rc;
use std::sync::{Mutex, MutexGuard};

use tjs::vm::runtime::bridge::global_members;
use tjs::vm::runtime::engine::{ScriptOptions, run_with_members_options};
use tjs::{Tjs2Engine, TjsValue};

/// The C++ TJS2 VM is single-threaded; serialize the tests.
static VM_LOCK: Mutex<()> = Mutex::new(());

fn vm_lock() -> MutexGuard<'static, ()> {
    VM_LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// `Sequence` extends the native `Array` and overrides its `push`, so the
/// class body's `push` is a member with a native base's name. The body also
/// declares `_image`, which the overridden method reads. The call is written
/// with the block's dot, which reads the member through the with object and
/// then calls it.
const SCRIPT: &str = r#"
class Sequence extends Array {
    var _image;
    function Sequence() { _image = 7; }
    function push(value) { return _image + value; }
}
var sequence = new Sequence();
var answer;
with (sequence) {
    answer = .push(1);
}
return answer;
"#;

/// The engine's answer, recorded before the Rust executor runs the script:
/// `_image` is 7 and the class's `push` adds the argument.
const ENGINE_ANSWER: i64 = 8;

#[test]
fn a_with_call_reaches_a_class_member_that_shadows_a_native_one() {
    let _lock = vm_lock();
    {
        let engine = Tjs2Engine::new().expect("the engine starts");
        let answer = engine
            .exec_script_cpp(SCRIPT, "with_class_member_engine")
            .expect("the engine runs the script");
        assert_eq!(
            answer,
            TjsValue::Integer(ENGINE_ANSWER),
            "the recorded engine answer"
        );
    }
    let engine = Rc::new(Tjs2Engine::new().expect("the engine starts"));
    let answer = run_with_members_options(
        Rc::clone(&engine),
        SCRIPT,
        "with_class_member_rust",
        global_members(),
        ScriptOptions::default(),
    )
    .unwrap_or_else(|failure| panic!("the Rust executor failed: {}", failure.diagnostic()));
    assert_eq!(
        answer.to_integer().expect("the answer is an integer"),
        ENGINE_ANSWER,
        "the Rust executor answers what the engine answers"
    );
}
