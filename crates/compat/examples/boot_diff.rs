//! The boot chain through both executors, script by script.
//!
//! `startup.tjs` runs on each executor, each on a fresh engine with the same
//! mount and the same compatibility services: the Rust production path and the
//! engine's own `exec_script_cpp` entry. A wrapper around
//! `Scripts.execStorage` records every script the boot loads, in load order,
//! with that script's outcome and its own wall time; the wrapper rethrows a
//! failure so the startup keeps its own control flow. The two records are then
//! compared, and the first script whose outcome differs is the first
//! divergence. Every later record is printed too, because the record is the
//! truth and not a filtered report.
//!
//! The engine side drives `startup.tjs` and the recorder through the compiled
//! VM. The scripts `startup.tjs` loads through `Scripts.execStorage` run the
//! production Rust path on both sides, so their rows compare that path to
//! itself, not one executor to the other; only `startup.tjs`'s own time is a
//! compiled-VM comparison.
//!
//! The chain is repeated (five times by default), alternating the order of the
//! two sides, and the minimum total per side is reported. A script whose
//! outcome differs is excluded from both totals, so a failed run never hides
//! in a ratio.
//!
//! ```sh
//! cargo run -p compat --example boot_diff -- --base-dir /path/to/game
//! ```

use std::collections::BTreeSet;
use std::ffi::c_void;
use std::os::raw::{c_char, c_int};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use api::media::{DecodedImage, ImageInfo};
use compat::CompatHost;
use compat::decode_storage_text;
use engine::imagedecode::{DecodePool, ImageDecodeError, ImageDecoder};
use engine::input::InputState;
use engine::jobpool::JobPoolConfig;
use engine::storage::{self, MountOptions};
use engine::timer::TimerState;
use engine::{FrameClock, Scene, Storage};
use fs::FileSystem;
use media::{Media, check_encode_hint, decode_image, decode_index_plane, probe_image};
use tjs::{NativeClassBuilder, NativeMethodDef, Tjs2Engine, TjsValue, VAL_INTEGER, Value};

/// The wrapper that records every script the boot loads, what it answered and
/// how long its own body took. Nested `execStorage` time is subtracted from the
/// caller's time, so the records add up to the startup instead of counting a
/// child twice.
const RECORDER: &str = r#"
global.__boot_records = [];
global.__boot_stack = [];
var __boot_original = Scripts.execStorage;
function __boot_finish(name, outcome) {
    var end = BootDiffClock.now();
    var frame = global.__boot_stack.pop();
    var inclusive = end - frame.start;
    var self = inclusive - frame.child;
    if (global.__boot_stack.count > 0) {
        global.__boot_stack[global.__boot_stack.count - 1].child += inclusive;
    }
    global.__boot_records.push(
        name + "\t" + outcome + "\t" + frame.depth + "\t" + inclusive + "\t" + self
    );
}
Scripts.execStorage = function (name, *) {
    var frame = %[start: BootDiffClock.now(), child: 0, depth: global.__boot_stack.count];
    global.__boot_stack.push(frame);
    try {
        var answer = __boot_original(name, *);
        __boot_finish(name, "ok");
        return answer;
    } catch (e) {
        var message = (typeof (e) == "String") ? ("" + e) : ("" + e.message);
        __boot_finish(name, "raise:" + message);
        throw e;
    }
} incontextof Scripts;
"#;

/// The executor each chain runs on, named on every record line.
const RUST_SIDE: &str = "rust=rust";

/// The vendored compiled VM, named on every record line.
const ENGINE_SIDE: &str = "engine=cpp";

