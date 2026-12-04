//! `win32_dialog` plugin — the `win32dialog.dll` Win32-dialog emulation.
//!
//! `win32dialog.dll` publishes one class, `WIN32Dialog`, with one instance
//! method, `messageBox(message, caption, type)`, whose body negates
//! `System.inform(message, caption, 2)` — looked up **on the `System` object
//! at call time**, so a script override of `System.inform` wins, `message`
//! and `caption` pass through unchanged (`void` when the call omitted them,
//! exactly like the script class' parameters), and `type` is ignored in
//! favour of the literal `2`.
//!
//! The Win32 environment is emulated rather than refused: the
//! message box is shown through the already-emulated [`System.inform`]
//! (the port logs the text and reports the first button), so `messageBox`
//! returns the emulated button result instead of raising an "unsupported"
//! typed error. The `!` is applied with the script language's `operator bool`
//! (shared through `natives::system::value_as_bool`), so a script override's
//! return value is negated exactly as the shipped engine would.
//!
//! The class is registered through the Rust member-table seam rather than by
//! running a script, so the behaviour is owned by compat, while the
//! script-visible surface — `new WIN32Dialog().messageBox(...)` — is the
//! same. When `System.inform` cannot be reached — `System` is not an object
//! or the member (native or a script override) throws — the member reports a
//! typed error rather than fabricating a result, so a broken host stays
//! visible; the shipped plugin propagates the same failure as an exception
//! thrown from the script body.
//!
//! [`System.inform`]: crate::natives::system
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::rc::Rc;

use tjs::native_seam::{self, MemberFn, NativeInstance};
use tjs::vm::runtime::bridge::retain_host_object;
use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{DetachedValue, NativeClass, Tjs2Engine, TjsValue};

use crate::native_util::services;
use crate::natives::system::{resolve, tjs_string_to_integer, value_as_bool};
use crate::script::{ScriptOptions, ScriptScope};
use crate::{CompatCtx, CompatError};

/// Empty per-object payload: `WIN32Dialog` carries no state beyond the
/// synthetic dialog behavior.
struct DialogInstance;

/// An engine-facing failure, with the text a script sees.
fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

/// A scalar slot carrying `value`, for the shared `operator bool` helper.
fn scalar_slot(value: &TjsValue) -> tjs::Value {
    let (ty, integer, real) = match value {
        TjsValue::Integer(value) => (tjs::VAL_INTEGER, *value, 0.0),
        TjsValue::Real(value) => (tjs::VAL_REAL, 0, *value),
        // Objects, `null` and retained handles are an object value for the
        // coercion; the exact pointer is irrelevant to it.
        TjsValue::Object | TjsValue::Retained(_) => (tjs::VAL_OBJECT, 0, 0.0),
        _ => (tjs::VAL_VOID, 0, 0.0),
    };
    tjs::Value {
        ty,
        integer,
        real,
        string: std::ptr::null(),
        array: std::ptr::null(),
        array_count: 0,
        retained: 0,
    }
}

/// `!value` for a native result: the dialog body negates the
/// `System.inform(...)` answer with the script `!` operator, i.e.
/// `operator bool` — integers and reals are non-zero, **strings parse their
/// leading number token**, void/`null` are false and every other object is
/// true. `natives::system::value_as_bool` carries that coercion, so an
/// override returning `"text"`, `7` or `void` is negated the same way.
fn tjs_not(value: &TjsValue) -> bool {
    if let TjsValue::String(text) = value {
        // `operator bool` on a string is `AsInteger() != 0`.
        return tjs_string_to_integer(text) == 0;
    }
    !value_as_bool(&scalar_slot(value))
}

