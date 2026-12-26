//! Missing-handler dispatch and constructor receiver selection, checked against
//! the reference.
//!
//! The cases cover the global object's absent-member read, a context object's
//! own missing handler, the receiver a constructor's closure carries, a
//! constructor member that is a native callable, and the member publication a
//! class call performs onto a receiver with a missing set handler.
//!
//! reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1200-1229 — a named function
//! call looks the name up and routes it through the missing handler before
//! reporting the miss; reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1683-1690 —
//! a class's member publication writes through PropSetByVS and therefore
//! reaches the missing set handler; reference/krkr2/cpp/core/tjs2/tjsObject.cpp
//! :1276-1311 — a read reaches the missing handler for an absent member;
//! reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1170-1185 and
//! reference/krkr2/cpp/core/tjs2/tjsObject.h:79-83 — a constructor call takes
//! the closure's receiver when it carries one and the construction's object
//! otherwise; reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2772-2825 and
//! :2909-2931 — a context's named call and a construction's constructor call.
//! reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2708-2748 — REGMEMBER
//! publishes through PropSetByVS with TJS_MEMBERENSURE|TJS_IGNOREPROP.

use std::ffi::{c_char, c_int, c_void};
use std::ptr;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};

use tjs::vm::runtime::bridge::{SharedGlobals, global_members, scope_global};
use tjs::vm::runtime::engine::run_with_members;
use tjs::vm::runtime::object::Dispatch;
use tjs::vm::runtime::variant::Variant;
use tjs::{
    NativeClassBuilder, NativeMethodDef, RetainedValue, Tjs2Engine, TjsValue, VAL_VOID, Value,
};

/// The VM is single-threaded; serialize the tests.
static VM_LOCK: Mutex<()> = Mutex::new(());

fn vm_lock() -> MutexGuard<'static, ()> {
    VM_LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn engine() -> Rc<Tjs2Engine> {
    Rc::new(Tjs2Engine::new().expect("the engine starts"))
}

