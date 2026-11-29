//! A script class extends a native class in the Rust executor.
//!
//! The class's own code runs in the new object, and the `extends` call hands
//! the native class that object as its receiver (`reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.cpp:3607-3617`).
//! A native class's call attaches its members and class name to the receiver
//! (`reference/krkr2/cpp/core/tjs2/tjsNative.cpp:305-370`), so the receiver
//! must be an object the engine can address. The engine answer is recorded
//! first; the Rust executor must answer the same.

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

const SCRIPT: &str = r#"
class Probe extends ProbeBase {
    function Probe(x) { super.ProbeBase(x); }
    function twice() { return this.value * 2; }
}
var p = new Probe(21);
return p.value + "|" + p.ping() + "|" + p.twice() + "|" + (p instanceof "ProbeBase");
"#;

/// The engine's answer, recorded before the Rust executor runs the script.
/// `instanceof` answers an integer, so the last field is `1` and not a word:
/// the value is recorded from the engine, which is the oracle.
const ENGINE_ANSWER: &str = "21|7|42|1";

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

extern "C" fn probe_ping(
    _engine: *mut c_void,
    _instance: *mut c_void,
    _argc: c_int,
    _argv: *const Value,
    out: *mut Value,
    _out_error: *mut *mut c_char,
    _objthis: *mut c_void,
) -> c_int {
    // SAFETY: out is a valid return slot.
    unsafe {
        (*out).ty = VAL_INTEGER;
        (*out).integer = 7;
        (*out).real = 0.0;
        (*out).string = ptr::null();
    }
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

extern "C" fn probe_value_set(
    _engine: *mut c_void,
    instance: *mut c_void,
    value: *const Value,
    _out_error: *mut *mut c_char,
    _objthis: *mut c_void,
) -> c_int {
    // SAFETY: instance is the payload; value is a valid argument slot.
    unsafe { *(instance as *mut i32) = (*value).integer as i32 };
    0
}

fn probe_builder() -> NativeInstanceBuilder<'static> {
    NativeInstanceBuilder {
        name: "ProbeBase",
        create: probe_create,
        destroy: probe_destroy,
        invalidate: None,
        methods: vec![
            NativeInstanceMethodDef {
                name: "ProbeBase",
                f: probe_ctor,
            },
            NativeInstanceMethodDef {
                name: "ping",
                f: probe_ping,
            },
        ],
        properties: vec![NativeInstancePropertyDef {
            name: "value",
            get: Some(probe_value_get),
            set: Some(probe_value_set),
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
fn a_script_class_extends_a_native_class() {
    let _lock = vm_lock();
    {
        let engine = Tjs2Engine::new().expect("the engine starts");
        engine
            .register_native_class_instance(&probe_builder())
            .expect("the native class registers");
        let answer = engine
            .exec_script_cpp(SCRIPT, "native_base_engine")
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
        "native_base_rust",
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

/// A script write to a native property is the native instance's state, so a
/// later native call reads the value that was written rather than a snapshot
/// taken before it.
const NATIVE_PROPERTY_SCRIPT: &str = r#"
class Probe extends ProbeBase {
    function Probe(x) { super.ProbeBase(x); }
}
var p = new Probe(1);
p.value = 30;
p.ping();
return "" + p.value;
"#;

/// The engine's answer for the same text: the write reaches the property and
/// the call after it changes nothing about that.
const NATIVE_PROPERTY_ANSWER: &str = "30";

/// The engine's members are the receiver's, so the write and the read after a
/// later native call are the same property.
///
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1276-1311 — a read answers the
/// member the receiver holds, and `:1352-1414` stores a write into that member,
/// so the property's own state is what a later read reaches.
#[test]
fn a_native_property_write_survives_a_later_native_call() {
    let _lock = vm_lock();
    {
        let engine = Tjs2Engine::new().expect("the engine starts");
        engine
            .register_native_class_instance(&probe_builder())
            .expect("the native class registers");
        let answer = engine
            .exec_script_cpp(NATIVE_PROPERTY_SCRIPT, "native_property_engine")
            .expect("the engine runs the script");
        assert_eq!(text(answer), NATIVE_PROPERTY_ANSWER);
    }
    let engine = Rc::new(Tjs2Engine::new().expect("the engine starts"));
    engine
        .register_native_class_instance(&probe_builder())
        .expect("the native class registers");
    let answer = run_with_members_options(
        Rc::clone(&engine),
        NATIVE_PROPERTY_SCRIPT,
        "native_property_rust",
        global_members(),
        ScriptOptions::default(),
    )
    .unwrap_or_else(|failure| panic!("the Rust executor failed: {}", failure.diagnostic()));
    assert_eq!(
        answer
            .to_string()
            .expect("the answer has a text")
            .to_string(),
        NATIVE_PROPERTY_ANSWER
    );
}

/// A property a base class declares reads the native property through `super`
/// on a subclass instance.
///
/// A native instance member belongs to the receiver, not to the class object
/// the read starts from (`reference/krkr2/cpp/core/tjs2/tjsVariant.h:179-199`,
/// the value carries `Object` and `ObjThis`; `tjsVariant.h:222-227`,
/// `SelectObjectNoAddRef` gives `ObjThis` to the member call), so a base class's
/// property getter reaches the subclass instance's native member.
const SUPER_PROPERTY_SCRIPT: &str = r#"
class Base extends ProbeBase {
    function Base(x) { super.ProbeBase(x); }
    property doubled { getter { return super.value * 2; } }
}
class Sub extends Base {
    function Sub(x) { super.Base(x); }
}
var s = new Sub(21);
return "" + s.doubled;
"#;

/// The engine's answer, recorded before the Rust executor runs the script.
const SUPER_PROPERTY_ANSWER: &str = "42";

#[test]
fn a_base_property_reads_the_native_member_of_a_subclass_instance() {
    let _lock = vm_lock();
    {
        let engine = Tjs2Engine::new().expect("the engine starts");
        engine
            .register_native_class_instance(&probe_builder())
            .expect("the native class registers");
        let answer = engine
            .exec_script_cpp(SUPER_PROPERTY_SCRIPT, "native_super_property_engine")
            .expect("the engine runs the script");
        assert_eq!(text(answer), SUPER_PROPERTY_ANSWER);
    }
    let engine = Rc::new(Tjs2Engine::new().expect("the engine starts"));
    engine
        .register_native_class_instance(&probe_builder())
        .expect("the native class registers");
    let answer = run_with_members_options(
        Rc::clone(&engine),
        SUPER_PROPERTY_SCRIPT,
        "native_super_property_rust",
        global_members(),
        ScriptOptions::default(),
    )
    .unwrap_or_else(|failure| panic!("the Rust executor failed: {}", failure.diagnostic()));
    assert_eq!(
        answer
            .to_string()
            .expect("the answer has a text")
            .to_string(),
        SUPER_PROPERTY_ANSWER
    );
}

/// A property a base class declares writes the native property through `super`
/// on a subclass instance.
///
/// The receiver owns the native member (`reference/krkr2/cpp/core/tjs2/tjsVariant.h:179-199`,
/// `tjsVariant.h:222-227`), so the write reaches the subclass instance and a
/// later native call reads the value that was written.
const SUPER_PROPERTY_WRITE_SCRIPT: &str = r#"
class Base extends ProbeBase {
    function Base(x) { super.ProbeBase(x); }
    property mirrored {
        getter { return super.value; }
        setter(v) { super.value = v; }
    }
}
class Sub extends Base {
    function Sub(x) { super.Base(x); }
}
var s = new Sub(1);
s.mirrored = 30;
s.ping();
return "" + s.value;
"#;

/// The engine's answer, recorded before the Rust executor runs the script.
const SUPER_PROPERTY_WRITE_ANSWER: &str = "30";

#[test]
fn a_base_property_writes_the_native_member_of_a_subclass_instance() {
    let _lock = vm_lock();
    {
        let engine = Tjs2Engine::new().expect("the engine starts");
        engine
            .register_native_class_instance(&probe_builder())
            .expect("the native class registers");
        let answer = engine
            .exec_script_cpp(SUPER_PROPERTY_WRITE_SCRIPT, "native_super_write_engine")
            .expect("the engine runs the script");
        assert_eq!(text(answer), SUPER_PROPERTY_WRITE_ANSWER);
    }
    let engine = Rc::new(Tjs2Engine::new().expect("the engine starts"));
    engine
        .register_native_class_instance(&probe_builder())
        .expect("the native class registers");
    let answer = run_with_members_options(
        Rc::clone(&engine),
        SUPER_PROPERTY_WRITE_SCRIPT,
        "native_super_write_rust",
        global_members(),
        ScriptOptions::default(),
    )
    .unwrap_or_else(|failure| panic!("the Rust executor failed: {}", failure.diagnostic()));
    assert_eq!(
        answer
            .to_string()
            .expect("the answer has a text")
            .to_string(),
        SUPER_PROPERTY_WRITE_ANSWER
    );
}
