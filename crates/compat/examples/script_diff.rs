//! The C4 differential audit: every script of a game through both executors.
//!
//! The tree carries two executors over one front end. The production path is
//! the Rust executor behind `Scripts.execStorage`; the comparison side is the
//! vendored engine's own entry, the handle's `exec_script_cpp`, which compiles
//! and runs the script through `tjs2_exec_script`. Both are reachable from the
//! compat crate, so the audit is a plain A/B: mount the game the way the app
//! does, read one script from the mounted storage, decode it once with the
//! storage text decoder, and run that text twice.
//!
//! Each run gets a fresh engine and a fresh compatibility host, and both are
//! dropped before the next run, so the global object, the registered classes
//! and the script cache start empty for every script. The mount is read-only
//! and shared, because it is the game's data and not VM state.
//!
//! One line is printed per script: `ok` when the outcomes agree, and
//! `DIVERGE <script>: rust=rust <outcome> engine=cpp <outcome>` when they do
//! not. Every line names the executor each side ran on, so the report says
//! which executors produced the outcomes. A raise's leading `name(line):` frame
//! is kept in the report and ignored by the comparison, because each side names
//! the failure from its own frames.
//!
//! ```sh
//! cargo run -p compat --example script_diff -- --base-dir /path/to/game
//! cargo run -p compat --example script_diff -- --base-dir /path/to/game --only Utility.tjs
//! ```
//!
//! The audit never writes: the game directory is read through the mounted
//! namespace, and the mount itself only parses the archive indexes.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use compat::CompatHost;
use compat::decode_storage_text;
use engine::Storage;
use engine::storage::{self, MountOptions};
use fs::{FileSystem, list, xp3::Xp3Archive};
use tjs::vm::runtime::number::Number;
use tjs::vm::runtime::string::TjsString;
use tjs::{Tjs2Engine, TjsValue};

/// The function the Rust-side run calls, defined once per engine.
const DRIVER: &str = r#"function scriptDiffRun(name) {
    var out = "ok:";
    try {
        var value = Scripts.execStorage(name, "");
        var kind = typeof (value);
        if (kind == "Object" || kind == "Octet") {
            out = out + kind + ":<" + kind + ">";
        } else {
            out = out + kind + ":" + ("" + value);
        }
    } catch (e) {
        var text = (typeof (e) == "String") ? ("" + e) : ("" + e.message);
        out = "raise:" + text;
    }
    return out;
}
"#;

/// The block name a standalone run of a script carries.
const BLOCK_NAME: &str = "script_diff";

/// The production executor, named on every result line.
const RUST_SIDE: &str = "rust=rust";

/// The vendored compiled VM, named on every result line.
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
    let mut scripts = enumerate(&storage, &options);
    if let Some(limit) = options.limit {
        scripts.truncate(limit);
    }
    if scripts.is_empty() {
        fail(format_args!(
            "no script storage matched under {}",
            options.base_dir.display()
        ));
    }
    if options.verbose {
        println!(
            "{} script storage(s) under {}",
            scripts.len(),
            options.base_dir.display()
        );
    }
    let mut agreed = 0usize;
    let mut diverged = 0usize;
    let mut skipped = 0usize;
    let mut first: Vec<String> = Vec::new();
    for name in &scripts {
        let bytes = match storage.read(name) {
            Ok(bytes) => bytes,
            Err(error) => {
                skipped += 1;
                println!("SKIP {name}: the storage read failed: {error}");
                continue;
            }
        };
        let text = match decode_storage_text(name, &bytes, None) {
            Ok(text) => text,
            Err(error) => {
                skipped += 1;
                println!("SKIP {name}: the text decode failed: {error}");
                continue;
            }
        };
        if options.dump {
            println!("===== {name} =====");
            println!("{text}");
            continue;
        }
        let rust = run_rust(&mut storage, name);
        let engine = run_engine(&mut storage, &text);
        if comparable(&rust) == comparable(&engine) {
            agreed += 1;
            if options.verbose {
                println!("ok {name}: {RUST_SIDE} [{rust}] {ENGINE_SIDE} [{engine}]");
            }
        } else {
            diverged += 1;
            let line = format!("DIVERGE {name}: {RUST_SIDE} {rust} {ENGINE_SIDE} {engine}");
            if first.len() < 10 {
                first.push(line.clone());
            }
            println!("{line}");
        }
    }
    println!();
    println!(
        "{} scripts: {agreed} ok, {diverged} diverge, {skipped} skipped ({RUST_SIDE} vs {ENGINE_SIDE})",
        scripts.len()
    );
    if !first.is_empty() {
        println!("the first {} divergence(s), in archive order:", first.len());
        for line in &first {
            println!("  {line}");
        }
    }
}

