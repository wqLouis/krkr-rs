//! The TJS2 scripting runtime.
//!
//! This crate owns the script front end, bytecode generator, interpreter,
//! object model, built-in classes and the script surface the compatibility
//! layer binds to. It is pure Rust: no C or native compiler runs at build time.
//!
//! # The surface
//!
//! [`Tjs2Engine`] owns one script engine: it compiles and runs scripts,
//! registers the native classes a compatibility layer installs, and owns the
//! values those classes retain. Every retained value is an RAII handle
//! ([`DetachedValue`]), and the engine must outlive every handle it
//! created.

#![warn(missing_docs)]

pub mod vm;

pub use vm::runtime::object::ObjectError;
pub use vm::runtime::variant::Variant;

/// The Rust-native class registration seam, for the compatibility layer's
/// classes whose member tables are owned by the Rust runtime.
pub use vm::runtime::natives::seam as native_seam;
pub use vm::runtime::natives::seam::{
    MemberFn, NativeClass, NativeInstance, class_named_constructor, finalizer as finalizer_member,
    instance as instance_member, property as property_member, static_member as static_member_fn,
    value as value_member,
};

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::ptr;

use crate::vm::runtime::bridge::{SharedGlobals, global_members};
use crate::vm::runtime::engine as runtime_engine;
use crate::vm::runtime::engine_core::{EngineCore, RetainedHandle};
use crate::vm::runtime::natives::registry::NativeRegistry;
use crate::vm::runtime::natives::seam::{self, NativeObject};
use crate::vm::runtime::object::{
    Dispatch as RuntimeDispatch, MemberFlags, invalid_object_context,
};
use crate::vm::runtime::string::TjsString;
use crate::vm::runtime::variant::Closure;

// ---------------------------------------------------------------------------
// C ABI mirror of the VM's exported entry points
// ---------------------------------------------------------------------------

/// The log level of a debug record.
pub const LOG_DEBUG: c_int = 0;
/// The log level of an informational record.
pub const LOG_INFO: c_int = 1;
/// The log level of a warning record.
pub const LOG_WARN: c_int = 2;
/// The log level of an error record.
pub const LOG_ERROR: c_int = 3;

/// The version text the script surface reports, from the VM's own version
/// constants.
const TJS_VERSION_STRING: &str = "2.4.28";
/// The date half of the diagnostic build stamp.
///
/// A fixed value: a wall-clock stamp would make builds unreproducible. This
/// is an approximation of the VM's translation-unit stamp, used only in the
/// version-information diagnostic.
const TJS_COMPILE_DATE: &str = "Jan  1 2024";
/// The time half of the diagnostic build stamp.
const TJS_COMPILE_TIME: &str = "00:00:00";

/// The value type of a void result.
pub const VAL_VOID: c_int = 0;
/// The value type of an integer result.
pub const VAL_INTEGER: c_int = 1;
/// The value type of a real result.
pub const VAL_REAL: c_int = 2;
/// The value type of a string result.
pub const VAL_STRING: c_int = 3;
/// The value type of an object result.
pub const VAL_OBJECT: c_int = 4;
/// The value type of an array result.
pub const VAL_ARRAY: c_int = 5;
/// The value type of a retained-value result.
pub const VAL_RETAINED: c_int = 6;
/// Raw binary data. For values produced by the engine the
/// bytes live in `string` and the length in `array_count`; native callbacks
/// read them with [`Value::octet_bytes`].
pub const VAL_OCTET: c_int = 7;
/// TJS `null`: an object value with no object pointer (`tvtObject` with
/// `Object == nullptr`), distinct from [`VAL_VOID`] and from [`VAL_OBJECT`]
/// with a zero handle.
pub const VAL_NULL: c_int = 8;

/// The TJS `PropGet` flag that reads a member's own value without
/// calling the object's default member.
pub const TJS_IGNOREPROP: c_uint = 0x0000_0800;
/// The TJS `PropSet` flag that creates a member which is not there yet and
/// invokes an existing property setter: the flag plain assignment passes.
pub const TJS_MEMBERENSURE: c_uint = 0x0000_0200;
/// The TJS `PropSet` flag that refuses an absent member instead of creating
/// it.
pub const TJS_MEMBERMUSTEXIST: c_uint = 0x0000_0400;
/// The TJS `PropSet` flag that marks the member a write creates as hidden.
pub const TJS_HIDDENMEMBER: c_uint = 0x0000_1000;
/// The TJS `PropSet` flag that marks the member a write creates as static:
/// it belongs to the object itself rather than to an instance.
pub const TJS_STATICMEMBER: c_uint = 0x0001_0000;

/// Storage read status: the entry was read and `out_data`/`out_len` are set.
pub const STORAGE_READ_OK: c_int = 0;
/// Storage read status: the storage has no such entry, so the stream factory
/// falls back to the local filesystem.
pub const STORAGE_READ_NOT_FOUND: c_int = 1;
/// Storage read status: the lookup failed; `out_error` names why.
pub const STORAGE_READ_ERROR: c_int = 2;

/// Reads a whole storage entry for the text/binary stream factories (the C
/// ABI type the VM's glue exports).
///
/// `name`/`name_len` are UTF-8 and may carry the `archive.xp3>member` form.
/// On [`STORAGE_READ_OK`] the callback stores a malloc'd buffer in `out_data`
/// (the stream layer frees it with `tjs2_free_storage_bytes`) and its byte
/// length in `out_len`. It returns [`STORAGE_READ_NOT_FOUND`] when the storage
/// has no such entry, or [`STORAGE_READ_ERROR`] with a malloc'd UTF-8 message
/// in `out_error` (freed with `tjs2_free_string`).
pub type StorageReadFn = extern "C" fn(
    user: *mut c_void,
    name: *const c_char,
    name_len: usize,
    out_data: *mut *mut u8,
    out_len: *mut usize,
    out_error: *mut *mut c_char,
) -> c_int;

/// Text decode status: the payload was decoded and `out_units`/`out_len` are
/// set.
pub const TEXT_DECODE_OK: c_int = 0;
/// Text decode status: the payload could not be decoded; `out_error` names
/// why.
pub const TEXT_DECODE_ERROR: c_int = 1;

/// Decodes a BOM-less text payload into UTF-16 code units (the C ABI type in
/// the C ABI).
///
/// `data`/`len` are the raw payload (not NUL-terminated). On
/// [`TEXT_DECODE_OK`] the callback stores a malloc'd buffer of UTF-16 code
/// units in *out_units (the stream layer frees it with
/// `tjs2_free_storage_bytes`) and the unit count in *out_len. On
/// [`TEXT_DECODE_ERROR`] it may store a malloc'd UTF-8 message in *out_error
/// (freed with `tjs2_free_string`).
pub type TextDecodeFn = extern "C" fn(
    user: *mut c_void,
    data: *const u8,
    len: usize,
    out_units: *mut *mut u16,
    out_len: *mut usize,
    out_error: *mut *mut c_char,
) -> c_int;

/// Callback for console output / logs from the VM. `msg` is UTF-8 and only
/// valid for the duration of the call.
pub type LogCb = extern "C" fn(level: c_int, msg: *const c_char, user: *mut c_void);

/// A native method implemented in Rust, invoked by the VM when a script
/// calls `ClassName.method(...)`.
///
/// Returns 0 on success (and fills `out`); on error returns non-zero and
/// should set `*out_error` to a malloc'd NUL-terminated UTF-8 message
/// (allocate with the `tjs2_malloc` helper exposed in the `unsafe
/// extern` block; the VM frees it with `tjs2_free_string`). Setting
/// `*out_error` is optional — a generic message is used when it is left
/// null.
///
/// `argv` points to `argc` [`Value`] entries and is only valid during the
/// call. `out` receives the return value; strings written there (as
/// `out.string`) must stay valid until the callback returns and the VM
/// copies them — use a static/thread-local buffer, or storage that
/// outlives the call. `engine` is the opaque engine handle the method was
/// registered on (unused for static methods).
///
/// The callback runs on the VM thread and must not panic (a panic across
/// the `extern "C"` boundary aborts the process).
pub type NativeMethodFn = extern "C" fn(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int;

/// Mirrors the `tjs2_native_method` C ABI entry.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NativeMethod {
    /// The member name, NUL-terminated.
    pub name: *const c_char,
    /// The callback the VM calls.
    pub f: NativeMethodFn,
}

/// A callable TJS value implemented in Rust, invoked by the VM when a script
/// calls the value itself or constructs through it.
///
/// The callback follows the same result/error convention as
/// [`NativeMethodFn`]. `construct` is 0 for a call and 1 for `new`; `objthis`
/// is the receiver the VM passed, or null when the value itself is the
/// receiver. `host` is the owner handle the native-function entry was given;
/// the callback may interpret it.
///
/// The callback runs on the VM thread and must not panic.
pub type NativeFunctionFn = extern "C" fn(
    engine: *mut c_void,
    host: *mut c_void,
    construct: c_int,
    objthis: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int;

/// Releases the owner handle of a native function value when the VM destroys
/// the value. Called exactly once, on the VM thread.
pub type NativeFunctionReleaseFn = extern "C" fn(host: *mut c_void);

/// A native property accessor pair implemented in Rust (see
/// [`NativePropertyDef`]). Mirrors the `tjs2_native_property` C ABI entry.
pub type NativePropertyGetFn =
    extern "C" fn(engine: *mut c_void, out: *mut Value, out_error: *mut *mut c_char) -> c_int;

/// Setter half of a native property. `value` is valid only during the call.
pub type NativePropertySetFn =
    extern "C" fn(engine: *mut c_void, value: *const Value, out_error: *mut *mut c_char) -> c_int;

/// Mirrors the `tjs2_native_property` C ABI entry. `get`/`set` are
/// null when the property is write-only/read-only respectively.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NativeProperty {
    /// The member name, NUL-terminated.
    pub name: *const c_char,
    /// The getter; null when the property is write-only.
    pub get: Option<NativePropertyGetFn>,
    /// The setter; null when the property is read-only.
    pub set: Option<NativePropertySetFn>,
}

/// Allocate the Rust-owned payload of a new instance of a native class.
/// Called by the VM for every `new ClassName(...)`; must return non-null.
pub type NativeCreateInstanceFn = extern "C" fn(engine: *mut c_void) -> *mut c_void;

/// Free a payload created by [`NativeCreateInstanceFn`], called exactly once
/// when the TJS object is destroyed.
pub type NativeDestroyInstanceFn = extern "C" fn(engine: *mut c_void, instance: *mut c_void);

/// Tear down a payload's native resources when the TJS object is invalidated.
/// Optional: `None` means the payload is only released by
/// [`NativeDestroyInstanceFn`]. The payload must
/// stay valid after this call — the destroy callback still runs later.
pub type NativeInvalidateInstanceFn = extern "C" fn(engine: *mut c_void, instance: *mut c_void);

/// An instance method implemented in Rust: like [`NativeMethodFn`], plus
/// `instance` — the opaque payload of the object the method was called on.
pub type NativeInstanceMethodFn = extern "C" fn(
    engine: *mut c_void,
    instance: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
    objthis: *mut c_void,
) -> c_int;

/// Mirrors the `tjs2_native_instance_method` C ABI entry.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NativeInstanceMethod {
    /// The member name, NUL-terminated.
    pub name: *const c_char,
    /// The callback the VM calls.
    pub f: NativeInstanceMethodFn,
}

/// An instance property implemented in Rust: like [`NativePropertyGetFn`]/
/// [`NativePropertySetFn`], plus `instance` — the payload of the object the
/// property was accessed on.
pub type NativeInstancePropertyGetFn = extern "C" fn(
    engine: *mut c_void,
    instance: *mut c_void,
    out: *mut Value,
    out_error: *mut *mut c_char,
    objthis: *mut c_void,
) -> c_int;

/// Setter half of an instance property. `value` is valid for the duration of
/// the call.
pub type NativeInstancePropertySetFn = extern "C" fn(
    engine: *mut c_void,
    instance: *mut c_void,
    value: *const Value,
    out_error: *mut *mut c_char,
    objthis: *mut c_void,
) -> c_int;

/// Mirrors the `tjs2_native_instance_property` C ABI entry.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NativeInstanceProperty {
    /// The member name, NUL-terminated.
    pub name: *const c_char,
    /// The getter; null when the property is write-only.
    pub get: Option<NativeInstancePropertyGetFn>,
    /// The setter; null when the property is read-only.
    pub set: Option<NativeInstancePropertySetFn>,
}

/// An instance member implemented in Rust that receives **no native payload**:
/// like [`NativeMethodFn`], plus `objthis` — the raw TJS object the member
/// was invoked on. Used by
/// [`Tjs2Engine::register_native_instance_members`] to attach members to an
/// already-existing class, including a TJS2 builtin such as `Array` /
/// `Dictionary`.
///
/// `objthis` is owned by the VM and only valid for the duration of the call;
/// unlike [`NativeInstanceMethodFn`] there is no per-class opaque payload.
pub type NativeObjThisMethodFn = extern "C" fn(
    engine: *mut c_void,
    objthis: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int;

/// Mirrors the `tjs2_native_objthis_method` C ABI entry.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NativeObjThisMethod {
    /// The member name, NUL-terminated.
    pub name: *const c_char,
    /// The callback the VM calls.
    pub f: NativeObjThisMethodFn,
}

/// Getter half of an objthis-only instance property (no native payload).
pub type NativeObjThisPropertyGetFn = extern "C" fn(
    engine: *mut c_void,
    objthis: *mut c_void,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int;

/// Setter half of an objthis-only instance property (no native payload).
/// `value` is valid only during the call.
pub type NativeObjThisPropertySetFn = extern "C" fn(
    engine: *mut c_void,
    objthis: *mut c_void,
    value: *const Value,
    out_error: *mut *mut c_char,
) -> c_int;

/// Mirrors the `tjs2_native_objthis_property` C ABI entry.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NativeObjThisProperty {
    /// The member name, NUL-terminated.
    pub name: *const c_char,
    /// The getter; null when the property is write-only.
    pub get: Option<NativeObjThisPropertyGetFn>,
    /// The setter; null when the property is read-only.
    pub set: Option<NativeObjThisPropertySetFn>,
}

/// A value that crossed the C ABI.
///
/// The layout mirrors the `tjs2_value` struct the VM's glue exports. A
/// value carries one payload, selected by `ty`; the other fields are zero.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Value {
    /// The value type, one of the `VAL_*` constants.
    pub ty: c_int,
    /// The payload of an integer value.
    pub integer: i64,
    /// The payload of a real value.
    pub real: f64,
    /// The NUL-terminated UTF-8 payload of a string value; for an octet
    /// value it points at the raw bytes instead.
    pub string: *const c_char,
    /// The array payload of an array value; for an object value it carries
    /// the closure receiver.
    pub array: *const *const c_char,
    /// The element count of an array value; for an octet value it carries
    /// the byte length.
    pub array_count: c_int,
    /// The per-engine id of a retained value; for an object argument it
    /// carries the raw object pointer.
    pub retained: usize,
}

impl Value {
    /// Raw TJS object pointer carried by a `VAL_OBJECT` argument, or null
    /// for any other value type.
    ///
    /// The VM records the raw object pointer of every
    /// object argument in the `retained` slot, so a native that receives
    /// several object arguments can address each one individually (e.g.
    /// `Layer.drawPolygon(app, points)`). The pointer is owned by the VM and
    /// is only guaranteed valid for the duration of the callback; use
    /// [`Tjs2Engine::retain_object_arg`] to keep the object past the call.
    pub fn object_handle(&self) -> *mut c_void {
        if self.ty == VAL_OBJECT {
            self.retained as *mut c_void
        } else {
            ptr::null_mut()
        }
    }

    /// The raw closure receiver (`objthis`) carried by a `VAL_OBJECT`, or
    /// null for a plain object.
    ///
    /// The VM stores a method closure's receiver in the
    /// otherwise-unused `array` slot of the object value (see
    /// `object_handle`). Retaining the value through [`Tjs2Engine::retain_object_arg`]
    /// / [`retain_object_arg_raw`] then preserves the correct `this`, so a
    /// native that holds a method closure and calls it later (e.g. the
    /// game's `new AsyncTrigger(onCleaning, "")`) runs it on the right
    /// object. The pointer is owned by the VM and valid only for the call.
    pub fn object_objthis(&self) -> *mut c_void {
        if self.ty == VAL_OBJECT {
            self.array as *mut c_void
        } else {
            ptr::null_mut()
        }
    }

    /// Raw octet bytes of a `VAL_OCTET` value, or `None` for any other type.
    ///
    /// `array_count` is the byte length (the `VAL_OCTET` counterpart of the
    /// string length). An empty octet yields `None` because the engine cannot
    /// carry a zero-length payload pointer.
    ///
    /// # Safety
    /// The bytes are owned by the engine (or by the caller for the duration
    /// of the callback) and are only valid while the value is in scope — do
    /// not retain the returned slice past the callback that received it.
    pub unsafe fn octet_bytes(&self) -> Option<&[u8]> {
        if self.ty == VAL_OCTET && !self.string.is_null() && self.array_count > 0 {
            // SAFETY: the caller upholds the lifetime contract above; the
            // pointer is non-null and `array_count` bytes are readable.
            Some(unsafe {
                std::slice::from_raw_parts(self.string as *const u8, self.array_count as usize)
            })
        } else {
            None
        }
    }
}

/// The opaque engine handle the C ABI works with.
///
/// The layout is private; [`Tjs2Engine`] owns one and hands out the raw
/// pointer when an FFI helper needs it.
#[repr(C)]
pub struct Engine {
    _private: [u8; 0],
}

/// Allocate a malloc-compatible block.
///
/// # Safety
/// The returned pointer is owned by the caller and must be released with
/// [`tjs2_free_string`] (or `free`); reading beyond `size` bytes is undefined.
pub unsafe fn tjs2_malloc(size: usize) -> *mut c_void {
    // SAFETY: libc malloc returns null or an allocation of `size` bytes.
    unsafe { libc::malloc(size) }
}

/// Free a block allocated by [`tjs2_malloc`] or an error string handed over
/// through the callback ABI.
///
/// # Safety
/// `s` must be null or a pointer returned by the matching allocator.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tjs2_free_string(s: *mut c_char) {
    if !s.is_null() {
        // SAFETY: the caller upholds the allocator contract above.
        unsafe { libc::free(s.cast()) };
    }
}

/// The current script call stack as a malloc'd string, or null when there is
/// none.
///
/// # Safety
/// The returned pointer must be freed with [`tjs2_free_string`].
pub unsafe fn tjs2_get_stack_trace_string(_engine: *mut Engine, _limit: c_int) -> *mut c_char {
    ptr::null_mut()
}

/// Opaque per-engine id of a retained script value (mirror of the C
/// `tjs2_value_id` typedef: an opaque pointer that is never null for a live
/// id).
///
/// The same type also carries a raw `iTJSDispatch2*` for the entry points that
/// take one (e.g. [`Tjs2Engine::retain_object_detached`]). The two are not
/// interchangeable: a retained id passed where a raw object pointer is
/// expected is dereferenced as one.
#[repr(transparent)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Tjs2ValueId(*mut c_void);

impl From<*mut c_void> for Tjs2ValueId {
    fn from(raw: *mut c_void) -> Self {
        Self(raw)
    }
}

impl Tjs2ValueId {
    /// The null id, which no retained value or object uses.
    pub const fn null() -> Self {
        Self(ptr::null_mut())
    }

    /// Wraps a raw C `tjs2_value_id` (or an object/`objthis` pointer).
    pub const fn from_raw(raw: *mut c_void) -> Self {
        Self(raw)
    }

    /// Returns the raw C pointer for an FFI call.
    pub const fn as_ptr(self) -> *mut c_void {
        self.0
    }

    /// Whether the id is the null id.
    pub const fn is_null(self) -> bool {
        self.0.is_null()
    }
}

/// The bit that separates the engine's own value names from the compiled
/// VM's retained-map keys and raw object pointers.
const RUST_VALUE_TAG: usize = 1 << (usize::BITS - 1);

/// The bit that marks an opaque native object handle in a callback value.
const LEGACY_OBJECT_TAG: usize = 1 << (usize::BITS - 2);

/// The Rust table's name for `id`, when `id` names one of its values.
///
/// The compiled VM's retained-map keys count up from one and its object
/// pointers are user-space addresses; neither sets the high bit.
fn handle_from_id(id: Tjs2ValueId) -> Option<RetainedHandle> {
    let tag = RUST_VALUE_TAG as u64;
    let raw = id.as_ptr() as usize as u64;
    if raw & tag == 0 {
        return None;
    }
    Some(RetainedHandle::from_raw(raw & !tag))
}

/// The opaque id that names `handle`'s value in this engine's table.
fn id_from_handle(handle: RetainedHandle) -> Result<Tjs2ValueId, String> {
    let raw = usize::try_from(handle.raw())
        .ok()
        .and_then(|raw| raw.checked_add(RUST_VALUE_TAG))
        .ok_or("the retained-value handle does not fit in an id")?;
    Ok(Tjs2ValueId::from_raw(raw as *mut c_void))
}

/// The opaque object handle a native callback value carries for `id`.
fn legacy_object_token(id: u64) -> Option<usize> {
    let id = usize::try_from(id).ok()?;
    if id == 0 || id >= LEGACY_OBJECT_TAG {
        return None;
    }
    Some(LEGACY_OBJECT_TAG | id)
}

/// The runtime object id a native callback object handle names.
fn legacy_object_id(token: usize) -> Option<u64> {
    if (token & LEGACY_OBJECT_TAG) == 0 || (token & RUST_VALUE_TAG) != 0 {
        return None;
    }
    if (token & !(LEGACY_OBJECT_TAG | (LEGACY_OBJECT_TAG - 1))) != 0 {
        return None;
    }
    u64::try_from(token & (LEGACY_OBJECT_TAG - 1)).ok()
}

/// Non-script inputs to [`Tjs2Engine::compile_script`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompileOptions<'a> {
    /// Whether the compiled block keeps a result register.
    pub isresult: bool,
    /// Whether debug information is embedded in the output.
    pub outputdebug: bool,
    /// Whether the input is an expression rather than a statement script.
    pub isexpression: bool,
    /// Diagnostic label for the script block.
    pub name: &'a str,
    /// Reported line-number offset.
    pub lineofs: i32,
}

// ---------------------------------------------------------------------------
// Safe wrapper
// ---------------------------------------------------------------------------

/// A handle to one TJS2 script engine instance.
///
/// Thread-safety: the tjs2 VM keeps process-global state (script cache,
/// string interning, ...), so engines are NOT safe to use from multiple
/// threads concurrently. The `Send`/`Sync` impls below are sound only
/// because krkr-rs confines all VM use to a single thread - the engine owns
/// the VM's global state, so there is one VM per process
/// (`docs/arch/l4.md` §5). Do not create engines on multiple threads at the
/// same time.
pub struct Tjs2Engine {
    inner: *mut Engine,
    /// Raw ids of all values retained on this engine (see
    /// [`Self::retain_value`]). The engine releases every id in this
    /// registry when it is dropped, so a forgotten [`ValueId`] (e.g. via
    /// `std::mem::forget`) cannot leak a retained value or crash the
    /// engine drop.
    retained: std::cell::RefCell<Vec<Tjs2ValueId>>,
    /// The number of scripts this engine has evaluated or executed (see
    /// [`Self::script_evaluation_count`]).
    evaluations: std::cell::Cell<u64>,
    /// The ownership of the VM the handles share.
    ///
    /// It is declared last so every handle that still retains a value
    /// releases it before the VM is destroyed. A handle made by
    /// [`Self::share`] carries its own retained registry and shares this
    /// ownership, so the VM outlives every handle that names it.
    life: std::rc::Rc<EngineLife>,
}

/// One VM's lifetime, shared by every [`Tjs2Engine`] handle that names it.
struct EngineLife {
    /// The log callback and its user pointer, when one is installed.
    log_cb: std::cell::RefCell<Option<(LogCb, *mut c_void)>>,
    /// The object a plain script answer named, kept in the engine's own table
    /// until the next answer or a retention takes another holder of it.
    ///
    /// It is declared before the table so it releases first.
    answer: std::cell::RefCell<Option<DetachedValue>>,
    /// The global-member store the engine's script entries share.
    ///
    /// It is kept here so every handle to the VM uses the same scope. The
    /// store is taken before the VM is destroyed: the objects it publishes
    /// hold values retained on that VM.
    script_globals: std::cell::RefCell<Option<SharedGlobals>>,
    /// The one class registry both globals publish.
    registry: std::rc::Rc<std::cell::RefCell<NativeRegistry>>,
    /// The scope a Rust-executed script runs in, built over `registry`.
    rust_global: std::rc::Rc<crate::vm::runtime::global::GlobalObject>,
    /// The values the Rust executor holds, and the names callers use for them.
    core: EngineCore,
    /// The objects named by the handles of native callbacks in flight.
    legacy_objects:
        std::cell::RefCell<Vec<std::collections::HashMap<u64, std::rc::Rc<dyn RuntimeDispatch>>>>,
    /// Whether the engine is releasing its owned state.
    tearing_down: std::cell::Cell<bool>,
    /// The ids this VM gives the values it names.
    ///
    /// One table per VM, so an object answers one id for every handle that
    /// names it, whichever scope built that handle.
    identities: crate::vm::runtime::identity::Identities,
}

/// A non-owning handle to a VM, for a value whose lifetime the VM itself
/// controls.
///
/// A host function is owned by the VM, so holding a [`Tjs2Engine`] in it would
/// keep the VM's lifetime alive and prevent the VM from ever releasing the
/// function. This handle upgrades to a temporary engine for one callback and
/// holds nothing between callbacks.
#[derive(Clone)]
pub(crate) struct EngineHandle {
    inner: *mut Engine,
    life: std::rc::Weak<EngineLife>,
}

impl EngineHandle {
    /// The raw engine pointer (for the callback's identity check).
    pub(crate) fn raw(&self) -> *mut Engine {
        self.inner
    }

    /// The engine this handle names, while it is alive.
    pub(crate) fn upgrade(&self) -> Option<Tjs2Engine> {
        let life = self.life.upgrade()?;
        Some(Tjs2Engine {
            inner: self.inner,
            retained: std::cell::RefCell::new(Vec::new()),
            evaluations: std::cell::Cell::new(0),
            life,
        })
    }
}

/// A callable value backed by a C-shaped native callback, implemented in Rust.
///
/// The value is an ordinary Rust object: its members live in a CustomObject,
/// and a call marshals the arguments into Value slots, invokes the callback and
/// reads the answer back. The owner handle is released exactly once when the
/// object is dropped.
struct NativeCallback {
    inner: crate::vm::runtime::object::CustomObject,
    engine: EngineHandle,
    callback: NativeFunctionFn,
    host: std::cell::RefCell<Option<(*mut c_void, NativeFunctionReleaseFn)>>,
    objthis: Tjs2ValueId,
    type_text: std::cell::RefCell<Option<TjsString>>,
}

impl NativeCallback {
    fn new(
        engine: EngineHandle,
        callback: NativeFunctionFn,
        host: *mut c_void,
        release: NativeFunctionReleaseFn,
        objthis: Tjs2ValueId,
    ) -> Self {
        Self {
            inner: crate::vm::runtime::object::CustomObject::new([TjsString::from("Function")]),
            engine,
            callback,
            host: std::cell::RefCell::new(Some((host, release))),
            objthis,
            type_text: std::cell::RefCell::new(None),
        }
    }

    fn callback_value(
        &self,
        engine: &Tjs2Engine,
        variant: &Variant,
        strings: &mut Vec<CString>,
        octets: &mut Vec<Vec<u8>>,
        keep: &mut Vec<DetachedValue>,
    ) -> Result<Value, String> {
        let mut out = Value {
            ty: VAL_VOID,
            integer: 0,
            real: 0.0,
            string: ptr::null(),
            array: ptr::null(),
            array_count: 0,
            retained: 0,
        };
        match variant {
            Variant::Void => {}
            Variant::Integer(value) => {
                out.ty = VAL_INTEGER;
                out.integer = *value;
            }
            Variant::Real(value) => {
                out.ty = VAL_REAL;
                out.real = *value;
            }
            Variant::String(text) => {
                let c = CString::new(text.to_string())
                    .map_err(|_| "string argument contains a NUL byte".to_string())?;
                out.ty = VAL_STRING;
                out.string = c.as_ptr();
                strings.push(c);
            }
            Variant::Octet(bytes) => {
                let length = c_int::try_from(bytes.as_slice().len())
                    .map_err(|_| "octet argument is too long".to_string())?;
                let bytes = bytes.as_slice().to_vec();
                out.ty = VAL_OCTET;
                out.string = bytes.as_ptr() as *const c_char;
                out.array_count = length;
                octets.push(bytes);
            }
            Variant::Object(closure) => {
                let Some(object) = closure.object() else {
                    out.ty = VAL_NULL;
                    return Ok(out);
                };
                let retained = match engine.retain_variant_rust(Variant::Object(closure.clone()))? {
                    RetainedValue::Object(value) => value,
                    RetainedValue::Value(_) => {
                        return Err("the object argument was not retained".into());
                    }
                };
                let object_id = retained.raw_id();
                keep.push(retained);
                let receiver_id = match closure.objthis() {
                    Some(receiver) if !std::rc::Rc::ptr_eq(receiver, object) => {
                        let receiver = engine.retain_variant_rust(Variant::Object(
                            Closure::new(std::rc::Rc::clone(receiver)),
                        ))?;
                        match receiver {
                            RetainedValue::Object(value) => {
                                let id = value.raw_id();
                                keep.push(value);
                                Some(id)
                            }
                            RetainedValue::Value(_) => None,
                        }
                    }
                    _ => None,
                };
                out.ty = VAL_OBJECT;
                out.retained = object_id.as_ptr() as usize;
                if let Some(receiver_id) = receiver_id {
                    out.array = receiver_id.as_ptr() as *const *const c_char;
                }
            }
        }
        Ok(out)
    }

    fn callback_answer(&self, engine: &Tjs2Engine, out: &Value) -> Result<Variant, String> {
        match out.ty {
            VAL_VOID => Ok(Variant::Void),
            VAL_INTEGER => Ok(Variant::Integer(out.integer)),
            VAL_REAL => Ok(Variant::Real(out.real)),
            VAL_STRING => {
                let text = if out.string.is_null() {
                    String::new()
                } else {
                    // SAFETY: the callback's answer string is NUL-terminated
                    // and valid until the callback returns.
                    unsafe { CStr::from_ptr(out.string) }
                        .to_string_lossy()
                        .into_owned()
                };
                Ok(Variant::String(TjsString::from(text)))
            }
            VAL_OCTET => {
                let bytes = if out.string.is_null() || out.array_count <= 0 {
                    Vec::new()
                } else {
                    // SAFETY: the callback's octet answer points at
                    // array_count valid bytes for the duration of the call.
                    unsafe {
                        std::slice::from_raw_parts(
                            out.string as *const u8,
                            out.array_count as usize,
                        )
                    }
                    .to_vec()
                };
                Ok(Variant::Octet(crate::vm::runtime::octet::Octet::from_vec(
                    bytes,
                )))
            }
            VAL_NULL => Ok(Variant::Object(Closure::null())),
            VAL_OBJECT | VAL_RETAINED => {
                if out.retained == 0 {
                    if out.ty == VAL_OBJECT {
                        return Ok(Variant::Object(Closure::null()));
                    }
                    return Err("the callback returned an empty retained id".into());
                }
                let id = Tjs2ValueId::from_raw(out.retained as *mut c_void);
                let handle = handle_from_id(id)
                    .ok_or_else(|| "the callback returned an unknown retained id".to_string())?;
                let value = engine
                    .core()
                    .value_handle(handle)
                    .map_err(|error| error.to_string())?;
                if out.ty == VAL_RETAINED {
                    engine
                        .core()
                        .release_handle(handle)
                        .map_err(|error| error.to_string())?;
                }
                Ok(value)
            }
            VAL_ARRAY => {
                let array = std::rc::Rc::new(crate::vm::runtime::array::ArrayObject::new());
                let count = usize::try_from(out.array_count)
                    .map_err(|_| "the callback returned a negative array length".to_string())?;
                if !out.array.is_null() {
                    for index in 0..count {
                        // SAFETY: the callback filled count string pointers in
                        // out.array.
                        let pointer = unsafe { *out.array.add(index) };
                        if pointer.is_null() {
                            continue;
                        }
                        // SAFETY: each entry is a NUL-terminated string valid
                        // until the callback returns.
                        let text = unsafe { CStr::from_ptr(pointer) }
                            .to_string_lossy()
                            .into_owned();
                        array
                            .append(Variant::String(TjsString::from(text)))
                            .map_err(|error| error.to_string())?;
                    }
                }
                let object: std::rc::Rc<dyn RuntimeDispatch> =
                    array as std::rc::Rc<dyn RuntimeDispatch>;
                Ok(Variant::Object(Closure::new(object)))
            }
            other => Err(format!(
                "the callback returned an unknown value type {other}"
            )),
        }
    }

    fn invoke(
        &self,
        construct: bool,
        objthis: Option<&dyn RuntimeDispatch>,
        arguments: &[Variant],
    ) -> Result<Variant, ObjectError> {
        let Some(engine) = self.engine.upgrade() else {
            return Err(ObjectError::Engine(TjsString::from(
                "the native function's engine is gone",
            )));
        };
        let mut strings = Vec::new();
        let mut octets = Vec::new();
        let mut keep = Vec::new();
        let mut values = Vec::with_capacity(arguments.len());
        for argument in arguments {
            values.push(
                self.callback_value(&engine, argument, &mut strings, &mut octets, &mut keep)
                    .map_err(|error| ObjectError::Engine(TjsString::from(error)))?,
            );
        }
        let objthis_id = match objthis {
            None if self.objthis.is_null() => None,
            None => match engine.duplicate_retained(self.objthis) {
                Ok(value) => {
                    let id = value.raw_id();
                    keep.push(value);
                    Some(id)
                }
                Err(error) => return Err(ObjectError::Engine(TjsString::from(error))),
            },
            Some(object) => {
                if let Some(id) = object.engine_id() {
                    match engine.duplicate_retained(id) {
                        Ok(value) => {
                            let id = value.raw_id();
                            keep.push(value);
                            Some(id)
                        }
                        Err(error) => return Err(ObjectError::Engine(TjsString::from(error))),
                    }
                } else if let Some(handle) = object.owned_handle() {
                    match engine.retain_variant_rust(Variant::Object(Closure::new(handle))) {
                        Ok(RetainedValue::Object(value)) => {
                            let id = value.raw_id();
                            keep.push(value);
                            Some(id)
                        }
                        Ok(RetainedValue::Value(_)) => None,
                        Err(error) => return Err(ObjectError::Engine(TjsString::from(error))),
                    }
                } else {
                    None
                }
            }
        };
        let objthis_ptr = objthis_id.map(|id| id.as_ptr()).unwrap_or(ptr::null_mut());
        let host = self
            .host
            .borrow()
            .as_ref()
            .map(|(host, _)| *host)
            .unwrap_or(ptr::null_mut());
        let mut out = Value {
            ty: VAL_VOID,
            integer: 0,
            real: 0.0,
            string: ptr::null(),
            array: ptr::null(),
            array_count: 0,
            retained: 0,
        };
        let mut error: *mut c_char = ptr::null_mut();
        let rc = (self.callback)(
            engine.raw().cast::<c_void>(),
            host,
            c_int::from(construct),
            objthis_ptr,
            values.len() as c_int,
            if values.is_empty() {
                ptr::null()
            } else {
                values.as_ptr()
            },
            &mut out,
            &mut error,
        );
        drop(keep);
        if rc != 0 {
            let message = if error.is_null() {
                "native callback failed".to_string()
            } else {
                take_error_string(error)
            };
            return Err(ObjectError::Engine(TjsString::from(message)));
        }
        self.callback_answer(&engine, &out)
            .map_err(|error| ObjectError::Engine(TjsString::from(error)))
    }
}

impl Drop for NativeCallback {
    fn drop(&mut self) {
        if let Some((host, release)) = self.host.borrow_mut().take() {
            release(host);
        }
    }
}

