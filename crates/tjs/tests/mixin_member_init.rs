//! A class-body member assigned `void` exists on the instance, and a method
//! that reads it answers `void`, whether the class is constructed directly or
//! its body is applied to a receiver as a mixin.
//!
//! A class body's member write is a property instruction on the receiver: the
//! `spds` write with `TJS_MEMBERENSURE | TJS_IGNOREPROP` stores the value in the
//! receiver's own member table, and a `void` value is stored as an ordinary
//! member rather than being dropped
//! (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1177-1195`,
//! `:1430-1455`, `reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1352-1414`).
//! Construction makes an instance and runs the class body in it
//! (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2909-2925`,
//! `:2916-2931`); applying a mixin class with `incontextof` changes the class
//! closure's receiver to the target and runs the same body in it
//! (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1272-1277`,
//! `:2708-2745`, `reference/krkr2/cpp/core/tjs2/tjsVariant.h:530-541`).
//!
//! A bare call through the this-context proxy `ra[-2]` uses the frame's
//! receiver, not the temporary proxy, because the proxy carries no receiver of
//! its own (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:650-663`,
//! `:2100-2136`, `:2172-2179`). A method read after such a call keeps the
//! target as its receiver instead of a temporary view.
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

/// The script exercises:
///
/// * a class constructed directly whose `_direct` is assigned `void` (bits 0,
///   1: the member exists as `void` and `readDirect` reads `void`);
/// * a mixin class applied to an existing object with `incontextof` (bits 2, 3:
///   `_mixed` exists as `void` and `readMixed` reads `void`);
/// * a subclass whose base class body runs on the subclass instance (bits 4, 5);
/// * the same mixin applied through a temporary this-context view obtained by
///   a bare call (`tjsInterCodeExec.cpp:2172-2179`), then read after that view
///   is gone (bits 6, 7 and bit 8 for the detached method value).
const SCRIPT: &str = r#"
class Target {
    function Target() {}
}
class Direct {
    var _direct = void;
    function readDirect() { return _direct; }
}
class Mixin {
    var _mixed = void;
    function readMixed() { return _mixed; }
}
class Host extends Mixin {
    function Host() {}
}
class Holder {
    var _make;
    function Holder() { _make = function() { return this; }; }
    function view() { return _make(); }
}
var bits = 0;
var direct = new Direct();
if (typeof direct._direct == "void") bits += 1;
if (typeof direct.readDirect() == "void") bits += 2;
var target = new Target();
(Mixin incontextof target)();
if (typeof target._mixed == "void") bits += 4;
if (typeof target.readMixed() == "void") bits += 8;
var host = new Host();
if (typeof host._mixed == "void") bits += 16;
if (typeof host.readMixed() == "void") bits += 32;
var held = new Holder();
function applyThroughView() {
    var v = held.view();
    (Mixin incontextof v)();
}
applyThroughView();
if (typeof held._mixed == "void") bits += 64;
if (typeof held.readMixed() == "void") bits += 128;
var f = held.readMixed;
var detached = 0;
try {
    if (typeof f() == "void") detached = 1;
} catch (e) {
    detached = 0;
}
return bits + detached * 256;
"#;

/// Every assertion holds: 1 + 2 + 4 + 8 + 16 + 32 + 64 + 128 + 256.
const ENGINE_ANSWER: i64 = 511;

/// A member assigned `void` exists and reads as `void`, through direct
/// construction, subclass construction and mixin application, and the method
/// value keeps its receiver after the temporary this-context view is gone.
#[test]
fn a_void_class_member_exists_on_the_instance_and_its_method_receiver() {
    let _lock = vm_lock();
    {
        let engine = Tjs2Engine::new().expect("the engine starts");
        let answer = engine
            .exec_script(SCRIPT, "mixin_member_init_engine")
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
        "mixin_member_init_rust",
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
