//! `PSBFile` native class — the `psbfile.dll` plugin surface.
//!
//! Behavioral reference: `reference/cpp/plugins/psbfile/` (`main.cpp`,
//! `PSBFile.{h,cpp}`, `PSBValue.{h,cpp}`, `PSBHeader.h`, `PSBEnums.h`,
//! `PSBStreamDecompress.cpp`, `PSBLz4Stream.cpp`, `types/*`). The reference
//! registers a factory that accepts an optional path plus the `root` and
//! `load` members; the class's other accessors are not script-visible because
//! PSB values are converted to native TJS `Array`/`Dictionary` objects when
//! `root` is read.
//!
//! # Registered surface
//!
//! * constructor `PSBFile()` or `PSBFile(path)` — exactly the reference
//!   factory (`main.cpp:119-131`): no arguments make an empty instance, a
//!   single string argument loads immediately (a *storage* failure still
//!   raises, like the reference's `TVPCreateStream`, while a *parse* failure
//!   is ignored exactly like the reference, which discards the
//!   `loadPSBFile` result); every other argument combination raises
//!   `TJS_E_INVALIDPARAM`. The reference factory takes no seed argument
//!   (`main.cpp:124-129`), so neither does the port.
//! * `load(path)` → `bool` — exactly one argument (`main.cpp:51`), a string
//!   loads and returns `true`/`false` (`main.cpp:54-78`), an octet returns
//!   `false` (`main.cpp:70-72`), anything else raises `TJS_E_INVALIDPARAM`
//!   (`main.cpp:74`). Storage failures raise (the reference's
//!   `TVPCreateStream` throws, `core/base/StorageIntf.cpp:1189-1219`);
//!   parse failures return `false` (`main.cpp:56-58`).
//! * property `root` — a **fresh** `Dictionary` per read (reference
//!   `getRoot`, `main.cpp:29-42`). When no file is loaded, or the container's
//!   root value is not a dictionary (`getObjects()` null-casts to an empty
//!   object), the result is an empty `Dictionary`, never an error.
//!
//! # Serialized value shapes (`PSBValue.cpp:166-226`)
//!
//! * `PSBNull` → **void** (`:166`), `PSBBool` → integer 0/1 (`:168`),
//!   integers → integer, floats/doubles → real (`:170-183`), strings →
//!   string (`:199`);
//! * `PSBArray` of `u32` → an Array of **int32** values
//!   (`:185-197`: `static_cast<tjs_int32>(i)`), so entries above
//!   `i32::MAX` wrap to negative;
//! * `PSBResource` → a TJS **octet** (`:201-204`) — octet values cannot
//!   cross the port's member ABI as scalars, so resource members are
//!   installed on the parent object through the engine's octet member
//!   setter (see [`set_built`]);
//! * nested lists/dictionaries → real TJS `Array`/`Dictionary` objects.
//!
//! # The `psb://` media
//!
//! A successful `load` registers the container's **root-level** resources in
//! the `psb://` storage media, so a script can open `psb://…` paths
//! afterwards. Only the resources that sit directly under the root are
//! registered; the tree walk that reaches a nested resource belongs to the
//! motion player, which registers the whole tree itself.
//!
//! # The `var://` media
//!
//! A successful `load` publishes the container's **root-level** resources to
//! the `var://` storage media as well, under the name the script reads them
//! through (`<name>/root`, the container's `root` member).
//!
//! The `psb://` media serves the resources under the container's normalized
//! storage name. The `var://` media is the other way to the same resources: a
//! path below the script's global object names them. The media answers a read
//! of a published container from the container itself, so the read costs the
//! resource and not the container.
//!
//! The media is served by the provider in [`media`]: it resolves a member
//! path against the parsed document when the entry is read, so the bytes are
//! not copied into a table. The container name is lower-cased from its first
//! `.`, so `a.psb` and `a.PSB` share one name.
//!
//! # Architecture
//!
//! The class owns the container it loaded in the native instance payload;
//! the container holds the parsed [`container::PsbDocument`] and the index
//! of its chunks, and nothing lives in a process global. Encoding values for
//! TJS builds real TJS `Dictionary`/`Array` objects through the engine, so a
//! game script sees the same shapes as the reference `toTJSVal` conversions.
#![allow(unsafe_code)]

