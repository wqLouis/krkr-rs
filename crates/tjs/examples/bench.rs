//! The interpreter on both executors, one row per script, one JSON record out.
//!
//! A script reaches an engine through one entry, text in and a call out, and
//! the tree has two executors over that entry: the vendored tree under
//! `crates/tjs/cpp` and the Rust runtime under `crates/tjs/src/vm/runtime`.
//! Both compile the same text with the same Rust front end, so what is left to
//! differ is the interpreter — the frame, the instruction decode, the opcodes,
//! the calls, the contexts and the exceptions. This harness drives the same
//! script through both, reports the two sides' nanoseconds beside their ratio
//! (the Rust side over the vendored side, so below one is a win for the Rust
//! executor), and writes the run to a JSON record a gate check and a diff can
//! read.
//!
//! Nothing outside the interpreter is measured: no storage, no image decode, no
//! class registration, no engine service and no game's data. One native call
//! (`Math.floor`) sits in the arithmetic row, because a game's arithmetic does
//! not run without natives; that row is labelled `arith+native` so it is never
//! read as a pure-interpreter row.
//!
//! # The corpus
//!
//! Thirteen scripts baked into the harness, each declaring a function called
//! `vmTarget` whose body is a loop, so one call runs long enough that the
//! clock, the frame the call lays out and the host call around it are not what
//! a row reports:
//! integer and real arithmetic (the one native call is here), comparison and
//! the flag rules (`if`, `&&`, `||`, `<`, `<=`, `>=`), text concatenation and
//! comparison, an array index read and write, a dictionary key read and write,
//! a small function called in the loop, a property written and read on an
//! object, a `try`/`catch` around one throw per iteration, local and global
//! variables, an index scan over a short and a long text, an implicit number
//! conversion, and the protected region itself. `--list` names them.
//!
//! # The measured unit
//!
//! One measured pass on one side is one call of the script's `vmTarget`
//! function on an engine built for that pass. The pass creates the engine, runs
//! the script's top level and reads the function off the global object outside
//! the clock, then times one call. Both executors therefore pay the setup
//! outside the number and start every pass from the script's declared state: a
//! row whose entry writes a global (the `globals` row writes `globalSum`)
//! begins each pass at the value its top level assigns, on both sides, and no
//! script carries state from one pass to the next.
//!
//! # The protocol
//!
//! `--warmup` passes run on each side first and are discarded. Then `--runs`
//! measured passes, timed alternately in every repetition — the Rust executor,
//! then the vendored one — so a slow patch of machine time cannot land on one
//! side. The reported number is the minimum of the measured passes (the one
//! least disturbed by the machine) unless `--aggregate median` asks for the
//! middle value, and the JSON keeps every measured pass beside it, so a ratio
//! can be re-derived from the record instead of trusted.
//!
//! Both sides' answers are compared at the end of a row. A row whose sides
//! answered different numbers measured two different scripts, so it is printed
//! as `DIFFER` and the run fails even though its JSON is written.
//!
//! # The record
//!
//! `--json PATH` writes the schema below, and only that schema:
//!
//! ```json
//! {
//!   "schema": 1,
//!   "protocol": { "runs": 5, "warmup": 1, "pin": 6, "aggregate": "min" },
//!   "environment": {
//!     "cpu": "model name", "governor": "powersave", "loadavg": 0.42,
//!     "commit": "abc1234", "rustc": "1.99.1", "date": "2026-01-01T00:00:00Z"
//!   },
//!   "rows": [
//!     { "name": "locals", "kind": "corpus", "iterations": 10000,
//!       "rust_ns": 123456.0, "cpp_ns": 234567.0, "ratio": 0.5263,
//!       "runs": { "rust": [123456.0], "cpp": [234567.0] } }
//!   ]
//! }
//! ```
//!
//! `kind` is `corpus` for a corpus row and `script` for a `--script` row.
//! `iterations` is the number of loop iterations the measured entry runs per
//! call for a corpus row — the counts its source declares — so a row's
//! nanoseconds divide by it; a file the harness cannot see inside reports the
//! one call it timed. `pin` is the CPU the process was pinned to, or `null`
//! when it was not pinned. `rustc`, `governor` and `commit` are `null` when the
//! host could not answer. The JSON is written only after every row was
//! measured.
//!
//! # Measuring a script of your own
//!
//! `--script PATH` measures an arbitrary `.tjs` file beside the corpus rows.
//! The contract is small and the harness checks it: the file must run on both
//! executors, and it must declare a global function `vmTarget` that takes no
//! arguments and answers a number. The harness runs the whole file on a fresh
//! engine before the clock starts, so the file's top level and its globals are
//! reset on every pass, and then times one call of `vmTarget`. The row's `name`
//! is the path as given on the command line.
//!
//! # Pinning
//!
//! `--pin CPU` re-runs the harness once through `taskset -c CPU`, guarded by an
//! environment variable so the second run does the work instead of re-running
//! again, and then checks the CPU list the kernel granted and fails when the
//! process may run anywhere else. A host without `taskset` fails with the exact
//! command to run by hand: the harness never reports an unpinned run as pinned.
//!
//! # The command
//!
//! ```text
//! cargo build --release -p tjs --example bench
//! target/release/examples/bench --pin 6 --json /tmp/bench.json
//! ```
//!
//! The profile is part of the measurement — the vendored tree's optimisation
//! level follows it, and `TJS2_OPT` overrides it — so only a release build
//! gives numbers worth keeping. The harness opens no window, needs no display
//! and no GPU: it is a measurement.

