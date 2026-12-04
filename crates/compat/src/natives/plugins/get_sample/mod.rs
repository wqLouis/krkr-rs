//! `getSample.dll` plugin — a full port of `reference/cpp/plugins/getSample.cpp`.
//!
//! The reference attaches two groups of members to the already-registered
//! `WaveSoundBuffer` class:
//!
//! * the legacy `getSample(n)` function (`NCB_ATTACH_FUNCTION`): it allocates a
//!   buffer of `n` 16-bit samples, calls the object's `getVisBuffer` into it and
//!   returns the mean of the non-negative samples (a negative sample is treated
//!   as "no sample" and skipped). With no argument it uses `100`.
//! * the new-style `WaveSoundBufferAdd` class (`NCB_ATTACH_CLASS_WITH_HOOK`):
//!   the `sampleValue` read-only property and the `sampleCount` /
//!   `sampleAhead` read/write properties, plus the `setDefaultCounts` /
//!   `setDefaultAheads` functions that change the defaults for objects created
//!   afterwards. `sampleValue` zeroes an `sampleCount`-sample buffer, calls
//!   `getVisBuffer(buf, counts, 1, aheads)` and returns the squared peak
//!   amplitude in `0.0..=1.0` (`(max|sample| / 32768)²`).
//!
//! The members are published when a script calls
//! `Plugins.link("getSample.dll")`, not when the engine starts. The
//! shipped `system/voice.tjs` relies on that timing: it probes
//! `typeof WaveSoundBuffer.setDefaultAheads` before linking the module and
//! only then publishes the `WaveSoundBuffer.enableGetSample` flag its
//! `onFlip` action reads.
//!
//! # Instance state
//!
//! The reference keeps the per-object `counts` / `aheads` (and the reusable
//! sample buffer) in a native instance attached to the `WaveSoundBuffer`
//! object by `NCB_GET_INSTANCE_HOOK`. This port adds the members to the class's
//! one Rust member table (`native_seam` through `registry::add_member`), so
//! they are ordinary class members: an instance reaches them through the class
//! chain and the class object carries them too. The per-object parameters live
//! in a per-engine map keyed by the object's runtime identity — never by the
//! receiver's address, which the bridge does not keep stable across one call.
//! That identity outlives the buffer's playback state, which is what lets a
//! manual `finalize` drop the parameters and the next access re-seed them.
//!
//! `getVisBuffer` itself is the L2 playback state's own method: this plugin
//! never reaches into the `sound` module's state, it invokes the object's
//! script-visible method through the engine entry, so a script member
//! installed on the instance wins over the class's method.
#![allow(unsafe_code)]

use std::any::Any;
use std::ffi::c_void;
use std::rc::Rc;

use tjs::native_seam::{self, MemberFn, NativeClass};
use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::Variant;
use tjs::{Tjs2Engine, TjsValue};

use crate::collections::Map;
use crate::natives::sound::{
    VisBufferRegistration, enable_vis_buffer, instance_dispatch, payload_dispatch,
    read_vis_samples_from_payload, retain_handle, teardown_instance,
};
use crate::natives::system::resolve;
use crate::{CompatCtx, CompatError, CompatServices};

/// Default `sampleCount` (reference `WaveSoundBufferAdd::defaultCounts`).
const DEFAULT_COUNTS: i32 = 100;
/// Default `sampleAhead` (reference `WaveSoundBufferAdd::defaultAheads`).
const DEFAULT_AHEADS: i32 = 0;
/// The legacy `getSample()` default sample count (hard-coded in the reference).
const LEGACY_DEFAULT_COUNTS: i32 = 100;
/// Full-scale value of a signed 16-bit sample.
const SAMPLE_SCALE: f64 = 32768.0;

// ---------------------------------------------------------------------------
// Per-engine dispatch state
// ---------------------------------------------------------------------------

/// Per-object parameters, the port of the reference `WaveSoundBufferAdd`
/// `counts` / `aheads` fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SampleParams {
    counts: i32,
    aheads: i32,
}

/// One of the two per-object parameters.
#[derive(Clone, Copy)]
enum Field {
    /// `sampleCount`.
    Counts,
    /// `sampleAhead`.
    Ahead,
}

impl Field {
    /// The member the parameter belongs to.
    fn name(self) -> &'static str {
        match self {
            Self::Counts => "sampleCount",
            Self::Ahead => "sampleAhead",
        }
    }

    /// The parameter's value.
    fn read(self, params: &SampleParams) -> i32 {
        match self {
            Self::Counts => params.counts,
            Self::Ahead => params.aheads,
        }
    }

    /// Write the parameter.
    fn write(self, params: &mut SampleParams, value: i32) {
        match self {
            Self::Counts => params.counts = value,
            Self::Ahead => params.aheads = value,
        }
    }
}

