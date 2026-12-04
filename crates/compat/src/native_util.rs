//! Small marshalling helpers shared by the raw native callbacks.
//!
//! The C ABI hands native callbacks a `argc`/`argv` pair, an out slot and an
//! error slot; these helpers convert the common cases without repeating the
//! unsafe pointer code in every native.
#![allow(unsafe_code)]

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr;
use std::rc::Rc;
use std::slice;

use tjs::vm::runtime::bridge::{CHandle, retain_host_object};
use tjs::vm::runtime::object::Dispatch;
use tjs::vm::runtime::variant::Closure;
use tjs::{
    DetachedValue, NativeInstanceMethodFn, NativeInstancePropertyGetFn,
    NativeInstancePropertySetFn, NativeMethodFn, NativeObjThisMethod, NativeObjThisMethodDef,
    NativeObjThisMethodFn, NativeObjThisProperty, NativeObjThisPropertyDef, ObjectError,
    Tjs2Engine, Tjs2ValueId, TjsValue, VAL_ARRAY, VAL_INTEGER, VAL_NULL, VAL_OBJECT, VAL_OCTET,
    VAL_REAL, VAL_RETAINED, VAL_STRING, VAL_VOID, Value, Variant, native_seam, tjs2_free_string,
    tjs2_malloc,
};
use tjs::{NativePropertyGetFn, NativePropertySetFn};

use crate::{CompatCtx, CompatServices};

/// View a native callback's `argc`/`argv` as a slice.
///
/// Returns an empty slice for a null pointer or a non-positive count (the
/// C++ side passes a null `argv` when a method is called with no arguments).
///
/// # Safety
/// `argv` must point to `argc` valid [`Value`] entries that stay valid for
/// the returned slice's use (i.e. for the duration of the callback). The
/// returned lifetime is chosen by the caller, so a safe wrapper cannot
/// enforce it — hence this is `unsafe`.
pub(crate) unsafe fn args<'a>(argv: *const Value, argc: c_int) -> &'a [Value] {
    if argc <= 0 || argv.is_null() {
        return &[];
    }
    // SAFETY: the caller upholds the validity contract above.
    unsafe { slice::from_raw_parts(argv, argc as usize) }
}

/// Whether a retained script object is still valid and may be dispatched to.
///
/// A callback value whose object was invalidated is never dispatched to: it
/// is dropped before the call, and a call that reaches an already released
/// owner is ignored rather than reported.
pub(crate) fn object_is_valid(host: &Tjs2Engine, value: &DetachedValue) -> bool {
    matches!(host.is_valid(value.raw_id()), Ok(true))
}

/// The single `Value` a native property setter received.
///
/// The property-setter trampoline passes one valid, non-null `Value` and
/// keeps it alive for the call.
pub(crate) fn value_ref(value: *const Value) -> &'static Value {
    // SAFETY: every native property setter is invoked by the callback
    // trampoline with a non-null `Value` valid for the callback, and the
    // borrow is used only inside it.
    unsafe { &*value }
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

/// Write a void result into a native callback's out slot.
pub(crate) fn set_void(out: *mut Value) {
    if out.is_null() {
        return;
    }
    // SAFETY: the trampoline passes a valid out slot for the call.
    unsafe {
        (*out).ty = VAL_VOID;
        (*out).integer = 0;
        (*out).real = 0.0;
        (*out).string = ptr::null();
        (*out).array = ptr::null();
        (*out).array_count = 0;
        (*out).retained = 0;
    }
}

/// Write an integer result into a native callback's out slot.
pub(crate) fn set_int(out: *mut Value, value: i64) {
    if out.is_null() {
        return;
    }
    // SAFETY: the trampoline passes a valid out slot for the call.
    unsafe {
        (*out).ty = VAL_INTEGER;
        (*out).integer = value;
        (*out).real = 0.0;
        (*out).string = ptr::null();
        (*out).array = ptr::null();
        (*out).array_count = 0;
        (*out).retained = 0;
    }
}

/// Write a boolean result as a TJS integer (`true` = 1, `false` = 0).
pub(crate) fn set_bool(out: *mut Value, value: bool) {
    set_int(out, i64::from(value));
}