use std::fmt;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use tjs::MemberRead;
use tjs::Tjs2Engine;
use tjs::TjsValue;
use tjs::vm::runtime::engine_core::EngineCore;
use tjs::vm::runtime::retained::RetainedId;
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::Variant;

/// The function every measured script declares, and the only thing timed.
const TARGET: &str = "vmTarget";

/// The name both sides file the measured block under.
const BLOCK: &str = "bench";

/// The measured passes per side and script when `--runs` is not given.
const DEFAULT_RUNS: usize = 5;

/// The discarded passes per side when `--warmup` is not given.
const DEFAULT_WARMUP: usize = 1;

/// The environment variable that marks the re-run under `taskset`.
const PIN_GUARD: &str = "KRKR_BENCH_PIN";

/// The seconds in a day, for the start time's conversion.
const SECONDS_PER_DAY: u64 = 86_400;

/// The options the command was given.
struct Options {
    /// The corpus scripts to measure; empty measures every one of them.
    corpora: Vec<String>,
    /// The script files to measure beside the corpus.
    scripts: Vec<PathBuf>,
    /// The measured passes per side.
    runs: usize,
    /// The discarded passes per side.
    warmup: usize,
    /// How the measured passes are brought to one number.
    aggregate: Aggregate,
    /// The CPU to pin to, when one was asked for.
    pin: Option<u32>,
    /// Where the JSON record is written.
    json: Option<PathBuf>,
    /// Where the CSV record is written.
    csv: Option<PathBuf>,
    /// Whether to name the corpus scripts and exit.
    list: bool,
    /// Which side to run. A single side is for profiling, not for a record.
    side: Side,
}

/// Which executor the harness runs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    /// Both, alternately, so the record carries a ratio.
    Both,
    /// The Rust executor only, for a profile of it.
    Rust,
    /// The engine only.
    Cpp,
}

/// How the measured passes of one side are brought to one number.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Aggregate {
    /// The smallest pass: the one least disturbed by the machine.
    Min,
    /// The middle pass, or the mean of the two middle ones.
    Median,
}

impl Aggregate {
    /// The name the JSON and the table use.
    fn as_str(&self) -> &'static str {
        match self {
            Self::Min => "min",
            Self::Median => "median",
        }
    }
}

/// One script of the corpus.
struct Corpus {
    /// The name the table and the JSON report.
    name: &'static str,
    /// The loop iterations the entry runs per call, so a row's nanoseconds
    /// divide by it.
    iterations: u64,
    /// The text both executors compile and run.
    source: &'static str,
}