fn main() {
    let options = match Options::parse() {
        Ok(options) => options,
        Err(message) => fail(format_args!("{message}")),
    };
    let mut storage = match mount(&options) {
        Ok(storage) => storage,
        Err(message) => fail(format_args!("{message}")),
    };

    println!(
        "# protocol: {} repetition(s), the side order alternates, per-script own wall time, minimum total per side",
        options.repeat
    );
    println!(
        "# note: nested Scripts.execStorage scripts run the Rust production path on both sides; only startup.tjs's own time is a compiled-VM comparison"
    );
    report_load("before the run");

    let mut runs = Vec::with_capacity(options.repeat);
    for repetition in 0..options.repeat {
        let (rust, engine) = if repetition.is_multiple_of(2) {
            let rust = match run_rust_chain(&mut storage) {
                Ok(chain) => chain,
                Err(message) => fail(format_args!(
                    "the Rust chain did not run on repetition {repetition}: {message}"
                )),
            };
            let engine = match run_engine_chain(&mut storage) {
                Ok(chain) => chain,
                Err(message) => fail(format_args!(
                    "the C++ chain did not run on repetition {repetition}: {message}"
                )),
            };
            (rust, engine)
        } else {
            let engine = match run_engine_chain(&mut storage) {
                Ok(chain) => chain,
                Err(message) => fail(format_args!(
                    "the C++ chain did not run on repetition {repetition}: {message}"
                )),
            };
            let rust = match run_rust_chain(&mut storage) {
                Ok(chain) => chain,
                Err(message) => fail(format_args!(
                    "the Rust chain did not run on repetition {repetition}: {message}"
                )),
            };
            (rust, engine)
        };
        let comparison = compare(&rust, &engine);
        runs.push(Run {
            rust,
            engine,
            comparison,
        });
    }

    let mut excluded = BTreeSet::new();
    let mut startup_excluded = false;
    for run in &runs {
        excluded.extend(run.comparison.divergent.iter().copied());
        startup_excluded |= run.comparison.startup_diverged;
    }
    let report = runs
        .iter()
        .position(|run| run.comparison.any())
        .unwrap_or(0);

    let first = &runs[0];
    println!(
        "# boot chain: {RUST_SIDE} {} script(s), {ENGINE_SIDE} {} script(s)",
        first.rust.records.len(),
        first.engine.records.len()
    );

    let mut totals = Vec::with_capacity(runs.len());
    for (repetition, run) in runs.iter().enumerate() {
        let rust_total = run.rust.total_ns(&excluded, startup_excluded);
        let engine_total = run.engine.total_ns(&excluded, startup_excluded);
        totals.push((rust_total, engine_total));
        println!(
            "# repetition {repetition}: {RUST_SIDE} {:.3} ms, {ENGINE_SIDE} {:.3} ms, ratio {}",
            millis(rust_total),
            millis(engine_total),
            ratio_text(millis(engine_total), millis(rust_total)),
        );
        if run.comparison.any() {
            println!(
                "# repetition {repetition}: {} divergent script(s){}",
                run.comparison.divergent.len(),
                if run.comparison.startup_diverged {
                    ", startup"
                } else {
                    ""
                }
            );
        }
    }

    let rust_best = totals
        .iter()
        .enumerate()
        .min_by_key(|(_, (rust, _))| *rust)
        .map(|(index, _)| index)
        .unwrap_or(0);
    let engine_best = totals
        .iter()
        .enumerate()
        .min_by_key(|(_, (_, engine))| *engine)
        .map(|(index, _)| index)
        .unwrap_or(0);
    let rust_min = totals[rust_best].0;
    let engine_min = totals[engine_best].1;
    println!(
        "# minimum total: {RUST_SIDE} {:.3} ms (repetition {rust_best}), {ENGINE_SIDE} {:.3} ms (repetition {engine_best}), ratio {}",
        millis(rust_min),
        millis(engine_min),
        ratio_text(millis(engine_min), millis(rust_min)),
    );

    if excluded.is_empty() && !startup_excluded {
        println!("# exclusions: none");
    } else {
        println!("# exclusions (a divergent script is removed from both totals):");
        if startup_excluded {
            println!("#   startup.tjs");
        }
        for index in &excluded {
            println!(
                "#   {index}\t{}",
                script_name(&runs[report].rust, &runs[report].engine, *index)
            );
        }
    }

    print_comparison(
        &runs[report].rust,
        &runs[report].engine,
        &runs[report].comparison,
        report,
    );
    print_timing_table(
        &runs,
        rust_best,
        engine_best,
        report,
        &excluded,
        startup_excluded,
    );
    print_slowest(
        &runs[rust_best].rust,
        RUST_SIDE,
        &excluded,
        startup_excluded,
    );
    print_slowest(
        &runs[engine_best].engine,
        ENGINE_SIDE,
        &excluded,
        startup_excluded,
    );
    report_load("after the run");
}

/// The command line.
struct Options {
    /// The game directory.
    base_dir: PathBuf,
    /// The archives to mount; empty means every `*.xp3` under the directory.
    archives: Vec<PathBuf>,
    /// How many times the whole chain runs on each side.
    repeat: usize,
}