/// Set the native callback error slot and return the non-zero status code.
///
/// The C++ trampoline frees the message with `tjs2_free_string`.
pub(crate) fn report_error(out_error: *mut *mut c_char, msg: &str) -> c_int {
    if !out_error.is_null() {
        // SAFETY: out_error is a valid char* slot for the call.
        unsafe { *out_error = alloc_error_string(msg) };
    }
    1
}

/// Build a malloc-compatible NUL-terminated UTF-8 error message.
fn alloc_error_string(msg: &str) -> *mut c_char {
    let bytes = msg.as_bytes();
    // SAFETY: tjs2_malloc is malloc-compatible; we write a NUL-terminated
    // copy and the C++ trampoline frees it with tjs2_free_string.
    unsafe {
        let buf = tjs2_malloc(bytes.len() + 1) as *mut u8;
        if buf.is_null() {
            return ptr::null_mut();
        }
        ptr::copy_nonoverlapping(bytes.as_ptr(), buf, bytes.len());
        *buf.add(bytes.len()) = 0;
        buf as *mut c_char
    }
}

/// Attach static (class-level) members to an existing TJS2 builtin class
/// object such as `Dictionary`.
///
/// The reference declares these with `TJS_STATICMEMBER`
/// (`reference/cpp/plugins/saveStruct.cpp:364-366` via the
/// `ncbAttachTJS2Class` registration path in
/// `reference/cpp/core/plugin/ncbind.hpp:2029-2033`): the members live on the
/// class object, are reachable through it, and are not copied onto instances,
/// so an instance's `EnumMembers` never reports them.
///
/// The C++ entry point is `tjs2_register_native_builtin_static_members` in
/// `cpp/tjs2_abi.cpp`; it reuses the objthis dispatch so the callbacks receive
/// the receiver the member was invoked on, but marks the symbol static.
pub(crate) fn register_builtin_static_members(
    engine: &Tjs2Engine,
    class_name: &str,
    methods: &[NativeObjThisMethodDef],
    properties: &[NativeObjThisPropertyDef],
) -> Result<(), String> {
    let class_name_c = CString::new(class_name)
        .map_err(|_| format!("class name contains a NUL byte: {class_name:?}"))?;
    let method_names: Vec<CString> = methods
        .iter()
        .map(|m| {
            CString::new(m.name)
                .map_err(|_| format!("method name contains a NUL byte: {:?}", m.name))
        })
        .collect::<Result<_, _>>()?;
    let c_methods: Vec<NativeObjThisMethod> = methods
        .iter()
        .zip(&method_names)
        .map(|(m, n)| NativeObjThisMethod {
            name: n.as_ptr(),
            f: m.f,
        })
        .collect();
    let property_names: Vec<CString> = properties
        .iter()
        .map(|p| {
            CString::new(p.name)
                .map_err(|_| format!("property name contains a NUL byte: {:?}", p.name))
        })
        .collect::<Result<_, _>>()?;
    let c_properties: Vec<NativeObjThisProperty> = properties
        .iter()
        .zip(&property_names)
        .map(|(p, n)| NativeObjThisProperty {
            name: n.as_ptr(),
            get: p.get,
            set: p.set,
        })
        .collect();
    // SAFETY: the engine is live, the names and arrays are valid for the call,
    // and the C++ side copies what it needs during registration.
    let rc = unsafe {
        tjs2_register_native_builtin_static_members(
            engine.raw() as *mut c_void,
            class_name_c.as_ptr(),
            if c_methods.is_empty() {
                ptr::null()
            } else {
                c_methods.as_ptr()
            },
            c_methods.len() as c_int,
            if c_properties.is_empty() {
                ptr::null()
            } else {
                c_properties.as_ptr()
            },
            c_properties.len() as c_int,
        )
    };
    if rc != 0 {
        return Err(format!(
            "failed to register static members on builtin class '{class_name}' (error {rc})"
        ));
    }
    Ok(())
}

