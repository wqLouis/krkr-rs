#![allow(unsafe_code)]

//! The engine-owned shell of a published Rust function.
//!
//! A callable Rust object is handed to the engine as a native function value.
//! The engine owns the shell and releases it exactly once; the shell owns the
//! Rust object and the owner handle, so the object lives as long as the value
//! the engine holds. The callback is the one place the C argument and result
//! structs are read and written.

use std::cell::RefCell;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr;
use std::rc::{Rc, Weak};

use super::{CHandle, GlobalMembers, SharedGlobals, retain_host_object, scope_global};
use crate::vm::codegen::context::ContextType;
use crate::vm::runtime::exec::Machine;
use crate::vm::runtime::exec::throw::boundary_message;
use crate::vm::runtime::object::Dispatch;
use crate::vm::runtime::octet::Octet;
use crate::vm::runtime::string::TjsString;
use crate::vm::runtime::variant::{Closure, Variant};
use crate::{
    DetachedValue, EngineHandle, Tjs2Engine, Tjs2ValueId, VAL_INTEGER, VAL_NULL, VAL_OBJECT,
    VAL_OCTET, VAL_REAL, VAL_RETAINED, VAL_STRING, VAL_VOID, Value,
};

/// The owner handle of one published native function value.
///
/// The VM owns the `Box` behind the pointer and releases it through
/// [`release_host_function`] when the function object is destroyed, so the
/// Rust object and its engine handle live exactly as long as the value the
/// engine holds.
pub(super) struct HostFunction {
    /// The Rust object the value calls.
    object: Rc<dyn Dispatch>,
    /// The receiver the value was published with, when it is a bound method.
    receiver: Option<Rc<dyn Dispatch>>,
    /// A non-owning handle to the engine the value belongs to.
    engine: EngineHandle,
    /// The scope whose globals the object's code runs against.
    globals: Weak<GlobalMembers>,
}

impl HostFunction {
    /// The owner handle of one published function value.
    pub(super) fn new(
        object: Rc<dyn Dispatch>,
        receiver: Option<Rc<dyn Dispatch>>,
        engine: EngineHandle,
        globals: Weak<GlobalMembers>,
    ) -> Self {
        Self {
            object,
            receiver,
            engine,
            globals,
        }
    }
}

