//! Regression checks from the C5/C6 audit and differential fuzzing.

use std::sync::{Mutex, MutexGuard};

use tjs::vm::runtime::engine_core::EngineCore;
use tjs::vm::runtime::variant::Variant;
use tjs::{Tjs2Engine, TjsValue};

static VM_LOCK: Mutex<()> = Mutex::new(());

fn vm_lock() -> MutexGuard<'static, ()> {
    VM_LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn both(name: &str, script: &str) -> (String, String) {
    let _lock = vm_lock();
    let engine = Tjs2Engine::new().expect("the engine starts");
    let compiled = match engine.exec_script_cpp(script, name) {
        Ok(TjsValue::String(text)) => text,
        Ok(other) => panic!("the compiled engine answered {other:?}"),
        Err(error) => panic!("the compiled engine raised: {error}"),
    };
    let core = EngineCore::new();
    let executed = match core.run(script, name) {
        Ok(Variant::String(text)) => text.to_string(),
        Ok(other) => panic!("the Rust executor answered {other:?}"),
        Err(error) => panic!("the Rust executor raised: {error}"),
    };
    (compiled, executed)
}

// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:389-404 — Finalize invokes the
// finalize member before the members are deleted.
// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1572-1585 — Invalidate routes
// through _Finalize.
#[test]
fn invalidate_runs_a_custom_objects_finalize_member() {
    let (compiled, executed) = both(
        "invalidate_finalize",
        r#"
global.flag = 0;
function fin() { global.flag = 1; }
class C { }
var o = new C();
o.finalize = fin;
var result = invalidate o;
return "r=" + result + ":flag=" + global.flag;
"#,
    );
    assert_eq!(executed, compiled);
    assert_eq!(executed, "r=1:flag=1");
}

// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:365-404 — _Finalize guards
// re-entrance with IsInvalidating and sets IsInvalidated after Finalize.
// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1572-1585 — Invalidate routes
// through _Finalize.
#[test]
fn invalidate_does_not_reenter_finalize() {
    let (compiled, executed) = both(
        "invalidate_reentrant_finalize",
        r#"
class C { }
var o = new C();
o.x = 7;
global.count = 0;
global.inner = 0;
global.seen = 0;
function fin() {
    global.count = global.count + 1;
    global.inner = invalidate o;
    global.seen = o.x;
}
o.finalize = fin;
var outer = invalidate o;
var valid = 0;
if (isvalid o) {
    valid = 1;
}
return "outer=" + outer + ":inner=" + global.inner + ":count=" + global.count + ":seen=" + global.seen + ":valid=" + valid;
"#,
    );
    assert_eq!(executed, compiled);
    assert_eq!(executed, "outer=1:inner=1:count=1:seen=7:valid=0");
}

// reference/krkr2/cpp/core/tjs2/tjsDictionary.cpp:186-209 — the assign clear
// flag converts param[1] through tjs_int before comparing it with zero.
#[test]
fn dictionary_assign_clear_flag_uses_the_low_32_bits() {
    let (compiled, executed) = both(
        "dictionary_assign_clear_nan",
        r#"
var d = new Dictionary();
d.a = 3;
d.b = 1;
(Dictionary.assign incontextof d)(d, 0.0 / 0.0);
return d.a + "," + d.b;
"#,
    );
    assert_eq!(executed, compiled);
    assert_eq!(executed, "3,1");
}

// reference/krkr2/cpp/core/tjs2/tjsDictionary.cpp:567-598 — assignStruct clears
// the destination and ignores the enumeration refusal from an invalidated
// source.
#[test]
fn dictionary_assign_struct_ignores_an_invalidated_source() {
    let (compiled, executed) = both(
        "dictionary_assign_struct_invalid",
        r#"
var src = new Dictionary();
src.a = 1;
invalidate src;
var dst = new Dictionary();
dst.b = 2;
(Dictionary.assignStruct incontextof dst)(src);
return typeof dst.b;
"#,
    );
    assert_eq!(executed, compiled);
    assert_eq!(executed, "undefined");
}

// reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2314-2330 — charAt on an
// empty text answers the empty text before it converts its argument.
#[test]
fn char_at_on_empty_text_does_not_convert_the_argument() {
    let (compiled, executed) = both("char_at_empty", r#"return "".charAt(%[]);"#);
    assert_eq!(executed, compiled);
    assert_eq!(executed, "");
}

// reference/krkr2/cpp/core/tjs2/tjsRegExp.cpp:369-376 — match passes the
// unshifted target to GetResultArray even when start is nonzero.
#[test]
fn regexp_match_ignores_start_in_the_result_offsets() {
    let (compiled, executed) = both(
        "regexp_match_start",
        r#"
var re = new RegExp("b");
re.start = 1;
return re.match("abcabc")[0];
"#,
    );
    assert_eq!(executed, compiled);
    assert_eq!(executed, "a");
}

// reference/krkr2/cpp/core/tjs2/tjsMath.cpp:238-309 — max and min use explicit
// positive-zero and negative-zero branches.
#[test]
fn math_max_min_keep_the_signed_zero_branches() {
    let (compiled, executed) = both(
        "math_signed_zero",
        r#"
function neg(x) { return -x; }
var b = 0.0;
var a = neg(b);
return (1.0 / Math.max(a, b)) + "|" + (1.0 / Math.min(b, a));
"#,
    );
    assert_eq!(executed, compiled);
    assert_eq!(executed, "+Infinity|-Infinity");
}

// reference/krkr2/cpp/core/tjs2/tjsRandomGenerator.cpp:112-122 — construction
// stores the next offset without a range check.
#[test]
fn random_generator_accepts_an_out_of_range_next() {
    let (compiled, executed) = both(
        "random_next_negative",
        r#"
var g = new Math.RandomGenerator(1);
var d = g.serialize();
d.next = -1;
var h = new Math.RandomGenerator(d);
return "ok";
"#,
    );
    assert_eq!(executed, compiled);
    assert_eq!(executed, "ok");
}

// reference/krkr2/cpp/core/tjs2/tjsRegExp.cpp:71-131 —
// tTJSVariantClosure::FuncCall throws TJSNullAccess for a null replacement.
// reference/krkr2/cpp/core/tjs2/tjsError.h:263 — the null-access message.
#[test]
fn regexp_replace_by_null_raises_null_access() {
    let (compiled, executed) = both(
        "regexp_replace_null",
        r#"
var re = new RegExp("b");
try {
    re.replace("abc", null);
    return "served";
} catch (exception) {
    return exception.message;
}
"#,
    );
    assert_eq!(executed, compiled);
    assert_eq!(executed, "Accessing to nullptr object");
}

// reference/krkr2/cpp/core/tjs2/bison/tjsdate.y:188-190 — a time may start
// with am_or_pm before time_hms, and the date forms allow a time before the
// year.
#[test]
fn date_parser_accepts_leading_am_pm_before_time_in_year_last_form() {
    let (compiled, executed) = both(
        "date_leading_pm",
        r#"
var d = new Date("3 May PM 11:22:33 2004 GMT");
return "" + d.getTime();
"#,
    );
    assert_eq!(executed, compiled);
    assert_eq!(executed, "1083626553000");
}
