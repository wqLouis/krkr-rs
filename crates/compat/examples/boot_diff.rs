//! The boot chain through both executors, script by script.
//!
//! The whole `startup.tjs` runs once through each executor: the Rust production
//! path behind `Scripts.execStorage`, and the engine's own `exec_script_cpp`
//! entry,
//! each on a fresh engine with the same mount and the same compatibility
//! services. A wrapper around `Scripts.execStorage` records every script the
//! boot loads, in load order, with that script's outcome; the wrapper rethrows a
//! failure so the startup keeps its own control flow. The two records are then
//! compared, and the first script whose outcome differs is the first
//! divergence. Every later record is printed too, because the record is the
//! truth and not a filtered report.
//!
//! ```sh
//! cargo run -p compat --example boot_diff -- --base-dir /path/to/game
//! ```

use std::path::{Path, PathBuf};
use std::sync::Arc;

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
use tjs::{Tjs2Engine, TjsValue};

/// The wrapper that records every script the boot loads and what it answered.
const RECORDER: &str = r#"
global.__boot_records = [];
var __boot_original = Scripts.execStorage;
Scripts.execStorage = function (name, *) {
    try {
        var answer = __boot_original(name, *);
        global.__boot_records.push(name + "\t" + "ok");
        return answer;
    } catch (e) {
        var message = (typeof (e) == "String") ? ("" + e) : ("" + e.message);
        global.__boot_records.push(name + "\t" + "raise:" + message);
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
    let rust = match run_rust_chain(&mut storage) {
        Ok(chain) => chain,
        Err(message) => fail(format_args!("the Rust chain did not run: {message}")),
    };
    let engine = match run_engine_chain(&mut storage) {
        Ok(chain) => chain,
        Err(message) => fail(format_args!("the C++ chain did not run: {message}")),
    };
    println!(
        "# boot chain: {RUST_SIDE} {} script(s), {ENGINE_SIDE} {} script(s)",
        rust.records.len(),
        engine.records.len()
    );
    let count = rust.records.len().max(engine.records.len());
    let mut first = None;
    for index in 0..count {
        let rust_record = rust.records.get(index);
        let engine_record = engine.records.get(index);
        let (name, rust_outcome) = match rust_record {
            Some((name, outcome)) => (name.as_str(), outcome.as_str()),
            None => match engine_record {
                Some((name, _)) => (name.as_str(), "!missing"),
                None => ("!missing", "!missing"),
            },
        };
        let engine_outcome = engine_record
            .map(|(_, outcome)| outcome.as_str())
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
            if first.is_none() {
                first = Some((index, name.to_owned()));
            }
        }
    }
    if comparable(&rust.startup) != comparable(&engine.startup) {
        println!("DIVERGE\tstartup\t{RUST_SIDE}\t{ENGINE_SIDE}");
        println!("  {RUST_SIDE}:   {}", rust.startup);
        println!("  {ENGINE_SIDE}: {}", engine.startup);
        if first.is_none() {
            first = Some((count, String::from("startup.tjs")));
        }
    } else {
        println!(
            "startup\t{RUST_SIDE}\t{}\t{ENGINE_SIDE}\t{}",
            rust.startup, engine.startup
        );
    }
    match first {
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

/// The command line.
struct Options {
    /// The game directory.
    base_dir: PathBuf,
    /// The archives to mount; empty means every `*.xp3` under the directory.
    archives: Vec<PathBuf>,
}

impl Options {
    fn parse() -> Result<Self, String> {
        let mut arguments = std::env::args().skip(1);
        let mut base_dir = None;
        let mut archives = Vec::new();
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
                "--help" | "-h" => {
                    println!("boot_diff --base-dir <dir> [--archive <path>]...");
                    std::process::exit(0);
                }
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        let base_dir = match base_dir {
            Some(base_dir) => base_dir,
            None => return Err(String::from("--base-dir is required")),
        };
        Ok(Self { base_dir, archives })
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
    /// Every loaded script, in load order, with its outcome.
    records: Vec<(String, String)>,
    /// The startup's own outcome, after its last nested script.
    startup: String,
}

/// Runs the boot through the Rust production path.
fn run_rust_chain(storage: &mut Storage) -> Result<Chain, String> {
    let engine = Tjs2Engine::new().map_err(|error| format!("the engine did not start: {error}"))?;
    let mut services = HarnessServices::new()?;
    let host = host_for(&engine, storage, &mut services)?;
    engine
        .exec_script_discard(RECORDER, "boot_diff_recorder")
        .map_err(|error| format!("the recorder did not install: {error}"))?;
    let startup = match compat::exec_storage(&engine, storage, "startup.tjs") {
        Ok(()) => String::from("ok"),
        Err(error) => format!("raise:{error}"),
    };
    let records = read_records(&engine)?;
    drop(host);
    storage.xp3_extraction_filter = None;
    drop(engine);
    Ok(Chain { records, startup })
}

/// Runs the boot through the engine's own entry on the same text.
fn run_engine_chain(storage: &mut Storage) -> Result<Chain, String> {
    let engine = Tjs2Engine::new().map_err(|error| format!("the engine did not start: {error}"))?;
    let mut services = HarnessServices::new()?;
    let host = host_for(&engine, storage, &mut services)?;
    engine
        .exec_script_discard_cpp(RECORDER, "boot_diff_recorder")
        .map_err(|error| format!("the recorder did not install: {error}"))?;
    let startup_text = read_script(storage, "startup.tjs")?;
    let startup = match engine.exec_script_cpp(&startup_text, "startup.tjs") {
        Ok(_) => String::from("ok"),
        Err(error) => format!("raise:{}", error_text(&error)),
    };
    let records = read_records(&engine)?;
    drop(host);
    storage.xp3_extraction_filter = None;
    drop(engine);
    Ok(Chain { records, startup })
}

/// Reads the recorder's records from the engine's global object.
fn read_records(engine: &Tjs2Engine) -> Result<Vec<(String, String)>, String> {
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
        let Some((name, outcome)) = line.split_once('\t') else {
            return Err(format!("a record is not `name<TAB>outcome`: {line:?}"));
        };
        records.push((name.to_owned(), outcome.to_owned()));
    }
    Ok(records)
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
