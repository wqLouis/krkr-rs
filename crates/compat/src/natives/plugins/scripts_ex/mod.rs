//! `scripts_ex` plugin — full port of `reference/cpp/plugins/scriptsEx.cpp`.
//!
//! The reference attaches a set of object/collection helpers to the
//! `Scripts` class (most of them `TJS_STATICMEMBER`) and binds `rehash` to
//! the VM's `TJSDoRehash`. This port composes the L2 [`Tjs2Engine`] member
//! API (`member` / `set_member` / `call_member` / `retain_*`) rather than
//! reimplementing a script interpreter, and exposes the collection-oriented
//! helpers as static members of `Scripts` only, matching the reference.
//!
//! Script-visible surface (`Scripts.<name>(obj, ...)` static members):
//!
//! | member | behavior |
//! |---|---|
//! | `getObjectKeys(obj)` | member names as a sorted TJS `Array` |
//! | `getObjectCount(obj)` | member count (`Dictionary` counted by enumeration) |
//! | `getObjectContext(obj)` | the object's context (`ObjThis`) |
//! | `isNullContext(obj)` | whether that context is null |
//! | `equalStruct(a, b)` | recursive structural equality (`===` leaves) |
//! | `equalStructNumericLoose(a, b)` | as above but `0 == 0.0` |
//! | `foreach(obj, func, args*)` | iterate; a non-`void` return stops and is returned |
//! | `getMD5HashString(octet)` | lowercase hex MD5 of the octet |
//! | `clone(obj)` | deep copy of arrays/dictionaries; other objects are returned after invoking `clone()` |
//! | `propSet(obj, key, value[, flag])` | `PropSet`/`PropSetByNum` with `flag` (default `TJS_MEMBERENSURE`) |
//! | `propGet(obj, key[, flag])` | `PropGet`/`PropGetByNum` with `flag` (default `TJS_MEMBERMUSTEXIST`) |
//! | `safeEvalStorage(name[, mode[, context]])` | evaluate a `(const)[...]` storage and return element 0 |
//! | `pf*` constants | the reference's `TJS_*` member flags |
//! | `rehash()` | the VM's `TJSDoRehash` |
//!
//! The recursive helpers operate on retained object ids and read/write
//! members through [`Tjs2Engine`], so script subclass overrides win and no
//! TJS source is generated from script data.
#![allow(unsafe_code)]

use super::md5::md5_hex;

use std::ffi::c_void;
use std::ptr;
use std::rc::Rc;

use tjs::vm::runtime::bridge::{CHandle, retain_host_object};
use tjs::vm::runtime::natives::registry;
use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::octet::Octet;
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{DetachedValue, Engine, RetainedValue, Tjs2Engine, TjsValue};

use crate::binding;
use crate::collections::Map;
use crate::native_util::{engine_error, variant_string};
use crate::natives::construct;
use crate::natives::scripts::{configured_encoding, run_text, script_options};
use crate::storage::strip_file_media;
use crate::{CompatCtx, CompatError, CompatServices};

/// A `Scripts` member body that receives the engine pointer and owned arguments.
type ScriptsMethod = fn(*mut c_void, &[Variant]) -> Result<Variant, ObjectError>;

// ---------------------------------------------------------------------------
// reference flag constants (tjsInterface.h)
// ---------------------------------------------------------------------------

const TJS_MEMBERENSURE: i64 = 0x0000_0200;
const TJS_MEMBERMUSTEXIST: i64 = 0x0000_0400;
const TJS_IGNOREPROP: i64 = 0x0000_0800;
const TJS_HIDDENMEMBER: i64 = 0x0000_1000;
const TJS_STATICMEMBER: i64 = 0x0001_0000;

// ---------------------------------------------------------------------------
// per-VM dispatch state
// ---------------------------------------------------------------------------

/// The lazily-built helper closures.
///
/// The closures are retained on the engine (never released here: the engine's
/// retained map dies with the VM) so a deep `foreach`/`equalStruct` walk does
/// not re-evaluate them.
#[derive(Default)]
struct ScriptsExState {
    helpers: Map<&'static str, tjs::Tjs2ValueId>,
}

// ---------------------------------------------------------------------------
// result marshalling
// ---------------------------------------------------------------------------

/// A TJS value with object identity preserved.
///
/// The safe [`TjsValue`] surface cannot carry an object handle (an
/// `OBJECT`-typed value is opaque), so recursive operations keep objects as
/// retained [`DetachedValue`]s.
enum Owned {
    Void,
    Null,
    Integer(i64),
    Real(f64),
    String(String),
    Octet(Vec<u8>),
    Object(DetachedValue),
}

impl Owned {
    /// Render this value as an argument for a member/function call, handing
    /// ownership of an object retention to the callee.
    fn to_tjs_for_call(&self, engine: &Tjs2Engine) -> Result<TjsValue, String> {
        match self {
            Owned::Void => Ok(TjsValue::Void),
            Owned::Integer(value) => Ok(TjsValue::Integer(*value)),
            Owned::Real(value) => Ok(TjsValue::Real(*value)),
            Owned::String(value) => Ok(TjsValue::String(value.clone())),
            Owned::Object(object) => {
                let duplicate = engine.duplicate_retained(object.raw_id())?;
                let id = duplicate.raw_id().as_ptr() as u64;
                // The call consumes the retention it is handed.
                std::mem::forget(duplicate);
                Ok(TjsValue::Retained(id))
            }
            Owned::Null => Err("scripts_ex: a null value cannot be passed as an argument".into()),
            Owned::Octet(_) => {
                Err("scripts_ex: an octet cannot be passed as a member argument".into())
            }
        }
    }
}

// ---------------------------------------------------------------------------
// value conversion
// ---------------------------------------------------------------------------

/// The receiver a value carries; `None` when it carries none.
fn receiver(value: &Variant) -> Option<&Rc<dyn Dispatch>> {
    match value {
        Variant::Object(closure) => closure.objthis(),
        Variant::Void
        | Variant::Integer(_)
        | Variant::Real(_)
        | Variant::String(_)
        | Variant::Octet(_) => None,
    }
}