/// Runs one script in the shared globals scope and answers the value it produced.
fn run_scope(engine: &Rc<Tjs2Engine>, globals: &SharedGlobals, script: &str) -> Variant {
    run_with_members(
        Rc::clone(engine),
        script,
        "global_missing_scope",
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

/// The text a script value holds.
fn text(value: Variant) -> String {
    match value {
        Variant::String(text) => text.to_string(),
        other => panic!("the answer is not a text: {other:?}"),
    }
}

/// A global object that stands for the engine's global object runs its own
/// missing handler for an absent member read.
///
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1276-1311 — PropGet consults
/// CallMissing when the member is absent; reference/krkr2/cpp/core/base/
/// ScriptMgnIntf.cpp:1474-1496 — Scripts.setCallMissing enables the handler on
/// the object itself.
#[test]
fn global_absent_read_runs_its_own_missing_handler() {
    let _lock = vm_lock();
    let engine = engine();
    let globals = global_members();
    run_scope(
        &engine,
        &globals,
        "var calls = '';\n\
         function missing(set, name, value) {\n\
             global.calls = global.calls + name + ';';\n\
             return true;\n\
         }",
    );
    let global = scope_global(&globals).expect("the scope has a global object");
    let object: Rc<dyn Dispatch> = global;
    let retained = match engine
        .retain_object(object)
        .expect("the global object is retained")
    {
        RetainedValue::Object(value) => value,
        RetainedValue::Value(_) => panic!("the global object is not a value"),
    };
    engine
        .set_call_missing(retained.raw_id())
        .expect("the global object enables its missing handler");

    let read = run_scope(&engine, &globals, "return this.absentName;");
    assert!(
        matches!(read, Variant::Void),
        "the handler answers true without a value, so the read is void: {read:?}"
    );
    let calls = run_scope(&engine, &globals, "return calls;");
    assert_eq!(text(calls), "absentName;");
}

/// A single absent write or named call runs the global missing handler once,
/// and a handled write creates no member for the engine projection to follow.
///
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1358-1374 — PropSet calls
/// CallSetMissing once before it creates the member; reference/krkr2/cpp/core/
/// tjs2/tjsObject.cpp:1200-1229 — FuncCall reaches the missing member once for
/// an absent named call.
#[test]
fn global_missing_handler_runs_once_per_operation() {
    let _lock = vm_lock();
    let engine = engine();
    let globals = global_members();
    run_scope(
        &engine,
        &globals,
        "var count = 0;\n\
         var caught = 0;\n\
         function missing(set, name, value) {\n\
             global.count = global.count + 1;\n\
             return true;\n\
         }",
    );
    let global = scope_global(&globals).expect("the scope has a global object");
    let object: Rc<dyn Dispatch> = global;
    let retained = match engine
        .retain_object(object)
        .expect("the global object is retained")
    {
        RetainedValue::Object(value) => value,
        RetainedValue::Value(_) => panic!("the global object is not a value"),
    };
    engine
        .set_call_missing(retained.raw_id())
        .expect("the global object enables its missing handler");

    assert_eq!(
        text(run_scope(
            &engine,
            &globals,
            "this.absentWrite = 5; return count + '|';"
        )),
        "1|",
        "the absent write runs the missing handler once and creates no member"
    );
    assert_eq!(
        text(run_scope(
            &engine,
            &globals,
            "count = 0;\n\
             caught = 0;\n\
             try { this.absentCall(); } catch (e) { caught = 1; }\n\
             return count + '|' + caught;"
        )),
        "1|1",
        "the absent named call runs the missing handler once before its refusal"
    );
}

/// A context object runs its own missing handler for an absent member read and
/// for a named call.
///
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1295-1302 and :1200-1229 — a
/// context's PropGet and FuncCall check CallMissing, and FuncCall calls the
/// missing member before it reports the absent name;
/// reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2772-2825 — a context's
/// named call is its inherited custom-object call with the class's base walk.
#[test]
fn context_absent_read_and_named_call_run_its_own_missing_handler() {
    let _lock = vm_lock();
    let engine = Tjs2Engine::new().expect("the engine starts");
    engine
        .exec_script(
            "var calls = '';\n\
             class C {\n\
                 function missing(set, name, value) {\n\
                     global.calls = global.calls + name + ';';\n\
                     return true;\n\
                 }\n\
             }",
            "context_missing_setup",
        )
        .expect("the class is defined");
    let class = engine
        .eval("C", "context_missing_class")
        .expect("C is readable");
    assert!(matches!(&class, TjsValue::Object), "C is an object");
    let id = engine
        .retain_value_detached(&class)
        .expect("the class object is retained");
    engine
        .set_call_missing(id.raw_id())
        .expect("the class object enables its missing handler");

    let read = engine
        .eval("C.absentProp", "context_missing_read")
        .expect("the absent member read answers through the handler");
    assert_eq!(read, TjsValue::Void);
    let calls = engine
        .eval("calls", "context_missing_calls_after_read")
        .expect("the call log is readable");
    assert_eq!(calls, TjsValue::String("absentProp;".into()));

    engine
        .exec_script("C.absentWrite = 1;", "context_missing_write")
        .expect("the absent member write answers through the handler");
    let calls = engine
        .eval("calls", "context_missing_calls_after_write")
        .expect("the call log is readable");
    assert_eq!(calls, TjsValue::String("absentProp;absentWrite;".into()));

    let _ = engine
        .eval("C.absentCall()", "context_missing_call")
        .expect_err("the void member is not callable");
    let calls = engine
        .eval("calls", "context_missing_calls_after_call")
        .expect("the call log is readable");
    assert_eq!(
        calls,
        TjsValue::String("absentProp;absentWrite;absentCall;".into())
    );
}

/// A constructor member that carries a receiver runs with that receiver, not
/// the construction's object.
///
/// reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2916-2931 — CreateNew runs
/// the class body in the new object and calls the name-named member with that
/// object as objthis; reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1170-1185 and
/// reference/krkr2/cpp/core/tjs2/tjsObject.h:79-83 — the member's own receiver
/// wins over the call's objthis.
#[test]
fn a_bound_constructor_runs_with_its_own_receiver() {
    let _lock = vm_lock();
    let engine = Tjs2Engine::new().expect("the engine starts");
    let answer = engine
        .exec_script(
            r#"
class C {
    function C() { this.mark = "ran"; }
}
var holder = %[ mark: "holder" ];
C.C = (C.C incontextof holder);
var made = new C();
return holder.mark + "|" + typeof made.mark;
"#,
            "bound_constructor",
        )
        .expect("the construction runs");
    assert_eq!(answer, TjsValue::String("ran|undefined".into()));
}

static NATIVE_CONSTRUCTOR_CALLS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn native_constructor_bump(
    _engine: *mut c_void,
    _argc: c_int,
    _argv: *const Value,
    out: *mut Value,
    _out_error: *mut *mut c_char,
) -> c_int {
    NATIVE_CONSTRUCTOR_CALLS.fetch_add(1, Ordering::SeqCst);
    // SAFETY: the VM supplies a return slot valid for the call.
    unsafe {
        (*out).ty = VAL_VOID;
        (*out).integer = 0;
        (*out).real = 0.0;
        (*out).string = ptr::null();
    }
    0
}

/// A constructor member that is a native callable runs even though it is not a
/// script context.
///
/// reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2916-2931 — CreateNew calls
/// the class-named member through FuncCall; reference/krkr2/cpp/core/tjs2/
/// tjsObject.cpp:1170-1185 — TJSDefaultFuncCall invokes the object's FuncCall.
#[test]
fn a_native_constructor_member_runs() {
    let _lock = vm_lock();
    NATIVE_CONSTRUCTOR_CALLS.store(0, Ordering::SeqCst);
    let engine = Tjs2Engine::new().expect("the engine starts");
    engine
        .register_native_class(&NativeClassBuilder {
            name: "CtorProbe",
            methods: vec![NativeMethodDef {
                name: "bump",
                f: native_constructor_bump,
            }],
            properties: vec![],
        })
        .expect("the native class registers");
    let answer = engine
        .exec_script(
            r#"
class C {
    function C() { this.local = 1; }
}
C.C = CtorProbe.bump;
var made = new C();
return typeof made.local;
"#,
            "native_constructor",
        )
        .expect("the construction runs");
    assert_eq!(answer, TjsValue::String("undefined".into()));
    assert_eq!(
        NATIVE_CONSTRUCTOR_CALLS.load(Ordering::SeqCst),
        1,
        "the native constructor member ran once"
    );
}

/// REGMEMBER routes an absent member write through the receiver's missing set
/// handler and aborts the class body when that handler throws.
///
/// reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2708-2748 — the member
/// publication calls PropSetByVS with TJS_MEMBERENSURE|TJS_IGNOREPROP;
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1358-1374 — PropSet calls
/// CallSetMissing for an absent member before it creates the member.
#[test]
fn regmember_uses_the_receivers_missing_set_handler() {
    let _lock = vm_lock();
    let engine = Tjs2Engine::new().expect("the engine starts");
    engine
        .exec_script(
            r#"
var bodyRan = false;
class Mixin {
    function method() { return 7; }
    global.bodyRan = true;
}
class Receiver {
    function missing(set, name, value) {
        throw %[ kind: "MissingStop", name: name ];
    }
}
var receiver = new Receiver();
"#,
            "regmember_missing_setup",
        )
        .expect("the setup runs");
    let receiver = engine
        .eval("receiver", "regmember_missing_receiver")
        .expect("the receiver is readable");
    assert!(
        matches!(&receiver, TjsValue::Object),
        "receiver is an object"
    );
    let id = engine
        .retain_value_detached(&receiver)
        .expect("the receiver is retained");
    engine
        .set_call_missing(id.raw_id())
        .expect("the receiver enables its missing handler");
    let answer = engine
        .exec_script(
            r#"
var caught = "none";
try {
    (Mixin incontextof receiver)();
} catch (e) {
    caught = e.kind + ":" + e.name;
}
var after = "none";
try {
    var ignored = receiver.method;
    after = "present";
} catch (e) {
    after = e.kind;
}
return caught + "|" + after + "|" + bodyRan;
"#,
            "regmember_missing_call",
        )
        .expect("the class call is caught");
    let TjsValue::String(answer) = answer else {
        panic!("the answer is not a text");
    };
    assert!(
        answer.starts_with("MissingStop:"),
        "the missing set handler threw: {answer}"
    );
    assert!(
        answer.ends_with("|MissingStop|0"),
        "no member was published and the class body did not run: {answer}"
    );
}

/// REGMEMBER still publishes a class's members and rebinds their closures to an
/// ordinary receiver.
///
/// reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2708-2748 — each
/// non-static member is copied to the receiver with its closure rebound to it.
#[test]
fn regmember_publishes_onto_an_ordinary_receiver() {
    let _lock = vm_lock();
    let engine = Tjs2Engine::new().expect("the engine starts");
    let answer = engine
        .exec_script(
            r#"
class Mixin {
    var value = 7;
    function read() { return this.value; }
}
var receiver = %[];
(Mixin incontextof receiver)();
return receiver.read();
"#,
            "regmember_ordinary",
        )
        .expect("the class call runs");
    assert_eq!(answer, TjsValue::Integer(7));
}

/// The value a global missing handler throws crosses an absent named call into
/// the caller's catch unchanged, and the handler runs once.
///
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1200-1241 — a named call looks
/// the name up and routes it through the missing handler once;
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:413-451 — the handler's throw
/// escapes unchanged; reference/krkr2/cpp/core/base/ScriptMgnIntf.cpp:1474-1496
/// — the handler is enabled on the passed global object.
#[test]
fn global_missing_handler_throw_crosses_a_named_call() {
    let _lock = vm_lock();
    let engine = engine();
    let globals = global_members();
    run_scope(
        &engine,
        &globals,
        "global.count = 0;\n\
         global.caught = '';\n\
         global.marker = %[ tag: 'GlobalMarker' ];\n\
         global.describe = function(e) {\n\
             if (typeof e.tag != 'undefined') return e.tag;\n\
             if (typeof e.message != 'undefined') return 'NOTTHROWN:' + e.message;\n\
             return 'NOTTHROWN:' + typeof e;\n\
         };\n\
         function missing(set, name, value) {\n\
             global.count = global.count + 1;\n\
             throw global.marker;\n\
         }",
    );
    let global = scope_global(&globals).expect("the scope has a global object");
    let object: Rc<dyn Dispatch> = global;
    let retained = match engine
        .retain_object(object)
        .expect("the global object is retained")
    {
        RetainedValue::Object(value) => value,
        RetainedValue::Value(_) => panic!("the global object is not a value"),
    };
    engine
        .set_call_missing(retained.raw_id())
        .expect("the global object enables its missing handler");

    let answer = run_scope(
        &engine,
        &globals,
        "try { global.absentCall(); } catch (e) { global.caught = global.describe(e); }\n\
         return global.caught + '|' + global.count;",
    );
    assert_eq!(
        text(answer),
        "GlobalMarker|1",
        "the thrown value reaches the catch unchanged, once"
    );
}
