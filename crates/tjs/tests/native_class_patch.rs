//! The native class object's own members and the members its instances copy.
//!
//! reference/krkr2/cpp/core/tjs2/tjsNative.cpp:305-378 — constructing a native
//! class runs its member walk and copies every non-static member onto the new
//! object, binding a callable with no receiver to that object.
//! reference/krkr2/cpp/core/tjs2/tjsNative.cpp:330-368 — the class object's own
//! member map is the source of that copy, so a write or delete on the class
//! object changes the class object and the instances made afterwards.
//! reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1537-1552 — DeleteMember removes
//! one own member of the object it is called on.
//! reference/krkr2/cpp/core/tjs2/tjsMath.cpp:389-459 — the Math constants are
//! static properties whose setters refuse the write.

use std::sync::{Mutex, MutexGuard};

use tjs::{Tjs2Engine, TjsValue};

/// The C++ TJS2 VM is single-threaded; serialize the tests.
static VM_LOCK: Mutex<()> = Mutex::new(());

fn vm_lock() -> MutexGuard<'static, ()> {
    VM_LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Runs `script` through both executors and requires the same answer.
fn compare(name: &str, script: &str) -> String {
    let _lock = vm_lock();
    let script = format!("{script}\nreturn out;");
    let engine = Tjs2Engine::new().expect("the compiled engine starts");
    let compiled = engine
        .exec_script_cpp(&script, name)
        .map_err(|error| error.to_string());
    drop(engine);

    let engine = Tjs2Engine::new().expect("the Rust engine starts");
    let rust = engine
        .exec_script(&script, name)
        .map_err(|error| error.to_string());
    assert_eq!(rust, compiled, "{name}: the Rust executor's live answer");
    match compiled {
        Ok(value) => answer_text(value),
        Err(error) => panic!("{name}: the script raised: {error}"),
    }
}

/// The text form of a scalar answer.
fn answer_text(value: TjsValue) -> String {
    match value {
        TjsValue::String(text) => text,
        TjsValue::Integer(value) => value.to_string(),
        TjsValue::Real(value) => value.to_string(),
        TjsValue::Void => String::from("void"),
        other => panic!("the answer has no text form: {other:?}"),
    }
}

/// Deleting a method copied from a native class removes that instance's copy,
/// and a later write installs an ordinary own member.
///
/// reference/krkr2/cpp/core/tjs2/tjsNative.cpp:340-366 — the instance holds a
/// copy of each non-static class member.
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1537-1552 — the delete removes
/// the member from that instance.
#[test]
fn an_instance_delete_removes_its_copied_native_members() {
    assert_eq!(
        compare(
            "date_instance_delete",
            "var d = new Date(0); delete d.getTime; var out = typeof d.getTime;",
        ),
        "undefined"
    );
    assert_eq!(
        compare(
            "regexp_instance_delete",
            "var r = new RegExp(\"a\"); delete r.test; var out = typeof r.test;",
        ),
        "undefined"
    );
    assert_eq!(
        compare(
            "regexp_property_delete",
            "var r = new RegExp(\"a\"); delete r.start; var out = typeof r.start;",
        ),
        "undefined"
    );
    assert_eq!(
        compare(
            "exception_finalize_delete",
            "var e = new Exception(\"m\"); delete e.finalize; var out = typeof e.finalize;",
        ),
        "undefined"
    );
    assert_eq!(
        compare(
            "instance_reinstall_after_delete",
            "var d = new Date(0); delete d.getTime; d.getTime = 5;              var out = typeof d.getTime + \":\" + d.getTime;",
        ),
        "Integer:5"
    );
}