/// The thirteen scripts the interpreter is measured on.
///
/// A `static` table, so a selected row borrows the script itself and not a
/// temporary copy of the array.
static CORPUS: [Corpus; 13] = [
    Corpus {
        name: "arith+native",
        iterations: 10_000,
        // An integer accumulator, a real one and one native call (`Math.floor`).
        // The label says the row includes a native call, so it is not read
        // beside the pure-interpreter rows.
        source: r#"function vmTarget() {
    var integers = 0;
    var reals = 0.5;
    var floors = 0;
    for (var i = 0; i < 10000; i++) {
        integers = integers + i * 3 - (i % 7);
        reals = reals + i * 0.25;
        floors = floors + Math.floor(i * 0.5);
    }
    return integers + reals + floors;
}"#,
    },
    Corpus {
        name: "compare",
        iterations: 10_000,
        // The flag rules: `if`, short-circuiting `&&` and `||`, and the four
        // ordering comparisons.
        source: r#"function vmTarget() {
    var hits = 0;
    var misses = 0;
    for (var i = 0; i < 10000; i++) {
        if (i % 3 == 0 && i >= 1000 || i <= 10) {
            hits = hits + 1;
        }
        if (i < 5000 && i != 4000) {
            misses = misses + 1;
        }
        if (i > 9990 || i == 5) {
            misses = misses - 1;
        }
    }
    return hits * 1000 + misses;
}"#,
    },
    Corpus {
        name: "text",
        iterations: 10_000,
        // One text built per iteration from a number, and two comparisons.
        source: r#"function vmTarget() {
    var hits = 0;
    var text = "";
    for (var i = 0; i < 10000; i++) {
        text = "item" + i;
        if (text == "item5000") { hits = hits + 1; }
        if (text == "item") { hits = hits - 1; }
    }
    return hits;
}"#,
    },
    Corpus {
        name: "array",
        iterations: 20_000,
        // A literal array filled by index, then read back by index: two loops
        // of ten thousand iterations.
        source: r#"function vmTarget() {
    var values = [];
    var total = 0;
    for (var i = 0; i < 10000; i++) {
        values[i] = i * 2;
    }
    for (var j = 0; j < 10000; j++) {
        total = total + values[j];
    }
    return total;
}"#,
    },
    Corpus {
        name: "dictionary",
        iterations: 10_000,
        // A literal dictionary, one key write and one key read per iteration,
        // over the 256 keys a game's table holds.
        source: r#"function vmTarget() {
    var table = %[];
    var total = 0;
    var key = "";
    for (var i = 0; i < 10000; i++) {
        key = "k" + (i % 256);
        table[key] = i;
        total = total + table[key];
    }
    return total;
}"#,
    },
    Corpus {
        name: "call",
        iterations: 10_000,
        // One small function called in the loop: the call and the frame it lays
        // out, not the callee's body.
        source: r#"function bump(value) { return value + 1; }
function vmTarget() {
    var total = 0;
    for (var i = 0; i < 10000; i++) {
        total = total + bump(i);
    }
    return total;
}"#,
    },
    Corpus {
        name: "property",
        iterations: 10_000,
        // A class instance's member written and read, the object built once.
        source: r#"class Node {
    var value;
}
function vmTarget() {
    var node = new Node();
    var total = 0;
    for (var i = 0; i < 10000; i++) {
        node.value = i;
        total = total + node.value;
    }
    return total;
}"#,
    },
    Corpus {
        name: "locals",
        iterations: 10_000,
        // The same arithmetic the globals row does, in registers: this is the
        // pair that separates a register access from a global one.
        source: r#"function vmTarget() {
    var sum = 0;
    var step = 3;
    for (var i = 0; i < 10000; i++) {
        sum = sum + step;
    }
    return sum;
}"#,
    },
    Corpus {
        name: "globals",
        iterations: 10_000,
        // The locals row's arithmetic on globals, which is where a game's state
        // lives and where a read may leave the interpreter.
        source: r#"var globalSum = 0;
var globalStep = 3;
function vmTarget() {
    for (var i = 0; i < 10000; i++) {
        globalSum = globalSum + globalStep;
    }
    return globalSum;
}"#,
    },
    Corpus {
        name: "indexof",
        iterations: 2_000,
        // A scan that never matches: every position is tested, which is the
        // shape a search for a word that is not there has.
        source: r#"function vmTarget() {
    var text = "the quick brown fox jumps over the lazy dog and keeps running";
    var missed = 0;
    for (var i = 0; i < 2000; i++) {
        if (text.indexOf("zzz") < 0) {
            missed = missed + 1;
        }
    }
    return missed;
}"#,
    },
    Corpus {
        name: "indexof-long",
        iterations: 200,
        // The same scan over a KB of text, so the per-call cost that the short
        // row hides is outnumbered by the positions the scan tests.
        source: r#"function vmTarget() {
    var text = "the quick brown fox jumps over the lazy dog and keeps running through the field while the sun sets slowly behind the hills the quick brown fox jumps over the lazy dog and keeps running through the field while the sun sets slowly behind the hills the quick brown fox jumps over the lazy dog and keeps running through the field while the sun sets slowly behind the hills the quick brown fox jumps over the lazy dog and keeps running through the field while the sun sets slowly behind the hills the quick brown fox jumps over the lazy dog and keeps running through the field while the sun sets slowly behind the hills the quick brown fox jumps over the lazy dog and keeps running through the field while the sun sets slowly behind the hills the quick brown fox jumps over the lazy dog and keeps running through the field while the sun sets slowly behind the hills the quick brown fox jumps over the lazy dog and keeps running through the field while the sun sets slowly behind the hills the quick brown fox jump";
    var missed = 0;
    for (var i = 0; i < 200; i++) {
        if (text.indexOf("zzz") < 0) {
            missed = missed + 1;
        }
    }
    return missed;
}"#,
    },
    Corpus {
        name: "parsenum",
        iterations: 20_000,
        // A conversion per iteration through an operand the compiler cannot fold.
        source: r#"function vmTarget() {
    var s = "12345";
    var total = 0;
    for (var i = 0; i < 20000; i++) {
        total = total + s * 1;
    }
    return total;
}"#,
    },
    Corpus {
        name: "exception",
        iterations: 10_000,
        // One protected region per iteration, entered and left by a throw.
        source: r#"function vmTarget() {
    var caught = 0;
    for (var i = 0; i < 10000; i++) {
        try {
            throw "boom";
        } catch (e) {
            caught = caught + 1;
        }
    }
    return caught;
}"#,
    },
];

/// The command's entry point.
fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match run(&arguments) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("bench: {message}");
            ExitCode::FAILURE
        }
    }
}

/// Runs the command and answers its exit code.
fn run(arguments: &[String]) -> Result<ExitCode, String> {
    if arguments
        .iter()
        .any(|argument| argument == "--help" || argument == "-h")
    {
        print_help();
        return Ok(ExitCode::SUCCESS);
    }
    let options = parse_arguments(arguments)?;

    if options.list {
        for item in &CORPUS {
            println!("{}", item.name);
        }
        return Ok(ExitCode::SUCCESS);
    }
    if options.side != Side::Both && (options.json.is_some() || options.csv.is_some()) {
        return Err(String::from(
            "a single side has no ratio to record; omit --json and --csv",
        ));
    }
    if let Some(cpu) = options.pin {
        apply_pin(cpu, arguments)?;
    }

    let scripts = load_scripts(&options.scripts)?;
    let corpus = select_corpora(&options.corpora)?;
    let environment = environment(options.pin)?;
    print_header(&options, &environment);
    report_load("before the timed rows");
    print_table_header();

    let mut rows = Vec::new();
    let mut failures = Vec::new();
    for item in &corpus {
        match measure(item.name, "corpus", item.iterations, item.source, &options) {
            Ok(row) => {
                print_row(&row);
                rows.push(row);
            }
            Err(error) => failures.push(format!("`{}` was not measured: {error}", item.name)),
        }
    }
    for script in &scripts {
        match measure(&script.name, "script", 1, &script.source, &options) {
            Ok(row) => {
                print_row(&row);
                rows.push(row);
            }
            Err(error) => failures.push(format!("`{}` was not measured: {error}", script.name)),
        }
    }

    report_load("after the timed rows");
    for failure in &failures {
        eprintln!("bench: {failure}");
    }
    if failures.is_empty() {
        if let Some(path) = &options.json {
            write_json(path, &options, &environment, &rows)?;
            println!("# json: {}", path.display());
        }
        if let Some(path) = &options.csv {
            write_csv(path, &rows)?;
            println!("# csv: {}", path.display());
        }
    } else {
        eprintln!(
            "bench: no record was written, {} script(s) were not measured",
            failures.len()
        );
    }

    let differing: Vec<&Row> = rows.iter().filter(|row| row.answers.differs()).collect();
    for row in &differing {
        eprintln!(
            "bench: `{}` answered different numbers on the two sides, so its ratio compares two \
             different scripts",
            row.name
        );
    }
    if failures.is_empty() && differing.is_empty() {
        Ok(ExitCode::SUCCESS)
    } else {
        Ok(ExitCode::FAILURE)
    }
}

