//! Marshalling helpers shared by the `motion_player` native callbacks.
//!
//! Every callback funnels through one of the `get_*` / `set_*` / `method_*`
//! entry points below. They resolve the process-wide engine binding, recover
//! the Rust instance payload and translate the result back into the raw
//! `tjs2_value` ABI slot. Keeping the unsafe pointer code here lets the
//! per-member callbacks stay one-line closures.
#![allow(unsafe_code)]

use std::ffi::{c_char, c_int, c_void};
use std::ptr;

use tjs::{TjsValue, VAL_INTEGER, VAL_REAL, VAL_STRING, Value};

use crate::native_util::{args, report_error, set_bool, set_int, set_void, value_as_string};
use crate::natives::construct;
use crate::natives::system::{resolve, value_as_bool, value_as_i64};
use crate::script::{ScriptOptions, ScriptScope};

/// Error message used whenever the compat binding has gone away.
pub(crate) const NO_BINDING: &str = "motionplayer: compat context is not bound";

/// The reference `ncbind` argument-count gate
/// (`reference/cpp/core/plugin/ncbind.hpp:1178`): a native method registered
/// with `NCB_METHOD` fails with `TJS_E_BADPARAMCOUNT` when the script passes
/// fewer arguments than the C++ arity. The compat callbacks surface the same
/// failure as a typed callback error instead of silently substituting a
/// default.
pub(crate) fn require_args(args: &[Value], min: usize, method: &str) -> Result<(), String> {
    if args.len() < min {
        Err(format!("{method}: bad parameter count"))
    } else {
        Ok(())
    }
}

/// Recover the mutable instance payload.
///
/// # Safety
/// `instance` must be the live payload produced by the matching `create`
/// callback (the VM guarantees this for the duration of the call).
pub(crate) unsafe fn inst_mut<'a, T>(instance: *mut c_void) -> Option<&'a mut T> {
    if instance.is_null() {
        None
    } else {
        // SAFETY: the caller upholds the payload contract above.
        Some(unsafe { &mut *(instance as *mut T) })
    }
}

/// Recover the shared instance payload.
///
/// # Safety
/// See [`inst_mut`].
pub(crate) unsafe fn inst_ref<'a, T>(instance: *mut c_void) -> Option<&'a T> {
    if instance.is_null() {
        None
    } else {
        // SAFETY: the caller upholds the payload contract above.
        Some(unsafe { &*(instance as *const T) })
    }
}

/// TJS `AsReal` coercion for integer/real/string values.
pub(crate) fn value_as_f64(v: &Value) -> f64 {
    match v.ty {
        VAL_INTEGER => v.integer as f64,
        VAL_REAL => v.real,
        VAL_STRING => crate::natives::system::tjs_string_to_real(&value_as_string(v)),
        _ => 0.0,
    }
}

/// Write a real into an out slot.
pub(crate) fn set_real(out: *mut Value, value: f64) {
    if out.is_null() {
        return;
    }
    // SAFETY: the trampoline passes a valid out slot for the call.
    unsafe {
        (*out).ty = VAL_REAL;
        (*out).integer = 0;
        (*out).real = value;
        (*out).string = ptr::null();
        (*out).array = ptr::null();
        (*out).array_count = 0;
        (*out).retained = 0;
    }
}

/// Write a string into an out slot, keeping the bytes alive in the per-engine
/// scratch buffer.
pub(crate) fn set_string(ctx: &crate::CompatCtx, out: *mut Value, text: &str) {
    if out.is_null() {
        return;
    }
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    let mut scratch = services.state::<super::MotionState>();
    scratch.string.clear();
    scratch.string.extend_from_slice(text.as_bytes());
    scratch.string.push(0);
    // SAFETY: the trampoline passes a valid out slot for the call.
    unsafe {
        (*out).ty = VAL_STRING;
        (*out).integer = 0;
        (*out).real = 0.0;
        (*out).string = scratch.string.as_ptr() as *const c_char;
        (*out).array = ptr::null();
        (*out).array_count = 0;
        (*out).retained = 0;
    }
}