/// The raw object handle a value carries, for the options that take a
/// context.
fn object_handle(value: &Variant) -> *mut c_void {
    match value {
        Variant::Object(closure) => closure
            .object()
            .and_then(|object| object.engine_id())
            .map_or(ptr::null_mut(), |id| id.as_ptr()),
        Variant::Void
        | Variant::Integer(_)
        | Variant::Real(_)
        | Variant::String(_)
        | Variant::Octet(_) => ptr::null_mut(),
    }
}

/// Retain an object a value carries.
fn retain_object(
    engine: &Tjs2Engine,
    services: &CompatServices,
    object: &Rc<dyn Dispatch>,
) -> Result<DetachedValue, String> {
    match object.engine_id() {
        Some(id) => engine.duplicate_retained(id),
        // An object the Rust side owns is anchored in the script scope so the
        // engine can name it.
        None => retain_host_object(engine, object, &services.script_globals())
            .map_err(|error| error.to_string()),
    }
}

/// Retain the value an argument names, keeping its receiver — including the
/// absence of one — intact.
fn retained_argument(
    engine: &Tjs2Engine,
    value: &Variant,
    what: &str,
) -> Result<DetachedValue, String> {
    let Variant::Object(closure) = value else {
        return Err(format!("{what}: the argument is not an object"));
    };
    closure
        .object()
        .ok_or_else(|| format!("{what}: the argument is not an object"))?;
    engine
        .retain_closure(closure)
        .map_err(|error| format!("{what}: {error}"))
}

/// An argument as the value this module's helpers walk.
fn owned_from_variant(
    engine: &Tjs2Engine,
    services: &CompatServices,
    value: &Variant,
) -> Result<Owned, String> {
    Ok(match value {
        Variant::Void => Owned::Void,
        Variant::Integer(number) => Owned::Integer(*number),
        Variant::Real(number) => Owned::Real(*number),
        Variant::String(text) => Owned::String(text.to_string()),
        Variant::Octet(bytes) => Owned::Octet(bytes.as_slice().to_vec()),
        Variant::Object(closure) => match closure.object() {
            None => Owned::Null,
            Some(object) => Owned::Object(retain_object(engine, services, object)?),
        },
    })
}

/// The member flag a `propGet`/`propSet` argument reads as.
fn flag_argument(value: &Variant) -> i64 {
    match value {
        Variant::Integer(number) => *number,
        Variant::Real(number) => *number as i64,
        Variant::String(text) => crate::natives::system::tjs_string_to_integer(&text.to_string()),
        Variant::Void | Variant::Object(_) | Variant::Octet(_) => 0,
    }
}

/// An [`Owned`] as the value a member answers.
fn owned_to_variant(engine: &Tjs2Engine, value: Owned) -> Result<Variant, ObjectError> {
    Ok(match value {
        Owned::Void => Variant::Void,
        Owned::Null => Variant::Object(Closure::null()),
        Owned::Integer(number) => Variant::Integer(number),
        Owned::Real(number) => Variant::Real(number),
        Owned::String(text) => Variant::String(TjsString::from(text)),
        Owned::Octet(bytes) => Variant::Octet(Octet::from(bytes)),
        Owned::Object(object) => {
            let handle = CHandle::new(Rc::new(engine.share()), object)?;
            Variant::Object(Closure::bound(Rc::new(handle)))
        }
    })
}

/// Resolve the bound engine and services, run `f`, convert its result.
fn dispatch<F>(engine: *mut c_void, method: &str, f: F) -> Result<Variant, ObjectError>
where
    F: for<'a> FnOnce(&'a Tjs2Engine, &'a CompatServices) -> Result<Owned, String>,
{
    let Some(resolved) = binding::resolve(engine as *mut Engine) else {
        return Err(engine_error(format!(
            "scripts_ex: {method}: compat context is not bound"
        )));
    };
    let ctx = resolved.ctx();
    // SAFETY: `resolved` is only produced for the installed, live binding.
    let services = unsafe { ctx.services() };
    let host = resolved.engine();
    let value = f(host, services).map_err(engine_error)?;
    owned_to_variant(host, value)
}

// ---------------------------------------------------------------------------
// engine results
// ---------------------------------------------------------------------------

/// Convert a safe engine result into an [`Owned`], retaining an object.
fn owned_from_tjs(engine: &Tjs2Engine, value: TjsValue) -> Result<Owned, String> {
    match value {
        TjsValue::Void => Ok(Owned::Void),
        TjsValue::Integer(value) => Ok(Owned::Integer(value)),
        TjsValue::Real(value) => Ok(Owned::Real(value)),
        TjsValue::String(value) => Ok(Owned::String(value)),
        TjsValue::Octet(bytes) => Ok(Owned::Octet(bytes)),
        // Resolves against the engine's most recent object result, so this
        // must be called immediately after the producing engine call.
        TjsValue::Object => Ok(Owned::Object(
            engine.retain_value_detached(&TjsValue::Object)?,
        )),
        TjsValue::Retained(_) => {
            Err("scripts_ex: unexpected retained value in an engine result".into())
        }
    }
}

// ---------------------------------------------------------------------------
// cached helper closures
// ---------------------------------------------------------------------------

const STRICT_EQ_SRC: &str = "(function(a,b){return a===b;})";

/// `typeof obj[key]`, the VM's member-existence probe.
const MEMBER_TYPE_SRC: &str = "(function(o,k){return typeof o[k];})";

/// Build (once) and return the retained id of a helper closure.
fn cached_helper(
    engine: &Tjs2Engine,
    services: &CompatServices,
    key: &'static str,
    source: &str,
) -> Result<tjs::Tjs2ValueId, String> {
    if let Some(id) = services.state::<ScriptsExState>().helpers.get(key).copied() {
        return Ok(id);
    }
    let globals = services.script_globals();
    match run_text(
        engine,
        source,
        "scripts_ex",
        true,
        script_options(ptr::null_mut(), 0, true),
        &globals,
    ) {
        Ok(RetainedValue::Object(object)) => {
            let id = object.raw_id();
            // The engine's retained map lives as long as the VM; dropping the
            // Rust handle would release it, so leak it into the cache.
            std::mem::forget(object);
            services.state::<ScriptsExState>().helpers.insert(key, id);
            Ok(id)
        }
        Ok(RetainedValue::Value(value)) => Err(format!(
            "scripts_ex: helper {key} did not evaluate to a function ({value:?})"
        )),
        Err(error) => Err(format!("scripts_ex: helper {key}: {error}")),
    }
}