/// The option table.
const HELP: &str = "bench — one script on both script executors, the same way every time

USAGE
    bench [OPTIONS]

OPTIONS
    --list              name the corpus scripts and exit.
    --corpus NAME       measure this corpus script. Repeatable; the default is
                        every corpus script.
    --script PATH       measure this `.tjs` file beside the corpus rows.
                        Repeatable. The file must declare a global function
                        named `vmTarget` that takes no arguments and answers a
                        number. The harness runs the whole file on a fresh
                        engine outside the clock, so the top level and the
                        globals are reset on every pass, and then times one
                        call of `vmTarget`. The row is named by the path as it
                        was given.
    --runs N            measured passes per side (default 5). The reported
                        number is their minimum unless --aggregate says
                        otherwise, and every measured pass is written to the
                        JSON record.
    --warmup N          passes per side discarded before the measured ones
                        (default 1). Zero is allowed.
    --aggregate MODE    `min` (the default) or `median`: the measured passes
                        are reported as their smallest or their middle value.
    --pin CPU           run on one CPU. The harness re-runs itself once through
                        `taskset -c CPU`, then checks the CPU list the kernel
                        granted and fails if the process may run anywhere else.
                        A host without taskset fails with the exact command to
                        run by hand.
    --json PATH         write the machine-readable record to PATH.
    --csv PATH          write one CSV line per row to PATH.
    --side WHICH        run both executors (default), or one of them alone.
                        A single side is for profiling under `perf`: it has no
                        ratio, so `--json` and `--csv` are refused with it.
    -h, --help          print this text.

PROTOCOL
    One measured pass is one call of `vmTarget` on an engine built for that
    pass: the engine, the compile and the script's top level are outside the
    clock, so a row is the interpreter alone and every pass starts from the
    script's declared state. `--warmup` passes per side are discarded, then
    `--runs` measured passes are timed alternately — the Rust executor, then
    the vendored one — so a slow patch of machine time cannot land on one
    side. Both sides' answers are compared: a row whose sides answered
    different numbers is printed as DIFFER and fails the run.

EXIT STATUS
    0 when every row was measured and the two sides agreed on every row; 1
    otherwise. No JSON is written when a row could not be measured.";

/// Prints the option table.
fn print_help() {
    println!("{HELP}");
}

/// Parses the command line.
fn parse_arguments(arguments: &[String]) -> Result<Options, String> {
    let mut options = Options {
        corpora: Vec::new(),
        scripts: Vec::new(),
        runs: DEFAULT_RUNS,
        warmup: DEFAULT_WARMUP,
        aggregate: Aggregate::Min,
        pin: None,
        json: None,
        csv: None,
        list: false,
        side: Side::Both,
    };
    let mut index = 0;
    while index < arguments.len() {
        let flag = arguments[index].as_str();
        match flag {
            "--list" => options.list = true,
            "--side" => {
                options.side = match take_value(arguments, &mut index, flag)?.as_str() {
                    "both" => Side::Both,
                    "rust" => Side::Rust,
                    "cpp" => Side::Cpp,
                    other => return Err(format!("{other} is not a side: both, rust, cpp")),
                };
            }
            "--corpus" => options
                .corpora
                .push(take_value(arguments, &mut index, flag)?),
            "--script" => options
                .scripts
                .push(PathBuf::from(take_value(arguments, &mut index, flag)?)),
            "--runs" => {
                options.runs = parse_positive(&take_value(arguments, &mut index, flag)?, flag)?;
            }
            "--warmup" => {
                options.warmup = parse_count(&take_value(arguments, &mut index, flag)?, flag)?;
            }
            "--aggregate" => {
                let value = take_value(arguments, &mut index, flag)?;
                options.aggregate = match value.as_str() {
                    "min" => Aggregate::Min,
                    "median" => Aggregate::Median,
                    other => {
                        return Err(format!("`{flag}` takes `min` or `median`, not `{other}`"));
                    }
                };
            }
            "--pin" => {
                options.pin = Some(parse_cpu(&take_value(arguments, &mut index, flag)?, flag)?);
            }
            "--json" => {
                options.json = Some(PathBuf::from(take_value(arguments, &mut index, flag)?));
            }
            "--csv" => {
                options.csv = Some(PathBuf::from(take_value(arguments, &mut index, flag)?));
            }
            other => return Err(format!("`{other}` is not an option; `--help` lists them")),
        }
        index += 1;
    }
    Ok(options)
}

/// Takes the value of `flag` and moves past it.
fn take_value(arguments: &[String], index: &mut usize, flag: &str) -> Result<String, String> {
    let next = *index + 1;
    let value = arguments
        .get(next)
        .ok_or_else(|| format!("`{flag}` takes a value"))?;
    if value.starts_with("--") {
        return Err(format!(
            "`{flag}` takes a value, and `{value}` is an option"
        ));
    }
    *index = next;
    Ok(value.clone())
}

