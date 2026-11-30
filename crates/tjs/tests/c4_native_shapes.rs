//! The six native registration shapes, each reached from a script and checked
//! against the compiled engine's answer.
//!
//! A shape is more than a registration that succeeded: a script has to read
//! the member, the VM has to call the registered callback, and the callback's
//! answer has to come back as the script's value. Every test below records the
//! engine's answer first and asks the Rust executor for the same answer.
//!
//! reference/krkr2/cpp/core/tjs2/tjsNative.cpp:305-384 — a native class call
//! installs its members on the receiver; reference/krkr2/cpp/core/tjs2/tjsNative.cpp:421-429
//! — the class name and native instance are registered on a new instance;
//! reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1454-1465 — an indirect
//! member write asks PropSetByVS before PropSet.

use std::ffi::{c_char, c_int, c_void};
use std::ptr;
use std::rc::Rc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, MutexGuard};

use tjs::vm::runtime::bridge::global_members;
use tjs::vm::runtime::engine::{ScriptOptions, run_with_members_options};
use tjs::{
    NativeClassBuilder, NativeInstanceBuilder, NativeInstanceMembers, NativeInstanceMethodDef,
    NativeInstancePropertyDef, NativeMethodDef, NativeObjThisMethodDef, NativeObjThisPropertyDef,
    NativePropertyDef, Tjs2Engine, TjsValue, VAL_INTEGER, VAL_VOID, Value,
};

/// The C++ TJS2 VM is single-threaded; serialize the tests.
static VM_LOCK: Mutex<()> = Mutex::new(());

fn vm_lock() -> MutexGuard<'static, ()> {
    VM_LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Writes a void return.
unsafe fn set_void(out: *mut Value) {
    // SAFETY: the VM supplies a return slot valid for the call.
    unsafe {
        (*out).ty = VAL_VOID;
        (*out).integer = 0;
        (*out).real = 0.0;
        (*out).string = ptr::null();
    }
}

/// Writes an integer return.
unsafe fn set_integer(out: *mut Value, value: i64) {
    // SAFETY: the VM supplies a return slot valid for the call.
    unsafe {
        (*out).ty = VAL_INTEGER;
        (*out).integer = value;
        (*out).real = 0.0;
        (*out).string = ptr::null();
    }
}

/// Refuses a callback with no error text, as the other native fixtures do.
unsafe fn refuse(out_error: *mut *mut c_char) -> c_int {
    // SAFETY: the VM supplies an error slot valid for the call.
    unsafe { *out_error = ptr::null_mut() };
    1
}

/// The engine's answer followed by the Rust executor's answer, both against
/// the same text and the same registration.
fn compare(register: fn(&Tjs2Engine), script: &str, expected: &str) {
    let _lock = vm_lock();
    {
        let engine = Tjs2Engine::new().expect("the engine starts");
        register(&engine);
        let answer = engine
            .exec_script_cpp(script, "c4_shape_engine")
            .expect("the engine runs the script");
        assert_eq!(text(answer), expected, "the engine's answer");
    }
    let engine = Rc::new(Tjs2Engine::new().expect("the engine starts"));
    register(&engine);
    let answer = run_with_members_options(
        Rc::clone(&engine),
        script,
        "c4_shape_rust",
        global_members(),
        ScriptOptions::default(),
    )
    .unwrap_or_else(|failure| panic!("the Rust executor failed: {}", failure.diagnostic()));
    assert_eq!(
        answer
            .to_string()
            .expect("the answer has a text")
            .to_string(),
        expected,
        "the Rust executor's answer"
    );
}

fn text(value: TjsValue) -> String {
    match value {
        TjsValue::String(text) => text,
        other => panic!("the script answered {other:?}, expected a text"),
    }
}

// ---------------------------------------------------------------------------
// tjs2_native_method: a static class method.
// ---------------------------------------------------------------------------

extern "C" fn twice(
    _engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    if argc < 1 {
        // SAFETY: out_error is the VM's error slot.
        return unsafe { refuse(out_error) };
    }
    // SAFETY: the VM supplies argc argument slots for the call.
    let args = unsafe { std::slice::from_raw_parts(argv, argc as usize) };
    // SAFETY: out is the VM's return slot.
    unsafe { set_integer(out, args[0].integer * 2) };
    0
}

fn register_method(engine: &Tjs2Engine) {
    engine
        .register_native_class(&NativeClassBuilder {
            name: "C4StaticMethod",
            methods: vec![NativeMethodDef {
                name: "twice",
                f: twice,
            }],
            properties: vec![],
        })
        .expect("the static method class registers");
}

/// reference/krkr2/cpp/core/tjs2/tjsNative.cpp:305-370 — a native class's
/// static method is a member of the class object a script reads.
#[test]
fn c4_native_method_shape_is_reachable_from_a_script() {
    compare(
        register_method,
        "return '' + C4StaticMethod.twice(21);",
        "42",
    );
}

// ---------------------------------------------------------------------------
// tjs2_native_property: a static class property.
// ---------------------------------------------------------------------------