/// A write to a class object member replaces the class's own member; instances
/// already made keep their copy and instances made afterwards see the write.
///
/// reference/krkr2/cpp/core/tjs2/tjsNative.cpp:340-366 — construction copies
/// the class object's current members onto the new instance.
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1352-1395 — a class member write
/// replaces a method value in the class object's own map.
#[test]
fn a_class_object_patch_reaches_later_instances_only() {
    assert_eq!(
        compare(
            "regexp_class_patch_read",
            "RegExp.test = 5; var out = typeof RegExp.test + \":\" + RegExp.test;",
        ),
        "Integer:5"
    );
    assert_eq!(
        compare(
            "regexp_class_patch_new_instance",
            "RegExp.test = 5; var r = new RegExp(\"a\");              var out = typeof r.test + \":\" + r.test;",
        ),
        "Integer:5"
    );
    assert_eq!(
        compare(
            "regexp_class_patch_keeps_existing",
            "var r = new RegExp(\"a\"); RegExp.test = 5;              var out = typeof r.test + \":\" + RegExp.test;",
        ),
        "Object:5"
    );
    assert_eq!(
        compare(
            "date_class_patch_new_instance",
            "Date.getTime = 5; var d = new Date(0);              var out = typeof d.getTime + \":\" + d.getTime;",
        ),
        "Integer:5"
    );
    assert_eq!(
        compare(
            "generator_class_patch_new_instance",
            "Math.RandomGenerator.random32 = 5; var g = new Math.RandomGenerator(1);              var out = typeof g.random32 + \":\" + g.random32;",
        ),
        "Integer:5"
    );
    assert_eq!(
        compare(
            "exception_class_patch_new_instance",
            "Exception.finalize = 5; var e = new Exception(\"m\");              var out = typeof e.finalize + \":\" + e.finalize;",
        ),
        "Integer:5"
    );
}

/// Deleting a class object's own member removes it from the class object and
/// from later instances; a later write installs a plain member again.
///
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1537-1552 — deleting an own
/// member removes it from the class object's map.
/// reference/krkr2/cpp/core/tjs2/tjsNative.cpp:340-366 — a later instance only
/// copies the members the class object still holds.
#[test]
fn deleting_a_class_member_removes_it_from_later_instances() {
    assert_eq!(
        compare(
            "delete_class_member",
            "delete RegExp.test; var out = typeof RegExp.test;",
        ),
        "undefined"
    );
    assert_eq!(
        compare(
            "delete_class_member_new_instance",
            "delete RegExp.test; var r = new RegExp(\"a\");              var out = typeof r.test;",
        ),
        "undefined"
    );
    assert_eq!(
        compare(
            "patch_then_delete_class_member",
            "RegExp.test = 5; delete RegExp.test; var out = typeof RegExp.test;",
        ),
        "undefined"
    );
    assert_eq!(
        compare(
            "delete_then_write_class_member",
            "delete RegExp.test; RegExp.test = 5; var out = RegExp.test;",
        ),
        "5"
    );
    assert_eq!(
        compare(
            "delete_math_method_new_instance",
            "delete Math.abs; var m = new Math(); var out = typeof m.abs;",
        ),
        "undefined"
    );
    assert_eq!(
        compare(
            "delete_class_constructor_member",
            "delete Date.Date; var d = new Date(0); var out = typeof d.Date;",
        ),
        "undefined"
    );
}

/// The Math constants are getter-only class properties, and RegExp.last is the
/// same shape.
///
/// reference/krkr2/cpp/core/tjs2/tjsMath.cpp:389-459 — every constant has a
/// getter and TJS_DENY_NATIVE_PROP_SETTER.
/// reference/krkr2/cpp/core/tjs2/tjsRegExp.cpp:607-616 — last is a static
/// property with a refusing setter.
#[test]
fn class_static_properties_refuse_writes() {
    assert_eq!(
        compare(
            "math_pi_write_refused",
            "var out = \"\"; try { Math.PI = \"x\"; } \
             catch (e) { out = e.message; }",
        ),
        "Invalid operation for Read-only or Write-only property"
    );
    for constant in [
        "E", "LOG2E", "LOG10E", "LN10", "LN2", "PI", "SQRT1_2", "SQRT2",
    ] {
        assert_eq!(
            compare(
                &format!("math_{constant}_write_refused"),
                &format!(
                    "var out = \"\"; try {{ Math.{constant} = 1; }} \
                     catch (e) {{ out = e.message; }}"
                ),
            ),
            "Invalid operation for Read-only or Write-only property"
        );
    }
    assert_eq!(
        compare(
            "regexp_last_write_refused",
            "var out = \"\"; try { RegExp.last = 5; } \
             catch (e) { out = e.message; }",
        ),
        "Invalid operation for Read-only or Write-only property"
    );
    assert_eq!(
        compare(
            "delete_math_constant",
            "delete Math.PI; var out = typeof Math.PI;",
        ),
        "undefined"
    );
}