unsafe extern "C" {
    /// `cpp/tjs2_abi.cpp`: attach `TJS_STATICMEMBER` objthis members to the
    /// builtin class object named by `class_name_utf8`. Returns 0 on success,
    /// non-zero on failure.
    fn tjs2_register_native_builtin_static_members(
        e: *mut c_void,
        class_name_utf8: *const c_char,
        methods: *const NativeObjThisMethod,
        count: c_int,
        properties: *const NativeObjThisProperty,
        prop_count: c_int,
    ) -> c_int;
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

/// The one carrier from a compat `extern "C"` member to the Rust member table.
///
/// Every migrated class uses this adapter: the member table is owned by
/// `NativeClass`, and these callbacks are the implementations that table
/// reaches. No class keeps a second table of its own.
pub(crate) fn method<P: 'static>(
    engine: *mut c_void,
    f: NativeInstanceMethodFn,
) -> native_seam::MemberFn {
    native_seam::instance(move |payload: &mut P, arguments, _objthis| {
        let mut stored: Vec<CString> = Vec::new();
        let values = match variant_values(arguments, &mut stored) {
            Ok(values) => values,
            Err(error) => return Err(error),
        };
        invoke(engine, f, payload as *mut P as *mut c_void, &values)
    })
}

/// The getter half of the same carrier.
pub(crate) fn getter<P: 'static>(
    engine: *mut c_void,
    f: NativeInstancePropertyGetFn,
) -> native_seam::MemberFn {
    native_seam::property::<P>(
        move |payload| invoke_get(engine, f, payload as *const P as *mut c_void),
        None::<fn(&mut P, &Variant) -> Result<Variant, ObjectError>>,
        not_served,
    )
}

/// Fills the C argument array from a Rust member call.
fn variant_values(
    arguments: &[Variant],
    stored: &mut Vec<CString>,
) -> Result<Vec<Value>, ObjectError> {
    arguments
        .iter()
        .map(|value| variant_value(value, stored))
        .collect()
}

fn variant_value(value: &Variant, stored: &mut Vec<CString>) -> Result<Value, ObjectError> {
    let mut out = Value {
        ty: VAL_VOID,
        integer: 0,
        real: 0.0,
        string: ptr::null(),
        array: ptr::null(),
        array_count: 0,
        retained: 0,
    };
    match value {
        Variant::Void => {}
        Variant::Integer(number) => {
            out.ty = VAL_INTEGER;
            out.integer = *number;
        }
        Variant::Real(number) => {
            out.ty = VAL_REAL;
            out.real = *number;
        }
        Variant::String(text) => {
            let text = CString::new(String::from_utf16_lossy(text.as_utf16()))
                .map_err(|_| ObjectError::InvalidType)?;
            out.ty = VAL_STRING;
            out.string = text.as_ptr();
            stored.push(text);
        }
        Variant::Octet(bytes) => {
            out.ty = VAL_OCTET;
            out.string = bytes.as_slice().as_ptr() as *const c_char;
            out.array_count = c_int::try_from(bytes.len()).map_err(|_| ObjectError::InvalidType)?;
        }
        Variant::Object(_) => return Err(ObjectError::InvalidType),
    }
    Ok(out)
}

fn blank() -> Value {
    Value {
        ty: VAL_VOID,
        integer: 0,
        real: 0.0,
        string: ptr::null(),
        array: ptr::null(),
        array_count: 0,
        retained: 0,
    }
}