static STATIC_LEVEL: AtomicI64 = AtomicI64::new(0);

extern "C" fn level_get(
    _engine: *mut c_void,
    out: *mut Value,
    _out_error: *mut *mut c_char,
) -> c_int {
    // SAFETY: out is the VM's return slot.
    unsafe { set_integer(out, STATIC_LEVEL.load(Ordering::SeqCst)) };
    0
}

extern "C" fn level_set(
    _engine: *mut c_void,
    value: *const Value,
    _out_error: *mut *mut c_char,
) -> c_int {
    // SAFETY: the VM supplies the written value for the call.
    STATIC_LEVEL.store(unsafe { (*value).integer }, Ordering::SeqCst);
    0
}

fn register_property(engine: &Tjs2Engine) {
    STATIC_LEVEL.store(11, Ordering::SeqCst);
    engine
        .register_native_class(&NativeClassBuilder {
            name: "C4StaticProperty",
            methods: vec![],
            properties: vec![NativePropertyDef {
                name: "level",
                get: Some(level_get),
                set: Some(level_set),
            }],
        })
        .expect("the static property class registers");
}

/// reference/krkr2/cpp/core/tjs2/tjsNative.cpp:331-352 — a native class
/// publishes its properties as members the script writes and reads.
#[test]
fn c4_native_property_shape_is_reachable_from_a_script() {
    compare(
        register_property,
        "C4StaticProperty.level = 23; return '' + C4StaticProperty.level;",
        "23",
    );
}

// ---------------------------------------------------------------------------
// tjs2_native_instance_method: a method on the class's native payload.
// ---------------------------------------------------------------------------

extern "C" fn create_state(_engine: *mut c_void) -> *mut c_void {
    Box::into_raw(Box::new(0i32)) as *mut c_void
}

extern "C" fn destroy_state(_engine: *mut c_void, instance: *mut c_void) {
    // SAFETY: instance came from create_state (Box::into_raw).
    unsafe { drop(Box::from_raw(instance as *mut i32)) };
}

extern "C" fn construct_state(
    _engine: *mut c_void,
    instance: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
    _objthis: *mut c_void,
) -> c_int {
    if argc < 1 {
        // SAFETY: out_error is the VM's error slot.
        return unsafe { refuse(out_error) };
    }
    // SAFETY: the VM supplies argc argument slots and this object's payload.
    let args = unsafe { std::slice::from_raw_parts(argv, argc as usize) };
    unsafe {
        *(instance as *mut i32) = args[0].integer as i32;
        set_void(out);
    }
    0
}

extern "C" fn read_state(
    _engine: *mut c_void,
    instance: *mut c_void,
    _argc: c_int,
    _argv: *const Value,
    out: *mut Value,
    _out_error: *mut *mut c_char,
    _objthis: *mut c_void,
) -> c_int {
    // SAFETY: instance is this object's payload; out is the return slot.
    let value = unsafe { *(instance as *mut i32) };
    // SAFETY: out is the VM's return slot.
    unsafe { set_integer(out, i64::from(value)) };
    0
}

fn register_instance_method(engine: &Tjs2Engine) {
    engine
        .register_native_class_instance(&NativeInstanceBuilder {
            name: "C4InstanceMethod",
            create: create_state,
            destroy: destroy_state,
            invalidate: None,
            methods: vec![
                NativeInstanceMethodDef {
                    name: "C4InstanceMethod",
                    f: construct_state,
                },
                NativeInstanceMethodDef {
                    name: "read",
                    f: read_state,
                },
            ],
            properties: vec![],
        })
        .expect("the instance method class registers");
}

/// reference/krkr2/cpp/core/tjs2/tjsNative.cpp:421-429 — the constructor
/// installs the payload on the instance, and a later method reaches it.
#[test]
fn c4_native_instance_method_shape_is_reachable_from_a_script() {
    compare(
        register_instance_method,
        "var o = new C4InstanceMethod(7); return '' + o.read();",
        "7",
    );
}

// ---------------------------------------------------------------------------
// tjs2_native_instance_property: a property on the class's native payload.
// ---------------------------------------------------------------------------

extern "C" fn state_get(
    _engine: *mut c_void,
    instance: *mut c_void,
    out: *mut Value,
    _out_error: *mut *mut c_char,
    _objthis: *mut c_void,
) -> c_int {
    // SAFETY: instance is this object's payload; out is the return slot.
    let value = unsafe { *(instance as *mut i32) };
    // SAFETY: out is the VM's return slot.
    unsafe { set_integer(out, i64::from(value)) };
    0
}

extern "C" fn state_set(
    _engine: *mut c_void,
    instance: *mut c_void,
    value: *const Value,
    _out_error: *mut *mut c_char,
    _objthis: *mut c_void,
) -> c_int {
    // SAFETY: instance is this object's payload; value is the written value.
    unsafe { *(instance as *mut i32) = (*value).integer as i32 };
    0
}