/// `getSample.dll` dispatch state, keyed by type inside
/// [`CompatServices::state`](crate::CompatServices::state).
struct GetSampleState {
    /// Defaults applied to an object the first time a member touches it.
    default_counts: i32,
    default_aheads: i32,
    /// Per-object parameters keyed by the object's runtime identity.
    params: Map<u64, SampleParams>,
}

impl Default for GetSampleState {
    fn default() -> Self {
        Self {
            default_counts: DEFAULT_COUNTS,
            default_aheads: DEFAULT_AHEADS,
            params: Map::default(),
        }
    }
}

// ---------------------------------------------------------------------------
// Marshalling helpers
// ---------------------------------------------------------------------------

/// A native failure with the text a script sees.
fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

/// A write to an instance property on the class object has no payload.
fn class_only() -> ObjectError {
    ObjectError::CallNotServed
}

/// Resolve the bound engine.
fn bound(
    engine: *mut c_void,
) -> Result<(crate::natives::system::EngineBinding, CompatCtx), ObjectError> {
    let resolved =
        resolve(engine).ok_or_else(|| engine_error("getSample: compat context is not bound"))?;
    let ctx = resolved.ctx();
    Ok((resolved, ctx))
}

/// TJS `AsInteger` coercion: reals truncate and strings read their leading
/// number, the way a `(int)` cast of a variant does.
fn variant_i64(value: &Variant) -> i64 {
    match value {
        Variant::Integer(number) => *number,
        Variant::Real(number) => *number as i64,
        Variant::String(text) => crate::natives::system::tjs_string_to_integer(&text.to_string()),
        Variant::Void | Variant::Object(_) | Variant::Octet(_) => 0,
    }
}

/// Read (initializing on first use) the per-object parameters of `key`.
///
/// The returned flag is `true` when the entry was just created; the caller
/// then performs the reference constructor's `useVisBuffer = true` side
/// effect. The state borrow is released before returning, so the caller may
/// safely re-enter the VM.
fn object_params(services: &CompatServices, key: u64) -> (SampleParams, bool) {
    let mut state = services.state::<GetSampleState>();
    if let Some(params) = state.params.get(&key) {
        return (*params, false);
    }
    let params = SampleParams {
        counts: state.default_counts,
        aheads: state.default_aheads,
    };
    state.params.insert(key, params);
    (params, true)
}

/// Write one parameter, creating the entry from the current defaults first.
///
/// Returns whether the entry was created, so the caller can run the
/// constructor's `useVisBuffer` write.
fn write_param(services: &CompatServices, key: u64, field: Field, value: i32) -> bool {
    let mut state = services.state::<GetSampleState>();
    if let Some(params) = state.params.get_mut(&key) {
        field.write(params, value);
        return false;
    }
    let mut params = SampleParams {
        counts: state.default_counts,
        aheads: state.default_aheads,
    };
    field.write(&mut params, value);
    state.params.insert(key, params);
    true
}

/// The object a member was called on.
fn require_object(
    class: &NativeClass,
    objthis: Option<&dyn Dispatch>,
    what: &str,
) -> Result<Rc<dyn Dispatch>, ObjectError> {
    instance_dispatch(class, objthis).ok_or_else(|| {
        engine_error(format!(
            "WaveSoundBuffer.{what}: not a WaveSoundBuffer object"
        ))
    })
}

/// The object a property accessor's payload belongs to.
fn payload_object(payload: &dyn Any, what: &str) -> Result<Rc<dyn Dispatch>, ObjectError> {
    payload_dispatch(payload).ok_or_else(|| {
        engine_error(format!(
            "WaveSoundBuffer.{what}: not a WaveSoundBuffer object"
        ))
    })
}

/// The identity the per-object parameters are keyed by.
fn object_key(object: &Rc<dyn Dispatch>) -> Result<u64, ObjectError> {
    object.object_id().ok_or(ObjectError::InvalidObject)
}

/// Perform the first-use constructor's `useVisBuffer = 1` write.
///
/// A failure is logged and the member continues: an object whose playback state
/// was torn down has no visualization buffer to enable.
fn mark_use_vis_buffer(engine: *mut c_void, payload: &dyn Any) {
    if let Err(error) = enable_vis_buffer(engine, payload) {
        log::warn!("compat.plugin: getSample useVisBuffer=1 failed: {error}");
    }
}

