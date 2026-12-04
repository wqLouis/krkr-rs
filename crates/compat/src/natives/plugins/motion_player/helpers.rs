//! Marshalling helpers shared by the `motion_player` native callbacks.
//!
//! Every method callback funnels through one of the `method_*` entry points
//! below. They resolve the process-wide engine binding and translate the result
//! into `Variant` / `ObjectError`.
#![allow(unsafe_code)]

use std::ffi::c_void;

use tjs::TjsValue;
use tjs::vm::runtime::object::ObjectError;
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::Variant;

use super::adaptors::engine_error;
use crate::natives::construct;
use crate::natives::system::resolve;
use crate::script::{ScriptOptions, ScriptScope};

/// Error message used whenever the compat binding has gone away.
pub(crate) const NO_BINDING: &str = "motionplayer: compat context is not bound";

/// The reference `ncbind` argument-count gate
/// (`reference/cpp/core/plugin/ncbind.hpp:1178`): a native method registered
/// with `NCB_METHOD` fails with `TJS_E_BADPARAMCOUNT` when the script passes
/// fewer arguments than the C++ arity. The compat callbacks surface the same
/// failure as a typed callback error instead of silently substituting a
/// default.
pub(crate) fn require_args(args: &[Variant], min: usize, method: &str) -> Result<(), String> {
    if args.len() < min {
        Err(format!("{method}: bad parameter count"))
    } else {
        Ok(())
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

/// Instance method helper for a `void` return.
pub(crate) fn method_void<T>(
    engine: *mut c_void,
    inst: &mut T,
    arguments: &[Variant],
    f: impl FnOnce(&mut T, &[Variant], &crate::CompatCtx) -> Result<(), String>,
) -> Result<Variant, ObjectError> {
    let res = resolve(engine).ok_or_else(|| engine_error(NO_BINDING))?;
    f(inst, arguments, &res.ctx()).map_err(engine_error)?;
    Ok(Variant::Void)
}

/// Instance method helper for an integer return.
pub(crate) fn method_int<T>(
    engine: *mut c_void,
    inst: &mut T,
    arguments: &[Variant],
    f: impl FnOnce(&mut T, &[Variant], &crate::CompatCtx) -> Result<i64, String>,
) -> Result<Variant, ObjectError> {
    let res = resolve(engine).ok_or_else(|| engine_error(NO_BINDING))?;
    f(inst, arguments, &res.ctx())
        .map(Variant::Integer)
        .map_err(engine_error)
}

/// Instance method helper for a `f64` return.
pub(crate) fn method_real<T>(
    engine: *mut c_void,
    inst: &mut T,
    arguments: &[Variant],
    f: impl FnOnce(&mut T, &[Variant], &crate::CompatCtx) -> Result<f64, String>,
) -> Result<Variant, ObjectError> {
    let res = resolve(engine).ok_or_else(|| engine_error(NO_BINDING))?;
    f(inst, arguments, &res.ctx())
        .map(Variant::Real)
        .map_err(engine_error)
}

/// Instance method helper for a boolean return.
pub(crate) fn method_bool<T>(
    engine: *mut c_void,
    inst: &mut T,
    arguments: &[Variant],
    f: impl FnOnce(&mut T, &[Variant], &crate::CompatCtx) -> Result<bool, String>,
) -> Result<Variant, ObjectError> {
    let res = resolve(engine).ok_or_else(|| engine_error(NO_BINDING))?;
    f(inst, arguments, &res.ctx())
        .map(|v| Variant::Integer(i64::from(v)))
        .map_err(engine_error)
}

/// Instance method helper for a string return.
pub(crate) fn method_string<T>(
    engine: *mut c_void,
    inst: &mut T,
    arguments: &[Variant],
    f: impl FnOnce(&mut T, &[Variant], &crate::CompatCtx) -> Result<String, String>,
) -> Result<Variant, ObjectError> {
    let res = resolve(engine).ok_or_else(|| engine_error(NO_BINDING))?;
    f(inst, arguments, &res.ctx())
        .map(|v| Variant::String(TjsString::from(v)))
        .map_err(engine_error)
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
