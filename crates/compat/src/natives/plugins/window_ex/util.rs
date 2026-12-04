//! Small marshalling helpers shared by the `windowEx` members.
//!
//! The common value writers (`set_void`, `set_int`, `set_bool`,
//! `value_as_string`, `report_error`) live in [`crate::native_util`]; this
//! module adds the binding lookup, the string/retained result writers, the
//! dictionary builder and the engine's integer coercion.
#![allow(unsafe_code)]

use std::ffi::{c_char, c_void};
use std::ptr;

use tjs::{
    DetachedValue, Engine, Tjs2Engine, VAL_ARRAY, VAL_INTEGER, VAL_NULL, VAL_OBJECT, VAL_OCTET,
    VAL_REAL, VAL_RETAINED, VAL_STRING, VAL_VOID, Value,
};

use crate::binding;
use crate::natives::construct;

/// Scratch buffer for a string result. The C++ trampoline copies `out.string`
/// before the next native call, so a per-binding buffer (never a global) is
/// enough.
#[derive(Default)]
pub(crate) struct TextScratch(pub Vec<u8>);

/// Resolve the process-wide binding for the engine handle a callback received.
pub(crate) fn resolve(engine: *mut c_void) -> Option<binding::Resolved> {
    binding::resolve(engine as *mut Engine)
}

/// Write a string result into `out` through the per-binding scratch buffer.
pub(crate) fn set_string_out(out: *mut Value, services: &crate::CompatServices, string: &str) {
    let mut scratch = services.state::<TextScratch>();
    scratch.0.clear();
    scratch.0.extend_from_slice(string.as_bytes());
    scratch.0.push(0);
    if out.is_null() {
        return;
    }
    // SAFETY: the trampoline passes a valid out slot; the scratch buffer
    // outlives the call (the C++ side copies the bytes before returning).
    unsafe {
        (*out).ty = VAL_STRING;
        (*out).integer = 0;
        (*out).real = 0.0;
        (*out).string = scratch.0.as_ptr() as *const c_char;
        (*out).array = ptr::null();
        (*out).array_count = 0;
        (*out).retained = 0;
    }
}

/// Write a retained id into `out` (`VAL_RETAINED`); the C++ side consumes the
/// retention while converting the native result.
pub(crate) fn set_retained_out(out: *mut Value, id: tjs::Tjs2ValueId) {
    if out.is_null() {
        return;
    }
    // SAFETY: the trampoline passes a valid out slot for the call.
    unsafe {
        (*out).ty = VAL_RETAINED;
        (*out).integer = 0;
        (*out).real = 0.0;
        (*out).string = ptr::null();
        (*out).array = ptr::null();
        (*out).array_count = 0;
        (*out).retained = id.as_ptr() as usize;
    }
}

/// Build a fresh TJS dictionary.
pub(crate) fn make_dict(engine: &Tjs2Engine, what: &str) -> Result<DetachedValue, String> {
    construct::dictionary(engine).map_err(|error| format!("{what}: {error}"))
}

/// Coerce a value to an integer exactly like the reference's
/// `tTJSVariant::AsInteger()`.
///
/// `reference/cpp/core/tjs2/tjsVariant.h:862-878`: `void` reads as 0,
/// integers as themselves, reals truncated toward zero, strings through
/// `tTJSVariantString::ToInteger()` (`reference/cpp/core/tjs2/tjsVariantString.cpp:457-466`,
/// a leading-number parse via `TJSParseNumber`), and objects/octet values
/// raise the variant conversion error — surfaced here as a typed error.
pub(crate) fn as_integer(value: &Value) -> Result<i64, String> {
    match value.ty {
        VAL_VOID => Ok(0),
        VAL_INTEGER => Ok(value.integer),
        VAL_REAL => Ok(value.real as i64),
        VAL_STRING => Ok(crate::natives::system::tjs_string_to_integer(
            &crate::native_util::value_as_string(value),
        )),
        // tvtObject (including `null`) and tvtOctet raise
        // `TJSThrowVariantConvertError` in `AsInteger`.
        VAL_NULL | VAL_OBJECT | VAL_RETAINED | VAL_ARRAY | VAL_OCTET => {
            Err("cannot convert this value to an integer (variant conversion error)".into())
        }
        _ => Ok(0),
    }
}

/// `!!value.AsInteger()` — the truthiness test every `windowEx` flag write
/// uses (`windowEx.cpp:507,525,581,601,1085`).
pub(crate) fn as_bool(value: &Value) -> Result<bool, String> {
    Ok(as_integer(value)? != 0)
}

/// Whether a value carries an object handle (a native instance argument).
pub(crate) fn is_object(value: &Value) -> bool {
    value.ty == VAL_OBJECT || value.ty == VAL_RETAINED
}