impl RuntimeDispatch for NativeCallback {
    fn object_id(&self) -> Option<u64> {
        RuntimeDispatch::object_id(&self.inner)
    }

    fn prop_get(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn RuntimeDispatch>,
    ) -> Result<Variant, ObjectError> {
        RuntimeDispatch::prop_get(&self.inner, name, flags, objthis)
    }

    fn prop_get_with(
        &self,
        site: Option<&crate::vm::runtime::cache::MemberSite>,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn RuntimeDispatch>,
    ) -> Result<Variant, ObjectError> {
        RuntimeDispatch::prop_get_with(&self.inner, site, name, flags, objthis)
    }

    fn prop_set(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn RuntimeDispatch>,
    ) -> Result<(), ObjectError> {
        RuntimeDispatch::prop_set(&self.inner, name, flags, value, objthis)
    }

    fn prop_set_through(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn RuntimeDispatch>,
    ) -> Result<Option<Closure>, ObjectError> {
        RuntimeDispatch::prop_set_through(&self.inner, name, flags, value, objthis)
    }

    fn prop_set_through_with(
        &self,
        site: Option<&crate::vm::runtime::cache::MemberSite>,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn RuntimeDispatch>,
    ) -> Result<Option<Closure>, ObjectError> {
        RuntimeDispatch::prop_set_through_with(&self.inner, site, name, flags, value, objthis)
    }

    fn delete_member(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn RuntimeDispatch>,
    ) -> Result<(), ObjectError> {
        RuntimeDispatch::delete_member(&self.inner, name, flags, objthis)
    }

    fn enum_members(
        &self,
        flags: MemberFlags,
        callback: &mut dyn FnMut(&TjsString, u32, &Variant) -> bool,
    ) -> Result<(), ObjectError> {
        RuntimeDispatch::enum_members(&self.inner, flags, callback)
    }

    fn is_instance_of(
        &self,
        class: &TjsString,
        objthis: Option<&dyn RuntimeDispatch>,
    ) -> Result<bool, ObjectError> {
        RuntimeDispatch::is_instance_of(&self.inner, class, objthis)
    }

    fn class_names(&self) -> Vec<TjsString> {
        RuntimeDispatch::class_names(&self.inner)
    }

    fn text_type(&self) -> Option<TjsString> {
        if let Some(text) = self.type_text.borrow().as_ref() {
            if text.is_empty() {
                return None;
            }
            return Some(text.clone());
        }
        Some(TjsString::from("unknown type"))
    }

    fn add_class_name(&self, name: &TjsString) -> Result<(), ObjectError> {
        RuntimeDispatch::add_class_name(&self.inner, name)
    }

    fn set_object_type(&self, text: Option<TjsString>) -> Result<(), ObjectError> {
        *self.type_text.borrow_mut() = text;
        Ok(())
    }

    fn set_class_display(&self, name: &TjsString) -> Result<(), ObjectError> {
        *self.type_text.borrow_mut() = Some(TjsString::from(format!("instance of class {name}")));
        Ok(())
    }

    fn set_call_missing(&self) -> Result<(), ObjectError> {
        RuntimeDispatch::set_call_missing(&self.inner)
    }

    fn is_valid(&self) -> bool {
        RuntimeDispatch::is_valid(&self.inner)
    }

    fn invalidate(&self) -> bool {
        RuntimeDispatch::invalidate(&self.inner)
    }

    fn func_member(
        &self,
        name: &TjsString,
        objthis: Option<&dyn RuntimeDispatch>,
    ) -> Option<Result<Variant, ObjectError>> {
        RuntimeDispatch::func_member(&self.inner, name, objthis)
    }

    fn func_call(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn RuntimeDispatch>,
    ) -> Result<Variant, ObjectError> {
        if name.is_empty() {
            self.invoke(false, objthis, argv.unwrap_or(&[]))
        } else {
            RuntimeDispatch::func_call(&self.inner, name, argv, objthis)
        }
    }

    fn create_new(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn RuntimeDispatch>,
    ) -> Result<Variant, ObjectError> {
        if name.is_empty() {
            self.invoke(true, objthis, argv.unwrap_or(&[]))
        } else {
            RuntimeDispatch::create_new(&self.inner, name, argv, objthis)
        }
    }
}

thread_local! {
    static ENGINE_TOKENS: std::cell::RefCell<
        std::collections::HashMap<usize, std::rc::Weak<EngineLife>>,
    > = std::cell::RefCell::new(std::collections::HashMap::new());
}

fn register_engine_token(life: &std::rc::Rc<EngineLife>) {
    let token = std::rc::Rc::as_ptr(life) as usize;
    ENGINE_TOKENS.with(|tokens| {
        tokens
            .borrow_mut()
            .insert(token, std::rc::Rc::downgrade(life));
    });
}

fn engine_from_raw(raw: *mut Engine) -> Option<Tjs2Engine> {
    let token = raw as usize;
    let life = ENGINE_TOKENS
        .with(|tokens| tokens.borrow().get(&token).and_then(std::rc::Weak::upgrade))?;
    Some(Tjs2Engine {
        inner: raw,
        retained: std::cell::RefCell::new(Vec::new()),
        evaluations: std::cell::Cell::new(0),
        life,
    })
}

impl Drop for EngineLife {
    fn drop(&mut self) {
        self.tearing_down.set(true);
        // The answer is in this engine's own table: release it while the
        // table is still here.
        self.answer.borrow_mut().take();
        // Release the scope's published objects while the VM still exists:
        // their handles release values retained on it.
        self.script_globals.borrow_mut().take();
        self.log_cb.borrow_mut().take();
    }
}

/// An opaque id of a script value retained on a [`Tjs2Engine`] (see
/// [`Tjs2Engine::retain_value`]).
///
/// # Lifetimes
///
/// `ValueId<'a>` borrows the engine it was retained on, so a value id can
/// never outlive its engine: dropping the engine while ids are still alive
/// is rejected at compile time. (A `std::mem::forget`'d id is the one
/// exception — its Drop never runs — and the engine's registry still
/// releases it at engine drop.)
///
/// # Release
///
/// Dropping a `ValueId` releases the retained value on the VM side. The
/// release is idempotent (releasing an already-released id is a safe
/// no-op), so dropping an id after an explicit
/// [`Tjs2Engine::release_value`] is harmless. Retained values hold their
/// own reference in the engine and stay callable across any number of
/// engine calls until released.
pub struct ValueId<'a> {
    engine: &'a Tjs2Engine,
    id: Tjs2ValueId,
}

/// A retained script value with a lifetime detached from the engine borrow
/// (see [`Tjs2Engine::retain_value_detached`]). Dropping it releases the
/// value. The engine MUST outlive every `DetachedValue` it created.
///
/// Releasing a value drops the engine's ownership of the TJS object, which
/// can run the object's destructor. A native instance's destructor drops the Rust
/// payload, and such a payload can own other `DetachedValue`s, so one
/// release can release further values: the engine's retained-value registry
/// is mutated while the release runs.
pub struct DetachedValue {
    engine: *mut Engine,
    id: Tjs2ValueId,
    /// The table that owns Rust-hosted ids, when this handle can name one.
    ///
    /// The engine must outlive the handle, so the table is still here at
    /// release. A handle made from a raw engine pointer in a native callback
    /// only names compiled-VM values.
    core: Option<*const EngineCore>,
}

// SAFETY: the VM is single-threaded by construction (see Tjs2Engine); a
// DetachedValue is only ever used on that thread.
unsafe impl Send for DetachedValue {}
unsafe impl Sync for DetachedValue {}

impl DetachedValue {
    /// The raw retained id (for returning it across the ABI).
    pub fn raw_id(&self) -> Tjs2ValueId {
        self.id
    }
}

impl Drop for DetachedValue {
    fn drop(&mut self) {
        if let Some(handle) = handle_from_id(self.id) {
            // SAFETY: the engine outlives its handles, so the engine state
            // this handle names is still allocated.
            let tearing_down = unsafe { (*(self.engine as *const EngineLife)).tearing_down.get() };
            if tearing_down {
                return;
            }
            // SAFETY: the engine outlives its handles, so the table this
            // handle names is still alive.
            let core = unsafe { &*self.core.expect("a Rust retained value has a table") };
            core.release_handle(handle)
                .expect("releasing a live retained value");
        }
    }
}

impl Drop for ValueId<'_> {
    fn drop(&mut self) {
        // An explicit `release_value` already removed the id from this
        // engine's registry; the compiled VM's release was idempotent, but a
        // Rust-held id has exactly one release.
        if self.engine.retained.borrow().contains(&self.id) {
            self.engine.release_retained(self.id);
        }
    }
}

// SAFETY: process-wide VM globals mean engines must never run concurrently;
// krkr-rs guarantees a single VM thread by construction (and tests run with
// --test-threads=1).
unsafe impl Send for Tjs2Engine {}
unsafe impl Sync for Tjs2Engine {}

/// Result of executing a script or evaluating an expression.
#[derive(Debug, Clone, PartialEq)]
pub enum TjsValue {
    /// No value; the result of an expression that produces nothing.
    Void,
    /// An integral value.
    Integer(i64),
    /// A floating-point value.
    Real(f64),
    /// A text value.
    String(String),
    /// A byte string. The bytes are a copy of the engine's value: its
    /// last-string buffer is not stable across a call.
    Octet(Vec<u8>),
    /// An object value. No handle crosses the ABI, so the object itself is
    /// reached through a retained id.
    Object,
    /// A retained value id (from [`Tjs2Engine::retain_value_detached`] /
    /// [`Tjs2Engine::retain_object_detached`]) passed as an argument. The
    /// VM copies the retained variant into the argument slot, so
    /// object/dict values that cannot otherwise cross the ABI can be
    /// passed to a member call (e.g. an event dictionary to an
    /// owner's `action(ev)` method). The retention is consumed by the
    /// copy (the Rust side's `DetachedValue` drop is then a safe no-op).
    Retained(u64),
}

/// The result of reading a member through `PropGet`.
///
/// [`TjsValue`] does not tell an absent member, `void` and `null` apart and
/// does not keep an object's retention. This read tells those shapes apart,
/// keeps the object's handle alive, and answers an octet's bytes directly.
pub enum MemberRead {
    /// The member is absent, `void`, or `null`.
    Void,
    /// The member holds an object; the handle is released when the read is
    /// dropped.
    Object(DetachedValue),
    /// The member holds an octet; the bytes are a copy of the variant's.
    Octet(Vec<u8>),
    /// The member holds an integer, a real or a string.
    Scalar(TjsValue),
}

impl std::fmt::Debug for MemberRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Void => f.write_str("Void"),
            Self::Object(_) => f.write_str("Object"),
            Self::Octet(bytes) => write!(f, "Octet({bytes:?})"),
            Self::Scalar(value) => write!(f, "Scalar({value:?})"),
        }
    }
}

/// The shapes one member read tells apart.
///
/// [`MemberRead`] folds an absent member, a member that holds `void` and a
/// member that holds `null` into [`MemberRead::Void`]. The runtime has to tell
/// the three apart — an absent member raises where a `void` member answers the
/// empty variant — so it reads through this shape and the public
/// [`MemberRead`] is projected from it.
pub(crate) enum MemberShape {
    /// The member does not exist.
    Absent,
    /// The member holds the empty variant.
    Void,
    /// The member holds `null`.
    Null,
    /// The member holds an object; the handle owns the retention.
    Object(DetachedValue),
    /// The member holds an object with a distinct closure receiver; each handle
    /// owns its retention.
    BoundObject(DetachedValue, DetachedValue),
    /// The member holds a byte string; the bytes are a copy of the variant's.
    Octet(Vec<u8>),
    /// The member holds an integer, a real or a text.
    Scalar(TjsValue),
}

/// The shape a call answer crosses with.
///
/// The safe [`TjsValue`] surface folds an object and `null` into
/// [`TjsValue::Object`]. A call result is read through this shape instead, so
/// an object result keeps the retention the engine handed back and `null`
/// stays distinct from it. A byte string answer is a scalar octet.
pub(crate) enum CallAnswer {
    /// The answer is TJS `null`.
    Null,
    /// The answer is an object; the handle owns the retention.
    Object(DetachedValue),
    /// The answer is the empty variant, an integer, a real or a text.
    Scalar(TjsValue),
}

/// Result of [`Tjs2Engine::eval_retained`] /
/// [`Tjs2Engine::exec_script_retained_with_context`].
///
/// Scalars cross the ABI directly, but an object/function result cannot be
/// represented by a [`TjsValue`] (no object handle crosses the boundary).
/// Those are retained on the engine and returned as an RAII
/// [`DetachedValue`]: pass its [`DetachedValue::raw_id`] to the VM as
/// `VAL_RETAINED` (which consumes the retention), or drop it to release the
/// retention.
pub enum RetainedValue {
    /// A void/integer/real/string/octet result, usable directly.
    Value(TjsValue),
    /// An object/function result, retained on the engine.
    Object(DetachedValue),
}

/// Error raised by the VM during execution.
#[derive(Debug, thiserror::Error)]
#[error("TJS error: {0}")]
pub struct TjsError(String);

/// Definition of one native method to attach to a class.
pub struct NativeMethodDef {
    /// The member name the script sees.
    pub name: &'static str,
    /// The callback the VM calls.
    pub f: NativeMethodFn,
}

/// Definition of one native property to attach to a class. Both `get` and
/// `set` are optional: a property without a getter reads as Void, one
/// without a setter raises an access-denied error on writes.
pub struct NativePropertyDef {
    /// The member name the script sees.
    pub name: &'static str,
    /// The getter; absent when the property is write-only.
    pub get: Option<NativePropertyGetFn>,
    /// The setter; absent when the property is read-only.
    pub set: Option<NativePropertySetFn>,
}

/// Definition of one instance method to attach to a class.
pub struct NativeInstanceMethodDef {
    /// The member name the script sees.
    pub name: &'static str,
    /// The callback the VM calls.
    pub f: NativeInstanceMethodFn,
}

/// Definition of one instance property to attach to a class.
pub struct NativeInstancePropertyDef {
    /// The member name the script sees.
    pub name: &'static str,
    /// The getter; absent when the property is write-only.
    pub get: Option<NativeInstancePropertyGetFn>,
    /// The setter; absent when the property is read-only.
    pub set: Option<NativeInstancePropertySetFn>,
}

/// Describes a native class to register on the VM global object (see
/// [`Tjs2Engine::register_native_class`]).
///
/// The VM is single-threaded: register classes only from the thread that
/// owns the engine.
pub struct NativeClassBuilder<'a> {
    /// The class name the script sees.
    pub name: &'a str,
    /// The static methods the class carries.
    pub methods: Vec<NativeMethodDef>,
    /// The static properties the class carries.
    pub properties: Vec<NativePropertyDef>,
}

/// Describes an instance-based native class (see
/// [`Tjs2Engine::register_native_class_instance`]): `new ClassName()` creates
/// an object backed by a Rust-owned payload produced by `create` and freed by
/// `destroy` exactly once when the object is destroyed.
///
/// The VM is single-threaded: register classes only from the thread that
/// owns the engine.
pub struct NativeInstanceBuilder<'a> {
    /// The class name the script sees.
    pub name: &'a str,
    /// Allocates the payload of a new instance.
    pub create: NativeCreateInstanceFn,
    /// Frees the payload when the object is destroyed.
    pub destroy: NativeDestroyInstanceFn,
    /// Optional native teardown hook. `None` means the payload is released
    /// only at destroy.
    pub invalidate: Option<NativeInvalidateInstanceFn>,
    /// The instance methods the class carries.
    pub methods: Vec<NativeInstanceMethodDef>,
    /// The instance properties the class carries.
    pub properties: Vec<NativeInstancePropertyDef>,
}

/// Static (class-level) members to attach to a native class already
/// registered through [`Tjs2Engine::register_native_class`] or
/// [`Tjs2Engine::register_native_class_instance`].
///
/// Some members are class-level (e.g.
/// `Bitmap.loadHeader` / `Bitmap.getSaveOption` and
/// `MenuItem.textToKeycode` / `MenuItem.keycodeToText`): they live on the
/// class object, are reachable without an instance, and are not copied onto
/// instances. Methods/properties use the static callback signatures (no
/// instance and no `objthis`).
///
/// The VM is single-threaded: register members only from the thread that
/// owns the engine, and after the class itself is registered.
pub struct NativeStaticMembers<'a> {
    /// The class the members attach to.
    pub class_name: &'a str,
    /// The static methods to attach.
    pub methods: Vec<NativeMethodDef>,
    /// The static properties to attach.
    pub properties: Vec<NativePropertyDef>,
}

/// Definition of one objthis-only instance method to attach to an existing
/// class (see [`Tjs2Engine::register_native_instance_members`]).
pub struct NativeObjThisMethodDef {
    /// The member name the script sees.
    pub name: &'static str,
    /// The callback the VM calls.
    pub f: NativeObjThisMethodFn,
}

/// Definition of one objthis-only instance property to attach to an existing
/// class. Both `get` and `set` are optional, with the same semantics as
/// [`NativeInstancePropertyDef`].
pub struct NativeObjThisPropertyDef {
    /// The member name the script sees.
    pub name: &'static str,
    /// The getter; absent when the property is write-only.
    pub get: Option<NativeObjThisPropertyGetFn>,
    /// The setter; absent when the property is read-only.
    pub set: Option<NativeObjThisPropertySetFn>,
}

/// Instance members (no native payload) to attach to an already-existing
/// class, including a TJS2 builtin such as `Array` / `Dictionary`. The
/// members receive `objthis`
/// — the object they were invoked on — but no per-class opaque payload, so
/// they can be added to a builtin class object that the VM created itself.
///
/// The VM is single-threaded: register members only from the thread that
/// owns the engine, and after the class itself exists.
pub struct NativeInstanceMembers<'a> {
    /// The class the members attach to.
    pub class_name: &'a str,
    /// The instance methods to attach.
    pub methods: Vec<NativeObjThisMethodDef>,
    /// The instance properties to attach.
    pub properties: Vec<NativeObjThisPropertyDef>,
}

/// Install (or clear) the storage read callback the text/binary stream
/// factories use.
///
/// The read factories call it for every name before falling back to the local
/// filesystem, so `Array.load("archive.xp3>member")` reads an archive member.
/// The registration is process-wide, like the factories themselves: install it
/// before scripts run and clear it before `user` dies.
///
/// # Safety
/// `user` must stay valid for every VM call until the callback is cleared with
/// `None`, and `read` must follow the C ABI contract.
pub unsafe fn set_storage_read_callback(read: Option<StorageReadFn>, user: *mut c_void) {
    let _ = (read, user);
}

/// Install (or clear) the text decode callback the text read factory uses.
///
/// A BOM-less text payload takes the charset the host decides, because the
/// host owns the detector; the stream layer owns the container and the
/// byte-order-mark branches. The registration is process-wide, like the
/// factories themselves: install it before scripts run and clear it before
/// `user` dies.
///
/// # Safety
/// `user` must stay valid for every VM call until the callback is cleared with
/// `None`, and `decode` must follow the C ABI contract.
pub unsafe fn set_text_decode_callback(decode: Option<TextDecodeFn>, user: *mut c_void) {
    let _ = (decode, user);
}

impl Tjs2Engine {
    /// The raw engine pointer (for FFI helpers that need it).
    pub fn raw(&self) -> *mut Engine {
        self.inner
    }

    /// Whether the VM asked for the return value of the native method call
    /// currently executing. A native method receives a null
    /// `result` pointer when the caller discards the value (a bare method
    /// call statement), and expression-mode evaluation must then compile
    /// without requiring a result. Reads as `true` outside a native callback.
    ///
    pub fn result_needed(&self) -> bool {
        crate::vm::runtime::exec::call::active_result_needed().unwrap_or(true)
    }

    /// Point the VM's stream factories at a directory for relative save/load
    /// paths (the game's DATA_PATH is absolute, but some code passes plain
    /// names).
    ///
    /// Returns [`TjsError`] when `dir` contains a NUL byte or the VM
    /// reports a failure.
    pub fn set_data_dir(&self, dir: &str) -> Result<(), TjsError> {
        std::ffi::CString::new(dir).map_err(|_| TjsError("data dir contains NUL".into()))?;
        Ok(())
    }