fn register_instance_property(engine: &Tjs2Engine) {
    engine
        .register_native_class_instance(&NativeInstanceBuilder {
            name: "C4InstanceProperty",
            create: create_state,
            destroy: destroy_state,
            invalidate: None,
            methods: vec![NativeInstanceMethodDef {
                name: "C4InstanceProperty",
                f: construct_state,
            }],
            properties: vec![NativeInstancePropertyDef {
                name: "state",
                get: Some(state_get),
                set: Some(state_set),
            }],
        })
        .expect("the instance property class registers");
}

/// reference/krkr2/cpp/core/tjs2/tjsNative.cpp:331-352 — an instance property
/// reads and writes the payload of the object the script holds.
#[test]
fn c4_native_instance_property_shape_is_reachable_from_a_script() {
    compare(
        register_instance_property,
        "var o = new C4InstanceProperty(4); o.state = 19; return '' + o.state;",
        "19",
    );
}

// ---------------------------------------------------------------------------
// tjs2_native_objthis_method: an attached method with no native payload.
// ---------------------------------------------------------------------------

extern "C" fn tag(
    _engine: *mut c_void,
    objthis: *mut c_void,
    _argc: c_int,
    _argv: *const Value,
    out: *mut Value,
    _out_error: *mut *mut c_char,
) -> c_int {
    // A null receiver would mean the VM did not pass the object as objthis.
    if objthis.is_null() {
        return 1;
    }
    // SAFETY: out is the VM's return slot.
    unsafe { set_integer(out, 31) };
    0
}

extern "C" fn noop_ctor(
    _engine: *mut c_void,
    _instance: *mut c_void,
    _argc: c_int,
    _argv: *const Value,
    out: *mut Value,
    _out_error: *mut *mut c_char,
    _objthis: *mut c_void,
) -> c_int {
    // SAFETY: out is the VM's return slot.
    unsafe { set_void(out) };
    0
}

fn register_objthis_method(engine: &Tjs2Engine) {
    engine
        .register_native_class_instance(&NativeInstanceBuilder {
            name: "C4ObjThisMethod",
            create: create_state,
            destroy: destroy_state,
            invalidate: None,
            methods: vec![NativeInstanceMethodDef {
                name: "C4ObjThisMethod",
                f: noop_ctor,
            }],
            properties: vec![],
        })
        .expect("the objthis method's class registers");
    engine
        .register_native_instance_members(&NativeInstanceMembers {
            class_name: "C4ObjThisMethod",
            methods: vec![NativeObjThisMethodDef {
                name: "tag",
                f: tag,
            }],
            properties: vec![],
        })
        .expect("the objthis method attaches");
}

/// reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1454-1465 — a member
/// attached without a payload is called with the script's object as objthis.
#[test]
fn c4_native_objthis_method_shape_is_reachable_from_a_script() {
    compare(
        register_objthis_method,
        "var o = new C4ObjThisMethod(); return '' + o.tag();",
        "31",
    );
}

// ---------------------------------------------------------------------------
// tjs2_native_objthis_property: an attached property with no native payload.
// ---------------------------------------------------------------------------

static OBJTHIS_MARK: AtomicI64 = AtomicI64::new(0);

extern "C" fn mark_get(
    _engine: *mut c_void,
    objthis: *mut c_void,
    out: *mut Value,
    _out_error: *mut *mut c_char,
) -> c_int {
    if objthis.is_null() {
        return 1;
    }
    // SAFETY: out is the VM's return slot.
    unsafe { set_integer(out, OBJTHIS_MARK.load(Ordering::SeqCst)) };
    0
}

extern "C" fn mark_set(
    _engine: *mut c_void,
    objthis: *mut c_void,
    value: *const Value,
    _out_error: *mut *mut c_char,
) -> c_int {
    if objthis.is_null() {
        return 1;
    }
    // SAFETY: the VM supplies the written value for the call.
    OBJTHIS_MARK.store(unsafe { (*value).integer }, Ordering::SeqCst);
    0
}

fn register_objthis_property(engine: &Tjs2Engine) {
    OBJTHIS_MARK.store(0, Ordering::SeqCst);
    engine
        .register_native_class_instance(&NativeInstanceBuilder {
            name: "C4ObjThisProperty",
            create: create_state,
            destroy: destroy_state,
            invalidate: None,
            methods: vec![NativeInstanceMethodDef {
                name: "C4ObjThisProperty",
                f: noop_ctor,
            }],
            properties: vec![],
        })
        .expect("the objthis property's class registers");
    engine
        .register_native_instance_members(&NativeInstanceMembers {
            class_name: "C4ObjThisProperty",
            methods: vec![],
            properties: vec![NativeObjThisPropertyDef {
                name: "mark",
                get: Some(mark_get),
                set: Some(mark_set),
            }],
        })
        .expect("the objthis property attaches");
}

/// reference/krkr2/cpp/core/tjs2/tjsNative.cpp:331-352 — an attached property
/// is read and written through the object the script holds.
#[test]
fn c4_native_objthis_property_shape_is_reachable_from_a_script() {
    compare(
        register_objthis_property,
        "var o = new C4ObjThisProperty(); o.mark = 27; return '' + o.mark;",
        "27",
    );
}
