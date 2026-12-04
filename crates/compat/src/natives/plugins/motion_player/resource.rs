//! `Motion.ResourceManager` — PSB module cache, layer-id allocator and the
//! shared snapshot store used by the players.
//!
//! Behavioural reference: `reference/cpp/plugins/motionplayer/ResourceManager.*`.
//! The reference keeps the cache in a `shared_ptr<State>`; this port keeps one
//! store per VM engine in the compat service state, so a `Player` and the
//! manager it was built from observe the same data without smuggling a
//! pointer through the constructor argument.
#![allow(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::c_void;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc;

use tjs::native_seam::{self, MemberFn, NativeClass};
use tjs::vm::runtime::object::ObjectError;
use tjs::vm::runtime::variant::Variant;
use tjs::{DetachedValue, TjsValue, Value};

use super::StoredValue;
use super::adaptors::{engine_error, instance_class, require, retained_argument};
use super::emote::ModuleSettings;
use super::helpers::{inst_mut, new_array, new_dictionary};
use super::model::MotionSnapshot;
use crate::engine_api::{JobOutcome, JobValue, JobWork, PendingStorage, StorageReadError};
use crate::native_util::{args, report_error, set_int, set_void, value_as_string};
use crate::natives::plugins::psb_file::container::{PsbDocument, PsbValue, parse_stream};
use crate::natives::plugins::psb_file::media::{
    PsbMedia, install_provider as install_psb_provider, media as psb_media,
};
use crate::natives::plugins::psb_file::normalize_psb_domain;
use crate::natives::storages::extract_storage_name;
use crate::natives::system::{resolve, value_as_i64};
use crate::storage::strip_file_media;
use crate::{CompatCtx, CompatError};

/// Per-engine snapshot store keyed by an opaque id.
#[derive(Default)]
pub(crate) struct MotionStore {
    next: u64,
    snapshots: BTreeMap<u64, Arc<MotionSnapshot>>,
    /// The TJS module object each registered snapshot was built from.
    modules: BTreeMap<u64, StoredValue>,
    /// The storage path each registered snapshot was loaded from.
    paths: BTreeMap<u64, String>,
    pub(crate) decrypt_seed: i64,
    decrypt_func: Option<DetachedValue>,
    rng: u64,
    /// The `D3DEmoteModule` settings; every one of them is a class-level
    /// static, so all instances share a single value.
    pub(crate) module: ModuleSettings,
    /// The seam classes this plugin publishes, by the name the script reads.
    classes: BTreeMap<String, std::rc::Weak<tjs::NativeClass>>,
}

impl MotionStore {
    /// Record a class so an object argument of its type resolves to the
    /// instance that class made.
    pub(crate) fn publish_class(&mut self, class: &Rc<tjs::NativeClass>) {
        self.classes
            .insert(class.name().to_string(), Rc::downgrade(class));
    }

    /// The class published under `name`, while it is alive.
    pub(crate) fn class(&self, name: &str) -> Option<Rc<tjs::NativeClass>> {
        self.classes.get(name)?.upgrade()
    }

    /// Insert a snapshot and return its id.
    pub(crate) fn insert(&mut self, snapshot: MotionSnapshot) -> u64 {
        self.next += 1;
        let id = self.next;
        self.snapshots.insert(id, Arc::new(snapshot));
        id
    }

    /// Look up a snapshot.
    pub(crate) fn get(&self, id: u64) -> Option<Arc<MotionSnapshot>> {
        self.snapshots.get(&id).cloned()
    }

    /// Attach the TJS module object and source path to a snapshot id.
    pub(crate) fn register_module(&mut self, id: u64, path: &str, module: StoredValue) {
        self.modules.insert(id, module);
        self.paths.insert(id, path.to_string());
    }

    /// The module object registered for a snapshot id.
    pub(crate) fn module(&self, id: u64) -> Option<&StoredValue> {
        self.modules.get(&id)
    }

    /// The source path registered for a snapshot id.
    pub(crate) fn path(&self, id: u64) -> Option<&str> {
        self.paths.get(&id).map(String::as_str)
    }

