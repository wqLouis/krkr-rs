//! A class instance's constructor and its methods run on one object.
//!
//! A construction makes an object, runs the class's own code in it, and then
//! calls the member the class is named after in that same object
//! (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2909-2931`): the
//! constructor's `this`, the class body's `this` and the `this` of everything
//! the class declares are the one object the construction made. A member the
//! constructor writes therefore lives on the object every method reads it from
//! (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1200-1229`, where a named call
//! hands the member's own receiver to the code, and `:1170-1197`, where a value
//! with no receiver of its own takes the one the call hands over).
//!
//! A class that extends a native class is the case the rule has to survive:
//! the `extends` code calls the parent class with the new object as its
//! receiver (`reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.cpp:3607-3617`),
//! the parent's call attaches its members and class name to that receiver
//! (`reference/krkr2/cpp/core/tjs2/tjsNative.cpp:305-370`), and the object the
//! class's own code then runs in is still the object the constructor's `this`
//! is. The engine's answers are recorded first; the Rust executor must answer
//! the same.

use std::ffi::{c_char, c_int, c_void};
use std::ptr;
use std::rc::Rc;
use std::sync::{Mutex, MutexGuard};

use tjs::vm::runtime::bridge::global_members;
use tjs::vm::runtime::engine::{ScriptOptions, run_with_members_options};
use tjs::{
    NativeInstanceBuilder, NativeInstanceMethodDef, NativeInstancePropertyDef, Tjs2Engine,
    TjsValue, VAL_INTEGER, VAL_VOID, Value,
};

/// The C++ TJS2 VM is single-threaded; serialize the tests.
static VM_LOCK: Mutex<()> = Mutex::new(());

fn vm_lock() -> MutexGuard<'static, ()> {
    VM_LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// The four shapes, in one script.
///
/// * `Plain` — a member written by the constructor and read by a method, the
///   method called from outside and from another object's method.
/// * `Native` — the same, on a class that extends a native class and calls the
///   native constructor.
/// * `Native2` — the same, on a class that extends a native class and does
///   **not** call the native constructor.
/// * `Same` — the constructor stores `this`, and every method compares its own
///   `this` with it, reached by a dotted call and by a bare name.
///
/// The answer is the member the constructor wrote, whether `this` is still the
/// constructed object, and the identity answer itself.
const SCRIPT: &str = r#"
class Plain {
    var _held;
    function Plain(v) { _held = v; }
    function read() { return _held; }
}
class Native extends ProbeBase {
    var _held;
    function Native(v) { super.ProbeBase(v); _held = 11; }
    function read() { return _held + this.value; }
}
class Native2 extends ProbeBase {
    var _held;
    function Native2(v) { _held = v; }
    function read() { return _held; }
}
class Same {
    var _self;
    var _held;
    function Same(v) { _self = this; _held = v; }
    function read() { return _held; }
    function same() { return (this == _self); }
    function bareSame() { return same(); }
    function dotSame() { return this.same(); }
}
class Peer {
    var _target;
    function Peer(t) { _target = t; }
    function readTarget() { return _target.read(); }
    function callBare() { return _target.bareSame(); }
}
var p = new Plain(21);
var n = new Native(10);
var n2 = new Native2(13);
var s = new Same(31);
var peer = new Peer(s);
var peerNative = new Peer(n);
return p.read() + "|" + n.read() + "|" + n2.read() + "|" + peerNative.readTarget()
    + "|" + peer.readTarget() + "|" + peer.callBare()
    + "|" + s.bareSame() + "|" + s.dotSame() + "|" + (s == s._self);
"#;

/// The engine's answer, recorded before the Rust executor runs the script.
///
/// The three member answers are the values the constructors wrote (`21`, `11 +
/// 10`, `13`), the two peer answers are the same object's method from another
/// object's method, and the last four are `this` being the constructed object.
const ENGINE_ANSWER: &str = "21|21|13|21|31|1|1|1|1";

extern "C" fn probe_create(_engine: *mut c_void) -> *mut c_void {
    Box::into_raw(Box::new(0i32)) as *mut c_void
}

extern "C" fn probe_destroy(_engine: *mut c_void, instance: *mut c_void) {
    // SAFETY: instance came from probe_create (Box::into_raw).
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

extern "C" fn probe_ctor(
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
            // SAFETY: instance is the payload probe_create made.
            unsafe { *(instance as *mut i32) = args[0].integer as i32 };
        }
    }
    set_void(out);
    0
}

extern "C" fn probe_value_get(
    _engine: *mut c_void,
    instance: *mut c_void,
    out: *mut Value,
    _out_error: *mut *mut c_char,
    _objthis: *mut c_void,
) -> c_int {
    // SAFETY: instance is the payload probe_create made; out is the return slot.
    let value = unsafe { *(instance as *mut i32) };
    unsafe {
        (*out).ty = VAL_INTEGER;
        (*out).integer = i64::from(value);
        (*out).real = 0.0;
        (*out).string = ptr::null();
    }
    0
}

fn probe_builder() -> NativeInstanceBuilder<'static> {
    NativeInstanceBuilder {
        name: "ProbeBase",
        create: probe_create,
        destroy: probe_destroy,
        invalidate: None,
        methods: vec![NativeInstanceMethodDef {
            name: "ProbeBase",
            f: probe_ctor,
        }],
        properties: vec![NativeInstancePropertyDef {
            name: "value",
            get: Some(probe_value_get),
            set: None,
        }],
    }
}

fn text(value: TjsValue) -> String {
    match value {
        TjsValue::String(text) => text,
        other => panic!("the script answered {other:?}, expected a text"),
    }
}

#[test]
fn the_constructor_and_the_methods_run_on_one_object() {
    let _lock = vm_lock();
    {
        let engine = Tjs2Engine::new().expect("the engine starts");
        engine
            .register_native_class_instance(&probe_builder())
            .expect("the native class registers");
        let answer = engine
            .exec_script_cpp(SCRIPT, "instance_receiver_engine")
            .expect("the engine runs the script");
        assert_eq!(text(answer), ENGINE_ANSWER);
    }
    let engine = Rc::new(Tjs2Engine::new().expect("the engine starts"));
    engine
        .register_native_class_instance(&probe_builder())
        .expect("the native class registers");
    let answer = run_with_members_options(
        Rc::clone(&engine),
        SCRIPT,
        "instance_receiver_rust",
        global_members(),
        ScriptOptions::default(),
    )
    .unwrap_or_else(|failure| panic!("the Rust executor failed: {}", failure.diagnostic()));
    assert_eq!(
        answer
            .to_string()
            .expect("the answer has a text")
            .to_string(),
        ENGINE_ANSWER
    );
}