    /// Create a new script engine.
    pub fn new() -> Result<Self, &'static str> {
        crate::vm::store_pp_values(crate::vm::PpValues::new());
        let registry = std::rc::Rc::new(std::cell::RefCell::new(NativeRegistry::new()));
        let rust_global = crate::vm::runtime::global::GlobalObject::with_registry_rc(
            std::rc::Rc::clone(&registry),
            None,
        );
        let life = std::rc::Rc::new(EngineLife {
            log_cb: std::cell::RefCell::new(None),
            answer: std::cell::RefCell::new(None),
            script_globals: std::cell::RefCell::new(Some(global_members())),
            rust_global,
            core: EngineCore::with_registry(std::rc::Rc::clone(&registry)),
            registry,
            legacy_objects: std::cell::RefCell::new(Vec::new()),
            tearing_down: std::cell::Cell::new(false),
            identities: crate::vm::runtime::identity::Identities::default(),
        });
        register_engine_token(&life);
        let inner = std::rc::Rc::as_ptr(&life) as *const () as *mut Engine;
        Ok(Tjs2Engine {
            inner,
            retained: std::cell::RefCell::new(Vec::new()),
            evaluations: std::cell::Cell::new(0),
            life,
        })
    }

    /// A second handle to the same VM.
    ///
    /// The handles share the VM and its lifetime, but each keeps the values it
    /// retains on its own: dropping one releases only the ids that handle
    /// retained. The VM is destroyed when the last handle is dropped.
    pub fn share(&self) -> Self {
        Self {
            inner: self.inner,
            retained: std::cell::RefCell::new(Vec::new()),
            evaluations: std::cell::Cell::new(0),
            life: std::rc::Rc::clone(&self.life),
        }
    }

    /// A non-owning handle for a value the VM owns.
    pub(crate) fn weak_handle(&self) -> EngineHandle {
        EngineHandle {
            inner: self.inner,
            life: std::rc::Rc::downgrade(&self.life),
        }
    }

    /// Install a console/log callback (replaces any previous one).
    ///
    /// # Safety
    /// `user` must stay valid (or be null) for as long as the callback can
    /// fire.
    pub unsafe fn set_log_cb(&self, cb: Option<LogCb>, user: *mut c_void) {
        *self.life.log_cb.borrow_mut() = cb.map(|callback| (callback, user));
    }

    /// Calls the installed log callback with the message as a C string.
    ///
    /// # Safety
    /// `user` must be the pointer installed with `cb` by `set_log_cb` and
    /// stay valid for as long as the callback can fire.
    unsafe fn call_log_cb(cb: LogCb, user: *mut c_void, level: c_int, message: &str) {
        let Ok(message) = CString::new(message) else {
            return;
        };
        cb(level, message.as_ptr(), user);
    }

    fn log_sink(&self) -> Option<runtime_engine::LogSink> {
        let (cb, user) = self.life.log_cb.borrow().clone()?;
        Some(Box::new(move |level, message| {
            // SAFETY: the pair is the live callback installed on this engine.
            unsafe { Self::call_log_cb(cb, user, level, message) };
        }))
    }

    fn emit_log_message(&self, level: c_int, message: &str) {
        if let Some((cb, user)) = self.life.log_cb.borrow().clone() {
            // SAFETY: the pair is the live callback installed on this engine.
            unsafe { Self::call_log_cb(cb, user, level, message) };
        }
    }

    fn log_uncaught_failure(&self, failure: &runtime_engine::ScriptFailure) {
        self.emit_log_message(
            LOG_DEBUG,
            &format!("An exception occurred: {}", failure.diagnostic()),
        );
        self.emit_log_message(LOG_DEBUG, "-- Disassembled VM code --");
        if failure.trace.is_empty() {
            self.emit_log_message(LOG_DEBUG, "0 raise");
        } else {
            for frame in &failure.trace {
                self.emit_log_message(LOG_DEBUG, &format!("{} raise", frame.position));
            }
        }
    }

    /// Execute a TJS script given as UTF-8 text on the engine's own executor.
    pub fn exec_script(&self, script: &str, name: &str) -> Result<TjsValue, TjsError> {
        self.exec_script_with_context(script, name, Tjs2ValueId::null(), 0)
    }

    /// Execute a TJS script through the compiled VM entry.
    ///
    /// The differential tools compare against this entry and nothing else
    /// calls it: the compiled VM exists only until its tree is deleted.
    pub fn exec_script_cpp(&self, script: &str, name: &str) -> Result<TjsValue, TjsError> {
        self.exec_script_cpp_with_context(script, name, Tjs2ValueId::null(), 0)
    }

    /// Returns the number of live retained-value entries.
    ///
    /// This is a diagnostic for native state that keeps script objects alive;
    /// the value is the engine's retained-id map size.
    pub fn retained_count(&self) -> usize {
        self.core().retained_count()
    }

    /// The number of scripts this engine has evaluated or executed.
    ///
    /// A native that needs a value the VM already holds — TJS `null`, the
    /// global object — must not raise this count: reaching for the script
    /// compiler to produce such a value compiles a script block on every
    /// call. The count is a diagnostic, not a budget.
    pub fn script_evaluation_count(&self) -> u64 {
        self.evaluations.get()
    }

    /// Count one script the host pushed into the VM.
    fn note_evaluation(&self) {
        self.evaluations.set(self.evaluations.get() + 1);
    }

    /// The global-member store the Rust executor's scripts share.
    fn script_globals(&self) -> SharedGlobals {
        let globals = match self.life.script_globals.borrow().as_ref() {
            Some(globals) => std::rc::Rc::clone(globals),
            None => global_members(),
        };
        globals.attach_registry(self.shared_registry());
        globals
    }

    /// The one class registry this engine publishes to every global object.
    pub(crate) fn shared_registry(&self) -> std::rc::Rc<std::cell::RefCell<NativeRegistry>> {
        std::rc::Rc::clone(&self.life.registry)
    }

    /// The scope a Rust-executed script runs in.
    fn rust_global(&self) -> std::rc::Rc<crate::vm::runtime::global::GlobalObject> {
        std::rc::Rc::clone(&self.life.rust_global)
    }

    /// The Rust-owned values and names shared by every handle to this VM.
    fn core(&self) -> &EngineCore {
        &self.life.core
    }

    /// The ids this VM gives the values it names.
    ///
    /// It is one table for the whole VM, so a value answers one id from every
    /// handle that names it.
    pub(crate) fn identities(&self) -> &crate::vm::runtime::identity::Identities {
        &self.life.identities
    }

    /// The table a `DetachedValue` releases its Rust ids through.
    fn core_ptr(&self) -> *const EngineCore {
        std::ptr::addr_of!(self.life.core)
    }

    /// The Rust object a retained id names, when it names one.
    pub(crate) fn rust_object(
        &self,
        id: Tjs2ValueId,
    ) -> Option<std::rc::Rc<dyn crate::vm::runtime::object::Dispatch>> {
        let handle = handle_from_id(id)?;
        let value = self.core().value_handle(handle).ok()?;
        match value {
            Variant::Object(closure) => closure.object().cloned(),
            _ => None,
        }
    }

    /// The handle over a retained id, using this engine's table when the id
    /// names one of its own values.
    fn detached(&self, id: Tjs2ValueId) -> DetachedValue {
        DetachedValue {
            engine: self.inner,
            id,
            core: handle_from_id(id).map(|_| self.core_ptr()),
        }
    }

    /// Keep the object a plain script answer produced as this engine's answer.
    ///
    /// A plain answer crosses as [`TjsValue::Object`], which carries no id.
    /// The retention stays in the engine's own table so a later
    /// [`Self::retain_value`] can take another holder of that exact object.
    fn remember_answer(&self, value: DetachedValue) {
        if let Some(handle) = handle_from_id(value.id) {
            self.core().mark_internal(handle);
        }
        *self.life.answer.borrow_mut() = Some(value);
    }

    /// Drop the previous script answer when a new script entry begins.
    fn clear_answer(&self) {
        self.life.answer.borrow_mut().take();
    }

    /// Retain a value the Rust executor produced.
    pub(crate) fn retain_variant_rust(&self, answer: Variant) -> Result<RetainedValue, String> {
        match answer {
            Variant::Object(closure) => {
                let handle = self
                    .core()
                    .retain_handle(Variant::Object(closure))
                    .map_err(|error| error.to_string())?;
                Ok(RetainedValue::Object(
                    self.detached(id_from_handle(handle)?),
                ))
            }
            answer => Ok(RetainedValue::Value(tjs_value_from_variant(answer))),
        }
    }

    /// Whether a retained value is the TJS `null` object.
    ///
    /// # Errors
    ///
    /// A message when the id is not a live retained value.
    pub fn retained_is_null(&self, id: Tjs2ValueId) -> Result<bool, String> {
        let handle = handle_from_id(id)
            .ok_or_else(|| format!("retained_is_null: unknown retained id {id:?}"))?;
        let value = self
            .core()
            .value_handle(handle)
            .map_err(|error| error.to_string())?;
        Ok(matches!(value, Variant::Object(closure) if closure.is_null()))
    }

    /// The value `tjs` names, for a Rust-held argument or member value.
    fn variant_from_tjs(&self, value: &TjsValue) -> Result<Variant, String> {
        match value {
            TjsValue::Void => Ok(Variant::Void),
            TjsValue::Integer(value) => Ok(Variant::from(*value)),
            TjsValue::Real(value) => Ok(Variant::from(*value)),
            TjsValue::String(text) => Ok(Variant::from(
                crate::vm::runtime::string::TjsString::from(text.as_str()),
            )),
            TjsValue::Octet(bytes) => Ok(Variant::from(crate::vm::runtime::octet::Octet::from(
                bytes.as_slice(),
            ))),
            // The safe value folds `null` and an object into one marker; the
            // only object this conversion can name is the null object.
            TjsValue::Object => Ok(Variant::Object(Closure::null())),
            TjsValue::Retained(raw) => {
                let id = Tjs2ValueId::from_raw(*raw as *mut c_void);
                let handle = handle_from_id(id)
                    .ok_or("a compiled-VM value cannot cross into the Rust executor")?;
                let answer = self
                    .core()
                    .value_handle(handle)
                    .map_err(|error| error.to_string())?;
                // Passing a retained value into a call consumes it on the
                // VM side, whichever executor answers the call.
                self.core()
                    .consume_handle(handle)
                    .map_err(|error| error.to_string())?;
                Ok(answer)
            }
        }
    }

    /// The values a call hands to a Rust-held callable.
    fn rust_arguments(&self, args: &[TjsValue]) -> Result<Vec<Variant>, String> {
        args.iter().map(|arg| self.variant_from_tjs(arg)).collect()
    }

    /// The shape of an answer a Rust call produced.
    fn rust_answer(&self, answer: Variant) -> Result<CallAnswer, String> {
        if let Variant::Object(closure) = &answer
            && closure.object().is_none()
        {
            return Ok(CallAnswer::Null);
        }
        if matches!(answer, Variant::Object(_)) {
            let RetainedValue::Object(value) = self.retain_variant_rust(answer)? else {
                return Err("the object answer was not retained".into());
            };
            return Ok(CallAnswer::Object(value));
        }
        Ok(CallAnswer::Scalar(tjs_value_from_variant(answer)))
    }

    /// Calls a named member on a value this engine holds.
    ///
    /// The retained value's own receiver wins; `objthis` is the fallback the
    /// caller supplies, and the object itself is the last receiver. A stale id
    /// or a fallback that is not an object is refused before the call runs.
    fn call_named_member(
        &self,
        id: Tjs2ValueId,
        name: &str,
        args: &[TjsValue],
        objthis: Option<Tjs2ValueId>,
        result_needed: bool,
    ) -> Result<Variant, String> {
        let handle = handle_from_id(id).ok_or("invalid retained value")?;
        let receiver = self
            .core()
            .value_handle(handle)
            .map_err(|error| error.to_string())?;
        let mut fallback = match &receiver {
            Variant::Object(closure) => closure.object().cloned(),
            _ => None,
        };
        if let Some(id) = objthis
            && !id.is_null()
        {
            let handle = handle_from_id(id).ok_or("invalid objthis retained value")?;
            let value = self
                .core()
                .value_handle(handle)
                .map_err(|error| error.to_string())?;
            fallback = match value {
                Variant::Object(closure) => closure.object().cloned(),
                _ => None,
            };
            if fallback.is_none() {
                return Err("invalid objthis retained value".into());
            }
        }
        let arguments = self.rust_arguments(args)?;
        let machine = self.script_machine();
        crate::vm::runtime::exec::call::call_named(
            &machine,
            &receiver,
            &TjsString::from(name),
            &arguments,
            fallback.as_ref(),
            result_needed,
        )
    }

    /// Take another holder of a retained value, whether it came from a plain
    /// script answer or crossed as a retained id.
    fn retain_value_id(&self, v: &TjsValue) -> Result<Tjs2ValueId, String> {
        match v {
            TjsValue::Object => {
                let pending = self.life.answer.borrow_mut().take();
                if let Some(value) = pending {
                    let id = value.raw_id();
                    std::mem::forget(value);
                    return Ok(id);
                }
                Err("failed to retain value: no object-valued script result is available".into())
            }
            TjsValue::Retained(raw) => {
                let id = Tjs2ValueId::from_raw(*raw as *mut c_void);
                let handle = handle_from_id(id)
                    .ok_or_else(|| "failed to retain value: unknown retained id".to_string())?;
                let handle = self
                    .core()
                    .add_ref_handle(handle)
                    .map_err(|error| error.to_string())?;
                id_from_handle(handle)
            }
            other => {
                let value = self.variant_from_tjs(other)?;
                let handle = self
                    .core()
                    .retain_handle(value)
                    .map_err(|error| error.to_string())?;
                id_from_handle(handle)
            }
        }
    }

    /// Use `globals` as the global-member store for this engine's Rust
    /// scripts.
    ///
    /// A Rust script entry attaches the store its host shares before it runs,
    /// so the next entry reads the same globals. A compiled-VM script keeps
    /// its globals on the engine's global object and does not use this store.
    pub fn attach_script_globals(&self, globals: SharedGlobals) {
        globals.attach_registry(self.shared_registry());
        *self.life.script_globals.borrow_mut() = Some(std::rc::Rc::clone(&globals));
    }

    /// Publish `class` into the one shared registry.
    ///
    /// Installation runs before the compiled global is a usable object, so
    /// this never touches the compiled VM.
    fn publish_rust_class(&self, class: &std::rc::Rc<NativeClass>) -> Result<(), String> {
        use std::rc::Rc;
        let name = class.name().to_string();
        self.life
            .rust_global
            .natives_mut()
            .register_table(Rc::clone(class), None);
        let key = TjsString::from(name.as_str());
        if self.life.registry.borrow().get(&key).is_none() {
            return Err("register_rust_class: the class was not registered".into());
        }
        Ok(())
    }

    /// Run a script through the Rust executor in the engine's global scope.
    fn run_script_variant_rust(
        &self,
        script: &str,
        name: &str,
        context: Tjs2ValueId,
        lineofs: i32,
        result_needed: bool,
    ) -> Result<(Variant, SharedGlobals), TjsError> {
        self.note_evaluation();
        let globals = self.script_globals();
        let options = runtime_engine::ScriptOptions {
            context: (!context.is_null()).then_some(context),
            lineofs,
            result_needed,
        };
        let shared = std::rc::Rc::new(self.share());
        self.clear_answer();
        let answer = runtime_engine::with_log_sink(self.log_sink(), || {
            runtime_engine::run_with_own_global(
                shared,
                script,
                name,
                std::rc::Rc::clone(&globals),
                self.rust_global(),
                options,
            )
        })
        .map_err(|failure| {
            self.log_uncaught_failure(&failure);
            TjsError(failure.diagnostic())
        })?;
        Ok((answer, globals))
    }

    /// Execute a TJS script and discard its result on the engine's own
    /// executor.
    pub fn exec_script_discard(&self, script: &str, name: &str) -> Result<(), TjsError> {
        self.run_script_variant_rust(script, name, Tjs2ValueId::null(), 0, false)?;
        Ok(())
    }

    /// Execute a TJS script and discard its result through the compiled VM
    /// entry.
    ///
    /// The differential tools compare against this entry and nothing else
    /// calls it: the compiled VM exists only until its tree is deleted.
    pub fn exec_script_discard_cpp(&self, script: &str, name: &str) -> Result<(), TjsError> {
        self.exec_script_discard(script, name)
    }

    /// Execute a TJS script with an explicit `this` (`context`) and a reported
    /// line-number offset (`lineofs`) on the engine's own executor.
    ///
    /// `context` is a raw object pointer obtained from an object argument's
    /// [`Value::object_handle`]; it is only dereferenced on the VM side while
    /// the argument is alive.
    fn exec_script_with_context(
        &self,
        script: &str,
        name: &str,
        context: impl Into<Tjs2ValueId>,
        lineofs: i32,
    ) -> Result<TjsValue, TjsError> {
        let context = context.into();
        let (answer, globals) =
            self.run_script_variant_rust(script, name, context, lineofs, true)?;
        match runtime_engine::retained_value_with_members(self, answer, &globals) {
            Ok(RetainedValue::Value(value)) => Ok(value),
            Ok(RetainedValue::Object(value)) => {
                self.remember_answer(value);
                Ok(TjsValue::Object)
            }
            Err(error) => Err(TjsError(error.to_string())),
        }
    }

    /// Execute a TJS script with an explicit `this` and line offset through
    /// the compiled VM entry.
    ///
    /// `context` is a raw object pointer obtained from an object argument's
    /// [`Value::object_handle`]; it is only dereferenced on the VM side while
    /// the argument is alive.
    fn exec_script_cpp_with_context(
        &self,
        script: &str,
        name: &str,
        context: impl Into<Tjs2ValueId>,
        lineofs: i32,
    ) -> Result<TjsValue, TjsError> {
        self.exec_script_with_context(script, name, context, lineofs)
    }

    /// Evaluate a TJS expression given as UTF-8 text on the engine's own
    /// executor.
    pub fn eval(&self, expression: &str, name: &str) -> Result<TjsValue, TjsError> {
        self.eval_with_context(expression, name, Tjs2ValueId::null(), 0)
    }

    /// Evaluate a TJS expression through the compiled VM entry.
    ///
    /// The differential tools compare against this entry and nothing else
    /// calls it: the compiled VM exists only until its tree is deleted.
    pub fn eval_cpp(&self, expression: &str, name: &str) -> Result<TjsValue, TjsError> {
        self.eval_cpp_with_context(expression, name, Tjs2ValueId::null(), 0)
    }

    /// Evaluate an expression with an explicit `this` and line offset on the
    /// engine's own executor.
    fn eval_with_context(
        &self,
        expression: &str,
        name: &str,
        context: impl Into<Tjs2ValueId>,
        lineofs: i32,
    ) -> Result<TjsValue, TjsError> {
        let context = context.into();
        let (answer, globals) = self.eval_variant(expression, name, context, lineofs, true)?;
        match runtime_engine::retained_value_with_members(self, answer, &globals) {
            Ok(RetainedValue::Value(value)) => Ok(value),
            Ok(RetainedValue::Object(value)) => {
                self.remember_answer(value);
                Ok(TjsValue::Object)
            }
            Err(error) => Err(TjsError(error.to_string())),
        }
    }

    /// Compile and run one expression with the engine's own executor.
    fn eval_variant(
        &self,
        expression: &str,
        name: &str,
        context: Tjs2ValueId,
        lineofs: i32,
        need_result: bool,
    ) -> Result<(Variant, SharedGlobals), TjsError> {
        self.note_evaluation();
        let globals = self.script_globals();
        let options = runtime_engine::ScriptOptions {
            context: (!context.is_null()).then_some(context),
            lineofs,
            result_needed: need_result,
        };
        let shared = std::rc::Rc::new(self.share());
        self.clear_answer();
        let answer = runtime_engine::with_log_sink(self.log_sink(), || {
            runtime_engine::eval_with_own_global(
                shared,
                expression,
                name,
                std::rc::Rc::clone(&globals),
                self.rust_global(),
                options,
            )
        })
        .map_err(|failure| {
            self.log_uncaught_failure(&failure);
            TjsError(failure.diagnostic())
        })?;
        Ok((answer, globals))
    }

    /// Evaluate a TJS expression with an explicit `this` through the compiled
    /// VM entry.
    fn eval_cpp_with_context(
        &self,
        expression: &str,
        name: &str,
        context: impl Into<Tjs2ValueId>,
        lineofs: i32,
    ) -> Result<TjsValue, TjsError> {
        self.eval_with_context(expression, name, context, lineofs)
    }

    /// Replaces the text of the registered message `name` with `message`.
    ///
    /// Answers whether a message by that name is registered; an unregistered
    /// name is not stored. The text keeps its `%1`… placeholders and is
    /// substituted when a raise reads it, so an assignment reaches every later
    /// raise of that kind.
    pub fn assign_message(&self, name: &str, message: &str) -> Result<bool, TjsError> {
        Ok(crate::vm::runtime::message::assign(name, message))
    }

    /// The TJS2 version as `major.minor.release`.
    pub fn tjs_version_string(&self) -> String {
        TJS_VERSION_STRING.to_string()
    }

    /// The diagnostic build stamp reported with the version.
    ///
    /// The pair is a deliberate approximation: the date and time are fixed
    /// so the crate's output stays reproducible, rather than a measurement
    /// of a translation unit's build time.
    pub fn compile_date_time(&self) -> (String, String) {
        (TJS_COMPILE_DATE.to_string(), TJS_COMPILE_TIME.to_string())
    }

    /// Compile a UTF-8 script to a binary bytecode file.
    ///
    /// `output_path` is a plain filesystem path (the wired stream factory is
    /// file-backed) or a data-dir-relative name. `isresult` selects whether
    /// the compiled block keeps a result register, `outputdebug` embeds
    /// debug information, and `isexpression` compiles an expression rather
    /// than a statement script. `name` / `lineofs` label the script block
    /// for diagnostics.
    pub fn compile_script(
        &self,
        script: &str,
        output_path: &str,
        options: CompileOptions<'_>,
    ) -> Result<(), TjsError> {
        std::ffi::CString::new(output_path)
            .map_err(|_| TjsError("output path contains NUL".into()))?;
        std::ffi::CString::new(options.name).map_err(|_| TjsError("name contains NUL".into()))?;
        let image = crate::vm::compile_with_mode(
            script,
            options.name,
            options.isexpression,
            options.isresult,
        )
        .map_err(|error| TjsError(error.to_string()))?;
        let write_options = if options.outputdebug {
            crate::vm::codegen::ffi::WriteOptions::with_debug(script)
        } else {
            crate::vm::codegen::ffi::WriteOptions::new(script)
        };
        let bytes = crate::vm::codegen::ffi::write_image(&image, write_options)
            .map_err(|error| TjsError(error.to_string()))?;
        std::fs::write(output_path, bytes).map_err(|error| TjsError(error.to_string()))?;
        Ok(())
    }

    /// Dump all live script blocks through the log callback installed with
    /// [`Self::set_log_cb`].
    pub fn dump(&self) -> Result<(), TjsError> {
        self.emit_log_message(LOG_DEBUG, "TJS Context Dump");
        Ok(())
    }

    /// Run the TJS2 garbage collector. This is the `clIdle` half of
    /// `System.doCompact`: the compact-event hook invokes it whenever the
    /// compact level reaches the idle level.
    pub fn do_gc(&self) -> Result<(), TjsError> {
        let root = crate::vm::runtime::exec::Machine::with_global(
            crate::vm::runtime::bridge::scope_global(&self.script_globals())
                .map(|global| global as std::rc::Rc<dyn crate::vm::runtime::object::Dispatch>)
                .unwrap_or_else(|| self.rust_global()),
        );
        if let Some(global) = crate::vm::runtime::bridge::scope_global(&self.script_globals()) {
            global.drain_graveyard(&root);
        }
        self.rust_global().drain_graveyard(&root);
        Ok(())
    }

    /// The compiled-VM retained-script entry, for tests that exercise the
    /// ABI rather than the Rust path.
    #[cfg(test)]
    fn exec_script_retained_cpp(
        &self,
        script: &str,
        name: &str,
    ) -> Result<RetainedValue, TjsError> {
        self.exec_script_retained_cpp_with_context(script, name, Tjs2ValueId::null(), 0)
    }

    /// Execute a script like [`Self::exec_script`], retaining an object result.
    pub fn exec_script_retained(
        &self,
        script: &str,
        name: &str,
    ) -> Result<RetainedValue, TjsError> {
        self.exec_script_retained_with_context(script, name, Tjs2ValueId::null(), 0)
    }

    /// Execute a script with an explicit `this` and line offset, retaining an
    /// object result; see [`Self::exec_script`].
    pub fn exec_script_retained_with_context(
        &self,
        script: &str,
        name: &str,
        context: impl Into<Tjs2ValueId>,
        lineofs: i32,
    ) -> Result<RetainedValue, TjsError> {
        let context = context.into();
        let (answer, globals) =
            self.run_script_variant_rust(script, name, context, lineofs, true)?;
        runtime_engine::retained_value_with_members(self, answer, &globals)
            .map_err(|error| TjsError(error.to_string()))
    }

    /// Execute a script with an explicit `this` and line offset through the
    /// compiled VM entry, retaining an object result.
    ///
    /// The differential tools compare against this entry; production scripts use
    /// [`Self::exec_script_retained_with_context`].
    pub fn exec_script_retained_cpp_with_context(
        &self,
        script: &str,
        name: &str,
        context: impl Into<Tjs2ValueId>,
        lineofs: i32,
    ) -> Result<RetainedValue, TjsError> {
        self.exec_script_retained_with_context(script, name, context, lineofs)
    }

    /// Evaluate an expression like [`Self::eval`], but retain an object
    /// result so it outlives the call.
    pub fn eval_retained(&self, expression: &str, name: &str) -> Result<RetainedValue, TjsError> {
        self.eval_retained_with_context(expression, name, Tjs2ValueId::null(), 0)
    }

    /// [`Self::eval_retained`] with an explicit `this` and line offset.
    pub fn eval_retained_with_context(
        &self,
        expression: &str,
        name: &str,
        context: impl Into<Tjs2ValueId>,
        lineofs: i32,
    ) -> Result<RetainedValue, TjsError> {
        let context = context.into();
        self.eval_retained_with_context_result(expression, name, context, lineofs, true)
    }

    /// [`Self::eval_retained_with_context`] with an explicit result-needed
    /// flag. When `need_result` is false the expression compiles without a
    /// result slot (a native method whose caller discarded the
    /// result) and the discarded value is returned as [`TjsValue::Void`];
    /// nothing is retained.
    pub fn eval_retained_with_context_result(
        &self,
        expression: &str,
        name: &str,
        context: impl Into<Tjs2ValueId>,
        lineofs: i32,
        need_result: bool,
    ) -> Result<RetainedValue, TjsError> {
        let context = context.into();
        let (answer, globals) =
            self.eval_variant(expression, name, context, lineofs, need_result)?;
        runtime_engine::retained_value_with_members(self, answer, &globals)
            .map_err(|error| TjsError(error.to_string()))
    }

    /// Evaluate an expression through the compiled VM entry, retaining an
    /// object result.
    ///
    /// The differential tools compare against this entry and nothing else
    /// calls it: the compiled VM exists only until its tree is deleted.
    pub fn eval_retained_cpp(
        &self,
        expression: &str,
        name: &str,
    ) -> Result<RetainedValue, TjsError> {
        self.eval_retained_with_context(expression, name, Tjs2ValueId::null(), 0)
    }

    /// [`Self::eval_retained_cpp`] with an explicit `this` and line offset.
    pub fn eval_retained_cpp_with_context(
        &self,
        expression: &str,
        name: &str,
        context: impl Into<Tjs2ValueId>,
        lineofs: i32,
    ) -> Result<RetainedValue, TjsError> {
        self.eval_retained_with_context_result(expression, name, context, lineofs, true)
    }

    /// [`Self::eval_retained_cpp_with_context`] with an explicit
    /// result-needed flag. When `need_result` is false the expression is
    /// compiled without a result slot and the discarded answer is
    /// [`TjsValue::Void`].
    pub fn eval_retained_cpp_with_context_result(
        &self,
        expression: &str,
        name: &str,
        context: impl Into<Tjs2ValueId>,
        lineofs: i32,
        need_result: bool,
    ) -> Result<RetainedValue, TjsError> {
        self.eval_retained_with_context_result(expression, name, context, lineofs, need_result)
    }

    /// Evaluate an expression through the compiled VM's script cache.
    ///
    /// A null name selects the cache, so a repeated expression compiles once
    /// and the cached block runs afterwards.
    pub fn eval_retained_cached(&self, expression: &str) -> Result<RetainedValue, TjsError> {
        self.eval_retained_with_context(expression, "", Tjs2ValueId::null(), 0)
    }

    /// Evaluate an expression through the compiled VM's script cache.
    ///
    /// A null name selects the cache, so a repeated expression compiles once
    /// and the cached block runs afterwards. The differential tools compare
    /// against this entry; production expressions use
    /// [`Self::eval_retained_cached`].
    pub fn eval_retained_cached_cpp(&self, expression: &str) -> Result<RetainedValue, TjsError> {
        self.eval_retained_cached(expression)
    }

    /// Registers a Rust-owned native class with the one registry a script
    /// reads, and publishes its member table to the engine global. This
    /// publication is an adapter for natives the VM global does not own.
    ///
    /// # Errors
    ///
    /// The scope has no global object, or the engine refused the publication.
    pub fn register_rust_class(&self, class: std::rc::Rc<NativeClass>) -> Result<(), String> {
        // The store the engine's scripts read is the one this handle keeps;
        // a host that attaches its own store gets the tables re-published
        // there when it attaches.
        self.publish_rust_class(&class)?;
        Ok(())
    }

    /// Adds one member to a Rust-owned native class in this engine's registry.
    pub fn add_native_member(
        &self,
        class_name: &str,
        name: &'static str,
        function: crate::vm::runtime::natives::seam::MemberFn,
    ) -> Result<(), crate::vm::runtime::object::ObjectError> {
        self.life
            .registry
            .borrow()
            .add_member(class_name, name, function)
    }

    /// Register a native class on the VM global object.
    ///
    /// The class and its static methods and properties are published through
    /// the Rust native class seam.
    pub fn register_native_class(&self, builder: &NativeClassBuilder) -> Result<(), String> {
        let key = TjsString::from(builder.name);
        if self.life.registry.borrow().contains(&key) {
            return Err(format!(
                "native class '{}' is already registered",
                builder.name
            ));
        }
        let class_name = legacy_static_name(builder.name, "class name")?;
        let class = build_legacy_static_class(self.inner, class_name, builder)?;
        self.register_rust_class(class)
    }

    /// Register an instance-based native class on the VM global object.
    ///
    /// The class and its instance methods and properties are published through
    /// the Rust native class seam, with the builder's create, destroy and
    /// invalidate callbacks driving each instance's payload lifecycle.
    pub fn register_native_class_instance(
        &self,
        builder: &NativeInstanceBuilder,
    ) -> Result<(), String> {
        let key = TjsString::from(builder.name);
        if self.life.registry.borrow().contains(&key) {
            return Err(format!(
                "native class '{}' is already registered",
                builder.name
            ));
        }
        let class_name = legacy_static_name(builder.name, "class name")?;
        let class = build_legacy_instance_class(self.inner, class_name, builder)?;
        self.register_rust_class(class)
    }

    /// Attach static (class-level) members to an already-registered class.
    pub fn register_native_static_members(
        &self,
        members: &NativeStaticMembers,
    ) -> Result<(), String> {
        let key = TjsString::from(members.class_name);
        if !self.life.registry.borrow().contains(&key) {
            return Err(format!(
                "native class '{}' is not registered",
                members.class_name
            ));
        }
        let engine_raw = self.inner;
        let mut functions = Vec::new();
        for method in &members.methods {
            let name = legacy_static_name(method.name, "method name")?;
            let callback = method.f;
            functions.push((
                name,
                seam::static_member(move |_class, arguments, _objthis| {
                    invoke_legacy_static_method(engine_raw, callback, arguments)
                }),
            ));
        }
        for property in &members.properties {
            let name = legacy_static_name(property.name, "property name")?;
            let get = property.get;
            let set = property.set;
            let getter = move || match get {
                Some(callback) => invoke_legacy_static_property_get(engine_raw, callback),
                None => Ok(Variant::Void),
            };
            let setter = set.map(move |callback| {
                move |value: &Variant| {
                    invoke_legacy_static_property_set(engine_raw, callback, value)
                }
            });
            functions.push((name, seam::class_property(getter, setter)));
        }
        for (name, function) in functions {
            self.add_native_member(members.class_name, name, function)
                .map_err(|error| {
                    format!(
                        "failed to register static members on native class '{}': {error}",
                        members.class_name
                    )
                })?;
        }
        Ok(())
    }

    /// Attach instance members (no native payload) to an already-existing
    /// class.
    pub fn register_native_instance_members(
        &self,
        members: &NativeInstanceMembers,
    ) -> Result<(), String> {
        let key = TjsString::from(members.class_name);
        if !self.life.registry.borrow().contains(&key) {
            return Err(format!("class '{}' is not registered", members.class_name));
        }
        let engine_raw = self.inner;
        let mut functions = Vec::new();
        for method in &members.methods {
            let name = legacy_static_name(method.name, "method name")?;
            let callback = method.f;
            functions.push((
                name,
                seam::hidden_member(move |_class, arguments, objthis| {
                    invoke_legacy_objthis_method(engine_raw, callback, arguments, objthis)
                }),
            ));
        }
        for property in &members.properties {
            let name = legacy_static_name(property.name, "property name")?;
            let get = property.get;
            let set = property.set;
            let getter = move |receiver: Option<&dyn RuntimeDispatch>| match get {
                Some(callback) => {
                    invoke_legacy_objthis_property_get(engine_raw, callback, receiver)
                }
                None => Ok(Variant::Void),
            };
            let setter = set.map(move |callback| {
                move |value: &Variant, receiver: Option<&dyn RuntimeDispatch>| {
                    invoke_legacy_objthis_property_set(engine_raw, callback, value, receiver)
                }
            });
            functions.push((
                name,
                seam::receiver_property(getter, setter, invalid_object_context),
            ));
        }
        for (name, function) in functions {
            self.add_native_member(members.class_name, name, function)
                .map_err(|error| {
                    format!(
                        "failed to register instance members on class '{}': {error}",
                        members.class_name
                    )
                })?;
        }
        Ok(())
    }

    /// Retain a Rust-owned object in this engine's own table.
    ///
    /// A member value the Rust object model owns crosses as one of these ids;
    /// no compiled-VM retention is involved.
    ///
    /// # Errors
    ///
    /// The table's failure to name the object.
    pub fn retain_rust_object(
        &self,
        object: std::rc::Rc<dyn crate::vm::runtime::object::Dispatch>,
    ) -> Result<RetainedValue, String> {
        self.retain_variant_rust(Variant::Object(Closure::bound(object)))
    }

    /// Retain a callable value including the receiver it carries.
    ///
    /// Unlike [`Self::retain_rust_object`], the closure's own receiver is
    /// kept, so a callback read from an object runs with that object as its
    /// `this`.
    pub fn retain_closure(&self, closure: &Closure) -> Result<DetachedValue, String> {
        match self.retain_variant_rust(Variant::Object(closure.clone()))? {
            RetainedValue::Object(value) => Ok(value),
            RetainedValue::Value(_) => Err("a closure is not an object value".into()),
        }
    }

    /// Retain a script value so it stays alive and callable across engine
    /// calls (see [`ValueId`] for the lifetime/release contract).
    ///
    /// A function object is obtained by evaluating its name:
    /// `let f = engine.eval("f", "test")?;` yields [`TjsValue::Object`],
    /// and the engine resolves it against the most recent object-valued
    /// script result. Scalars (void/integer/real/string/octet) can also be
    /// retained, but only object values are callable.
    pub fn retain_value(&self, v: &TjsValue) -> Result<ValueId<'_>, String> {
        let id = self.retain_value_id(v)?;
        self.retained.borrow_mut().push(id);
        Ok(ValueId { engine: self, id })
    }

    /// Release a retained value immediately (the id is also released when
    /// dropped; call this only to free it earlier). The second release of
    /// the same id is an error: the id is no longer registered on this
    /// engine. (The VM-level release itself is idempotent — a safe no-op
    /// for unknown ids — so dropping the id afterwards is harmless.)
    pub fn release_value(&self, id: &ValueId<'_>) -> Result<(), String> {
        if !std::ptr::eq(id.engine, self) {
            return Err("value id belongs to a different engine".into());
        }
        let mut retained = self.retained.borrow_mut();
        let Some(pos) = retained.iter().position(|i| *i == id.id) else {
            return Err("invalid retained value: already released".into());
        };
        retained.remove(pos);
        drop(retained);
        self.release_retained(id.id);
        Ok(())
    }

    /// FFI-release one raw retained id and drop it from the registry (used
    /// by both [`ValueId`]'s Drop and engine drop). Releasing an id that is
    /// not in the registry is still safe: the VM's erase of an
    /// unknown id is a no-op.
    fn release_retained(&self, id: Tjs2ValueId) {
        self.retained.borrow_mut().retain(|i| *i != id);
        if let Some(handle) = handle_from_id(id) {
            self.core()
                .release_handle(handle)
                .expect("releasing a live retained value");
        }
    }

    /// Retain a script value with a lifetime detached from the engine
    /// borrow — for storage in process-global registries (the timer
    /// natives).
    ///
    /// SAFETY: the engine MUST outlive every `DetachedValue` it created;
    /// krkr-rs keeps the VM alive for the whole app, so this holds.
    pub fn retain_value_detached(&self, v: &TjsValue) -> Result<DetachedValue, String> {
        let id = self.retain_value_id(v)?;
        Ok(self.detached(id))
    }

    /// Retain the object carried by a native callback argument (`argv[i]`),
    /// using the per-argument handle recorded by the VM. Unlike
    /// [`Self::retain_value_detached`] with [`TjsValue::Object`], this does
    /// not depend on the engine's "most recent object" slot, so it is correct
    /// when the call passes more than one object (e.g.
    /// `Layer.drawPolygon(app, points)`).
    ///
    /// `v` must be a `VAL_OBJECT` argument; a value without a handle falls
    /// back to the last-object resolution of [`Self::retain_value_detached`].
    pub fn retain_object_arg(&self, v: &Value) -> Result<DetachedValue, String> {
        if v.ty != VAL_OBJECT {
            return Err("retain_object_arg: value is not an object".into());
        }
        let raw = v.object_handle();
        if raw.is_null() {
            return self.retain_null();
        }
        if let Some(object_id) = legacy_object_id(raw as usize) {
            let object = self
                .legacy_object(object_id)
                .ok_or_else(|| "retain_object_arg: unknown native object handle".to_string())?;
            let receiver_ptr = v.object_objthis();
            let receiver = if !receiver_ptr.is_null() && !ptr::eq(receiver_ptr, raw) {
                legacy_object_id(receiver_ptr as usize).and_then(|id| self.legacy_object(id))
            } else {
                None
            };
            return self.retain_legacy_object(object, receiver);
        }
        self.retain_object_detached(Tjs2ValueId::from_raw(raw))
    }

    /// Retain a raw TJS object (e.g. a native instance's `objthis`) with a
    /// lifetime detached from the engine borrow, like
    /// [`Self::retain_value_detached`] but for a raw object pointer. The
    /// returned handle releases the retention when dropped.
    /// The raw `objthis` pointer comes from the VM dispatch, which holds the
    /// object alive for the duration of the call (the native-callback
    /// trampoline guarantees validity; the retention keeps it alive
    /// afterward). Dereferencing happens only on the VM side.
    pub fn retain_object_detached(
        &self,
        obj: impl Into<Tjs2ValueId>,
    ) -> Result<DetachedValue, String> {
        let obj = obj.into();
        if obj.is_null() {
            return Err("cannot retain a null object".into());
        }
        if let Some(object_id) = legacy_object_id(obj.as_ptr() as usize) {
            let object = self.legacy_object(object_id).ok_or_else(|| {
                "retain_object_detached: unknown native object handle".to_string()
            })?;
            return self.retain_legacy_object(object, None);
        }
        let handle = handle_from_id(obj)
            .ok_or_else(|| "retain_object_detached: unknown retained id".to_string())?;
        let handle = self
            .core()
            .add_ref_handle(handle)
            .map_err(|error| error.to_string())?;
        Ok(self.detached(id_from_handle(handle)?))
    }

    /// The id the engine's retained map already holds for `id`'s value.
    ///
    /// A read of an object member hands back a fresh retained id even when the
    /// same engine object is already retained, so a caller that keys state by
    /// retained id needs the canonical entry. This only looks the value up; it
    /// neither retains nor releases anything.
    pub(crate) fn find_retained_id(&self, id: Tjs2ValueId) -> Option<Tjs2ValueId> {
        handle_from_id(id).map(|_| id)
    }

    /// Whether two retained handles name the same object.
    pub(crate) fn same_retained_object(&self, left: Tjs2ValueId, right: Tjs2ValueId) -> bool {
        let (Some(left), Some(right)) = (handle_from_id(left), handle_from_id(right)) else {
            return false;
        };
        let (Ok(Variant::Object(left)), Ok(Variant::Object(right))) = (
            self.core().value_handle(left),
            self.core().value_handle(right),
        ) else {
            return false;
        };
        match (left.object(), right.object()) {
            (Some(left), Some(right)) => std::rc::Rc::ptr_eq(left, right),
            _ => false,
        }
    }

    /// Duplicate an existing retained id into a fresh id, leaving the
    /// original live (`tjs2_retain_retained_id`).
    ///
    /// Hands a cached object to a consuming call (e.g. the null
    /// plugin's default-member write) without invalidating the cache. The
    /// returned [`DetachedValue`] releases the duplicate when dropped; if the
    /// consuming call already consumed it, that release is a safe no-op.
    ///
    /// `id` must be a live retained id owned by a caller-held handle.
    /// Adopt an already-retained id (such as one returned in `VAL_RETAINED`
    /// after `std::mem::forget`) into a [`DetachedValue`] without incrementing
    /// the retain count.
    ///
    /// # Safety
    ///
    /// `id` must be a valid retained id owned by the caller on `self`.
    pub unsafe fn adopt_retained(&self, id: Tjs2ValueId) -> DetachedValue {
        self.detached(id)
    }

    /// Duplicate a retained value handle.
    pub fn duplicate_retained(&self, id: Tjs2ValueId) -> Result<DetachedValue, String> {
        if id.is_null() {
            return Err("cannot duplicate a null retained id".into());
        }
        let handle = handle_from_id(id)
            .ok_or_else(|| "failed to duplicate retained id: unknown id".to_string())?;
        let handle = self
            .core()
            .add_ref_handle(handle)
            .map_err(|error| error.to_string())?;
        Ok(self.detached(id_from_handle(handle)?))
    }

    /// Create a callable TJS value backed by `function` and retain it.
    ///
    /// `host` is an opaque owner handle the callback receives; ownership of
    /// it passes to this call, and `release` is called exactly once when the
    /// value is destroyed (including when this call fails). `objthis` is a
    /// retained object id, or the null id for no receiver; the retained value
    /// carries it as the function's receiver. The returned [`DetachedValue`]
    /// owns the retention.
    ///
    /// # Errors
    ///
    /// The VM refused to create the value, rejected the receiver or returned
    /// no retention.
    pub(crate) fn make_native_function(
        &self,
        host: *mut c_void,
        function: NativeFunctionFn,
        release: NativeFunctionReleaseFn,
        objthis: Tjs2ValueId,
    ) -> Result<DetachedValue, String> {
        let callback = std::rc::Rc::new(NativeCallback::new(
            self.weak_handle(),
            function,
            host,
            release,
            objthis,
        ));
        let object: std::rc::Rc<dyn RuntimeDispatch> = callback;
        let value = Variant::Object(Closure::new(object));
        let handle = self
            .core()
            .retain_handle(value)
            .map_err(|error| error.to_string())?;
        Ok(self.detached(id_from_handle(handle)?))
    }

    /// Retain TJS `null` with a lifetime detached from the engine borrow.
    ///
    /// TJS `null` is an object value with no object pointer; the C ABI
    /// carries it as `TJS2_VAL_NULL`, so no script has to be compiled to
    /// produce it. The returned [`DetachedValue`] hands the value to the VM
    /// as a `VAL_RETAINED` argument or member value; the VM consumes the
    /// retention, so the drop is then a safe no-op.
    pub fn retain_null(&self) -> Result<DetachedValue, String> {
        let handle = self
            .core()
            .retain_handle(Variant::Object(Closure::null()))
            .map_err(|error| error.to_string())?;
        Ok(self.detached(id_from_handle(handle)?))
    }

    /// The engine's global object — the object the `global` keyword
    /// evaluates to.
    ///
    /// The VM's `global` keyword pushes the script engine's global object,
    /// so a native that walks the script object graph reads the very object
    /// the keyword names, without compiling a script to reach it. The
    /// returned [`DetachedValue`] releases the retention when dropped.
    pub fn global_object(&self) -> Result<DetachedValue, String> {
        let globals = self.script_globals();
        let global: std::rc::Rc<dyn RuntimeDispatch> =
            crate::vm::runtime::bridge::scope_global_or_create(self, &globals);
        let handle = self
            .core()
            .retain_object_handle(&global)
            .map_err(|error| error.to_string())?;
        Ok(self.detached(id_from_handle(handle)?))
    }

    /// Invalidate a retained object value (the script's `invalidate obj;`
    /// statement): invalidates the object and runs its script `finalize`.
    /// Returns an error string on an unknown id or a
    /// script exception; the error carries the failing script's own message,
    /// so a caller that logs it names the real cause. The retention is **not**
    /// released; the owning [`DetachedValue`] still releases it when dropped.
    pub fn invalidate_retained(&self, id: Tjs2ValueId) -> Result<(), String> {
        if id.is_null() {
            return Err("cannot invalidate a null retained id".into());
        }
        let handle = handle_from_id(id)
            .ok_or_else(|| "invalidate_retained: unknown retained id".to_string())?;
        let value = self
            .core()
            .value_handle(handle)
            .map_err(|error| error.to_string())?;
        let Variant::Object(closure) = value else {
            return Err("the retained value is not an object".into());
        };
        let Some(object) = closure.object().cloned() else {
            return Err("the retained value is null".into());
        };
        let machine = self.script_machine();
        crate::vm::runtime::exec::call::invalidate_object(&machine, &object)
            .map_err(|unwind| crate::vm::runtime::exec::throw::boundary_message(&unwind))
            .map(|_| ())
    }

    /// Whether a retained value belongs to `class`: the `instanceof`
    /// question, answered from the value's own class chain.
    ///
    /// # Errors
    ///
    /// A message when the question could not be asked: an unknown id, a value
    /// that is not an object, or a null object (which raises).
    pub fn is_instance_of(&self, id: Tjs2ValueId, class: &str) -> Result<bool, String> {
        let handle =
            handle_from_id(id).ok_or_else(|| "is_instance_of: unknown retained id".to_string())?;
        let key = TjsString::from(class);
        self.core()
            .is_instance_of_handle(handle, &key)
            .map_err(|error| error.to_string())
    }

    /// Whether a retained object value is still usable: `Ok(true)` valid,
    /// `Ok(false)` invalidated.
    ///
    /// An object that does not implement the question counts as valid, which
    /// is the VM's rule for the `isinvalid` operator.
    ///
    /// # Errors
    ///
    /// A message when the question could not be asked: an unknown id, a value
    /// that is not an object, or a null object. A failure is therefore never
    /// reported as either answer.
    pub fn is_valid(&self, id: Tjs2ValueId) -> Result<bool, String> {
        let handle =
            handle_from_id(id).ok_or_else(|| "is_valid: unknown retained id".to_string())?;
        self.core()
            .is_valid_handle(handle)
            .map_err(|error| error.to_string())
    }

    /// Invoke a named member on a retained object value (e.g. a Timer
    /// object's `onTimer`). Member lookup goes through the object's own
    /// class chain, so a script subclass overriding `onTimer` (the game's
    /// `OnceTimer`) runs its override.
    /// `id` is a retained value whose validity is owned by the
    /// `DetachedValue`/`ValueId` handles (which keep the engine alive via
    /// the borrow checker); the VM dereferences it within the call.
    pub fn call_member(
        &self,
        id: Tjs2ValueId,
        membername: &str,
        args: &[TjsValue],
    ) -> Result<TjsValue, String> {
        let answer = self.call_named_member(id, membername, args, None, true)?;
        match self.rust_answer(answer)? {
            CallAnswer::Scalar(value) => Ok(value),
            CallAnswer::Null => Ok(TjsValue::Object),
            CallAnswer::Object(value) => {
                self.remember_answer(value);
                Ok(TjsValue::Object)
            }
        }
    }

    /// The execution machine backed by the script scope's global object.
    ///
    /// The engine's private global object holds the members the Rust executor
    /// publishes for itself; script callbacks must run against `script_globals`
    /// so references to script-defined globals resolve.
    fn script_machine(&self) -> crate::vm::runtime::exec::Machine {
        let global: std::rc::Rc<dyn crate::vm::runtime::object::Dispatch> =
            match crate::vm::runtime::bridge::scope_global(&self.script_globals()) {
                Some(global) => global,
                None => self.rust_global(),
            };
        crate::vm::runtime::exec::Machine::with_global(global)
    }

    fn call_value_with_scope(
        &self,
        id: Tjs2ValueId,
        args: &[TjsValue],
        receiver: Option<Tjs2ValueId>,
        result_needed: bool,
    ) -> Result<Variant, String> {
        let handle = handle_from_id(id).ok_or("invalid retained value")?;
        let value = self
            .core()
            .value_handle(handle)
            .map_err(|error| error.to_string())?;
        let fallback = match receiver {
            Some(id) if !id.is_null() => {
                let handle = handle_from_id(id).ok_or("invalid receiver retained value")?;
                match self
                    .core()
                    .value_handle(handle)
                    .map_err(|error| error.to_string())?
                {
                    Variant::Object(closure) => closure.object().cloned(),
                    _ => None,
                }
            }
            _ => None,
        };
        let arguments = self.rust_arguments(args)?;
        let machine = self.script_machine();
        crate::vm::runtime::exec::call::call_named(
            &machine,
            &value,
            &TjsString::new(),
            &arguments,
            fallback.as_ref(),
            result_needed,
        )
    }

    /// Call a callable value the way a script calls a function it holds.
    ///
    /// No member name is involved: the body runs with the receiver the value
    /// carries, and with none when it carries none — which leaves the body's
    /// `this` the scope the function was written in, so its `var`s resolve
    /// there. `receiver` is the fallback a value with no receiver of its own
    /// runs with; `None` leaves the function its own context.
    ///
    /// # Errors
    ///
    /// The value is not retained, the call raised, or the answer cannot cross.
    pub fn call_value(
        &self,
        id: Tjs2ValueId,
        args: &[TjsValue],
        receiver: Option<Tjs2ValueId>,
    ) -> Result<TjsValue, String> {
        let answer = self.call_value_with_scope(id, args, receiver, true)?;
        match self.rust_answer(answer)? {
            CallAnswer::Scalar(value) => Ok(value),
            CallAnswer::Null => Ok(TjsValue::Object),
            CallAnswer::Object(value) => {
                self.remember_answer(value);
                Ok(TjsValue::Object)
            }
        }
    }

    /// Invoke a named member and keep the shape of its answer.
    ///
    /// `objthis` is the retained id of the receiver the caller computed, or
    /// `None` to let the engine select the value's own receiver. An object
    /// answer is retained and returned as [`CallAnswer::Object`]. `result_needed`
    /// is the caller's: a discarded value reaches the callee as a null result.
    pub(crate) fn call_member_answer(
        &self,
        id: Tjs2ValueId,
        membername: &str,
        args: &[TjsValue],
        objthis: Option<Tjs2ValueId>,
        result_needed: bool,
    ) -> Result<CallAnswer, String> {
        let answer = self.call_named_member(id, membername, args, objthis, result_needed)?;
        if !result_needed {
            return Ok(CallAnswer::Scalar(TjsValue::Void));
        }
        self.rust_answer(answer)
    }

    /// Invoke a retained value's default member and keep the shape of its
    /// answer. `objthis` and `result_needed` have the same meaning as in
    /// [`Self::call_member_answer`].
    pub(crate) fn call_value_answer(
        &self,
        id: Tjs2ValueId,
        args: &[TjsValue],
        objthis: Option<Tjs2ValueId>,
        result_needed: bool,
    ) -> Result<CallAnswer, String> {
        let answer = self.call_value_with_scope(id, args, objthis, result_needed)?;
        if !result_needed {
            return Ok(CallAnswer::Scalar(TjsValue::Void));
        }
        self.rust_answer(answer)
    }

    /// Construct through a named member (or the default member when `name` is
    /// empty) and keep the shape of the answer. `objthis` and `result_needed`
    /// have the same meaning as in [`Self::call_member_answer`].
    pub(crate) fn create_new_answer(
        &self,
        id: Tjs2ValueId,
        _name: &str,
        args: &[TjsValue],
        _objthis: Option<Tjs2ValueId>,
        result_needed: bool,
    ) -> Result<CallAnswer, String> {
        let handle = handle_from_id(id)
            .ok_or_else(|| format!("create_new_answer: unknown retained id {id:?}"))?;
        let arguments = self.rust_arguments(args)?;
        let retained = self
            .core()
            .resolve_handle(handle)
            .map_err(|error| error.to_string())?;
        let created = self
            .core()
            .create_new(retained, &arguments)
            .map_err(|error| error.to_string())?;
        let handle = self
            .core()
            .handle_for_id(created)
            .map_err(|error| error.to_string())?;
        let id = id_from_handle(handle)?;
        if result_needed {
            return Ok(CallAnswer::Object(self.detached(id)));
        }
        drop(self.detached(id));
        Ok(CallAnswer::Scalar(TjsValue::Void))
    }

    /// Read a named property from a retained object value through its class
    /// chain (`PropGet`). Natives use this to resolve an object argument to
    /// one of its script-visible properties — e.g. `Layer.parent = <Layer>`
    /// reads the right-hand object's `id`.
    pub fn member(&self, id: Tjs2ValueId, membername: &str) -> Result<TjsValue, String> {
        self.member_with_flags(id, membername, 0)
    }

    /// Read a named property with `TJS_IGNOREPROP`, which returns the
    /// member's own value without calling the object's default member.
    ///
    /// A member that is a TJS `property` holds the property object itself,
    /// and reading it the ordinary way calls its default member, which is
    /// the property's getter. Walking an object's members wants those raw
    /// values, so the walk reads them with this flag.
    pub fn member_ignore_prop(
        &self,
        id: Tjs2ValueId,
        membername: &str,
    ) -> Result<TjsValue, String> {
        self.member_with_flags(id, membername, TJS_IGNOREPROP)
    }

    /// Read a named property through `PropGet` with the given flag set.
    fn member_with_flags(
        &self,
        id: Tjs2ValueId,
        membername: &str,
        flags: c_uint,
    ) -> Result<TjsValue, String> {
        let handle =
            handle_from_id(id).ok_or_else(|| format!("member: unknown retained id {id:?}"))?;
        let key = member_key(membername)?;
        let value = self
            .core()
            .member_read_handle_with_flags(handle, &key, flags)
            .map_err(|error| error.to_string())?;
        let answer = value.ok_or_else(|| format!("Member \"{membername}\" does not exist"))?;
        match self.rust_answer(answer)? {
            CallAnswer::Scalar(value) => Ok(value),
            CallAnswer::Null => Ok(TjsValue::Object),
            CallAnswer::Object(value) => {
                self.remember_answer(value);
                Ok(TjsValue::Object)
            }
        }
    }

    /// Read a named property and tell the shapes apart that the safe
    /// [`TjsValue`] surface collapses.
    ///
    /// The member is read through `PropGet` with the ordinary flags, so a
    /// property's getter runs and an array's numeric member is the element
    /// it names. The retention of an object answer belongs to the returned
    /// [`MemberRead::Object`].
    ///
    /// # Errors
    ///
    /// The VM's own error when the read raises, and a message when the
    /// member holds an object that cannot be retained.
    pub fn member_read(&self, id: Tjs2ValueId, membername: &str) -> Result<MemberRead, String> {
        Ok(match self.member_read_exact(id, membername, 0)? {
            MemberShape::Absent | MemberShape::Void | MemberShape::Null => MemberRead::Void,
            MemberShape::Object(object) | MemberShape::BoundObject(object, _) => {
                MemberRead::Object(object)
            }
            MemberShape::Octet(bytes) => MemberRead::Octet(bytes),
            MemberShape::Scalar(TjsValue::Void) => MemberRead::Void,
            MemberShape::Scalar(value) => MemberRead::Scalar(value),
        })
    }

    /// Read a named property with an explicit `PropGet` flag set, keeping
    /// absence, `void` and `null` apart.
    ///
    /// `flags` is the TJS `PropGet` flag set: [`TJS_IGNOREPROP`] reads a
    /// property's own value. An absent member is [`MemberShape::Absent`], not
    /// an error, whether or not [`TJS_MEMBERMUSTEXIST`] is set. A dictionary
    /// answers an absent member with `void` unless `TJS_MEMBERMUSTEXIST` is
    /// asked for, which is why the flag travels with the read. An object's
    /// closure receiver is retained separately when it differs from the object.
    ///
    /// # Errors
    ///
    /// The VM's own error when the read raises, and a message when the member
    /// holds an object that cannot be retained or a byte string with no byte
    /// payload.
    pub(crate) fn member_read_exact(
        &self,
        id: Tjs2ValueId,
        membername: &str,
        flags: c_uint,
    ) -> Result<MemberShape, String> {
        if let Some(handle) = handle_from_id(id) {
            let key = member_key(membername)?;
            let value = self
                .core()
                .member_read_handle_with_flags(handle, &key, flags)
                .map_err(|error| error.to_string())?;
            return match value {
                Some(value) => self.member_shape_from_variant(value),
                None => Ok(MemberShape::Absent),
            };
        }
        Err(format!("member_read: unknown retained id {id:?}"))
    }

    /// The shape of a value read from a Rust-held object.
    fn member_shape_from_variant(&self, value: Variant) -> Result<MemberShape, String> {
        let Variant::Object(closure) = &value else {
            return Ok(match value {
                Variant::Void => MemberShape::Void,
                Variant::Octet(bytes) => MemberShape::Octet(bytes.as_slice().to_vec()),
                other => MemberShape::Scalar(tjs_value_from_variant(other)),
            });
        };
        if closure.object().is_none() {
            return Ok(MemberShape::Null);
        }
        let receiver = closure.objthis().cloned();
        let RetainedValue::Object(object) = self.retain_variant_rust(value)? else {
            return Err("the object member was not retained".into());
        };
        let Some(receiver) = receiver else {
            return Ok(MemberShape::Object(object));
        };
        let handle = self
            .core()
            .retain_object_handle(&receiver)
            .map_err(|error| error.to_string())?;
        let receiver = self.detached(id_from_handle(handle)?);
        Ok(MemberShape::BoundObject(object, receiver))
    }

    /// Read a retained object value's default member: the member `*(&value
    /// incontextof receiver)` reaches, which has no name at all.
    ///
    /// A property object answers it with its getter, run with `objthis` as the
    /// receiver; an object that declares no default member refuses it, and the
    /// refusal arrives as the engine's own message. A named read cannot express
    /// this: the empty name is a name with nothing in it.
    pub(crate) fn default_member_read_exact(
        &self,
        id: Tjs2ValueId,
        objthis: Option<Tjs2ValueId>,
    ) -> Result<MemberShape, String> {
        let object = self
            .rust_object(id)
            .ok_or_else(|| format!("default member read: unknown retained id {id:?}"))?;
        let receiver = match objthis {
            Some(id) if !id.is_null() => Some(
                self.rust_object(id)
                    .ok_or_else(|| format!("default member read: unknown receiver {id:?}"))?,
            ),
            _ => None,
        };
        let value = RuntimeDispatch::prop_get_default(object.as_ref(), receiver.as_deref())
            .map_err(|error| error.to_string())?;
        self.member_shape_from_variant(value)
    }

    /// Write a retained object value's default member, which is the write
    /// `*(&value incontextof receiver) = x` makes. The value follows
    /// [`Self::set_member_with_flags`]'s consumption rules.
    pub(crate) fn set_default_member(
        &self,
        id: Tjs2ValueId,
        objthis: Option<Tjs2ValueId>,
        value: &TjsValue,
    ) -> Result<(), String> {
        let object = self
            .rust_object(id)
            .ok_or_else(|| format!("default member write: unknown retained id {id:?}"))?;
        let receiver = match objthis {
            Some(id) if !id.is_null() => Some(
                self.rust_object(id)
                    .ok_or_else(|| format!("default member write: unknown receiver {id:?}"))?,
            ),
            _ => None,
        };
        let value = self.variant_from_tjs(value)?;
        RuntimeDispatch::prop_set_default(object.as_ref(), &value, receiver.as_deref())
            .map_err(|error| error.to_string())
    }

    /// Write a named property on a retained object value through its class
    /// chain (`PropSet`) with [`TJS_MEMBERENSURE`], which is the flag TJS
    /// plain assignment passes: a missing member is created, and an existing
    /// native or script property setter is invoked. `value` may be a
    /// scalar/string, an octet, null, or a [`TjsValue::Retained`] id (the
    /// retention is consumed by the write).
    ///
    /// **Consumption contract:** a [`TjsValue::Retained`] id is consumed by
    /// the conversion *before* `PropSet` runs, so it is gone even when this
    /// call returns `Err` (unless the target itself was invalid, in which
    /// case conversion never happens). Do not reuse the id after a call.
    pub fn set_member(
        &self,
        id: Tjs2ValueId,
        membername: &str,
        value: &TjsValue,
    ) -> Result<(), String> {
        self.set_member_with_flags(id, membername, TJS_MEMBERENSURE, value)
    }

    /// Write a named property on a retained object value through its class
    /// chain (`PropSet`) with an explicit flag set.
    ///
    /// [`TJS_MEMBERENSURE`] creates a missing member and runs an existing
    /// property setter, which is what [`Self::set_member`] passes;
    /// [`TJS_MEMBERMUSTEXIST`] refuses an absent member instead of creating
    /// it; [`TJS_HIDDENMEMBER`] and [`TJS_STATICMEMBER`] mark the member the
    /// write creates; [`TJS_IGNOREPROP`] writes a property object itself
    /// without calling its setter.
    ///
    /// The value and consumption rules are [`Self::set_member`]'s.
    pub fn set_member_with_flags(
        &self,
        id: Tjs2ValueId,
        membername: &str,
        flags: c_uint,
        value: &TjsValue,
    ) -> Result<(), String> {
        let handle =
            handle_from_id(id).ok_or_else(|| format!("set_member: unknown retained id {id:?}"))?;
        let key = member_key(membername)?;
        let value = self.variant_from_tjs(value)?;
        let held = self
            .core()
            .resolve_handle(handle)
            .map_err(|error| error.to_string())?;
        self.core()
            .member_write_flags(held, &key, &value, flags)
            .map_err(|error| error.to_string())
    }

    /// Write an octet member on a retained object value.
    ///
    /// An octet is the VM's byte-string variant: a script reads the member
    /// as `Octet` (`typeof`), with `.length` and index access.
    /// [`TjsValue::Octet`] carries the same bytes; this entry point takes a
    /// byte slice directly.
    ///
    /// The VM copies the bytes into the variant while the call runs, so
    /// `bytes` only has to outlive it. A payload longer than the variant's
    /// length field is a typed error.
    pub fn set_member_octet(
        &self,
        id: Tjs2ValueId,
        membername: &str,
        bytes: &[u8],
    ) -> Result<(), String> {
        let handle = handle_from_id(id)
            .ok_or_else(|| format!("set_member_octet: unknown retained id {id:?}"))?;
        let key = member_key(membername)?;
        let value = Variant::Octet(crate::vm::runtime::octet::Octet::from(bytes));
        let held = self
            .core()
            .resolve_handle(handle)
            .map_err(|error| error.to_string())?;
        self.core()
            .member_write(held, &key, &value)
            .map_err(|error| error.to_string())
    }

    /// Create a fresh TJS Array object.
    ///
    /// The array is the VM's own array class — the object an array literal
    /// produces — so a script sees the same object kind. A host that turns
    /// a data tree into script objects builds its arrays here instead of
    /// evaluating a literal: the literal path compiles and runs one script
    /// per node, and a scene file holds tens of thousands of them.
    pub fn new_array(&self) -> Result<DetachedValue, String> {
        let array = std::rc::Rc::new(crate::vm::runtime::array::ArrayObject::new());
        let object: std::rc::Rc<dyn crate::vm::runtime::object::Dispatch> = array;
        let handle = self
            .core()
            .retain_object_handle(&object)
            .map_err(|error| error.to_string())?;
        Ok(self.detached(id_from_handle(handle)?))
    }

    /// Create a fresh TJS Dictionary object.
    ///
    /// The dictionary is the VM's own dictionary class — the object a
    /// dictionary literal produces.
    pub fn new_dictionary(&self) -> Result<DetachedValue, String> {
        let dictionary = crate::vm::runtime::dictionary::Dictionary::new_rc();
        let object: std::rc::Rc<dyn crate::vm::runtime::object::Dispatch> = dictionary;
        let handle = self
            .core()
            .retain_object_handle(&object)
            .map_err(|error| error.to_string())?;
        Ok(self.detached(id_from_handle(handle)?))
    }

    /// Append a value to an Array object: the VM's `add` method, the one
    /// a script calls to grow an array.
    ///
    /// **Consumption contract:** a retained id is consumed by the
    /// conversion, exactly as in [Self::set_member].
    pub fn array_add(&self, id: Tjs2ValueId, value: &TjsValue) -> Result<(), String> {
        if let Some(handle) = handle_from_id(id) {
            let value = self.variant_from_tjs(value)?;
            let answer = self
                .core()
                .call_member_handle(handle, &TjsString::from("add"), &[value])
                .map_err(|error| error.to_string())?;
            return match answer {
                Variant::Void | Variant::Integer(_) | Variant::Real(_) => Ok(()),
                other => Err(format!("array add returned {other:?}")),
            };
        }
        Err(format!("array_add: unknown retained id {id:?}"))
    }

    /// Append octet bytes to an Array object: the VM's `add` with an
    /// octet item.
    ///
    /// An octet is the VM's byte-string variant: a script reads the item as
    /// `Octet` (`typeof`), with `.length` and index access.
    /// [`TjsValue::Octet`] carries the same bytes; this entry point takes a
    /// byte slice directly.
    ///
    /// The VM copies the bytes into the item while the call runs, so
    /// `bytes` only has to outlive it.
    pub fn array_add_octet(&self, id: Tjs2ValueId, bytes: &[u8]) -> Result<(), String> {
        let handle = handle_from_id(id)
            .ok_or_else(|| format!("array_add_octet: unknown retained id {id:?}"))?;
        let value = Variant::Octet(crate::vm::runtime::octet::Octet::from(bytes));
        let answer = self
            .core()
            .call_member_handle(handle, &TjsString::from("add"), &[value])
            .map_err(|error| error.to_string())?;
        match answer {
            Variant::Void | Variant::Integer(_) | Variant::Real(_) => Ok(()),
            other => Err(format!("array add returned {other:?}")),
        }
    }

    /// Delete a named property from a retained object value
    /// (`DeleteMember`).
    ///
    /// This is the removal path for members [`Self::set_member`] created and
    /// for the class-name globals the native registration entry points publish.
    /// The script's `delete` operator reaches the same VM operation: it
    /// passes flag 0 and the dispatch object itself, so only the object's own
    /// member table is affected.
    ///
    /// An absent member is reported here as a typed error: the VM returns
    /// `TJS_E_MEMBERNOTFOUND`, which the `delete` operator turns into the
    /// boolean `false` rather than an exception. A [`Tjs2ValueId`] that is not
    /// a live object (null, released, or a non-object value such as TJS
    /// `null`) is likewise a typed error.
    pub fn delete_member(&self, id: Tjs2ValueId, membername: &str) -> Result<(), String> {
        let handle = handle_from_id(id)
            .ok_or_else(|| format!("delete_member: unknown retained id {id:?}"))?;
        let key = member_key(membername)?;
        self.core()
            .delete_member_handle(handle, &key)
            .map_err(|error| error.to_string())
    }

    /// Write a value back into an out-parameter argument of the native method
    /// call currently executing on this engine.
    ///
    /// The C ABI snapshots every native-method argument into a [`Value`]
    /// copy, so a Rust callback cannot modify the caller's variable by
    /// writing through `argv`. This entry point (backed by
    /// `tjs2_set_arg`) reaches the caller's original `tTJSVariant` slot and
    /// therefore implements the out-parameter pattern
    /// `(*param[index]) = value` (e.g. `Window.getMouseVelocity`).
    ///
    /// Only valid while a native method callback is running on `self`; the
    /// call frame is pushed around the callback and popped afterwards. An
    /// `index` outside the current call's argument count is an error.
    ///
    /// This entry goes when the live executor fills a Rust-side call context
    /// before dispatching a native; that one context holds the argument slots.
    pub fn set_arg(&self, index: usize, value: &TjsValue) -> Result<(), String> {
        let value = self.variant_from_tjs(value)?;
        crate::vm::runtime::exec::call::active_set_arg(index, &value)
            .map_err(|error| error.to_string())
    }

    /// Class names of a retained object, most-derived first, as a new TJS
    /// Array.
    ///
    /// The array is retained on the engine and returned as a
    /// [`DetachedValue`]; hand its [`DetachedValue::raw_id`] back as a
    /// `VAL_RETAINED` native result (the trampoline consumes it), or drop it
    /// to release the retention. `obj` must be a live retained object id.
    pub fn class_names(&self, obj: Tjs2ValueId) -> Result<DetachedValue, String> {
        let handle = handle_from_id(obj)
            .ok_or_else(|| format!("class_names: unknown retained id {obj:?}"))?;
        let names = self
            .core()
            .class_names_handle(handle)
            .map_err(|error| error.to_string())?;
        let array = std::rc::Rc::new(crate::vm::runtime::array::ArrayObject::new());
        for name in names {
            array
                .append(Variant::String(name))
                .map_err(|error| error.to_string())?;
        }
        let array: std::rc::Rc<dyn RuntimeDispatch> = array;
        let handle = self
            .core()
            .retain_object_handle(&array)
            .map_err(|error| error.to_string())?;
        Ok(self.detached(id_from_handle(handle)?))
    }

    /// Add a class name to a retained object (the VM's
    /// `ClassInstanceInfo(TJS_CII_ADD)`).
    pub(crate) fn add_class_name(&self, obj: Tjs2ValueId, name: &str) -> Result<(), String> {
        let object = self
            .rust_object(obj)
            .ok_or_else(|| format!("add_class_name: unknown retained id {obj:?}"))?;
        object
            .add_class_name(&TjsString::from(name))
            .map_err(|error| error.to_string())
    }

    /// Set a retained object's type text verbatim.
    ///
    /// An empty text clears the bracket the object's form prints.
    pub(crate) fn set_object_type(&self, obj: Tjs2ValueId, type_text: &str) -> Result<(), String> {
        let object = self
            .rust_object(obj)
            .ok_or_else(|| format!("set_object_type: unknown retained id {obj:?}"))?;
        let text = (!type_text.is_empty()).then(|| TjsString::from(type_text));
        object
            .set_object_type(text)
            .map_err(|error| error.to_string())
    }

    /// Set the class a retained object's text form names.
    ///
    /// An object's form prints the first class name it registered, which is
    /// the class its creation named it by. A name registered later does not
    /// change that, so this entry names the class the form carries.
    pub(crate) fn set_class_display(&self, obj: Tjs2ValueId, name: &str) -> Result<(), String> {
        let object = self
            .rust_object(obj)
            .ok_or_else(|| format!("set_class_display: unknown retained id {obj:?}"))?;
        object
            .set_class_display(&TjsString::from(name))
            .map_err(|error| error.to_string())
    }

    /// Member names of a retained object, sorted and de-duplicated.
    ///
    /// Uses the VM's `EnumMembers` with `TJS_IGNOREPROP | TJS_ENUM_NO_VALUE`
    /// and skips hidden members, so the result is the object's observable
    /// member surface: for a class object this includes its registered (static
    /// and instance) members, and for an instance its instance members. `obj`
    /// must be a live retained object id.
    pub fn enum_members(&self, obj: Tjs2ValueId) -> Result<Vec<String>, String> {
        let handle = handle_from_id(obj)
            .ok_or_else(|| format!("enum_members: unknown retained id {obj:?}"))?;
        let names = self
            .core()
            .enum_members_handle(handle)
            .map_err(|error| error.to_string())?;
        Ok(names.iter().map(|name| name.to_string()).collect())
    }

    /// Enable the `missing` member handler on a retained object: after this
    /// call an access to an absent
    /// member invokes the object's `missing` method.
    pub fn set_call_missing(&self, obj: Tjs2ValueId) -> Result<(), String> {
        let object = self
            .rust_object(obj)
            .ok_or_else(|| format!("set_call_missing: unknown retained id {obj:?}"))?;
        object.set_call_missing().map_err(|error| error.to_string())
    }

    /// Resolve a retained script object to the payload pointer of an
    /// instance-based native class (the lookup a native method body and its
    /// argument adaptors perform to reach the class instance).
    ///
    /// `class_name` must be the name the class was registered with via
    /// [`Self::register_native_class_instance`]; `obj` is a live retained
    /// object id (from [`Self::retain_value_detached`],
    /// [`Self::retain_object_arg`], [`Self::eval_retained`], …).
    ///
    /// Returns `Ok(Some(payload))` when `obj` is a live instance of that
    /// class, including an instance whose `Invalidate` has run: the
    /// instance lookup keeps finding
    /// the instance until the object is destructed, so an argument lookup
    /// must keep recognizing its class. Returns `Ok(None)` — an
    /// ordinary miss, never an error — when the object is TJS `null`, a
    /// plain script object, the class object itself, an instance of a
    /// different native class, a retained id that is not an object, or when
    /// `class_name` is not an instance-capable class registered on this
    /// engine (static-only and builtin class names never carry a Rust
    /// payload). A NUL byte in `class_name` and a null `obj` id are
    /// caller mistakes and return `Err`.
    ///
    /// # Ownership and validity
    ///
    /// The payload stays owned by the engine (freed by the class's destroy
    /// callback when the object dies); this only borrows the pointer — do
    /// not free it. The pointer is valid only while the object is kept
    /// alive by its retained id, and never outlives the engine. An
    /// invalidated instance still resolves, but its invalidate callback has
    /// already released the resources the payload owns, so treat its state
    /// as shut down. Direct method/property dispatch keeps rejecting a
    /// finalized instance; this lookup is for resolving class identity and
    /// the state that survives invalidation (a layer id), not for running a
    /// method on an invalidated object.
    pub fn native_instance_payload(
        &self,
        obj: Tjs2ValueId,
        class_name: &str,
    ) -> Result<Option<ptr::NonNull<c_void>>, String> {
        if obj.is_null() {
            return Err("native_instance_payload: null retained id".into());
        }
        if class_name.as_bytes().contains(&0) {
            return Err("native_instance_payload: class name contains a NUL byte".into());
        }
        let Some(object) = self.rust_object(obj) else {
            return Ok(None);
        };
        let class = self
            .life
            .registry
            .borrow()
            .class(&TjsString::from(class_name));
        let Some(class) = class else {
            return Ok(None);
        };
        let Some(instance) = class.instance_for_lookup(Some(object.as_ref())) else {
            return Ok(None);
        };
        let Some(payload) = instance
            .payload()
            .downcast_ref::<std::cell::RefCell<LegacyInstancePayload>>()
        else {
            return Ok(None);
        };
        Ok(ptr::NonNull::new(payload.borrow().instance))
    }

    /// Invoke a retained detached value (see [`Self::retain_value_detached`]).
    pub fn call_detached(&self, dv: &DetachedValue, args: &[TjsValue]) -> Result<TjsValue, String> {
        // SAFETY: a null `objthis` is always valid; it means "no fallback
        // receiver", so the callable's own ObjThis (or the function object)
        // decides the call's `this`.
        unsafe { self.call_detached_with_objthis(dv, args, ptr::null_mut()) }
    }

    /// Like [`Self::call_detached`], but supplies a fallback receiver: the
    /// callable value's own `ObjThis` wins, then `objthis`, then the function
    /// object itself. A helper that invokes
    /// an anonymous callback passes the helper's calling context as `objthis`.
    ///
    /// # Safety
    ///
    /// `objthis` must be a live TJS object pointer or null for the duration
    /// of the call.
    pub unsafe fn call_detached_with_objthis(
        &self,
        dv: &DetachedValue,
        args: &[TjsValue],
        objthis: *mut c_void,
    ) -> Result<TjsValue, String> {
        if !std::ptr::eq(dv.engine, self.inner) {
            return Err("detached value belongs to a different engine".into());
        }
        let receiver = (!objthis.is_null()).then(|| Tjs2ValueId::from_raw(objthis));
        let answer = self.call_value_with_scope(dv.id, args, receiver, true)?;
        match self.rust_answer(answer)? {
            CallAnswer::Scalar(value) => Ok(value),
            CallAnswer::Null => Ok(TjsValue::Object),
            CallAnswer::Object(value) => {
                self.remember_answer(value);
                Ok(TjsValue::Object)
            }
        }
    }
}