/// Parses a whole number of at least one.
fn parse_positive(value: &str, flag: &str) -> Result<usize, String> {
    let count = parse_count(value, flag)?;
    if count == 0 {
        return Err(format!("`{flag}` takes at least one, not `{value}`"));
    }
    Ok(count)
}

/// Parses a whole number, zero included.
fn parse_count(value: &str, flag: &str) -> Result<usize, String> {
    value
        .parse()
        .map_err(|_| format!("`{flag}` takes a whole number, not `{value}`"))
}

/// Parses a CPU number, which is narrower than a whole number.
fn parse_cpu(value: &str, flag: &str) -> Result<u32, String> {
    value
        .parse()
        .map_err(|_| format!("`{flag}` takes a CPU number, not `{value}`"))
}

/// The corpus scripts the options select, in the order they name them.
fn select_corpora(names: &[String]) -> Result<Vec<&'static Corpus>, String> {
    if names.is_empty() {
        return Ok(CORPUS.iter().collect());
    }
    let mut selected: Vec<&'static Corpus> = Vec::with_capacity(names.len());
    for name in names {
        if selected.iter().any(|chosen| chosen.name == name.as_str()) {
            continue;
        }
        let item = CORPUS
            .iter()
            .find(|item| item.name == name.as_str())
            .ok_or_else(|| format!("`{name}` is not a corpus script; `--list` names them"))?;
        selected.push(item);
    }
    Ok(selected)
}

/// One script file the command line named.
struct Script {
    /// The name the table and the JSON report: the path as it was given.
    name: String,
    /// The text both executors compile and run.
    source: String,
}

/// Reads every script file before the first measurement, so a missing file
/// fails the run before it spends time on the corpus.
fn load_scripts(paths: &[PathBuf]) -> Result<Vec<Script>, String> {
    let mut scripts = Vec::with_capacity(paths.len());
    for path in paths {
        let source = std::fs::read_to_string(path)
            .map_err(|error| format!("cannot read `{}`: {error}", path.display()))?;
        scripts.push(Script {
            name: path.display().to_string(),
            source,
        });
    }
    Ok(scripts)
}

/// One side's measurement of one pass: the nanoseconds it took and the number
/// the script answered.
struct Sample {
    /// The nanoseconds the call took.
    ns: f64,
    /// The number the script answered.
    answer: f64,
}

/// Whether the two sides of a row did the same work.
enum Answers {
    /// Both sides answered the same number.
    Same,
    /// The two sides answered different numbers; the row's ratio measures two
    /// different scripts.
    Differ {
        /// The number the vendored side answered.
        cpp: f64,
        /// The number the Rust side answered.
        rust: f64,
    },
}

impl Answers {
    /// Whether the two sides did different work.
    fn differs(&self) -> bool {
        matches!(self, Self::Differ { .. })
    }
}

impl fmt::Display for Answers {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Same => formatter.write_str("same"),
            Self::Differ { cpp, rust } => {
                write!(formatter, "DIFFER rust {rust}, vendored {cpp}")
            }
        }
    }
}

/// One row of the table and of the JSON record.
struct Row {
    /// The script's name.
    name: String,
    /// `corpus` or `script`.
    kind: &'static str,
    /// The loop iterations one measured pass covers.
    iterations: u64,
    /// The Rust executor's reported nanoseconds per pass.
    rust_ns: f64,
    /// The vendored executor's reported nanoseconds per pass.
    cpp_ns: f64,
    /// Every measured pass of the Rust executor, in the order it was taken.
    rust_runs: Vec<f64>,
    /// Every measured pass of the vendored executor, in the order it was taken.
    cpp_runs: Vec<f64>,
    /// Whether the two sides answered the same number.
    answers: Answers,
}

/// Measures one script and answers its row.
fn measure(
    name: &str,
    kind: &'static str,
    iterations: u64,
    source: &str,
    options: &Options,
) -> Result<Row, String> {
    for _ in 0..options.warmup {
        if options.side != Side::Cpp {
            rust_pass(source)?;
        }
        if options.side != Side::Rust {
            cpp_pass(source)?;
        }
    }
    let mut rust_runs = Vec::with_capacity(options.runs);
    let mut cpp_runs = Vec::with_capacity(options.runs);
    let mut rust_answer = 0.0;
    let mut cpp_answer = 0.0;
    for _ in 0..options.runs {
        if options.side != Side::Cpp {
            let rust = rust_pass(source)?;
            rust_runs.push(rust.ns);
            rust_answer = rust.answer;
        }
        if options.side != Side::Rust {
            let cpp = cpp_pass(source)?;
            cpp_runs.push(cpp.ns);
            cpp_answer = cpp.answer;
        }
    }
    let answers = if options.side != Side::Both || rust_answer == cpp_answer {
        Answers::Same
    } else {
        Answers::Differ {
            cpp: cpp_answer,
            rust: rust_answer,
        }
    };
    Ok(Row {
        name: name.to_owned(),
        kind,
        iterations,
        rust_ns: aggregate(&rust_runs, options.aggregate),
        cpp_ns: aggregate(&cpp_runs, options.aggregate),
        rust_runs,
        cpp_runs,
        answers,
    })
}