impl Options {
    fn parse() -> Result<Self, String> {
        let mut arguments = std::env::args().skip(1);
        let mut base_dir = None;
        let mut archives = Vec::new();
        let mut repeat = 5;
        while let Some(argument) = arguments.next() {
            match argument.as_str() {
                "--base-dir" => match arguments.next() {
                    Some(value) => base_dir = Some(PathBuf::from(value)),
                    None => return Err(String::from("--base-dir needs a path")),
                },
                "--archive" => match arguments.next() {
                    Some(value) => archives.push(PathBuf::from(value)),
                    None => return Err(String::from("--archive needs a path")),
                },
                "--repeat" => match arguments.next() {
                    Some(value) => {
                        repeat = value
                            .parse()
                            .map_err(|_| format!("--repeat needs a count: {value}"))?;
                        if repeat == 0 {
                            return Err(String::from("--repeat needs at least one repetition"));
                        }
                    }
                    None => return Err(String::from("--repeat needs a count")),
                },
                "--help" | "-h" => {
                    println!("boot_diff --base-dir <dir> [--archive <path>]... [--repeat <n>]");
                    std::process::exit(0);
                }
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        let base_dir = match base_dir {
            Some(base_dir) => base_dir,
            None => return Err(String::from("--base-dir is required")),
        };
        Ok(Self {
            base_dir,
            archives,
            repeat,
        })
    }
}

/// Mounts the game the way the app does: an explicit archive list, or every
/// `*.xp3` under the directory.
fn mount(options: &Options) -> Result<Box<Storage>, String> {
    if !options.base_dir.is_dir() {
        return Err(format!(
            "the game directory {} is not a directory",
            options.base_dir.display()
        ));
    }
    let fs = FileSystem::host(options.base_dir.clone());
    let storage = if options.archives.is_empty() {
        let discovered = storage::discover_archives(&fs, &options.base_dir)
            .map_err(|error| format!("the archive scan failed: {error}"))?;
        Storage::mount_discovered_archives_with(
            fs,
            &options.base_dir,
            &discovered,
            MountOptions::default(),
        )
    } else {
        Storage::mount_archives_with(
            fs,
            &options.base_dir,
            &options.archives,
            MountOptions::default(),
        )
    };
    let mut storage = storage.map_err(|error| format!("the mount failed: {error}"))?;
    storage.set_project(project(&storage, &options.base_dir));
    storage.set_app_dir(&options.base_dir);
    Ok(Box::new(storage))
}

/// The archive that holds scripts, or the first mounted archive.
fn project(storage: &Storage, base_dir: &Path) -> PathBuf {
    let mut chosen = None;
    storage.for_each_archive(|path, archive| {
        if chosen.is_none() && archive.entries().any(|entry| is_script(&entry.name)) {
            chosen = Some(path.to_path_buf());
        }
    });
    match chosen {
        Some(chosen) => chosen,
        None => {
            let mut first = base_dir.to_path_buf();
            storage.for_each_archive(|path, _| {
                if first == base_dir {
                    first = path.to_path_buf();
                }
            });
            first
        }
    }
}

/// The script records one executor's boot produced.
struct Chain {
    /// Every loaded script, in load order, with its outcome and its own time.
    records: Vec<Record>,
    /// The startup's own outcome, after its last nested script.
    startup: String,
    /// The startup's own time, excluding its directly loaded scripts.
    startup_self_ns: u64,
}

impl Chain {
    /// The chain's total after removing the excluded script positions: the
    /// sum of the startup's own time and every included script's own time.
    fn total_ns(&self, excluded: &BTreeSet<usize>, startup_excluded: bool) -> u128 {
        let mut total = if startup_excluded {
            0
        } else {
            u128::from(self.startup_self_ns)
        };
        for (index, record) in self.records.iter().enumerate() {
            if !excluded.contains(&index) {
                total += u128::from(record.self_ns);
            }
        }
        total
    }
}

/// One script the boot loaded.
struct Record {
    /// The storage name the boot called.
    name: String,
    /// `ok` or `raise:<message>`.
    outcome: String,
    /// How many `execStorage` calls were already running around this one.
    depth: usize,
    /// The whole call, nested scripts included.
    inclusive_ns: u64,
    /// The call without its nested scripts.
    self_ns: u64,
}

/// One repetition's two chains and the comparison of their records.
struct Run {
    /// The Rust executor's chain.
    rust: Chain,
    /// The vendored executor's chain.
    engine: Chain,
    /// The divergent records and the first one, if any.
    comparison: Comparison,
}

/// The outcome of comparing one pair of chains.
#[derive(Default)]
struct Comparison {
    /// Record positions that differ between the two sides.
    divergent: BTreeSet<usize>,
    /// Whether the startup's own outcome differs.
    startup_diverged: bool,
    /// The first divergence, as the record position and its name.
    first: Option<(usize, String)>,
}

impl Comparison {
    /// Whether the two sides diverged anywhere.
    fn any(&self) -> bool {
        !self.divergent.is_empty() || self.startup_diverged
    }
}

/// The wall-clock origin of the recorder's timestamps.
fn clock_start() -> &'static Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now)
}

/// Nanoseconds since the harness started.
fn now_ns() -> u64 {
    // Nanoseconds past `u64::MAX` (584 years) saturate rather than wrapping.
    let ns = clock_start().elapsed().as_nanos().min(u128::from(u64::MAX));
    ns as u64
}

/// `BootDiffClock.now()` — nanoseconds since the harness started.
extern "C" fn clock_now(
    _engine: *mut c_void,
    _argc: c_int,
    _argv: *const Value,
    out: *mut Value,
    _out_error: *mut *mut c_char,
) -> c_int {
    // A millisecond clock past `i64::MAX` saturates rather than wrapping; the
    // comparison bounds the value, so the cast below cannot truncate.
    let elapsed_ms = now_ns();
    let now = if elapsed_ms > i64::MAX as u64 {
        i64::MAX
    } else {
        elapsed_ms as i64
    };
    // SAFETY: the VM hands `out` as a valid result slot for this callback.
    unsafe {
        (*out).ty = VAL_INTEGER;
        (*out).integer = now;
        (*out).real = 0.0;
        (*out).string = std::ptr::null();
        (*out).array = std::ptr::null();
        (*out).array_count = 0;
        (*out).retained = 0;
    }
    0
}

/// Installs the recorder's clock on `engine`.
fn install_clock(engine: &Tjs2Engine) -> Result<(), String> {
    engine
        .register_native_class(&NativeClassBuilder {
            name: "BootDiffClock",
            methods: vec![NativeMethodDef {
                name: "now",
                f: clock_now,
            }],
            properties: vec![],
        })
        .map_err(|error| format!("the clock did not install: {error}"))
}

/// Runs the boot through the Rust production path.
fn run_rust_chain(storage: &mut Storage) -> Result<Chain, String> {
    let engine = Tjs2Engine::new().map_err(|error| format!("the engine did not start: {error}"))?;
    let mut services = HarnessServices::new()?;
    let host = host_for(&engine, storage, &mut services)?;
    install_clock(&engine)?;
    engine
        .exec_script_discard(RECORDER, "boot_diff_recorder")
        .map_err(|error| format!("the recorder did not install: {error}"))?;
    let started = now_ns();
    let startup = match compat::exec_storage(&engine, storage, "startup.tjs") {
        Ok(()) => String::from("ok"),
        Err(error) => format!("raise:{error}"),
    };
    let boot_ns = now_ns()
        .checked_sub(started)
        .ok_or_else(|| String::from("the clock went backwards"))?;
    let records = read_records(&engine)?;
    drop(host);
    storage.xp3_extraction_filter = None;
    drop(engine);
    chain_from(records, startup, boot_ns)
}

/// Runs the boot through the engine's own entry on the same text.
fn run_engine_chain(storage: &mut Storage) -> Result<Chain, String> {
    let engine = Tjs2Engine::new().map_err(|error| format!("the engine did not start: {error}"))?;
    let mut services = HarnessServices::new()?;
    let host = host_for(&engine, storage, &mut services)?;
    install_clock(&engine)?;
    engine
        .exec_script_discard_cpp(RECORDER, "boot_diff_recorder")
        .map_err(|error| format!("the recorder did not install: {error}"))?;
    let started = now_ns();
    let startup_text = read_script(storage, "startup.tjs")?;
    let startup = match engine.exec_script_cpp(&startup_text, "startup.tjs") {
        Ok(_) => String::from("ok"),
        Err(error) => format!("raise:{}", error_text(&error)),
    };
    let boot_ns = now_ns()
        .checked_sub(started)
        .ok_or_else(|| String::from("the clock went backwards"))?;
    let records = read_records(&engine)?;
    drop(host);
    storage.xp3_extraction_filter = None;
    drop(engine);
    chain_from(records, startup, boot_ns)
}

/// Builds a chain and derives the startup's own time from the records.
fn chain_from(records: Vec<Record>, startup: String, boot_ns: u64) -> Result<Chain, String> {
    let mut child_ns: u128 = 0;
    for record in records.iter().filter(|record| record.depth == 0) {
        child_ns = child_ns
            .checked_add(u128::from(record.inclusive_ns))
            .ok_or_else(|| String::from("the direct scripts' time overflowed"))?;
    }
    let startup_self_ns = u128::from(boot_ns).checked_sub(child_ns).ok_or_else(|| {
        format!("the startup took {boot_ns} ns but its direct scripts took {child_ns} ns")
    })?;
    let startup_self_ns = u64::try_from(startup_self_ns)
        .map_err(|_| String::from("the startup's own time does not fit in 64 bits"))?;
    Ok(Chain {
        records,
        startup,
        startup_self_ns,
    })
}

/// Reads the recorder's records from the engine's global object.
fn read_records(engine: &Tjs2Engine) -> Result<Vec<Record>, String> {
    let text = match engine.eval("__boot_records.join(\"\\n\")", "boot_diff_records") {
        Ok(TjsValue::String(text)) => text,
        Ok(other) => return Err(format!("the records answered {other:?}")),
        Err(error) => {
            return Err(format!(
                "the records were not readable: {}",
                error_text(&error)
            ));
        }
    };
    let mut records = Vec::new();
    for line in text.lines() {
        let Some((name, rest)) = line.split_once('\t') else {
            return Err(format!("a record is not `name<TAB>outcome`: {line:?}"));
        };
        let mut fields = rest.rsplitn(4, '\t');
        let self_ns = fields
            .next()
            .ok_or_else(|| format!("a record has no self time: {line:?}"))?;
        let inclusive_ns = fields
            .next()
            .ok_or_else(|| format!("a record has no inclusive time: {line:?}"))?;
        let depth = fields
            .next()
            .ok_or_else(|| format!("a record has no depth: {line:?}"))?;
        let outcome = fields
            .next()
            .ok_or_else(|| format!("a record has no outcome: {line:?}"))?;
        records.push(Record {
            name: name.to_owned(),
            outcome: outcome.to_owned(),
            depth: depth
                .parse()
                .map_err(|_| format!("a record's depth is not a number: {line:?}"))?,
            inclusive_ns: inclusive_ns
                .parse()
                .map_err(|_| format!("a record's inclusive time is not a number: {line:?}"))?,
            self_ns: self_ns
                .parse()
                .map_err(|_| format!("a record's self time is not a number: {line:?}"))?,
        });
    }
    Ok(records)
}

/// Compares the two records and remembers every divergence.
fn compare(rust: &Chain, engine: &Chain) -> Comparison {
    let mut comparison = Comparison::default();
    let count = rust.records.len().max(engine.records.len());
    for index in 0..count {
        let rust_record = rust.records.get(index);
        let engine_record = engine.records.get(index);
        let (name, rust_outcome) = match rust_record {
            Some(record) => (record.name.as_str(), record.outcome.as_str()),
            None => match engine_record {
                Some(record) => (record.name.as_str(), "!missing"),
                None => ("!missing", "!missing"),
            },
        };
        let engine_outcome = engine_record
            .map(|record| record.outcome.as_str())
            .unwrap_or("!missing");
        if engine_record.is_some() && comparable(rust_outcome) == comparable(engine_outcome) {
            continue;
        }
        comparison.divergent.insert(index);
        if comparison.first.is_none() {
            comparison.first = Some((index, name.to_owned()));
        }
    }
    if comparable(&rust.startup) != comparable(&engine.startup) {
        comparison.startup_diverged = true;
        if comparison.first.is_none() {
            comparison.first = Some((count, String::from("startup.tjs")));
        }
    }
    comparison
}

/// A record's name, showing both when the two sides disagree on it.
fn script_name(rust: &Chain, engine: &Chain, index: usize) -> String {
    match (rust.records.get(index), engine.records.get(index)) {
        (Some(rust), Some(engine)) if rust.name != engine.name => {
            format!("{} | {}", rust.name, engine.name)
        }
        (Some(rust), _) => rust.name.clone(),
        (None, Some(engine)) => engine.name.clone(),
        (None, None) => String::from("!missing"),
    }
}

/// Reads and decodes one script storage.
fn read_script(storage: &mut Storage, name: &str) -> Result<String, String> {
    let bytes = storage
        .read(name)
        .map_err(|error| format!("the storage read failed: {error}"))?;
    decode_storage_text(name, &bytes, None)
        .map_err(|error| format!("the text decode failed: {error}"))
}

/// Installs the compatibility surface on `engine` with the app's services
/// attached.
fn host_for(
    engine: &Tjs2Engine,
    storage: &Storage,
    services: &mut HarnessServices,
) -> Result<BoundHost, String> {
    let mut host = CompatHost::new();
    let storage_pointer = std::ptr::from_ref(storage).cast_mut();
    let clock_pointer = std::ptr::from_mut(&mut services.clock);
    let scene_pointer = std::ptr::from_mut(&mut services.scene);
    let timer_pointer = std::ptr::from_mut(&mut services.timer);
    let input_pointer = std::ptr::from_mut(&mut services.input);
    let text_pointer = std::ptr::from_mut(&mut services.text);
    let pool_pointer = std::ptr::from_mut(&mut services.pool);
    // SAFETY: the mount and the scene services outlive every host made here —
    // all are made in the run function and dropped after the host — and no
    // host mutates the mount.
    unsafe {
        host.services_mut().attach_storage(storage_pointer);
        host.services_mut().attach_clock(clock_pointer);
        host.services_mut().attach_scene(scene_pointer);
        host.services_mut().attach_timer(timer_pointer);
        host.services_mut().attach_input(input_pointer);
        host.services_mut().attach_text(text_pointer);
        host.services_mut().attach_decode_pool(pool_pointer);
    }
    let media = Media::new();
    let decode_media = media;
    let probe_media = media;
    let plane_media = media;
    host.set_image_codec(
        move |bytes, hint| {
            decode_image(&decode_media, bytes, hint).map_err(|error| error.to_string())
        },
        move |bytes, hint| {
            probe_image(&probe_media, bytes, hint).map_err(|error| error.to_string())
        },
        |_name, _type_name, _width, _height, _rgba| {
            Err("boot_diff does not write images".to_string())
        },
    );
    host.set_image_save_type_check(|type_name| {
        check_encode_hint(type_name).map_err(|error| error.to_string())
    });
    host.set_index_plane_decoder(move |bytes, hint| {
        decode_index_plane(&plane_media, bytes, hint).map_err(|error| error.to_string())
    });
    host.install(engine).map_err(|error| error.to_string())?;
    Ok(BoundHost { host })
}

/// The engine services the boot's scripts read.
struct HarnessServices {
    /// The frame clock.
    clock: FrameClock,
    /// The scene.
    scene: Scene,
    /// The timer registry.
    timer: TimerState,
    /// The input state.
    input: InputState,
    /// The text engine.
    text: engine::text::TextEngine,
    /// The image decode pool.
    pool: DecodePool,
}

impl HarnessServices {
    /// The services an app boot starts with.
    fn new() -> Result<Self, String> {
        Ok(Self {
            clock: FrameClock::new(),
            scene: Scene::default(),
            timer: TimerState::new(),
            input: InputState::new(),
            text: engine::text::TextEngine::new(),
            pool: decode_pool()?,
        })
    }
}

/// A compatibility host bound to the engine, with the game's storage attached.
struct BoundHost {
    host: CompatHost,
}

impl Drop for BoundHost {
    fn drop(&mut self) {
        self.host.shutdown();
    }
}

/// Whether a storage name is a script.
fn is_script(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".tjs")
}

