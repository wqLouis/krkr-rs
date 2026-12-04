//! `Scripts` static members added by `windowEx.dll`.
//!
//! Reference `WindowEx.cpp` (`struct Scripts`): `Scripts.eval` is wrapped so
//! that `Scripts.setEvalErrorLog(flag)` controls whether an evaluation error
//! is written to the log. The default is `true` (the reference's
//! `outputErrorLogOnEval`).
//!
//! The override evaluates exactly like the core member — `name`, `lineofs`
//! and `context` included — while `outputErrorLogOnEval` is set, and
//! evaluates with the same `name` and `lineofs` but no context and no log
//! once it is cleared (`reference/cpp/plugins/windowEx.cpp:1540-1556`).
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::rc::Rc;

use tjs::native_seam;
use tjs::vm::runtime::bridge::CHandle;
use tjs::vm::runtime::natives::registry;
use tjs::vm::runtime::object::ObjectError;
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{Engine, RetainedValue, Tjs2Engine, TjsValue};

use crate::binding;
use crate::natives::scripts::{
    context_variant_argument, lineofs_variant_argument, run_text, script_options,
};
use crate::natives::system::tjs_string_to_integer;
use crate::{CompatCtx, CompatError};

/// Per-binding `Scripts` plugin state.
struct ScriptsExState {
    /// `Scripts.outputErrorLogOnEval`, default `true`.
    output_error_log_on_eval: bool,
}

impl Default for ScriptsExState {
    fn default() -> Self {
        Self {
            output_error_log_on_eval: true,
        }
    }
}

fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

fn variant_string(value: &Variant) -> String {
    match value {
        Variant::String(text) => text.to_string(),
        Variant::Integer(number) => number.to_string(),
        Variant::Real(number) => number.to_string(),
        Variant::Void | Variant::Object(_) | Variant::Octet(_) => String::new(),
    }
}

fn as_bool_variant(value: &Variant) -> Result<bool, String> {
    match value {
        Variant::Void => Ok(false),
        Variant::Integer(n) => Ok(*n != 0),
        Variant::Real(r) => Ok(*r != 0.0),
        Variant::String(s) => Ok(tjs_string_to_integer(&s.to_string()) != 0),
        Variant::Object(c) if c.is_null() => Ok(false),
        Variant::Object(_) | Variant::Octet(_) => {
            Err("argument cannot be converted to a boolean".to_string())
        }
    }
}

fn retained_to_variant(host: &Tjs2Engine, value: RetainedValue) -> Result<Variant, ObjectError> {
    match value {
        RetainedValue::Value(TjsValue::Void) => Ok(Variant::Void),
        RetainedValue::Value(TjsValue::Integer(i)) => Ok(Variant::Integer(i)),
        RetainedValue::Value(TjsValue::Real(r)) => Ok(Variant::Real(r)),
        RetainedValue::Value(TjsValue::String(s)) => Ok(Variant::String(TjsString::from(s))),
        RetainedValue::Value(TjsValue::Octet(bytes)) => {
            Ok(Variant::Octet(tjs::vm::runtime::octet::Octet::from(bytes)))
        }
        RetainedValue::Value(TjsValue::Object | TjsValue::Retained(_)) => Ok(Variant::Void),
        RetainedValue::Object(dv) => {
            let handle = CHandle::new(Rc::new(host.share()), dv)?;
            Ok(Variant::Object(Closure::bound(Rc::new(handle))))
        }
    }
}

/// `Scripts.eval(content[, name[, lineofs[, context]]])` override.
fn scripts_eval(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let Some(resolved) = binding::resolve(engine as *mut Engine) else {
        return Err(engine_error("Scripts.eval: compat context is not bound"));
    };
    let ctx = resolved.ctx();
    // SAFETY: `binding::resolve` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let Some(expression) = arguments.first() else {
        return Err(engine_error("Scripts.eval requires at least 1 argument"));
    };
    let expression = variant_string(expression);
    let name = arguments.get(1).map(variant_string).unwrap_or_default();
    let lineofs = lineofs_variant_argument(arguments, 2)
        .map_err(|error| engine_error(format!("Scripts.eval: {error}")))?;
    let log_errors = services.state::<ScriptsExState>().output_error_log_on_eval;
    let (context, _context_guard) = if log_errors {
        context_variant_argument(resolved.engine(), services, arguments, 3)
            .map_err(|error| engine_error(format!("Scripts.eval: {error}")))?
    } else {
        (std::ptr::null_mut(), None)
    };
    let need_result = resolved.engine().result_needed();
    let globals = services.script_globals();
    let result = run_text(
        resolved.engine(),
        &expression,
        &name,
        true,
        script_options(context, lineofs, need_result),
        &globals,
    )
    .map_err(|error| error.to_string());
    if log_errors && let Err(error) = &result {
        log::error!("Scripts.eval({name:?}): {error}");
    }
    let value = result.map_err(engine_error)?;
    retained_to_variant(resolved.engine(), value)
}

/// `Scripts.setEvalErrorLog(flag)` — store the flag and return the previous
/// one (reference behavior, `reference/cpp/plugins/windowEx.cpp:1535-1539`).
fn scripts_set_eval_error_log(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error("Scripts.setEvalErrorLog requires 1 argument"));
    };
    let Some(resolved) = binding::resolve(engine as *mut Engine) else {
        return Err(engine_error(
            "Scripts.setEvalErrorLog: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    // SAFETY: `binding::resolve` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let enabled = as_bool_variant(first)
        .map_err(|error| engine_error(format!("Scripts.setEvalErrorLog: {error}")))?;
    let mut state = services.state::<ScriptsExState>();
    let previous = state.output_error_log_on_eval;
    state.output_error_log_on_eval = enabled;
    Ok(Variant::Integer(i64::from(previous)))
}

/// Register the `Scripts` static members added by `windowEx.dll`.
pub(super) fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let raw = unsafe { ctx.engine() }.raw() as *mut c_void;
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let globals = unsafe { ctx.services() }.script_globals();
    for (name, f) in [
        (
            "eval",
            scripts_eval as fn(*mut c_void, &[Variant]) -> Result<Variant, ObjectError>,
        ),
        ("setEvalErrorLog", scripts_set_eval_error_log),
    ] {
        registry::add_member(
            &globals,
            "Scripts",
            name,
            native_seam::static_member(move |_class, arguments, _objthis| f(raw, arguments)),
        )
        .map_err(|error| CompatError::Register(format!("windowEx: Scripts.{name}: {error}")))?;
    }
    Ok(())
}