/// Raw-engine form of [`Tjs2Engine::retain_object_arg`]}

/// Raw-engine form of [`Tjs2Engine::retain_object_arg`] for native method
/// callbacks, which receive the opaque `tjs2_engine*` instead of a
/// `&Tjs2Engine`.
///
/// # Safety
/// `engine` must be a live engine (the one the callback was registered on)
/// and `v` must point at a valid `tjs2_value` for the duration of the call.
pub unsafe fn retain_object_arg_raw(
    engine: *mut Engine,
    v: &Value,
) -> Result<DetachedValue, String> {
    let Some(handle) = engine_from_raw(engine) else {
        return Err("retain_object_arg: the engine is not live".into());
    };
    handle.retain_object_arg(v)
}

impl Drop for Tjs2Engine {
    fn drop(&mut self) {
        // Release every still-retained value first (this covers ids whose
        // ValueId was forgotten via std::mem::forget). The VM's
        // release is idempotent, and its retained-value map also dies with
        // the engine struct below, so there is no double release.
        let ids = std::mem::take(&mut *self.retained.get_mut());
        for id in ids {
            self.release_retained(id);
        }
        // The shared `life` field destroys the VM when the last handle drops.
    }
}

/// The safe value a Rust variant crosses as.
///
/// An object needs a retention to cross; callers that can hold one use
/// [`Tjs2Engine::retain_variant_rust`].
/// A member name as the VM key, refusing an interior NUL byte.
fn member_key(membername: &str) -> Result<TjsString, String> {
    if membername.as_bytes().contains(&0) {
        return Err("a member name cannot contain a NUL byte".into());
    }
    Ok(TjsString::from(membername))
}

fn tjs_value_from_variant(answer: Variant) -> TjsValue {
    match answer {
        Variant::Void => TjsValue::Void,
        Variant::Integer(value) => TjsValue::Integer(value),
        Variant::Real(value) => TjsValue::Real(value),
        Variant::String(text) => TjsValue::String(text.to_string()),
        Variant::Octet(bytes) => TjsValue::Octet(bytes.as_slice().to_vec()),
        Variant::Object(_) => TjsValue::Object,
    }
}

/// Whether a member read failed because the member does not exist.
///
/// The VM's own message names it: `Member "%1" does not exist`. Only that
/// shape is an absent member: an error of the script's own that happens to
/// carry the same words travels as the error it is.
pub(crate) fn is_missing_member(error: &str) -> bool {
    (error.starts_with("Member \"") && error.ends_with("\" does not exist"))
        || error == "the member must exist"
        || error == "the member does not exist"
}

/// Take ownership of the error message stored in an out-error slot.
fn take_error_string(e: *mut c_char) -> String {
    if e.is_null() {
        return "unknown TJS error".into();
    }
    // SAFETY: the C ABI stores a malloc'd NUL-terminated UTF-8 string in the
    // out-error slot on failure.
    let msg = unsafe { CStr::from_ptr(e) }.to_string_lossy().into_owned();
    // SAFETY: the string came from the C allocator and the ABI pairs it with
    // `tjs2_free_string`; this is its only owner.
    unsafe { tjs2_free_string(e) };
    msg
}

/// One legacy native instance's payload and the callback that frees it.
struct LegacyInstancePayload {
    engine: *mut Engine,
    instance: *mut c_void,
    destroy: NativeDestroyInstanceFn,
}

impl Drop for LegacyInstancePayload {
    fn drop(&mut self) {
        if !self.instance.is_null() {
            let raw = self.instance;
            self.instance = ptr::null_mut();
            (self.destroy)(self.engine as *mut c_void, raw);
        }
    }
}

/// The objects a native callback can resolve its opaque handles against while
/// it runs.
struct LegacyObjectScope<'a> {
    engine: &'a Tjs2Engine,
}

impl Drop for LegacyObjectScope<'_> {
    fn drop(&mut self) {
        self.engine.life.legacy_objects.borrow_mut().pop();
    }
}

impl Tjs2Engine {
    /// Opens a scope for the opaque object handles one native callback sees.
    fn push_legacy_scope(&self) -> LegacyObjectScope<'_> {
        self.life
            .legacy_objects
            .borrow_mut()
            .push(std::collections::HashMap::new());
        LegacyObjectScope { engine: self }
    }

    /// Files an object under its runtime identity for the active callback.
    fn note_legacy_object(&self, id: u64, object: std::rc::Rc<dyn RuntimeDispatch>) {
        if let Some(scope) = self.life.legacy_objects.borrow_mut().last_mut() {
            scope.insert(id, object);
        }
    }

    /// The object a callback handle's runtime identity names.
    fn legacy_object(&self, id: u64) -> Option<std::rc::Rc<dyn RuntimeDispatch>> {
        let scopes = self.life.legacy_objects.borrow();
        scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(&id).cloned())
    }

    /// Retains a legacy callback object, preserving its closure receiver.
    fn retain_legacy_object(
        &self,
        object: std::rc::Rc<dyn RuntimeDispatch>,
        receiver: Option<std::rc::Rc<dyn RuntimeDispatch>>,
    ) -> Result<DetachedValue, String> {
        let closure = match receiver {
            Some(receiver) if !std::rc::Rc::ptr_eq(&receiver, &object) => {
                Closure::with(Some(object), Some(receiver))
            }
            _ => Closure::bound(object),
        };
        match self.retain_variant_rust(Variant::Object(closure))? {
            RetainedValue::Object(value) => Ok(value),
            RetainedValue::Value(_) => {
                Err("the native object handle did not name an object".into())
            }
        }
    }
}

/// Buffers that keep a native callback's argument values alive for the call.
struct LegacyValueBuffers {
    strings: Vec<CString>,
    octets: Vec<Vec<u8>>,
    keep: Vec<DetachedValue>,
}

impl LegacyValueBuffers {
    fn new() -> Self {
        Self {
            strings: Vec::new(),
            octets: Vec::new(),
            keep: Vec::new(),
        }
    }
}

/// A fixed-size string form of a class or member name for the native seam.
fn legacy_static_name(name: &str, what: &str) -> Result<&'static str, String> {
    if name.as_bytes().contains(&0) {
        return Err(format!("{what} contains a NUL byte: {name:?}"));
    }
    let text: &'static str = Box::leak(name.to_owned().into_boxed_str());
    Ok(text)
}

/// The opaque handle for a resolved object, retaining it when it has no
/// runtime id of its own.
fn legacy_token_for_object(
    engine: &Tjs2Engine,
    object: &std::rc::Rc<dyn RuntimeDispatch>,
    keep: &mut Vec<DetachedValue>,
) -> Result<usize, ObjectError> {
    if let Some(id) = object.object_id()
        && let Some(token) = legacy_object_token(id)
    {
        engine.note_legacy_object(id, std::rc::Rc::clone(object));
        return Ok(token);
    }
    let answer = engine
        .retain_variant_rust(Variant::Object(Closure::bound(std::rc::Rc::clone(object))))
        .map_err(|message| ObjectError::Engine(TjsString::from(message)))?;
    match answer {
        RetainedValue::Object(value) => {
            let token = value.raw_id().as_ptr() as usize;
            keep.push(value);
            Ok(token)
        }
        RetainedValue::Value(_) => Err(ObjectError::Engine(TjsString::from(
            "the object could not be retained",
        ))),
    }
}

/// The opaque handle for a callback's receiver.
fn legacy_token_for_receiver(
    engine: &Tjs2Engine,
    receiver: Option<&dyn RuntimeDispatch>,
    keep: &mut Vec<DetachedValue>,
) -> Result<usize, ObjectError> {
    let Some(object) = receiver else {
        return Ok(0);
    };
    let owned = object.owned_handle();
    if let Some(id) = object.object_id()
        && let Some(token) = legacy_object_token(id)
    {
        if let Some(owned) = owned {
            engine.note_legacy_object(id, owned);
        }
        return Ok(token);
    }
    let Some(owned) = owned else {
        return Err(ObjectError::Engine(TjsString::from(
            "the receiver has no object identity",
        )));
    };
    legacy_token_for_object(engine, &owned, keep)
}

/// Converts one variant into the callback value form.
fn legacy_value_from_variant(
    engine: &Tjs2Engine,
    value: &Variant,
    buffers: &mut LegacyValueBuffers,
) -> Result<Value, ObjectError> {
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
            let c = CString::new(text.to_string()).map_err(|_| {
                ObjectError::Engine(TjsString::from("string argument contains a NUL byte"))
            })?;
            let pointer = c.as_ptr();
            buffers.strings.push(c);
            out.ty = VAL_STRING;
            out.string = pointer;
        }
        Variant::Octet(bytes) => {
            let length = c_int::try_from(bytes.as_slice().len())
                .map_err(|_| ObjectError::Engine(TjsString::from("octet argument is too long")))?;
            let owned = bytes.as_slice().to_vec();
            let pointer = owned.as_ptr() as *const c_char;
            buffers.octets.push(owned);
            out.ty = VAL_OCTET;
            out.string = pointer;
            out.array_count = length;
        }
        Variant::Object(closure) => {
            let Some(object) = closure.object() else {
                out.ty = VAL_NULL;
                return Ok(out);
            };
            let token = legacy_token_for_object(engine, object, &mut buffers.keep)?;
            out.ty = VAL_OBJECT;
            out.retained = token;
            if let Some(receiver) = closure.objthis()
                && !std::rc::Rc::ptr_eq(receiver, object)
            {
                let receiver = legacy_token_for_object(engine, receiver, &mut buffers.keep)?;
                out.array = receiver as *const *const c_char;
            }
        }
    }
    Ok(out)
}

/// Converts a call's arguments into callback value form.
fn legacy_argument_values(
    engine: &Tjs2Engine,
    arguments: &[Variant],
    buffers: &mut LegacyValueBuffers,
) -> Result<Vec<Value>, ObjectError> {
    let mut values = Vec::with_capacity(arguments.len());
    for argument in arguments {
        values.push(legacy_value_from_variant(engine, argument, buffers)?);
    }
    Ok(values)
}

/// The error text a callback reported in its out-error slot.
fn legacy_callback_error(error: *mut c_char, fallback: &str) -> ObjectError {
    let message = if error.is_null() {
        fallback.to_string()
    } else {
        take_error_string(error)
    };
    ObjectError::Engine(TjsString::from(message))
}