/// The one number a side's measured passes are reported as.
fn aggregate(runs: &[f64], mode: Aggregate) -> f64 {
    match mode {
        Aggregate::Min => runs.iter().copied().fold(f64::INFINITY, f64::min),
        Aggregate::Median => {
            let mut sorted = runs.to_vec();
            sorted.sort_by(f64::total_cmp);
            let middle = sorted.len() / 2;
            if sorted.len().is_multiple_of(2) {
                (sorted[middle - 1] + sorted[middle]) / 2.0
            } else {
                sorted[middle]
            }
        }
    }
}

/// One call of the Rust executor's entry, timed.
///
/// The engine, the script's top level and the member read run outside the
/// clock, so the pass measures the call alone and starts from the state the
/// script declares.
fn rust_pass(source: &str) -> Result<Sample, String> {
    let core = EngineCore::new();
    core.run(source, BLOCK)
        .map_err(|error| format!("the Rust executor did not run the script: {error}"))?;
    let function = rust_target(&core)?;
    let started = Instant::now();
    let answer = core
        .call_value(function, &[])
        .map_err(|error| format!("the Rust executor did not call `{TARGET}`: {error}"))?;
    let ns = started.elapsed().as_secs_f64() * 1e9;
    Ok(Sample {
        ns,
        answer: rust_number(&answer)?,
    })
}

/// One call of the vendored executor's entry, timed.
///
/// The engine, the script's top level and the member read run outside the
/// clock, so the pass measures the call alone and starts from the state the
/// script declares.
fn cpp_pass(source: &str) -> Result<Sample, String> {
    let engine = Tjs2Engine::new().map_err(|error| format!("no vendored engine: {error}"))?;
    engine
        .exec_script_cpp(source, BLOCK)
        .map_err(|error| format!("the vendored executor did not run the script: {error}"))?;
    let function = cpp_target(&engine)?;
    let started = Instant::now();
    let answer = engine
        .call_detached(&function, &[])
        .map_err(|error| format!("the vendored executor did not call `{TARGET}`: {error}"))?;
    let ns = started.elapsed().as_secs_f64() * 1e9;
    Ok(Sample {
        ns,
        answer: cpp_number(&answer)?,
    })
}

/// The function the vendored engine's global holds under `TARGET`, retained so
/// the measured call needs no member lookup.
fn cpp_target(engine: &Tjs2Engine) -> Result<tjs::DetachedValue, String> {
    let global = engine
        .global_object()
        .map_err(|error| format!("no vendored global object: {error}"))?;
    match engine
        .member_read(global.raw_id(), TARGET)
        .map_err(|error| format!("the vendored global was not read: {error}"))?
    {
        MemberRead::Object(function) => Ok(function),
        other => Err(format!(
            "the script declares no `{TARGET}` function: the global member is {other:?}"
        )),
    }
}

/// The function the Rust engine's global holds under `TARGET`, retained so the
/// measured call needs no member lookup.
fn rust_target(core: &EngineCore) -> Result<RetainedId, String> {
    let global = core.global_object();
    match core
        .member_read(global, &TjsString::from(TARGET))
        .map_err(|error| format!("the Rust global was not read: {error}"))?
    {
        Some(function) => Ok(core.retain(function)),
        None => Err(format!(
            "the script declares no `{TARGET}` function: the global holds no such member"
        )),
    }
}

/// The number the vendored side answered.
fn cpp_number(value: &TjsValue) -> Result<f64, String> {
    match value {
        TjsValue::Integer(number) => Ok(*number as f64),
        TjsValue::Real(number) => Ok(*number),
        other => Err(format!(
            "`{TARGET}` must answer a number on both sides, and the vendored side answered \
             {other:?}"
        )),
    }
}

/// The number the Rust side answered.
fn rust_number(value: &Variant) -> Result<f64, String> {
    match value {
        Variant::Integer(number) => Ok(*number as f64),
        Variant::Real(number) => Ok(*number),
        other => Err(format!(
            "`{TARGET}` must answer a number on both sides, and the Rust side answered {other:?}"
        )),
    }
}

/// The machine the run was taken on, and when.
struct Environment {
    /// The `/proc/cpuinfo` model name.
    cpu: Option<String>,
    /// The scaling governor of the CPU the run is on, when the host has one.
    governor: Option<String>,
    /// The one-minute load average when the run started.
    loadavg: Option<f64>,
    /// The short commit the harness was built from.
    commit: Option<String>,
    /// The compiler's version.
    rustc: Option<String>,
    /// The start time, ISO-8601 in UTC.
    date: String,
}

/// Reads the environment block.
fn environment(pin: Option<u32>) -> Result<Environment, String> {
    Ok(Environment {
        cpu: cpu_model()?,
        governor: governor(pin)?,
        loadavg: load_average()?.map(|(one, _, _)| one),
        commit: git_commit(),
        rustc: rustc_version(),
        date: iso8601(SystemTime::now())?,
    })
}

/// The `model name` of the first processor in `/proc/cpuinfo`.
fn cpu_model() -> Result<Option<String>, String> {
    let text = std::fs::read_to_string("/proc/cpuinfo")
        .map_err(|error| format!("cannot read /proc/cpuinfo: {error}"))?;
    Ok(text.lines().find_map(|line| {
        line.strip_prefix("model name")
            .and_then(|rest| rest.split_once(':'))
            .map(|(_, name)| name.trim().to_owned())
    }))
}

/// The scaling governor of the CPU the run is on.
fn governor(pin: Option<u32>) -> Result<Option<String>, String> {
    let path = match pin {
        Some(cpu) => format!("/sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_governor"),
        None => "/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor".to_owned(),
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(Some(text.trim().to_owned())),
        // a host with no scaling governor exposes no such file, and then there
        // is no governor to report
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("cannot read {path}: {error}")),
    }
}

