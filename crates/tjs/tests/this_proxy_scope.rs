//! A bare name a class member reads reaches the object behind `this`.
//!
//! A name that is not a local of the frame is a member of `this`, and the `this`
//! of a member's frame is the proxy of the receiver and the global object: the
//! receiver answers first, and a name it does not have falls through to the
//! global (`reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.cpp:2495-2500`,
//! `reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:650-665`). The fall-through
//! happens on a *missing member* and nothing else
//! (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:260-268`), so an object
//! that answers a name it does not hold with the empty value stops the lookup
//! and the global is never reached.
//!
//! The native base class is named `Window` because that is the shape the game
//! has (`class MainWindow extends Window`): the base's call attaches the native
//! instance to the new object, that object is what the class's code then sees as
//! `this`, and a name the instance does not hold must still reach the global
//! object. The engine's answer is recorded first, and the Rust executor must
//! answer the same.

use std::ffi::{c_char, c_int, c_void};
use std::ptr;
use std::rc::Rc;
use std::sync::{Mutex, MutexGuard};

use tjs::vm::runtime::bridge::global_members;
use tjs::vm::runtime::engine::{ScriptOptions, run_with_members_options};
use tjs::{
    NativeInstanceBuilder, NativeInstanceMethodDef, Tjs2Engine, TjsValue, VAL_INTEGER, VAL_VOID,
    Value,
};

/// The C++ TJS2 VM is single-threaded; serialize the tests.
static VM_LOCK: Mutex<()> = Mutex::new(());

fn vm_lock() -> MutexGuard<'static, ()> {
    VM_LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// `GLOBAL_PROBE` is neither a local of `read` nor a member of the instance, so
/// the read has to reach the global object behind `this`.
const SCRIPT: &str = r#"
var GLOBAL_PROBE = 41;
class Probe extends Window {
    function Probe(x) { super.Window(x); }
    function read() { return GLOBAL_PROBE + 1; }
}
var p = new Probe(21);
return p.read();
"#;

/// The engine's answer, recorded before the Rust executor runs the script.
const ENGINE_ANSWER: i64 = 42;

extern "C" fn window_create(_engine: *mut c_void) -> *mut c_void {
    Box::into_raw(Box::new(0i32)) as *mut c_void
}

extern "C" fn window_destroy(_engine: *mut c_void, instance: *mut c_void) {
    // SAFETY: instance came from window_create (Box::into_raw).
    unsafe { drop(Box::from_raw(instance as *mut i32)) };
}

fn set_void(out: *mut Value) {
    // SAFETY: out is a valid return slot for the callback.
    unsafe {
        (*out).ty = VAL_VOID;
        (*out).integer = 0;
        (*out).real = 0.0;
        (*out).string = ptr::null();
    }
}

extern "C" fn window_ctor(
    _engine: *mut c_void,
    instance: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    _out_error: *mut *mut c_char,
    _objthis: *mut c_void,
) -> c_int {
    if argc >= 1 {
        // SAFETY: the call hands argc argument slots; instance is the payload.
        let args = unsafe { std::slice::from_raw_parts(argv, argc as usize) };
        if args[0].ty == VAL_INTEGER {
            // SAFETY: instance is the payload window_create made.
            unsafe { *(instance as *mut i32) = args[0].integer as i32 };
        }
    }
    set_void(out);
    0
}

fn window_builder() -> NativeInstanceBuilder<'static> {
    NativeInstanceBuilder {
        name: "Window",
        create: window_create,
        destroy: window_destroy,
        invalidate: None,
        methods: vec![NativeInstanceMethodDef {
            name: "Window",
            f: window_ctor,
        }],
        properties: Vec::new(),
    }
}

#[test]
fn a_bare_name_in_a_class_member_reaches_the_global_object() {
    let _lock = vm_lock();
    {
        let engine = Tjs2Engine::new().expect("the engine starts");
        engine
            .register_native_class_instance(&window_builder())
            .expect("the native class registers");
        let answer = engine
            .exec_script_cpp(SCRIPT, "this_proxy_engine")
            .expect("the engine runs the script");
        assert_eq!(
            answer,
            TjsValue::Integer(ENGINE_ANSWER),
            "the recorded engine answer"
        );
    }
    let engine = Rc::new(Tjs2Engine::new().expect("the engine starts"));
    engine
        .register_native_class_instance(&window_builder())
        .expect("the native class registers");
    let answer = run_with_members_options(
        Rc::clone(&engine),
        SCRIPT,
        "this_proxy_rust",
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