/// Invoke the object's own `getVisBuffer(buffer, count, 1[, ahead])` method,
/// passing the sample buffer as the integer its address names.
///
/// Returns the sample count the method reported, coerced with TJS
/// `AsInteger` semantics.
fn call_get_vis_buffer(
    host: &Tjs2Engine,
    services: &CompatServices,
    object: &Rc<dyn Dispatch>,
    buffer: *mut i16,
    buffer_len: usize,
    count: i32,
    aheads: Option<i32>,
) -> Result<i64, String> {
    // Register the caller-owned destination for the duration of the call, so
    // `getVisBuffer` accepts this address and clamps its write to `buffer_len`.
    let _registration = VisBufferRegistration::register(services, buffer, buffer_len);
    let retained = retain_handle(host, Rc::clone(object)).map_err(|error| error.to_string())?;
    let mut arguments = vec![
        TjsValue::Integer(buffer as i64),
        TjsValue::Integer(i64::from(count)),
        TjsValue::Integer(1),
    ];
    if let Some(aheads) = aheads {
        arguments.push(TjsValue::Integer(i64::from(aheads)));
    }
    let result = host.call_member(retained.raw_id(), "getVisBuffer", &arguments)?;
    Ok(match result {
        TjsValue::Integer(value) => value,
        TjsValue::Real(value) => value as i64,
        TjsValue::String(value) => crate::natives::system::tjs_string_to_integer(&value),
        _ => 0,
    })
}

/// Whether the instance carries its own *script* `getVisBuffer`, which is what
/// has to run instead of the class's reader.
///
/// A script subclass receives a copy of the class's own methods when it is
/// constructed, so the member being present is not enough: only a value whose
/// call is code outranks the class.
fn has_script_get_vis_buffer(object: &Rc<dyn Dispatch>) -> bool {
    let name = TjsString::from("getVisBuffer");
    let Some(Ok(Variant::Object(closure))) = object.func_member(&name, Some(object.as_ref()))
    else {
        return false;
    };
    match closure.object() {
        Some(target) => target.context().is_some(),
        None => false,
    }
}

/// Read the samples `sampleValue` reduces, from a member that already holds the
/// payload: a script `getVisBuffer` installed on the instance runs through the
/// engine, and anything else is the class's own reader, called directly because
/// re-entering the member would borrow the payload cell a second time.
fn read_samples(
    engine: *mut c_void,
    host: &Tjs2Engine,
    services: &CompatServices,
    object: &Rc<dyn Dispatch>,
    payload: &dyn Any,
    buffer: &mut [i16],
    params: SampleParams,
) -> Result<i64, String> {
    if has_script_get_vis_buffer(object) {
        return call_get_vis_buffer(
            host,
            services,
            object,
            buffer.as_mut_ptr(),
            buffer.len(),
            params.counts,
            Some(params.aheads),
        );
    }
    // Register the caller-owned destination for the duration of the read, so
    // the class's `getVisBuffer` accepts this address and clamps its write.
    let _registration =
        VisBufferRegistration::register(services, buffer.as_mut_ptr(), buffer.len());
    read_vis_samples_from_payload(
        engine,
        payload,
        buffer.as_mut_ptr(),
        params.counts,
        1,
        params.aheads,
    )
    .map_err(|error| error.to_string())
}

// ---------------------------------------------------------------------------
// Sample reductions (the reference formulas, factored for unit tests)
// ---------------------------------------------------------------------------

/// Reference legacy `getSample` reduction: the mean of the non-negative
/// samples, or `0` when the buffer has none. Negative samples are ignored.
fn average_non_negative(samples: &[i16]) -> i64 {
    let mut count = 0i64;
    let mut sum = 0i64;
    for &sample in samples {
        if sample >= 0 {
            sum += i64::from(sample);
            count += 1;
        }
    }
    if count > 0 { sum / count } else { 0 }
}

/// Reference `sampleValue` reduction: the squared peak amplitude over the first
/// `count` samples, normalized to `0.0..=1.0`. `count` is clamped to the
/// buffer length so a malformed `getVisBuffer` result cannot read past the end.
fn peak_power(samples: &[i16], count: i64) -> f64 {
    let count = count.clamp(0, samples.len() as i64) as usize;
    let peak = samples[..count]
        .iter()
        .map(|sample| i32::from(sample.unsigned_abs()))
        .max()
        .unwrap_or(0);
    let normalized = f64::from(peak) / SAMPLE_SCALE;
    normalized * normalized
}