/// A fresh TJS array: the VM's own array class, the object an array literal
/// produces.
pub(crate) fn new_array(ctx: &crate::CompatCtx) -> Result<tjs::DetachedValue, String> {
    // SAFETY: `ctx` is only created for a bound, live engine, so its VM pointer is valid for `new_array`.
    construct::array(unsafe { ctx.engine() })
}

/// A fresh TJS dictionary: the VM's own dictionary class, the object a
/// dictionary literal produces.
pub(crate) fn new_dictionary(ctx: &crate::CompatCtx) -> Result<tjs::DetachedValue, String> {
    // SAFETY: `ctx` is only created for a bound, live engine, so its VM pointer is valid for `new_dictionary`.
    construct::dictionary(unsafe { ctx.engine() })
}

/// Build a TJS array holding `values`.
pub(crate) fn array_of(
    ctx: &crate::CompatCtx,
    values: &[TjsValue],
) -> Result<tjs::DetachedValue, String> {
    // SAFETY: `ctx` is only created for a bound, live engine, so its VM pointer is valid for `array_of`.
    construct::array_of(unsafe { ctx.engine() }, values)
}

/// Getter helper for a `f64` member.
pub(crate) fn get_real<T>(
    engine: *mut c_void,
    instance: *mut c_void,
    out: *mut Value,
    out_error: *mut *mut c_char,
    f: impl FnOnce(&T) -> f64,
) -> c_int {
    let Some(_res) = resolve(engine) else {
        return report_error(out_error, NO_BINDING);
    };
    // SAFETY: the VM guarantees the live payload.
    let Some(inst) = (unsafe { inst_ref::<T>(instance) }) else {
        return report_error(out_error, "motionplayer: null instance");
    };
    set_real(out, f(inst));
    0
}

/// Setter helper for a `f64` member.
pub(crate) fn set_real_member<T>(
    engine: *mut c_void,
    instance: *mut c_void,
    value: *const Value,
    out_error: *mut *mut c_char,
    f: impl FnOnce(&mut T, f64),
) -> c_int {
    let Some(_res) = resolve(engine) else {
        return report_error(out_error, NO_BINDING);
    };
    // SAFETY: the VM guarantees the live payload.
    let Some(inst) = (unsafe { inst_mut::<T>(instance) }) else {
        return report_error(out_error, "motionplayer: null instance");
    };
    // SAFETY: the VM passes a valid value for the duration of the call.
    let v = if value.is_null() {
        0.0
    } else {
        match unsafe { &*value }.ty {
            VAL_REAL => unsafe { (*value).real },
            VAL_INTEGER => unsafe { (*value).integer as f64 },
            // SAFETY: `value` is the valid `Value` the caller holds for this call.
            VAL_STRING => {
                crate::natives::system::tjs_string_to_real(&value_as_string(unsafe { &*value }))
            }
            _ => 0.0,
        }
    };
    f(inst, v);
    0
}

/// Getter helper for an integer member.
pub(crate) fn get_int<T>(
    engine: *mut c_void,
    instance: *mut c_void,
    out: *mut Value,
    out_error: *mut *mut c_char,
    f: impl FnOnce(&T) -> i64,
) -> c_int {
    let Some(_res) = resolve(engine) else {
        return report_error(out_error, NO_BINDING);
    };
    // SAFETY: the VM guarantees the live payload.
    let Some(inst) = (unsafe { inst_ref::<T>(instance) }) else {
        return report_error(out_error, "motionplayer: null instance");
    };
    set_int(out, f(inst));
    0
}

/// Setter helper for an integer member.
pub(crate) fn set_int_member<T>(
    engine: *mut c_void,
    instance: *mut c_void,
    value: *const Value,
    out_error: *mut *mut c_char,
    f: impl FnOnce(&mut T, i64),
) -> c_int {
    let Some(_res) = resolve(engine) else {
        return report_error(out_error, NO_BINDING);
    };
    // SAFETY: the VM guarantees the live payload.
    let Some(inst) = (unsafe { inst_mut::<T>(instance) }) else {
        return report_error(out_error, "motionplayer: null instance");
    };
    // SAFETY: the VM passes a valid value for the duration of the call.
    let v = if value.is_null() {
        0
    } else {
        value_as_i64(unsafe { &*value })
    };
    f(inst, v);
    0
}