/// Calling a class member whose value a script replaced with a plain value
/// reports the language's not-callable message.
///
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1170-1193 — a class member whose
/// value is not an object answers TJS_E_INVALIDTYPE.
/// reference/krkr2/cpp/core/tjs2/tjsError.h:270 — its message text.
#[test]
fn an_overwritten_class_method_is_not_callable() {
    assert_eq!(
        compare(
            "math_abs_void_call",
            "Math.abs = void; var out = \"\"; try { Math.abs(); } \
             catch (e) { out = e.message; }",
        ),
        "Not a function or invalid method/property type"
    );
    assert_eq!(
        compare(
            "math_abs_value_call",
            "Math.abs = 5; var out = \"\"; try { Math.abs(); } \
             catch (e) { out = e.message; }",
        ),
        "Not a function or invalid method/property type"
    );
}

/// Construction calls the class object's own member named after the class on
/// the new instance: a callable replacement runs with the construction's
/// arguments and the new instance as receiver, and its answer is ignored.
///
/// reference/krkr2/cpp/core/tjs2/tjsNative.cpp:380-426 — CreateNew runs the
/// class's member initialization and then `FuncCall(0, ClassName, ..., dsp,
/// numparams, param)` on the class object with the new instance as receiver.
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1170-1193 — the member value is
/// invoked through TJSDefaultFuncCall.
/// reference/krkr2/cpp/core/tjs2/tjsNative.cpp:337-366 — the member copy binds
/// a callable with no receiver to the new instance.
#[test]
fn an_overwritten_class_name_constructor_runs_on_construction() {
    assert_eq!(
        compare(
            "date_class_constructor_override",
            "Date.Date = function(a, b) { this.tag = a + \":\" + b; 
             global.seen = this; }; var d = new Date(2020, 5); 
             var out = d.tag + \":\" + (seen === d) + \":\" + d.getTime();",
        ),
        "2020:5:1:0"
    );
    assert_eq!(
        compare(
            "regexp_class_constructor_override",
            "RegExp.RegExp = function(a) { this.tag = a; }; 
             var r = new RegExp(\"abc\"); var out = r.tag + \":\" + typeof r.test;",
        ),
        "abc:Object"
    );
    assert_eq!(
        compare(
            "math_class_constructor_override",
            "Math.Math = function(a) { this.tag = a; }; 
             var m = new Math(7); var out = m.tag + \":\" + typeof m.finalize;",
        ),
        "7:Object"
    );
    assert_eq!(
        compare(
            "exception_class_constructor_override",
            "Exception.Exception = function(a) { this.tag = a; }; 
             var e = new Exception(\"m\"); 
             var out = typeof e.tag + \":\" + e.tag + \":\" + typeof e.message;",
        ),
        "String:m:undefined"
    );
    assert_eq!(
        compare(
            "generator_class_constructor_override",
            "Math.RandomGenerator.RandomGenerator = function(a) { this.tag = a; }; 
             var g = new Math.RandomGenerator(1); 
             var out = typeof g.tag + \":\" + g.tag;",
        ),
        "Integer:1"
    );
    assert_eq!(
        compare(
            "class_constructor_return_is_ignored",
            "Date.Date = function(a) { this.tag = a; return 9; }; 
             var d = new Date(2020); var out = typeof d + \":\" + d.tag;",
        ),
        "Object:2020"
    );
    assert_eq!(
        compare(
            "class_constructor_member_is_bound",
            "Date.Date = function(a) { this.tag = a; }; 
             var d = new Date(1); var f = d.Date; f(9); var out = d.tag;",
        ),
        "9"
    );
}

/// An overridden constructor called from a method or a callback resolves the
/// script's globals against the global object, not the frame's receiver.
///
/// reference/krkr2/cpp/core/tjs2/tjsNative.cpp:381-426 — CreateNew runs the
/// class-name constructor through FuncCall in the constructing script's
/// execution scope, so the constructor's `global` is the script global.
#[test]
fn an_overridden_constructor_resolves_globals_from_the_script_scope() {
    assert_eq!(
        compare(
            "class_constructor_in_method_scope",
            "Date.Date = function(a) { global.g = a; this.tag = a; }; 
             class C { function C() {} function go() { return new Date(2020); } } 
             var c = new C(); var d = c.go(); var out = d.tag + \":\" + g;",
        ),
        "2020:2020"
    );
    assert_eq!(
        compare(
            "class_constructor_in_callback_scope",
            "class C { function C() {} function call(f) { return f(); } } 
             function make() { return new Date(2020); } 
             Date.Date = function(a) { global.g = a; this.tag = a; }; 
             var c = new C(); var d = c.call(make); var out = d.tag + \":\" + g;",
        ),
        "2020:2020"
    );
}

/// A value an overwritten class-name constructor throws crosses the
/// construction unchanged, keeping its kind, value and message.
///
/// reference/krkr2/cpp/core/tjs2/tjsNative.cpp:381-426 — CreateNew calls the
/// class-name member through FuncCall, so a throw inside the constructor
/// propagates out of the construction.
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1170-1193 — the member call's
/// failure is the script's own.
#[test]
fn a_class_name_constructor_throw_crosses_construction() {
    assert_eq!(
        compare(
            "date_class_constructor_throw_string",
            "var out = \"\"; Date.Date = function(a) { throw \"boom\"; }; 
             try { new Date(0); } catch (e) { out = typeof e + \":\" + e; }",
        ),
        "String:boom"
    );
    assert_eq!(
        compare(
            "date_class_constructor_throw_exception",
            "var out = \"\"; Date.Date = function(a) { 
             var o = new Exception(\"boom\"); global.thrown = o; throw o; }; 
             try { new Date(0); } catch (e) { 
             out = typeof e + \":\" + e.message + \":\" + (e === thrown); }",
        ),
        "Object:boom:1"
    );
    assert_eq!(
        compare(
            "regexp_class_constructor_throw_string",
            "var out = \"\"; RegExp.RegExp = function(a) { throw \"re\"; }; 
             try { new RegExp(\"a\"); } catch (e) { out = typeof e + \":\" + e; }",
        ),
        "String:re"
    );
    assert_eq!(
        compare(
            "date_class_constructor_throw_object",
            "var out = \"\"; Date.Date = function(a) { 
             var o = %[m: \"boom\"]; global.thrown = o; throw o; }; 
             try { new Date(0); } catch (e) { out = typeof e + \":\" + (e === thrown); }",
        ),
        "Object:1"
    );
}

/// A class-name member replaced with a non-callable value refuses the
/// construction with the language's not-callable error.
///
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1170-1193 — a non-object member
/// value answers TJS_E_INVALIDTYPE.
/// reference/krkr2/cpp/core/tjs2/tjsError.h:270 — its message text.
#[test]
fn a_non_callable_class_name_constructor_refuses_construction() {
    assert_eq!(
        compare(
            "date_class_constructor_scalar_override",
            "Date.Date = 5; var out = \"\"; try { new Date(0); } 
             catch (e) { out = e.message; }",
        ),
        "Not a function or invalid method/property type"
    );
    assert_eq!(
        compare(
            "date_class_constructor_object_override",
            "Date.Date = new Dictionary(); var out = \"\"; try { new Date(0); } 
             catch (e) { out = e.message; }",
        ),
        "Not a function or invalid method/property type"
    );
}

/// A deleted class-name constructor member succeeds as a missing constructor
/// and leaves the native instance with its default state.
///
/// reference/krkr2/cpp/core/tjs2/tjsNative.cpp:420-425 — a missing named
/// constructor member is accepted as success.
/// reference/krkr2/cpp/core/tjs2/tjsDate.cpp:36-38 — the date native instance
/// starts with no constructor run.
#[test]
fn a_deleted_class_name_constructor_leaves_the_default_instance() {
    assert_eq!(
        compare(
            "deleted_class_constructor_default_instance",
            "delete Date.Date; var d = new Date(0); 
             var out = typeof d.Date + \":\" + d.getTime();",
        ),
        "undefined:0"
    );
}

/// A native class construction copies the class object's current non-static
/// members, so Math instances carry its finalizer, constructor and generator
/// but not its static methods or constants.
///
/// reference/krkr2/cpp/core/tjs2/tjsNative.cpp:340-366 — only non-static
/// members are copied to an instance.
/// reference/krkr2/cpp/core/tjs2/tjsMath.cpp:99-110 — the constructor and
/// finalizer are non-static while the methods and constants are static.
#[test]
fn a_math_instance_copies_the_non_static_class_members() {
    assert_eq!(
        compare(
            "math_instance_members",
            "var m = new Math(); var out = typeof m.finalize + \":\" + \
             typeof m.Math + \":\" + typeof m.abs + \":\" + \
             typeof m.PI + \":\" + typeof m.RandomGenerator;",
        ),
        "Object:Object:undefined:undefined:Object"
    );
    assert_eq!(
        compare(
            "math_instance_after_method_patch",
            "Math.abs = 5; var m = new Math(); \
             var out = typeof m.abs + \":\" + m.abs;",
        ),
        "Integer:5"
    );
}

/// A catch handler's object is made from the global name `Exception`, so the
/// name's current value decides how a raise reaches the handler.
///
/// reference/krkr2/cpp/core/tjs2/tjsError.cpp:24-52 — TJSGetExceptionObject
/// reads global `Exception`, converts it to an object closure, constructs it
/// with the message, and sets the trace when the failure carries one.
/// reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1355-1375 — the catch
/// handler receives the object the global name builds.
#[test]
fn the_catch_object_comes_from_the_global_exception_name() {
    let _lock = vm_lock();
    let cases: &[(&str, &str, Result<&str, &str>)] = &[
        (
            "catch_null_exception",
            "global.Exception = null; var out = \"\"; try { null.y; } catch (e) { out = \"caught\"; }",
            Err("Accessing to nullptr object"),
        ),
        (
            "catch_void_exception",
            "global.Exception = void; var out = \"\"; try { null.y; } catch (e) { out = \"caught\"; }",
            Err("Cannot convert the variable type (() to Object)"),
        ),
        (
            "catch_int_exception",
            "global.Exception = 5; var out = \"\"; try { null.y; } catch (e) { out = \"caught\"; }",
            Err("Cannot convert the variable type ((int)5 to Object)"),
        ),
        (
            "catch_text_exception",
            "global.Exception = \"s\"; var out = \"\"; try { null.y; } catch (e) { out = \"caught\"; }",
            Err("Cannot convert the variable type ((string)\"s\" to Object)"),
        ),
        (
            "catch_dictionary_exception",
            "global.Exception = new Dictionary(); var out = \"\"; try { null.y; } catch (e) { out = \"caught\"; }",
            Err("Cannot convert exception because \"Exception\" does not exist"),
        ),
        (
            "catch_function_exception",
            "global.Exception = function(m) { this.message = m; }; var out = \"\"; try { null.y; } catch (e) { out = \"caught\"; }",
            Err("Cannot convert exception because \"Exception\" does not exist"),
        ),
        (
            "catch_deleted_exception",
            "delete global.Exception; var out = \"\"; try { null.y; } catch (e) { out = \"caught\"; }",
            Err("Cannot convert exception because \"Exception\" does not exist"),
        ),
        (
            "catch_script_class_exception",
            "class E { function E(m) { this.message = m; } } global.Exception = E; var out = \"\"; try { null.y; } catch (e) { out = \"caught:\" + typeof e + \":\" + e.message; }",
            Ok("caught:Object:Accessing to nullptr object"),
        ),
    ];
    for (name, script, expected) in cases {
        let script = format!("{script}\nreturn out;");
        let engine = Tjs2Engine::new().expect("the compiled engine starts");
        let compiled = engine
            .exec_script_cpp(&script, name)
            .map(answer_text)
            .map_err(|error| error.to_string());
        drop(engine);
        let engine = Tjs2Engine::new().expect("the Rust engine starts");
        let rust = engine
            .exec_script(&script, name)
            .map(answer_text)
            .map_err(|error| error.to_string());
        match expected {
            Ok(text) => {
                assert_eq!(rust.as_deref(), Ok(*text), "{name}: the Rust answer");
                assert_eq!(
                    compiled.as_deref(),
                    Ok(*text),
                    "{name}: the compiled answer"
                );
            }
            Err(message) => {
                let rust = rust.expect_err("the Rust run reports the failure");
                let compiled = compiled.expect_err("the compiled run reports the failure");
                assert!(rust.ends_with(message), "{name}: Rust said {rust:?}");
                assert!(
                    compiled.ends_with(message),
                    "{name}: the compiled side said {compiled:?}"
                );
            }
        }
    }
}

/// The global object enumerates its names in the engine's hash order, and the
/// class object that belongs to `Math` is not also a global name.
///
/// reference/krkr2/cpp/core/tjs2/tjs.cpp:139-191 — the global object starts
/// with its own bucket count and registers Array, Dictionary, Date, Math,
/// Exception and RegExp, with RandomGenerator inside Math.
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1094-1114 — enumeration walks
/// the buckets in index order and each chain head first.
#[test]
fn the_global_member_order_matches_the_engines() {
    compare(
        "global_enumeration_order",
        "var a = []; a.assign(global); var names = []; \
         for (var i = 0; i < a.count; i = i + 2) { names.push(a[i]); } \
         var out = names.join(\",\");",
    );
    assert_eq!(
        compare(
            "global_reaches_random_generator_only_through_math",
            "var out = typeof global.RandomGenerator + \":\" + typeof Math.RandomGenerator;",
        ),
        "undefined:Object"
    );
}