/// The image decoder the compatibility layer drives during the boot chain.
struct HarnessImageDecoder {
    /// The stateless bottom media backend.
    media: Media,
}

impl ImageDecoder for HarnessImageDecoder {
    fn probe(&self, bytes: &[u8], hint: Option<&str>) -> Result<ImageInfo, ImageDecodeError> {
        probe_image(&self.media, bytes, hint).map_err(|error| ImageDecodeError::Failed {
            message: error.to_string(),
        })
    }

    fn decode(&self, bytes: &[u8], hint: Option<&str>) -> Result<DecodedImage, ImageDecodeError> {
        decode_image(&self.media, bytes, hint).map_err(|error| ImageDecodeError::Failed {
            message: error.to_string(),
        })
    }
}

/// A decode pool over the media backend, so an image load during the chain is
/// the load the app runs.
fn decode_pool() -> Result<DecodePool, String> {
    let decoder: Arc<dyn ImageDecoder> = Arc::new(HarnessImageDecoder {
        media: Media::new(),
    });
    DecodePool::new(decoder, JobPoolConfig::default())
        .map_err(|error| format!("the decode pool did not start: {error}"))
}

/// Prints the original outcome report: every script's `ok`, `both-raise` or
/// `DIVERGE` line, then the startup and the first divergence.
fn print_comparison(rust: &Chain, engine: &Chain, comparison: &Comparison, repetition: usize) {
    println!();
    println!("# outcomes, repetition {repetition}");
    let count = rust.records.len().max(engine.records.len());
    for index in 0..count {
        let rust_record = rust.records.get(index);
        let engine_record = engine.records.get(index);
        let (name, rust_outcome) = match rust_record {
            Some(record) => (record.name.as_str(), record.outcome.as_str()),
            None => match engine_record {
                Some(record) => (record.name.as_str(), "!missing"),
                None => ("!missing", "!missing"),
            },
        };
        let engine_outcome = engine_record
            .map(|record| record.outcome.as_str())
            .unwrap_or("!missing");
        if engine_record.is_some() && comparable(rust_outcome) == comparable(engine_outcome) {
            if rust_outcome.starts_with("raise:") {
                println!(
                    "both-raise\t{index}\t{name}\t{}\t{RUST_SIDE}\t{ENGINE_SIDE}",
                    comparable(rust_outcome)
                );
            } else {
                println!("ok\t{index}\t{name}\t{RUST_SIDE}\t{ENGINE_SIDE}");
            }
        } else {
            println!("DIVERGE\t{index}\t{name}\t{RUST_SIDE}\t{ENGINE_SIDE}");
            println!("  {RUST_SIDE}:   {rust_outcome}");
            println!("  {ENGINE_SIDE}: {engine_outcome}");
        }
    }
    if comparable(&rust.startup) != comparable(&engine.startup) {
        println!("DIVERGE\tstartup\t{RUST_SIDE}\t{ENGINE_SIDE}");
        println!("  {RUST_SIDE}:   {}", rust.startup);
        println!("  {ENGINE_SIDE}: {}", engine.startup);
    } else {
        println!(
            "startup\t{RUST_SIDE}\t{}\t{ENGINE_SIDE}\t{}",
            rust.startup, engine.startup
        );
    }
    match &comparison.first {
        Some((index, name)) => {
            println!();
            println!("first divergence: {index} {name}");
        }
        None => {
            println!();
            println!("no divergence: the boot chain agrees at every script");
        }
    }
}