pub(crate) use psd::container;

pub(crate) mod media;

use psd::error::PsbError;

use std::ffi::c_void;
use std::rc::Rc;
use std::time::{Duration, Instant};

use tjs::native_seam::{self, MemberFn, NativeClass, NativeInstance, NativeObject};
use tjs::vm::runtime::bridge::CHandle;
use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{DetachedValue, Tjs2Engine, TjsValue};

use psd::container::PsbValue;

use crate::native_util::services as bound_services;
use crate::natives::construct;
use crate::natives::plugins::var_file;
use crate::natives::storages::extract_storage_name;
use crate::natives::system::{EngineBinding, resolve};
use crate::storage::strip_file_media;
use crate::{CompatCtx, CompatError, CompatServices};

// ---------------------------------------------------------------------------
// Instance payload
// ---------------------------------------------------------------------------

/// The parsed document and the path it was loaded from.
#[derive(Default)]
struct PsbFileInst {
    /// The container the document is held in, with the index of its chunks.
    container: Option<Rc<media::PsbContainer>>,
    path: Option<String>,
}

/// An engine-facing failure, with the text a script sees.
fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

/// The write a class object answers for an instance property it has no
/// instance for.
fn class_only() -> ObjectError {
    ObjectError::CallNotServed
}

/// The engine binding a member runs on.
fn bound(engine: *mut c_void, member: &str) -> Result<EngineBinding, ObjectError> {
    resolve(engine)
        .ok_or_else(|| engine_error(format!("PSBFile.{member}: compat context is not bound")))
}

// ---------------------------------------------------------------------------
// Result marshalling
// ---------------------------------------------------------------------------

/// A retained engine object as a variant, owning the scope that keeps it
/// alive.
fn object_variant(host: &Tjs2Engine, object: DetachedValue) -> Result<Variant, ObjectError> {
    let handle = CHandle::new(Rc::new(host.share()), object)
        .map_err(|error| engine_error(format!("PSBFile: the object was refused: {error}")))?;
    let object: Rc<dyn Dispatch> = Rc::new(handle);
    Ok(Variant::Object(Closure::bound(object)))
}

// ---------------------------------------------------------------------------
// TJS value construction
// ---------------------------------------------------------------------------

/// A value ready to be installed on a TJS object or returned.
enum Built {
    Scalar(TjsValue),
    Object(DetachedValue),
    Octet(Vec<u8>),
}

/// A fresh TJS array: the VM's own array class, the object an array
/// literal produces.
///
/// It is created through the engine's constructor. A script literal (`[]`)
/// would compile and run one script per container, and a scene file holds
/// tens of thousands of them.
fn array_new(host: &Tjs2Engine) -> Result<DetachedValue, String> {
    construct::array(host)
}

/// A fresh TJS dictionary: the VM's own dictionary class, the object a
/// dictionary literal produces.
fn dictionary_new(host: &Tjs2Engine) -> Result<DetachedValue, String> {
    construct::dictionary(host)
}

/// Append `built` to `array`: the VM's `add`, the method a script
/// calls to grow an array.
fn add_built(host: &Tjs2Engine, array: tjs::Tjs2ValueId, built: Built) -> Result<(), String> {
    match built {
        Built::Scalar(value) => host.array_add(array, &value),
        Built::Object(object) => {
            let id = object.raw_id().as_ptr() as usize as u64;
            host.array_add(array, &TjsValue::Retained(id))?;
            drop(object);
            Ok(())
        }
        Built::Octet(bytes) => host.array_add_octet(array, &bytes),
    }
}

/// Install `built` as `key` on `parent`.
fn set_built(
    host: &Tjs2Engine,
    parent: tjs::Tjs2ValueId,
    key: &str,
    built: Built,
) -> Result<(), String> {
    match built {
        Built::Scalar(value) => host.set_member(parent, key, &value),
        Built::Object(object) => {
            let id = object.raw_id().as_ptr() as usize as u64;
            host.set_member(parent, key, &TjsValue::Retained(id))?;
            drop(object);
            Ok(())
        }
        Built::Octet(bytes) => host.set_member_octet(parent, key, &bytes),
    }
}