// ---------------------------------------------------------------------------
// Members
// ---------------------------------------------------------------------------

/// Legacy `getSample([n])` — mean of the current playback samples.
fn get_sample_body(
    engine: *mut c_void,
    class: &NativeClass,
    arguments: &[Variant],
    objthis: Option<&dyn Dispatch>,
) -> Result<Variant, ObjectError> {
    let count = match arguments.first() {
        Some(value) => variant_i64(value) as i32,
        None => LEGACY_DEFAULT_COUNTS,
    };
    if count <= 0 {
        // The result is only filled for a positive count.
        return Ok(Variant::Void);
    }
    let object = require_object(class, objthis, "getSample")?;
    let (resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved `ctx` from the installed binding.
    let services = unsafe { ctx.services() };
    let len = usize::try_from(count)
        .map_err(|_| engine_error("WaveSoundBuffer.getSample: the sample count is out of range"))?;
    let mut buffer = vec![0i16; len];
    call_get_vis_buffer(
        resolved.engine(),
        services,
        &object,
        buffer.as_mut_ptr(),
        buffer.len(),
        count,
        None,
    )
    .map_err(|error| engine_error(format!("WaveSoundBuffer.getSample: {error}")))?;
    Ok(Variant::Integer(average_non_negative(&buffer)))
}

/// `sampleValue` getter — squared peak amplitude of the current samples.
fn sample_value_get(engine: *mut c_void, payload: &dyn Any) -> Result<Variant, ObjectError> {
    let object = payload_object(payload, "sampleValue")?;
    let (resolved, ctx) = bound(engine)?;
    let host = resolved.engine();
    // SAFETY: the caller resolved `ctx` from the installed binding.
    let services = unsafe { ctx.services() };
    let key = object_key(&object)?;
    let (params, created) = object_params(services, key);
    if created {
        mark_use_vis_buffer(engine, payload);
    }
    let len = usize::try_from(params.counts.max(0)).map_err(|_| {
        engine_error("WaveSoundBuffer.sampleValue: the sample count is out of range")
    })?;
    let mut buffer = vec![0i16; len];
    // The reference logs a `getVisBuffer` failure and keeps going with the
    // zeroed buffer; reproduce that here.
    let reported = match read_samples(
        engine,
        host,
        services,
        &object,
        payload,
        &mut buffer,
        params,
    ) {
        Ok(count) => count,
        Err(error) => {
            log::warn!("compat.plugin: getSample sampleValue getVisBuffer failed: {error}");
            0
        }
    };
    // `cnt = (cnt > counts || cnt < 0) ? counts : cnt;`
    let cnt = if reported > i64::from(params.counts) || reported < 0 {
        i64::from(params.counts)
    } else {
        reported
    };
    Ok(Variant::Real(peak_power(&buffer, cnt)))
}

/// `setDefaultCounts(count)` — the default `sampleCount` for new objects.
///
/// The reference registers this through `NCB_ATTACH_FUNCTION`, which wraps
/// the C++ function in ncbind's `doInvoke` — a call with fewer arguments
/// than the signature has parameters fails with `TJS_E_BADPARAMCOUNT`
/// (`reference/cpp/core/plugin/ncbind.hpp:1178`).
fn set_default_counts_body(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error(
            "WaveSoundBuffer.setDefaultCounts requires 1 argument",
        ));
    };
    let count = variant_i64(first) as i32;
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved `ctx` from the installed binding.
    let services = unsafe { ctx.services() };
    services.state::<GetSampleState>().default_counts = count;
    Ok(Variant::Void)
}

/// `setDefaultAheads(ahead)` — the default `sampleAhead` for new objects.
///
/// Arity as in [`set_default_counts_body`].
fn set_default_aheads_body(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error(
            "WaveSoundBuffer.setDefaultAheads requires 1 argument",
        ));
    };
    let ahead = variant_i64(first) as i32;
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved `ctx` from the installed binding.
    let services = unsafe { ctx.services() };
    services.state::<GetSampleState>().default_aheads = ahead;
    Ok(Variant::Void)
}