    /// Remove a snapshot by id (reference `detail::unregisterModuleSnapshot`,
    /// `RuntimeSupport.cpp:1575-1582`). A player that already loaded the
    /// snapshot keeps its own `Arc`, so an in-flight motion is unaffected.
    pub(crate) fn remove(&mut self, id: u64) {
        self.modules.remove(&id);
        self.paths.remove(&id);
        self.snapshots.remove(&id);
    }

    /// Drop every snapshot (reference `detail::clearModuleSnapshots`,
    /// `RuntimeSupport.cpp:1584-1587`).
    pub(crate) fn clear_snapshots(&mut self) {
        self.snapshots.clear();
        self.modules.clear();
        self.paths.clear();
    }

    /// The next pseudo-random value in `[0, 1)`.
    ///
    /// The reference `Player::random()` delegates to a
    /// `Math.RandomGenerator` instance owned by the player and converts its
    /// `random()` result to a double
    /// (`reference/cpp/plugins/motionplayer/PlayerCore.cpp:1318-1332`), so
    /// consecutive calls yield fresh reals in `[0, 1)`. This xorshift keeps
    /// the same observable contract with one advancing state per engine.
    pub(crate) fn next_random(&mut self) -> f64 {
        if self.rng == 0 {
            self.rng = 0x2545_F491_4F6C_DD1D;
        }
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        ((x >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
    }
}

/// Per-instance `ResourceManager` payload.
#[derive(Default)]
pub(crate) struct ResourceInst {
    /// Path key → the module object that `load` returned for it.
    loaded: BTreeMap<String, StoredValue>,
    last: Option<StoredValue>,
    layer_ids: BTreeMap<i64, String>,
    layer_names: BTreeMap<String, i64>,
    used: BTreeSet<i64>,
    next: i64,
}

impl ResourceInst {
    fn require_layer_id(&mut self) -> i64 {
        loop {
            self.next += 1;
            if self.used.insert(self.next) {
                return self.next;
            }
        }
    }

    fn find_key(&self, path: &str) -> Option<&StoredValue> {
        cache_keys(path).iter().find_map(|key| self.loaded.get(key))
    }

    /// The most recently loaded module object.
    pub(crate) fn last_module(&self) -> Option<&StoredValue> {
        self.last.as_ref()
    }

    /// Read, parse and cache the motion module at `path`.
    ///
    /// `Ok(None)` means nothing is mounted at `path`; a mounted file that
    /// cannot be read or parsed is an error.
    pub(crate) fn load_module(
        &mut self,
        ctx: &CompatCtx,
        path: &str,
    ) -> Result<Option<(u64, Arc<MotionSnapshot>)>, String> {
        let Some((id, snapshot, module)) = read_motion_module(ctx, path)? else {
            return Ok(None);
        };
        for key in cache_keys(path) {
            // SAFETY: `ctx` is only created for a bound, live engine, so its VM pointer is valid for `load_module`.
            let duplicate = unsafe { ctx.engine() }
                .duplicate_retained(module.raw_id())
                .map_err(|error| error.to_string())?;
            self.loaded.insert(key, StoredValue::Object(duplicate));
        }
        self.last = Some(StoredValue::Object(module));
        Ok(Some((id, snapshot)))
    }

    /// Drop every cached module, the layer-id allocator state and the engine
    /// snapshot registry.
    pub(crate) fn clear_cache(&mut self, ctx: &CompatCtx) {
        self.loaded.clear();
        self.last = None;
        self.layer_ids.clear();
        self.layer_names.clear();
        self.used.clear();
        self.next = 0;
        // SAFETY: a `CompatCtx` is only created for a bound, live engine.
        unsafe { ctx.services() }
            .state::<MotionStore>()
            .clear_snapshots();
    }
}

fn cache_keys(path: &str) -> Vec<String> {
    let mut keys = vec![path.to_string()];
    if let Some(stripped) = path.strip_prefix("./") {
        keys.push(stripped.to_string());
    }
    keys
}

/// The construction of a `ResourceManager`.
///
/// The class takes a KAG window and a cache-size hint and defines three
/// keybinder dictionaries on the window when they are absent, because an
/// encrypted `keybinder.tjs` dereferences them unconditionally.
fn resource_ctor(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    require(arguments, 2, "ResourceManager")?;
    if !matches!(arguments[0], Variant::Object(_)) {
        return Ok(Variant::Void);
    }
    let binding = resolve(engine).ok_or_else(|| engine_error(super::helpers::NO_BINDING))?;
    let ctx = binding.ctx();
    let host = binding.engine();
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    let window = retained_argument(host, services, &arguments[0], "ResourceManager")?;
    for name in [
        "ShortCutInitialPadKeyMap",
        "ShortCutInitialGamePadKeyMap",
        "_proceedingKeyList",
    ] {
        let defined = match host.member(window.raw_id(), name) {
            Ok(value) => !matches!(value, TjsValue::Void),
            Err(error) => {
                return Err(engine_error(format!("ResourceManager: {error}")));
            }
        };
        if defined {
            continue;
        }
        let dictionary = new_dictionary(&ctx).map_err(engine_error)?;
        let id = dictionary.raw_id().as_ptr() as usize as u64;
        host.set_member(window.raw_id(), name, &TjsValue::Retained(id))
            .map_err(|error| engine_error(format!("ResourceManager: {error}")))?;
        drop(dictionary);
    }
    Ok(Variant::Void)
}

fn register_motion_media(media: &PsbMedia, document: Rc<PsbDocument>, container: &str) {
    let alias = normalize_psb_domain(&extract_storage_name(container));
    media.register_whole_tree(container, Rc::clone(&document));
    if alias != container {
        media.register_whole_tree(&alias, document);
    }
}

/// The parsed container and the snapshot built from it: the pure-data part
/// of a module load.
struct ParsedModule {
    /// The parsed container.
    document: PsbDocument,
    /// The snapshot the module object is built from.
    snapshot: MotionSnapshot,
}

/// The container's bytes: the ones a scheduled read produces, or the ones an
/// extraction filter already transformed.
#[derive(Clone)]
enum ContainerBytes {
    /// The read is scheduled on the storage's read pool: the worker waits
    /// for the bytes.
    Scheduled(PendingStorage),
    /// The bytes are final: an extraction filter transformed them on the
    /// frame thread, because the filter is script code.
    Ready(Arc<[u8]>),
}

/// Parse the container's bytes and build the snapshot.
///
/// The parse and the snapshot build are pure data: they run on a worker when
/// the pool takes the job, and on the calling thread when it does not.
fn parse_module(
    source: &ContainerBytes,
    name: &str,
    seed: i64,
    container: &str,
) -> Result<ParsedModule, String> {
    let document = match source {
        ContainerBytes::Scheduled(pending) => {
            let bytes = pending
                .await_bytes(name)
                .map_err(|error| error.to_string())?;
            parse_stream(&bytes, seed).map_err(|error| error.to_string())?
        }
        ContainerBytes::Ready(bytes) => {
            parse_stream(bytes, seed).map_err(|error| error.to_string())?
        }
    };
    let snapshot = MotionSnapshot::from_psb(&document, container);
    Ok(ParsedModule { document, snapshot })
}

/// Parse the container's bytes into a module on the engine's job pool.
///
/// The parse and the snapshot build are pure data, so they run on a worker:
/// the frame thread's own work is the object tree the module object is built
/// from. The frame thread waits for the module, because the object the
/// native returns must carry the container's members.
fn load_parsed_module(
    ctx: &CompatCtx,
    source: ContainerBytes,
    name: &str,
    seed: i64,
    container: &str,
) -> Result<ParsedModule, String> {
    // SAFETY: the host keeps the attached pool alive for the binding.
    let pool = unsafe { ctx.services() }.decode_pool();
    // SAFETY: the host keeps the attached pool alive for the binding.
    let Some(pool) = pool.map(|pool| unsafe { &mut *pool }) else {
        // No pool is attached: the container is parsed on the calling thread.
        return parse_module(&source, name, seed, container);
    };
    // The bytes the job holds: the container's own size.
    let charge = match &source {
        ContainerBytes::Scheduled(pending) => pending.size().unwrap_or(0),
        ContainerBytes::Ready(bytes) => bytes.len() as u64,
    };
    // The parsed module travels to the frame thread through a channel: the
    // pool hands its own value out through a shared pointer, and the parsed
    // container must move to the frame thread.
    let (sender, receiver) = mpsc::channel::<Result<ParsedModule, String>>();
    let job_source = source.clone();
    let job_name = name.to_string();
    let job_container = container.to_string();
    let work: Arc<JobWork> = Arc::new(move || {
        let parsed = parse_module(&job_source, &job_name, seed, &job_container);
        if sender.send(parsed).is_err() {
            // The frame thread is gone: the module goes with it.
            log::warn!("compat.psb: the parsed module could not reach the frame thread");
        }
        Ok(JobValue::new(()))
    });
    match pool.submit_job(work, charge) {
        Ok((_id, job)) => {
            // The frame thread waits for this module, so a worker takes the
            // job before a prefetch job.
            job.demand();
            match receiver.recv() {
                Ok(parsed) => parsed,
                // The worker stopped before it published the module: the
                // pool's own outcome names the cause.
                Err(_) => match job.await_ready() {
                    JobOutcome::Failed(message) => Err(message),
                    JobOutcome::Cancelled => {
                        Err("motionplayer: the module load was cancelled".to_string())
                    }
                    JobOutcome::Ready(_) => {
                        Err("motionplayer: the module load published no module".to_string())
                    }
                },
            }
        }
        Err(error) => {
            // The pool refused the job: the container is parsed on the
            // calling thread, and the refusal is reported.
            log::warn!(
                "compat.psb: the job pool refused the module load ({error}); the container is parsed on the calling thread"
            );
            parse_module(&source, name, seed, container)
        }
    }
}

/// Read and parse the PSB at `path`, register the snapshot and its module
/// object in the engine store, and return both plus the module handle.
///
/// The container's bytes, its parse and the snapshot are pure data: the read
/// runs on the storage's read pool and the parse on the engine's job pool,
/// so the frame thread's own work is the object tree the module object is
/// built from.
///
/// `Ok(None)` means nothing is mounted at `path`; a mounted file that cannot
/// be read or parsed is an error.
pub(crate) fn read_motion_module(
    ctx: &CompatCtx,
    path: &str,
) -> Result<Option<(u64, Arc<MotionSnapshot>, DetachedValue)>, String> {
    // SAFETY: the caller resolved `ctx` from the installed binding.
    let services = unsafe { ctx.services() };
    let seed = services.state::<MotionStore>().decrypt_seed;
    let Some(storage) = services.storage() else {
        return Err("motionplayer: no storage is attached".into());
    };
    let name = strip_file_media(path);
    // SAFETY: the host keeps the attached storage alive for the binding.
    let storage = unsafe { &*storage };
    match storage.find(name) {
        Ok(Some(_)) => {}
        Ok(None) => return Ok(None),
        Err(error) => return Err(error.to_string()),
    }
    let container = normalize_psb_domain(path);
    // The container's bytes. The read is scheduled on the storage's read
    // pool, so the archive decode is not the frame thread's work. An
    // extraction filter transforms the decoded bytes with script code, and
    // script code runs on the frame thread: a filtered container is
    // therefore read here, and only its parse runs on the pool.
    let source = if storage.xp3_extraction_filter.is_some() {
        let bytes = storage.read(name).map_err(|error| error.to_string())?;
        ContainerBytes::Ready(Arc::from(bytes))
    } else {
        let Some(pending) = storage.lookup(name).map_err(|error| error.to_string())? else {
            return Err(StorageReadError::NotFound(name.to_string()).to_string());
        };
        ContainerBytes::Scheduled(pending)
    };
    let parsed = load_parsed_module(ctx, source, name, seed, &container)?;
    let document = Rc::new(parsed.document);
    register_motion_media(&psb_media(services), Rc::clone(&document), &container);
    // The player reads the container's pixel chunks through the `psb://`
    // media, so the media must be served: install its provider with the
    // storage the container was read from. The media is shared with the
    // `psbfile` plugin, and both install the provider that serves it.
    install_psb_provider(services).map_err(|error| error.to_string())?;
    let id = services.state::<MotionStore>().insert(parsed.snapshot);
    let registered = {
        let store = services.state::<MotionStore>();
        store.get(id)
    };
    let Some(snapshot) = registered else {
        services.state::<MotionStore>().remove(id);
        return Err("motionplayer: snapshot registration failed".into());
    };
    // SAFETY: `ctx` is only created for a bound, live engine, so its VM pointer is valid for `read_motion_module`.
    let module = match module_object(ctx, id, path, Some(snapshot.as_ref())) {
        Ok(module) => module,
        Err(error) => {
            services.state::<MotionStore>().remove(id);
            return Err(error);
        }
    };
    // SAFETY: `ctx` is only created for a bound, live engine, so its VM pointer is valid for `read_motion_module`.
    let registered = match unsafe { ctx.engine() }.duplicate_retained(module.raw_id()) {
        Ok(registered) => registered,
        Err(error) => {
            services.state::<MotionStore>().remove(id);
            return Err(error.to_string());
        }
    };
    services
        .state::<MotionStore>()
        .register_module(id, path, StoredValue::Object(registered));
    Ok(Some((id, snapshot, module)))
}

/// The engine-registered module object for `id`, rebuilt from a cached
/// snapshot when the registration was cleared.
pub(crate) fn module_for_snapshot(
    ctx: &CompatCtx,
    id: u64,
    path: &str,
    snapshot: &MotionSnapshot,
) -> Result<DetachedValue, String> {
    let module = module_object(ctx, id, path, Some(snapshot))?;
    // SAFETY: `ctx` is only created for a bound, live engine, so its VM pointer is valid for `module_for_snapshot`.
    let registered = unsafe { ctx.engine() }
        .duplicate_retained(module.raw_id())
        .map_err(|error| error.to_string())?;
    // SAFETY: the caller resolved `ctx` from the installed binding.
    unsafe { ctx.services() }
        .state::<MotionStore>()
        .register_module(id, path, StoredValue::Object(registered));
    Ok(module)
}

/// Build the TJS `%{path, metadata, object, __motionSnapshot}` module.
fn module_object(
    ctx: &CompatCtx,
    id: u64,
    path: &str,
    snapshot: Option<&MotionSnapshot>,
) -> Result<DetachedValue, String> {
    let object = new_dictionary(ctx)?;
    // SAFETY: `ctx` is only created for a bound, live engine, so its VM pointer is valid for `module_object`.
    let engine = unsafe { ctx.engine() };
    engine
        .set_member(object.raw_id(), "path", &TjsValue::String(path.to_string()))
        .map_err(|error| error.to_string())?;
    engine
        .set_member(
            object.raw_id(),
            "__motionSnapshot",
            &TjsValue::Integer(id as i64),
        )
        .map_err(|error| error.to_string())?;
    if let Some(snapshot) = snapshot {
        let metadata = build_psb(ctx, &snapshot.metadata)?;
        install(ctx, object.raw_id(), "metadata", metadata)?;
        let object_tree = build_psb(ctx, &snapshot.root)?;
        install(ctx, object.raw_id(), "object", object_tree)?;
        engine
            .set_member(object.raw_id(), "width", &TjsValue::Real(snapshot.width))
            .map_err(|error| error.to_string())?;
        engine
            .set_member(object.raw_id(), "height", &TjsValue::Real(snapshot.height))
            .map_err(|error| error.to_string())?;
    }
    Ok(object)
}

/// A value ready to install on a TJS object.
enum Built {
    Scalar(TjsValue),
    Object(DetachedValue),
}

fn install(
    ctx: &CompatCtx,
    parent: tjs::Tjs2ValueId,
    key: &str,
    built: Built,
) -> Result<(), String> {
    // SAFETY: `ctx` is only created for a bound, live engine, so its VM pointer is valid for `install`.
    let engine = unsafe { ctx.engine() };
    match built {
        Built::Scalar(value) => engine
            .set_member(parent, key, &value)
            .map_err(|error| error.to_string()),
        Built::Object(object) => {
            let id = object.raw_id().as_ptr() as usize as u64;
            engine
                .set_member(parent, key, &TjsValue::Retained(id))
                .map_err(|error| error.to_string())?;
            drop(object);
            Ok(())
        }
    }
}

fn build_psb(ctx: &CompatCtx, value: &PsbValue) -> Result<Built, String> {
    match value {
        PsbValue::Null => Ok(Built::Scalar(TjsValue::Void)),
        PsbValue::Bool(value) => Ok(Built::Scalar(TjsValue::Integer(i64::from(*value)))),
        PsbValue::Int(value) => Ok(Built::Scalar(TjsValue::Integer(*value))),
        PsbValue::Float(value) => Ok(Built::Scalar(TjsValue::Real(f64::from(*value)))),
        PsbValue::Double(value) => Ok(Built::Scalar(TjsValue::Real(*value))),
        PsbValue::String(value) => Ok(Built::Scalar(TjsValue::String(value.clone()))),
        PsbValue::Array(values) => {
            let array = new_array(ctx)?;
            // SAFETY: `ctx` is only created for a bound, live engine, so its VM pointer is valid for `build_psb`.
            let engine = unsafe { ctx.engine() };
            for value in values {
                engine
                    .array_add(array.raw_id(), &TjsValue::Integer(i64::from(*value)))
                    .map_err(|error| error.to_string())?;
            }
            Ok(Built::Object(array))
        }
        PsbValue::List(items) => {
            let array = new_array(ctx)?;
            for item in items {
                let built = build_psb(ctx, item)?;
                add_built(ctx, array.raw_id(), built)?;
            }
            Ok(Built::Object(array))
        }
        PsbValue::Dictionary(entries) => {
            let dictionary = new_dictionary(ctx)?;
            for (key, item) in entries {
                let built = build_psb(ctx, item)?;
                install(ctx, dictionary.raw_id(), key, built)?;
            }
            Ok(Built::Object(dictionary))
        }
        PsbValue::Resource(reference) => Ok(Built::Scalar(TjsValue::Integer(if reference.extra {
            i64::from(reference.index) | 0x4000_0000
        } else {
            i64::from(reference.index)
        }))),
    }
}

/// Append `built` to `array`: the VM's `add`, the method a script calls to
/// grow an array.
fn add_built(ctx: &CompatCtx, array: tjs::Tjs2ValueId, built: Built) -> Result<(), String> {
    // SAFETY: `ctx` is only created for a bound, live engine, so its VM pointer is valid for `add_built`.
    let engine = unsafe { ctx.engine() };
    match built {
        Built::Scalar(value) => engine.array_add(array, &value),
        Built::Object(object) => {
            let id = object.raw_id().as_ptr() as usize as u64;
            let result = engine.array_add(array, &TjsValue::Retained(id));
            drop(object);
            result
        }
    }
}

extern "C" fn resource_unload(
    engine: *mut std::ffi::c_void,
    instance: *mut std::ffi::c_void,
    argc: std::os::raw::c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut std::ffi::c_char,
    _objthis: *mut std::ffi::c_void,
) -> std::os::raw::c_int {
    let Some(res) = resolve(engine) else {
        return report_error(out_error, super::helpers::NO_BINDING);
    };
    // SAFETY: the VM guarantees the live payload.
    let Some(inst) = (unsafe { inst_mut::<ResourceInst>(instance) }) else {
        return report_error(out_error, "ResourceManager: null instance");
    };
    // SAFETY: the trampoline guarantees `argc` valid entries.
    let arguments = unsafe { args(argv, argc) };
    // `void unload(ttstr path)` — ncbind arity 1
    // (`reference/cpp/plugins/motionplayer/ResourceManager.h:21`).
    if arguments.is_empty() {
        return report_error(out_error, "ResourceManager.unload: bad parameter count");
    }
    let path = arguments.first().map(value_as_string).unwrap_or_default();
    // The reference drops every cache key that points at the same module
    // object, then falls back to erasing the path's own keys
    // (`reference/cpp/plugins/motionplayer/ResourceManager.cpp:172-205`).
    let victim = cache_keys(&path)
        .iter()
        .filter_map(|key| inst.loaded.get(key))
        .find_map(StoredValue::object_id);
    match victim {
        Some(id) => {
            unregister_snapshot(&res, id);
            inst.loaded
                .retain(|_, module| module.object_id() != Some(id));
        }
        None => {
            for key in cache_keys(&path) {
                inst.loaded.remove(&key);
            }
        }
    }
    set_void(out);
    0
}

/// Remove the snapshot a cached module registered (reference
/// `detail::unregisterModuleSnapshot`, called from `ResourceManager::unload`
/// at `ResourceManager.cpp:194`). The module carries its snapshot id in the
/// `__motionSnapshot` member (`module_object`).
fn unregister_snapshot(res: &crate::natives::system::EngineBinding, module_raw: usize) {
    let Ok(TjsValue::Integer(snapshot_id)) = res.engine().member(
        tjs::Tjs2ValueId::from_raw(module_raw as *mut std::ffi::c_void),
        "__motionSnapshot",
    ) else {
        return;
    };
    let ctx = res.ctx();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    unsafe { ctx.services() }
        .state::<MotionStore>()
        .remove(snapshot_id as u64);
}

extern "C" fn resource_clear_cache(
    engine: *mut std::ffi::c_void,
    instance: *mut std::ffi::c_void,
    _argc: std::os::raw::c_int,
    _argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut std::ffi::c_char,
    _objthis: *mut std::ffi::c_void,
) -> std::os::raw::c_int {
    let Some(res) = resolve(engine) else {
        return report_error(out_error, super::helpers::NO_BINDING);
    };
    // SAFETY: the VM guarantees the live payload.
    let Some(inst) = (unsafe { inst_mut::<ResourceInst>(instance) }) else {
        return report_error(out_error, "ResourceManager: null instance");
    };
    inst.clear_cache(&res.ctx());
    set_void(out);
    0
}

extern "C" fn resource_require_layer_id(
    engine: *mut std::ffi::c_void,
    instance: *mut std::ffi::c_void,
    _argc: std::os::raw::c_int,
    _argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut std::ffi::c_char,
    _objthis: *mut std::ffi::c_void,
) -> std::os::raw::c_int {
    let Some(_res) = resolve(engine) else {
        return report_error(out_error, super::helpers::NO_BINDING);
    };
    // SAFETY: the VM guarantees the live payload.
    let Some(inst) = (unsafe { inst_mut::<ResourceInst>(instance) }) else {
        return report_error(out_error, "ResourceManager: null instance");
    };
    let id = inst.require_layer_id();
    inst.layer_ids.insert(id, String::new());
    set_int(out, id);
    0
}

extern "C" fn resource_release_layer_id(
    engine: *mut std::ffi::c_void,
    instance: *mut std::ffi::c_void,
    argc: std::os::raw::c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut std::ffi::c_char,
    _objthis: *mut std::ffi::c_void,
) -> std::os::raw::c_int {
    let Some(_res) = resolve(engine) else {
        return report_error(out_error, super::helpers::NO_BINDING);
    };
    // SAFETY: the VM guarantees the live payload.
    let Some(inst) = (unsafe { inst_mut::<ResourceInst>(instance) }) else {
        return report_error(out_error, "ResourceManager: null instance");
    };
    // SAFETY: the trampoline guarantees `argc` valid entries.
    let arguments = unsafe { args(argv, argc) };
    // `void releaseLayerId(tjs_int id)` — ncbind arity 1
    // (`reference/cpp/plugins/motionplayer/ResourceManager.h:37`).
    if arguments.is_empty() {
        return report_error(
            out_error,
            "ResourceManager.releaseLayerId: bad parameter count",
        );
    }
    let id = arguments.first().map(value_as_i64).unwrap_or(0);
    inst.used.remove(&id);
    if let Some(name) = inst.layer_ids.remove(&id) {
        inst.layer_names.remove(&name);
    }
    set_void(out);
    0
}

/// The body of `load` and `loadSource`.
fn load_body(
    engine: *mut c_void,
    inst: &mut ResourceInst,
    arguments: &[Variant],
    what: &str,
) -> Result<Variant, ObjectError> {
    let Some(path) = arguments.first() else {
        return Err(engine_error(format!("{what}: bad parameter count")));
    };
    let path = text_argument(path);
    if path.is_empty() {
        return Ok(Variant::Void);
    }
    let binding = resolve(engine).ok_or_else(|| engine_error(super::helpers::NO_BINDING))?;
    let ctx = binding.ctx();
    let loaded = inst.load_module(&ctx, &path).map_err(engine_error)?;
    if loaded.is_none() {
        log::warn!("motion_player: no stored motion at {path:?}");
        return Ok(Variant::Void);
    }
    match inst.last_module() {
        Some(module) => module.to_variant(&ctx).map_err(engine_error),
        None => Ok(Variant::Void),
    }
}

/// One script value as a text, with the language's conversion rules.
fn text_argument(value: &Variant) -> String {
    match value {
        Variant::String(text) => String::from_utf16_lossy(text.as_utf16()),
        Variant::Integer(number) => number.to_string(),
        Variant::Real(number) => number.to_string(),
        Variant::Void | Variant::Octet(_) | Variant::Object(_) => String::new(),
    }
}

/// The carrier for a method body written against the callback ABI.
fn refused_method(engine: *mut c_void, body: tjs::NativeInstanceMethodFn) -> MemberFn {
    match crate::native_util::method::<ResourceInst>(engine, body) {
        MemberFn::Instance(call) => MemberFn::Refused(call),
        other => other,
    }
}

/// The `ResourceManager` class.
fn resource_class(engine: *mut c_void) -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        (
            "ResourceManager",
            native_seam::instance::<ResourceInst>(move |_payload, arguments, _objthis| {
                resource_ctor(engine, arguments)
            }),
        ),
        (
            "load",
            native_seam::refused_instance::<ResourceInst>(move |inst, arguments, _objthis| {
                load_body(engine, inst, arguments, "ResourceManager.load")
            }),
        ),
        (
            "loadSource",
            native_seam::refused_instance::<ResourceInst>(move |inst, arguments, _objthis| {
                load_body(engine, inst, arguments, "ResourceManager.loadSource")
            }),
        ),
        ("unload", refused_method(engine, resource_unload)),
        ("clearCache", refused_method(engine, resource_clear_cache)),
        (
            "findSource",
            native_seam::refused_instance::<ResourceInst>(move |inst, arguments, _objthis| {
                let Some(path) = arguments.first() else {
                    return Err(engine_error(
                        "ResourceManager.findSource: bad parameter count",
                    ));
                };
                let path = text_argument(path);
                let binding =
                    resolve(engine).ok_or_else(|| engine_error(super::helpers::NO_BINDING))?;
                let ctx = binding.ctx();
                match inst.find_key(&path) {
                    Some(module) => module.to_variant(&ctx).map_err(engine_error),
                    None => Ok(Variant::Void),
                }
            }),
        ),
        (
            "requireLayerId",
            refused_method(engine, resource_require_layer_id),
        ),
        (
            "releaseLayerId",
            refused_method(engine, resource_release_layer_id),
        ),
        (
            "setEmotePSBDecryptSeed",
            native_seam::static_member(move |_class, arguments, _objthis| {
                if arguments.len() != 1 {
                    return Err(engine_error("setEmotePSBDecryptSeed: bad parameter count"));
                }
                let seed = match &arguments[0] {
                    Variant::Integer(seed) => *seed,
                    _ => return Err(engine_error("setEmotePSBDecryptSeed: invalid parameter")),
                };
                let binding =
                    resolve(engine).ok_or_else(|| engine_error(super::helpers::NO_BINDING))?;
                let ctx = binding.ctx();
                // SAFETY: the caller resolved the context from the installed binding.
                let services = unsafe { ctx.services() };
                services.state::<MotionStore>().decrypt_seed = seed;
                Ok(Variant::Void)
            }),
        ),
        (
            "setEmotePSBDecryptFunc",
            native_seam::static_member(move |_class, arguments, _objthis| {
                if arguments.len() != 1 {
                    return Err(engine_error("setEmotePSBDecryptFunc: bad parameter count"));
                }
                let binding =
                    resolve(engine).ok_or_else(|| engine_error(super::helpers::NO_BINDING))?;
                let ctx = binding.ctx();
                let host = binding.engine();
                // SAFETY: the caller resolved the context from the installed binding.
                let services = unsafe { ctx.services() };
                // An object value stores the closure; anything else clears it.
                let retained = match &arguments[0] {
                    Variant::Object(_) => Some(retained_argument(
                        host,
                        services,
                        &arguments[0],
                        "setEmotePSBDecryptFunc",
                    )?),
                    _ => None,
                };
                services.state::<MotionStore>().decrypt_func = retained;
                Ok(Variant::Void)
            }),
        ),
        ("finalize", native_seam::finalizer()),
    ];
    instance_class(
        "ResourceManager",
        table,
        ResourceInst::default,
        move |_payload: &mut ResourceInst, arguments| resource_ctor(engine, arguments),
        None,
    )
}

/// Register `Motion.ResourceManager` and its static decrypt hooks.
pub(crate) fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let engine = unsafe { ctx.engine() }.raw() as *mut c_void;
    let class = resource_class(engine);
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    unsafe { ctx.services() }
        .state::<MotionStore>()
        .publish_class(&class);
    ctx.register_rust_class(class)
}