/// Whether `target`'s class-name chain contains `class` (reference
/// `IsInstanceOf(<class>)`). TJS2's `instanceof` operator takes a class-name
/// *string* on the right, so the class chain is read directly instead.
#[track_caller]
fn is_instance_of(
    engine: &Tjs2Engine,
    target: &DetachedValue,
    class: &str,
) -> Result<bool, String> {
    let names = engine.class_names(target.raw_id())?;
    Ok(keys_of(engine, &names)?.iter().any(|name| name == class))
}

// ---------------------------------------------------------------------------
// collection helpers
// ---------------------------------------------------------------------------

/// The `count` property of a real TJS array (never falls back to
/// enumeration).
fn array_count(engine: &Tjs2Engine, array: &DetachedValue) -> Result<i64, String> {
    match engine.member(array.raw_id(), "count")? {
        TjsValue::Integer(value) => Ok(value),
        TjsValue::Real(value) => Ok(value as i64),
        other => Err(format!(
            "scripts_ex: array count is not numeric ({other:?})"
        )),
    }
}

/// Flatten `target` into a fresh TJS array through the builtin
/// `Array.assign`, which runs the object's `EnumMembers` and appends
/// `[key0, value0, key1, value1, ...]` (hidden members skipped). This is
/// the only script-reachable enumeration the vendored VM exposes.
fn enumerate_flat(engine: &Tjs2Engine, target: &DetachedValue) -> Result<DetachedValue, String> {
    let flat = construct::array(engine)?;
    let argument = engine.duplicate_retained(target.raw_id())?;
    engine.call_member(
        flat.raw_id(),
        "assign",
        &[TjsValue::Retained(argument.raw_id().as_ptr() as u64)],
    )?;
    Ok(flat)
}

/// Read the key at even index `index` of a flattened `assign` array.
fn read_key(engine: &Tjs2Engine, flat: &DetachedValue, index: i64) -> Result<String, String> {
    match engine.member(flat.raw_id(), &index.to_string())? {
        TjsValue::String(value) => Ok(value),
        TjsValue::Integer(value) => Ok(value.to_string()),
        TjsValue::Real(value) => Ok(value.to_string()),
        other => Err(format!("scripts_ex: unexpected member key {other:?}")),
    }
}

/// Enumerate `target`'s own members (reference `EnumMembers`).
///
/// The builtin `Array.assign` flattening runs the object's `EnumMembers`, so
/// the result is exactly the reference's own-member walk. Plugin methods live
/// on their class objects and are not copied onto instances, so they do not
/// appear here.
fn enumerate_entries(
    engine: &Tjs2Engine,
    target: &DetachedValue,
) -> Result<Vec<(String, Owned)>, String> {
    let flat = enumerate_flat(engine, target)?;
    let count = array_count(engine, &flat)?;
    let mut entries = Vec::new();
    let mut index = 0;
    while index + 1 < count {
        let key = read_key(engine, &flat, index)?;
        // The flattened array holds the members' raw values, but reading
        // one back calls the default member of an object value — the getter
        // of a TJS `property`. The walk wants those raw values, so it reads
        // them with the ignore-property flag.
        let value = engine.member_ignore_prop(flat.raw_id(), &(index + 1).to_string())?;
        entries.push((key, owned_from_tjs(engine, value)?));
        index += 2;
    }
    Ok(entries)
}

/// The own member names of `target`, in enumeration order.
///
/// The reference enumerates with `EnumMembers`
/// (`reference/cpp/plugins/scriptsEx.cpp:320-345`); [`enumerate_entries`] runs
/// that same walk through `Array.assign`.
pub(crate) fn data_member_names(
    engine: &Tjs2Engine,
    target: &DetachedValue,
) -> Result<Vec<String>, String> {
    Ok(enumerate_entries(engine, target)?
        .into_iter()
        .map(|(key, _)| key)
        .collect())
}

/// The member names of `target` as a freshly-built, sorted TJS `Array`
/// (reference `ScriptsAdd::_getKeys`).
///
/// Only reachable for non-`Array` objects: the reference enumerates with
/// `EnumMembers`, which a TJS `Array` rejects with `TJS_E_NOTIMPL`
/// (`crates/tjs/cpp/tjs2/tjsArray.h:216-219`) — see [`get_object_keys`].
fn object_keys(engine: &Tjs2Engine, target: &DetachedValue) -> Result<DetachedValue, String> {
    let names = engine.enum_members(target.raw_id())?;
    let keys = construct::array(engine)?;
    for name in names {
        engine.call_member(keys.raw_id(), "add", &[TjsValue::String(name)])?;
    }
    // The reference sorts the returned keys with the TJS `sort`.
    engine.call_member(keys.raw_id(), "sort", &[])?;
    Ok(keys)
}

/// The member count of `target` (reference `GetCount`).
///
/// `Array` exposes a `count` property; `Dictionary` and other objects do not,
/// so fall back to the `EnumMembers`-backed enumeration.
fn object_count(engine: &Tjs2Engine, target: &DetachedValue) -> Result<i64, String> {
    if let Ok(value) = engine.member(target.raw_id(), "count") {
        match value {
            TjsValue::Integer(value) => return Ok(value),
            TjsValue::Real(value) => return Ok(value as i64),
            _ => {}
        }
    }
    Ok(enumerate_entries(engine, target)?.len() as i64)
}

/// Read a TJS array of strings into a Rust `Vec`.
fn keys_of(engine: &Tjs2Engine, array: &DetachedValue) -> Result<Vec<String>, String> {
    let count = array_count(engine, array)?;
    let mut keys = Vec::with_capacity(count.max(0) as usize);
    for index in 0..count {
        keys.push(read_key(engine, array, index)?);
    }
    Ok(keys)
}

// ---------------------------------------------------------------------------
// structural equality
// ---------------------------------------------------------------------------