/// The command line.
struct Options {
    /// The game directory.
    base_dir: PathBuf,
    /// The archives to mount; empty means every `*.xp3` under the directory.
    archives: Vec<PathBuf>,
    /// Substrings a script's name must hold; empty means every script.
    only: Vec<String>,
    /// Stop after this many scripts.
    limit: Option<usize>,
    /// Print every script's outcome.
    verbose: bool,
    /// Print each script's decoded text instead of running it.
    dump: bool,
}

impl Options {
    /// Reads the arguments, refusing an unknown one rather than guessing.
    fn parse() -> Result<Self, String> {
        let mut arguments = std::env::args().skip(1);
        let mut base_dir = None;
        let mut archives = Vec::new();
        let mut only = Vec::new();
        let mut limit = None;
        let mut verbose = false;
        let mut dump = false;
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
                "--only" => match arguments.next() {
                    Some(value) => only.push(value.to_ascii_lowercase()),
                    None => return Err(String::from("--only needs a substring")),
                },
                "--limit" => match arguments.next() {
                    Some(value) => match value.parse::<usize>() {
                        Ok(value) => limit = Some(value),
                        Err(_) => return Err(format!("--limit needs a number, not {value:?}")),
                    },
                    None => return Err(String::from("--limit needs a number")),
                },
                "--verbose" => verbose = true,
                "--dump" => dump = true,
                "--help" | "-h" => {
                    println!(
                        "script_diff --base-dir <dir> [--archive <path>]... [--only <substring>]... \
                         [--limit <n>] [--verbose] [--dump]"
                    );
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
            only,
            limit,
            verbose,
            dump,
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
        if discovered.is_empty() {
            eprintln!(
                "script_diff: no *.xp3 archive under {}; the directory's own .tjs files are audited",
                options.base_dir.display()
            );
        }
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
        if chosen.is_none() && archive_has_script(archive) {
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

/// Whether an archive holds a `.tjs` storage at all.
fn archive_has_script(archive: &Xp3Archive) -> bool {
    archive.entries().any(|entry| is_script(&entry.name))
}

/// The scripts to audit, in archive order, each name once.
///
/// A name is the resolved one: a later archive wins, and the mount order is
/// already the resolution order, so the first appearance names the script and
/// the storage serves the winning copy.
fn enumerate(storage: &Storage, options: &Options) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut seen: BTreeMap<String, ()> = BTreeMap::new();
    storage.for_each_archive(|_path, archive| {
        for entry in archive.entries() {
            if is_script(&entry.name) && seen.insert(entry.name.to_string(), ()).is_none() {
                names.push(entry.name.to_string());
            }
        }
    });
    // A loose `.tjs` under the game directory is a script the game reads from
    // the folder (`patch.tjs` is one), so it is audited too.
    let mut loose = Vec::new();
    collect_disk_scripts(
        storage.file_system(),
        &options.base_dir,
        &options.base_dir,
        &mut loose,
    );
    for name in loose {
        if seen.insert(name.clone(), ()).is_none() {
            names.push(name);
        }
    }
    if options.only.is_empty() {
        return names;
    }
    names
        .into_iter()
        .filter(|name| {
            let lower = name.to_ascii_lowercase();
            options.only.iter().any(|needle| lower.contains(needle))
        })
        .collect()
}

/// Walks one directory of the mount root, appending every `.tjs` name.
fn collect_disk_scripts(
    file_system: &FileSystem,
    root: &Path,
    directory: &Path,
    found: &mut Vec<String>,
) {
    let entries = match list(file_system, &api::fs::FsPath::host(directory)) {
        Ok(entries) => entries,
        Err(error) => panic!("{} does not list: {error:?}", directory.display()),
    };
    for entry in entries {
        let child = directory.join(&entry.name);
        if entry.is_dir {
            collect_disk_scripts(file_system, root, &child, found);
            continue;
        }
        let Ok(name) = child.strip_prefix(root) else {
            panic!("{} is not under {}", child.display(), root.display());
        };
        let name = name.to_string_lossy().replace('\\', "/");
        if is_script(&name) {
            found.push(name);
        }
    }
}

/// Whether a storage name is a script.
fn is_script(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".tjs")
}

/// Runs the script through the production path: `Scripts.execStorage`, on a
/// fresh engine and a fresh compatibility host.
fn run_rust(storage: &mut Storage, name: &str) -> String {
    let engine = match Tjs2Engine::new() {
        Ok(engine) => engine,
        Err(error) => return format!("!engine:{error}"),
    };
    let host = match host_for(&engine, storage) {
        Ok(host) => host,
        Err(error) => return format!("!install:{error}"),
    };
    if let Err(error) = engine.exec_script_discard(DRIVER, "script_diff_driver") {
        return format!("!driver:{error}");
    }
    let expression = format!("scriptDiffRun({})", quote(name));
    let answer = match engine.eval(&expression, BLOCK_NAME) {
        Ok(TjsValue::String(answer)) => answer,
        Ok(other) => format!("!answer:{other:?}"),
        Err(error) => format!("!eval:{error}"),
    };
    drop(host);
    // The host's install also attaches the plugin's archive extraction filter
    // to this storage, and that closure names the host's dispatch state. It is
    // cleared before the host is gone for good, so the next read cannot reach
    // a state that was dropped.
    storage.xp3_extraction_filter = None;
    drop(engine);
    answer
}

/// Runs the script through the engine's own entry — the handle's
/// `exec_script_cpp` — on a fresh engine and a fresh compatibility host, over
/// the same decoded text.
fn run_engine(storage: &mut Storage, text: &str) -> String {
    let engine = match Tjs2Engine::new() {
        Ok(engine) => engine,
        Err(error) => return format!("!engine:{error}"),
    };
    let host = match host_for(&engine, storage) {
        Ok(host) => host,
        Err(error) => return format!("!install:{error}"),
    };
    let answer = match engine.exec_script_cpp(text, BLOCK_NAME) {
        Ok(TjsValue::Void) => String::from("ok:void:"),
        Ok(TjsValue::Integer(value)) => format!("ok:Integer:{value}"),
        // the script language's real-to-text rule, so the two sides compare
        // values and not two number formatters
        Ok(TjsValue::Real(value)) => format!("ok:Real:{}", TjsString::from(&Number::Real(value))),
        Ok(TjsValue::String(value)) => format!("ok:String:{value}"),
        Ok(TjsValue::Octet(_)) => String::from("ok:Octet:<Octet>"),
        Ok(TjsValue::Object) => String::from("ok:Object:<Object>"),
        Ok(TjsValue::Retained(id)) => format!("ok:Retained:<{id}>"),
        Err(error) => format!("raise:{}", error_text(&error)),
    };
    drop(host);
    storage.xp3_extraction_filter = None;
    drop(engine);
    answer
}

/// A compatibility host bound to the engine, with the game's storage
/// attached. Dropping it removes the process-wide binding.
struct BoundHost {
    /// The host.
    host: CompatHost,
}

impl Drop for BoundHost {
    fn drop(&mut self) {
        // The explicit shutdown also releases the retained values while the
        // engine is still alive.
        self.host.shutdown();
    }
}

/// Installs the compatibility surface on `engine` with `storage` attached.
fn host_for(engine: &Tjs2Engine, storage: &Storage) -> Result<BoundHost, String> {
    let mut host = CompatHost::new();
    let storage_pointer = std::ptr::from_ref(storage).cast_mut();
    // SAFETY: the mount outlives every host made here — it is made once, in
    // `main`, and dropped after the last run — and no host mutates it.
    unsafe {
        host.services_mut().attach_storage(storage_pointer);
    }
    host.install(engine).map_err(|error| error.to_string())?;
    Ok(BoundHost { host })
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

/// A script string literal for `text`.
fn quote(text: &str) -> String {
    let mut literal = String::with_capacity(text.len() + 2);
    literal.push('"');
    for character in text.chars() {
        match character {
            '\\' => literal.push_str("\\\\"),
            '"' => literal.push_str("\\\""),
            '\n' => literal.push_str("\\n"),
            '\r' => literal.push_str("\\r"),
            '\t' => literal.push_str("\\t"),
            character => literal.push(character),
        }
    }
    literal.push('"');
    literal
}

/// Reports the failure and exits.
fn fail(message: std::fmt::Arguments<'_>) -> ! {
    eprintln!("script_diff: {message}");
    std::process::exit(1)
}