/// Getter helper for a boolean member.
pub(crate) fn get_bool<T>(
    engine: *mut c_void,
    instance: *mut c_void,
    out: *mut Value,
    out_error: *mut *mut c_char,
    f: impl FnOnce(&T) -> bool,
) -> c_int {
    let Some(_res) = resolve(engine) else {
        return report_error(out_error, NO_BINDING);
    };
    // SAFETY: the VM guarantees the live payload.
    let Some(inst) = (unsafe { inst_ref::<T>(instance) }) else {
        return report_error(out_error, "motionplayer: null instance");
    };
    set_bool(out, f(inst));
    0
}

/// Setter helper for a boolean member.
pub(crate) fn set_bool_member<T>(
    engine: *mut c_void,
    instance: *mut c_void,
    value: *const Value,
    out_error: *mut *mut c_char,
    f: impl FnOnce(&mut T, bool),
) -> c_int {
    let Some(_res) = resolve(engine) else {
        return report_error(out_error, NO_BINDING);
    };
    // SAFETY: the VM guarantees the live payload.
    let Some(inst) = (unsafe { inst_mut::<T>(instance) }) else {
        return report_error(out_error, "motionplayer: null instance");
    };
    // SAFETY: the VM passes a valid value for the duration of the call.
    let v = if value.is_null() {
        false
    } else {
        value_as_bool(unsafe { &*value })
    };
    f(inst, v);
    0
}

/// Getter helper for a string member.
pub(crate) fn get_string<T>(
    engine: *mut c_void,
    instance: *mut c_void,
    out: *mut Value,
    out_error: *mut *mut c_char,
    f: impl FnOnce(&T) -> String,
) -> c_int {
    let Some(res) = resolve(engine) else {
        return report_error(out_error, NO_BINDING);
    };
    // SAFETY: the VM guarantees the live payload.
    let Some(inst) = (unsafe { inst_ref::<T>(instance) }) else {
        return report_error(out_error, "motionplayer: null instance");
    };
    set_string(&res.ctx(), out, &f(inst));
    0
}

/// Setter helper for a string member.
pub(crate) fn set_string_member<T>(
    engine: *mut c_void,
    instance: *mut c_void,
    value: *const Value,
    out_error: *mut *mut c_char,
    f: impl FnOnce(&mut T, String),
) -> c_int {
    let Some(_res) = resolve(engine) else {
        return report_error(out_error, NO_BINDING);
    };
    // SAFETY: the VM guarantees the live payload.
    let Some(inst) = (unsafe { inst_mut::<T>(instance) }) else {
        return report_error(out_error, "motionplayer: null instance");
    };
    // SAFETY: the VM passes a valid value for the duration of the call.
    let v = if value.is_null() {
        String::new()
    } else {
        value_as_string(unsafe { &*value })
    };
    f(inst, v);
    0
}

/// Instance method helper for a `void` return.
pub(crate) fn method_void<T>(
    engine: *mut c_void,
    instance: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
    f: impl FnOnce(&mut T, &[Value], &crate::CompatCtx) -> Result<(), String>,
) -> c_int {
    let Some(res) = resolve(engine) else {
        return report_error(out_error, NO_BINDING);
    };
    // SAFETY: the VM guarantees the live payload.
    let Some(inst) = (unsafe { inst_mut::<T>(instance) }) else {
        return report_error(out_error, "motionplayer: null instance");
    };
    // SAFETY: the trampoline guarantees `argc` valid entries for the call.
    let arguments = unsafe { args(argv, argc) };
    match f(inst, arguments, &res.ctx()) {
        Ok(()) => {
            set_void(out);
            0
        }
        Err(error) => report_error(out_error, &error),
    }
}