/// Convert a parsed value into a TJS value/object tree.
fn build_value(
    host: &Tjs2Engine,
    container: &media::PsbContainer,
    value: &PsbValue,
) -> Result<Built, String> {
    match value {
        // Reference `PSBNull::toTJSVal` returns a void variant
        // (`PSBValue.cpp:166`), so the member reads as `void`, not `null`.
        PsbValue::Null => Ok(Built::Scalar(TjsValue::Void)),
        PsbValue::Bool(value) => Ok(Built::Scalar(TjsValue::Integer(i64::from(*value)))),
        PsbValue::Int(value) => Ok(Built::Scalar(TjsValue::Integer(*value))),
        PsbValue::Float(value) => Ok(Built::Scalar(TjsValue::Real(f64::from(*value)))),
        PsbValue::Double(value) => Ok(Built::Scalar(TjsValue::Real(*value))),
        PsbValue::String(value) => Ok(Built::Scalar(TjsValue::String(value.clone()))),
        PsbValue::Resource(reference) => {
            let Some(bytes) = container.bytes(*reference) else {
                let table = if reference.extra { "extra" } else { "normal" };
                return Err(format!(
                    "the container carries no bytes for the resource {} of the {table} chunk table",
                    reference.index
                ));
            };
            Ok(Built::Octet(bytes.to_vec()))
        }
        PsbValue::Array(values) => {
            let array = array_new(host)?;
            for value in values {
                // Reference `PSBArray::toTJSVal` narrows to `tjs_int32`
                // (`PSBValue.cpp:188`), so entries above `i32::MAX` wrap
                // negative.
                host.array_add(array.raw_id(), &TjsValue::Integer(i64::from(*value as i32)))?;
            }
            Ok(Built::Object(array))
        }
        PsbValue::List(items) => {
            let array = array_new(host)?;
            for item in items {
                let built = build_value(host, container, item)?;
                add_built(host, array.raw_id(), built)?;
            }
            Ok(Built::Object(array))
        }
        PsbValue::Dictionary(entries) => {
            let dictionary = dictionary_new(host)?;
            for (key, item) in entries {
                let built = build_value(host, container, item)?;
                set_built(host, dictionary.raw_id(), key, built)?;
            }
            Ok(Built::Object(dictionary))
        }
    }
}

/// Build the `root` dictionary the reference `getRoot` returns
/// (`main.cpp:29-42`).
///
/// The reference only enumerates `getObjects()`, which null-casts for every
/// non-dictionary root and yields an empty custom object; a dictionary root
/// produces a **fresh** object per read.
fn build_root(host: &Tjs2Engine, container: &media::PsbContainer) -> Result<DetachedValue, String> {
    let PsbValue::Dictionary(entries) = container.root() else {
        return dictionary_new(host);
    };
    let dictionary = dictionary_new(host)?;
    for (key, item) in entries {
        let built = build_value(host, container, item)?;
        set_built(host, dictionary.raw_id(), key, built)?;
    }
    Ok(dictionary)
}

// ---------------------------------------------------------------------------
// Slow-step reports
// ---------------------------------------------------------------------------

/// A step that took longer than this many milliseconds is reported in the
/// log.
///
/// The threshold is a few tens of milliseconds: a faster step is a normal
/// one, and only the slow ones are reported.
const SLOW_STEP_MS: f64 = 50.0;

/// The minimum interval between two reports of a slow step.
///
/// A step that runs in every frame would report in every frame; the
/// interval keeps the log readable while the problem stays visible.
const SLOW_REPORT_INTERVAL: Duration = Duration::from_secs(5);

/// The reporter that keeps a slow-step report bounded.
///
/// The reporter holds the time of its last report, so a step that is slow
/// in every frame is reported once per interval instead of once per frame.
#[derive(Default)]
struct SlowReporter {
    /// The time of the last report.
    last: Option<Instant>,
}

