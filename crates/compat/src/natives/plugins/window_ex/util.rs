//! Small marshalling helpers shared by the `windowEx` members.
//!
//! This module adds the binding lookup, the dictionary builder and the
//! engine's argument coercions.

use std::ffi::c_void;

use tjs::vm::runtime::variant::Variant;
use tjs::{DetachedValue, Engine, Tjs2Engine};

use crate::binding;
use crate::natives::construct;

/// Resolve the process-wide binding for the engine handle a member received.
pub(crate) fn resolve(engine: *mut c_void) -> Option<binding::Resolved> {
    binding::resolve(engine as *mut Engine)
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
pub(crate) fn as_integer(value: &Variant) -> Result<i64, String> {
    match value {
        Variant::Void => Ok(0),
        Variant::Integer(number) => Ok(*number),
        Variant::Real(number) => Ok(*number as i64),
        Variant::String(text) => Ok(crate::natives::system::tjs_string_to_integer(
            &text.to_string(),
        )),
        // tvtObject (including `null`) and tvtOctet raise
        // `TJSThrowVariantConvertError` in `AsInteger`.
        Variant::Object(_) | Variant::Octet(_) => {
            Err("cannot convert this value to an integer (variant conversion error)".into())
        }
    }
}

/// `!!value.AsInteger()` — the truthiness test every `windowEx` flag write
/// uses (`windowEx.cpp:507,525,581,601,1085`).
pub(crate) fn as_bool(value: &Variant) -> Result<bool, String> {
    Ok(as_integer(value)? != 0)
}

/// Whether a value carries an object handle (a native instance argument).
pub(crate) fn is_object(value: &Variant) -> bool {
    matches!(value, Variant::Object(_))
}