/// Prints the per-script table: the Rust side from its minimum-total
/// repetition, the vendored side from its own.
fn print_timing_table(
    runs: &[Run],
    rust_best: usize,
    engine_best: usize,
    report: usize,
    excluded: &BTreeSet<usize>,
    startup_excluded: bool,
) {
    let rust = &runs[rust_best].rust;
    let engine = &runs[engine_best].engine;
    let report_run = &runs[report];
    let count = report_run
        .rust
        .records
        .len()
        .max(report_run.engine.records.len());
    println!();
    println!(
        "# per-script own wall time: {RUST_SIDE} from repetition {rust_best}, {ENGINE_SIDE} from repetition {engine_best}"
    );
    println!(
        "# `rust ms` and `engine ms` exclude nested Scripts.execStorage time; `-` is an excluded script"
    );
    println!(
        "{:>7}  {:<32}  {:>10}  {:>10}  {:>7}  outcome",
        "index", "name", "rust ms", "engine ms", "ratio"
    );
    for index in 0..count {
        let rust_record = rust.records.get(index);
        let engine_record = engine.records.get(index);
        let name = script_name(&report_run.rust, &report_run.engine, index);
        let excluded_here = excluded.contains(&index);
        let rust_ms = if excluded_here {
            None
        } else {
            rust_record.map(|record| millis(u128::from(record.self_ns)))
        };
        let engine_ms = if excluded_here {
            None
        } else {
            engine_record.map(|record| millis(u128::from(record.self_ns)))
        };
        let outcome = if excluded_here {
            String::from("excluded")
        } else {
            match (
                report_run.rust.records.get(index),
                report_run.engine.records.get(index),
            ) {
                (Some(rust), Some(engine))
                    if comparable(&rust.outcome) == comparable(&engine.outcome) =>
                {
                    if rust.outcome.starts_with("raise:") {
                        String::from("both-raise")
                    } else {
                        String::from("ok")
                    }
                }
                _ => String::from("!missing"),
            }
        };
        print_timing_row(&index.to_string(), &name, rust_ms, engine_ms, &outcome);
    }
    let startup_outcome = if startup_excluded {
        String::from("excluded")
    } else if comparable(&report_run.rust.startup) == comparable(&report_run.engine.startup) {
        if report_run.rust.startup.starts_with("raise:") {
            String::from("both-raise")
        } else {
            String::from("ok")
        }
    } else {
        String::from("!missing")
    };
    let rust_ms = if startup_excluded {
        None
    } else {
        Some(millis(u128::from(rust.startup_self_ns)))
    };
    let engine_ms = if startup_excluded {
        None
    } else {
        Some(millis(u128::from(engine.startup_self_ns)))
    };
    print_timing_row(
        "startup",
        "startup.tjs",
        rust_ms,
        engine_ms,
        &startup_outcome,
    );
}