/// The short commit the harness was built from, when it was built in a checkout.
fn git_commit() -> Option<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent()?.parent()?;
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let text = text.trim();
    if text.is_empty() {
        None
    } else {
        Some(text.to_owned())
    }
}

/// The compiler that built the harness.
fn rustc_version() -> Option<String> {
    let output = Command::new("rustc").arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    text.split_whitespace().nth(1).map(str::to_owned)
}

/// Formats a time as ISO-8601 in UTC.
fn iso8601(time: SystemTime) -> Result<String, String> {
    let since = time
        .duration_since(UNIX_EPOCH)
        .map_err(|error| format!("the clock is before 1970: {error}"))?;
    let seconds = since.as_secs();
    let days = seconds / SECONDS_PER_DAY;
    let rest = seconds % SECONDS_PER_DAY;
    let (year, month, day) =
        civil_from_days(days).ok_or_else(|| "the clock is out of range".to_owned())?;
    let hour = rest / 3600;
    let minute = rest % 3600 / 60;
    let second = rest % 60;
    Ok(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
    ))
}

/// The calendar date of a day count since 1970-01-01, in the proleptic
/// Gregorian calendar.
fn civil_from_days(days: u64) -> Option<(u64, u64, u64)> {
    let shifted = days.checked_add(719_468)?;
    let era = shifted / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_position = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_position + 2) / 5 + 1;
    let month = if month_position < 10 {
        month_position + 3
    } else {
        month_position - 9
    };
    let year = if month <= 2 { year + 1 } else { year };
    Some((year, month, day))
}

/// The machine's load average, as the kernel reports it.
///
/// The load is what says whether a number is a measurement: a number taken
/// while the machine was busy is a report of the machine. A host without the
/// file has no load to report, and that is not a failure.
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
        Err(error) => eprintln!("bench: the load average {when}: {error}"),
    }
}

/// Re-runs the harness under `taskset` and checks the pin took.
///
/// The re-run is guarded by [`PIN_GUARD`], so the second process does the work
/// instead of re-running again. A host without `taskset` answers with the exact
/// command to run by hand.
fn apply_pin(cpu: u32, arguments: &[String]) -> Result<(), String> {
    match guard_cpu()? {
        Some(pinned) if pinned == cpu => return verify_affinity(cpu),
        Some(pinned) => {
            return Err(format!(
                "`--pin {cpu}` disagrees with the re-run guard, which names CPU {pinned}"
            ));
        }
        None => {}
    }
    let executable = std::env::current_exe()
        .map_err(|error| format!("cannot name the harness binary: {error}"))?;
    println!("# pinning to CPU {cpu}: re-running under `taskset -c {cpu}`");
    let error = Command::new("taskset")
        .arg("-c")
        .arg(cpu.to_string())
        .arg(&executable)
        .args(arguments)
        .env(PIN_GUARD, cpu.to_string())
        .exec();
    Err(format!(
        "cannot re-run through `taskset -c {cpu}`: {error}\nrun it by hand: taskset -c {cpu} {} {}",
        executable.display(),
        arguments.join(" ")
    ))
}

/// The CPU the re-run guard names, when this process is that re-run.
///
/// A guard that is set to something other than a CPU number is an environment
/// the harness was not given by itself, and it says so instead of pinning to
/// nothing.
fn guard_cpu() -> Result<Option<u32>, String> {
    match std::env::var(PIN_GUARD) {
        Ok(value) => value
            .trim()
            .parse::<u32>()
            .map(Some)
            .map_err(|_| format!("{PIN_GUARD} is set to `{value}`, which is not a CPU number")),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!("{PIN_GUARD} is not a CPU number")),
    }
}

/// Checks that the kernel restricts the process to `cpu`, so a pinned run is
/// never reported as one when it is not.
fn verify_affinity(cpu: u32) -> Result<(), String> {
    let status = std::fs::read_to_string("/proc/self/status")
        .map_err(|error| format!("cannot read /proc/self/status: {error}"))?;
    let allowed = status
        .lines()
        .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))
        .map(str::trim)
        .ok_or_else(|| "/proc/self/status names no CPU list".to_owned())?;
    let wanted = cpu.to_string();
    if allowed == wanted {
        println!("# pinned to CPU {allowed}");
        Ok(())
    } else {
        Err(format!(
            "`--pin {cpu}` did not take: the process may still run on CPUs {allowed}"
        ))
    }
}

/// Prints the run's protocol and machine before the table.
fn print_header(options: &Options, environment: &Environment) {
    let pin = match options.pin {
        Some(cpu) => format!("CPU {cpu}"),
        None => "none".to_owned(),
    };
    println!(
        "# the interpreter on both executors: one row per script, a measured pass is one call of `{TARGET}`"
    );
    println!(
        "# protocol: runs {}, warmup {}, aggregate {}, sides alternate rust then vendored, pin {pin}",
        options.runs,
        options.warmup,
        options.aggregate.as_str()
    );
    let cpu = or_unknown(environment.cpu.as_deref());
    let governor = or_unknown(environment.governor.as_deref());
    let commit = or_unknown(environment.commit.as_deref());
    let rustc = or_unknown(environment.rustc.as_deref());
    let date = &environment.date;
    println!("# machine: {cpu}");
    println!("# governor {governor}, rustc {rustc}, commit {commit}, started {date}");
}

/// Prints the table's column names.
fn print_table_header() {
    println!("        name    kind    iters         rust ns    vendored ns    ratio  answer");
}

