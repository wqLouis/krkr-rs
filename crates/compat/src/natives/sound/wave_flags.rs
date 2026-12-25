//! The `WaveFlags` native class — the conditional-loop flag surface behind
//! `WaveSoundBuffer.flags`.
//!
//! The class object and every instance it makes come from one Rust member
//! table. `count` and `N` publish the flag count as class values; the sixteen
//! numeric members read and write the owning buffer's loop flags; `reset`
//! clears them. The proxy is cached on the owning
//! [`SoundObject`](super::SoundObject), so `buffer.flags === buffer.flags`.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::rc::Rc;

use tjs::native_seam::{self, MemberFn, NativeClass};
use tjs::vm::runtime::object::Dispatch;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{NativeInstance, ObjectError};

use crate::engine_api::LOOP_FLAG_COUNT;
use crate::{CompatCtx, CompatError, CompatServices};

use super::bound;
use crate::native_util::{class_only, engine_error};

/// The names the numeric flag properties are published under.
const FLAG_NAMES: [&str; LOOP_FLAG_COUNT] = [
    "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12", "13", "14", "15",
];

/// Payload of one `WaveFlags` object: the owning buffer's dispatch id.
struct WaveFlagsInst {
    buffer: Option<u64>,
}

/// Builds the payload a class construction installs on a new instance.
fn payload(arguments: &[Variant]) -> Result<WaveFlagsInst, ObjectError> {
    let id = arguments
        .first()
        .ok_or(ObjectError::ParameterCount)?
        .to_integer()
        .map_err(|error| engine_error(error.to_string()))?;
    let buffer = u64::try_from(id.max(0))
        .map_err(|_| engine_error("WaveFlags: the buffer id is out of range"))?;
    Ok(WaveFlagsInst {
        buffer: Some(buffer),
    })
}

/// Runs `f` with the bound services and the owning buffer id.
///
/// An unbound payload answers `None`: flag reads yield `0` and writes do
/// nothing until a buffer is attached.
fn with_buffer<R>(
    engine: *mut c_void,
    payload: &WaveFlagsInst,
    what: &str,
    f: impl FnOnce(&CompatServices, u64) -> R,
) -> Result<Option<R>, ObjectError> {
    let Some(buffer) = payload.buffer else {
        return Ok(None);
    };
    let Ok((_resolved, ctx)) = bound(engine) else {
        return Err(engine_error(format!(
            "WaveFlags.{what}: compat context is not bound"
        )));
    };
    // SAFETY: the context came from the installed binding, which keeps the
    // boxed services alive until uninstall.
    let services = unsafe { ctx.services() };
    Ok(Some(f(services, buffer)))
}

/// Reads one flag: an unopened source has no flags and reads as zero.
fn flag_get(
    engine: *mut c_void,
    index: usize,
    payload: &WaveFlagsInst,
) -> Result<Variant, ObjectError> {
    let value = match with_buffer(engine, payload, "get", |services, buffer| {
        super::with_object(services, buffer, |object, _mixer| {
            if object.source.is_some() {
                object.buffer.flags().get(index)
            } else {
                0
            }
        })
    })? {
        Some(Some(value)) => value,
        Some(None) | None => 0,
    };
    Ok(Variant::Integer(i64::from(value)))
}

/// Writes one flag and reapplies the flag array to the buffer's channel.
fn flag_set(
    engine: *mut c_void,
    index: usize,
    payload: &WaveFlagsInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let value = value
        .to_integer()
        .map_err(|error| engine_error(error.to_string()))?;
    let value = i32::try_from(value)
        .map_err(|_| engine_error("WaveFlags: the flag value is out of range"))?;
    with_buffer(engine, payload, "set", |services, buffer| {
        super::with_object(services, buffer, |object, mixer| {
            if object.source.is_none() {
                return;
            }
            object.buffer.flags_mut().set(index, value);
            if let Some(channel) = mixer.channel(object.channel_id) {
                object.buffer.apply_flags_to(channel);
            }
        })
    })?;
    Ok(Variant::Void)
}

/// Clears every flag and reapplies the empty array to the buffer's channel.
fn reset(engine: *mut c_void, payload: &WaveFlagsInst) -> Result<Variant, ObjectError> {
    with_buffer(engine, payload, "reset", |services, buffer| {
        super::with_object(services, buffer, |object, mixer| {
            if object.source.is_none() {
                return;
            }
            object.buffer.flags_mut().reset();
            if let Some(channel) = mixer.channel(object.channel_id) {
                object.buffer.apply_flags_to(channel);
            }
        })
    })?;
    Ok(Variant::Void)
}

/// The one class object a script reads under `WaveFlags`.
fn rust_class(engine: *mut c_void) -> Rc<NativeClass> {
    let mut table: Vec<(&'static str, MemberFn)> = Vec::new();
    for (index, name) in FLAG_NAMES.iter().enumerate() {
        table.push((
            name,
            native_seam::property(
                move |payload: &WaveFlagsInst| flag_get(engine, index, payload),
                Some(move |payload: &mut WaveFlagsInst, value: &Variant| {
                    flag_set(engine, index, payload, value)
                }),
                class_only,
            ),
        ));
    }
    table.push((
        "count",
        native_seam::property::<WaveFlagsInst>(
            |_payload| Ok(Variant::Integer(LOOP_FLAG_COUNT as i64)),
            None::<fn(&mut WaveFlagsInst, &Variant) -> Result<Variant, ObjectError>>,
            class_only,
        ),
    ));
    table.push((
        "N",
        native_seam::property::<WaveFlagsInst>(
            |_payload| Ok(Variant::Integer(LOOP_FLAG_COUNT as i64)),
            None::<fn(&mut WaveFlagsInst, &Variant) -> Result<Variant, ObjectError>>,
            class_only,
        ),
    ));
    table.push((
        "reset",
        native_seam::instance(move |payload: &mut WaveFlagsInst, _arguments, _objthis| {
            reset(engine, payload)
        }),
    ));
    table.push(("finalize", native_seam::finalizer()));

    NativeClass::new(
        "WaveFlags",
        Rc::new(()),
        table,
        Some(Rc::new(|class, arguments| {
            let receiver: Rc<dyn Dispatch> =
                NativeInstance::new(class, "WaveFlags", payload(arguments)?);
            native_seam::class_named_constructor(class, &receiver, payload)?;
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    )
}

/// Publish the `WaveFlags` class through the Rust member-table seam.
pub(super) fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let engine = unsafe { ctx.engine() }.raw() as *mut c_void;
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    unsafe { ctx.engine() }
        .register_rust_class(rust_class(engine))
        .map_err(CompatError::Register)
}