impl SlowReporter {
    /// Whether a report is due: the last one is at least the interval old.
    ///
    /// The check is what keeps the report bounded: a step that is slow in
    /// every frame is reported once per interval instead of once per frame.
    fn is_due(&mut self) -> bool {
        let now = Instant::now();
        let due = self
            .last
            .is_none_or(|last| now.duration_since(last) >= SLOW_REPORT_INTERVAL);
        if due {
            self.last = Some(now);
        }
        due
    }
}

/// Whether a step that took `elapsed` is slow enough to report.
///
/// The threshold is what keeps the report quiet: a faster step is a normal
/// one.
fn is_slow(elapsed: Duration) -> bool {
    elapsed.as_secs_f64() * 1000.0 >= SLOW_STEP_MS
}

/// The reporters that keep the slow-step reports bounded.
///
/// The reporters live in the per-engine services, so every container of the
/// engine shares one report interval.
#[derive(Default)]
struct PsbReporters {
    /// The reporter of the container load.
    load: SlowReporter,
    /// The reporter of the root dictionary's build.
    root: SlowReporter,
}

/// Reports a container load that took longer than the threshold.
///
/// The line names the phases: the storage read and the container's parse.
/// The report is bounded: the reporter keeps the interval between two
/// reports, so a load that is slow in every frame does not report in every
/// frame.
fn report_slow_load(
    services: &CompatServices,
    path: &str,
    elapsed: Duration,
    read_ms: f64,
    parse_ms: f64,
) {
    if !is_slow(elapsed) {
        return;
    }
    let mut reporters = services.state::<PsbReporters>();
    if !reporters.load.is_due() {
        return;
    }
    log::warn!(
        "psb: the load of {path:?} took {:.1} ms (storage_read={read_ms:.1} parse={parse_ms:.1})",
        elapsed.as_secs_f64() * 1000.0,
    );
}

/// Reports a root dictionary's build that took longer than the threshold.
///
/// The report is bounded like the load's.
fn report_slow_root(services: &CompatServices, path: &str, elapsed: Duration) {
    if !is_slow(elapsed) {
        return;
    }
    let mut reporters = services.state::<PsbReporters>();
    if !reporters.root.is_due() {
        return;
    }
    log::warn!(
        "psb: the root dictionary of {path:?} took {:.1} ms",
        elapsed.as_secs_f64() * 1000.0,
    );
}

// ---------------------------------------------------------------------------
// The container load
// ---------------------------------------------------------------------------

/// Load `path` through the attached storage and parse it.
///
/// Reference semantics (`psbfile/main.cpp` + `PSBFile.cpp`):
///
/// * a storage-read failure raises — the reference's `TVPCreateStream`
///   throws out of `loadPSBFile` (`core/base/StorageIntf.cpp:1189-1219`,
///   `PSBFile.cpp:531-534`);
/// * a bad signature or `MDF`/`MFL` magic raises — `parsePSBHeader` throws
///   and nothing in `loadPSBFile` catches it (`PSBHeader.h:69-75`,
///   `PSBFile.cpp:546`);
/// * every other parse failure (decompression, encryption, unsupported
///   version, unparsable objects) returns `Ok(false)` with the previous
///   document intact (`PSBFile.cpp:535-551` — `_stream.reset(); return
///   false;`, and `main.cpp:56-58` turns that into `loadSuccess = false`).
fn load_document(ctx: &CompatCtx, inst: &mut PsbFileInst, path: &str) -> Result<bool, String> {
    // SAFETY: the caller resolved `ctx` from the installed binding.
    let services = unsafe { ctx.services() };
    let Some(storage) = services.storage() else {
        return Err("PSBFile: no storage is attached".into());
    };
    let started = Instant::now();
    // SAFETY: the host keeps the attached storage alive for the binding.
    let bytes = unsafe { &*storage }
        .read(strip_file_media(path))
        .map_err(|error| error.to_string())?;
    let read_ms = started.elapsed().as_secs_f64() * 1000.0;
    let parse_started = Instant::now();
    let parsed = container::parse_stream(&bytes, 0);
    let parse_ms = parse_started.elapsed().as_secs_f64() * 1000.0;
    report_slow_load(services, path, started.elapsed(), read_ms, parse_ms);
    match parsed {
        Ok(document) => {
            let document = Rc::new(document);
            // A `load` registers the resources that sit directly under the
            // root: the `psb://` media serves them under the container's
            // normalized name, and the `var://` media serves them under the
            // name the script reads them through. The container the media
            // holds is the one the instance converts, so the document and
            // the index of its chunks have one owner.
            let container = media::media(services)
                .register_root_resources(&normalize_psb_domain(path), Rc::clone(&document));
            inst.container = Some(Rc::clone(&container));
            inst.path = Some(path.to_string());
            publish_to_var_media(services, path, container);
            Ok(true)
        }
        Err(error @ (PsbError::BadSignature(_) | PsbError::ArchiveNotPsb)) => {
            Err(error.to_string())
        }
        Err(error) => {
            // Reference: "cannot load psb file" / "Can not parse objects" →
            // `false` (`main.cpp:56-58`, `PSBFile.cpp:510-511`).
            log::warn!("PSBFile: cannot load {path}: {error}");
            Ok(false)
        }
    }
}