/// Prints one timing row, with `-` for a side that was excluded or absent.
fn print_timing_row(
    index: &str,
    name: &str,
    rust_ms: Option<f64>,
    engine_ms: Option<f64>,
    outcome: &str,
) {
    let rust = rust_ms.map_or_else(|| String::from("-"), |ms| format!("{ms:.3}"));
    let engine = engine_ms.map_or_else(|| String::from("-"), |ms| format!("{ms:.3}"));
    let ratio = match (rust_ms, engine_ms) {
        (Some(rust), Some(engine)) => ratio_text(engine, rust),
        _ => String::from("-"),
    };
    println!("{index:>7}  {name:<32}  {rust:>10}  {engine:>10}  {ratio:>7}  {outcome}");
}

/// Prints the three slowest own times of one side.
fn print_slowest(chain: &Chain, side: &str, excluded: &BTreeSet<usize>, startup_excluded: bool) {
    let mut rows = Vec::new();
    if !startup_excluded {
        rows.push((chain.startup_self_ns, String::from("startup.tjs")));
    }
    for (index, record) in chain.records.iter().enumerate() {
        if !excluded.contains(&index) {
            rows.push((record.self_ns, record.name.clone()));
        }
    }
    rows.sort_by_key(|row| std::cmp::Reverse(row.0));
    let names = rows
        .into_iter()
        .take(3)
        .map(|(ns, name)| format!("{name} {:.3} ms", millis(u128::from(ns))))
        .collect::<Vec<_>>()
        .join(", ");
    println!("# three slowest own times on {side}: {names}");
}