/// Recursive structural equality (reference `equalStruct` /
/// `equalStructNumericLoose`).
fn equal_struct(
    engine: &Tjs2Engine,
    services: &CompatServices,
    a: Owned,
    b: Owned,
    loose: bool,
) -> Result<bool, String> {
    match (a, b) {
        (Owned::Object(x), Owned::Object(y)) => {
            let x_array = is_instance_of(engine, &x, "Array")?;
            let y_array = is_instance_of(engine, &y, "Array")?;
            if x_array && y_array {
                return equal_arrays(engine, services, &x, &y, loose);
            }
            let x_dict = is_instance_of(engine, &x, "Dictionary")?;
            let y_dict = is_instance_of(engine, &y, "Dictionary")?;
            if x_dict && y_dict {
                return equal_dicts(engine, services, &x, &y, loose);
            }
            objects_identical(engine, services, &x, &y)
        }
        (Owned::Integer(x), Owned::Integer(y)) => Ok(x == y),
        (Owned::Real(x), Owned::Real(y)) => Ok(x == y),
        (Owned::String(x), Owned::String(y)) => Ok(x == y),
        (Owned::Void, Owned::Void) => Ok(true),
        (Owned::Null, Owned::Null) => Ok(true),
        (Owned::Octet(x), Owned::Octet(y)) => Ok(x == y),
        (Owned::Integer(x), Owned::Real(y)) | (Owned::Real(y), Owned::Integer(x)) if loose => {
            Ok((x as f64) == y)
        }
        _ => Ok(false),
    }
}

/// `a === b` for two retained objects (function/object identity).
fn objects_identical(
    engine: &Tjs2Engine,
    services: &CompatServices,
    a: &DetachedValue,
    b: &DetachedValue,
) -> Result<bool, String> {
    let helper = cached_helper(engine, services, "strict_eq", STRICT_EQ_SRC)?;
    let function = engine.duplicate_retained(helper)?;
    let left = engine.duplicate_retained(a.raw_id())?;
    let right = engine.duplicate_retained(b.raw_id())?;
    let result = engine.call_detached(
        &function,
        &[
            TjsValue::Retained(left.raw_id().as_ptr() as u64),
            TjsValue::Retained(right.raw_id().as_ptr() as u64),
        ],
    )?;
    Ok(matches!(result, TjsValue::Integer(value) if value != 0))
}

