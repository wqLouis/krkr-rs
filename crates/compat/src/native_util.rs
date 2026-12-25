//! Small marshalling helpers shared by native classes.
//!
//! Value coercions and access to the attached services, without repeating the
//! unsafe pointer code in every native.
#![allow(unsafe_code)]

use std::cell::RefCell;
use std::ffi::CStr;

use tjs::native_seam::NativeObject;
use tjs::vm::runtime::string::TjsString;
use tjs::{DetachedValue, ObjectError, Tjs2Engine, VAL_INTEGER, Value, Variant};

use crate::{CompatCtx, CompatServices};

/// Whether a retained script object is still valid and may be dispatched to.
///
/// A callback value whose object was invalidated is never dispatched to: it
/// is dropped before the call, and a call that reaches an already released
/// owner is ignored rather than reported.
pub(crate) fn object_is_valid(host: &Tjs2Engine, value: &DetachedValue) -> bool {
    matches!(host.is_valid(value.raw_id()), Ok(true))
}

/// Borrow an L2 object the host attached for the binding's lifetime.
///
/// The host keeps the attached scene and storage alive while the binding is
/// installed, and the single-threaded VM holds no `&mut` to them during a
/// callback.
pub(crate) fn host_ref<T>(ptr: *mut T) -> &'static T {
    // SAFETY: the caller passes an attached host pointer that outlives the
    // binding, and no `&mut` to it is live during the callback.
    unsafe { &*ptr }
}

/// The L2 services bound to the current callback.
///
/// A [`CompatCtx`] exists only while the binding is installed and is used
/// inside the callback that resolved it, so the attached services are alive
/// for the returned borrow.
pub(crate) fn services(ctx: &CompatCtx) -> &CompatServices {
    // SAFETY: `ctx` is only built for the installed, live binding and is used
    // inside the callback that resolved it; the host keeps the services alive
    // for the binding's lifetime.
    unsafe { ctx.services() }
}

/// Convert an argument to its string form (TJS `ttstr` coercion): strings
/// pass through, integers/reals use their decimal form, void and objects are
/// empty.
pub(crate) fn value_as_string(v: &Value) -> String {
    match v.ty {
        tjs::VAL_STRING if v.string.is_null() => String::new(),
        tjs::VAL_STRING => {
            // SAFETY: the C++ side guarantees a NUL-terminated UTF-8 string
            // valid for the duration of the callback.
            let s = unsafe { CStr::from_ptr(v.string) };
            s.to_string_lossy().into_owned()
        }
        VAL_INTEGER => v.integer.to_string(),
        tjs::VAL_REAL => v.real.to_string(),
        _ => String::new(),
    }
}

/// Serialize unit tests that create a TJS VM.
///
/// The `tjs` engine keeps process-wide C++ globals and `compat` installs a
/// single process-wide engine → context binding, so two `#[cfg(test)]`
/// modules that create an engine concurrently race. Integration tests use the
/// per-binary `common::vm_lock`; this is the in-crate counterpart for module
/// unit tests. It is a no-op outside `cfg(test)`.
#[cfg(test)]
pub(crate) fn test_vm_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

/// A native failure with the text a script sees.
pub(crate) fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

/// The write a class object answers for an instance property.
pub(crate) fn class_only() -> ObjectError {
    ObjectError::CallNotServed
}

/// Borrow the typed `RefCell` payload of a `NativeObject` instance.
pub(crate) fn payload_cell<T: 'static>(
    instance: &dyn NativeObject,
) -> Result<&RefCell<T>, ObjectError> {
    instance
        .payload()
        .downcast_ref::<RefCell<T>>()
        .ok_or(ObjectError::InvalidObject)
}

/// Coerce a `Variant` to a `String` using TJS string conversion rules.
pub(crate) fn variant_string(value: &Variant) -> String {
    match value {
        Variant::String(text) => text.to_string(),
        Variant::Integer(number) => number.to_string(),
        Variant::Real(number) => number.to_string(),
        Variant::Void | Variant::Object(_) | Variant::Octet(_) => String::new(),
    }
}

/// Coerce a `Variant` to `bool` using TJS truthiness rules.
pub(crate) fn variant_bool(value: &Variant) -> bool {
    match value {
        Variant::Integer(number) => *number != 0,
        Variant::Real(number) => *number != 0.0,
        Variant::String(text) => {
            crate::natives::tjsnum::tjs_string_to_integer(&text.to_string()) != 0
        }
        Variant::Void => false,
        Variant::Object(closure) => !closure.is_null(),
        Variant::Octet(_) => true,
    }
}

/// Coerce a `Variant` to `i64` using TJS integer conversion rules.
pub(crate) fn variant_i64(value: &Variant) -> i64 {
    match value {
        Variant::Integer(number) => *number,
        Variant::Real(number) => *number as i64,
        Variant::String(text) => crate::natives::tjsnum::tjs_string_to_integer(&text.to_string()),
        Variant::Void | Variant::Object(_) | Variant::Octet(_) => 0,
    }
}

/// Coerce a `Variant` to `f64` using TJS real conversion rules.
pub(crate) fn variant_f64(value: &Variant) -> f64 {
    match value {
        Variant::Real(number) => *number,
        Variant::Integer(number) => *number as f64,
        Variant::String(text) => crate::natives::system::tjs_string_to_real(&text.to_string()),
        Variant::Void | Variant::Object(_) | Variant::Octet(_) => 0.0,
    }
}