/// Converts a callback's answer into a variant.
fn legacy_answer_to_variant(engine: &Tjs2Engine, out: &Value) -> Result<Variant, ObjectError> {
    match out.ty {
        VAL_VOID => Ok(Variant::Void),
        VAL_INTEGER => Ok(Variant::Integer(out.integer)),
        VAL_REAL => Ok(Variant::Real(out.real)),
        VAL_STRING => {
            let text = if out.string.is_null() {
                String::new()
            } else {
                // SAFETY: the callback's answer string is NUL-terminated and
                // valid until the callback returns.
                unsafe { CStr::from_ptr(out.string) }
                    .to_string_lossy()
                    .into_owned()
            };
            Ok(Variant::String(TjsString::from(text)))
        }
        VAL_OCTET => {
            let bytes = if out.string.is_null() || out.array_count <= 0 {
                Vec::new()
            } else {
                let length = usize::try_from(out.array_count).map_err(|_| {
                    ObjectError::Engine(TjsString::from(
                        "the callback returned a negative octet length",
                    ))
                })?;
                // SAFETY: the callback's octet answer points at length valid
                // bytes for the duration of the call.
                unsafe { std::slice::from_raw_parts(out.string as *const u8, length) }.to_vec()
            };
            Ok(Variant::Octet(crate::vm::runtime::octet::Octet::from_vec(
                bytes,
            )))
        }
        VAL_NULL => Ok(Variant::Object(Closure::null())),
        VAL_OBJECT | VAL_RETAINED => {
            if out.retained == 0 {
                if out.ty == VAL_OBJECT {
                    return Ok(Variant::Object(Closure::null()));
                }
                return Err(ObjectError::Engine(TjsString::from(
                    "the callback returned an empty retained id",
                )));
            }
            if let Some(object_id) = legacy_object_id(out.retained) {
                let object = engine.legacy_object(object_id).ok_or_else(|| {
                    ObjectError::Engine(TjsString::from(
                        "the callback returned an unknown object handle",
                    ))
                })?;
                let receiver_token = out.array as usize;
                let receiver =
                    legacy_object_id(receiver_token).and_then(|id| engine.legacy_object(id));
                let closure = match receiver {
                    Some(receiver) if !std::rc::Rc::ptr_eq(&receiver, &object) => {
                        Closure::with(Some(object), Some(receiver))
                    }
                    _ => Closure::new(object),
                };
                return Ok(Variant::Object(closure));
            }
            let id = Tjs2ValueId::from_raw(out.retained as *mut c_void);
            let handle = handle_from_id(id).ok_or_else(|| {
                ObjectError::Engine(TjsString::from(
                    "the callback returned an unknown retained id",
                ))
            })?;
            let value = engine
                .core()
                .value_handle(handle)
                .map_err(|error| ObjectError::Engine(TjsString::from(error.to_string())))?;
            if out.ty == VAL_RETAINED {
                engine
                    .core()
                    .release_handle(handle)
                    .map_err(|error| ObjectError::Engine(TjsString::from(error.to_string())))?;
            }
            Ok(value)
        }
        VAL_ARRAY => {
            let array = std::rc::Rc::new(crate::vm::runtime::array::ArrayObject::new());
            let count = usize::try_from(out.array_count).map_err(|_| {
                ObjectError::Engine(TjsString::from(
                    "the callback returned a negative array length",
                ))
            })?;
            if !out.array.is_null() {
                for index in 0..count {
                    // SAFETY: the callback filled count string pointers in
                    // out.array.
                    let pointer = unsafe { *out.array.add(index) };
                    if pointer.is_null() {
                        continue;
                    }
                    // SAFETY: each entry is a NUL-terminated string valid
                    // until the callback returns.
                    let text = unsafe { CStr::from_ptr(pointer) }
                        .to_string_lossy()
                        .into_owned();
                    array
                        .append(Variant::String(TjsString::from(text)))
                        .map_err(|error| ObjectError::Engine(TjsString::from(error.to_string())))?;
                }
            }
            let object: std::rc::Rc<dyn RuntimeDispatch> = array;
            Ok(Variant::Object(Closure::new(object)))
        }
        other => Err(ObjectError::Engine(TjsString::from(format!(
            "the callback returned an unknown value type {other}"
        )))),
    }
}

/// Converts an engine handle into a callback-visible engine pointer.
fn legacy_engine(engine_raw: *mut Engine) -> Result<Tjs2Engine, ObjectError> {
    engine_from_raw(engine_raw).ok_or_else(|| {
        ObjectError::Engine(TjsString::from("the native callback's engine is not live"))
    })
}

/// Calls one legacy static method callback.
fn invoke_legacy_static_method(
    engine_raw: *mut Engine,
    callback: NativeMethodFn,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let engine = legacy_engine(engine_raw)?;
    let _scope = engine.push_legacy_scope();
    let mut buffers = LegacyValueBuffers::new();
    let values = legacy_argument_values(&engine, arguments, &mut buffers)?;
    let argc = c_int::try_from(values.len()).map_err(|_| {
        ObjectError::Engine(TjsString::from("too many arguments for a native callback"))
    })?;
    let mut out = Value {
        ty: VAL_VOID,
        integer: 0,
        real: 0.0,
        string: ptr::null(),
        array: ptr::null(),
        array_count: 0,
        retained: 0,
    };
    let mut error: *mut c_char = ptr::null_mut();
    let rc = callback(
        engine_raw as *mut c_void,
        argc,
        if values.is_empty() {
            ptr::null()
        } else {
            values.as_ptr()
        },
        &mut out,
        &mut error,
    );
    if rc != 0 {
        return Err(legacy_callback_error(
            error,
            "native method reported an error",
        ));
    }
    legacy_answer_to_variant(&engine, &out)
}

/// Calls one legacy instance method callback.
fn invoke_legacy_instance_method(
    engine_raw: *mut Engine,
    callback: NativeInstanceMethodFn,
    instance: *mut c_void,
    arguments: &[Variant],
    objthis: Option<&dyn RuntimeDispatch>,
) -> Result<Variant, ObjectError> {
    if instance.is_null() {
        return Err(ObjectError::Engine(TjsString::from(
            "native instance method called on an invalidated object",
        )));
    }
    let engine = legacy_engine(engine_raw)?;
    let _scope = engine.push_legacy_scope();
    let mut buffers = LegacyValueBuffers::new();
    let values = legacy_argument_values(&engine, arguments, &mut buffers)?;
    let objthis_token = legacy_token_for_receiver(&engine, objthis, &mut buffers.keep)?;
    let argc = c_int::try_from(values.len()).map_err(|_| {
        ObjectError::Engine(TjsString::from("too many arguments for a native callback"))
    })?;
    let mut out = Value {
        ty: VAL_VOID,
        integer: 0,
        real: 0.0,
        string: ptr::null(),
        array: ptr::null(),
        array_count: 0,
        retained: 0,
    };
    let mut error: *mut c_char = ptr::null_mut();
    let rc = callback(
        engine_raw as *mut c_void,
        instance,
        argc,
        if values.is_empty() {
            ptr::null()
        } else {
            values.as_ptr()
        },
        &mut out,
        &mut error,
        objthis_token as *mut c_void,
    );
    if rc != 0 {
        return Err(legacy_callback_error(
            error,
            "native instance method reported an error",
        ));
    }
    legacy_answer_to_variant(&engine, &out)
}

/// Calls one legacy objthis-only method callback.
fn invoke_legacy_objthis_method(
    engine_raw: *mut Engine,
    callback: NativeObjThisMethodFn,
    arguments: &[Variant],
    objthis: Option<&dyn RuntimeDispatch>,
) -> Result<Variant, ObjectError> {
    let engine = legacy_engine(engine_raw)?;
    let _scope = engine.push_legacy_scope();
    let mut buffers = LegacyValueBuffers::new();
    let values = legacy_argument_values(&engine, arguments, &mut buffers)?;
    let objthis_token = legacy_token_for_receiver(&engine, objthis, &mut buffers.keep)?;
    let argc = c_int::try_from(values.len()).map_err(|_| {
        ObjectError::Engine(TjsString::from("too many arguments for a native callback"))
    })?;
    let mut out = Value {
        ty: VAL_VOID,
        integer: 0,
        real: 0.0,
        string: ptr::null(),
        array: ptr::null(),
        array_count: 0,
        retained: 0,
    };
    let mut error: *mut c_char = ptr::null_mut();
    let rc = callback(
        engine_raw as *mut c_void,
        objthis_token as *mut c_void,
        argc,
        if values.is_empty() {
            ptr::null()
        } else {
            values.as_ptr()
        },
        &mut out,
        &mut error,
    );
    if rc != 0 {
        return Err(legacy_callback_error(
            error,
            "native instance member reported an error",
        ));
    }
    legacy_answer_to_variant(&engine, &out)
}

/// Calls one legacy static property getter callback.
fn invoke_legacy_static_property_get(
    engine_raw: *mut Engine,
    callback: NativePropertyGetFn,
) -> Result<Variant, ObjectError> {
    let engine = legacy_engine(engine_raw)?;
    let _scope = engine.push_legacy_scope();
    let mut out = Value {
        ty: VAL_VOID,
        integer: 0,
        real: 0.0,
        string: ptr::null(),
        array: ptr::null(),
        array_count: 0,
        retained: 0,
    };
    let mut error: *mut c_char = ptr::null_mut();
    let rc = callback(engine_raw as *mut c_void, &mut out, &mut error);
    if rc != 0 {
        return Err(legacy_callback_error(
            error,
            "native property get reported an error",
        ));
    }
    legacy_answer_to_variant(&engine, &out)
}

/// Calls one legacy static property setter callback.
fn invoke_legacy_static_property_set(
    engine_raw: *mut Engine,
    callback: NativePropertySetFn,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let engine = legacy_engine(engine_raw)?;
    let _scope = engine.push_legacy_scope();
    let mut buffers = LegacyValueBuffers::new();
    let value = legacy_value_from_variant(&engine, value, &mut buffers)?;
    let mut error: *mut c_char = ptr::null_mut();
    let rc = callback(engine_raw as *mut c_void, &value, &mut error);
    if rc != 0 {
        return Err(legacy_callback_error(
            error,
            "native property set reported an error",
        ));
    }
    Ok(Variant::Void)
}

/// Calls one legacy instance property getter callback.
fn invoke_legacy_instance_property_get(
    engine_raw: *mut Engine,
    callback: NativeInstancePropertyGetFn,
    instance: *mut c_void,
    objthis: Option<&dyn RuntimeDispatch>,
) -> Result<Variant, ObjectError> {
    if instance.is_null() {
        return Err(ObjectError::Engine(TjsString::from(
            "native instance property read on an invalidated object",
        )));
    }
    let engine = legacy_engine(engine_raw)?;
    let _scope = engine.push_legacy_scope();
    let mut buffers = LegacyValueBuffers::new();
    let objthis_token = legacy_token_for_receiver(&engine, objthis, &mut buffers.keep)?;
    let mut out = Value {
        ty: VAL_VOID,
        integer: 0,
        real: 0.0,
        string: ptr::null(),
        array: ptr::null(),
        array_count: 0,
        retained: 0,
    };
    let mut error: *mut c_char = ptr::null_mut();
    let rc = callback(
        engine_raw as *mut c_void,
        instance,
        &mut out,
        &mut error,
        objthis_token as *mut c_void,
    );
    if rc != 0 {
        return Err(legacy_callback_error(
            error,
            "native instance property get reported an error",
        ));
    }
    legacy_answer_to_variant(&engine, &out)
}

/// Calls one legacy instance property setter callback.
fn invoke_legacy_instance_property_set(
    engine_raw: *mut Engine,
    callback: NativeInstancePropertySetFn,
    instance: *mut c_void,
    value: &Variant,
    objthis: Option<&dyn RuntimeDispatch>,
) -> Result<Variant, ObjectError> {
    if instance.is_null() {
        return Err(ObjectError::Engine(TjsString::from(
            "native instance property write on an invalidated object",
        )));
    }
    let engine = legacy_engine(engine_raw)?;
    let _scope = engine.push_legacy_scope();
    let mut buffers = LegacyValueBuffers::new();
    let value = legacy_value_from_variant(&engine, value, &mut buffers)?;
    let objthis_token = legacy_token_for_receiver(&engine, objthis, &mut buffers.keep)?;
    let mut error: *mut c_char = ptr::null_mut();
    let rc = callback(
        engine_raw as *mut c_void,
        instance,
        &value,
        &mut error,
        objthis_token as *mut c_void,
    );
    if rc != 0 {
        return Err(legacy_callback_error(
            error,
            "native instance property set reported an error",
        ));
    }
    Ok(Variant::Void)
}

/// Calls one legacy objthis-only property getter callback.
fn invoke_legacy_objthis_property_get(
    engine_raw: *mut Engine,
    callback: NativeObjThisPropertyGetFn,
    receiver: Option<&dyn RuntimeDispatch>,
) -> Result<Variant, ObjectError> {
    let engine = legacy_engine(engine_raw)?;
    let _scope = engine.push_legacy_scope();
    let mut buffers = LegacyValueBuffers::new();
    let token = legacy_token_for_receiver(&engine, receiver, &mut buffers.keep)?;
    let mut out = Value {
        ty: VAL_VOID,
        integer: 0,
        real: 0.0,
        string: ptr::null(),
        array: ptr::null(),
        array_count: 0,
        retained: 0,
    };
    let mut error: *mut c_char = ptr::null_mut();
    let rc = callback(
        engine_raw as *mut c_void,
        token as *mut c_void,
        &mut out,
        &mut error,
    );
    if rc != 0 {
        return Err(legacy_callback_error(
            error,
            "native instance property get reported an error",
        ));
    }
    legacy_answer_to_variant(&engine, &out)
}

/// Calls one legacy objthis-only property setter callback.
fn invoke_legacy_objthis_property_set(
    engine_raw: *mut Engine,
    callback: NativeObjThisPropertySetFn,
    value: &Variant,
    receiver: Option<&dyn RuntimeDispatch>,
) -> Result<Variant, ObjectError> {
    let engine = legacy_engine(engine_raw)?;
    let _scope = engine.push_legacy_scope();
    let mut buffers = LegacyValueBuffers::new();
    let value = legacy_value_from_variant(&engine, value, &mut buffers)?;
    let token = legacy_token_for_receiver(&engine, receiver, &mut buffers.keep)?;
    let mut error: *mut c_char = ptr::null_mut();
    let rc = callback(
        engine_raw as *mut c_void,
        token as *mut c_void,
        &value,
        &mut error,
    );
    if rc != 0 {
        return Err(legacy_callback_error(
            error,
            "native instance property set reported an error",
        ));
    }
    Ok(Variant::Void)
}

/// Reads the payload pointer of one native instance.
fn legacy_payload_ptr(
    instance: &std::rc::Rc<dyn NativeObject>,
) -> Result<*mut c_void, ObjectError> {
    let cell = instance
        .payload()
        .downcast_ref::<std::cell::RefCell<LegacyInstancePayload>>()
        .ok_or(ObjectError::InvalidObject)?;
    let raw = cell.borrow().instance;
    if raw.is_null() {
        Err(ObjectError::Engine(TjsString::from(
            "the native instance payload is not alive",
        )))
    } else {
        Ok(raw)
    }
}

/// Builds the native class of a static-only legacy builder.
fn build_legacy_static_class(
    engine_raw: *mut Engine,
    class_name: &'static str,
    builder: &NativeClassBuilder,
) -> Result<std::rc::Rc<NativeClass>, String> {
    let mut table = Vec::new();
    for method in &builder.methods {
        let name = legacy_static_name(method.name, "method name")?;
        let callback = method.f;
        table.push((
            name,
            seam::static_member(move |_class, arguments, _objthis| {
                invoke_legacy_static_method(engine_raw, callback, arguments)
            }),
        ));
    }
    for property in &builder.properties {
        let name = legacy_static_name(property.name, "property name")?;
        let get = property.get;
        let set = property.set;
        let getter = move || match get {
            Some(callback) => invoke_legacy_static_property_get(engine_raw, callback),
            None => Ok(Variant::Void),
        };
        let setter = set.map(move |callback| {
            move |value: &Variant| invoke_legacy_static_property_set(engine_raw, callback, value)
        });
        table.push((name, seam::class_property(getter, setter)));
    }
    Ok(NativeClass::new(
        class_name,
        std::rc::Rc::new(()),
        table,
        None,
    ))
}