/// Forward one `messageBox` argument to `System.inform` unchanged, so the
/// dialog body's parameters pass through verbatim: a call that omits an
/// argument forwards `void` (the script class' parameter is `void`), and an
/// object keeps its handle so the override sees the very same value.
///
/// The object's [`DetachedValue`] is returned alongside the argument so the
/// caller keeps it alive until the `System.inform` call returns.
fn forward_arg(
    host: &Tjs2Engine,
    services: &crate::CompatServices,
    what: &str,
    argument: Option<&Variant>,
) -> Result<(TjsValue, Option<DetachedValue>), ObjectError> {
    let Some(value) = argument else {
        return Ok((TjsValue::Void, None));
    };
    match value {
        Variant::Void => Ok((TjsValue::Void, None)),
        Variant::Integer(number) => Ok((TjsValue::Integer(*number), None)),
        Variant::Real(number) => Ok((TjsValue::Real(*number), None)),
        Variant::String(text) => Ok((TjsValue::String(text.to_string()), None)),
        // `null` models as `void` (both are false for `!`), and an octet is
        // not dialog text.
        Variant::Object(closure) => match closure.object() {
            None => Ok((TjsValue::Void, None)),
            Some(object) => {
                let retained = match object.engine_id() {
                    Some(id) => host.duplicate_retained(id).map_err(|error| {
                        engine_error(format!(
                            "WIN32Dialog.messageBox: cannot forward {what}: {error}"
                        ))
                    })?,
                    None => retain_host_object(host, object, &services.script_globals()).map_err(
                        |error| {
                            engine_error(format!(
                                "WIN32Dialog.messageBox: cannot forward {what}: {error}"
                            ))
                        },
                    )?,
                };
                let handle = retained.raw_id().as_ptr() as u64;
                Ok((TjsValue::Retained(handle), Some(retained)))
            }
        },
        Variant::Octet(_) => Ok((TjsValue::Void, None)),
    }
}

/// `WIN32Dialog.messageBox(message, caption, type)` → boolean.
///
/// The body is `!System.inform(message, caption, 2)`: `message`/`caption`
/// pass through as given (void when omitted), `type` is ignored in favour of
/// the literal `2`, `System` is resolved through the object on every call —
/// so a script override wins — and the result is negated with the script
/// `operator bool`. A failed member call is a typed error, which is the
/// exception the dialog body would propagate.
fn message_box(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "WIN32Dialog.messageBox: compat context is not bound",
        ));
    };
    let host = resolved.engine();
    let ctx = resolved.ctx();
    let bound = services(&ctx);
    // Resolve the `System` class object and call its `inform` member, so the
    // Win32 dialog and `System.inform` cannot diverge.
    let system = match ScriptScope::new(host, &ctx).evaluate(
        "System",
        "WIN32Dialog.messageBox",
        ScriptOptions::default(),
    ) {
        Ok(tjs::RetainedValue::Object(object)) => object,
        Ok(_) => {
            return Err(engine_error(
                "WIN32Dialog.messageBox: System is not an object",
            ));
        }
        Err(error) => {
            return Err(engine_error(format!(
                "WIN32Dialog.messageBox: cannot resolve System: {error}"
            )));
        }
    };
    let (message, message_retained) = forward_arg(host, bound, "message", arguments.first())?;
    let (caption, caption_retained) = forward_arg(host, bound, "caption", arguments.get(1))?;
    let result = host.call_member(
        system.raw_id(),
        "inform",
        &[message, caption, TjsValue::Integer(2)],
    );
    // The engine consumed any object retention while converting the
    // arguments; dropping the handles now is the idempotent release.
    drop(message_retained);
    drop(caption_retained);
    match result {
        // `return !System.inform(message, caption, 2);`
        Ok(value) => Ok(Variant::Integer(i64::from(tjs_not(&value)))),
        Err(error) => Err(engine_error(format!(
            "WIN32Dialog.messageBox: System.inform failed: {error}"
        ))),
    }
}

/// The one class object and member table this class publishes.
fn dialog_class(engine: *mut c_void) -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        (
            "messageBox",
            native_seam::instance(move |_payload: &mut DialogInstance, arguments, _objthis| {
                message_box(engine, arguments)
            }),
        ),
        ("finalize", native_seam::finalizer()),
    ];
    let class = NativeClass::new(
        "WIN32Dialog",
        Rc::new(()),
        table,
        Some(Rc::new(|class, _arguments| {
            let instance: Rc<dyn Dispatch> =
                NativeInstance::new(class, "WIN32Dialog", DialogInstance);
            native_seam::class_named_constructor(class, &instance, |_arguments| {
                Ok(DialogInstance)
            })?;
            Ok(Variant::Object(Closure::bound(instance)))
        })),
    );
    class.set_base_constructor(|class, receiver| {
        let instance = NativeInstance::new(class, "WIN32Dialog", DialogInstance);
        let native: Rc<dyn native_seam::NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        class.install_named_constructor(receiver, |_arguments, _instance| Ok(Variant::Void))?;
        Ok(Some(instance))
    });
    class
}

/// Register the `WIN32Dialog` class through the Rust member-table seam.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let engine = unsafe { ctx.engine() };
    ctx.register_rust_class(dialog_class(engine.raw() as *mut c_void))
}