// Scratch bytes for a string or octet answer.
//
// The C ABI copies the answer immediately after the callback returns, so the
// bytes only need to outlive this call; a thread-local buffer survives the
// return without allocating a C string per answer.
thread_local! {
    static FUNCTION_BYTES: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Releases a published function's owner handle.
pub(super) extern "C" fn release_host_function(host: *mut c_void) {
    if host.is_null() {
        return;
    }
    // SAFETY: `host` is the `Box<HostFunction>` made by `function_object`;
    // the VM releases it exactly once, from the destructor of the function
    // object.
    drop(unsafe { Box::from_raw(host as *mut HostFunction) });
}

/// Answers a native function callback's failure.
fn report_function_error(out_error: *mut *mut c_char, message: &str) -> c_int {
    if !out_error.is_null() {
        let bytes = message.as_bytes();
        // SAFETY: `tjs2_malloc` is malloc-compatible; the engine frees the
        // buffer with `tjs2_free_string`, and the slot is valid for the call.
        unsafe {
            let buffer = crate::tjs2_malloc(bytes.len() + 1) as *mut u8;
            if !buffer.is_null() {
                ptr::copy_nonoverlapping(bytes.as_ptr(), buffer, bytes.len());
                *buffer.add(bytes.len()) = 0;
                *out_error = buffer as *mut c_char;
            }
        }
    }
    1
}

/// The Rust value an engine argument marshals to.
fn function_argument(
    engine: &Rc<Tjs2Engine>,
    root: &SharedGlobals,
    value: &Value,
) -> Result<Variant, String> {
    match value.ty {
        VAL_VOID => Ok(Variant::Void),
        VAL_INTEGER => Ok(Variant::Integer(value.integer)),
        VAL_REAL => Ok(Variant::Real(value.real)),
        VAL_STRING => {
            let text = if value.string.is_null() {
                String::new()
            } else {
                // SAFETY: a string argument is NUL-terminated UTF-8 owned by
                // the engine and valid for the duration of the callback.
                unsafe { CStr::from_ptr(value.string) }
                    .to_string_lossy()
                    .into_owned()
            };
            Ok(Variant::String(TjsString::from(text)))
        }
        VAL_OCTET => {
            // SAFETY: an octet argument's bytes are owned by the engine and
            // valid for the duration of the callback; using them copies them.
            let bytes = unsafe { value.octet_bytes() }.unwrap_or(&[]).to_vec();
            Ok(Variant::Octet(Octet::from_vec(bytes)))
        }
        VAL_NULL => Ok(Variant::Object(Closure::null())),
        VAL_RETAINED => {
            let id = Tjs2ValueId::from_raw(value.retained as *mut c_void);
            if id.is_null() {
                return Err("the native function received a null retained id".into());
            }
            let retained = engine.duplicate_retained(id)?;
            function_object_value(engine, root, retained, None)
        }
        VAL_OBJECT => {
            let raw = value.object_handle();
            if raw.is_null() {
                return Ok(Variant::Object(Closure::null()));
            }
            let retained = engine.retain_object_detached(Tjs2ValueId::from_raw(raw))?;
            // the two handles are independent facts: a call whose receiver is
            // the callee itself still carries the receiver, and the value it
            // makes prints both, so the receiver is kept even when it names
            // the same object as the handle above
            let receiver = value.object_objthis();
            let receiver = if receiver.is_null() {
                None
            } else {
                Some(engine.retain_object_detached(Tjs2ValueId::from_raw(receiver))?)
            };
            function_object_value(engine, root, retained, receiver)
        }
        other => Err(format!(
            "the native function received an unknown value type {other}"
        )),
    }
}

/// The object value a retained engine object and its receiver make.
fn function_object_value(
    engine: &Rc<Tjs2Engine>,
    root: &SharedGlobals,
    retained: DetachedValue,
    receiver: Option<DetachedValue>,
) -> Result<Variant, String> {
    let object: Rc<dyn Dispatch> = Rc::new(
        CHandle::with_root(Rc::clone(engine), retained, Rc::clone(root))
            .map_err(|error| error.to_string())?,
    );
    let receiver = match receiver {
        Some(retained) => Some(Rc::new(
            CHandle::with_root(Rc::clone(engine), retained, Rc::clone(root))
                .map_err(|error| error.to_string())?,
        ) as Rc<dyn Dispatch>),
        None => None,
    };
    Ok(Variant::Object(Closure::with(Some(object), receiver)))
}

/// Writes a native function's answer into the C result slot.
fn write_function_answer(
    engine: &Rc<Tjs2Engine>,
    root: &SharedGlobals,
    answer: Variant,
    out: *mut Value,
) -> Result<(), String> {
    let mut value = Value {
        ty: VAL_VOID,
        integer: 0,
        real: 0.0,
        string: ptr::null(),
        array: ptr::null(),
        array_count: 0,
        retained: 0,
    };
    match answer {
        Variant::Void => {}
        Variant::Integer(integer) => {
            value.ty = VAL_INTEGER;
            value.integer = integer;
        }
        Variant::Real(real) => {
            value.ty = VAL_REAL;
            value.real = real;
        }
        Variant::String(text) => {
            value.ty = VAL_STRING;
            FUNCTION_BYTES.with(|scratch| {
                let mut scratch = scratch.borrow_mut();
                scratch.clear();
                scratch.extend_from_slice(text.to_string().as_bytes());
                scratch.push(0);
                value.string = scratch.as_ptr() as *const c_char;
            });
        }
        Variant::Octet(octet) => {
            let length = c_int::try_from(octet.as_slice().len())
                .map_err(|_| "an octet answer is too long".to_string())?;
            value.ty = VAL_OCTET;
            value.array_count = length;
            FUNCTION_BYTES.with(|scratch| {
                let mut scratch = scratch.borrow_mut();
                scratch.clear();
                scratch.extend_from_slice(octet.as_slice());
                value.string = scratch.as_ptr() as *const c_char;
            });
        }
        Variant::Object(closure) => match closure.object() {
            None => value.ty = VAL_NULL,
            Some(object) => {
                let retained = match object.engine_id() {
                    Some(id) => engine.duplicate_retained(id)?,
                    None => retain_host_object(engine, object, root)
                        .map_err(|error| error.to_string())?,
                };
                value.ty = VAL_RETAINED;
                value.retained = retained.raw_id().as_ptr() as usize;
                // The native side consumes the retention when it copies the
                // value; dropping the handle now would release it first.
                std::mem::forget(retained);
            }
        },
    }
    // SAFETY: `out` is the native result slot for this callback, valid until
    // the callback returns.
    unsafe { ptr::write(out, value) };
    Ok(())
}

/// The callback behind every published native function value.
pub(super) extern "C" fn dispatch_host_function(
    engine: *mut c_void,
    host: *mut c_void,
    construct: c_int,
    objthis: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    if host.is_null() {
        return report_function_error(out_error, "the Rust function is gone");
    }
    if out.is_null() {
        return report_function_error(out_error, "the native function has no result slot");
    }
    if argc < 0 || (argc > 0 && argv.is_null()) {
        return report_function_error(out_error, "the native function's arguments are invalid");
    }
    // SAFETY: `host` is the `Box<HostFunction>` the VM owns for this call.
    let host = unsafe { &*(host as *const HostFunction) };
    if engine.is_null() || engine != host.engine.raw().cast::<c_void>() {
        return report_function_error(
            out_error,
            "the native function belongs to a different engine",
        );
    }
    let Some(engine) = host.engine.upgrade() else {
        return report_function_error(out_error, "the native function's engine is gone");
    };
    let engine = Rc::new(engine);
    let Some(root) = host.globals.upgrade() else {
        return report_function_error(
            out_error,
            "the script scope of this native function is gone",
        );
    };

    let count = match usize::try_from(argc) {
        Ok(count) => count,
        Err(error) => {
            return report_function_error(
                out_error,
                &format!("the native function's argument count is out of range: {error}"),
            );
        }
    };
    let mut arguments = Vec::with_capacity(count);
    for index in 0..count {
        // SAFETY: the native side passes `argc` valid argument entries for the
        // call.
        let value = unsafe { &*argv.add(index) };
        match function_argument(&engine, &root, value) {
            Ok(value) => arguments.push(value),
            Err(error) => return report_function_error(out_error, &error),
        }
    }

    let receiver: Option<Rc<dyn Dispatch>> = if objthis.is_null() {
        None
    } else {
        let retained = match engine.retain_object_detached(Tjs2ValueId::from_raw(objthis)) {
            Ok(retained) => retained,
            Err(error) => return report_function_error(out_error, &error),
        };
        match CHandle::with_root(Rc::clone(&engine), retained, Rc::clone(&root)) {
            Ok(handle) => Some(Rc::new(handle) as Rc<dyn Dispatch>),
            Err(error) => return report_function_error(out_error, &error.to_string()),
        }
    };
    // A published bound method keeps the receiver it was published with; an
    // explicit receiver from the engine is the fallback for an unbound value.
    let receiver = match &host.receiver {
        Some(receiver) => Some(Rc::clone(receiver)),
        None => receiver,
    };
    let global: Option<Rc<dyn Dispatch>> =
        scope_global(&root).map(|global| global as Rc<dyn Dispatch>);

    let empty = TjsString::new();
    let answer = if construct != 0 {
        match host.object.context() {
            Some(context) if context.kind() == ContextType::Property => {
                Err("a property is not callable".to_string())
            }
            Some(context) => {
                let machine = match &global {
                    Some(global) => Machine::with_global(Rc::clone(global)),
                    None => Machine::new(),
                };
                context
                    .construct(&machine, &arguments)
                    .map_err(|unwind| boundary_message(&unwind))
            }
            None => host
                .object
                .create_new(&empty, Some(&arguments), receiver.as_deref())
                .map_err(|error| error.to_string()),
        }
    } else {
        match host.object.context() {
            Some(context) if context.kind() == ContextType::Property => {
                Err("a property is not callable".to_string())
            }
            Some(context) => {
                let mut machine = match &global {
                    Some(global) => Machine::with_global(Rc::clone(global)),
                    None => Machine::new(),
                };
                machine
                    .run_context_traced(context, receiver, &arguments)
                    .map_err(|unwind| boundary_message(&unwind))
            }
            None => host
                .object
                .func_call(&empty, Some(&arguments), receiver.as_deref())
                .map_err(|error| error.to_string()),
        }
    };
    match answer {
        Ok(answer) => match write_function_answer(&engine, &root, answer, out) {
            Ok(()) => 0,
            Err(error) => report_function_error(out_error, &error),
        },
        Err(error) => report_function_error(out_error, &error),
    }
}