/// Compare two arrays element by element.
fn equal_arrays(
    engine: &Tjs2Engine,
    services: &CompatServices,
    x: &DetachedValue,
    y: &DetachedValue,
    loose: bool,
) -> Result<bool, String> {
    let x_count = object_count(engine, x)?;
    let y_count = object_count(engine, y)?;
    if x_count != y_count {
        return Ok(false);
    }
    for index in 0..x_count {
        let x_value = engine.member(x.raw_id(), &index.to_string())?;
        let x_owned = owned_from_tjs(engine, x_value)?;
        let y_value = engine.member(y.raw_id(), &index.to_string())?;
        let y_owned = owned_from_tjs(engine, y_value)?;
        if !equal_struct(engine, services, x_owned, y_owned, loose)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Compare two dictionaries.
fn equal_dicts(
    engine: &Tjs2Engine,
    services: &CompatServices,
    x: &DetachedValue,
    y: &DetachedValue,
    loose: bool,
) -> Result<bool, String> {
    if loose {
        // Count must match; every key of `x` that exists in `y` must have an
        // equal value (the reference ignores keys missing from `y`).
        let x_count = object_count(engine, x)?;
        let y_count = object_count(engine, y)?;
        if x_count != y_count {
            return Ok(false);
        }
        let keys_array = object_keys(engine, x)?;
        for key in keys_of(engine, &keys_array)? {
            let Ok(y_value) = engine.member(y.raw_id(), &key) else {
                continue;
            };
            let y_owned = owned_from_tjs(engine, y_value)?;
            let x_value = engine.member(x.raw_id(), &key)?;
            let x_owned = owned_from_tjs(engine, x_value)?;
            if !equal_struct(engine, services, x_owned, y_owned, true)? {
                return Ok(false);
            }
        }
        Ok(true)
    } else {
        // Key lists must be identical, then every value must match.
        let x_keys = object_keys(engine, x)?;
        let y_keys = object_keys(engine, y)?;
        if !equal_arrays(engine, services, &x_keys, &y_keys, false)? {
            return Ok(false);
        }
        for key in keys_of(engine, &x_keys)? {
            let x_value = engine.member(x.raw_id(), &key)?;
            let x_owned = owned_from_tjs(engine, x_value)?;
            let y_value = engine.member(y.raw_id(), &key)?;
            let y_owned = owned_from_tjs(engine, y_value)?;
            if !equal_struct(engine, services, x_owned, y_owned, false)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

// ---------------------------------------------------------------------------
// foreach
// ---------------------------------------------------------------------------

/// Call `func(key, value, extra...)` for every member (reference
/// `ScriptsAdd::foreach`). A non-`void` return stops the walk and is
/// returned; otherwise the result is `void`.
///
/// `objthis` is the receiver the helper was invoked on; it becomes the
/// callback's `this` when the callback is an anonymous function
/// (`funcClosure.ObjThis == 0`, reference `scriptsEx.cpp:690-693`).
fn foreach(
    engine: &Tjs2Engine,
    _services: &CompatServices,
    target: &DetachedValue,
    function: DetachedValue,
    extra: Vec<Owned>,
    objthis: *mut c_void,
) -> Result<Owned, String> {
    if is_instance_of(engine, target, "Array")? {
        let count = object_count(engine, target)?;
        for index in 0..count {
            let value = engine.member(target.raw_id(), &index.to_string())?;
            let owned = owned_from_tjs(engine, value)?;
            let result = call_callback(
                engine,
                &function,
                Owned::Integer(index),
                owned,
                &extra,
                objthis,
            )?;
            if let Some(result) = result {
                return Ok(result);
            }
        }
    } else {
        for (key, value) in enumerate_entries(engine, target)? {
            let result = call_callback(
                engine,
                &function,
                Owned::String(key),
                value,
                &extra,
                objthis,
            )?;
            if let Some(result) = result {
                return Ok(result);
            }
        }
    }
    Ok(Owned::Void)
}

/// Invoke the `foreach` callback, returning `Some(result)` when it returned
/// something other than `void`.
fn call_callback(
    engine: &Tjs2Engine,
    function: &DetachedValue,
    key: Owned,
    value: Owned,
    extra: &[Owned],
    objthis: *mut c_void,
) -> Result<Option<Owned>, String> {
    let mut arguments = Vec::with_capacity(2 + extra.len());
    arguments.push(key.to_tjs_for_call(engine)?);
    arguments.push(value.to_tjs_for_call(engine)?);
    for argument in extra {
        arguments.push(argument.to_tjs_for_call(engine)?);
    }
    // SAFETY: `objthis` is the receiver the VM passed to the still-executing
    // native callback: a live TJS object (or null) for the duration of this
    // call, which is exactly the contract of `call_detached_with_objthis`.
    let result = unsafe { engine.call_detached_with_objthis(function, &arguments, objthis)? };
    match result {
        TjsValue::Void => Ok(None),
        other => Ok(Some(owned_from_tjs(engine, other)?)),
    }
}

// ---------------------------------------------------------------------------
// clone
// ---------------------------------------------------------------------------

/// Deep-copy `value` (reference `ScriptsAdd::clone`).
fn clone_owned(
    engine: &Tjs2Engine,
    services: &CompatServices,
    value: Owned,
) -> Result<Owned, String> {
    match value {
        Owned::Object(object) => {
            if is_instance_of(engine, &object, "Array")? {
                clone_array(engine, services, &object)
            } else if is_instance_of(engine, &object, "Dictionary")? {
                clone_dict(engine, services, &object)
            } else {
                // Reference `ScriptsAdd::clone` for every other object
                // (`scriptsEx.cpp:626-646`):
                //
                // ```
                // if(o1.FuncCall(0, "clone", ..., &result, ...) == TJS_S_TRUE)
                //     return result;
                // return obj;
                // ```
                //
                // `TJS_S_TRUE` is `1` while a successfully executed script
                // function returns `TJS_S_OK` = `0`
                // (`crates/tjs/cpp/tjs2/tjsErrorDefs.h:32-36`), so the
                // comparison never holds: the object's `clone` member **is
                // invoked** (its side effects run) but its result is
                // discarded and the *original* object comes back. A missing
                // `clone` (`TJS_E_MEMBERNOTFOUND`) and a non-callable member
                // are error codes the reference compares away; only a thrown
                // script exception propagates, as it does here.
                match engine.member(object.raw_id(), "clone") {
                    Err(_) => Ok(Owned::Object(object)),
                    Ok(TjsValue::Object) => {
                        engine.call_member(object.raw_id(), "clone", &[])?;
                        Ok(Owned::Object(object))
                    }
                    Ok(_) => Ok(Owned::Object(object)),
                }
            }
        }
        other => Ok(other),
    }
}

/// Deep-copy an array, recursively cloning each element.
fn clone_array(
    engine: &Tjs2Engine,
    services: &CompatServices,
    source: &DetachedValue,
) -> Result<Owned, String> {
    let copy = construct::array(engine)?;
    let count = object_count(engine, source)?;
    for index in 0..count {
        let value = engine.member(source.raw_id(), &index.to_string())?;
        let owned = owned_from_tjs(engine, value)?;
        let cloned = clone_owned(engine, services, owned)?;
        let argument = cloned.to_tjs_for_call(engine)?;
        engine.call_member(copy.raw_id(), "add", &[argument])?;
    }
    Ok(Owned::Object(copy))
}

/// Deep-copy a dictionary, recursively cloning each value.
fn clone_dict(
    engine: &Tjs2Engine,
    services: &CompatServices,
    source: &DetachedValue,
) -> Result<Owned, String> {
    let copy = construct::dictionary(engine)?;
    let keys_array = object_keys(engine, source)?;
    for key in keys_of(engine, &keys_array)? {
        let value = engine.member(source.raw_id(), &key)?;
        let owned = owned_from_tjs(engine, value)?;
        let cloned = clone_owned(engine, services, owned)?;
        let argument = cloned.to_tjs_for_call(engine)?;
        engine.set_member(copy.raw_id(), &key, &argument)?;
    }
    Ok(Owned::Object(copy))
}

// ---------------------------------------------------------------------------
// MD5 / storage
// ---------------------------------------------------------------------------

/// Lowercase hex MD5 of the first octet argument.
fn md5_hash_string(arguments: &[Variant]) -> Result<Owned, String> {
    let Some(value) = arguments.first() else {
        return Err("scripts_ex: getMD5HashString requires 1 argument".into());
    };
    let Variant::Octet(bytes) = value else {
        return Err("scripts_ex: getMD5HashString expects an octet".into());
    };
    Ok(Owned::String(md5_hex(bytes.as_slice())))
}

/// Reference `safeEvalStorage`: read the storage, evaluate
/// `(const)[<content>]` and return element `0`.
fn safe_eval_storage(
    engine: &Tjs2Engine,
    services: &CompatServices,
    arguments: &[Variant],
) -> Result<Owned, String> {
    let Some(name) = arguments.first() else {
        return Err("scripts_ex: safeEvalStorage requires 1 argument".into());
    };
    let name = variant_string(name);
    let mode = arguments.get(1).map(variant_string).unwrap_or_default();
    let context = arguments
        .get(2)
        .filter(|value| !matches!(value, Variant::Void))
        .map_or(ptr::null_mut(), object_handle);
    let Some(storage) = services.storage() else {
        return Err("scripts_ex: safeEvalStorage: no storage attached".into());
    };
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    // The media prefix is L3 syntax; the L2 namespace resolves the bare name.
    let bytes = storage
        .read(strip_file_media(&name))
        .map_err(|error| format!("scripts_ex: safeEvalStorage '{name}': {error}"))?;
    let bytes = apply_mode_offset(&name, &bytes, &mode)?;
    let encoding = configured_encoding(services);
    let encoding = encoding.as_deref().map_or(
        crate::text::TextEncoding::Detect,
        crate::text::TextEncoding::Named,
    );
    let text = crate::text::decode_text(bytes, encoding)
        .map_err(|error| format!("scripts_ex: safeEvalStorage '{name}': {error}"))?;
    let wrapped = format!("(const)[{text}]");
    let shortname = storage_name(&name);
    let globals = services.script_globals();
    match run_text(
        engine,
        &wrapped,
        &shortname,
        true,
        script_options(context, 0, true),
        &globals,
    ) {
        Ok(RetainedValue::Object(object)) => {
            let value = engine.member(object.raw_id(), "0")?;
            owned_from_tjs(engine, value)
        }
        Ok(RetainedValue::Value(_)) => Ok(Owned::Void),
        Err(error) => Err(format!("scripts_ex: safeEvalStorage: {error}")),
    }
}

/// Parse a text-stream mode string for the `oN` byte offset; other letters
/// are ignored. An `o` without a following digit is an error, and at most 255
/// digits are read with saturating arithmetic.
fn mode_offset(mode: &str) -> Result<Option<usize>, String> {
    let bytes = mode.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'o' {
            if !bytes.get(index + 1).is_some_and(u8::is_ascii_digit) {
                return Err(format!("mode {mode:?} has no digits after 'o'"));
            }
            let mut value = 0usize;
            for &byte in bytes[index + 1..].iter().take(255) {
                if !byte.is_ascii_digit() {
                    break;
                }
                value = value
                    .saturating_mul(10)
                    .saturating_add(usize::from(byte - b'0'));
            }
            return Ok(Some(value));
        }
        index += 1;
    }
    Ok(None)
}

/// Slice `bytes` at the mode's `oN` byte offset, refusing an offset past the
/// end.
fn apply_mode_offset<'a>(name: &str, bytes: &'a [u8], mode: &str) -> Result<&'a [u8], String> {
    let Some(offset) = mode_offset(mode)
        .map_err(|error| format!("scripts_ex: safeEvalStorage '{name}': {error}"))?
    else {
        return Ok(bytes);
    };
    if offset > bytes.len() {
        return Err(format!(
            "scripts_ex: safeEvalStorage '{name}': offset {offset} is beyond the storage length {}",
            bytes.len()
        ));
    }
    Ok(&bytes[offset..])
}

/// Base name of a storage path (reference `TVPExtractStorageName`), which
/// splits on `/`, `\` and the archive delimiter `>`
/// (`reference/cpp/core/base/StorageIntf.cpp:809-830`).
fn storage_name(name: &str) -> String {
    name.rsplit(['/', '\\', '>'])
        .next()
        .unwrap_or(name)
        .to_string()
}

// ---------------------------------------------------------------------------
// native wrappers: `Scripts` static members
// ---------------------------------------------------------------------------

/// `Scripts.getObjectKeys(obj)` (and `obj.getObjectKeys()`).
///
/// Reference `ScriptsAdd::_getKeys` (`scriptsEx.cpp:320-345`) enumerates with
/// `EnumMembers(TJS_IGNOREPROP | TJS_ENUM_NO_VALUE, ...)`; a TJS `Array`
/// rejects that with `TJS_E_NOTIMPL` (`tjsArray.h:216-219`), so the callback
/// never runs and the reference returns an **empty** array for arrays (the
/// error is discarded). Dictionaries and script objects enumerate normally.
fn get_object_keys(
    engine: &Tjs2Engine,
    _services: &CompatServices,
    target: &DetachedValue,
) -> Result<Owned, String> {
    if is_instance_of(engine, target, "Array")? {
        return Ok(Owned::Object(construct::array(engine)?));
    }
    object_keys(engine, target).map(Owned::Object)
}

/// `Scripts.getObjectCount(obj)` (and `obj.getObjectCount()`).
///
/// Reference `ScriptsAdd::getCount` (`scriptsEx.cpp:474-484`) reads the
/// dispatch `GetCount`, **not** the script-visible `count` property. For a
/// TJS `Array` that dispatch entry is not overridden (`tjsArray.h:213-214`,
/// commented out) and falls back to `tTJSCustomObject::GetCount`, which
/// reports the object's own-member count (`tjsObject.cpp:1431-1442`) — `0`
/// for an array whose elements live in the native `Items` vector. Every
/// other object counts its own data members, exactly as the reference never
/// sees class members.
fn get_object_count(
    engine: &Tjs2Engine,
    _services: &CompatServices,
    target: &DetachedValue,
) -> Result<Owned, String> {
    if is_instance_of(engine, target, "Array")? {
        return Ok(Owned::Integer(0));
    }
    let count = enumerate_entries(engine, target)?.len() as i64;
    Ok(Owned::Integer(count))
}

/// `Scripts.foreach(obj, func, args*)` / `obj.foreach(func, args*)`.
fn run_foreach(
    engine: &Tjs2Engine,
    services: &CompatServices,
    target: &DetachedValue,
    function: DetachedValue,
    extra: Vec<Owned>,
    objthis: *mut c_void,
) -> Result<Owned, String> {
    foreach(engine, services, target, function, extra, objthis)
}

/// Whether `target` has the member `key`, via `typeof target[key]`.
///
/// `typeof` compiles to `TypeOfMemberIndirect` with `TJS_MEMBERMUSTEXIST`
/// (`tjsInterCodeExec.cpp:1130-1135`), so it reports `"undefined"` for a
/// missing member and the value's type name otherwise — including `"void"`
/// for a member that exists but holds void. The flag matters: a dictionary's
/// `PropGet` turns a missing member into void unless `TJS_MEMBERMUSTEXIST` is
/// set (`tjsDictionary.cpp:732-742`), so a flag-0 read cannot distinguish
/// absent from present-void.
fn member_exists(
    engine: &Tjs2Engine,
    services: &CompatServices,
    target: &DetachedValue,
    key: &str,
) -> Result<bool, String> {
    let helper = cached_helper(engine, services, "member_type", MEMBER_TYPE_SRC)?;
    let function = engine.duplicate_retained(helper)?;
    let object = engine.duplicate_retained(target.raw_id())?;
    let result = engine.call_detached(
        &function,
        &[
            TjsValue::Retained(object.raw_id().as_ptr() as u64),
            TjsValue::String(key.to_string()),
        ],
    )?;
    match result {
        TjsValue::String(kind) => Ok(kind != "undefined"),
        other => Err(format!(
            "scripts_ex: member existence probe returned {other:?}"
        )),
    }
}

/// `Scripts.propSet(obj, key, value[, flag])` / `obj.propSet(key, value[, flag])`.
///
/// `flag` defaults to `TJS_MEMBERENSURE`, as in the reference
/// (`scriptsEx.cpp:683-698`). The reference branches on the key's *type*:
/// integer keys use `PropSetByNum` — on an array that rejects an
/// out-of-range index only under `TJS_MEMBERMUSTEXIST` and extends it
/// otherwise (`tTJSArrayObject::PropSetByNum`, `tjsArray.cpp:1597-1620`);
/// every other key uses `PropSet`, where the *absence* of
/// `TJS_MEMBERENSURE` fails on a missing member (`tTJSCustomObject::PropSet`,
/// `tjsObject.cpp:1352-1383`). The `TJS_HIDDENMEMBER`/`TJS_STATICMEMBER`
/// bits only change member *flags*, which the port's `PropSet` entry point
/// does not expose.
fn run_prop_set(
    engine: &Tjs2Engine,
    services: &CompatServices,
    target: &DetachedValue,
    key: &str,
    value: Owned,
    flag: i64,
) -> Result<Owned, String> {
    let is_array = is_instance_of(engine, target, "Array")?;
    match (is_array, key.parse::<i64>()) {
        (true, Ok(mut index)) => {
            if flag & TJS_MEMBERMUSTEXIST != 0 {
                let count = array_count(engine, target)?;
                if index < 0 {
                    index += count;
                }
                if index < 0 || index >= count {
                    return Err(format!("Scripts.propSet: member {key} not found"));
                }
            }
        }
        _ => {
            if flag & TJS_MEMBERENSURE == 0 && !member_exists(engine, services, target, key)? {
                // Without TJS_MEMBERENSURE the write fails on a missing member.
                return Err(format!("Scripts.propSet: member {key} not found"));
            }
        }
    }
    let argument = value.to_tjs_for_call(engine)?;
    engine.set_member(target.raw_id(), key, &argument)?;
    Ok(Owned::Void)
}

/// `Scripts.propGet(obj, key[, flag])` / `obj.propGet(key[, flag])`.
///
/// `flag` defaults to `TJS_MEMBERMUSTEXIST` (`scriptsEx.cpp:700-714`). On a
/// missing member the reference errors for the default flag
/// (`tTJSCustomObject::PropGet` returns `TJS_E_MEMBERNOTFOUND`,
/// `tjsObject.cpp:1276-1309`; a dictionary's override keeps that error only
/// when `TJS_MEMBERMUSTEXIST` is set, `tjsDictionary.cpp:732-742`), while
/// `TJS_MEMBERENSURE` *creates* the member as `void` before reading it; an
/// out-of-range array index errors under `TJS_MEMBERMUSTEXIST` and reads
/// `void` otherwise (`ARRAY_GET_VAL`, `tjsArray.cpp:1381-1390`).
fn run_prop_get(
    engine: &Tjs2Engine,
    services: &CompatServices,
    target: &DetachedValue,
    key: &str,
    flag: i64,
) -> Result<Owned, String> {
    let is_array = is_instance_of(engine, target, "Array")?;
    match (is_array, key.parse::<i64>()) {
        (true, Ok(mut index)) => {
            if flag & TJS_MEMBERMUSTEXIST != 0 {
                let count = array_count(engine, target)?;
                if index < 0 {
                    index += count;
                }
                if index < 0 || index >= count {
                    return Err(format!("Scripts.propGet: member {key} not found"));
                }
            }
        }
        _ => {
            if !member_exists(engine, services, target, key)? {
                if flag & TJS_MEMBERENSURE != 0 {
                    // The reference creates the member as void before reading it.
                    engine.set_member(target.raw_id(), key, &TjsValue::Void)?;
                } else if flag & TJS_MEMBERMUSTEXIST != 0 {
                    return Err(format!("Scripts.propGet: member {key} not found"));
                }
                // Flag 0 on a dictionary: the read below returns void.
            }
        }
    }
    let value = engine.member(target.raw_id(), key)?;
    owned_from_tjs(engine, value)
}

fn scripts_get_object_keys(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    dispatch(engine, "Scripts.getObjectKeys", |engine, services| {
        let target = arguments
            .first()
            .ok_or("Scripts.getObjectKeys: requires 1 argument")?;
        let target = retained_argument(engine, target, "Scripts.getObjectKeys")?;
        get_object_keys(engine, services, &target)
    })
}

fn scripts_get_object_count(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    dispatch(engine, "Scripts.getObjectCount", |engine, services| {
        let target = arguments
            .first()
            .ok_or("Scripts.getObjectCount: requires 1 argument")?;
        let target = retained_argument(engine, target, "Scripts.getObjectCount")?;
        get_object_count(engine, services, &target)
    })
}

fn scripts_clone(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    dispatch(engine, "Scripts.clone", |engine, services| {
        let value = arguments
            .first()
            .ok_or("Scripts.clone: requires 1 argument")?;
        // Scalars/strings/octets clone to themselves; objects go through the
        // deep-copy walk.
        clone_owned(
            engine,
            services,
            owned_from_variant(engine, services, value)?,
        )
    })
}

fn scripts_get_object_context(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    dispatch(engine, "Scripts.getObjectContext", |engine, services| {
        let value = arguments
            .first()
            .ok_or("Scripts.getObjectContext: requires 1 argument")?;
        match receiver(value) {
            None => Ok(Owned::Null),
            Some(object) => Ok(Owned::Object(retain_object(engine, services, object)?)),
        }
    })
}

fn scripts_is_null_context(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    dispatch(engine, "Scripts.isNullContext", |_engine, _services| {
        let value = arguments
            .first()
            .ok_or("Scripts.isNullContext: requires 1 argument")?;
        Ok(Owned::Integer(i64::from(receiver(value).is_none())))
    })
}

fn scripts_equal_struct(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    dispatch(engine, "Scripts.equalStruct", |engine, services| {
        if arguments.len() < 2 {
            return Err("Scripts.equalStruct requires 2 arguments".into());
        }
        let a = owned_from_variant(engine, services, &arguments[0])?;
        let b = owned_from_variant(engine, services, &arguments[1])?;
        equal_struct(engine, services, a, b, false).map(|value| Owned::Integer(i64::from(value)))
    })
}

fn scripts_equal_struct_numeric_loose(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    dispatch(
        engine,
        "Scripts.equalStructNumericLoose",
        |engine, services| {
            if arguments.len() < 2 {
                return Err("Scripts.equalStructNumericLoose requires 2 arguments".into());
            }
            let a = owned_from_variant(engine, services, &arguments[0])?;
            let b = owned_from_variant(engine, services, &arguments[1])?;
            equal_struct(engine, services, a, b, true).map(|value| Owned::Integer(i64::from(value)))
        },
    )
}

fn scripts_foreach(
    engine: *mut c_void,
    arguments: &[Variant],
    objthis: Option<&dyn Dispatch>,
) -> Result<Variant, ObjectError> {
    dispatch(engine, "Scripts.foreach", |engine, services| {
        if arguments.len() < 2 {
            return Err("Scripts.foreach requires at least 2 arguments".into());
        }
        let target = retained_argument(engine, &arguments[0], "Scripts.foreach")?;
        let function = retained_argument(engine, &arguments[1], "Scripts.foreach")?;
        let extra = arguments[2..]
            .iter()
            .map(|value| owned_from_variant(engine, services, value))
            .collect::<Result<Vec<_>, _>>()?;
        let mut anchor = None;
        let objthis = match objthis {
            Some(object) => match object.engine_id() {
                Some(id) => id.as_ptr(),
                None => {
                    let handle = object.owned_handle().ok_or_else(|| {
                        "Scripts.foreach: the receiver has no engine handle".to_string()
                    })?;
                    let retained = retain_object(engine, services, &handle)?;
                    let id = retained.raw_id().as_ptr();
                    anchor = Some(retained);
                    id
                }
            },
            None => ptr::null_mut(),
        };
        let answer = run_foreach(engine, services, &target, function, extra, objthis);
        drop(anchor);
        answer
    })
}

fn scripts_get_md5_hash_string(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    dispatch(engine, "Scripts.getMD5HashString", |_engine, _services| {
        md5_hash_string(arguments)
    })
}

fn scripts_prop_set(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    dispatch(engine, "Scripts.propSet", |engine, services| {
        if arguments.len() < 3 {
            return Err("Scripts.propSet requires at least 3 arguments".into());
        }
        let target = retained_argument(engine, &arguments[0], "Scripts.propSet")?;
        // An integer key reads as its decimal form, so `PropSet` routes to the
        // array's numeric lookup.
        let key = variant_string(&arguments[1]);
        let value = owned_from_variant(engine, services, &arguments[2])?;
        let flag = arguments
            .get(3)
            .map(flag_argument)
            .unwrap_or(TJS_MEMBERENSURE);
        run_prop_set(engine, services, &target, &key, value, flag)
    })
}

fn scripts_prop_get(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    dispatch(engine, "Scripts.propGet", |engine, services| {
        if arguments.len() < 2 {
            return Err("Scripts.propGet requires at least 2 arguments".into());
        }
        let target = retained_argument(engine, &arguments[0], "Scripts.propGet")?;
        let key = variant_string(&arguments[1]);
        let flag = arguments
            .get(2)
            .map(flag_argument)
            .unwrap_or(TJS_MEMBERMUSTEXIST);
        run_prop_get(engine, services, &target, &key, flag)
    })
}

fn scripts_safe_eval_storage(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    dispatch(engine, "Scripts.safeEvalStorage", |engine, services| {
        safe_eval_storage(engine, services, arguments)
    })
}

fn scripts_rehash(engine: *mut c_void, _arguments: &[Variant]) -> Result<Variant, ObjectError> {
    // The member map grows itself when an insertion fills it, so there is
    // no rebuild request to make. The member still answers void, as it does
    // for every call.
    dispatch(engine, "Scripts.rehash", |_engine, _services| {
        Ok(Owned::Void)
    })
}

// ---------------------------------------------------------------------------
// constants
// ---------------------------------------------------------------------------

/// The `pf*` flag constants and their values.
const PF_CONSTANTS: &[(&str, i64)] = &[
    ("pfMemberEnsure", TJS_MEMBERENSURE),
    ("pfMemberMustExist", TJS_MEMBERMUSTEXIST),
    ("pfIgnoreProp", TJS_IGNOREPROP),
    ("pfHiddenMember", TJS_HIDDENMEMBER),
    ("pfStaticMember", TJS_STATICMEMBER),
];

// ---------------------------------------------------------------------------
// registration
// ---------------------------------------------------------------------------

/// Register the plugin's native surface on the VM.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let engine = unsafe { ctx.engine() };
    let raw = engine.raw() as *mut c_void;
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let globals = unsafe { ctx.services() }.script_globals();

    let methods: [(&'static str, ScriptsMethod); 12] = [
        ("getObjectKeys", scripts_get_object_keys),
        ("getObjectCount", scripts_get_object_count),
        ("getObjectContext", scripts_get_object_context),
        ("isNullContext", scripts_is_null_context),
        ("equalStruct", scripts_equal_struct),
        (
            "equalStructNumericLoose",
            scripts_equal_struct_numeric_loose,
        ),
        ("getMD5HashString", scripts_get_md5_hash_string),
        ("clone", scripts_clone),
        ("propSet", scripts_prop_set),
        ("propGet", scripts_prop_get),
        ("safeEvalStorage", scripts_safe_eval_storage),
        ("rehash", scripts_rehash),
    ];
    for (name, f) in methods {
        registry::add_member(
            &globals,
            "Scripts",
            name,
            tjs::native_seam::static_member(move |_class, arguments, _objthis| f(raw, arguments)),
        )
        .map_err(|error| CompatError::Register(format!("scripts_ex: Scripts.{name}: {error}")))?;
    }

    // `Scripts.foreach` runs an anonymous callback with the helper's calling
    // context as its `this` when the callback carries no receiver of its own.
    registry::add_member(
        &globals,
        "Scripts",
        "foreach",
        tjs::native_seam::static_member(move |_class, arguments, objthis| {
            scripts_foreach(raw, arguments, objthis)
        }),
    )
    .map_err(|error| CompatError::Register(format!("scripts_ex: Scripts.foreach: {error}")))?;

    for &(name, value) in PF_CONSTANTS {
        registry::add_member(
            &globals,
            "Scripts",
            name,
            tjs::native_seam::value(move |_| tjs::Variant::Integer(value)),
        )
        .map_err(|error| CompatError::Register(format!("scripts_ex: Scripts.{name}: {error}")))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::storage_name;

    /// Reference `TVPExtractStorageName` splits on `/`, `\` and the archive
    /// delimiter `>` (`reference/cpp/core/base/StorageIntf.cpp:809-830`).
    #[test]
    fn storage_name_splits_on_the_archive_delimiter() {
        assert_eq!(storage_name("arc.xp3>dir/file.tjs"), "file.tjs");
        assert_eq!(storage_name("arc.xp3>member.tjs"), "member.tjs");
        assert_eq!(storage_name("dir/file.tjs"), "file.tjs");
        assert_eq!(storage_name("dir\\file.tjs"), "file.tjs");
    }
}