/// Reference `PSBMedia::NormalizeDomainName` (`PSBMedia.cpp:16-22`):
/// lower-case from the first `.` onward.
///
/// The fold is the one the script language's `toLowerCase` applies: `A-Z`
/// and nothing else. A name that carries a full-width uppercase letter
/// (`Ｈ`, U+FF28) keeps that letter; a fold over the whole Unicode range
/// would turn it into `ｈ` (U+FF48) and name the container after a letter
/// no script asks for.
pub(crate) fn normalize_psb_domain(path: &str) -> String {
    match path.find('.') {
        Some(dot) => format!("{}{}", &path[..dot], path[dot..].to_ascii_lowercase()),
        None => path.to_string(),
    }
}

/// Publish the container's root resources to the `var://` media.
///
/// The script reads a container's resources through the container's `root`
/// member, so the container is published under the path that member gives
/// it: `<name>/root`. The name is the one the script holds the container
/// under — the storage's base name, lower-cased
/// (`Storages.extractStorageName(storage).toLowerCase()`, the game's
/// `addPackImageInfo`) — so the media looks the container up where the
/// script looks for it. The `psb://` media names a container by its
/// normalized storage name instead.
///
/// The name is folded the way the script folds it: `A-Z` and nothing else.
/// A name that carries a full-width uppercase letter keeps that letter, so
/// the media finds the container where the script looks for it.
fn publish_to_var_media(services: &CompatServices, path: &str, container: Rc<media::PsbContainer>) {
    let name = extract_storage_name(path).to_ascii_lowercase();
    var_file::publish(services, &format!("{name}/root"), container);
}

// ---------------------------------------------------------------------------
// Constructor and `load`
// ---------------------------------------------------------------------------

/// The payload `new PSBFile()` / `new PSBFile(path)` installs: zero arguments,
/// or exactly one string; anything else is `TJS_E_INVALIDPARAM`. The factory
/// discards the load's result, so a parse failure leaves an empty instance —
/// only storage/header failures raise.
fn make_payload(engine: *mut c_void, arguments: &[Variant]) -> Result<PsbFileInst, ObjectError> {
    let invalid =
        || engine_error("PSBFile: invalid parameters (expected PSBFile() or PSBFile(path))");
    let Some(first) = arguments.first() else {
        return Ok(PsbFileInst::default());
    };
    if arguments.len() != 1 {
        return Err(invalid());
    }
    let Variant::String(text) = first else {
        return Err(invalid());
    };
    let path = text.to_string();
    let ctx = bound(engine, "PSBFile")?.ctx();
    let mut payload = PsbFileInst::default();
    if let Err(error) = load_document(&ctx, &mut payload, &path) {
        return Err(engine_error(format!("PSBFile: {error}")));
    }
    Ok(payload)
}