fn result(out: Value, error: *mut c_char) -> Result<Variant, ObjectError> {
    if !error.is_null() {
        // SAFETY: the callback wrote a malloc-compatible string in its error
        // slot; this adapter is its only owner after the callback returned.
        let message = unsafe { CStr::from_ptr(error) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: the callback's error slot holds a NUL-terminated message
        // allocated with `tjs2_malloc`, handed to this caller by the callback
        // convention; `message` now owns a copy of its bytes, and each invoke
        // passes its error slot to `result` exactly once, so `tjs2_free_string`
        // (the matching `free`) is the only release of this pointer on this path.
        unsafe { tjs2_free_string(error) };
        return Err(ObjectError::Engine(
            tjs::vm::runtime::string::TjsString::from(message),
        ));
    }
    match out.ty {
        VAL_VOID => Ok(Variant::Void),
        VAL_INTEGER => Ok(Variant::Integer(out.integer)),
        VAL_REAL => Ok(Variant::Real(out.real)),
        VAL_STRING => {
            // SAFETY: a string result is NUL-terminated and owned by the
            // callback until this adapter reads it.
            let text = unsafe { CStr::from_ptr(out.string) }
                .to_string_lossy()
                .into_owned();
            Ok(Variant::String(tjs::vm::runtime::string::TjsString::from(
                text,
            )))
        }
        _ => Err(ObjectError::InvalidType),
    }
}

fn invoke(
    engine: *mut c_void,
    f: NativeInstanceMethodFn,
    instance: *mut c_void,
    values: &[Value],
) -> Result<Variant, ObjectError> {
    let mut out = blank();
    let mut error = ptr::null_mut();
    // SAFETY: the values live for the call and the out/error slots are local.
    let rc = f(
        engine,
        instance,
        c_int::try_from(values.len()).map_err(|_| ObjectError::ParameterCount)?,
        values.as_ptr(),
        &mut out,
        &mut error,
        ptr::null_mut(),
    );
    if rc != 0 && error.is_null() {
        return Err(ObjectError::CallNotServed);
    }
    result(out, error)
}

fn invoke_get(
    engine: *mut c_void,
    f: NativeInstancePropertyGetFn,
    instance: *mut c_void,
) -> Result<Variant, ObjectError> {
    let mut out = blank();
    let mut error = ptr::null_mut();
    // SAFETY: the out/error slots are local and live for the call.
    let rc = f(engine, instance, &mut out, &mut error, ptr::null_mut());
    if rc != 0 && error.is_null() {
        return Err(ObjectError::CallNotServed);
    }
    result(out, error)
}

fn invoke_set(
    engine: *mut c_void,
    f: NativeInstancePropertySetFn,
    instance: *mut c_void,
    value: &Value,
) -> Result<Variant, ObjectError> {
    let mut error = ptr::null_mut();
    // SAFETY: the value is a local `Value` that lives for the call.
    let rc = f(engine, instance, value, &mut error, ptr::null_mut());
    if !error.is_null() {
        return result(blank(), error);
    }
    if rc != 0 {
        return Err(ObjectError::CallNotServed);
    }
    Ok(Variant::Void)
}

/// Read one compat property callback with an already-resolved payload pointer.
pub(crate) fn get_body(
    engine: *mut c_void,
    f: NativeInstancePropertyGetFn,
    instance: *mut c_void,
) -> Result<Variant, ObjectError> {
    invoke_get(engine, f, instance)
}

/// Write one compat property callback with an already-resolved payload pointer.
pub(crate) fn set_body(
    engine: *mut c_void,
    f: NativeInstancePropertySetFn,
    instance: *mut c_void,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let mut stored: Vec<CString> = Vec::new();
    let value = variant_value(value, &mut stored)?;
    invoke_set(engine, f, instance, &value)
}

/// The class-object write answer for an instance property.
fn not_served() -> ObjectError {
    ObjectError::CallNotServed
}

/// Invoke a C-ABI static method callback from a Rust member table.
pub(crate) fn invoke_static_c_abi(
    engine: *mut c_void,
    f: NativeMethodFn,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let resolved = crate::natives::system::resolve(engine).ok_or_else(|| {
        ObjectError::Engine(tjs::vm::runtime::string::TjsString::from(
            "compat context is not bound",
        ))
    })?;
    let host = resolved.engine();
    let ctx = resolved.ctx();
    // SAFETY: `resolve` only succeeds for a bound, live engine.
    let services = unsafe { ctx.services() };
    let globals = services.script_globals();
    let mut stored_strings = Vec::new();
    let mut stored_retained = Vec::new();
    let values = c_abi_values(
        host,
        &globals,
        arguments,
        &mut stored_strings,
        &mut stored_retained,
    )?;
    let mut out = blank();
    let mut error = ptr::null_mut();
    let rc = f(
        engine,
        c_int::try_from(values.len()).map_err(|_| ObjectError::ParameterCount)?,
        if values.is_empty() {
            ptr::null()
        } else {
            values.as_ptr()
        },
        &mut out,
        &mut error,
    );
    drop(stored_retained);
    drop(stored_strings);
    if rc != 0 && error.is_null() {
        return Err(ObjectError::CallNotServed);
    }
    c_abi_result(host, out, error)
}

/// Invoke a C-ABI `objthis` static method callback from a Rust member table.
pub(crate) fn invoke_static_objthis_c_abi(
    engine: *mut c_void,
    f: NativeObjThisMethodFn,
    arguments: &[Variant],
    objthis: Option<&dyn Dispatch>,
) -> Result<Variant, ObjectError> {
    let resolved = crate::natives::system::resolve(engine).ok_or_else(|| {
        ObjectError::Engine(tjs::vm::runtime::string::TjsString::from(
            "compat context is not bound",
        ))
    })?;
    let host = resolved.engine();
    let ctx = resolved.ctx();
    // SAFETY: `resolve` only succeeds for a bound, live engine.
    let services = unsafe { ctx.services() };
    let globals = services.script_globals();
    let mut stored_strings = Vec::new();
    let mut stored_retained = Vec::new();
    let values = c_abi_values(
        host,
        &globals,
        arguments,
        &mut stored_strings,
        &mut stored_retained,
    )?;
    let objthis_ptr = objthis
        .and_then(|obj| obj.engine_id())
        .map_or(ptr::null_mut(), |id| id.as_ptr());
    let mut out = blank();
    let mut error = ptr::null_mut();
    let rc = f(
        engine,
        objthis_ptr,
        c_int::try_from(values.len()).map_err(|_| ObjectError::ParameterCount)?,
        if values.is_empty() {
            ptr::null()
        } else {
            values.as_ptr()
        },
        &mut out,
        &mut error,
    );
    drop(stored_retained);
    drop(stored_strings);
    if rc != 0 && error.is_null() {
        return Err(ObjectError::CallNotServed);
    }
    c_abi_result(host, out, error)
}

/// Read a C-ABI static property getter from a Rust member table.
pub(crate) fn invoke_static_get_c_abi(
    engine: *mut c_void,
    f: NativePropertyGetFn,
) -> Result<Variant, ObjectError> {
    let resolved = crate::natives::system::resolve(engine).ok_or_else(|| {
        ObjectError::Engine(tjs::vm::runtime::string::TjsString::from(
            "compat context is not bound",
        ))
    })?;
    let host = resolved.engine();
    let mut out = blank();
    let mut error = ptr::null_mut();
    let rc = f(engine, &mut out, &mut error);
    if rc != 0 && error.is_null() {
        return Err(ObjectError::CallNotServed);
    }
    c_abi_result(host, out, error)
}

/// Write a C-ABI static property setter from a Rust member table.
pub(crate) fn invoke_static_set_c_abi(
    engine: *mut c_void,
    f: NativePropertySetFn,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let resolved = crate::natives::system::resolve(engine).ok_or_else(|| {
        ObjectError::Engine(tjs::vm::runtime::string::TjsString::from(
            "compat context is not bound",
        ))
    })?;
    let host = resolved.engine();
    let ctx = resolved.ctx();
    // SAFETY: `resolve` only succeeds for a bound, live engine.
    let services = unsafe { ctx.services() };
    let globals = services.script_globals();
    let mut stored_strings = Vec::new();
    let mut stored_retained = Vec::new();
    let values = c_abi_values(
        host,
        &globals,
        std::slice::from_ref(value),
        &mut stored_strings,
        &mut stored_retained,
    )?;
    let mut error = ptr::null_mut();
    let rc = f(engine, &values[0], &mut error);
    drop(stored_retained);
    drop(stored_strings);
    if !error.is_null() {
        return c_abi_result(host, blank(), error);
    }
    if rc != 0 {
        return Err(ObjectError::CallNotServed);
    }
    Ok(Variant::Void)
}

fn c_abi_values(
    host: &Tjs2Engine,
    globals: &tjs::vm::runtime::bridge::SharedGlobals,
    arguments: &[Variant],
    stored_strings: &mut Vec<CString>,
    stored_retained: &mut Vec<DetachedValue>,
) -> Result<Vec<Value>, ObjectError> {
    let mut values = Vec::with_capacity(arguments.len());
    for value in arguments {
        let mut out = blank();
        match value {
            Variant::Void => {}
            Variant::Integer(number) => {
                out.ty = VAL_INTEGER;
                out.integer = *number;
            }
            Variant::Real(number) => {
                out.ty = VAL_REAL;
                out.real = *number;
            }
            Variant::String(text) => {
                let text = CString::new(String::from_utf16_lossy(text.as_utf16()))
                    .map_err(|_| ObjectError::InvalidType)?;
                out.ty = VAL_STRING;
                out.string = text.as_ptr();
                stored_strings.push(text);
            }
            Variant::Octet(bytes) => {
                out.ty = VAL_OCTET;
                out.string = bytes.as_slice().as_ptr() as *const c_char;
                out.array_count =
                    c_int::try_from(bytes.len()).map_err(|_| ObjectError::InvalidType)?;
            }
            Variant::Object(closure) => match closure.object() {
                None => {
                    out.ty = VAL_NULL;
                }
                Some(object) => {
                    let id = match object.engine_id() {
                        Some(id) => id,
                        None => {
                            let retained = retain_host_object(host, object, globals)?;
                            let id = retained.raw_id();
                            stored_retained.push(retained);
                            id
                        }
                    };
                    let ctx_ptr = match closure.objthis() {
                        Some(ctx_obj) => match ctx_obj.engine_id() {
                            Some(ctx_id) => ctx_id.as_ptr() as *const *const c_char,
                            None => {
                                let retained = retain_host_object(host, ctx_obj, globals)?;
                                let ptr = retained.raw_id().as_ptr() as *const *const c_char;
                                stored_retained.push(retained);
                                ptr
                            }
                        },
                        None => ptr::null(),
                    };
                    out.ty = VAL_OBJECT;
                    out.retained = id.as_ptr() as usize;
                    out.array = ctx_ptr;
                }
            },
        }
        values.push(out);
    }
    Ok(values)
}

fn c_abi_result(host: &Tjs2Engine, out: Value, error: *mut c_char) -> Result<Variant, ObjectError> {
    if !error.is_null() {
        // SAFETY: the callback wrote a malloc-compatible string in its error slot.
        let message = unsafe { CStr::from_ptr(error) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: `tjs2_free_string` releases the callback's error string.
        unsafe { tjs2_free_string(error) };
        return Err(ObjectError::Engine(
            tjs::vm::runtime::string::TjsString::from(message),
        ));
    }
    match out.ty {
        VAL_VOID => Ok(Variant::Void),
        VAL_NULL => Ok(Variant::Object(Closure::null())),
        VAL_INTEGER => Ok(Variant::Integer(out.integer)),
        VAL_REAL => Ok(Variant::Real(out.real)),
        VAL_STRING => {
            if out.string.is_null() {
                return Ok(Variant::String(tjs::vm::runtime::string::TjsString::new()));
            }
            // SAFETY: a string result is NUL-terminated and owned by the callback until read.
            let text = unsafe { CStr::from_ptr(out.string) }
                .to_string_lossy()
                .into_owned();
            Ok(Variant::String(tjs::vm::runtime::string::TjsString::from(
                text,
            )))
        }
        VAL_OCTET => {
            let len = usize::try_from(out.array_count).map_err(|_| ObjectError::InvalidType)?;
            let bytes = if len == 0 || out.string.is_null() {
                Vec::new()
            } else {
                // SAFETY: the callback's octet scratch stays live until the next call.
                unsafe { slice::from_raw_parts(out.string as *const u8, len) }.to_vec()
            };
            Ok(Variant::Octet(tjs::vm::runtime::octet::Octet::from(bytes)))
        }
        VAL_ARRAY => {
            let count = usize::try_from(out.array_count).map_err(|_| ObjectError::InvalidType)?;
            let mut items = Vec::with_capacity(count);
            if count > 0 && !out.array.is_null() {
                // SAFETY: the callback's array scratch holds `count` NUL-terminated pointers.
                let ptrs = unsafe { slice::from_raw_parts(out.array, count) };
                for &ptr in ptrs {
                    let s = if ptr.is_null() {
                        String::new()
                    } else {
                        // SAFETY: each element is a NUL-terminated string.
                        unsafe { CStr::from_ptr(ptr) }
                            .to_string_lossy()
                            .into_owned()
                    };
                    items.push(TjsValue::String(s));
                }
            }
            let array = crate::natives::construct::array_of(host, &items)
                .map_err(|e| ObjectError::Engine(tjs::vm::runtime::string::TjsString::from(e)))?;
            let handle = CHandle::new(Rc::new(host.share()), array)?;
            Ok(Variant::Object(Closure::bound(Rc::new(handle))))
        }
        VAL_RETAINED => {
            let Some(retained) = std::num::NonZeroUsize::new(out.retained) else {
                return Ok(Variant::Object(Closure::null()));
            };
            let id = Tjs2ValueId::from(retained.get() as *mut c_void);
            // SAFETY: `VAL_RETAINED` transfers ownership of the retention to us.
            let detached = unsafe { host.adopt_retained(id) };
            let handle = CHandle::new(Rc::new(host.share()), detached)?;
            Ok(Variant::Object(Closure::bound(Rc::new(handle))))
        }
        _ => Err(ObjectError::InvalidType),
    }
}
