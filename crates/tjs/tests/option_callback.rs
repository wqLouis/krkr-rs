//! A callback that a native evaluation returns keeps the receiver it was read
//! with, and a plain function keeps its null context.
//!
//! Reference: a call hands the callee its closure receiver, or the caller's
//! receiver when the closure carries none
//! (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2114-2117`);
//! `Scripts.eval` writes the evaluated variant into its result, so the
//! closure receiver travels with it
//! (`reference/krkr2/cpp/core/base/ScriptMgnIntf.cpp:1412-1438`); and
//! `isNullContext` asks whether the closure's receiver is null
//! (`reference/krkr2/cpp/plugins/scriptsEx.cpp:496-500`). Rebinding a function
//! with `incontextof` changes the closure receiver
//! (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1272-1277`).

use std::rc::{Rc, Weak};
use std::sync::{Mutex, MutexGuard};

use tjs::vm::runtime::bridge::{CHandle, global_members};
use tjs::vm::runtime::engine::{ScriptOptions, run_with_members_options};
use tjs::vm::runtime::object::ObjectError;
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{NativeClass, RetainedValue, Tjs2Engine, native_seam};

/// The Rust executor is single-threaded; serialize the tests.
static VM_LOCK: Mutex<()> = Mutex::new(());

fn vm_lock() -> MutexGuard<'static, ()> {
    VM_LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// A native evaluation returning a retained object as a closure, the shape a
/// native result crosses back to script in.
fn retained_closure(weak: &Weak<Tjs2Engine>, expression: &str) -> Result<Variant, ObjectError> {
    let engine = weak.upgrade().ok_or_else(|| {
        ObjectError::Engine(TjsString::from("the native evaluation's engine is gone"))
    })?;
    let retained = engine
        .eval_retained(expression, "option_callback_eval")
        .map_err(|error| ObjectError::Engine(TjsString::from(error.to_string())))?;
    let RetainedValue::Object(object) = retained else {
        return Err(ObjectError::Engine(TjsString::from(
            "the native evaluation did not answer an object",
        )));
    };
    if engine
        .retained_is_null(object.raw_id())
        .map_err(|error| ObjectError::Engine(TjsString::from(error)))?
    {
        return Ok(Variant::Object(Closure::null()));
    }
    let handle = CHandle::new(Rc::new(engine.share()), object)?;
    Ok(Variant::Object(Closure::bound(Rc::new(handle))))
}

/// Whether the argument is a closure with no receiver of its own.
fn null_context(arguments: &[Variant]) -> bool {
    match arguments.first() {
        Some(Variant::Object(closure)) => closure.objthis().is_none(),
        _ => true,
    }
}

fn eval_class(weak: Weak<Tjs2Engine>) -> Rc<NativeClass> {
    NativeClass::new(
        "NativeEval",
        Rc::new(()),
        vec![
            (
                "eval",
                native_seam::static_member(move |_class, arguments, _objthis| {
                    let Some(Variant::String(expression)) = arguments.first() else {
                        return Err(ObjectError::Engine(TjsString::from(
                            "NativeEval.eval requires a text expression",
                        )));
                    };
                    retained_closure(&weak, &expression.to_string())
                }),
            ),
            (
                "isNullContext",
                native_seam::static_member(move |_class, arguments, _objthis| {
                    Ok(Variant::Integer(i64::from(null_context(arguments))))
                }),
            ),
        ],
        None,
    )
}

const SCRIPT: &str = r#"
class Mixin {
    var _inAudioVolumeUpdate = void;
    function onAudioVolumeChange(value) {
        return this._inAudioVolumeUpdate + value;
    }
}
class Host {
    function Host() {}
}
class Current {
    var _object;
    function Current(object) { _object = object; }
    function func(name) { return _object[name]; }
}
class Slider {
    var changefunc = void;
    var _inAudioVolumeUpdate = 7;
    function onChange(value) {
        var callback = this.changefunc;
        return callback(value);
    }
}
class Target {
    var _inAudioVolumeUpdate = 90;
    function Target() {}
}

var host = new Host();
(Mixin incontextof host)();
host._inAudioVolumeUpdate = 40;
var current = new Current(host);
var slider = new Slider();
slider.changefunc = NativeEval.eval("current.func(\"onAudioVolumeChange\")");
var method = slider.onChange(2);

var target = new Target();
var plain = NativeEval.eval("(function(value) { return this._inAudioVolumeUpdate + value; })");
var unbound = NativeEval.isNullContext(plain);
if (unbound) {
    plain = (plain incontextof target);
}
var complete = plain(2);
return method + "|" + unbound + "|" + complete;
"#;

#[test]
fn a_callback_returned_from_eval_keeps_its_receiver_and_null_context() {
    let _lock = vm_lock();
    let engine = Rc::new(Tjs2Engine::new().expect("the engine starts"));
    let globals = global_members();
    engine.attach_script_globals(Rc::clone(&globals));
    engine
        .register_rust_class(eval_class(Rc::downgrade(&engine)))
        .expect("the native evaluation class registers");
    let answer = run_with_members_options(
        Rc::clone(&engine),
        SCRIPT,
        "option_callback",
        globals,
        ScriptOptions::default(),
    )
    .unwrap_or_else(|failure| panic!("the Rust executor failed: {}", failure.diagnostic()));
    let Variant::String(text) = answer else {
        panic!("the answer is not a text");
    };
    assert_eq!(
        text.to_string(),
        "42|1|92",
        "a method keeps its receiver; a plain function keeps its null context"
    );
}