/// `load(path)` — reference `load` (`psbfile/main.cpp:46-79`): exactly one
/// argument (`:51`), a string loads (`:54-68`), an octet returns `false`
/// (`:70-72`), any other type is `TJS_E_INVALIDPARAM` (`:74`).
fn load(
    engine: *mut c_void,
    payload: &mut PsbFileInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let ctx = bound(engine, "load")?.ctx();
    if arguments.len() != 1 {
        return Err(engine_error("PSBFile.load requires exactly 1 argument"));
    }
    match &arguments[0] {
        // `LOGGER->critical("PSBFile::load stream no implement!");
        //  loadSuccess = false;` — `main.cpp:70-72`.
        Variant::Octet(_) => Ok(Variant::Integer(0)),
        Variant::String(text) => {
            let path = text.to_string();
            match load_document(&ctx, payload, &path) {
                Ok(result) => Ok(Variant::Integer(i64::from(result))),
                Err(error) => Err(engine_error(format!("PSBFile.load: {error}"))),
            }
        }
        _ => Err(engine_error("PSBFile.load: invalid parameter type")),
    }
}

// ---------------------------------------------------------------------------
// Root accessor
// ---------------------------------------------------------------------------

/// `root` — reference `getRoot` (`psbfile/main.cpp:29-42`): a fresh
/// dictionary built from the container's root objects, or an empty
/// dictionary when nothing is loaded (the reference's null `getObjects()`
/// skips the loop but still returns the object, `:33` and `:42`).
fn root(engine: *mut c_void, payload: &PsbFileInst) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "root")?;
    let host = resolved.engine();
    let ctx = resolved.ctx();
    let services = bound_services(&ctx);
    let path = payload.path.as_deref().unwrap_or("<no container>");
    let started = Instant::now();
    let built = match payload.container.as_deref() {
        Some(container) => build_root(host, container),
        None => dictionary_new(host),
    };
    report_slow_root(services, path, started.elapsed());
    let object = built.map_err(|error| engine_error(format!("PSBFile.root: {error}")))?;
    object_variant(host, object)
}

// ---------------------------------------------------------------------------
// The class
// ---------------------------------------------------------------------------

/// The one member table the `PSBFile` class publishes.
fn psb_file_class(engine: *mut c_void) -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        (
            "PSBFile",
            native_seam::instance(move |payload: &mut PsbFileInst, arguments, _objthis| {
                *payload = make_payload(engine, arguments)?;
                Ok(Variant::Void)
            }),
        ),
        (
            "load",
            native_seam::instance(move |payload: &mut PsbFileInst, arguments, _objthis| {
                load(engine, payload, arguments)
            }),
        ),
        (
            "root",
            native_seam::property(
                move |payload: &PsbFileInst| root(engine, payload),
                Some(|_payload: &mut PsbFileInst, _value: &Variant| {
                    Err(engine_error("PSBFile.root: the member is read-only"))
                }),
                class_only,
            ),
        ),
        ("finalize", native_seam::finalizer()),
    ];
    let class = NativeClass::new(
        "PSBFile",
        Rc::new(()),
        table,
        Some(Rc::new(move |class, arguments| {
            let instance = NativeInstance::new(class, "PSBFile", make_payload(engine, arguments)?);
            let receiver: Rc<dyn Dispatch> = instance.clone();
            native_seam::class_named_constructor(class, &receiver, move |arguments| {
                make_payload(engine, arguments)
            })?;
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    );
    class.set_base_constructor(move |class, receiver| {
        let instance = NativeInstance::new(class, "PSBFile", PsbFileInst::default());
        let native: Rc<dyn NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        native_seam::class_named_constructor(class, receiver, move |arguments| {
            make_payload(engine, arguments)
        })?;
        Ok(Some(instance))
    });
    class
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

/// Register the `PSBFile` native class on the VM.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: the caller resolves `ctx` from the installed binding.
    let services = unsafe { ctx.services() };
    media::install_provider(services)?;
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let engine = unsafe { ctx.engine() }.raw() as *mut c_void;
    ctx.register_rust_class(psb_file_class(engine))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A step below the threshold is never reported, a step above it is
    /// reported once, and the next one is held back until the interval has
    /// passed: the report stays bounded.
    #[test]
    fn the_slow_step_report_is_bounded() {
        assert!(!is_slow(Duration::from_millis(10)), "a fast step");
        assert!(is_slow(Duration::from_millis(80)), "a slow step");

        let mut reporter = SlowReporter::default();
        assert!(reporter.is_due(), "the first slow step is reported");
        assert!(
            !reporter.is_due(),
            "a second slow step inside the interval is held back"
        );
    }
}