/// Instance method helper for an integer return.
pub(crate) fn method_int<T>(
    engine: *mut c_void,
    instance: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
    f: impl FnOnce(&mut T, &[Value], &crate::CompatCtx) -> Result<i64, String>,
) -> c_int {
    let Some(res) = resolve(engine) else {
        return report_error(out_error, NO_BINDING);
    };
    // SAFETY: the VM guarantees the live payload.
    let Some(inst) = (unsafe { inst_mut::<T>(instance) }) else {
        return report_error(out_error, "motionplayer: null instance");
    };
    // SAFETY: the trampoline guarantees `argc` valid entries for the call.
    let arguments = unsafe { args(argv, argc) };
    match f(inst, arguments, &res.ctx()) {
        Ok(v) => {
            set_int(out, v);
            0
        }
        Err(error) => report_error(out_error, &error),
    }
}

/// Instance method helper for a `f64` return.
pub(crate) fn method_real<T>(
    engine: *mut c_void,
    instance: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
    f: impl FnOnce(&mut T, &[Value], &crate::CompatCtx) -> Result<f64, String>,
) -> c_int {
    let Some(res) = resolve(engine) else {
        return report_error(out_error, NO_BINDING);
    };
    // SAFETY: the VM guarantees the live payload.
    let Some(inst) = (unsafe { inst_mut::<T>(instance) }) else {
        return report_error(out_error, "motionplayer: null instance");
    };
    // SAFETY: the trampoline guarantees `argc` valid entries for the call.
    let arguments = unsafe { args(argv, argc) };
    match f(inst, arguments, &res.ctx()) {
        Ok(v) => {
            set_real(out, v);
            0
        }
        Err(error) => report_error(out_error, &error),
    }
}

/// Instance method helper for a boolean return.
pub(crate) fn method_bool<T>(
    engine: *mut c_void,
    instance: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
    f: impl FnOnce(&mut T, &[Value], &crate::CompatCtx) -> Result<bool, String>,
) -> c_int {
    let Some(res) = resolve(engine) else {
        return report_error(out_error, NO_BINDING);
    };
    // SAFETY: the VM guarantees the live payload.
    let Some(inst) = (unsafe { inst_mut::<T>(instance) }) else {
        return report_error(out_error, "motionplayer: null instance");
    };
    // SAFETY: the trampoline guarantees `argc` valid entries for the call.
    let arguments = unsafe { args(argv, argc) };
    match f(inst, arguments, &res.ctx()) {
        Ok(v) => {
            set_bool(out, v);
            0
        }
        Err(error) => report_error(out_error, &error),
    }
}

/// Instance method helper for a string return.
pub(crate) fn method_string<T>(
    engine: *mut c_void,
    instance: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
    f: impl FnOnce(&mut T, &[Value], &crate::CompatCtx) -> Result<String, String>,
) -> c_int {
    let Some(res) = resolve(engine) else {
        return report_error(out_error, NO_BINDING);
    };
    // SAFETY: the VM guarantees the live payload.
    let Some(inst) = (unsafe { inst_mut::<T>(instance) }) else {
        return report_error(out_error, "motionplayer: null instance");
    };
    // SAFETY: the trampoline guarantees `argc` valid entries for the call.
    let arguments = unsafe { args(argv, argc) };
    match f(inst, arguments, &res.ctx()) {
        Ok(v) => {
            set_string(&res.ctx(), out, &v);
            0
        }
        Err(error) => report_error(out_error, &error),
    }
}

/// Build a script class instance and retain it.
///
/// The VM exposes no constructor for a registered class, so the instance is
/// built by evaluating the class's own constructor expression. The data
/// containers an array or a dictionary needs are built by [`new_array`] and
/// [`new_dictionary`] instead.
pub(crate) fn eval_object(
    ctx: &crate::CompatCtx,
    expression: &str,
) -> Result<tjs::DetachedValue, String> {
    // SAFETY: `ctx` is only created for a bound, live engine, so its VM pointer is valid for `eval_object`.
    match ScriptScope::new(unsafe { ctx.engine() }, ctx).evaluate(
        expression,
        "motion_player",
        ScriptOptions::default(),
    ) {
        Ok(tjs::RetainedValue::Object(value)) => Ok(value),
        Ok(_) => Err("motionplayer: expression did not yield an object".into()),
        Err(error) => Err(error.to_string()),
    }
}