/// A text the record has, or `unknown` when the host did not answer.
fn or_unknown(value: Option<&str>) -> String {
    match value {
        Some(text) => text.to_owned(),
        None => "unknown".to_owned(),
    }
}

/// Prints one row.
fn print_row(row: &Row) {
    println!(
        "{:>12}  {:>6}  {:>7}  {:>14.1}  {:>14.1}  {:>7}  {}",
        row.name,
        row.kind,
        row.iterations,
        row.rust_ns,
        row.cpp_ns,
        ratio_text(row.cpp_ns, row.rust_ns),
        row.answers,
    );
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
    ratio(cpp_ns, rust_ns).map_or("-".to_owned(), |value| format!("{value:.4}"))
}

/// A number as JSON writes it, `null` when it is not finite.
///
/// The shortest text that reads back as the same number, so the reported
/// aggregate is exactly the aggregate of the samples beside it.
fn json_number(value: f64) -> String {
    if value.is_finite() {
        format!("{value}")
    } else {
        "null".to_owned()
    }
}

/// An optional number as JSON writes it.
fn json_optional_number(value: Option<f64>) -> String {
    match value {
        Some(value) => json_number(value),
        None => "null".to_owned(),
    }
}

/// The ratio as JSON writes it: the division rounded to four places.
fn json_ratio(cpp_ns: f64, rust_ns: f64) -> String {
    match ratio(cpp_ns, rust_ns) {
        Some(value) => json_number((value * 10_000.0).round() / 10_000.0),
        None => "null".to_owned(),
    }
}

/// A text as a JSON string, escaped.
fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if control < '\u{20}' => {
                out.push_str(&format!("\\u{:04x}", control as u32));
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// An optional text as a JSON value.
fn json_optional_string(value: Option<&str>) -> String {
    match value {
        Some(value) => json_string(value),
        None => "null".to_owned(),
    }
}

/// The measured passes of one side as a JSON array.
fn json_samples(values: &[f64]) -> String {
    let parts: Vec<String> = values.iter().map(|value| json_number(*value)).collect();
    parts.join(", ")
}

/// Writes the JSON record.
fn write_json(
    path: &Path,
    options: &Options,
    environment: &Environment,
    rows: &[Row],
) -> Result<(), String> {
    let pin = match options.pin {
        Some(cpu) => cpu.to_string(),
        None => "null".to_owned(),
    };
    let mut out = String::new();
    out.push_str("{\n");
    out.push_str("  \"schema\": 1,\n");
    out.push_str(&format!(
        "  \"protocol\": {{ \"runs\": {}, \"warmup\": {}, \"pin\": {pin}, \"aggregate\": \"{}\" }},\n",
        options.runs,
        options.warmup,
        options.aggregate.as_str()
    ));
    out.push_str("  \"environment\": {\n");
    out.push_str(&format!(
        "    \"cpu\": {},\n",
        json_optional_string(environment.cpu.as_deref())
    ));
    out.push_str(&format!(
        "    \"governor\": {},\n",
        json_optional_string(environment.governor.as_deref())
    ));
    out.push_str(&format!(
        "    \"loadavg\": {},\n",
        json_optional_number(environment.loadavg)
    ));
    out.push_str(&format!(
        "    \"commit\": {},\n",
        json_optional_string(environment.commit.as_deref())
    ));
    out.push_str(&format!(
        "    \"rustc\": {},\n",
        json_optional_string(environment.rustc.as_deref())
    ));
    out.push_str(&format!(
        "    \"date\": {}\n",
        json_string(&environment.date)
    ));
    out.push_str("  },\n");
    out.push_str("  \"rows\": [\n");
    let written: Vec<String> = rows
        .iter()
        .map(|row| {
            format!(
                "    {{ \"name\": {}, \"kind\": {}, \"iterations\": {}, \"rust_ns\": {}, \
                 \"cpp_ns\": {}, \"ratio\": {},\n      \"runs\": {{ \"rust\": [{}], \
                 \"cpp\": [{}] }} }}",
                json_string(&row.name),
                json_string(row.kind),
                row.iterations,
                json_number(row.rust_ns),
                json_number(row.cpp_ns),
                json_ratio(row.cpp_ns, row.rust_ns),
                json_samples(&row.rust_runs),
                json_samples(&row.cpp_runs),
            )
        })
        .collect();
    out.push_str(&written.join(",\n"));
    out.push('\n');
    out.push_str("  ]\n");
    out.push_str("}\n");
    std::fs::write(path, out).map_err(|error| format!("cannot write `{}`: {error}", path.display()))
}

/// Writes one CSV line per row.
fn write_csv(path: &Path, rows: &[Row]) -> Result<(), String> {
    let mut out = String::from("name,kind,iterations,rust_ns,cpp_ns,ratio\n");
    for row in rows {
        let ratio =
            ratio(row.cpp_ns, row.rust_ns).map_or(String::new(), |value| format!("{value:.4}"));
        let name = csv_field(&row.name);
        let kind = row.kind;
        let iterations = row.iterations;
        let rust = format!("{:.1}", row.rust_ns);
        let cpp = format!("{:.1}", row.cpp_ns);
        out.push_str(&format!(
            "{name},{kind},{iterations},{rust},{cpp},{ratio}\n"
        ));
    }
    std::fs::write(path, out).map_err(|error| format!("cannot write `{}`: {error}", path.display()))
}

/// One CSV field, quoted when it needs to be.
fn csv_field(value: &str) -> String {
    if value.contains(',') || value.contains('"') || value.contains('\n') {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_owned()
    }
}