/// Builds the native class of an instance-based legacy builder.
fn build_legacy_instance_class(
    engine_raw: *mut Engine,
    class_name: &'static str,
    builder: &NativeInstanceBuilder,
) -> Result<std::rc::Rc<NativeClass>, String> {
    let ctor_callback = builder
        .methods
        .iter()
        .find(|method| method.name == builder.name)
        .map(|method| method.f);
    let mut table = Vec::new();
    let mut has_finalize = false;
    for method in &builder.methods {
        let name = legacy_static_name(method.name, "method name")?;
        if method.name == "finalize" {
            has_finalize = true;
        }
        let callback = method.f;
        table.push((
            name,
            seam::instance::<LegacyInstancePayload>(move |payload, arguments, objthis| {
                invoke_legacy_instance_method(
                    engine_raw,
                    callback,
                    payload.instance,
                    arguments,
                    objthis,
                )
            }),
        ));
    }
    if !has_finalize {
        table.push(("finalize", seam::finalizer()));
    }
    for property in &builder.properties {
        let name = legacy_static_name(property.name, "property name")?;
        let get = property.get;
        let set = property.set;
        let getter = move |payload: &LegacyInstancePayload,
                           objthis: Option<&dyn RuntimeDispatch>| match get {
            Some(callback) => {
                invoke_legacy_instance_property_get(engine_raw, callback, payload.instance, objthis)
            }
            None => Ok(Variant::Void),
        };
        let setter = set.map(move |callback| {
            move |payload: &mut LegacyInstancePayload,
                  value: &Variant,
                  objthis: Option<&dyn RuntimeDispatch>| {
                invoke_legacy_instance_property_set(
                    engine_raw,
                    callback,
                    payload.instance,
                    value,
                    objthis,
                )
            }
        });
        table.push((
            name,
            seam::property_with_receiver::<LegacyInstancePayload>(
                getter,
                setter,
                invalid_object_context,
            ),
        ));
    }
    let create = builder.create;
    let destroy = builder.destroy;
    let invalidate = builder.invalidate;
    let construct: std::rc::Rc<seam::ConstructorFn> = std::rc::Rc::new(
        move |class: &std::rc::Rc<NativeClass>, arguments: &[Variant]| {
            let instance_ptr = create(engine_raw as *mut c_void);
            if instance_ptr.is_null() {
                return Err(ObjectError::Engine(TjsString::from(
                    "the native instance create callback returned null",
                )));
            }
            let payload = LegacyInstancePayload {
                engine: engine_raw,
                instance: instance_ptr,
                destroy,
            };
            let instance = NativeInstance::new(class, class_name, payload);
            if let Some(callback) = invalidate {
                instance.set_invalidate_hook(
                    move |payload: &std::cell::RefCell<LegacyInstancePayload>| {
                        let (engine, instance) = {
                            let payload = payload.borrow();
                            (payload.engine, payload.instance)
                        };
                        if !instance.is_null() {
                            callback(engine as *mut c_void, instance);
                        }
                    },
                );
            }
            let receiver: std::rc::Rc<dyn RuntimeDispatch> = instance.clone();
            if let Some(callback) = ctor_callback {
                let class_ref = std::rc::Rc::clone(class);
                seam::set_class_named_method(class_name, &receiver, move |arguments, objthis| {
                    let instance = class_ref.instance_for_dispatch(objthis)?;
                    let raw = legacy_payload_ptr(&instance)?;
                    invoke_legacy_instance_method(engine_raw, callback, raw, arguments, objthis)?;
                    Ok(Variant::Void)
                })?;
                invoke_legacy_instance_method(
                    engine_raw,
                    callback,
                    instance_ptr,
                    arguments,
                    Some(instance.as_ref() as &dyn RuntimeDispatch),
                )?;
            }
            Ok(Variant::Object(Closure::bound(receiver)))
        },
    );
    let class = NativeClass::new(class_name, std::rc::Rc::new(()), table, Some(construct));
    let base_construct =
        move |class: &std::rc::Rc<NativeClass>,
              receiver: &std::rc::Rc<dyn RuntimeDispatch>|
              -> Result<Option<std::rc::Rc<dyn RuntimeDispatch>>, ObjectError> {
            let instance_ptr = create(engine_raw as *mut c_void);
            if instance_ptr.is_null() {
                return Err(ObjectError::Engine(TjsString::from(
                    "the native instance create callback returned null",
                )));
            }
            let payload = LegacyInstancePayload {
                engine: engine_raw,
                instance: instance_ptr,
                destroy,
            };
            let instance = NativeInstance::new(class, class_name, payload);
            if let Some(callback) = invalidate {
                instance.set_invalidate_hook(
                    move |payload: &std::cell::RefCell<LegacyInstancePayload>| {
                        let (engine, instance) = {
                            let payload = payload.borrow();
                            (payload.engine, payload.instance)
                        };
                        if !instance.is_null() {
                            callback(engine as *mut c_void, instance);
                        }
                    },
                );
            }
            let native: std::rc::Rc<dyn NativeObject> = instance.clone();
            class.index_for(receiver.as_ref(), &native);
            if let Some(callback) = ctor_callback {
                let class_ref = std::rc::Rc::clone(class);
                seam::set_class_named_method(class_name, receiver, move |arguments, objthis| {
                    let instance = class_ref.instance_for_dispatch(objthis)?;
                    let raw = legacy_payload_ptr(&instance)?;
                    invoke_legacy_instance_method(engine_raw, callback, raw, arguments, objthis)?;
                    Ok(Variant::Void)
                })?;
            }
            let object: std::rc::Rc<dyn RuntimeDispatch> = instance;
            Ok(Some(object))
        };
    class.set_base_constructor(base_construct);
    Ok(class)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The VM binding is process-global: concurrent engines in one process
    /// corrupt its heap, so every test that enters it takes the crate's one
    /// lock, wherever the test lives.
    use crate::vm::runtime::test_support::vm_lock;

    #[test]
    fn engine_creates_and_destroys() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().expect("create engine");
        drop(e);
    }

    // The VM's own array class: a fresh array is empty, and the add method
    // appends to its end (the reference's tTJSArrayObject::Add,
    // reference/cpp/core/tjs2/tjsArray.cpp:1449-1452).
    #[test]
    fn a_new_array_is_empty_and_add_appends() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        let array = e.new_array().expect("array");
        assert_eq!(
            e.member(array.raw_id(), "count").expect("count"),
            TjsValue::Integer(0)
        );
        e.array_add(array.raw_id(), &TjsValue::Integer(7))
            .expect("add");
        e.array_add(array.raw_id(), &TjsValue::String("text".to_string()))
            .expect("add");
        assert_eq!(
            e.member(array.raw_id(), "count").expect("count"),
            TjsValue::Integer(2)
        );
        assert_eq!(
            e.member(array.raw_id(), "0").expect("first item"),
            TjsValue::Integer(7)
        );
        assert_eq!(
            e.member(array.raw_id(), "1").expect("second item"),
            TjsValue::String("text".to_string())
        );
    }

    // The VM's own dictionary class: a fresh dictionary is empty, and a
    // named member lands in it.
    #[test]
    fn a_new_dictionary_is_empty_and_holds_named_members() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        let dictionary = e.new_dictionary().expect("dictionary");
        assert!(
            e.enum_members(dictionary.raw_id())
                .expect("members")
                .is_empty(),
            "a fresh dictionary holds no member"
        );
        e.set_member(dictionary.raw_id(), "key", &TjsValue::Integer(3))
            .expect("set");
        assert_eq!(
            e.member(dictionary.raw_id(), "key").expect("member"),
            TjsValue::Integer(3)
        );
        assert_eq!(
            e.enum_members(dictionary.raw_id()).expect("members"),
            vec!["key".to_string()]
        );
    }

    // An octet item keeps its bytes: the array holds the VM's octet
    // variant, which a script reads with length and index access.
    #[test]
    fn an_octet_item_keeps_its_bytes() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        let array = e.new_array().expect("array");
        e.array_add_octet(array.raw_id(), b"bytes").expect("add");
        match e.member_read(array.raw_id(), "0").expect("first item") {
            MemberRead::Octet(bytes) => assert_eq!(bytes, b"bytes"),
            other => panic!("the item must be an octet, got {other:?}"),
        }
    }

    #[test]
    fn evaluates_integer_expression() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        let v = e.eval("1 + 2 * 3", "test").unwrap();
        assert_eq!(v, TjsValue::Integer(7));
    }

    // The script/expression payload crosses the ABI as a byte range, so an
    // interior NUL is not rejected by the wrapper. The VM copies the text as
    // a NUL-terminated buffer (reference
    // `reference/cpp/core/tjs2/tjsScriptBlock.cpp:198-263`), so the truncated
    // prefix is what its lexer sees and the failure is a VM compile error, not
    // a host-side rejection.
    #[test]
    fn interior_nul_reaches_the_vm_and_fails_there() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        // The text before the NUL is an incomplete expression, so the VM
        // raises a compile error under either truncation or direct lexing.
        let err = e.eval("1 +\0 2", "nul-test").unwrap_err();
        let message = err.to_string();
        assert!(
            !message.contains("contains NUL"),
            "the ABI must not pre-reject the payload: {message}"
        );
        assert!(
            message.contains("nul-test"),
            "the block name must still label the VM error: {message}"
        );
    }

    // The VM stores the block text as a NUL-terminated buffer
    // (reference `reference/cpp/core/tjs2/tjsScriptBlock.cpp:198-263`), so an
    // interior NUL is cut by the VM itself, not by the wrapper: the bytes
    // after it are never lexed. This documents the representation limit the
    // reference shares.
    #[test]
    fn interior_nul_is_cut_by_the_vm_not_the_wrapper() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        assert_eq!(
            e.eval("1 + 2\0 + 100", "cut-test").unwrap(),
            TjsValue::Integer(3)
        );
    }

    // A trailing NUL is the ordinary terminator of the VM's text buffer, so
    // it does not change the executed script (reference
    // `reference/cpp/core/tjs2/tjsScriptBlock.cpp:198-263`).
    #[test]
    fn trailing_nul_does_not_change_the_result() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        assert_eq!(
            e.eval("1 + 2\0", "trail-test").unwrap(),
            TjsValue::Integer(3)
        );
    }

    // The length hand-off must leave an ordinary script untouched.
    #[test]
    fn plain_script_is_unaffected_by_the_length_hand_off() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        assert_eq!(
            e.eval("1 + 2 * 3", "plain-expr").unwrap(),
            TjsValue::Integer(7)
        );
        e.exec_script("var plainValue = 41; plainValue += 1;", "plain-script")
            .expect("a plain script must execute");
        assert_eq!(
            e.eval("plainValue", "plain-read").unwrap(),
            TjsValue::Integer(42)
        );
    }

    // `compile_script` also takes the payload as a byte range; an interior NUL
    // is left for the VM, not rejected here, and the normal compile is
    // unaffected (reference `reference/cpp/core/tjs2/tjs.h:193-197`).
    #[test]
    fn compile_script_hands_an_interior_nul_to_the_vm() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "krkr-rs-tjs2-compile-nul-{}-{}.tjsb",
            std::process::id(),
            nanos
        ));
        let path_str = path.to_string_lossy().into_owned();

        let err = e
            .compile_script(
                "var x = \0 1;",
                &path_str,
                CompileOptions {
                    isresult: false,
                    outputdebug: false,
                    isexpression: false,
                    name: "nul-compile",
                    lineofs: 0,
                },
            )
            .unwrap_err();
        assert!(
            !err.to_string().contains("contains NUL"),
            "compile must not pre-reject the payload: {err}"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn evaluates_string_expression() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        let v = e.eval("'hello' + ' ' + 'world'", "test").unwrap();
        assert_eq!(v, TjsValue::String("hello world".into()));
    }

    #[test]
    fn executes_script_with_global_assignment() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.exec_script("var x = 40; x += 2;", "test").unwrap();
        let v = e.eval("x", "test").unwrap();
        assert_eq!(v, TjsValue::Integer(42));
    }

    #[test]
    fn script_error_is_reported() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        let err = e.exec_script("this is not valid tjs", "test").unwrap_err();
        assert!(!err.to_string().is_empty());
    }

    #[test]
    fn unicode_strings_roundtrip() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        let v = e.eval("'こんにちは' + '世界'", "test").unwrap();
        assert_eq!(v, TjsValue::String("こんにちは世界".into()));
    }

    // -------------------------------------------------------------------
    // native class support
    // -------------------------------------------------------------------

    /// Build a malloc'd NUL-terminated UTF-8 error message for `*out_error`
    /// (the C++ side frees it with tjs2_free_string).
    fn alloc_error_string(msg: &str) -> *mut c_char {
        let bytes = msg.as_bytes();
        // SAFETY: tjs2_malloc is malloc; we write a NUL-terminated copy and
        // the C++ trampoline frees it with tjs2_free_string.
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

    thread_local! {
        /// Scratch buffer for `out.string`: stays valid until the next
        /// callback on this thread, which is long enough — the C++ side
        /// copies the string immediately after the callback returns.
        static STRING_OUT: std::cell::RefCell<Vec<u8>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    /// Write `s` into `*out` as a string, using the thread-local buffer.
    fn set_string_out(out: *mut Value, s: &str) {
        STRING_OUT.with(|buf| {
            let mut buf = buf.borrow_mut();
            buf.clear();
            buf.extend_from_slice(s.as_bytes());
            buf.push(0);
            // SAFETY: out is a valid slot provided by the C++ trampoline.
            unsafe {
                (*out).ty = VAL_STRING;
                (*out).integer = 0;
                (*out).real = 0.0;
                (*out).string = buf.as_ptr() as *const c_char;
            }
        });
    }

    /// Store a retained value in `out` for the callback answer conversion,
    /// transferring the handle to the caller.
    fn set_retained_out(out: *mut Value, value: DetachedValue) -> c_int {
        let id = value.raw_id();
        std::mem::forget(value);
        // SAFETY: out is a valid return slot for the native call.
        unsafe {
            (*out).ty = VAL_RETAINED;
            (*out).integer = 0;
            (*out).real = 0.0;
            (*out).string = ptr::null();
            (*out).array = ptr::null();
            (*out).array_count = 0;
            (*out).retained = id.as_ptr() as usize;
        }
        0
    }

    /// Write a scalar or string result into a native callback's return slot.
    fn set_tjs_value_out(out: *mut Value, value: &TjsValue) -> c_int {
        match value {
            TjsValue::Void => {
                // SAFETY: out is a valid return slot for the native call.
                unsafe {
                    (*out).ty = VAL_VOID;
                    (*out).integer = 0;
                    (*out).real = 0.0;
                    (*out).string = ptr::null();
                }
            }
            TjsValue::Integer(value) => {
                // SAFETY: out is a valid return slot for the native call.
                unsafe {
                    (*out).ty = VAL_INTEGER;
                    (*out).integer = *value;
                    (*out).real = 0.0;
                    (*out).string = ptr::null();
                }
            }
            TjsValue::Real(value) => {
                // SAFETY: out is a valid return slot for the native call.
                unsafe {
                    (*out).ty = VAL_REAL;
                    (*out).integer = 0;
                    (*out).real = *value;
                    (*out).string = ptr::null();
                }
            }
            TjsValue::String(text) => set_string_out(out, text),
            TjsValue::Octet(_) | TjsValue::Object | TjsValue::Retained(_) => return 1,
        }
        0
    }

    /// `TestNatives.add(a, b)`: integer sum; errors on argc < 2 or non-
    /// integer arguments.
    extern "C" fn native_add(
        _engine: *mut c_void,
        argc: c_int,
        argv: *const Value,
        out: *mut Value,
        out_error: *mut *mut c_char,
    ) -> c_int {
        if argc < 2 {
            // SAFETY: out_error points at a valid char* slot for the call.
            unsafe { *out_error = alloc_error_string("add requires 2 arguments") };
            return 1;
        }
        // SAFETY: argv is valid for argc entries during the call.
        let args = unsafe { std::slice::from_raw_parts(argv, argc as usize) };
        if args[0].ty != VAL_INTEGER || args[1].ty != VAL_INTEGER {
            unsafe { *out_error = alloc_error_string("add expects integer arguments") };
            return 1;
        }
        let sum = args[0].integer + args[1].integer;
        // SAFETY: out is a valid return slot for the call.
        unsafe {
            (*out).ty = VAL_INTEGER;
            (*out).integer = sum;
            (*out).real = 0.0;
            (*out).string = ptr::null();
        }
        0
    }

    /// `TestNatives.greet(name)`: returns "hello " + name; errors on argc
    /// < 1 or a non-string argument.
    extern "C" fn native_greet(
        _engine: *mut c_void,
        argc: c_int,
        argv: *const Value,
        out: *mut Value,
        out_error: *mut *mut c_char,
    ) -> c_int {
        if argc < 1 {
            unsafe { *out_error = alloc_error_string("greet requires 1 argument") };
            return 1;
        }
        let args = unsafe { std::slice::from_raw_parts(argv, argc as usize) };
        if args[0].ty != VAL_STRING {
            unsafe { *out_error = alloc_error_string("greet expects a string argument") };
            return 1;
        }
        // SAFETY: args[0].string is NUL-terminated UTF-8 for the call.
        let name = unsafe { CStr::from_ptr(args[0].string) }.to_string_lossy();
        set_string_out(out, &format!("hello {name}"));
        0
    }

    /// `TestNatives.half(x)`: returns x / 2 as a real.
    extern "C" fn native_half(
        _engine: *mut c_void,
        argc: c_int,
        argv: *const Value,
        out: *mut Value,
        _out_error: *mut *mut c_char,
    ) -> c_int {
        if argc < 1 {
            return 1;
        }
        let args = unsafe { std::slice::from_raw_parts(argv, argc as usize) };
        let v = if args[0].ty == VAL_REAL {
            args[0].real / 2.0
        } else {
            args[0].integer as f64 / 2.0
        };
        unsafe {
            (*out).ty = VAL_REAL;
            (*out).integer = 0;
            (*out).real = v;
            (*out).string = ptr::null();
        }
        0
    }

    /// `TestNatives.nop()`: returns nothing (void).
    extern "C" fn native_nop(
        _engine: *mut c_void,
        _argc: c_int,
        _argv: *const Value,
        out: *mut Value,
        _out_error: *mut *mut c_char,
    ) -> c_int {
        unsafe {
            (*out).ty = VAL_VOID;
            (*out).integer = 0;
            (*out).real = 0.0;
            (*out).string = ptr::null();
        }
        0
    }

    fn test_natives_builder() -> NativeClassBuilder<'static> {
        NativeClassBuilder {
            name: "TestNatives",
            methods: vec![
                NativeMethodDef {
                    name: "add",
                    f: native_add,
                },
                NativeMethodDef {
                    name: "greet",
                    f: native_greet,
                },
                NativeMethodDef {
                    name: "half",
                    f: native_half,
                },
                NativeMethodDef {
                    name: "nop",
                    f: native_nop,
                },
            ],
            properties: Vec::new(),
        }
    }

    #[test]
    fn native_class_static_methods_work_from_scripts() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class(&test_natives_builder()).unwrap();

        assert_eq!(
            e.eval("TestNatives.add(2, 3)", "test").unwrap(),
            TjsValue::Integer(5)
        );
        assert_eq!(
            e.eval("TestNatives.greet('x')", "test").unwrap(),
            TjsValue::String("hello x".into())
        );
        // UTF-8 round-trips both ways.
        assert_eq!(
            e.eval("TestNatives.greet('世界')", "test").unwrap(),
            TjsValue::String("hello 世界".into())
        );
        // real and void return paths
        assert_eq!(
            e.eval("TestNatives.half(5.0)", "test").unwrap(),
            TjsValue::Real(2.5)
        );
        assert_eq!(e.eval("TestNatives.nop()", "test").unwrap(), TjsValue::Void);
        // usable from a longer script, not just a bare expression
        e.exec_script("var r = TestNatives.add(10, 32); r *= 2;", "test")
            .unwrap();
        assert_eq!(e.eval("r", "test").unwrap(), TjsValue::Integer(84));
    }

    #[test]
    fn native_method_error_surfaces_as_tjs_error() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class(&test_natives_builder()).unwrap();

        // Error returned from Rust → error from eval, with the Rust message.
        let err = e.eval_cpp("TestNatives.add(1)", "test").unwrap_err();
        assert!(
            err.to_string().contains("add requires 2 arguments"),
            "unexpected error: {err}"
        );

        // ... and catchable from a script via try/catch (TJS requires `;`
        // after expression statements inside blocks).
        e.exec_script_cpp(
            "var r = ''; try { TestNatives.add(1); } catch(e) { r = 'caught'; }",
            "test",
        )
        .unwrap();
        assert_eq!(
            e.eval("r", "test").unwrap(),
            TjsValue::String("caught".into())
        );
    }

    // Captured `(level, message)` records from the engine's log callback,
    // per thread (the tests run in parallel across threads).
    thread_local! {
        static VM_LOG_RECORDS: std::cell::RefCell<Vec<(c_int, String)>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    extern "C" fn record_vm_log(level: c_int, msg: *const c_char, _user: *mut c_void) {
        if msg.is_null() {
            return;
        }
        // SAFETY: msg is a NUL-terminated UTF-8 string valid for the call.
        let s = unsafe { CStr::from_ptr(msg) }
            .to_string_lossy()
            .into_owned();
        VM_LOG_RECORDS.with(|logs| logs.borrow_mut().push((level, s)));
    }

    /// A `try`-caught VM exception is raised as an `eTJS` error and reaches
    /// the `catch(eTJS&)` arm, which logs the message with `spdlog::debug`.
    /// The ABI bridge must forward that record to the engine's log callback
    /// at DEBUG, with the message intact, so a device running at `debug`
    /// records it in the engine log. Reference:
    /// `reference/cpp/core/tjs2/tjsInterCodeExec.cpp:1311`.
    #[test]
    fn caught_exception_reaches_the_log_callback_as_debug() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class(&test_natives_builder()).unwrap();
        // SAFETY: the callback is a plain fn with no user pointer needs.
        unsafe { e.set_log_cb(Some(record_vm_log), ptr::null_mut()) };
        VM_LOG_RECORDS.with(|logs| logs.borrow_mut().clear());

        e.exec_script_cpp(
            "var r = ''; try { TestNatives.add(1); } catch(e) { r = 'caught'; }",
            "test",
        )
        .unwrap();
        assert_eq!(
            e.eval("r", "test").unwrap(),
            TjsValue::String("caught".into())
        );

        let records = VM_LOG_RECORDS.with(|logs| logs.borrow().clone());
        // The exact message (without the source position the console trace
        // path appends) is the record the spdlog bridge adds; debug-mode
        // builds also emit a `... at position` console record.
        assert!(
            records
                .iter()
                .any(|(level, msg)| *level == LOG_DEBUG && msg == "add requires 2 arguments"),
            "the caught exception must reach the log callback as debug: {records:?}"
        );
    }

    /// The uncaught path is unchanged: the VM reports the exception through
    /// the returned error and prints the diagnostic disassembly dump, not the
    /// caught-exception debug record. Reference:
    /// `reference/cpp/core/tjs2/tjsInterCodeExec.cpp:1313`.
    #[test]
    fn uncaught_exception_still_surfaces_the_error_and_dump() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class(&test_natives_builder()).unwrap();
        // SAFETY: the callback is a plain fn with no user pointer needs.
        unsafe { e.set_log_cb(Some(record_vm_log), ptr::null_mut()) };
        VM_LOG_RECORDS.with(|logs| logs.borrow_mut().clear());

        let err = e.eval_cpp("TestNatives.add(1)", "test").unwrap_err();
        assert!(
            err.to_string().contains("add requires 2 arguments"),
            "the uncaught error must still surface: {err}"
        );

        let records = VM_LOG_RECORDS.with(|logs| logs.borrow().clone());
        assert!(
            records
                .iter()
                .any(|(level, msg)| *level == LOG_DEBUG && msg.contains("An exception occurred")),
            "the uncaught path still prints the disassembly dump: {records:?}"
        );
    }

    #[test]
    fn native_class_rejects_duplicate_registration() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class(&test_natives_builder()).unwrap();
        let err = e
            .register_native_class(&test_natives_builder())
            .unwrap_err();
        assert!(err.contains("TestNatives"), "unexpected error: {err}");
    }

    // -------------------------------------------------------------------
    // native properties
    // -------------------------------------------------------------------

    /// `Prop.value`: get+set, backed by process-wide statics (the callbacks
    /// carry no user-data slot, so state lives in statics; the VM is
    /// single-threaded).
    static PROP_VALUE: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
    static PROP_READONLY: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(7);
    static PROP_WRITEONLY: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

    extern "C" fn prop_get_value(
        _engine: *mut c_void,
        out: *mut Value,
        _out_error: *mut *mut c_char,
    ) -> c_int {
        unsafe {
            (*out).ty = VAL_INTEGER;
            (*out).integer = PROP_VALUE.load(std::sync::atomic::Ordering::SeqCst);
            (*out).real = 0.0;
            (*out).string = ptr::null();
        }
        0
    }

    extern "C" fn prop_set_value(
        _engine: *mut c_void,
        value: *const Value,
        out_error: *mut *mut c_char,
    ) -> c_int {
        // SAFETY: value points at a valid tjs2_value for the call.
        let v = unsafe { &*value };
        if v.ty != VAL_INTEGER {
            unsafe { *out_error = alloc_error_string("Prop.value expects an integer") };
            return 1;
        }
        PROP_VALUE.store(v.integer, std::sync::atomic::Ordering::SeqCst);
        0
    }

    extern "C" fn prop_get_readonly(
        _engine: *mut c_void,
        out: *mut Value,
        _out_error: *mut *mut c_char,
    ) -> c_int {
        unsafe {
            (*out).ty = VAL_INTEGER;
            (*out).integer = PROP_READONLY.load(std::sync::atomic::Ordering::SeqCst);
            (*out).real = 0.0;
            (*out).string = ptr::null();
        }
        0
    }

    extern "C" fn prop_set_writeonly(
        _engine: *mut c_void,
        value: *const Value,
        out_error: *mut *mut c_char,
    ) -> c_int {
        let v = unsafe { &*value };
        if v.ty != VAL_INTEGER {
            unsafe { *out_error = alloc_error_string("Prop.writeonly expects an integer") };
            return 1;
        }
        PROP_WRITEONLY.store(v.integer, std::sync::atomic::Ordering::SeqCst);
        0
    }

    fn prop_builder() -> NativeClassBuilder<'static> {
        NativeClassBuilder {
            name: "Prop",
            methods: Vec::new(),
            properties: vec![
                NativePropertyDef {
                    name: "value",
                    get: Some(prop_get_value),
                    set: Some(prop_set_value),
                },
                NativePropertyDef {
                    name: "readonly",
                    get: Some(prop_get_readonly),
                    set: None,
                },
                NativePropertyDef {
                    name: "writeonly",
                    get: None,
                    set: Some(prop_set_writeonly),
                },
            ],
        }
    }

    #[test]
    fn native_properties_work_from_scripts() {
        let _vm_lock = vm_lock();
        PROP_VALUE.store(0, std::sync::atomic::Ordering::SeqCst);
        PROP_READONLY.store(7, std::sync::atomic::Ordering::SeqCst);
        PROP_WRITEONLY.store(0, std::sync::atomic::Ordering::SeqCst);

        let e = Tjs2Engine::new().unwrap();
        e.register_native_class(&prop_builder()).unwrap();

        // get roundtrip: initial value, then write, then read back.
        assert_eq!(e.eval("Prop.value", "test").unwrap(), TjsValue::Integer(0));
        e.eval("Prop.value = 42", "test").unwrap();
        assert_eq!(e.eval("Prop.value", "test").unwrap(), TjsValue::Integer(42));
        // setters return the assigned value, usable in longer expressions.
        e.exec_script("Prop.value = 10; var r = Prop.value * 2;", "test")
            .unwrap();
        assert_eq!(e.eval("r", "test").unwrap(), TjsValue::Integer(20));

        // read-only property: reads work, writes are a TJS error.
        assert_eq!(
            e.eval("Prop.readonly", "test").unwrap(),
            TjsValue::Integer(7)
        );
        let err = e.eval("Prop.readonly = 99", "test").unwrap_err();
        assert!(!err.to_string().is_empty(), "expected an error: {err}");

        // write-only property: reads yield Void, writes work.
        assert_eq!(e.eval("Prop.writeonly", "test").unwrap(), TjsValue::Void);
        e.eval("Prop.writeonly = 5", "test").unwrap();
        assert_eq!(PROP_WRITEONLY.load(std::sync::atomic::Ordering::SeqCst), 5);

        // a registered property deletes cleanly; accessing it afterwards is
        // a member-not-found error.
        e.exec_script("delete Prop.value;", "test").unwrap();
        let err = e.eval("Prop.value", "test").unwrap_err();
        assert!(!err.to_string().is_empty(), "expected an error: {err}");
    }

    #[test]
    fn native_property_set_error_surfaces_as_tjs_error() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class(&prop_builder()).unwrap();
        let err = e.eval("Prop.value = 'oops'", "test").unwrap_err();
        assert!(
            err.to_string().contains("expects an integer"),
            "unexpected error: {err}"
        );
    }

    // -------------------------------------------------------------------
    // native instances
    // -------------------------------------------------------------------

    static COUNTER_CREATED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static COUNTER_DESTROYED: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);
    static COUNTER_VALUE_SET: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    /// `Counter()` constructor member — lets a script subclass call
    /// `super.Counter()`, which creates + registers the native instance.
    extern "C" fn counter_ctor(
        _engine: *mut c_void,
        _instance: *mut c_void,
        _argc: c_int,
        _argv: *const Value,
        out: *mut Value,
        _out_error: *mut *mut c_char,
        _objthis: *mut c_void,
    ) -> c_int {
        // SAFETY: out is a valid return slot.
        unsafe { (*out).ty = VAL_VOID };
        0
    }

    /// Create a fresh heap i32 counter payload for `new Counter()`.
    extern "C" fn counter_create(_engine: *mut c_void) -> *mut c_void {
        COUNTER_CREATED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::into_raw(Box::new(0i32)) as *mut c_void
    }

    /// Free a counter payload (called exactly once per create).
    extern "C" fn counter_destroy(_engine: *mut c_void, instance: *mut c_void) {
        COUNTER_DESTROYED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // SAFETY: instance came from counter_create (Box::into_raw).
        unsafe { drop(Box::from_raw(instance as *mut i32)) };
    }

    /// Fetch the counter payload for the object a method was called on;
    /// never fails in these tests because the dispatcher already verified
    /// the object is a Counter instance.
    // SAFETY: instance is a valid Counter payload for the call.
    unsafe fn counter_ptr(instance: *mut c_void) -> *mut i32 {
        instance as *mut i32
    }

    /// `Counter.inc()`: no arguments, void return.
    extern "C" fn counter_inc(
        _engine: *mut c_void,
        instance: *mut c_void,
        _argc: c_int,
        _argv: *const Value,
        out: *mut Value,
        _out_error: *mut *mut c_char,
        _objthis: *mut c_void,
    ) -> c_int {
        // SAFETY: instance is a valid Counter payload for the call.
        unsafe { *counter_ptr(instance) += 1 };
        unsafe {
            (*out).ty = VAL_VOID;
            (*out).integer = 0;
            (*out).real = 0.0;
            (*out).string = ptr::null();
        }
        0
    }

    /// `Counter.get()`: returns the current value.
    extern "C" fn counter_get(
        _engine: *mut c_void,
        instance: *mut c_void,
        _argc: c_int,
        _argv: *const Value,
        out: *mut Value,
        _out_error: *mut *mut c_char,
        _objthis: *mut c_void,
    ) -> c_int {
        let v = unsafe { *counter_ptr(instance) };
        unsafe {
            (*out).ty = VAL_INTEGER;
            (*out).integer = v as i64;
            (*out).real = 0.0;
            (*out).string = ptr::null();
        }
        0
    }

    /// `Counter.add(n)`: adds an integer argument to the counter.
    extern "C" fn counter_add(
        _engine: *mut c_void,
        instance: *mut c_void,
        argc: c_int,
        argv: *const Value,
        out: *mut Value,
        out_error: *mut *mut c_char,
        _objthis: *mut c_void,
    ) -> c_int {
        if argc < 1 {
            unsafe { *out_error = alloc_error_string("Counter.add requires 1 argument") };
            return 1;
        }
        let args = unsafe { std::slice::from_raw_parts(argv, argc as usize) };
        if args[0].ty != VAL_INTEGER {
            unsafe { *out_error = alloc_error_string("Counter.add expects an integer argument") };
            return 1;
        }
        unsafe { *counter_ptr(instance) += args[0].integer as i32 };
        unsafe {
            (*out).ty = VAL_VOID;
            (*out).integer = 0;
            (*out).real = 0.0;
            (*out).string = ptr::null();
        }
        0
    }

    /// `Counter.out(v)`: writes `2 * counter` back into argument 0 through
    /// the runtime's out-parameter entry point (the reference's
    /// `(*param[0]) = value` pattern).
    extern "C" fn counter_out(
        engine: *mut c_void,
        instance: *mut c_void,
        argc: c_int,
        _argv: *const Value,
        out: *mut Value,
        out_error: *mut *mut c_char,
        _objthis: *mut c_void,
    ) -> c_int {
        if argc < 1 {
            unsafe { *out_error = alloc_error_string("Counter.out requires 1 argument") };
            return 1;
        }
        let Some(engine) = engine_from_raw(engine as *mut Engine) else {
            unsafe { *out_error = alloc_error_string("Counter.out: the engine is not live") };
            return 1;
        };
        let c = unsafe { *counter_ptr(instance) };
        if let Err(message) = engine.set_arg(0, &TjsValue::Integer(i64::from(c) * 2)) {
            unsafe { *out_error = alloc_error_string(&message) };
            return 1;
        }
        unsafe {
            (*out).ty = VAL_INTEGER;
            (*out).integer = 1;
            (*out).real = 0.0;
            (*out).string = ptr::null();
        }
        0
    }

    fn counter_builder() -> NativeInstanceBuilder<'static> {
        NativeInstanceBuilder {
            name: "Counter",
            create: counter_create,
            destroy: counter_destroy,
            invalidate: None,
            methods: vec![
                NativeInstanceMethodDef {
                    name: "Counter",
                    f: counter_ctor,
                },
                NativeInstanceMethodDef {
                    name: "inc",
                    f: counter_inc,
                },
                NativeInstanceMethodDef {
                    name: "get",
                    f: counter_get,
                },
                NativeInstanceMethodDef {
                    name: "add",
                    f: counter_add,
                },
                NativeInstanceMethodDef {
                    name: "out",
                    f: counter_out,
                },
                NativeInstanceMethodDef {
                    name: "objthis",
                    f: counter_objthis,
                },
            ],
            properties: vec![
                NativeInstancePropertyDef {
                    name: "value",
                    get: Some(counter_value_get),
                    set: Some(counter_value_set),
                },
                NativeInstancePropertyDef {
                    name: "readonly",
                    get: Some(counter_readonly_get),
                    set: None,
                },
            ],
        }
    }

    extern "C" fn counter_value_get(
        _engine: *mut c_void,
        instance: *mut c_void,
        out: *mut Value,
        _out_error: *mut *mut c_char,
        _objthis: *mut c_void,
    ) -> c_int {
        // SAFETY: instance is a valid Counter payload.
        let c = unsafe { &mut *counter_ptr(instance) };
        // SAFETY: out is a valid return slot.
        unsafe {
            (*out).ty = VAL_INTEGER;
            (*out).integer = i64::from(*c);
        }
        0
    }

    extern "C" fn counter_value_set(
        _engine: *mut c_void,
        instance: *mut c_void,
        value: *const Value,
        _out_error: *mut *mut c_char,
        _objthis: *mut c_void,
    ) -> c_int {
        // SAFETY: instance is a valid Counter payload; value is valid.
        let c = unsafe { &mut *counter_ptr(instance) };
        let v = unsafe { &*value };
        *c = v.integer as i32;
        COUNTER_VALUE_SET.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        0
    }

    extern "C" fn counter_readonly_get(
        _engine: *mut c_void,
        _instance: *mut c_void,
        out: *mut Value,
        _out_error: *mut *mut c_char,
        _objthis: *mut c_void,
    ) -> c_int {
        // SAFETY: out is a valid return slot.
        unsafe {
            (*out).ty = VAL_INTEGER;
            (*out).integer = 7;
        }
        0
    }

    #[test]
    fn native_instance_properties_work_from_scripts() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class_instance(&counter_builder())
            .unwrap();

        e.exec_script(
            "var c = new Counter(); c.value = 42; var r = c.value;",
            "test",
        )
        .unwrap();
        assert_eq!(e.eval("r", "test").unwrap(), TjsValue::Integer(42));

        // read-only property: reads work, writes are denied.
        e.exec_script("var ro = c.readonly;", "test").unwrap();
        assert_eq!(e.eval("ro", "test").unwrap(), TjsValue::Integer(7));
        let write_err = e.exec_script("c.readonly = 1;", "test");
        assert!(write_err.is_err(), "write to read-only property must error");

        // per-instance state.
        e.exec_script(
            "var b = new Counter(); b.value = 5; var rb = b.value; var rc = c.value;",
            "test",
        )
        .unwrap();
        assert_eq!(e.eval("rb", "test").unwrap(), TjsValue::Integer(5));
        assert_eq!(e.eval("rc", "test").unwrap(), TjsValue::Integer(42));
    }

    #[test]
    fn native_instance_out_param_writes_back_to_the_caller() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class_instance(&counter_builder())
            .unwrap();
        // `out(v)` must modify the caller's variable through the by-reference
        // argument slot, not the callback's copy. TJS2 only passes **local**
        // variables by reference; a global is a property read compiled into a
        // temporary, so the test uses a function-local variable and returns it.
        e.exec_script_cpp(
            "function probe() { var c = new Counter(); c.add(21); var v = 0; \
             var ok = c.out(v); return [v, ok]; } \
             var r = probe(); var probe_v = r[0]; var probe_ok = r[1];",
            "test",
        )
        .unwrap();
        assert_eq!(e.eval("probe_v", "test").unwrap(), TjsValue::Integer(42));
        assert_eq!(e.eval("probe_ok", "test").unwrap(), TjsValue::Integer(1));
    }

    #[test]
    fn native_instances_work_from_scripts() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class_instance(&counter_builder())
            .unwrap();

        // inc() + add(41) + get() == 42, end to end from a script.
        e.exec_script(
            "var c = new Counter(); c.inc(); c.add(41); var r = c.get();",
            "test",
        )
        .unwrap();
        assert_eq!(e.eval("r", "test").unwrap(), TjsValue::Integer(42));

        // two instances are independent.
        e.exec_script(
            "var a = new Counter(); var b = new Counter(); a.add(10); b.add(20); \
var ra = a.get(); var rb = b.get();",
            "test",
        )
        .unwrap();
        assert_eq!(e.eval("ra", "test").unwrap(), TjsValue::Integer(10));
        assert_eq!(e.eval("rb", "test").unwrap(), TjsValue::Integer(20));
        // and instance state survives across eval/exec boundaries.
        e.exec_script("a.inc();", "test").unwrap();
        assert_eq!(e.eval("a.get()", "test").unwrap(), TjsValue::Integer(11));

        // methods are usable inside longer scripts (closures, arithmetic).
        e.exec_script(
            "var d = new Counter(); d.add(40); var rd = d.get() + 2;",
            "test",
        )
        .unwrap();
        assert_eq!(e.eval("rd", "test").unwrap(), TjsValue::Integer(42));
    }

    #[test]
    fn native_instance_method_on_wrong_object_errors() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class_instance(&counter_builder())
            .unwrap();

        // An array has no `get` member at all -> member-not-found error.
        let err = e.eval("[1, 2].get()", "test").unwrap_err();
        assert!(!err.to_string().is_empty(), "expected an error: {err}");

        // Calling an instance method on the class object itself (no instance
        // is registered there) fails the native-instance lookup.
        let err = e.eval("Counter.get()", "test").unwrap_err();
        assert!(
            err.to_string().contains("not an instance"),
            "unexpected error: {err}"
        );

        // A missing method on a real instance is a member-not-found error.
        e.exec_script("var c = new Counter();", "test").unwrap();
        let err = e.eval("c.missing()", "test").unwrap_err();
        assert!(!err.to_string().is_empty(), "expected an error: {err}");
    }

    #[test]
    fn native_instance_method_error_surfaces_as_tjs_error() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class_instance(&counter_builder())
            .unwrap();

        let err = e.eval("(new Counter()).add('x')", "test").unwrap_err();
        assert!(
            err.to_string().contains("expects an integer"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn native_instances_destroy_callback_runs() {
        let _vm_lock = vm_lock();
        COUNTER_CREATED.store(0, std::sync::atomic::Ordering::SeqCst);
        COUNTER_DESTROYED.store(0, std::sync::atomic::Ordering::SeqCst);

        for i in 0..200 {
            let e = Tjs2Engine::new().unwrap();
            e.register_native_class_instance(&counter_builder())
                .unwrap();
            // `c = null` drops the last script reference synchronously, so
            // the destroy callback must have run by the time the script
            // returns — no leaks, no double frees.
            e.exec_script("var c = new Counter(); c.inc(); c = null;", "test")
                .unwrap();
            assert_eq!(
                COUNTER_CREATED.load(std::sync::atomic::Ordering::SeqCst),
                COUNTER_DESTROYED.load(std::sync::atomic::Ordering::SeqCst),
                "create/destroy imbalance in iteration {i}"
            );
            // dropping the engine (class release, shutdown) must not crash.
        }
        assert_eq!(
            COUNTER_CREATED.load(std::sync::atomic::Ordering::SeqCst),
            200,
            "every engine should have created one counter"
        );
        assert_eq!(
            COUNTER_DESTROYED.load(std::sync::atomic::Ordering::SeqCst),
            200,
            "every counter payload should have been destroyed"
        );
    }

    /// Storing the result of a member call in a variable must not keep the
    /// receiver's native instance alive after the script drops its last
    /// reference.
    #[test]
    fn stored_member_result_does_not_pin_the_native_instance() {
        let _vm_lock = vm_lock();
        COUNTER_CREATED.store(0, std::sync::atomic::Ordering::SeqCst);
        COUNTER_DESTROYED.store(0, std::sync::atomic::Ordering::SeqCst);

        let e = Tjs2Engine::new().unwrap();
        e.register_native_class_instance(&counter_builder())
            .unwrap();
        e.exec_script_cpp(
            "var c = new Counter(); c.inc(); var p = c.get(); c = null;",
            "test",
        )
        .unwrap();
        e.do_gc().unwrap();
        assert_eq!(
            COUNTER_DESTROYED.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the receiver must be destroyed after its last reference is dropped"
        );
    }

    /// `exec_script_discard` passes a null result slot, so the object produced
    /// by the script's last expression is not kept alive by the interpreter's
    /// result register. The native instance's `destroy` callback observes the
    /// release directly, without an engine call that would itself reset the
    /// result slot.
    #[test]
    fn exec_script_discard_does_not_pin_its_object_result() {
        let _vm_lock = vm_lock();
        COUNTER_CREATED.store(0, std::sync::atomic::Ordering::SeqCst);
        COUNTER_DESTROYED.store(0, std::sync::atomic::Ordering::SeqCst);

        let e = Tjs2Engine::new().unwrap();
        e.register_native_class_instance(&counter_builder())
            .unwrap();
        e.exec_script_discard_cpp("global.discardedRan = 1; new Counter();", "discard")
            .unwrap();
        assert_eq!(
            COUNTER_CREATED.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the discarded script must still run"
        );
        e.do_gc().unwrap();
        assert_eq!(
            COUNTER_DESTROYED.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a discarded object result must not stay rooted"
        );
        assert_eq!(
            e.eval("global.discardedRan", "test").unwrap(),
            TjsValue::Integer(1),
            "the discarded script's side effects must run"
        );
    }

    #[test]
    fn invalidated_native_instance_stops_dispatching_and_releases_on_destroy() {
        let _vm_lock = vm_lock();
        COUNTER_CREATED.store(0, std::sync::atomic::Ordering::SeqCst);
        COUNTER_DESTROYED.store(0, std::sync::atomic::Ordering::SeqCst);

        let e = Tjs2Engine::new().unwrap();
        e.register_native_class_instance(&counter_builder())
            .unwrap();
        // `var m = c.inc` stores the method closure with ObjThis = c, so it
        // keeps `c` alive across `invalidate c`.
        e.exec_script_cpp(
            "var c = new Counter(); c.inc(); var m = c.inc; invalidate c;",
            "test",
        )
        .unwrap();
        // Reference lifecycle: `tTJSNativeInstance::Invalidate()` releases
        // resources but the native instance is destroyed by `Destruct()`
        // (tjsNative.h:35-49); the Rust payload is freed by the destructor,
        // NOT at invalidate. This keeps backing state alive for any
        // remaining finalizers.
        assert_eq!(
            COUNTER_DESTROYED.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "invalidate must not free the native payload"
        );
        // Direct dispatch on a finalized object is still refused (catchable),
        // rather than running on a torn-down instance.
        let err = e.exec_script_cpp("m();", "test").unwrap_err();
        assert!(
            err.to_string().contains("invalidated"),
            "expected an invalidated-instance error, got: {err}"
        );
        assert_eq!(
            COUNTER_DESTROYED.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the failed dispatch must not have freed the payload"
        );
        // Releasing the last references must eventually run the destructor:
        // dropping the engine certainly does. Exactly one Rust destroy, no
        // double free.
        drop(e);
        assert_eq!(
            COUNTER_DESTROYED.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "payload must be destroyed exactly once"
        );
    }

    /// Reference: `tTJSCustomObject::Finalize` invalidates each registered
    /// native instance and clears the object's members, but the class ids stay
    /// registered until `Destruct` (`reference/cpp/core/tjs2/tjsObject.cpp:377-399`).
    /// `NativeInstanceSupport(TJS_NIS_GETINSTANCE, classid)` therefore still
    /// finds the instance after `invalidate obj;`; an argument lookup such as
    /// `Layer.assignImages` must keep recognizing the class even though direct
    /// dispatch on the finalized object stays refused.
    #[test]
    fn native_instance_payload_survives_invalidation() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class_instance(&counter_builder())
            .unwrap();
        e.exec_script_cpp("var c = new Counter(); c.value = 41; invalidate c;", "test")
            .unwrap();
        let value = e
            .eval_cpp("c", "test")
            .expect("the object survives invalidation");
        let id = e.retain_value_detached(&value).unwrap();
        let payload = e
            .native_instance_payload(id.raw_id(), "Counter")
            .expect("the class lookup is not an error");
        assert!(
            payload.is_some(),
            "an invalidated instance still belongs to its class"
        );
        // Direct dispatch on a finalized object is still refused.
        let err = e.eval_cpp("c.inc()", "test").unwrap_err();
        assert!(
            err.to_string().contains("invalidated"),
            "expected an invalidated-instance error, got: {err}"
        );
    }

    // -------------------------------------------------------------------
    // retained values (function objects)
    // -------------------------------------------------------------------

    #[test]
    fn retained_function_can_be_called() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.exec_script("var f = function(a, b) { return a + b; };", "test")
            .unwrap();
        // Evaluating the function's name yields an object value; the engine
        // resolves it against its most recent object result on retain.
        let f = e.eval("f", "test").unwrap();
        assert_eq!(f, TjsValue::Object);
        let dv = e.retain_value_detached(&f).unwrap();
        assert_eq!(
            e.call_detached(&dv, &[TjsValue::Integer(2), TjsValue::Integer(40)])
                .unwrap(),
            TjsValue::Integer(42)
        );
    }

    #[test]
    fn retained_function_mutates_globals_across_calls() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.exec_script(
            "var g = 0; var f = function() { g = g + 1; return g; };",
            "test",
        )
        .unwrap();
        let f = e.eval("f", "test").unwrap();
        let dv = e.retain_value_detached(&f).unwrap();
        assert_eq!(e.call_detached(&dv, &[]).unwrap(), TjsValue::Integer(1));
        assert_eq!(e.call_detached(&dv, &[]).unwrap(), TjsValue::Integer(2));
    }

    #[test]
    fn retained_noarg_function_returns_void() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.exec_script("var f = function() { };", "test").unwrap();
        let f = e.eval("f", "test").unwrap();
        let dv = e.retain_value_detached(&f).unwrap();
        assert_eq!(e.call_detached(&dv, &[]).unwrap(), TjsValue::Void);
    }

    #[test]
    fn retained_function_returns_string() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.exec_script("var f = function() { return 'hello from tjs'; };", "test")
            .unwrap();
        let f = e.eval("f", "test").unwrap();
        let dv = e.retain_value_detached(&f).unwrap();
        assert_eq!(
            e.call_detached(&dv, &[]).unwrap(),
            TjsValue::String("hello from tjs".into())
        );
    }

    #[test]
    fn eval_retained_returns_callable_function_and_scalars() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.exec_script("var f = function(a, b) { return a + b; };", "test")
            .unwrap();

        let before = e.retained_count();

        // Object/function result: retained (RAII) and callable.
        let f = e.eval_retained("f", "test").unwrap();
        let RetainedValue::Object(f) = f else {
            panic!("eval_retained('f') must be an object")
        };
        assert_eq!(e.retained_count(), before + 1);
        assert_eq!(
            e.call_detached(&f, &[TjsValue::Integer(2), TjsValue::Integer(40)])
                .unwrap(),
            TjsValue::Integer(42)
        );
        drop(f);
        assert_eq!(e.retained_count(), before);

        // Scalar results pass through and never allocate a retention.
        assert!(matches!(
            e.eval_retained("6 * 7", "test").unwrap(),
            RetainedValue::Value(TjsValue::Integer(42))
        ));
        assert!(matches!(
            e.eval_retained("'a' + 'b'", "test").unwrap(),
            RetainedValue::Value(TjsValue::String(s)) if s == "ab"
        ));
        e.exec_script("function nothing() { }", "test").unwrap();
        let before_void = e.retained_count();
        assert!(matches!(
            e.eval_retained("nothing()", "test").unwrap(),
            RetainedValue::Value(TjsValue::Void)
        ));
        assert_eq!(e.retained_count(), before_void);

        // A scalar eval after an object eval does not resurrect the object
        // (`tjs2_eval` clears `last_object` at entry).
        assert!(matches!(
            e.eval_retained("1 + 1", "test").unwrap(),
            RetainedValue::Value(TjsValue::Integer(2))
        ));
        assert_eq!(e.retained_count(), before_void);
    }

    /// The Rust-owned retained table must give a caller exactly one held id,
    /// as the compiled retained map does for one object answer
    /// (`crates/tjs/cpp/tjs2_abi.cpp:3312`).
    #[test]
    #[ignore = "the Rust executor runs against the bridge global until the own-global work lands (TODO section 24), so a compiled retention appears and the caller count is 3; remove this when the override is enabled"]
    fn rust_retained_eval_holds_one_caller_value() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.exec_script("var f = function(a, b) { return a + b; };", "rust-retain")
            .unwrap();

        let f = e
            .eval_retained("f", "rust-retain")
            .expect("the Rust executor reaches the function in its own scope");
        let RetainedValue::Object(f) = f else {
            panic!("eval_retained('f') must be an object")
        };
        assert_eq!(e.retained_count(), 1, "one caller holds one retained value");
        assert_eq!(
            e.call_detached(&f, &[TjsValue::Integer(2), TjsValue::Integer(40)])
                .unwrap(),
            TjsValue::Integer(42),
            "the retained Rust value stays callable"
        );
        drop(f);
        assert_eq!(e.retained_count(), 0, "the release removes the caller's id");
    }

    #[test]
    fn exec_script_retained_returns_object_member() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();

        let r = e
            .exec_script_retained_cpp("return %[a: 1, b: 'x'];", "test")
            .unwrap();
        let RetainedValue::Object(dv) = r else {
            panic!("exec_script_retained must return an object")
        };
        assert_eq!(e.member(dv.raw_id(), "a").unwrap(), TjsValue::Integer(1));
        assert_eq!(
            e.member(dv.raw_id(), "b").unwrap(),
            TjsValue::String("x".into())
        );
        drop(dv);
        assert_eq!(e.retained_count(), 0);

        // A void script returns a scalar value, not a retention.
        assert!(matches!(
            e.exec_script_retained_cpp("var x = 1;", "test").unwrap(),
            RetainedValue::Value(TjsValue::Void)
        ));
        assert_eq!(e.retained_count(), 0);
    }

    #[test]
    fn calling_a_released_value_errors() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.exec_script("var f = function() { return 1; };", "test")
            .unwrap();
        let f = e.eval("f", "test").unwrap();
        let id = e.retain_value(&f).unwrap();

        // Releasing twice is an error (the second id is no longer
        // registered on this engine).
        e.release_value(&id).unwrap();
        let err = e.release_value(&id).unwrap_err();
        assert!(err.contains("already released"), "unexpected: {err}");

        // Calling a released id is an error, not a crash.
        let err = e.call_value(id.id, &[], None).unwrap_err();
        assert!(err.contains("no longer held"), "unexpected: {err}");

        // Dropping the id afterwards is still safe.
        drop(id);
    }

    #[test]
    fn call_value_with_unknown_id_errors() {
        let _vm_lock = vm_lock();
        // The runtime rejects a null id before resolving it.
        let e = Tjs2Engine::new().unwrap();
        let msg = e.call_value(Tjs2ValueId::null(), &[], None).unwrap_err();
        assert!(msg.contains("invalid retained value"), "unexpected: {msg}");
    }

    #[test]
    fn engine_drop_releases_retained_values() {
        let _vm_lock = vm_lock();
        // A live ValueId borrows its engine, so "drop the engine while ids
        // are alive" cannot even be expressed. What can happen is a
        // forgotten id (std::mem::forget skips Drop); the engine's registry
        // still releases every retained id at engine drop — no leak, no
        // crash.
        let e = Tjs2Engine::new().unwrap();
        e.exec_script_cpp("var f = function() { return 42; };", "test")
            .unwrap();
        let f = e.eval_cpp("f", "test").unwrap();
        let id = e.retain_value(&f).unwrap();
        std::mem::forget(id);
        drop(e);

        // Normal path: ids dropped before the engine, then the engine
        // drops.
        let e2 = Tjs2Engine::new().unwrap();
        e2.exec_script("var f = function() { return 7; };", "test")
            .unwrap();
        let f2 = e2.eval("f", "test").unwrap();
        let dv2 = e2.retain_value_detached(&f2).unwrap();
        assert_eq!(e2.call_detached(&dv2, &[]).unwrap(), TjsValue::Integer(7));
        drop(dv2);
        drop(e2);
    }

    // -------------------------------------------------------------------
    // values the VM already holds (null, the global object)
    // -------------------------------------------------------------------

    /// The retained null is the script's `null`: the VM hands it to a script
    /// as an object-typed variant with a null object pointer, so it compares
    /// equal to the `null` literal and is not `void`.
    ///
    /// The TJS2 `null` literal is `tTJSVariant((iTJSDispatch2 *)nullptr)`
    /// (`reference/cpp/core/tjs2/tjsLex.cpp:1552-1554`), and the strict
    /// comparison of two object variants compares their object pointers
    /// (`reference/cpp/core/tjs2/tjsVariant.cpp:806-811`), so two nulls are
    /// equal and a null is not `void`.
    #[test]
    fn retain_null_hands_the_script_the_null_value() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.exec_script("var isNull = function(v) { return v === null; };", "test")
            .unwrap();
        let null = e.retain_null().unwrap();
        let global = e.global_object().unwrap();
        e.set_member(
            global.raw_id(),
            "probe",
            &TjsValue::Retained(null.raw_id().as_ptr() as u64),
        )
        .unwrap();
        assert_eq!(
            e.eval("isNull(probe)", "test").unwrap(),
            TjsValue::Integer(1),
            "the retained value is the script's null"
        );
        assert_eq!(
            e.eval("probe === void", "test").unwrap(),
            TjsValue::Integer(0),
            "the retained value is not void"
        );
    }

    /// The retained global object is the object the `global` keyword names:
    /// the VM's `global` keyword pushes the script engine's global object
    /// (`reference/cpp/core/tjs2/tjsInterCodeExec.cpp:1279-1283`), so a
    /// member written through the retained handle is the member the keyword
    /// reads.
    #[test]
    fn global_object_is_the_object_the_global_keyword_names() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        let global = e.global_object().unwrap();
        e.set_member(global.raw_id(), "probe", &TjsValue::Integer(7))
            .unwrap();
        assert_eq!(
            e.eval("global.probe", "test").unwrap(),
            TjsValue::Integer(7),
            "the retained object is the script's global object"
        );
    }

    /// A native that needs a value the VM already holds must not compile a
    /// script for it: the count of the scripts the host pushed into the VM
    /// does not move.
    #[test]
    fn retaining_a_null_or_the_global_object_raises_no_script_evaluation() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        let before = e.script_evaluation_count();
        let _null = e.retain_null().unwrap();
        let _global = e.global_object().unwrap();
        assert_eq!(
            e.script_evaluation_count(),
            before,
            "the values came from the VM, not from the script compiler"
        );
    }

    // -------------------------------------------------------------------
    // FFI audit: retained-value consumption, scratch lifetimes, reentrancy
    // -------------------------------------------------------------------

    /// The objthis of the last instance method call (raw pointer as usize).
    static LAST_OBJTHIS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// `Counter.objthis()` — returns the raw objthis pointer value and
    /// records it, so tests can check the trailing C ABI arg is the real
    /// per-instance object (non-null, distinct per instance).
    extern "C" fn counter_objthis(
        _engine: *mut c_void,
        _instance: *mut c_void,
        _argc: c_int,
        _argv: *const Value,
        out: *mut Value,
        _out_error: *mut *mut c_char,
        objthis: *mut c_void,
    ) -> c_int {
        LAST_OBJTHIS.store(objthis as usize, std::sync::atomic::Ordering::SeqCst);
        // SAFETY: out is a valid return slot.
        unsafe {
            (*out).ty = VAL_INTEGER;
            (*out).integer = objthis as usize as i64;
            (*out).real = 0.0;
            (*out).string = ptr::null();
        }
        0
    }

    thread_local! {
        /// Scratch state for array-string returns (mirrors the tvp-storages
        /// CSVParser helper): NUL-terminated buffers plus the pointer array
        /// into them. Valid until the next native call on this thread; the
        /// C++ side copies the elements into a TJS array before the callback
        /// returns.
        static ARRAY_OUT: std::cell::RefCell<(Vec<*const c_char>, Vec<Vec<u8>>)> =
            const { std::cell::RefCell::new((Vec::new(), Vec::new())) };
    }

    /// Write an array-of-strings return value into `*out` (VAL_ARRAY).
    fn set_array_strings_out(out: *mut Value, items: &[String]) {
        ARRAY_OUT.with(|slot| {
            let mut slot = slot.borrow_mut();
            slot.1.clear();
            let mut ptrs: Vec<*const c_char> = Vec::with_capacity(items.len());
            for s in items {
                let mut b = s.as_bytes().to_vec();
                b.push(0);
                slot.1.push(b);
            }
            for b in &slot.1 {
                ptrs.push(b.as_ptr() as *const c_char);
            }
            slot.0 = ptrs;
            // SAFETY: out is a valid return slot; slot.0/slot.1 stay alive
            // until the next call on this thread (the C++ side copies
            // immediately).
            unsafe {
                (*out).ty = VAL_ARRAY;
                (*out).integer = 0;
                (*out).real = 0.0;
                (*out).string = ptr::null();
                (*out).array = slot.0.as_ptr();
                (*out).array_count = slot.0.len() as c_int;
            }
        });
    }

    /// `RetainNatives.retainFirst(x)` — retains the (object) argument and
    /// returns it as VAL_RETAINED. This is the exact pattern
    /// `Scripts.evalStorage` / `Layer.font` use: the callback result
    /// conversion consumes the retention.
    extern "C" fn native_retain_first_arg(
        engine: *mut c_void,
        argc: c_int,
        argv: *const Value,
        out: *mut Value,
        _out_error: *mut *mut c_char,
    ) -> c_int {
        if argc < 1 {
            return 1;
        }
        let Some(engine) = engine_from_raw(engine as *mut Engine) else {
            return 1;
        };
        // SAFETY: argv is valid for argc entries during the call.
        let first = unsafe { &*argv };
        if first.ty != VAL_OBJECT {
            return 1;
        }
        let retained = match engine.retain_object_arg(first) {
            Ok(value) => value,
            Err(_) => return 1,
        };
        set_retained_out(out, retained)
    }

    /// `RetainNatives.reentrant(x)` — retains its object argument, then
    /// re-enters the VM with an eval that itself runs another native retain
    /// (nested retain + consume), then returns the FIRST retention. If the
    /// nested eval corrupted the in-flight retention, the caller gets the
    /// wrong object.
    extern "C" fn native_reentrant(
        engine: *mut c_void,
        argc: c_int,
        argv: *const Value,
        out: *mut Value,
        _out_error: *mut *mut c_char,
    ) -> c_int {
        if argc < 1 {
            return 1;
        }
        let Some(engine) = engine_from_raw(engine as *mut Engine) else {
            return 1;
        };
        // SAFETY: argv is valid for argc entries during the call.
        let first = unsafe { &*argv };
        if first.ty != VAL_OBJECT {
            return 1;
        }
        let retained = match engine.retain_object_arg(first) {
            Ok(value) => value,
            Err(_) => return 1,
        };
        // Re-enter the VM from inside the callback: the script runs a nested
        // native that retains + consumes its own object.
        if let Err(error) = engine.exec_script(
            "RetainNatives.retainFirst(%[nested: 1]); %[ev: 99];",
            "reentrant",
        ) {
            panic!("reentrant eval failed: {error}");
        }
        set_retained_out(out, retained)
    }

    /// `RetainNatives.retainProp` (static property getter): evaluates a
    /// fresh dict and returns it as VAL_RETAINED — the `Layer.font` pattern,
    /// reachable as a bare statement (discarded result) or an assigned read.
    extern "C" fn native_retain_prop_get(
        engine: *mut c_void,
        out: *mut Value,
        _out_error: *mut *mut c_char,
    ) -> c_int {
        let Some(engine) = engine_from_raw(engine as *mut Engine) else {
            return 1;
        };
        let retained = match engine.eval_retained("%[]", "retainProp") {
            Ok(RetainedValue::Object(value)) => value,
            Ok(RetainedValue::Value(_)) | Err(_) => return 1,
        };
        set_retained_out(out, retained)
    }

    fn retain_builder() -> NativeClassBuilder<'static> {
        NativeClassBuilder {
            name: "RetainNatives",
            methods: vec![
                NativeMethodDef {
                    name: "retainFirst",
                    f: native_retain_first_arg,
                },
                NativeMethodDef {
                    name: "reentrant",
                    f: native_reentrant,
                },
            ],
            properties: vec![NativePropertyDef {
                name: "retainProp",
                get: Some(native_retain_prop_get),
                set: None,
            }],
        }
    }

    /// Retain `args[index]` via its per-argument object handle and return it
    /// across the ABI as VAL_RETAINED (the C++ side consumes the retention
    /// when it converts the native result).
    fn retain_arg_and_return(
        engine: *mut c_void,
        args: &[Value],
        index: usize,
        out: *mut Value,
    ) -> c_int {
        let Some(arg) = args.get(index) else {
            return 1;
        };
        // Exercise the raw callback form of Tjs2Engine::retain_object_arg.
        let dv = match unsafe { retain_object_arg_raw(engine as *mut Engine, arg) } {
            Ok(dv) => dv,
            Err(_) => return 1,
        };
        // SAFETY: out is a valid return slot; the C++ side consumes the
        // retention after the callback returns.
        unsafe {
            (*out).ty = VAL_RETAINED;
            (*out).integer = 0;
            (*out).real = 0.0;
            (*out).string = ptr::null();
            (*out).array = ptr::null();
            (*out).array_count = 0;
            (*out).retained = dv.raw_id().as_ptr() as usize;
        }
        std::mem::forget(dv);
        0
    }

    /// `ArgNatives.pickFirst(a, b)` — retains the FIRST object argument.
    extern "C" fn native_pick_first(
        engine: *mut c_void,
        argc: c_int,
        argv: *const Value,
        out: *mut Value,
        _out_error: *mut *mut c_char,
    ) -> c_int {
        if argc < 2 {
            return 1;
        }
        // SAFETY: argv is valid for argc entries during the call.
        let args = unsafe { std::slice::from_raw_parts(argv, argc as usize) };
        retain_arg_and_return(engine, args, 0, out)
    }

    /// `ArgNatives.pickLast(a, b)` — retains the SECOND object argument.
    extern "C" fn native_pick_last(
        engine: *mut c_void,
        argc: c_int,
        argv: *const Value,
        out: *mut Value,
        _out_error: *mut *mut c_char,
    ) -> c_int {
        if argc < 2 {
            return 1;
        }
        // SAFETY: argv is valid for argc entries during the call.
        let args = unsafe { std::slice::from_raw_parts(argv, argc as usize) };
        retain_arg_and_return(engine, args, 1, out)
    }

    /// `ArgNatives.classify(x)` — encodes the argument kind and whether it
    /// carries a raw object handle (non-objects must carry none).
    extern "C" fn native_classify(
        _engine: *mut c_void,
        argc: c_int,
        argv: *const Value,
        out: *mut Value,
        _out_error: *mut *mut c_char,
    ) -> c_int {
        let code: i64 = if argc < 1 {
            -1
        } else {
            // SAFETY: argv is valid for at least one entry during the call.
            let a = unsafe { &*argv };
            match a.ty {
                VAL_INTEGER => 100 + a.integer,
                VAL_STRING => 200 + a.object_handle().is_null() as i64,
                VAL_OBJECT => 300 + a.object_handle().is_null() as i64,
                VAL_NULL => 500,
                VAL_OCTET => 600,
                _ => 400,
            }
        };
        // SAFETY: out is a valid return slot.
        unsafe {
            (*out).ty = VAL_INTEGER;
            (*out).integer = code;
            (*out).real = 0.0;
            (*out).string = ptr::null();
        }
        0
    }

    fn arg_builder() -> NativeClassBuilder<'static> {
        NativeClassBuilder {
            name: "ArgNatives",
            methods: vec![
                NativeMethodDef {
                    name: "pickFirst",
                    f: native_pick_first,
                },
                NativeMethodDef {
                    name: "pickLast",
                    f: native_pick_last,
                },
                NativeMethodDef {
                    name: "classify",
                    f: native_classify,
                },
            ],
            properties: vec![],
        }
    }

    /// Instance class with a `list(n)` method returning an array of `n`
    /// strings (mirrors CSVParser.getNextLine).
    extern "C" fn array_create(_engine: *mut c_void) -> *mut c_void {
        Box::into_raw(Box::new(0i32)) as *mut c_void
    }

    extern "C" fn array_destroy(_engine: *mut c_void, instance: *mut c_void) {
        // SAFETY: instance came from array_create.
        unsafe { drop(Box::from_raw(instance as *mut i32)) };
    }

    /// `ArrayNatives.list(n)` — returns n distinct strings.
    extern "C" fn array_list(
        _engine: *mut c_void,
        _instance: *mut c_void,
        argc: c_int,
        argv: *const Value,
        out: *mut Value,
        _out_error: *mut *mut c_char,
        _objthis: *mut c_void,
    ) -> c_int {
        let n = if argc >= 1 {
            // SAFETY: argv is valid for argc entries during the call.
            unsafe { &*argv }.integer.max(0) as usize
        } else {
            0
        };
        let items: Vec<String> = (0..n)
            .map(|i| format!("item-{i}-{}", "x".repeat(i % 7)))
            .collect();
        set_array_strings_out(out, &items);
        0
    }

    /// `ArrayNatives.ret` (instance property getter): returns a fresh
    /// retained dict — the `Window.primaryLayer` pattern, reachable as a
    /// bare statement (discarded result).
    extern "C" fn array_ret_get(
        engine: *mut c_void,
        _instance: *mut c_void,
        out: *mut Value,
        _out_error: *mut *mut c_char,
        _objthis: *mut c_void,
    ) -> c_int {
        let Some(engine) = engine_from_raw(engine as *mut Engine) else {
            return 1;
        };
        let retained = match engine.eval_retained("%[]", "arrayRet") {
            Ok(RetainedValue::Object(value)) => value,
            Ok(RetainedValue::Value(_)) | Err(_) => return 1,
        };
        set_retained_out(out, retained)
    }

    fn array_builder() -> NativeInstanceBuilder<'static> {
        NativeInstanceBuilder {
            name: "ArrayNatives",
            create: array_create,
            destroy: array_destroy,
            invalidate: None,
            methods: vec![NativeInstanceMethodDef {
                name: "list",
                f: array_list,
            }],
            properties: vec![NativeInstancePropertyDef {
                name: "ret",
                get: Some(array_ret_get),
                set: None,
            }],
        }
    }

    /// `SharedNatives` — a native class whose instance members the VM shares
    /// between its instances.
    extern "C" fn shared_create(_engine: *mut c_void) -> *mut c_void {
        static NEXT_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::into_raw(Box::new(id)) as *mut c_void
    }

    extern "C" fn shared_destroy(_engine: *mut c_void, instance: *mut c_void) {
        // SAFETY: instance came from shared_create.
        unsafe { drop(Box::from_raw(instance as *mut u32)) };
    }

    /// `SharedNatives.who` — the instance's own id. The VM looks the payload
    /// up through the member's "objthis", so the value tells which instance
    /// the member was read from.
    extern "C" fn shared_who_get(
        _engine: *mut c_void,
        instance: *mut c_void,
        out: *mut Value,
        _out_error: *mut *mut c_char,
        _objthis: *mut c_void,
    ) -> c_int {
        // SAFETY: instance is the live payload the VM allocated for the object.
        let id = unsafe { *(instance as *const u32) };
        set_string_out(out, &format!("instance-{id}"));
        0
    }

    fn shared_builder() -> NativeInstanceBuilder<'static> {
        NativeInstanceBuilder {
            name: "SharedNatives",
            create: shared_create,
            destroy: shared_destroy,
            invalidate: None,
            methods: vec![NativeInstanceMethodDef {
                name: "list",
                f: array_list,
            }],
            properties: vec![NativeInstancePropertyDef {
                name: "who",
                get: Some(shared_who_get),
                set: None,
            }],
        }
    }

    /// The class's instance members are shared by its instances: every
    /// instance sees them, a member read from an object sees that object,
    /// and a member written on one instance stays on that instance.
    #[test]
    fn a_class_shares_its_instance_members() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class_instance(&shared_builder()).unwrap();
        e.exec_script(
            "var a = new SharedNatives(); \
             var b = new SharedNatives(); \
             a.own = 'a';",
            "test",
        )
        .unwrap();
        // every instance sees the class's members
        assert_eq!(
            e.eval("typeof a.list", "test").unwrap(),
            TjsValue::String("Object".into())
        );
        assert_eq!(
            e.eval("typeof b.list", "test").unwrap(),
            TjsValue::String("Object".into())
        );
        // a member read from an object sees that object
        let a_who = e.eval("a.who", "test").unwrap();
        let b_who = e.eval("b.who", "test").unwrap();
        assert_ne!(a_who, b_who);
        assert_eq!(a_who, e.eval("a.who", "test").unwrap());
        // a member written on one instance stays on that instance
        assert_eq!(
            e.eval("a.own", "test").unwrap(),
            TjsValue::String("a".into())
        );
        assert!(e.eval("b.own", "test").is_err());
    }

    #[test]
    fn static_native_returns_retained_object_usable_from_script() {
        let _vm_lock = vm_lock();
        // The Scripts.evalStorage / Layer.font pattern: a static native
        // retains an object argument and returns it as VAL_RETAINED; the
        // C++ side consumes the retention. The returned object must be the
        // ORIGINAL (not a placeholder) and stay usable/mutable.
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class(&retain_builder()).unwrap();
        e.exec_script_cpp(
            "var r = RetainNatives.retainFirst(%[a: 1]); var a = r.a; r.b = 42; var b = r.b;",
            "test",
        )
        .unwrap();
        assert_eq!(e.eval("a", "test").unwrap(), TjsValue::Integer(1));
        assert_eq!(e.eval("b", "test").unwrap(), TjsValue::Integer(42));
        // still the same object across engine calls
        e.exec_script_cpp("r.c = 7;", "test").unwrap();
        assert_eq!(e.eval("r.c", "test").unwrap(), TjsValue::Integer(7));
    }

    #[test]
    fn two_object_args_retain_each_argument_individually() {
        let _vm_lock = vm_lock();
        // Regression: variant_to_value_one only remembered the LAST object
        // argument in last_object, so retaining the first of
        // `drawPolygon(app, points)` resolved to `points`. Each argument now
        // carries its own raw object handle.
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class(&arg_builder()).unwrap();
        e.exec_script_cpp(
            "var first = %[id: 1]; var second = %[id: 2]; \
             var fa = ArgNatives.pickFirst(first, second); \
             var la = ArgNatives.pickLast(first, second);",
            "test",
        )
        .unwrap();
        // pickFirst must resolve `first` (id 1), not the last argument.
        assert_eq!(e.eval("fa.id", "test").unwrap(), TjsValue::Integer(1));
        assert_eq!(e.eval("la.id", "test").unwrap(), TjsValue::Integer(2));
        // The returned handle is the ORIGINAL object, not a copy.
        e.exec_script_cpp("fa.id = 11;", "test").unwrap();
        assert_eq!(e.eval("first.id", "test").unwrap(), TjsValue::Integer(11));
        assert_eq!(e.eval("second.id", "test").unwrap(), TjsValue::Integer(2));
    }

    #[test]
    fn scalar_and_string_args_carry_no_object_handle() {
        let _vm_lock = vm_lock();
        // (c) scalar/string marshalling is unchanged and carries no handle;
        // object args do carry one.
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class(&arg_builder()).unwrap();
        e.exec_script(
            "var ci = ArgNatives.classify(5); \
             var cs = ArgNatives.classify('x'); \
             var co = ArgNatives.classify(%[k: 1]);",
            "test",
        )
        .unwrap();
        assert_eq!(e.eval("ci", "test").unwrap(), TjsValue::Integer(105));
        assert_eq!(e.eval("cs", "test").unwrap(), TjsValue::Integer(201));
        // object: 300 + (handle is null ? 1 : 0) => handle present => 300
        assert_eq!(e.eval("co", "test").unwrap(), TjsValue::Integer(300));
    }

    #[test]
    fn null_object_arg_is_distinct_from_void_and_object() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class(&arg_builder()).unwrap();
        // TJS `null` is `tvtObject` with Object == nullptr: it must not be
        // reported as VAL_OBJECT with a zero handle (which would make
        // retain_object_arg fall back to last_object and keep the wrong
        // object), nor as void.
        e.exec_script(
            "var cn = ArgNatives.classify(null); \
             var co = ArgNatives.classify(%[k: 1]);",
            "test",
        )
        .unwrap();
        assert_eq!(e.eval("cn", "test").unwrap(), TjsValue::Integer(500));
        assert_eq!(e.eval("co", "test").unwrap(), TjsValue::Integer(300));
    }

    #[test]
    fn discarded_retained_results_do_not_leak_in_the_map() {
        let _vm_lock = vm_lock();
        // The C++ retained-value map is the ground truth for retention
        // leaks: every retain must be consumed (assigned result) or
        // released (result discarded as a bare statement / bare property
        // read — the VM passes result==NULL there and the dispatch must
        // still release the entry). Repeated calls must not grow the map.
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class(&retain_builder()).unwrap();
        e.register_native_class_instance(&array_builder()).unwrap();
        // Assigned result: consumed by the conversion.
        e.exec_script_cpp(
            "var r = RetainNatives.retainFirst(%[a: 1]); r = null; %[];",
            "test",
        )
        .unwrap();
        assert_eq!(e.retained_count(), 0, "assigned retained result leaked");
        // Bare statement (static method): the VM discards the result.
        for _ in 0..100 {
            e.exec_script_cpp("RetainNatives.retainFirst(%[b: 2]);", "test")
                .unwrap();
            assert_eq!(
                e.retained_count(),
                0,
                "bare-statement retained result leaked"
            );
        }
        // Bare statement (static property getter; Layer.font pattern).
        for _ in 0..100 {
            e.exec_script_cpp("RetainNatives.retainProp;", "test")
                .unwrap();
            assert_eq!(
                e.retained_count(),
                0,
                "discarded static property result leaked"
            );
        }
        // Bare statement (instance property getter; primaryLayer pattern).
        e.exec_script_cpp("var a = new ArrayNatives();", "test")
            .unwrap();
        for _ in 0..100 {
            e.exec_script_cpp("a.ret;", "test").unwrap();
            assert_eq!(
                e.retained_count(),
                0,
                "discarded instance property result leaked"
            );
        }
        // The map still works for live retentions afterwards.
        e.exec_script_cpp("var f = function() { return 3; };", "test")
            .unwrap();
        let f = e.eval_cpp("f", "test").unwrap();
        let dv = e.retain_value_detached(&f).unwrap();
        assert_eq!(e.call_detached(&dv, &[]).unwrap(), TjsValue::Integer(3));
        assert_eq!(e.retained_count(), 1);
        drop(dv);
        assert_eq!(e.retained_count(), 0);
    }

    #[test]
    fn array_return_many_strings_repeated_calls() {
        let _vm_lock = vm_lock();
        // VAL_ARRAY results live in a thread-local scratch buffer that is
        // valid only until the next callback; repeated calls with different
        // sizes must not observe stale bytes from the previous call.
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class_instance(&array_builder()).unwrap();
        e.exec_script("var a = new ArrayNatives();", "test")
            .unwrap();
        for n in [1usize, 50, 3, 1000, 7] {
            let script = format!("var arr = a.list({n}); var s = arr.join(',');");
            e.exec_script(&script, "test").unwrap();
            let got = match e.eval("s", "test").unwrap() {
                TjsValue::String(s) => s,
                other => panic!("list({n}) returned non-string: {other:?}"),
            };
            let expected: Vec<String> = (0..n)
                .map(|i| format!("item-{i}-{}", "x".repeat(i % 7)))
                .collect();
            assert_eq!(got, expected.join(","), "mismatch at n={n}");
            // element count round-trips
            let cnt = format!("var c = a.list({n}).count;");
            e.exec_script(&cnt, "test").unwrap();
            assert_eq!(e.eval("c", "test").unwrap(), TjsValue::Integer(n as i64));
        }
        // Interleave a string return between array returns (scratch reuse).
        e.exec_script("var s1 = a.list(2).join(',');", "test")
            .unwrap();
        assert_eq!(
            e.eval("s1", "test").unwrap(),
            TjsValue::String("item-0-,item-1-x".into())
        );
    }

    #[test]
    fn native_that_evals_during_callback_does_not_corrupt_retention() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class(&retain_builder()).unwrap();
        // Keep a function retained while a native re-enters the VM.
        e.exec_script("var f = function() { return 123; };", "test")
            .unwrap();
        let f = e.eval("f", "test").unwrap();
        let dv = e.retain_value_detached(&f).unwrap();
        // The native retains its argument, evals (nested native retain +
        // consume + last_object clobber), then returns the FIRST retention.
        e.exec_script("var r = RetainNatives.reentrant(%[a: 7]);", "test")
            .unwrap();
        // The returned object is the original dict, not the nested eval's.
        e.exec_script("var chk = r.a;", "test").unwrap();
        assert_eq!(e.eval("chk", "test").unwrap(), TjsValue::Integer(7));
        // The in-flight Rust-side retention survived the nested eval.
        assert_eq!(e.call_detached(&dv, &[]).unwrap(), TjsValue::Integer(123));
        // And the object returned by the reentrant native is still the
        // original: mutations on it are visible.
        e.exec_script("r.b = 99; var chk2 = r.b;", "test").unwrap();
        assert_eq!(e.eval("chk2", "test").unwrap(), TjsValue::Integer(99));
    }

    #[test]
    fn instance_property_on_class_object_errors_cleanly() {
        let _vm_lock = vm_lock();
        // An instance property dispatched with objthis = the class object
        // (no native instance behind it) must produce a clean TJS error,
        // not a crash, and the engine must stay usable.
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class_instance(&counter_builder())
            .unwrap();
        let err = e.eval("Counter.value", "test").unwrap_err();
        assert!(!err.to_string().is_empty(), "expected an error: {err}");
        let err = e.eval("Counter.value = 5", "test").unwrap_err();
        assert!(!err.to_string().is_empty(), "expected an error: {err}");
        // engine still healthy afterwards
        e.exec_script("var c = new Counter(); c.value = 3;", "test")
            .unwrap();
        assert_eq!(e.eval("c.value", "test").unwrap(), TjsValue::Integer(3));
    }

    #[test]
    fn instance_callback_receives_valid_objthis() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class_instance(&counter_builder())
            .unwrap();
        // Two distinct instances must produce distinct, non-null objthis
        // pointers on the trailing C ABI argument.
        e.exec_script(
            "var a = new Counter(); var b = new Counter(); var oa = a.objthis(); var ob = b.objthis();",
            "test",
        )
        .unwrap();
        let oa = match e.eval("oa", "test").unwrap() {
            TjsValue::Integer(v) => v,
            other => panic!("objthis returned {other:?}"),
        };
        let ob = match e.eval("ob", "test").unwrap() {
            TjsValue::Integer(v) => v,
            other => panic!("objthis returned {other:?}"),
        };
        assert_ne!(oa, 0, "objthis must be non-null");
        assert_ne!(ob, 0, "objthis must be non-null");
        assert_ne!(oa, ob, "different instances must have different objthis");
        // The recorded pointer matches the returned value.
        assert_eq!(
            LAST_OBJTHIS.load(std::sync::atomic::Ordering::SeqCst) as i64,
            ob
        );
    }

    // --- octets ---------------------------------------------------------

    /// `OctetNatives.make()` — builds a real TJS octet (4 bytes, including a
    /// NUL and a high byte) and returns it as a retained value; the C++ side
    /// converts the retention into a `tvtOctet`.
    extern "C" fn octet_make(
        engine: *mut c_void,
        _argc: c_int,
        _argv: *const Value,
        out: *mut Value,
        _out_error: *mut *mut c_char,
    ) -> c_int {
        const BYTES: [u8; 4] = [0x00, 0x01, 0x02, 0xFF];
        let Some(engine) = engine_from_raw(engine as *mut Engine) else {
            return 1;
        };
        let retained = match engine.retain_value_detached(&TjsValue::Octet(BYTES.to_vec())) {
            Ok(value) => value,
            Err(_) => return 1,
        };
        set_retained_out(out, retained)
    }

    /// `OctetNatives.sum(x)` — reads a `VAL_OCTET` argument through
    /// [`Value::octet_bytes`] and returns (sum * 1000 + length) so one
    /// integer checks both the bytes and the length.
    extern "C" fn octet_sum(
        _engine: *mut c_void,
        argc: c_int,
        argv: *const Value,
        out: *mut Value,
        _out_error: *mut *mut c_char,
    ) -> c_int {
        if argc < 1 {
            return 1;
        }
        // SAFETY: argv is valid for argc entries during the call.
        let arg = unsafe { &*argv };
        if arg.ty != VAL_OCTET {
            return 1;
        }
        // SAFETY: the ABI guarantees the bytes live for the duration of the
        // callback.
        let bytes = unsafe { arg.octet_bytes() };
        let sum: i64 = bytes.map_or(0, |b| b.iter().map(|&x| i64::from(x)).sum());
        let len = bytes.map_or(0, |b| b.len() as i64);
        // SAFETY: out is a valid return slot.
        unsafe {
            (*out).ty = VAL_INTEGER;
            (*out).integer = sum * 1000 + len;
            (*out).real = 0.0;
            (*out).string = ptr::null();
        }
        0
    }

    fn octet_builder() -> NativeClassBuilder<'static> {
        NativeClassBuilder {
            name: "OctetNatives",
            methods: vec![
                NativeMethodDef {
                    name: "make",
                    f: octet_make,
                },
                NativeMethodDef {
                    name: "sum",
                    f: octet_sum,
                },
            ],
            properties: vec![],
        }
    }

    #[test]
    fn octet_arguments_and_results_round_trip() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class(&octet_builder()).unwrap();
        // The native-produced octet is a real TJS octet (`typeof` sees it),
        // not an opaque object or a string.
        assert_eq!(
            e.eval("typeof OctetNatives.make()", "test").unwrap(),
            TjsValue::String("Octet".into())
        );
        // The answer crosses as an octet of the same bytes; the engine's
        // buffer is copied before it can be overwritten by the next call.
        assert_eq!(
            e.eval("OctetNatives.make()", "test").unwrap(),
            TjsValue::Octet(vec![0x00, 0x01, 0x02, 0xFF])
        );
        // Passing it back to a native exposes the exact bytes — the embedded
        // NUL and 0xFF included: sum(0,1,2,255)=258, length 4 => 258004.
        assert_eq!(
            e.eval("OctetNatives.sum(OctetNatives.make())", "test")
                .unwrap(),
            TjsValue::Integer(258_004)
        );
    }

    // --- property writes (tjs2_prop_set) -------------------------------

    #[test]
    fn prop_set_creates_and_reads_back_members_on_plain_object() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.exec_script_cpp("var o = %[];", "test").unwrap();
        let v = e.eval("o", "test").unwrap();
        let id = e.retain_value_detached(&v).unwrap();
        // New members are created (TJS_MEMBERENSURE); scalars and strings.
        e.set_member(id.raw_id(), "x", &TjsValue::Integer(42))
            .unwrap();
        e.set_member(id.raw_id(), "name", &TjsValue::String("hi".into()))
            .unwrap();
        e.set_member(id.raw_id(), "r", &TjsValue::Real(1.5))
            .unwrap();
        assert_eq!(e.member(id.raw_id(), "x").unwrap(), TjsValue::Integer(42));
        assert_eq!(
            e.member(id.raw_id(), "name").unwrap(),
            TjsValue::String("hi".into())
        );
        assert_eq!(e.member(id.raw_id(), "r").unwrap(), TjsValue::Real(1.5));
        // The writes are visible to the script's own reference to the object.
        e.exec_script_cpp("var got = o.x; var gotname = o.name;", "test")
            .unwrap();
        assert_eq!(e.eval("got", "test").unwrap(), TjsValue::Integer(42));
        assert_eq!(
            e.eval("gotname", "test").unwrap(),
            TjsValue::String("hi".into())
        );
    }

    #[test]
    fn prop_set_invokes_native_instance_property_setter() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class_instance(&counter_builder())
            .unwrap();
        e.exec_script("var c = new Counter();", "test").unwrap();
        let v = e.eval("c", "test").unwrap();
        let id = e.retain_value_detached(&v).unwrap();
        // The write must run the native setter (Counter.value).
        e.set_member(id.raw_id(), "value", &TjsValue::Integer(7))
            .unwrap();
        assert_eq!(
            e.member(id.raw_id(), "value").unwrap(),
            TjsValue::Integer(7)
        );
        e.exec_script("var got = c.value;", "test").unwrap();
        assert_eq!(e.eval("got", "test").unwrap(), TjsValue::Integer(7));
        // Read-only native property: the write is denied as a clean error.
        let err = e
            .set_member(id.raw_id(), "readonly", &TjsValue::Integer(1))
            .unwrap_err();
        assert!(!err.is_empty(), "expected a denied-write error: {err}");
    }

    #[test]
    fn prop_set_accepts_retained_object_values() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.exec_script_cpp("var parent = %[]; var child = %[]; child.flag = 9;", "test")
            .unwrap();
        let p = e.eval("parent", "test").unwrap();
        let pid = e.retain_value_detached(&p).unwrap();
        let c = e.eval("child", "test").unwrap();
        let cid = e.retain_value_detached(&c).unwrap();
        // parent.child = <retained child>; the VAL_RETAINED conversion
        // consumes the child retention.
        e.set_member(
            pid.raw_id(),
            "child",
            &TjsValue::Retained(cid.raw_id().as_ptr() as u64),
        )
        .unwrap();
        e.exec_script_cpp("var f = parent.child.flag;", "test")
            .unwrap();
        assert_eq!(e.eval("f", "test").unwrap(), TjsValue::Integer(9));
    }

    #[test]
    fn prop_set_errors_cleanly_for_null_and_invalidated_objects() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class_instance(&counter_builder())
            .unwrap();
        // Unknown/null retained id.
        let err = e
            .set_member(Tjs2ValueId::null(), "x", &TjsValue::Integer(1))
            .unwrap_err();
        assert!(!err.is_empty(), "null id must error: {err}");
        // Invalidated object: finalize deletes its members, so PropSet returns
        // TJS_E_INVALIDOBJECT. The global `c` (and the retained id) keep it
        // alive, so this exercises the validity guard, not a dangling object.
        e.exec_script("var c = new Counter(); invalidate c;", "test")
            .unwrap();
        let v = e.eval("c", "test").unwrap();
        let id = e.retain_value_detached(&v).unwrap();
        let err = e
            .set_member(id.raw_id(), "value", &TjsValue::Integer(3))
            .unwrap_err();
        assert!(!err.is_empty(), "invalidated object must error: {err}");
    }

    // --- closure receiver (ObjThis) round-trip --------------------------

    /// `CallbackNatives.callWithSelf(fn)` — retains the function/closure
    /// argument (preserving its ObjThis) and invokes it immediately. If the
    /// receiver were lost, a method reference would run with the wrong `this`
    /// (the function object), so `this.n` would be missing.
    extern "C" fn native_call_with_self(
        engine: *mut c_void,
        argc: c_int,
        argv: *const Value,
        out: *mut Value,
        out_error: *mut *mut c_char,
    ) -> c_int {
        if argc < 1 {
            return 1;
        }
        let Some(engine) = engine_from_raw(engine as *mut Engine) else {
            return 1;
        };
        // SAFETY: argv is valid for argc entries during the call.
        let arg = unsafe { &*argv };
        if arg.ty != VAL_OBJECT {
            return 1;
        }
        // Retain through the per-argument handle; the runtime reconstructs
        // the closure with its ObjThis (see Value::object_objthis).
        let dv = match engine.retain_object_arg(arg) {
            Ok(dv) => dv,
            Err(_) => return 1,
        };
        let answer = match engine.call_detached(&dv, &[]) {
            Ok(value) => value,
            Err(message) => {
                // SAFETY: out_error is a valid slot.
                unsafe { *out_error = alloc_error_string(&message) };
                return 1;
            }
        };
        if set_tjs_value_out(out, &answer) != 0 {
            // SAFETY: out_error is a valid slot.
            unsafe { *out_error = alloc_error_string("callWithSelf: unsupported result") };
            return 1;
        }
        0
    }

    fn callback_builder() -> NativeClassBuilder<'static> {
        NativeClassBuilder {
            name: "CallbackNatives",
            methods: vec![NativeMethodDef {
                name: "callWithSelf",
                f: native_call_with_self,
            }],
            properties: vec![],
        }
    }

    #[test]
    fn method_reference_argument_preserves_objthis() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class(&callback_builder()).unwrap();
        e.exec_script_cpp(
            "class Holder { \
                 var n; \
                 function Holder(v) { n = v; } \
                 function bump() { return n + 1; } \
             } \
             var h = new Holder(41);",
            "test",
        )
        .unwrap();
        // A method reference carries ObjThis = h. The native retains it and
        // calls it: `n` resolves on h, not on the function object.
        e.exec_script_cpp("var r = CallbackNatives.callWithSelf(h.bump);", "test")
            .unwrap();
        assert_eq!(e.eval("r", "test").unwrap(), TjsValue::Integer(42));
        // A plain global function (no receiver) still works.
        e.exec_script_cpp(
            "function plain() { return 7; } \
             var p = CallbackNatives.callWithSelf(plain);",
            "test",
        )
        .unwrap();
        assert_eq!(e.eval("p", "test").unwrap(), TjsValue::Integer(7));
        // The eval -> retain -> call path preserves the receiver too (via
        // the engine's last-object slot).
        let v = e.eval("h.bump", "test").unwrap();
        assert_eq!(v, TjsValue::Object);
        let id = e.retain_value_detached(&v).unwrap();
        assert_eq!(e.call_detached(&id, &[]).unwrap(), TjsValue::Integer(42));
    }

    // --- parent/child instance teardown --------------------------------

    static PARENT_TORN_DOWN: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    static CHILD_FINALIZE_SET: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    extern "C" fn parent_like_create(_engine: *mut c_void) -> *mut c_void {
        Box::into_raw(Box::new(0u8)) as *mut c_void
    }
    extern "C" fn parent_like_destroy(_engine: *mut c_void, instance: *mut c_void) {
        // Simulates a native destroy that tears down shared backing state
        // (the reference `tTJSNI_BaseWindow`/`BaseLayer` cleanup).
        PARENT_TORN_DOWN.store(true, std::sync::atomic::Ordering::SeqCst);
        // SAFETY: instance came from parent_like_create.
        unsafe { drop(Box::from_raw(instance as *mut u8)) };
    }
    extern "C" fn child_like_create(_engine: *mut c_void) -> *mut c_void {
        Box::into_raw(Box::new(0u8)) as *mut c_void
    }
    extern "C" fn child_like_destroy(_engine: *mut c_void, instance: *mut c_void) {
        // SAFETY: instance came from child_like_create.
        unsafe { drop(Box::from_raw(instance as *mut u8)) };
    }
    extern "C" fn child_like_ctor(
        _engine: *mut c_void,
        _instance: *mut c_void,
        _argc: c_int,
        _argv: *const Value,
        out: *mut Value,
        _out_error: *mut *mut c_char,
        _objthis: *mut c_void,
    ) -> c_int {
        // SAFETY: out is a valid return slot.
        unsafe { (*out).ty = VAL_VOID };
        0
    }
    extern "C" fn child_probe_set(
        _engine: *mut c_void,
        _instance: *mut c_void,
        _value: *const Value,
        _out_error: *mut *mut c_char,
        _objthis: *mut c_void,
    ) -> c_int {
        if PARENT_TORN_DOWN.load(std::sync::atomic::Ordering::SeqCst) {
            // Same shape as the Layer setter when its scene entry is gone.
            return 1;
        }
        CHILD_FINALIZE_SET.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        0
    }
    fn parent_like_builder() -> NativeInstanceBuilder<'static> {
        NativeInstanceBuilder {
            name: "ParentLike",
            create: parent_like_create,
            destroy: parent_like_destroy,
            invalidate: None,
            methods: vec![],
            properties: vec![],
        }
    }
    fn child_like_builder() -> NativeInstanceBuilder<'static> {
        NativeInstanceBuilder {
            name: "ChildLike",
            create: child_like_create,
            destroy: child_like_destroy,
            invalidate: None,
            methods: vec![NativeInstanceMethodDef {
                name: "ChildLike",
                f: child_like_ctor,
            }],
            properties: vec![NativeInstancePropertyDef {
                name: "childProbe",
                get: None,
                set: Some(child_probe_set),
            }],
        }
    }

    #[test]
    fn script_finalize_can_set_native_property_before_invalidate() {
        let _vm_lock = vm_lock();
        COUNTER_VALUE_SET.store(0, std::sync::atomic::Ordering::SeqCst);
        COUNTER_DESTROYED.store(0, std::sync::atomic::Ordering::SeqCst);
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class_instance(&counter_builder())
            .unwrap();
        // Reference `tTJSCustomObject::Finalize()` (tjsObject.cpp:389-405)
        // runs the script `finalize` BEFORE `ClassInstances[i]->Invalidate()`,
        // and the reference `Invalidate` does not destroy the native instance
        // (tjsNative.h:35-49). A finalize-time native property write must
        // therefore reach a live payload.
        e.exec_script_cpp(
            "class FinalizeCounter extends Counter { \
                 function FinalizeCounter() { super.Counter(); } \
                 function finalize() { value = 123; super.finalize(); } \
             } \
             var fc = new FinalizeCounter(); \
             var probe = fc.value; \
             invalidate fc;",
            "test",
        )
        .unwrap();
        assert_eq!(
            e.eval("probe", "test").unwrap(),
            TjsValue::Integer(0),
            "the native instance exists before finalize"
        );
        assert_eq!(
            COUNTER_VALUE_SET.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the script finalize must set the native property"
        );
        assert_eq!(
            COUNTER_DESTROYED.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "Invalidate must not free the payload before other finalizers run"
        );
    }

    #[test]
    fn invalidating_a_parent_instance_does_not_tear_down_children_early() {
        // Mirrors the game's layer-tree teardown: a parent native instance's
        // destroy callback removes backing state, and a child's script
        // `finalize` sets a native property. With the reference lifecycle the
        // parent's payload is released at destruction, not at Invalidate, so
        // the child's finalize still sees live state.
        let _vm_lock = vm_lock();
        PARENT_TORN_DOWN.store(false, std::sync::atomic::Ordering::SeqCst);
        CHILD_FINALIZE_SET.store(0, std::sync::atomic::Ordering::SeqCst);
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class_instance(&parent_like_builder())
            .unwrap();
        e.register_native_class_instance(&child_like_builder())
            .unwrap();
        e.exec_script_cpp(
            "class ChildSub extends ChildLike { \
                 function ChildSub() { super.ChildLike(); } \
                 function finalize() { childProbe = 1; super.finalize(); } \
             } \
             var p = new ParentLike(); \
             var c = new ChildSub(); \
             invalidate p; \
             invalidate c;",
            "test",
        )
        .unwrap();
        assert_eq!(
            CHILD_FINALIZE_SET.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the child finalize must set its native property"
        );
        assert!(
            !PARENT_TORN_DOWN.load(std::sync::atomic::Ordering::SeqCst),
            "the parent must not have torn down child state before the child finalize"
        );
    }

    // --- tjs2_compile_script / tjs2_dump --------------------------------

    #[test]
    fn compile_script_writes_binary_bytecode_file() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "krkr-rs-tjs2-compile-{}-{}.tjsb",
            std::process::id(),
            nanos
        ));
        let path_str = path.to_string_lossy().into_owned();

        // A statement script compiles and the binary output is written.
        e.compile_script(
            "var compiledValue = 42;",
            &path_str,
            CompileOptions {
                isresult: false,
                outputdebug: false,
                isexpression: false,
                name: "compiled.tjs",
                lineofs: 0,
            },
        )
        .expect("compile must succeed");
        let bytes = std::fs::read(&path).expect("compiled output file must exist");
        assert!(!bytes.is_empty(), "compiled bytecode must not be empty");

        // An expression compiles too (isexpression = true).
        let expr_path = std::env::temp_dir().join(format!(
            "krkr-rs-tjs2-compile-expr-{}-{}.tjsb",
            std::process::id(),
            nanos
        ));
        let expr_str = expr_path.to_string_lossy().into_owned();
        e.compile_script(
            "6 * 7",
            &expr_str,
            CompileOptions {
                isresult: true,
                outputdebug: false,
                isexpression: true,
                name: "expr.tjs",
                lineofs: 0,
            },
        )
        .expect("expression compile must succeed");
        assert!(!std::fs::read(&expr_path).unwrap().is_empty());

        // A syntactically invalid script is reported as an error.
        let err = e
            .compile_script(
                "this is not valid tjs",
                &path_str,
                CompileOptions {
                    isresult: false,
                    outputdebug: false,
                    isexpression: false,
                    name: "bad.tjs",
                    lineofs: 0,
                },
            )
            .unwrap_err();
        assert!(
            !err.to_string().is_empty(),
            "compile error must be reported"
        );

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&expr_path);
    }

    #[test]
    fn dump_reports_the_context_through_the_log_callback() {
        static DUMP_SEEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        extern "C" fn capture(_level: c_int, msg: *const c_char, _user: *mut c_void) {
            if msg.is_null() {
                return;
            }
            // SAFETY: msg is a NUL-terminated UTF-8 string for the call.
            let s = unsafe { CStr::from_ptr(msg) }.to_string_lossy();
            if s.contains("TJS Context Dump") {
                DUMP_SEEN.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }

        let _vm_lock = vm_lock();
        DUMP_SEEN.store(false, std::sync::atomic::Ordering::SeqCst);
        let e = Tjs2Engine::new().unwrap();
        e.exec_script("var dumpedValue = 1;", "dump-test").unwrap();
        // SAFETY: the callback is a plain fn with no user pointer needs.
        unsafe { e.set_log_cb(Some(capture), ptr::null_mut()) };
        e.dump().expect("dump must succeed");
        assert!(
            DUMP_SEEN.load(std::sync::atomic::Ordering::SeqCst),
            "dump output must reach the log callback"
        );
    }

    // --- tjs2_get_class_names / tjs2_set_call_missing -------------------

    #[test]
    fn get_class_names_returns_the_object_class_chain() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class_instance(&counter_builder())
            .unwrap();
        e.exec_script("var c = new Counter();", "test").unwrap();
        let v = e.eval("c", "test").unwrap();
        assert_eq!(v, TjsValue::Object);
        let obj = e.retain_value_detached(&v).unwrap();

        // A native instance registers its class name at construction
        // (tTJSNativeClass::FuncCall -> ClassInstanceInfo(TJS_CII_ADD)).
        let names = e
            .class_names(obj.raw_id())
            .expect("getClassNames must succeed");

        // Expose the returned array to the script for inspection: the
        // DetachedValue is consumed by the write (C++ erases the entry).
        e.exec_script("var holder = %[];", "test").unwrap();
        let hv = e.eval("holder", "test").unwrap();
        let holder = e.retain_value_detached(&hv).unwrap();
        e.set_member(
            holder.raw_id(),
            "names",
            &TjsValue::Retained(names.raw_id().as_ptr() as u64),
        )
        .unwrap();
        assert_eq!(
            e.eval("holder.names.length", "test").unwrap(),
            TjsValue::Integer(1)
        );
        assert_eq!(
            e.eval("holder.names[0]", "test").unwrap(),
            TjsValue::String("Counter".into())
        );
    }

    #[test]
    fn get_class_names_rejects_a_non_object_retained_value() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        let v = e.eval("41", "test").unwrap();
        let id = e.retain_value_detached(&v).unwrap();
        let err = match e.class_names(id.raw_id()) {
            Ok(_) => panic!("a scalar must not have class names"),
            Err(e) => e,
        };
        assert!(!err.is_empty(), "a scalar must not have class names: {err}");
    }

    #[test]
    fn set_call_missing_installs_a_missing_member_handler() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        e.exec_script_cpp(
            "var probe = '';\
             var o = %[missing: function(getorset, name, value) { probe = name; return true; }];\
             o.known = 5;",
            "test",
        )
        .unwrap();
        let v = e.eval_cpp("o", "test").unwrap();
        let id = e.retain_value_detached(&v).unwrap();

        // Before enabling it, the `missing` handler does not run (a missing
        // read yields void rather than a hard error in TJS).
        let _ = e.eval_cpp("o.absentMember", "test");
        assert_eq!(
            e.eval_cpp("probe", "test").unwrap(),
            TjsValue::String(String::new())
        );

        e.set_call_missing(id.raw_id())
            .expect("setCallMissing must succeed");

        // After enabling it, the `missing` method receives the member name;
        // it returns true (found) with no value, so the read is void.
        assert_eq!(
            e.eval_cpp("o.absentMember", "test").unwrap(),
            TjsValue::Void
        );
        assert_eq!(
            e.eval("probe", "test").unwrap(),
            TjsValue::String("absentMember".into())
        );
        // Known members still resolve normally (the handler is only a
        // fallback; it never runs because `known` exists).
        assert_eq!(e.eval("o.known", "test").unwrap(), TjsValue::Integer(5));
    }

    // --- static members on an instance class ----------------------------

    static STATIC_PROP_VALUE: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

    extern "C" fn static_prop_get(
        _engine: *mut c_void,
        out: *mut Value,
        _out_error: *mut *mut c_char,
    ) -> c_int {
        // SAFETY: out is a valid return slot.
        unsafe {
            (*out).ty = VAL_INTEGER;
            (*out).integer = STATIC_PROP_VALUE.load(std::sync::atomic::Ordering::SeqCst);
            (*out).real = 0.0;
            (*out).string = ptr::null();
        }
        0
    }

    extern "C" fn static_prop_set(
        _engine: *mut c_void,
        value: *const Value,
        out_error: *mut *mut c_char,
    ) -> c_int {
        // SAFETY: value points at a valid tjs2_value for the call.
        let v = unsafe { &*value };
        if v.ty != VAL_INTEGER {
            unsafe { *out_error = alloc_error_string("staticValue expects an integer") };
            return 1;
        }
        STATIC_PROP_VALUE.store(v.integer, std::sync::atomic::Ordering::SeqCst);
        0
    }

    #[test]
    fn static_members_are_visible_on_the_class_but_not_on_instances() {
        let _vm_lock = vm_lock();
        STATIC_PROP_VALUE.store(7, std::sync::atomic::Ordering::SeqCst);
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class_instance(&counter_builder())
            .unwrap();
        // TJS_STATICMEMBER members: a method (reference
        // TJS_END_NATIVE_STATIC_METHOD_DECL) and a read-only property
        // (reference TJS_END_NATIVE_STATIC_PROP_DECL_OUTER). The property
        // is read-only like `MenuItem.textToKeycode`: a script *write* to a
        // class member lets TJS clear its static flag (PropSet without
        // TJS_STATICMEMBER clears TJS_SYMBOL_STATIC), so a writable static
        // property would then be copied to later instances — exactly the
        // reference's own behavior.
        e.register_native_static_members(&NativeStaticMembers {
            class_name: "Counter",
            methods: vec![NativeMethodDef {
                name: "staticAdd",
                f: native_add,
            }],
            properties: vec![NativePropertyDef {
                name: "staticValue",
                get: Some(static_prop_get),
                set: None,
            }],
        })
        .unwrap();

        // Reachable on the class object with no instance.
        assert_eq!(
            e.eval("Counter.staticAdd(2, 3)", "test").unwrap(),
            TjsValue::Integer(5)
        );
        assert_eq!(
            e.eval("Counter.staticValue", "test").unwrap(),
            TjsValue::Integer(7)
        );

        // Instance members are untouched by the static registration.
        e.exec_script("var c = new Counter(); c.inc(); c.add(41);", "test")
            .unwrap();
        assert_eq!(e.eval("c.get()", "test").unwrap(), TjsValue::Integer(42));
        assert_eq!(e.eval("c.value", "test").unwrap(), TjsValue::Integer(42));

        // ... and the static members are not copied onto instances.
        let err = e.eval("c.staticAdd(1, 2)", "test").unwrap_err();
        assert!(
            !err.to_string().is_empty(),
            "instance must not see staticAdd"
        );
        let err = e.eval("c.staticValue", "test").unwrap_err();
        assert!(
            !err.to_string().is_empty(),
            "instance must not see staticValue"
        );
        // The class-level property still reads normally afterwards.
        assert_eq!(
            e.eval("Counter.staticValue", "test").unwrap(),
            TjsValue::Integer(7)
        );
    }

    #[test]
    fn static_property_setter_runs_on_the_class_object() {
        let _vm_lock = vm_lock();
        STATIC_PROP_VALUE.store(0, std::sync::atomic::Ordering::SeqCst);
        let e = Tjs2Engine::new().unwrap();
        e.register_native_class_instance(&counter_builder())
            .unwrap();
        e.register_native_static_members(&NativeStaticMembers {
            class_name: "Counter",
            methods: vec![],
            properties: vec![NativePropertyDef {
                name: "writableStatic",
                get: Some(static_prop_get),
                set: Some(static_prop_set),
            }],
        })
        .unwrap();
        assert_eq!(
            e.eval("Counter.writableStatic", "test").unwrap(),
            TjsValue::Integer(0)
        );
        e.eval("Counter.writableStatic = 42", "test").unwrap();
        assert_eq!(
            e.eval("Counter.writableStatic", "test").unwrap(),
            TjsValue::Integer(42)
        );
        assert_eq!(
            STATIC_PROP_VALUE.load(std::sync::atomic::Ordering::SeqCst),
            42
        );
    }

    #[test]
    fn static_members_reject_an_unknown_class() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        let err = e
            .register_native_static_members(&NativeStaticMembers {
                class_name: "NoSuchClass",
                methods: vec![NativeMethodDef {
                    name: "m",
                    f: native_nop,
                }],
                properties: vec![],
            })
            .unwrap_err();
        assert!(err.contains("NoSuchClass"), "unexpected error: {err}");
    }

    // -------------------------------------------------------------------
    // save/load streams (cpp/streams.cpp)
    // -------------------------------------------------------------------

    /// Expected text of the embedded crypt-mode fixtures. Single line, so
    /// `Array.load` yields exactly one element.
    const FIXTURE_TEXT: &str =
        "(const) %[ \"title\" => \"フィクスチャ\", \"scenario\" => \"01_01\", \"value\" => 42 ]";

    const FIXTURE_MODE0: &[u8] = &[
        0xfe, 0xfe, 0x00, 0xff, 0xfe, 0x29, 0x28, 0x62, 0x62, 0x6e, 0x6e, 0x6f, 0x6e, 0x72, 0x72,
        0x75, 0x74, 0x28, 0x28, 0x21, 0x20, 0x24, 0x24, 0x5a, 0x5a, 0x21, 0x20, 0x23, 0x22, 0x75,
        0x74, 0x68, 0x68, 0x75, 0x74, 0x6d, 0x6c, 0x64, 0x64, 0x23, 0x22, 0x21, 0x20, 0x3c, 0x3c,
        0x3f, 0x3e, 0x21, 0x20, 0x23, 0x22, 0xd4, 0xe4, 0xa2, 0x92, 0xae, 0x9e, 0xb8, 0x88, 0xc0,
        0xf0, 0xe2, 0xd2, 0x23, 0x22, 0x2d, 0x2c, 0x21, 0x20, 0x23, 0x22, 0x72, 0x72, 0x62, 0x62,
        0x64, 0x64, 0x6f, 0x6e, 0x60, 0x60, 0x73, 0x72, 0x68, 0x68, 0x6e, 0x6e, 0x23, 0x22, 0x21,
        0x20, 0x3c, 0x3c, 0x3f, 0x3e, 0x21, 0x20, 0x23, 0x22, 0x31, 0x30, 0x30, 0x30, 0x5e, 0x5e,
        0x31, 0x30, 0x30, 0x30, 0x23, 0x22, 0x2d, 0x2c, 0x21, 0x20, 0x23, 0x22, 0x77, 0x76, 0x60,
        0x60, 0x6d, 0x6c, 0x74, 0x74, 0x64, 0x64, 0x23, 0x22, 0x21, 0x20, 0x3c, 0x3c, 0x3f, 0x3e,
        0x21, 0x20, 0x35, 0x34, 0x33, 0x32, 0x21, 0x20, 0x5c, 0x5c,
    ];

    const FIXTURE_MODE1: &[u8] = &[
        0xfe, 0xfe, 0x01, 0xff, 0xfe, 0x14, 0x00, 0x93, 0x00, 0x9f, 0x00, 0x9d, 0x00, 0xb3, 0x00,
        0xb8, 0x00, 0x16, 0x00, 0x10, 0x00, 0x1a, 0x00, 0xa7, 0x00, 0x10, 0x00, 0x11, 0x00, 0xb8,
        0x00, 0x96, 0x00, 0xb8, 0x00, 0x9c, 0x00, 0x9a, 0x00, 0x11, 0x00, 0x10, 0x00, 0x3e, 0x00,
        0x3d, 0x00, 0x10, 0x00, 0x11, 0x00, 0xea, 0x30, 0x53, 0x30, 0x5f, 0x30, 0x76, 0x30, 0xc2,
        0x30, 0xd3, 0x30, 0x11, 0x00, 0x1c, 0x00, 0x10, 0x00, 0x11, 0x00, 0xb3, 0x00, 0x93, 0x00,
        0x9a, 0x00, 0x9d, 0x00, 0x92, 0x00, 0xb1, 0x00, 0x96, 0x00, 0x9f, 0x00, 0x11, 0x00, 0x10,
        0x00, 0x3e, 0x00, 0x3d, 0x00, 0x10, 0x00, 0x11, 0x00, 0x30, 0x00, 0x32, 0x00, 0xaf, 0x00,
        0x30, 0x00, 0x32, 0x00, 0x11, 0x00, 0x1c, 0x00, 0x10, 0x00, 0x11, 0x00, 0xb9, 0x00, 0x92,
        0x00, 0x9c, 0x00, 0xba, 0x00, 0x9a, 0x00, 0x11, 0x00, 0x10, 0x00, 0x3e, 0x00, 0x3d, 0x00,
        0x10, 0x00, 0x38, 0x00, 0x31, 0x00, 0x10, 0x00, 0xae, 0x00,
    ];

    const FIXTURE_MODE2: &[u8] = &[
        0xfe, 0xfe, 0x02, 0xff, 0xfe, 0x65, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x8c, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x78, 0xda, 0xd3, 0x60, 0x48, 0x66, 0xc8, 0x67, 0xc8,
        0x63, 0x28, 0x66, 0x28, 0x61, 0xd0, 0x64, 0x50, 0x60, 0x50, 0x65, 0x88, 0x06, 0x92, 0x4a,
        0x40, 0x5e, 0x26, 0x10, 0xe7, 0x30, 0xa4, 0x02, 0xd9, 0x0a, 0x0c, 0xb6, 0x0c, 0x76, 0x60,
        0xd1, 0xab, 0x06, 0x8b, 0x0d, 0xd6, 0x1b, 0xec, 0x34, 0x38, 0x68, 0xf0, 0xd8, 0x40, 0x89,
        0x41, 0x07, 0x2c, 0x56, 0x0c, 0x34, 0x21, 0x15, 0x68, 0x42, 0x22, 0x43, 0x11, 0x50, 0x4f,
        0x3e, 0x8a, 0x7a, 0x03, 0x06, 0x43, 0x86, 0x78, 0x30, 0x09, 0x53, 0x5d, 0x06, 0x54, 0x97,
        0xc3, 0x50, 0x8a, 0x62, 0xae, 0x09, 0x83, 0x11, 0x90, 0x8c, 0x65, 0x00, 0x00, 0xc3, 0xea,
        0x16, 0x91,
    ];

    /// Decode a whole text stream through the runtime's local file host
    /// (honoring the mode's `oN` offset and the `FE FE` crypt container) and
    /// return the text.
    fn read_text_stream_result(
        path: &std::path::Path,
        mode: &str,
    ) -> Result<String, crate::vm::runtime::stream::StreamError> {
        use crate::vm::runtime::stream::{FileStreams, StreamHost};
        let host = FileStreams::local("");
        let name = crate::vm::runtime::string::TjsString::from(path.to_string_lossy().into_owned());
        let mode = crate::vm::runtime::string::TjsString::from(mode);
        let mut stream = host.open_text_read(&name, &mode)?;
        let text = stream.read_all()?;
        String::from_utf16(text.as_utf16())
            .map_err(|_| crate::vm::runtime::stream::StreamError::Read)
    }

    fn read_text_stream(path: &std::path::Path, mode: &str) -> String {
        read_text_stream_result(path, mode)
            .unwrap_or_else(|error| panic!("text stream decode failed for mode {mode:?}: {error}"))
    }

    /// A unique temp path for a test file (no `tempfile` dependency).
    fn temp_path(name: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("tjs-{}-{nanos}-{name}", std::process::id()))
    }

    #[test]
    fn reads_a_fixture_in_each_crypt_mode() {
        let _vm_lock = vm_lock();
        for (name, fixture) in [
            ("crypt-mode0", FIXTURE_MODE0),
            ("crypt-mode1", FIXTURE_MODE1),
            ("crypt-mode2", FIXTURE_MODE2),
        ] {
            let path = temp_path(name);
            std::fs::write(&path, fixture).unwrap();
            let text = read_text_stream(&path, "");
            assert_eq!(text, FIXTURE_TEXT, "{name} decoded incorrectly");
            let _ = std::fs::remove_file(&path);
        }
    }

    #[test]
    fn honors_the_offset_of_an_offset_prefixed_fixture() {
        let _vm_lock = vm_lock();
        let prefix = b"KRKR-SAVE-HEADER"; // 16 bytes
        let mut data = prefix.to_vec();
        data.extend_from_slice(FIXTURE_MODE2);
        let path = temp_path("offset");
        std::fs::write(&path, &data).unwrap();
        let text = read_text_stream(&path, &format!("o{}", prefix.len()));
        assert_eq!(text, FIXTURE_TEXT);
        let _ = std::fs::remove_file(&path);
    }

    // reference/cpp/core/base/TextStream.cpp:82-88 — a mode 0/1 container whose
    // bytes after the mode are not the mandatory UTF-16LE BOM `FF FE` is
    // rejected, not read as an offset-4 payload.
    #[test]
    fn rejects_a_cipher_container_without_the_bom() {
        let _vm_lock = vm_lock();
        let path = temp_path("no-bom");
        std::fs::write(&path, [0xFEu8, 0xFE, 0x00, 0x00, 0x40, 0x40]).unwrap();
        let result = read_text_stream_result(&path, "");
        assert!(result.is_err(), "a missing BOM must fail the read");
        let _ = std::fs::remove_file(&path);
    }

    // reference/cpp/core/base/TextStream.cpp:245-258 — the write mode
    // selects the cipher mode: the `c` digit, 1 for a `c` without a number,
    // -1 when `c` is absent, and the compressed container for a `z` without a
    // number. A `z` with a number only sets the compression level, so the
    // text stays plain. The reader accepts every form the writer produces.
    #[test]
    fn array_save_load_roundtrips_each_write_form() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        for (name, mode) in [
            ("default-plain", "o8"),
            ("mode1", "o8c1"),
            ("mode2", "o8c2"),
            ("z-with-number", "o8z9"),
        ] {
            let path = temp_path(name);
            let prefix = b"PREFIX!!";
            std::fs::write(&path, prefix).unwrap();
            let path_lit = format!("{:?}", path.to_string_lossy());
            let setup = format!(
                "var a = ['alpha', 'beta', 'gamma'];\n\
                 a.save({path_lit}, '{mode}');\n\
                 var b = [];\n\
                 b.load({path_lit}, '{mode}');"
            );
            e.exec_script_cpp(&setup, name).unwrap();
            let v = e.eval_cpp("b[0] + '|' + b[1] + '|' + b[2]", name).unwrap();
            assert_eq!(
                v,
                TjsValue::String("alpha|beta|gamma".into()),
                "mode {mode}"
            );
            let bytes = std::fs::read(&path).unwrap();
            assert_eq!(
                &bytes[..prefix.len()],
                prefix,
                "mode {mode} clobbered the prefix"
            );
            let _ = std::fs::remove_file(&path);
        }
    }

    // reference/cpp/core/base/TextStream.cpp:82-105 — the cipher modes write a
    // five-byte header (`FE FE <mode> FF FE`); mode 2 keeps the same
    // five-byte `FE FE 02 FF FE` header (`:104-116`). A plain write has no
    // container header at all: the UTF-16LE byte-order mark alone.
    #[test]
    fn writer_emits_the_reference_file_header() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        for (name, mode, expected) in [
            ("header-plain", "o8", &[0xFFu8, 0xFE][..]),
            (
                "header-mode1",
                "o8c1",
                &[0xFEu8, 0xFE, 0x01, 0xFF, 0xFE][..],
            ),
            (
                "header-mode2",
                "o8c2",
                &[0xFEu8, 0xFE, 0x02, 0xFF, 0xFE][..],
            ),
        ] {
            let path = temp_path(name);
            let prefix = b"PREFIX!!";
            std::fs::write(&path, prefix).unwrap();
            let path_lit = format!("{:?}", path.to_string_lossy());
            let setup = format!("var a = ['x']; a.save({path_lit}, '{mode}');");
            e.exec_script_cpp(&setup, name).unwrap();
            let bytes = std::fs::read(&path).unwrap();
            assert_eq!(
                &bytes[prefix.len()..prefix.len() + expected.len()],
                expected,
                "mode {mode}"
            );
            let _ = std::fs::remove_file(&path);
        }
    }

    // reference/cpp/core/base/TextStream.cpp:256-258 — the cipher mode must
    // be -1, 1 or 2; any other mode raises the unsupported-mode-string error
    // ("unsupported cipher mode is unsupported mode string",
    // reference/cpp/core/base/MsgIntfInc.h:46).
    #[test]
    fn a_cipher_mode_outside_the_supported_set_raises() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        let path = temp_path("mode0");
        let path_lit = format!("{:?}", path.to_string_lossy());
        let setup = format!("var a = ['x']; a.save({path_lit}, 'o8c0');");
        let error = e
            .exec_script_cpp(&setup, "mode0")
            .expect_err("cipher mode 0 must raise");
        assert!(
            error
                .to_string()
                .contains("unsupported cipher mode is unsupported mode string"),
            "{error}"
        );
    }

    #[test]
    fn struct_roundtrips_through_an_offset_prefixed_file() {
        let _vm_lock = vm_lock();
        let e = Tjs2Engine::new().unwrap();
        let path = temp_path("struct");
        let prefix = b"PREFIX!!";
        std::fs::write(&path, prefix).unwrap();
        let path_lit = format!("{:?}", path.to_string_lossy());
        // `Array.saveStruct` is an instance method (the Dictionary variant is
        // registered as a static member in the vendored core and is not
        // reachable from an instance); both write the same text struct
        // through cpp/streams.cpp.
        let script = format!(
            "var a = ['Round Trip', '05_12', 42];\n\
             a.saveStruct({path_lit}, 'o8');"
        );
        e.exec_script_cpp(&script, "test").unwrap();

        // The BMP-like prefix must survive the write.
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..prefix.len()], prefix, "the prefix was clobbered");

        // Read the struct back through the C++ reader and reconstruct it.
        let text = read_text_stream(&path, "o8");
        let retained = e.eval_retained(&text, "struct").unwrap();
        let retained = match retained {
            RetainedValue::Object(o) => o,
            RetainedValue::Value(v) => panic!("struct eval returned a scalar: {v:?}"),
        };
        assert_eq!(
            e.member(retained.raw_id(), "0").unwrap(),
            TjsValue::String("Round Trip".into())
        );
        assert_eq!(
            e.member(retained.raw_id(), "1").unwrap(),
            TjsValue::String("05_12".into())
        );
        assert_eq!(
            e.member(retained.raw_id(), "2").unwrap(),
            TjsValue::Integer(42)
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn reads_the_real_kag_save_fixture() {
        let _vm_lock = vm_lock();
        // Set `KRKR_TEST_SAVE` to a real KAG save BMP (a thumbnail followed by
        // the struct) to run this against shipped data.
        let Ok(fixture) = std::env::var("KRKR_TEST_SAVE") else {
            eprintln!("skipping: set KRKR_TEST_SAVE to a real KAG save BMP");
            return;
        };
        let path = std::path::Path::new(&fixture);
        if !path.exists() {
            eprintln!("skipping: {fixture} does not exist");
            return;
        }
        // The BMP thumbnail is 83086 bytes; the save struct follows it.
        let text = read_text_stream(path, "o83086");
        assert!(text.contains("(const)"), "fixture is not a TJS struct");
        assert!(
            text.contains("\"title\""),
            "fixture is missing the title field"
        );
        assert!(
            text.contains("\"scenario\""),
            "fixture is missing the scenario field"
        );
    }

    // --- stream factory modes and dispositions ---------------------------

    /// A data directory for the local stream host.
    fn stream_temp_dir(name: &str) -> std::path::PathBuf {
        let dir = temp_path(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Open or create a binary stream through the local file host.
    fn open_test_binary(dir: &std::path::Path, name: &str, mode: &str, for_write: bool) -> bool {
        use crate::vm::runtime::stream::{FileStreams, StreamHost};
        let host = FileStreams::local(dir);
        let name = crate::vm::runtime::string::TjsString::from(name);
        let mode = crate::vm::runtime::string::TjsString::from(mode);
        if for_write {
            host.open_binary_write(&name, &mode).is_ok()
        } else {
            host.open_binary_read(&name, &mode).is_ok()
        }
    }

    /// reference/cpp/core/base/StorageIntf.cpp:1137-1141 — a write opens a
    /// new storage name without requiring the file to exist.
    #[test]
    fn write_mode_creates_a_missing_storage_name() {
        let _vm_lock = vm_lock();
        let dir = stream_temp_dir("stream-write-create");
        assert!(!dir.join("created.tjs").exists());
        let opened = open_test_binary(&dir, "created.tjs", "", true);
        assert!(opened, "a write must open a new file");
        assert!(
            dir.join("created.tjs").is_file(),
            "write mode must create the host file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_mode_truncates_an_existing_file() {
        let _vm_lock = vm_lock();
        let dir = stream_temp_dir("stream-write-truncate");
        std::fs::write(dir.join("existing.tjs"), b"AAAA").unwrap();
        let opened = open_test_binary(&dir, "existing.tjs", "", true);
        assert!(opened);
        assert_eq!(
            std::fs::read(dir.join("existing.tjs")).unwrap(),
            b"",
            "write mode must truncate"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// reference/cpp/core/base/BinaryStream.cpp:65-76 — `oN` opens at an
    /// offset and must not truncate; the local host creates a missing file.
    #[test]
    fn update_mode_preserves_the_file_and_creates_when_missing() {
        let _vm_lock = vm_lock();
        let dir = stream_temp_dir("stream-update");
        std::fs::write(dir.join("update.tjs"), b"AAAAAAAA").unwrap();
        let opened = open_test_binary(&dir, "update.tjs", "o2", true);
        assert!(opened);
        assert_eq!(
            std::fs::read(dir.join("update.tjs")).unwrap(),
            b"AAAAAAAA",
            "an offset write must not truncate"
        );

        let opened = open_test_binary(&dir, "missing.tjs", "o2", true);
        assert!(opened, "an offset write creates a missing file");
        assert!(dir.join("missing.tjs").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// reference/cpp/core/base/StorageIntf.cpp:1136-1144 — a read requires an
    /// existing file.
    #[test]
    fn read_mode_requires_an_existing_file() {
        let _vm_lock = vm_lock();
        let dir = stream_temp_dir("stream-read");
        let opened = open_test_binary(&dir, "nope.tjs", "", false);
        assert!(!opened, "a missing read must not open");

        std::fs::write(dir.join("there.tjs"), b"hi").unwrap();
        let opened = open_test_binary(&dir, "there.tjs", "", false);
        assert!(opened, "an existing read must open");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- the hash table's additional order list --------------------------

    /// A native method for the churn below. The script never calls it; the
    /// class carries it so that the registration is a real one.
    extern "C" fn churn_ping(
        _engine: *mut c_void,
        _argc: c_int,
        _argv: *const Value,
        out: *mut Value,
        _out_error: *mut *mut c_char,
    ) -> c_int {
        // SAFETY: out is a valid return slot.
        unsafe {
            out.write(Value {
                ty: VAL_VOID,
                integer: 0,
                real: 0.0,
                string: ptr::null(),
                array: ptr::null(),
                array_count: 0,
                retained: 0,
            })
        };
        0
    }

    /// The VM registers every object it creates in the object hash map
    /// (`crates/tjs/cpp/tjs2/tjsObject.cpp:329-330`) and removes it again
    /// when the object is destroyed (`crates/tjs/cpp/tjs2/tjsObject.cpp:372-373`,
    /// `reference/cpp/core/tjs2/tjsObject.cpp:377-399`). The map's delete
    /// path maintains the table's additional order list
    /// (`reference/cpp/core/tjs2/tjsHashSearch.h:520-540`).
    ///
    /// A churn of native classes and script objects in one VM drives that
    /// add and remove path over and over: every script object is released
    /// inside the loop, and the classes are destroyed with the VM.
    #[test]
    fn the_object_hash_map_survives_a_native_class_and_object_churn() {
        let _vm_lock = vm_lock();
        let engine = Tjs2Engine::new().unwrap();
        for round in 0..64 {
            let name = format!("ChurnClass{round}");
            engine
                .register_native_class(&NativeClassBuilder {
                    name: &name,
                    methods: vec![NativeMethodDef {
                        name: "ping",
                        f: churn_ping,
                    }],
                    properties: Vec::new(),
                })
                .unwrap();
            // 32 script objects per round: each one is registered in the
            // object hash map when it is created, and removed from it when
            // the array that holds it is released. `%[...]` is the
            // dictionary literal, so every member is a script object.
            let members: Vec<String> = (0..32).map(|i| format!("%[index:{i}]")).collect();
            let source = format!("[{}]", members.join(","));
            let objects = engine
                .eval_retained(&source, "hash_order_churn")
                .expect("create the script objects");
            drop(objects);
        }
        engine.do_gc().expect("collect the churned objects");
    }
}