/// Nanoseconds as milliseconds.
fn millis(ns: u128) -> f64 {
    ns as f64 / 1_000_000.0
}

/// The Rust side over the vendored side, `None` when the vendored side measured
/// nothing.
fn ratio(cpp_ns: f64, rust_ns: f64) -> Option<f64> {
    if cpp_ns > 0.0 {
        Some(rust_ns / cpp_ns)
    } else {
        None
    }
}

/// The ratio as the table prints it.
fn ratio_text(cpp_ns: f64, rust_ns: f64) -> String {
    ratio(cpp_ns, rust_ns).map_or_else(|| String::from("-"), |value| format!("{value:.4}"))
}

/// The machine's load average, as the kernel reports it.
fn load_average() -> Result<Option<(f64, f64, f64)>, String> {
    let text = match std::fs::read_to_string("/proc/loadavg") {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot read /proc/loadavg: {error}")),
    };
    let mut parts = text.split_whitespace();
    let mut next = |name: &str| -> Result<f64, String> {
        let value = parts
            .next()
            .ok_or_else(|| format!("/proc/loadavg names no {name}"))?;
        value
            .parse()
            .map_err(|_| format!("/proc/loadavg names a {name} that is not a number: {value}"))
    };
    let one = next("one-minute load")?;
    let five = next("five-minute load")?;
    let fifteen = next("fifteen-minute load")?;
    Ok(Some((one, five, fifteen)))
}