/// `finalize()` — the reference `~WaveSoundBufferAdd` destructor: drop the
/// per-object parameters.
///
/// This member replaces the playback class's own `finalize` in the one member
/// table, so it also runs that teardown: a buffer invalidated with this plugin
/// linked stops playing exactly as it does without it.
fn finalize_body(
    engine: *mut c_void,
    class: &NativeClass,
    objthis: Option<&dyn Dispatch>,
) -> Result<Variant, ObjectError> {
    let key = instance_dispatch(class, objthis).and_then(|object| object.object_id());
    if let Some(key) = key {
        let (_resolved, ctx) = bound(engine)?;
        // SAFETY: the caller resolved `ctx` from the installed binding.
        let services = unsafe { ctx.services() };
        services.state::<GetSampleState>().params.remove(&key);
    }
    teardown_instance(engine, class, objthis)?;
    Ok(Variant::Void)
}

/// One `sampleCount` / `sampleAhead` property: the getter creates the entry
/// (running the constructor) and the setter writes one field.
fn params_member(engine: *mut c_void, field: Field) -> MemberFn {
    let get_engine = engine;
    let set_engine = engine;
    MemberFn::InstanceProperty {
        get: Rc::new(move |payload: &dyn Any| {
            let object = payload_object(payload, field.name())?;
            let (_resolved, ctx) = bound(get_engine)?;
            // SAFETY: the caller resolved `ctx` from the installed binding.
            let services = unsafe { ctx.services() };
            let key = object_key(&object)?;
            let (params, created) = object_params(services, key);
            if created {
                mark_use_vis_buffer(get_engine, payload);
            }
            Ok(Variant::Integer(i64::from(field.read(&params))))
        }),
        set: Some(Rc::new(move |payload: &mut dyn Any, value: &Variant| {
            let object = payload_object(payload, field.name())?;
            let (_resolved, ctx) = bound(set_engine)?;
            // SAFETY: the caller resolved `ctx` from the installed binding.
            let services = unsafe { ctx.services() };
            let key = object_key(&object)?;
            if write_param(services, key, field, variant_i64(value) as i32) {
                mark_use_vis_buffer(set_engine, payload);
            }
            Ok(Variant::Void)
        })),
        write: class_only,
    }
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

/// Publish the plugin's members on the Rust `WaveSoundBuffer` class.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let engine = unsafe { ctx.engine() }.raw() as *mut c_void;
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    let globals = services.script_globals();
    let add = |name: &'static str, member: MemberFn| {
        tjs::vm::runtime::natives::registry::add_member(&globals, "WaveSoundBuffer", name, member)
            .map_err(|error| {
                CompatError::Register(format!(
                    "getSample: could not add WaveSoundBuffer.{name}: {error}"
                ))
            })
    };

    add(
        "getSample",
        native_seam::static_member(move |class, arguments, objthis| {
            get_sample_body(engine, class, arguments, objthis)
        }),
    )?;
    add(
        "setDefaultCounts",
        native_seam::static_member(move |_class, arguments, _objthis| {
            set_default_counts_body(engine, arguments)
        }),
    )?;
    add(
        "setDefaultAheads",
        native_seam::static_member(move |_class, arguments, _objthis| {
            set_default_aheads_body(engine, arguments)
        }),
    )?;
    add(
        "sampleValue",
        MemberFn::InstanceProperty {
            get: Rc::new(move |payload: &dyn Any| sample_value_get(engine, payload)),
            set: None,
            write: class_only,
        },
    )?;
    add("sampleCount", params_member(engine, Field::Counts))?;
    add("sampleAhead", params_member(engine, Field::Ahead))?;
    add(
        "finalize",
        native_seam::static_member(move |class, _arguments, objthis| {
            finalize_body(engine, class, objthis)
        }),
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Unit tests (the pure reference formulas)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_average_ignores_negative_samples() {
        // (10 + 20 + 0) / 3 — the -5 is skipped.
        assert_eq!(average_non_negative(&[10, -5, 20, 0]), 10);
        // All negative -> 0.
        assert_eq!(average_non_negative(&[-1, -2]), 0);
        // Empty -> 0.
        assert_eq!(average_non_negative(&[]), 0);
    }

    #[test]
    fn sample_value_is_the_squared_normalized_peak() {
        // Peak 16384 -> (16384/32768)^2 = 0.25.
        let samples = [0, 16384, -16384, 100];
        assert!((peak_power(&samples, 4) - 0.25).abs() < f64::EPSILON);
        // Only the first `count` samples are considered.
        assert_eq!(peak_power(&samples, 0), 0.0);
        // `i16::MIN` has magnitude 32768 -> 1.0.
        assert!((peak_power(&[i16::MIN], 1) - 1.0).abs() < f64::EPSILON);
        // A count past the end cannot read out of bounds.
        assert!((peak_power(&[i16::MAX], 99) - (32767.0_f64 / 32768.0).powi(2)).abs() < 1e-12);
    }
}