/// Prints the machine's load average, or says why there is none.
fn report_load(when: &str) {
    match load_average() {
        Ok(Some((one, five, fifteen))) => {
            println!("# the load average {when}: {one:.2} {five:.2} {fifteen:.2}");
        }
        Ok(None) => println!("# the load average {when}: the kernel did not report one"),
        Err(error) => eprintln!("boot_diff: the load average {when}: {error}"),
    }
}

/// The outcome text with the raise's frame removed, so the two sides compare
/// on the message and not on the frames they name it from.
fn comparable(outcome: &str) -> String {
    match outcome.strip_prefix("raise:") {
        Some(message) => format!("raise:{}", strip_frame(message)),
        None => outcome.to_owned(),
    }
}

/// A message without its leading `name(line): ` frame or `TJS error: ` marker.
fn strip_frame(message: &str) -> String {
    let mut text = message.trim();
    for marker in ["TJS error: ", "TJS error:"] {
        if let Some(rest) = text.strip_prefix(marker) {
            text = rest.trim_start();
            break;
        }
    }
    let Some(close) = text.find(')') else {
        return text.to_owned();
    };
    let Some(open) = text[..close].find('(') else {
        return text.to_owned();
    };
    let line = &text[open + 1..close];
    if line.is_empty()
        || !line.chars().all(|character| character.is_ascii_digit())
        || open == 0
        || text[..open].contains(char::is_whitespace)
    {
        return text.to_owned();
    }
    let mut rest = &text[close + 1..];
    rest = rest.trim_start_matches([':', ' ']);
    rest.to_owned()
}

/// The text of an engine error, without the wrapper's prefix.
fn error_text(error: &tjs::TjsError) -> String {
    let text = error.to_string();
    match text.strip_prefix("TJS error: ") {
        Some(rest) => rest.to_owned(),
        None => text,
    }
}

/// Reports the failure and exits.
fn fail(message: std::fmt::Arguments<'_>) -> ! {
    eprintln!("boot_diff: {message}");
    std::process::exit(1)
}
