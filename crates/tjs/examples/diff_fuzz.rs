//! A differential fuzzer over the two script executors.
//!
//! The corpus under `crates/tjs/tests/corpus` pins the behaviours a person
//! thought of. This example *generates* programs instead: each one is a few
//! statements that leave an answer in `out`, the same text runs through both
//! executors — the Rust executor and the compiled engine's own entry — and the
//! answers are compared. The answer machinery, the wrapping reporter and the
//! two sides of an execution are the matrix's: a case is written into a corpus
//! directory and the `script_matrix` example is run over it with `--json`, so an
//! answer here means exactly what the matrix means by one:
//! `ok|<typeof>|<text>` or `raise|<class>|<typeof message>|<message>`. A
//! divergence is therefore a difference in the value, in the value's kind, in
//! the raised class, or in the wording of the raised message.
//!
//! ```sh
//! cargo build -p tjs --examples
//! ./target/debug/examples/diff_fuzz --seed 1 --cases 3000
//! ./target/debug/examples/diff_fuzz --seed 1 --cases 3000 --json campaign.json
//! ./target/debug/examples/diff_fuzz --seed 1 --cases 3000 --show-script
//! ./target/debug/examples/diff_fuzz --replay 1:97:<generator-digest>
//! ./target/debug/examples/diff_fuzz --verbatim < program.tjs
//! ```
//!
//! The matrix example is found beside this binary, so a build of the examples
//! produces both. A missing matrix is an error at startup, never a campaign
//! that quietly agrees with itself.
//!
//! # Every case is its own process
//!
//! Neither executor survives every program: adding a byte string to text has
//! taken the compiled engine's process down, and a program that recurses
//! without a bound takes either one down with a stack overflow. So a case is
//! given to a child matrix process with a deadline. A child that outlives the
//! deadline is killed and becomes a hang finding; a child that dies becomes a
//! crash finding. The parent then keeps going, which is what makes a campaign
//! over thousands of programs possible.
//!
//! A crash is attributed by re-running the same case twice more, once with
//! `--side rust` and once with `--side engine`: the side whose process alone
//! dies is the side that died. When neither single side dies — because the
//! death needs both sides in one process — the crash is reported as
//! `unattributed` and named as such. A crash is never filed as a divergence.
//!
//! # Determinism
//!
//! A case is a pure function of `(seed, index, max-depth, generator)`. The
//! generator's stream is derived from the seed and the index alone — not from
//! a sequential state — so a replay rebuilds byte-identical program text, and
//! running a subset yields the same programs as running the whole campaign.
//! A digest of the generator's version marker, family list and value tables is
//! printed in the report and in the campaign summary line. `--replay` takes
//! that digest as its third field and refuses a finding recorded with a
//! different one; `--force-replay` is the explicit override. Every finding in
//! a JSON report also carries its exact program text, so a report is evidence
//! without a replay.
//!
//! `--json <path>` writes the report to that file; bare `--json` writes it to
//! standard output. `--show-script` prints each generated program with both
//! answers. `--summary-file <path>` appends one campaign summary line with a
//! single append write, so parallel campaigns cannot interleave their lines.
//! The only value in the harness that is not derived from the seed is the
//! temporary directory's name, which carries the process id; nothing a case
//! observes depends on it. There is no clock, no platform randomness, no
//! storage beyond that directory and no thread.
//!
//! # The grammar
//!
//! Programs are drawn from thirty families, one per seam the corpus cannot
//! reach by hand: mixed-type arithmetic, comparison in value and in branch
//! position, compound assignment to a member and to an index, dictionary and
//! array operations, an accessor pair, class inheritance with `super`, throw
//! and catch, the text members, the conversions, `incontextof` calls,
//! closures, an indirectly called method and index reads with odd keys. The
//! extension adds bounded control flow, switches, properties on a class and
//! on the plain object, deletion, the type operators, member chains, closures
//! across frames, native members called with wrong arity or type, dates built
//! from an explicit epoch, sort comparators of every answer kind and a catch
//! that reads `message` and `trace`. Expression operands are drawn from a
//! pool that mixes integers, reals, text, byte strings, `void`, `null`,
//! booleans and objects, so a family's operator meets whatever kinds the pool
//! hands it. `--show-script` prints the generated programs.
//!
//! Every scalar leaf is written as `w(<literal>)` with `function w(x) {
//! return x; }` at the top of the program: a literal is otherwise folded at
//! compile time and the instruction under test never runs.
//!
//! # A finding
//!
//! A finding names the seed and the index, both answers, and the smallest
//! program the failure still reproduces in (each removable line is tried). The
//! findings are grouped by a signature that normalises numbers, because one
//! cause usually shows up at many operands.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

/// The name of the matrix example this harness drives.
const MATRIX: &str = "script_matrix";

/// The helper that defeats the constant folder.
const HELPER: &str = "function w(x) { return x; }";

fn main() -> ExitCode {
    let options = match Options::parse() {
        Ok(options) => options,
        Err(message) => {
            report_error(&message);
            return ExitCode::FAILURE;
        }
    };
    match &options.mode {
        Mode::Campaign => campaign(&options),
        Mode::Replay(seed, index, digest) => replay(&options, *seed, *index, digest.clone()),
        Mode::Verbatim => verbatim(&options),
    }
}

// ---------------------------------------------------------------- the options

/// What the run is.
enum Mode {
    /// Generate and compare a campaign.
    Campaign,
    /// One case, generated from the seed, the index and a recorded generator
    /// digest, printed and compared.
    Replay(u64, u64, Option<String>),
    /// Read a program from standard input and compare it.
    Verbatim,
}

/// The command line.
struct Options {
    /// What the run is.
    mode: Mode,
    /// The campaign's seed.
    seed: u64,
    /// How many cases to generate.
    cases: u64,
    /// The deepest an expression may nest.
    max_depth: usize,
    /// How long one case may take before it is a hang.
    timeout: Duration,
    /// Write the campaign report as JSON; the empty path means standard output.
    json: bool,
    /// Where a JSON report goes when `--json` names a path.
    json_path: Option<PathBuf>,
    /// Print each generated script with its answers.
    show_script: bool,
    /// Append one atomic summary line to this file after a campaign.
    summary_file: Option<PathBuf>,
    /// Run a replay even without a matching generator digest.
    force_replay: bool,
    /// Print at most this many groups; zero prints all of them.
    limit: usize,
    /// Print this many extra samples per group.
    show: usize,
    /// Reduce a found program by dropping the lines it does not need.
    shrink: bool,
    /// Stop after this many hangs; zero never stops.
    hang_budget: usize,
    /// How many cases one matrix process runs.
    batch: usize,
    /// The matrix example, beside this binary.
    matrix: PathBuf,
}

impl Options {
    /// The default deadline for one case.
    const DEFAULT_TIMEOUT_MS: u64 = 20_000;

    /// Reads the arguments, refusing an unknown one rather than guessing.
    fn parse() -> Result<Self, String> {
        let mut options = Self {
            mode: Mode::Campaign,
            seed: 1,
            cases: 1_000,
            max_depth: 3,
            timeout: Duration::from_millis(Self::DEFAULT_TIMEOUT_MS),
            json: false,
            json_path: None,
            show_script: false,
            summary_file: None,
            force_replay: false,
            limit: 0,
            show: 2,
            shrink: true,
            hang_budget: 3,
            batch: 1,
            matrix: matrix_binary()?,
        };
        let raw: Vec<String> = std::env::args().skip(1).collect();
        let mut normalized: Vec<String> = Vec::with_capacity(raw.len());
        let mut at = 0;
        while at < raw.len() {
            if raw[at] == "--json" && at + 1 < raw.len() && !raw[at + 1].starts_with('-') {
                normalized.push(String::from("--json-path"));
                normalized.push(raw[at + 1].clone());
                at += 2;
            } else {
                normalized.push(raw[at].clone());
                at += 1;
            }
        }
        let mut arguments = normalized.into_iter();
        while let Some(argument) = arguments.next() {
            match argument.as_str() {
                "--seed" => options.seed = number(&mut arguments, "--seed")?,
                "--cases" => options.cases = number(&mut arguments, "--cases")?,
                "--max-depth" => {
                    let depth: u64 = number(&mut arguments, "--max-depth")?;
                    options.max_depth = match usize::try_from(depth) {
                        Ok(depth) => depth,
                        Err(_) => return Err(format!("--max-depth {depth} is out of range")),
                    };
                    if options.max_depth > 8 {
                        return Err(String::from("--max-depth takes at most 8"));
                    }
                }
                "--timeout-ms" => {
                    let ms: u64 = number(&mut arguments, "--timeout-ms")?;
                    if ms == 0 {
                        return Err(String::from("--timeout-ms needs a positive deadline"));
                    }
                    options.timeout = Duration::from_millis(ms);
                }
                "--hang-budget" => {
                    let budget: u64 = number(&mut arguments, "--hang-budget")?;
                    options.hang_budget = match usize::try_from(budget) {
                        Ok(budget) => budget,
                        Err(_) => return Err(format!("--hang-budget {budget} is out of range")),
                    };
                }
                "--limit" => {
                    let limit: u64 = number(&mut arguments, "--limit")?;
                    options.limit = match usize::try_from(limit) {
                        Ok(limit) => limit,
                        Err(_) => return Err(format!("--limit {limit} is out of range")),
                    };
                }
                "--show" => {
                    let show: u64 = number(&mut arguments, "--show")?;
                    options.show = match usize::try_from(show) {
                        Ok(show) => show,
                        Err(_) => return Err(format!("--show {show} is out of range")),
                    };
                }
                "--batch" => {
                    let batch: u64 = number(&mut arguments, "--batch")?;
                    if batch == 0 {
                        return Err(String::from("--batch needs a positive count"));
                    }
                    options.batch = match usize::try_from(batch) {
                        Ok(batch) => batch,
                        Err(_) => return Err(format!("--batch {batch} is out of range")),
                    };
                }
                "--replay" => match arguments.next() {
                    Some(value) => {
                        let (seed, index, digest) = replay_spec(&value)?;
                        options.mode = Mode::Replay(seed, index, digest);
                    }
                    None => {
                        return Err(String::from(
                            "--replay needs <seed>:<index>:<generator-digest>",
                        ));
                    }
                },
                "--verbatim" => options.mode = Mode::Verbatim,
                "--no-shrink" => options.shrink = false,
                "--json" => options.json = true,
                "--json-path" => {
                    options.json = true;
                    options.json_path = Some(path_argument(&mut arguments, "--json")?);
                }
                "--show-script" => options.show_script = true,
                "--summary-file" => {
                    options.summary_file = Some(path_argument(&mut arguments, "--summary-file")?);
                }
                "--force-replay" => options.force_replay = true,
                "--help" | "-h" => {
                    println!(
                        "diff_fuzz [--seed N] [--cases N] [--max-depth N] [--timeout-ms N] \
                         [--hang-budget N] [--limit N] [--show N] [--batch N] [--no-shrink] \
                         [--json [<path>]] [--show-script] [--summary-file <path>] \
                         [--replay <seed>:<index>:<generator-digest>] [--force-replay] \
                         [--verbatim]"
                    );
                    std::process::exit(0);
                }
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        Ok(options)
    }
}

/// Reads one unsigned argument.
fn number(arguments: &mut impl Iterator<Item = String>, flag: &str) -> Result<u64, String> {
    let value = match arguments.next() {
        Some(value) => value,
        None => return Err(format!("{flag} needs a number")),
    };
    value
        .parse::<u64>()
        .map_err(|error| format!("{flag} {value:?} is not a number: {error}"))
}

/// Reads one path argument.
fn path_argument(
    arguments: &mut impl Iterator<Item = String>,
    flag: &str,
) -> Result<PathBuf, String> {
    match arguments.next() {
        Some(value) => Ok(PathBuf::from(value)),
        None => Err(format!("{flag} needs a path")),
    }
}

/// Reads `<seed>:<index>:<generator-digest>`.
fn replay_spec(value: &str) -> Result<(u64, u64, Option<String>), String> {
    let mut parts = value.split(':');
    let seed = match parts.next() {
        Some(seed) => seed
            .parse::<u64>()
            .map_err(|error| format!("--replay seed {seed:?}: {error}"))?,
        None => return Err(String::from("--replay needs a seed")),
    };
    let index = match parts.next() {
        Some(index) => index
            .parse::<u64>()
            .map_err(|error| format!("--replay index {index:?}: {error}"))?,
        None => return Err(String::from("--replay needs an index")),
    };
    let digest = match parts.next() {
        Some(digest) if !digest.is_empty() => Some(digest.to_owned()),
        Some(_) => return Err(String::from("--replay needs a non-empty generator digest")),
        None => None,
    };
    if parts.next().is_some() {
        return Err(format!("--replay {value:?} has too many fields"));
    }
    Ok((seed, index, digest))
}

/// The matrix example, which sits beside this binary.
///
/// A campaign is nothing but the matrix's answers, so a missing matrix is an
/// error at startup: a harness that cannot ask the question must not report
/// that every program agreed.
fn matrix_binary() -> Result<PathBuf, String> {
    let exe =
        std::env::current_exe().map_err(|error| format!("this binary has no path: {error}"))?;
    let directory = exe
        .parent()
        .ok_or_else(|| format!("{} has no directory", exe.display()))?;
    let matrix = directory.join(MATRIX);
    if !matrix.is_file() {
        return Err(format!(
            "the matrix example is missing at {}; build both with `cargo build -p tjs --examples`",
            matrix.display()
        ));
    }
    Ok(matrix)
}

// ----------------------------------------------------------------- the corpus

/// The directory one case is written into.
///
/// It is emptied before every case, so a child that dies cannot leave a
/// program behind for the next case to run alongside its own.
struct Corpus {
    /// The directory the matrix is pointed at.
    dir: PathBuf,
}

impl Corpus {
    /// A directory under the temporary directory, named for this process.
    fn new() -> Result<Self, String> {
        let dir = std::env::temp_dir().join(format!("diff_fuzz-{}", std::process::id()));
        Ok(Self { dir })
    }

    /// Writes one program as the corpus's only case.
    ///
    /// The family becomes the area, so the matrix's own report groups the case
    /// the way this harness does.
    fn put(&self, area: &str, index: u64, body: &str) -> Result<(), String> {
        self.clear()?;
        let directory = self.dir.join(area);
        std::fs::create_dir_all(&directory)
            .map_err(|error| format!("{} does not create: {error}", directory.display()))?;
        let path = directory.join(format!("case-{index}.tjs"));
        std::fs::write(&path, body)
            .map_err(|error| format!("{} is not writable: {error}", path.display()))
    }

    /// Writes several programs as the corpus's cases.
    fn put_many(&self, cases: &[(u64, &'static str, String)]) -> Result<(), String> {
        self.clear()?;
        for (index, area, body) in cases {
            let directory = self.dir.join(area);
            std::fs::create_dir_all(&directory)
                .map_err(|error| format!("{} does not create: {error}", directory.display()))?;
            let path = directory.join(format!("case-{index}.tjs"));
            std::fs::write(&path, body)
                .map_err(|error| format!("{} is not writable: {error}", path.display()))?;
        }
        Ok(())
    }

    /// Empties the directory.
    fn clear(&self) -> Result<(), String> {
        match std::fs::remove_dir_all(&self.dir) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("{} is not removable: {error}", self.dir.display())),
        }
    }
}

// ------------------------------------------------------------- the matrix run

/// Which executor a matrix run asks for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    /// Both sides, which is the comparison.
    Both,
    /// The Rust executor only.
    Rust,
    /// The compiled engine only.
    Compiled,
}

impl Side {
    /// The word the matrix's `--side` takes.
    fn word(self) -> &'static str {
        match self {
            Side::Both => "both",
            Side::Rust => "rust",
            Side::Compiled => "engine",
        }
    }
}

/// What one run of the matrix came to.
enum MatrixRun {
    /// The cases' names and their two answers, as the matrix words them.
    Answered {
        /// The case name, the Rust executor's answer line and the compiled
        /// engine's answer line.
        cases: Vec<(String, String, String)>,
    },
    /// The matrix process ended without an answer.
    Died {
        /// The signal or status, in the form a report prints.
        signal: String,
        /// How it ended, with the first line of its diagnostics.
        detail: String,
    },
    /// The matrix wrote something this harness cannot read.
    Unreadable {
        /// Why it is unreadable.
        detail: String,
    },
    /// The matrix outlived the deadline.
    Hung {
        /// How long it was given.
        detail: String,
    },
}

/// Runs the matrix over the corpus directory and reads its answers.
fn drive(matrix: &Path, corpus: &Path, side: Side, timeout: Duration) -> MatrixRun {
    let mut command = Command::new(matrix);
    command
        .arg("--corpus")
        .arg(corpus)
        .arg("--json")
        .arg("--side")
        .arg(side.word())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return MatrixRun::Died {
                signal: String::from("!"),
                detail: format!("{} does not start: {error}", matrix.display()),
            };
        }
    };
    let mut stdout_pipe = match child.stdout.take() {
        Some(pipe) => pipe,
        None => {
            return MatrixRun::Unreadable {
                detail: String::from("the matrix has no answers pipe"),
            };
        }
    };
    let mut stderr_pipe = match child.stderr.take() {
        Some(pipe) => pipe,
        None => {
            return MatrixRun::Unreadable {
                detail: String::from("the matrix has no diagnostics pipe"),
            };
        }
    };
    let stdout_reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        let result = stdout_pipe.read_to_end(&mut out);
        (result, out)
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        let result = stderr_pipe.read_to_end(&mut out);
        (result, out)
    });
    let deadline = Instant::now() + timeout;
    let mut hung = false;
    loop {
        match child.try_wait() {
            Ok(Some(_status)) => break,
            Ok(None) => {}
            Err(error) => {
                return MatrixRun::Unreadable {
                    detail: format!("cannot watch the matrix: {error}"),
                };
            }
        }
        if Instant::now() >= deadline {
            hung = true;
            if let Err(error) = child.kill() {
                return MatrixRun::Unreadable {
                    detail: format!("cannot kill the matrix: {error}"),
                };
            }
            break;
        }
        // There is no blocking wait with a deadline in the standard library, so
        // the wait is a short poll; the deadline is the only clock here.
        std::thread::sleep(Duration::from_millis(2));
    }
    if hung {
        if let Err(error) = child.wait() {
            return MatrixRun::Unreadable {
                detail: format!("cannot wait for the matrix: {error}"),
            };
        }
        if stdout_reader.join().is_err() || stderr_reader.join().is_err() {
            return MatrixRun::Unreadable {
                detail: String::from("the matrix's reader stopped unexpectedly"),
            };
        }
        return MatrixRun::Hung {
            detail: format!("no answer within {} ms", timeout.as_millis()),
        };
    }
    let status = match child.wait() {
        Ok(status) => status,
        Err(error) => {
            return MatrixRun::Unreadable {
                detail: format!("cannot wait for the matrix: {error}"),
            };
        }
    };
    let (out_result, out) = match stdout_reader.join() {
        Ok(result) => result,
        Err(error) => {
            return MatrixRun::Unreadable {
                detail: format!("the matrix's answers reader stopped unexpectedly: {error:?}"),
            };
        }
    };
    if let Err(error) = out_result {
        return MatrixRun::Unreadable {
            detail: format!("cannot read the matrix's answers: {error}"),
        };
    }
    let (diagnostics_result, diagnostics) = match stderr_reader.join() {
        Ok(result) => result,
        Err(error) => {
            return MatrixRun::Unreadable {
                detail: format!("the matrix's diagnostics reader stopped unexpectedly: {error:?}"),
            };
        }
    };
    if let Err(error) = diagnostics_result {
        return MatrixRun::Unreadable {
            detail: format!("cannot read the matrix's diagnostics: {error}"),
        };
    }
    let stdout = String::from_utf8_lossy(&out).into_owned();
    let stderr = String::from_utf8_lossy(&diagnostics).into_owned();
    match read_answers_all(&stdout) {
        Ok(cases) => MatrixRun::Answered { cases },
        Err(error) => {
            if !stdout.contains('{') {
                let signal = signal_of(&status);
                MatrixRun::Died {
                    signal: if signal.is_empty() {
                        format!(" ({status})")
                    } else {
                        signal
                    },
                    detail: {
                        let first = first_line(&stderr);
                        if first.is_empty() {
                            format!("{status}")
                        } else {
                            format!("{status}: {first}")
                        }
                    },
                }
            } else {
                MatrixRun::Unreadable {
                    detail: format!("{error}; the matrix wrote {}", truncate(&stdout, 200)),
                }
            }
        }
    }
}

/// The signal a status carries, as text a report can read.
fn signal_of(status: &std::process::ExitStatus) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return format!("(signal {signal})");
        }
    }
    String::new()
}

/// The first non-empty line of some diagnostics.
fn first_line(text: &str) -> String {
    match text.lines().map(str::trim).find(|line| !line.is_empty()) {
        Some(line) => truncate(line, 160),
        None => String::new(),
    }
}

/// Writes a startup or teardown diagnostic to the standard error stream.
fn report_error(message: &str) {
    use std::io::Write as _;
    if let Err(error) = writeln!(std::io::stderr().lock(), "diff_fuzz: {message}") {
        println!("diff_fuzz: {message} (stderr: {error})");
    }
}

/// `text` cut to `limit` characters.
fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(limit).collect();
    cut.push('…');
    cut
}

/// Reads the two answer lines out of a matrix report.
fn read_answers_all(stdout: &str) -> Result<Vec<(String, String, String)>, String> {
    let trimmed = stdout.trim();
    let report = match Json::parse(trimmed) {
        Ok(report) => report,
        Err(first) => {
            // A diagnostic line ahead of the report is not an answer, so the
            // report is looked for line by line before the output is refused.
            let mut found = None;
            for line in trimmed.lines() {
                if let Ok(report) = Json::parse(line.trim()) {
                    found = Some(report);
                    break;
                }
            }
            match found {
                Some(report) => report,
                None => return Err(format!("the matrix's report does not parse: {first}")),
            }
        }
    };
    let cases = report
        .field("cases")
        .and_then(Json::list)
        .ok_or_else(|| String::from("the matrix's report has no cases"))?;
    if cases.is_empty() {
        return Err(String::from("the matrix's report holds no case"));
    }
    let mut answers = Vec::with_capacity(cases.len());
    for case in cases {
        let name = case
            .field("name")
            .and_then(Json::text)
            .ok_or_else(|| String::from("the matrix's report case has no name"))?
            .to_owned();
        let rust = case
            .field("rust")
            .and_then(answer_line)
            .ok_or_else(|| String::from("the matrix's report has no Rust answer"))?;
        let engine = case
            .field("engine")
            .and_then(answer_line)
            .ok_or_else(|| String::from("the matrix's report has no engine answer"))?;
        answers.push((name, rust, engine));
    }
    Ok(answers)
}

/// One answer of a matrix report, as the text the matrix words it by.
fn answer_line(answer: &Json) -> Option<String> {
    let outcome = answer.field("outcome")?.text()?;
    match outcome {
        "ok" => Some(format!(
            "ok|{}|{}",
            answer.field("kind")?.text()?,
            answer.field("text")?.text()?
        )),
        "raise" => Some(format!(
            "raise|{}|{}|{}",
            answer.field("class")?.text()?,
            answer.field("message_kind")?.text()?,
            answer.field("message")?.text()?
        )),
        "noanswer" => answer
            .field("reason")
            .and_then(Json::text)
            .map(|reason| format!("noanswer|{reason}")),
        _ => None,
    }
}

// -------------------------------------------------------------------- the JSON

/// The part of JSON a matrix report uses.
enum Json {
    /// `null`
    Null,
    /// `true` or `false`, whose value this harness never reads.
    Bool,
    /// A number, whose value this harness never reads.
    Number,
    /// A string with its escapes resolved.
    Text(String),
    /// An array.
    List(Vec<Json>),
    /// An object, in the order its members were written.
    Object(Vec<(String, Json)>),
}

impl Json {
    /// Reads one JSON value, refusing anything after it.
    fn parse(text: &str) -> Result<Self, String> {
        let mut parser = Parser {
            bytes: text.as_bytes(),
            at: 0,
        };
        let value = parser.value()?;
        parser.space();
        if parser.at != parser.bytes.len() {
            return Err(format!("trailing text at byte {}", parser.at));
        }
        Ok(value)
    }

    /// The member `name`, when this is an object that has one.
    fn field(&self, name: &str) -> Option<&Self> {
        match self {
            Json::Object(members) => members
                .iter()
                .find(|(key, _value)| key == name)
                .map(|(_key, value)| value),
            _ => None,
        }
    }

    /// The array this is, when it is one.
    fn list(&self) -> Option<&[Self]> {
        match self {
            Json::List(items) => Some(items),
            _ => None,
        }
    }

    /// The text this is, when it is one.
    fn text(&self) -> Option<&str> {
        match self {
            Json::Text(text) => Some(text),
            _ => None,
        }
    }
}

/// A cursor over the bytes of one JSON value.
struct Parser<'a> {
    /// The whole text.
    bytes: &'a [u8],
    /// Where the cursor is.
    at: usize,
}

impl Parser<'_> {
    /// Skips the whitespace between two tokens.
    fn space(&mut self) {
        while self.at < self.bytes.len()
            && matches!(self.bytes[self.at], b' ' | b'\t' | b'\n' | b'\r')
        {
            self.at += 1;
        }
    }

    /// The byte the cursor is on, if any.
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    /// Reads one value.
    fn value(&mut self) -> Result<Json, String> {
        self.space();
        match self.peek() {
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => Ok(Json::Text(self.string()?)),
            Some(b't') => self.literal("true", Json::Bool),
            Some(b'f') => self.literal("false", Json::Bool),
            Some(b'n') => self.literal("null", Json::Null),
            Some(byte) if byte == b'-' || byte.is_ascii_digit() => self.number(),
            Some(byte) => Err(format!(
                "unexpected {:?} at byte {}",
                char::from(byte),
                self.at
            )),
            None => Err(String::from("the text ends where a value was expected")),
        }
    }

    /// Reads a fixed word.
    fn literal(&mut self, word: &str, value: Json) -> Result<Json, String> {
        if self.bytes[self.at..].starts_with(word.as_bytes()) {
            self.at += word.len();
            return Ok(value);
        }
        Err(format!("{} is not {word}", self.at))
    }

    /// Reads an object.
    fn object(&mut self) -> Result<Json, String> {
        self.at += 1;
        let mut members = Vec::new();
        self.space();
        if self.peek() == Some(b'}') {
            self.at += 1;
            return Ok(Json::Object(members));
        }
        loop {
            self.space();
            if self.peek() != Some(b'"') {
                return Err(format!("a member name was expected at byte {}", self.at));
            }
            let name = self.string()?;
            self.space();
            if self.peek() != Some(b':') {
                return Err(format!("`:` was expected at byte {}", self.at));
            }
            self.at += 1;
            let value = self.value()?;
            members.push((name, value));
            self.space();
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b'}') => {
                    self.at += 1;
                    return Ok(Json::Object(members));
                }
                _ => return Err(format!("`,` or `}}` was expected at byte {}", self.at)),
            }
        }
    }

    /// Reads an array.
    fn array(&mut self) -> Result<Json, String> {
        self.at += 1;
        let mut items = Vec::new();
        self.space();
        if self.peek() == Some(b']') {
            self.at += 1;
            return Ok(Json::List(items));
        }
        loop {
            items.push(self.value()?);
            self.space();
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b']') => {
                    self.at += 1;
                    return Ok(Json::List(items));
                }
                _ => return Err(format!("`,` or `]` was expected at byte {}", self.at)),
            }
        }
    }

    /// Reads a string with its escapes resolved.
    fn string(&mut self) -> Result<String, String> {
        self.at += 1;
        let mut text = String::new();
        loop {
            let Some(byte) = self.peek() else {
                return Err(String::from("the text ends inside a string"));
            };
            match byte {
                b'"' => {
                    self.at += 1;
                    return Ok(text);
                }
                b'\\' => {
                    self.at += 1;
                    let Some(escape) = self.peek() else {
                        return Err(String::from("the text ends inside an escape"));
                    };
                    self.at += 1;
                    match escape {
                        b'"' => text.push('"'),
                        b'\\' => text.push('\\'),
                        b'/' => text.push('/'),
                        b'b' => text.push('\u{8}'),
                        b'f' => text.push('\u{c}'),
                        b'n' => text.push('\n'),
                        b'r' => text.push('\r'),
                        b't' => text.push('\t'),
                        b'u' => {
                            let digits = self
                                .bytes
                                .get(self.at..self.at + 4)
                                .ok_or_else(|| String::from("the text ends inside a \\u escape"))?;
                            let digits = std::str::from_utf8(digits)
                                .map_err(|error| format!("a \\u escape is not text: {error}"))?;
                            let code = u32::from_str_radix(digits, 16).map_err(|error| {
                                format!("{digits:?} is not a \\u escape: {error}")
                            })?;
                            self.at += 4;
                            let character = char::from_u32(code)
                                .ok_or_else(|| format!("{code:04x} is not a character"))?;
                            text.push(character);
                        }
                        other => {
                            return Err(format!(
                                "\\{} is not a JSON escape at byte {}",
                                char::from(other),
                                self.at
                            ));
                        }
                    }
                }
                _ => {
                    // A byte of a UTF-8 sequence is copied through; the slice
                    // boundaries only move on an ASCII byte, so `rest` is text.
                    let rest = std::str::from_utf8(&self.bytes[self.at..])
                        .map_err(|error| format!("the report is not text: {error}"))?;
                    let character = rest
                        .chars()
                        .next()
                        .ok_or_else(|| String::from("the text ends inside a string"))?;
                    text.push(character);
                    self.at += character.len_utf8();
                }
            }
        }
    }

    /// Reads a number.
    fn number(&mut self) -> Result<Json, String> {
        let start = self.at;
        while let Some(byte) = self.peek() {
            if byte.is_ascii_digit() || matches!(byte, b'-' | b'+' | b'.' | b'e' | b'E') {
                self.at += 1;
            } else {
                break;
            }
        }
        if self.at == start {
            return Err(format!("a number was expected at byte {start}"));
        }
        Ok(Json::Number)
    }
}

// --------------------------------------------------------------- one case run

/// What one case came to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// The two answers are equal.
    Same,
    /// The two answers differ.
    Diverge,
    /// The Rust executor took the process down, which is always a finding.
    RustCrash,
    /// The compiled engine took the process down, which is a defect of that
    /// side and not a semantic difference.
    EngineCrash,
    /// No side answered within the deadline.
    Timeout,
    /// Both sides refused to answer at all.
    Unanswered,
    /// The harness itself failed, so the case has no answer.
    Harness,
}

/// One case's two answers.
struct CaseRun {
    /// The Rust executor's answer, or why there is none.
    rust: String,
    /// The compiled engine's answer, or why there is none.
    engine: String,
    /// What the case came to.
    verdict: Verdict,
    /// The process status or the death, when there is no answer.
    detail: String,
}

impl CaseRun {
    /// A run whose process never produced an answer.
    fn lost(verdict: Verdict, detail: String) -> Self {
        Self {
            rust: format!("<no answer: {detail}>"),
            engine: format!("<no answer: {detail}>"),
            verdict,
            detail,
        }
    }

    /// A run the harness could not put a question to.
    fn harness(detail: String) -> Self {
        Self {
            rust: format!("<harness: {detail}>"),
            engine: format!("<harness: {detail}>"),
            verdict: Verdict::Harness,
            detail,
        }
    }

    /// Runs one program and compares the answers.
    ///
    /// A death is attributed by running each side alone; a case whose two sides
    /// each answer alone is reported as an unattributed crash, because the
    /// death then needs both sides in one process.
    fn of(
        corpus: &Corpus,
        matrix: &Path,
        body: &str,
        area: &'static str,
        index: u64,
        options: &Options,
    ) -> Self {
        if let Err(error) = corpus.put(area, index, body) {
            return Self::harness(error);
        }
        match drive(matrix, &corpus.dir, Side::Both, options.timeout) {
            MatrixRun::Answered { cases } => match cases.into_iter().next() {
                Some((_, rust, engine)) => classify(rust, engine),
                None => Self::harness(String::from("the matrix's report holds no case")),
            },
            MatrixRun::Unreadable { detail } => Self::harness(detail),
            MatrixRun::Hung { detail } => Self::lost(Verdict::Timeout, detail),
            MatrixRun::Died { signal, detail } => {
                Self::attribute(corpus, matrix, options, signal, detail)
            }
        }
    }

    /// Says which side died when the two sides run in one process do.
    fn attribute(
        corpus: &Corpus,
        matrix: &Path,
        options: &Options,
        signal: String,
        detail: String,
    ) -> Self {
        let died = format!("<died:{signal}>");
        let mut rust = format!("<not run: {detail}>");
        let mut engine = format!("<not run: {detail}>");
        let mut died_side = None;
        match drive(matrix, &corpus.dir, Side::Rust, options.timeout) {
            MatrixRun::Answered { cases } => {
                if let Some((_, answer, _)) = cases.into_iter().next() {
                    rust = answer;
                }
            }
            MatrixRun::Hung { detail } => return Self::lost(Verdict::Timeout, detail),
            MatrixRun::Unreadable { detail } => return Self::harness(detail),
            MatrixRun::Died { .. } => died_side = Some(Side::Rust),
        }
        if died_side.is_none() {
            match drive(matrix, &corpus.dir, Side::Compiled, options.timeout) {
                MatrixRun::Answered { cases } => {
                    if let Some((_, _, answer)) = cases.into_iter().next() {
                        engine = answer;
                    }
                }
                MatrixRun::Hung { detail } => return Self::lost(Verdict::Timeout, detail),
                MatrixRun::Unreadable { detail } => return Self::harness(detail),
                MatrixRun::Died { .. } => died_side = Some(Side::Compiled),
            }
        }
        match died_side {
            Some(Side::Rust) => Self {
                rust: died,
                engine,
                verdict: Verdict::RustCrash,
                detail: format!("the Rust side died: {detail}"),
            },
            Some(Side::Compiled) => Self {
                rust,
                engine: died,
                verdict: Verdict::EngineCrash,
                detail: format!("the compiled side died: {detail}"),
            },
            _ => Self {
                rust,
                engine,
                verdict: Verdict::EngineCrash,
                detail: format!("unattributed: neither side dies alone: {detail}"),
            },
        }
    }
}

/// Compares the two answers.
fn classify(rust: String, engine: String) -> CaseRun {
    let verdict = if rust != engine {
        Verdict::Diverge
    } else if rust.starts_with("noanswer") {
        Verdict::Unanswered
    } else {
        Verdict::Same
    };
    CaseRun {
        detail: String::new(),
        rust,
        engine,
        verdict,
    }
}

// ------------------------------------------------------------- the signatures

/// Whether a run is a finding at all.
fn is_finding(run: &CaseRun) -> bool {
    match run.verdict {
        Verdict::Diverge | Verdict::RustCrash | Verdict::Timeout => true,
        Verdict::Same | Verdict::EngineCrash | Verdict::Unanswered | Verdict::Harness => false,
    }
}

/// Which side died, when the case is a crash.
fn crashed(run: &CaseRun) -> Option<&'static str> {
    match run.verdict {
        Verdict::RustCrash => Some("rust"),
        Verdict::EngineCrash => Some("engine"),
        _ => None,
    }
}

/// The word a report prints for a crashed side.
fn side_word(side: Option<&str>) -> &'static str {
    match side {
        Some("rust") => "rust",
        Some("engine") => "engine",
        _ => "",
    }
}

/// Whether a crash needed both sides in one process to happen.
fn unattributed(run: &CaseRun) -> bool {
    run.detail.starts_with("unattributed")
}

/// The difference a finding shows, in one word.
fn label(run: &CaseRun) -> &'static str {
    match run.verdict {
        Verdict::RustCrash => "rust-crash",
        Verdict::EngineCrash => "engine-crash",
        Verdict::Timeout => "hang",
        Verdict::Same => "same",
        Verdict::Unanswered => "unanswered",
        Verdict::Harness => "harness",
        Verdict::Diverge => {
            let rust = Answer::read(&run.rust);
            let engine = Answer::read(&run.engine);
            match (rust, engine) {
                (Answer::Ok(rust_kind, rust_text), Answer::Ok(engine_kind, engine_text)) => {
                    if rust_kind != engine_kind {
                        "answer-kind"
                    } else if rust_text != engine_text {
                        "answer-text"
                    } else {
                        "answer-other"
                    }
                }
                (Answer::Raised(rust), Answer::Raised(engine)) => {
                    if rust.class != engine.class {
                        "raise-class"
                    } else if rust.message_kind != engine.message_kind {
                        "raise-message-kind"
                    } else {
                        "raise-message"
                    }
                }
                (Answer::Ok(..), Answer::Raised(..)) => "raise-vs-answer",
                (Answer::Raised(..), Answer::Ok(..)) => "answer-vs-raise",
                _ => "failed-vs-answer",
            }
        }
    }
}

/// The signature a finding is grouped by: its word and both answers with every
/// number flattened, so one cause at many operands is one group.
fn signature(run: &CaseRun) -> String {
    format!("{}|{}|{}", label(run), flat(&run.rust), flat(&run.engine))
}

/// `text` with every run of digits flattened to `#`.
///
/// The flattening is what makes a cause a group: an answer that differs by an
/// operand differs by a number in most cases, and the number is not the cause.
fn flat(text: &str) -> String {
    let mut flat = String::with_capacity(text.len());
    let mut digits = false;
    for character in text.chars() {
        if character.is_ascii_digit() {
            if !digits {
                flat.push('#');
                digits = true;
            }
            continue;
        }
        digits = false;
        flat.push(character);
    }
    flat
}

/// One answer, read back from its line.
enum Answer<'a> {
    /// `ok|<kind>|<text>`
    Ok(&'a str, &'a str),
    /// `raise|<class>|<message kind>|<message>`
    Raised(Raised<'a>),
    /// Anything else.
    Other,
}

/// The parts of a raised answer a finding compares.
struct Raised<'a> {
    /// The raised value's class.
    class: &'a str,
    /// The `typeof` of the message the raised value carries.
    message_kind: &'a str,
}

impl<'a> Answer<'a> {
    /// Reads an answer line.
    fn read(text: &'a str) -> Self {
        if let Some(rest) = text.strip_prefix("ok|") {
            if let Some((kind, body)) = rest.split_once('|') {
                return Answer::Ok(kind, body);
            }
            return Answer::Other;
        }
        if let Some(rest) = text.strip_prefix("raise|") {
            let mut parts = rest.splitn(3, '|');
            let Some(class) = parts.next() else {
                return Answer::Other;
            };
            let Some(message_kind) = parts.next() else {
                return Answer::Other;
            };
            return Answer::Raised(Raised {
                class,
                message_kind,
            });
        }
        Answer::Other
    }
}

// ------------------------------------------------------------------ a campaign

/// One case that is a finding.
struct Finding {
    /// The campaign seed.
    seed: u64,
    /// The case's index in the campaign.
    index: u64,
    /// The family that generated it.
    family: &'static str,
    /// The program as generated.
    program: String,
    /// The program with the lines it does not need dropped.
    minimal: String,
    /// The run as generated.
    run: CaseRun,
}

/// The counts of a campaign.
#[derive(Default)]
struct Counts {
    /// Cases run.
    cases: usize,
    /// Cases whose two answers agreed.
    same: usize,
    /// Cases whose two answers differed.
    diverge: usize,
    /// Cases where the Rust side died, which is always a finding.
    rust_crash: usize,
    /// Cases where the compiled side died, which is a defect of that side.
    engine_crash: usize,
    /// Cases where a side died and neither side dies alone.
    engine_crash_unattributed: usize,
    /// Cases that outlived the deadline.
    hang: usize,
    /// Cases where neither side answered.
    unanswered: usize,
    /// Cases the front end refused: a generator fault, not a finding.
    refused: usize,
    /// Cases the harness could not run at all.
    harness: usize,
    /// Per family, the number of findings, the number of compiled-side
    /// crashes and the number of cases.
    families: BTreeMap<&'static str, (usize, usize, usize)>,
}

impl Counts {
    /// Adds one case.
    fn add(&mut self, family: &'static str, run: &CaseRun, refused: bool) {
        self.cases += 1;
        let entry = self.families.entry(family).or_insert((0, 0, 0));
        entry.2 += 1;
        if refused {
            self.refused += 1;
            return;
        }
        match run.verdict {
            Verdict::Same => self.same += 1,
            Verdict::Diverge => self.diverge += 1,
            Verdict::RustCrash => self.rust_crash += 1,
            Verdict::EngineCrash => {
                self.engine_crash += 1;
                if unattributed(run) {
                    self.engine_crash_unattributed += 1;
                }
            }
            Verdict::Timeout => self.hang += 1,
            Verdict::Unanswered => self.unanswered += 1,
            Verdict::Harness => self.harness += 1,
        }
        if is_finding(run) {
            entry.0 += 1;
        }
        if run.verdict == Verdict::EngineCrash {
            entry.1 += 1;
        }
    }

    /// Every case that is a finding: a difference or a death of our own side.
    fn findings(&self) -> usize {
        self.diverge + self.rust_crash + self.hang
    }

    /// Every case where the compiled side died.
    fn crashes(&self) -> usize {
        self.engine_crash
    }
}

/// Runs one batch of cases through one matrix process.
///
/// A matrix that answers every named case serves the whole batch; a death, a
/// hang or a report that misses a case falls back to running each case on its
/// own, so one failing case does not take the rest of the batch with it.
fn run_batch(
    corpus: &Corpus,
    matrix: &Path,
    cases: &[(u64, &'static str, String)],
    options: &Options,
) -> Vec<CaseRun> {
    if cases.len() <= 1 {
        return cases
            .iter()
            .map(|(index, family, body)| CaseRun::of(corpus, matrix, body, family, *index, options))
            .collect();
    }
    if let Err(error) = corpus.put_many(cases) {
        return cases
            .iter()
            .map(|_| CaseRun::harness(error.clone()))
            .collect();
    }
    if let MatrixRun::Answered { cases: answers } =
        drive(matrix, &corpus.dir, Side::Both, options.timeout)
    {
        let mut by_name: BTreeMap<String, (String, String)> = answers
            .into_iter()
            .map(|(name, rust, engine)| (name, (rust, engine)))
            .collect();
        let mut runs = Vec::with_capacity(cases.len());
        let mut complete = true;
        for (index, area, _) in cases {
            let name = format!("{area}/case-{index}");
            match by_name.remove(&name) {
                Some((rust, engine)) => runs.push(classify(rust, engine)),
                None => {
                    complete = false;
                    break;
                }
            }
        }
        if complete && runs.len() == cases.len() {
            return runs;
        }
    }
    cases
        .iter()
        .map(|(index, family, body)| CaseRun::of(corpus, matrix, body, family, *index, options))
        .collect()
}

/// Generates and compares a campaign.
fn campaign(options: &Options) -> ExitCode {
    let corpus = match Corpus::new() {
        Ok(corpus) => corpus,
        Err(message) => {
            report_error(&message);
            return ExitCode::FAILURE;
        }
    };
    let mut counts = Counts::default();
    let mut findings: Vec<Finding> = Vec::new();
    let mut defects: Vec<Finding> = Vec::new();
    let mut refused: Vec<(u64, String)> = Vec::new();
    let mut scripts: Vec<(u64, &'static str, String)> = Vec::new();
    let mut halted_at: Option<u64> = None;
    let mut pending: Vec<(u64, &'static str, String)> = Vec::new();
    'campaign: for index in 0..options.cases {
        let program = generate(options.seed, index, options.max_depth);
        let body = program.text();
        if options.show_script {
            if options.json {
                scripts.push((index, program.family, body.clone()));
            }
            println!(
                "// script seed:index = {}:{} family={}, generator {}",
                options.seed,
                index,
                program.family,
                generator_digest()
            );
            println!("{body}");
        }
        pending.push((index, program.family, body));
        if pending.len() < options.batch && index + 1 < options.cases {
            continue;
        }
        let batch = std::mem::take(&mut pending);
        let runs = run_batch(&corpus, &options.matrix, &batch, options);
        for ((case_index, family, body), run) in batch.into_iter().zip(runs) {
            if options.show_script {
                println!("// verdict: {}", verdict_word(run.verdict));
                println!("// rust: {}", visible(&run.rust));
                println!("// engine: {}", visible(&run.engine));
            }
            let refused_here = run.rust.starts_with("noanswer|!failed:Syntax error")
                || run.engine.starts_with("noanswer|!failed:Syntax error");
            if refused_here && refused.len() < 8 {
                refused.push((case_index, run.rust.clone()));
            }
            counts.add(family, &run, refused_here);
            let hung = run.verdict == Verdict::Timeout;
            let is_defect = run.verdict == Verdict::EngineCrash;
            if is_finding(&run) || is_defect {
                let minimal = if options.shrink {
                    shrink(&corpus, &body, &run, family, options)
                } else {
                    body.clone()
                };
                let finding = Finding {
                    seed: options.seed,
                    index: case_index,
                    family,
                    program: body,
                    minimal,
                    run,
                };
                if is_defect {
                    defects.push(finding);
                } else {
                    findings.push(finding);
                }
            }
            if hung && options.hang_budget > 0 && counts.hang >= options.hang_budget {
                halted_at = Some(case_index);
                break 'campaign;
            }
        }
    }
    if let Err(error) = corpus.clear() {
        report_error(&error);
    }
    if options.json {
        let report = json(
            options, &counts, &findings, &defects, halted_at, &refused, &scripts,
        );
        match &options.json_path {
            Some(path) => {
                if let Err(error) = std::fs::write(path, &report) {
                    report_error(&format!(
                        "cannot write the JSON report to {}: {error}",
                        path.display()
                    ));
                    return ExitCode::FAILURE;
                }
            }
            None => print!("{report}"),
        }
    } else {
        report(options, &counts, &findings, &defects, halted_at, &refused);
    }
    if let Some(path) = &options.summary_file {
        let line = summary_line(options, &counts, group(&findings).len());
        if let Err(error) = append_summary(path, &line) {
            report_error(&format!(
                "cannot append the campaign summary to {}: {error}",
                path.display()
            ));
            return ExitCode::FAILURE;
        }
    }
    if counts.findings() == 0 && counts.harness == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Prints one finding's two answers, its seed and its smallest program.
fn report(
    options: &Options,
    counts: &Counts,
    findings: &[Finding],
    defects: &[Finding],
    halted_at: Option<u64>,
    refused: &[(u64, String)],
) {
    let groups = group(findings);
    println!(
        "diff_fuzz: seed {}, {} case(s) run, max-depth {}, {} ms per case, {} group(s), generator {}",
        options.seed,
        counts.cases,
        options.max_depth,
        options.timeout.as_millis(),
        groups.len(),
        generator_digest()
    );
    println!("load average: {}", load_average());
    if let Some(index) = halted_at {
        println!(
            "HALTED after case {index}: {} hang(s) reached the budget of {}",
            counts.hang, options.hang_budget
        );
    }
    println!();
    println!(
        "{} same, {} diverge, {} rust-crash, {} engine-crash, {} hang, {} unanswered, {} refused by the front end",
        counts.same,
        counts.diverge,
        counts.rust_crash,
        counts.engine_crash,
        counts.hang,
        counts.unanswered,
        counts.refused
    );
    println!(
        "a compiled-side crash is a defect of that side, not a divergence: {} case(s), {} unattributed; {} harness fault(s)",
        counts.crashes(),
        counts.engine_crash_unattributed,
        counts.harness
    );
    println!();
    println!("family            findings  crashes / run");
    for (family, (found, crashed, run)) in &counts.families {
        println!("  {family:<16} {found:>4} {crashed:>8} / {run}");
    }
    if !refused.is_empty() {
        println!();
        println!("the front end refused these, so the generator, not the engine, is wrong:");
        for (index, answer) in refused {
            println!("  seed:index = {}:{index}  {answer}", options.seed);
        }
    }
    let harness: Vec<&Finding> = findings
        .iter()
        .filter(|finding| finding.run.verdict == Verdict::Harness)
        .collect();
    if !harness.is_empty() {
        println!();
        println!("the harness could not run these:");
        for finding in harness.iter().take(5) {
            println!(
                "  seed:index = {}:{}  {}",
                finding.seed, finding.index, finding.run.detail
            );
        }
    }
    let shown = if options.limit == 0 {
        groups.len()
    } else {
        options.limit.min(groups.len())
    };
    for (number, group) in groups.iter().take(shown).enumerate() {
        println!();
        let first = group.members[0];
        println!(
            "FINDING {} — {} case(s), {}, family {}",
            number + 1,
            group.members.len(),
            group.label,
            first.family
        );
        println!("  rust  : {}", visible(&first.run.rust));
        println!("  engine: {}", visible(&first.run.engine));
        println!(
            "  replay: diff_fuzz --replay {}:{} --max-depth {}",
            first.seed, first.index, options.max_depth
        );
        println!("  minimal program:");
        for line in group.minimal.lines() {
            println!("    {line}");
        }
        println!(
            "  seed:index = {}:{}  ({} chars, reduced from {})",
            first.seed,
            first.index,
            group.minimal.len(),
            first.program.len()
        );
        let extra = options.show.min(group.members.len() - 1);
        for member in group.members.iter().skip(1).take(extra) {
            println!(
                "  also {}:{} {} [{} | {}]",
                member.seed,
                member.index,
                member.family,
                visible(&member.run.rust),
                visible(&member.run.engine)
            );
        }
    }
    if shown < groups.len() {
        println!();
        println!(
            "{} group(s) not printed; --limit 0 prints them all",
            groups.len() - shown
        );
    }
    if !defects.is_empty() {
        let mut ordered: Vec<&Finding> = defects.iter().collect();
        ordered.sort_by_key(|defect| (defect.minimal.len(), defect.index));
        let mut shapes: Vec<String> = Vec::new();
        for defect in &ordered {
            let shape = signature(&defect.run);
            if !shapes.contains(&shape) {
                shapes.push(shape);
            }
        }
        println!();
        println!(
            "ENGINE DEFECT — {} case(s), {} distinct shape(s): the compiled side dies where the Rust side answers",
            ordered.len(),
            shapes.len()
        );
        let shown_defects = if options.limit == 0 {
            shapes.len()
        } else {
            shapes.len().min(3)
        };
        for shape in shapes.iter().take(shown_defects) {
            let members: Vec<&&Finding> = ordered
                .iter()
                .filter(|defect| &signature(&defect.run) == shape)
                .collect();
            let Some(first) = members.first() else {
                continue;
            };
            println!(
                "  {} case(s), seed:index = {}:{}",
                members.len(),
                first.seed,
                first.index
            );
            println!("    rust  : {}", visible(&first.run.rust));
            println!("    engine: {}", visible(&first.run.engine));
            for line in first.minimal.lines() {
                println!("      {line}");
            }
        }
        if shown_defects < shapes.len() {
            println!(
                "  {} more shape(s); --limit 0 prints them all",
                shapes.len() - shown_defects
            );
        }
    }
}

/// One group of findings that share a signature.
struct Group<'a> {
    /// The group's word.
    label: &'static str,
    /// The findings, smallest program first.
    members: Vec<&'a Finding>,
    /// The smallest program any member reduced to.
    minimal: String,
}

/// Groups the findings by signature, largest group first.
fn group(findings: &[Finding]) -> Vec<Group<'_>> {
    let mut by_signature: BTreeMap<String, Vec<&Finding>> = BTreeMap::new();
    for finding in findings {
        by_signature
            .entry(signature(&finding.run))
            .or_default()
            .push(finding);
    }
    let mut groups: Vec<Group<'_>> = by_signature
        .into_values()
        .map(|mut members| {
            members.sort_by_key(|member| (member.minimal.len(), member.index));
            let label = label(&members[0].run);
            let minimal = members[0].minimal.clone();
            Group {
                label,
                members,
                minimal,
            }
        })
        .collect();
    groups.sort_by(|left, right| {
        let left_ours = left.members[0].run.verdict == Verdict::RustCrash;
        let right_ours = right.members[0].run.verdict == Verdict::RustCrash;
        right_ours
            .cmp(&left_ours)
            .then(right.members.len().cmp(&left.members.len()))
    });
    groups
}

/// Reduces a program by dropping the lines it does not need.
///
/// The helper line and the answer line stay: the first is what keeps a literal
/// out of the folder, and the second is the answer. A line is dropped only
/// while the same difference survives, so a reduction never invents a finding.
fn shrink(
    corpus: &Corpus,
    body: &str,
    run: &CaseRun,
    family: &'static str,
    options: &Options,
) -> String {
    let wanted = (label(run), signature(run));
    let mut lines: Vec<String> = body.lines().map(str::to_owned).collect();
    if lines.len() < 3 {
        return body.to_owned();
    }
    let mut pass = 0;
    while pass < 4 {
        let mut dropped = false;
        let mut index = 1;
        while index + 1 < lines.len() {
            let mut shorter = lines.clone();
            shorter.remove(index);
            let text = shorter.join("\n");
            let attempt = CaseRun::of(corpus, &options.matrix, &text, family, 0, options);
            if label(&attempt) == wanted.0 && signature(&attempt) == wanted.1 {
                lines = shorter;
                dropped = true;
            } else {
                index += 1;
            }
        }
        if !dropped {
            break;
        }
        pass += 1;
    }
    lines.join("\n")
}

/// One case: the program body it generated.
struct Program {
    /// The family that made it.
    family: &'static str,
    /// The body's lines, the helper first and the answer last.
    lines: Vec<String>,
}

impl Program {
    /// The body as script text.
    fn text(&self) -> String {
        self.lines.join("\n")
    }
}

// ------------------------------------------------------------------ the report

/// The machine's load, which decides whether a timing means anything.
fn load_average() -> String {
    match std::fs::read_to_string("/proc/loadavg") {
        Ok(text) => text.trim().to_owned(),
        Err(error) => format!("unknown ({error})"),
    }
}

/// One campaign summary line, with the digest that identifies the generator.
fn summary_line(options: &Options, counts: &Counts, groups: usize) -> String {
    format!(
        "seed {}: cases={} same={} diverge={} rust-crash={} engine-crash={} \
         hang={} unanswered={} refused={} harness={} groups={} generator={} loadavg={}\n",
        options.seed,
        counts.cases,
        counts.same,
        counts.diverge,
        counts.rust_crash,
        counts.engine_crash,
        counts.hang,
        counts.unanswered,
        counts.refused,
        counts.harness,
        groups,
        generator_digest(),
        load_average()
    )
}

/// Appends one line with a single write to a file opened for appending.
///
/// A line is never built from several writes, so two campaigns that share the
/// file cannot interleave their records.
fn append_summary(path: &Path, line: &str) -> Result<(), String> {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| format!("{} does not open: {error}", path.display()))?;
    let written = std::io::Write::write(&mut file, line.as_bytes())
        .map_err(|error| format!("{} does not take a line: {error}", path.display()))?;
    if written != line.len() {
        return Err(format!(
            "{} took {written} of {} bytes",
            path.display(),
            line.len()
        ));
    }
    Ok(())
}

/// The campaign as JSON.
fn json(
    options: &Options,
    counts: &Counts,
    findings: &[Finding],
    defects: &[Finding],
    halted_at: Option<u64>,
    refused: &[(u64, String)],
    scripts: &[(u64, &'static str, String)],
) -> String {
    let groups = group(findings);
    let mut text = String::new();
    let _ = write!(
        text,
        "{{\"seed\":{},\"cases\":{},\"max_depth\":{},\"timeout_ms\":{},\"generator\":{},\"load_average\":{}",
        options.seed,
        counts.cases,
        options.max_depth,
        options.timeout.as_millis(),
        json_string(&generator_digest()),
        json_string(&load_average())
    );
    let _ = write!(
        text,
        ",\"counts\":{{\"same\":{},\"diverge\":{},\"rust_crash\":{},\"engine_crash\":{},\"engine_crash_unattributed\":{},\"hang\":{},\"unanswered\":{},\"refused\":{},\"harness\":{}}}",
        counts.same,
        counts.diverge,
        counts.rust_crash,
        counts.engine_crash,
        counts.engine_crash_unattributed,
        counts.hang,
        counts.unanswered,
        counts.refused,
        counts.harness
    );
    let _ = write!(
        text,
        ",\"halted_at\":{}",
        match halted_at {
            Some(index) => index.to_string(),
            None => String::from("null"),
        }
    );
    let _ = write!(text, ",\"refused\":[");
    for (position, (index, answer)) in refused.iter().enumerate() {
        if position > 0 {
            text.push(',');
        }
        let _ = write!(
            text,
            "{{\"index\":{index},\"answer\":{}}}",
            json_string(answer)
        );
    }
    text.push(']');
    text.push_str(",\"groups\":[");
    for (position, group) in groups.iter().enumerate() {
        if position > 0 {
            text.push(',');
        }
        let first = group.members[0];
        let _ = write!(
            text,
            "{{\"label\":{},\"count\":{},\"crashed\":{},\"rust\":{},\"engine\":{},\"seed\":{},\"index\":{},\"family\":{},\"minimal\":{},\"program\":{}}}",
            json_string(group.label),
            group.members.len(),
            json_string(side_word(crashed(&first.run))),
            json_string(&first.run.rust),
            json_string(&first.run.engine),
            first.seed,
            first.index,
            json_string(first.family),
            json_string(&group.minimal),
            json_string(&first.program)
        );
    }
    text.push(']');
    text.push_str(",\"findings\":[");
    for (position, finding) in findings.iter().enumerate() {
        if position > 0 {
            text.push(',');
        }
        let _ = write!(
            text,
            "{{\"seed\":{},\"index\":{},\"family\":{},\"label\":{},\"verdict\":{},\"crashed\":{},\"rust\":{},\"engine\":{},\"detail\":{},\"minimal\":{},\"program\":{}}}",
            finding.seed,
            finding.index,
            json_string(finding.family),
            json_string(label(&finding.run)),
            json_string(verdict_word(finding.run.verdict)),
            json_string(side_word(crashed(&finding.run))),
            json_string(&finding.run.rust),
            json_string(&finding.run.engine),
            json_string(&finding.run.detail),
            json_string(&finding.minimal),
            json_string(&finding.program)
        );
    }
    text.push_str("],\"defects\":[");
    for (position, defect) in defects.iter().enumerate() {
        if position > 0 {
            text.push(',');
        }
        let _ = write!(
            text,
            "{{\"seed\":{},\"index\":{},\"family\":{},\"label\":{},\"rust\":{},\"engine\":{},\"detail\":{},\"minimal\":{},\"program\":{}}}",
            defect.seed,
            defect.index,
            json_string(defect.family),
            json_string(label(&defect.run)),
            json_string(&defect.run.rust),
            json_string(&defect.run.engine),
            json_string(&defect.run.detail),
            json_string(&defect.minimal),
            json_string(&defect.program)
        );
    }
    text.push(']');
    if options.show_script {
        text.push_str(",\"scripts\":[");
        for (position, (index, family, program)) in scripts.iter().enumerate() {
            if position > 0 {
                text.push(',');
            }
            let _ = write!(
                text,
                "{{\"index\":{index},\"family\":{},\"program\":{}}}",
                json_string(family),
                json_string(program)
            );
        }
        text.push(']');
    }
    text.push_str("}\n");
    text
}

/// The word a verdict is reported by.
fn verdict_word(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Same => "same",
        Verdict::Diverge => "diverge",
        Verdict::RustCrash => "rust-crash",
        Verdict::EngineCrash => "engine-crash",
        Verdict::Timeout => "hang",
        Verdict::Unanswered => "unanswered",
        Verdict::Harness => "harness",
    }
}

/// A JSON string literal.
fn json_string(text: &str) -> String {
    let mut literal = String::with_capacity(text.len() + 2);
    literal.push('"');
    for character in text.chars() {
        match character {
            '"' => literal.push_str("\\\""),
            '\\' => literal.push_str("\\\\"),
            '\n' => literal.push_str("\\n"),
            '\r' => literal.push_str("\\r"),
            '\t' => literal.push_str("\\t"),
            character if character < ' ' || character == '\u{7f}' => {
                let _ = write!(literal, "\\u{:04x}", u32::from(character));
            }
            character => literal.push(character),
        }
    }
    literal.push('"');
    literal
}

/// The text with its control characters escaped, so one answer stays one line.
fn visible(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\t' => escaped.push_str("\\t"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            character if character < ' ' || character == '\u{7f}' => {
                let _ = write!(escaped, "\\x{:02x}", u32::from(character));
            }
            character => escaped.push(character),
        }
    }
    escaped
}

// -------------------------------------------------------------- replay modes
// -------------------------------------------------------------- replay modes

/// Prints one generated program and compares it.
fn replay(options: &Options, seed: u64, index: u64, recorded: Option<String>) -> ExitCode {
    let current = generator_digest();
    match recorded.as_deref() {
        Some(digest) if digest != current => {
            report_error(&format!(
                "the finding was recorded with generator {digest}, this is {current}"
            ));
            if !options.force_replay {
                return ExitCode::FAILURE;
            }
        }
        None if !options.force_replay => {
            report_error(&format!(
                "replay has no generator digest; this is {current}; pass \
                 --replay <seed>:<index>:<digest> or use --force-replay"
            ));
            return ExitCode::FAILURE;
        }
        _ => {}
    }
    let program = generate(seed, index, options.max_depth);
    let body = program.text();
    println!("// family: {}", program.family);
    println!(
        "// replay: seed:index = {seed}:{index}, max-depth {}, generator {current}",
        options.max_depth
    );
    if let Some(digest) = recorded.as_deref() {
        println!("// recorded generator: {digest}");
    }
    println!("{body}");
    let corpus = match Corpus::new() {
        Ok(corpus) => corpus,
        Err(message) => {
            report_error(&message);
            return ExitCode::FAILURE;
        }
    };
    let run = CaseRun::of(
        &corpus,
        &options.matrix,
        &body,
        program.family,
        index,
        options,
    );
    if let Err(error) = corpus.clear() {
        report_error(&error);
    }
    println!();
    println!("verdict: {}", verdict_word(run.verdict));
    println!("rust  : {}", visible(&run.rust));
    println!("engine: {}", visible(&run.engine));
    if !run.detail.is_empty() {
        println!("detail: {}", visible(&run.detail));
    }
    if is_finding(&run) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// Reads a program from standard input and compares it.
fn verbatim(options: &Options) -> ExitCode {
    let mut body = String::new();
    if let Err(error) = std::io::stdin().read_to_string(&mut body) {
        report_error(&format!("cannot read the program: {error}"));
        return ExitCode::FAILURE;
    }
    let corpus = match Corpus::new() {
        Ok(corpus) => corpus,
        Err(message) => {
            report_error(&message);
            return ExitCode::FAILURE;
        }
    };
    let run = CaseRun::of(&corpus, &options.matrix, &body, "stdin", 0, options);
    if let Err(error) = corpus.clear() {
        report_error(&error);
    }
    println!("verdict: {}", verdict_word(run.verdict));
    println!("rust  : {}", visible(&run.rust));
    println!("engine: {}", visible(&run.engine));
    if !run.detail.is_empty() {
        println!("detail: {}", visible(&run.detail));
    }
    if is_finding(&run) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

// ------------------------------------------------------------------ the random

/// A splitmix64 stream: deterministic, seedable, and dependency-free.
struct Rng {
    /// The stream's state.
    state: u64,
}

impl Rng {
    /// A stream from one seed.
    fn new(seed: u64) -> Self {
        Self {
            state: mix(seed ^ 0x9e37_79b9_7f4a_7c15),
        }
    }

    /// The next value of the stream.
    fn next(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        mix(self.state)
    }

    /// A value below `bound`.
    fn below(&mut self, bound: usize) -> usize {
        if bound <= 1 {
            return 0;
        }
        let bound = bound as u64;
        // The modulo bias is immaterial here and keeps the stream one value.
        (self.next() % bound) as usize
    }

    /// One of `items`.
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        let index = self.below(items.len());
        &items[index]
    }

    /// Whether a draw of a hundred falls below `percent`.
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

/// The splitmix64 finalizer.
fn mix(value: u64) -> u64 {
    let mut z = value;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// The stream of one case: a function of the seed and the index, and nothing
/// else, so two campaigns that name the same case generate the same program.
fn case_rng(seed: u64, index: u64) -> Rng {
    let mut stream = Rng::new(seed);
    stream.state = mix(stream.state ^ mix(index.wrapping_add(1)));
    stream.next();
    stream
}

// ------------------------------------------------------------- the expressions

/// The integer leaves.
const INTS: &[&str] = &[
    "w(7)",
    "w(0)",
    "w(1)",
    "w(2)",
    "w(-3)",
    "w(2147483647)",
    "w(-2147483647)",
    "w(65536)",
    "w(10)",
];

/// The real leaves.
const REALS: &[&str] = &[
    "w(1.5)",
    "w(-0.5)",
    "w(0.0)",
    "w(-0.0)",
    "w(1e300)",
    "w(3.5)",
    "w(0.1)",
    "w(2.5e-3)",
];

/// The text leaves.
const TEXTS: &[&str] = &[
    "w(\"abc\")",
    "w(\"\")",
    "w(\"A\")",
    "w(\"10\")",
    "w(\"  x \")",
    "w(\"3.5\")",
    "w(\"a,b\")",
    "w(\"0x10\")",
    "w(\"あ\")",
];

/// The leaves that are a kind of their own.
const BARE: &[&str] = &["void", "null", "w(true)", "w(false)"];

/// The object leaves.
const OBJECTS: &[&str] = &[
    "w(new Dictionary())",
    "w(new Array())",
    "w(new Exception(\"m\"))",
];

/// The keys an index is read or written with.
const KEYS: &[&str] = &[
    "w(0)", "w(1)", "w(-1)", "w(2)", "w(9)", "w(\"k\")", "w(\"a\")", "w(1.5)", "void",
];

/// The operators a value is computed with.
const ARITH: &[&str] = &["+", "-", "*", "/", "\\", "%"];

/// The operators that combine bits.
const BITS: &[&str] = &["&", "|", "^", "<<", ">>", ">>>"];

/// The operators a comparison is made with.
const COMPARE: &[&str] = &["==", "!=", "<", "<=", ">", ">=", "===", "!=="];

/// The compound assignments.
const COMPOUND: &[&str] = &[
    "+=", "-=", "*=", "/=", "\\=", "%=", "&=", "|=", "^=", "<<=", ">>=", ">>>=",
];

/// Builds an expression of a bounded depth.
struct Builder {
    /// The case's stream.
    rng: Rng,
    /// The deepest an expression may nest.
    max_depth: usize,
    /// The names the program holds a scalar in.
    scalars: Vec<String>,
    /// The names the program holds an array or a dictionary in.
    containers: Vec<String>,
}

impl Builder {
    /// A builder over one case's stream.
    fn new(rng: Rng, max_depth: usize) -> Self {
        Self {
            rng,
            max_depth,
            scalars: Vec::new(),
            containers: Vec::new(),
        }
    }

    /// A leaf.
    fn atom(&mut self) -> String {
        let draw = self.rng.below(100);
        if draw < 18 && !self.scalars.is_empty() {
            return self.rng.pick(&self.scalars).clone();
        }
        if draw < 34 {
            return (*self.rng.pick(INTS)).to_owned();
        }
        if draw < 46 {
            return (*self.rng.pick(REALS)).to_owned();
        }
        if draw < 62 {
            return (*self.rng.pick(TEXTS)).to_owned();
        }
        if draw < 84 {
            return (*self.rng.pick(BARE)).to_owned();
        }
        if draw < 94 {
            return (*self.rng.pick(OBJECTS)).to_owned();
        }
        (*self.rng.pick(INTS)).to_owned()
    }

    /// An expression at most `depth` deep.
    fn expr(&mut self, depth: usize) -> String {
        if depth == 0 || self.rng.chance(26) {
            return self.atom();
        }
        match self.rng.below(100) {
            0..=29 => self.binary(depth),
            30..=41 => self.compare(depth),
            42..=55 => self.unary(depth),
            56..=67 => self.index(depth),
            68..=79 => self.text_call(depth),
            80..=89 => self.ternary(depth),
            _ => self.atom(),
        }
    }

    /// `(left op right)` with an arithmetic or a bitwise operator.
    fn binary(&mut self, depth: usize) -> String {
        if depth == 0 {
            return self.atom();
        }
        let operator = if self.rng.chance(72) {
            *self.rng.pick(ARITH)
        } else {
            *self.rng.pick(BITS)
        };
        let left = self.expr(depth - 1);
        let right = self.expr(depth - 1);
        format!("({left} {operator} {right})")
    }

    /// `(left op right)` with a comparison operator.
    fn compare(&mut self, depth: usize) -> String {
        if depth == 0 {
            return self.atom();
        }
        let operator = *self.rng.pick(COMPARE);
        let left = self.expr(depth - 1);
        let right = self.expr(depth - 1);
        format!("({left} {operator} {right})")
    }

    /// One unary operator over an expression.
    fn unary(&mut self, depth: usize) -> String {
        if depth == 0 {
            return self.atom();
        }
        let value = self.expr(depth - 1);
        match self.rng.below(9) {
            0 => format!("(-{value})"),
            1 => format!("(!{value})"),
            2 => format!("(~{value})"),
            3 => format!("((int)({value}))"),
            4 => format!("((real)({value}))"),
            5 => format!("((string)({value}))"),
            6 => format!("($({value}))"),
            7 => format!("(typeof {value})"),
            _ => format!("(isvalid {value})"),
        }
    }

    /// A read through an index or a member name.
    fn index(&mut self, depth: usize) -> String {
        if depth == 0 {
            return self.atom();
        }
        if self.containers.is_empty() {
            return self.atom();
        }
        let container = self.rng.pick(&self.containers).clone();
        let key = if self.rng.chance(55) {
            (*self.rng.pick(KEYS)).to_owned()
        } else {
            self.expr(depth - 1)
        };
        match self.rng.below(4) {
            0 => format!("{container}[{key}]"),
            1 => format!("{container}.k"),
            2 => format!("{container}.count"),
            _ => format!("({container}[{key}])"),
        }
    }

    /// A call of one of the text members.
    fn text_call(&mut self, depth: usize) -> String {
        if depth == 0 {
            return self.atom();
        }
        let text = if self.rng.chance(50) {
            (*self.rng.pick(TEXTS)).to_owned()
        } else {
            self.expr(depth - 1)
        };
        match self.rng.below(10) {
            0 => format!("({text}).indexOf({})", self.text_argument()),
            1 => format!(
                "({text}).substr({}, {})",
                self.integer_argument(depth),
                self.integer_argument(depth)
            ),
            2 => format!("({text}).substring({})", self.integer_argument(depth)),
            3 => format!("({text}).toLowerCase()"),
            4 => format!("({text}).toUpperCase()"),
            5 => format!("({text}).trim()"),
            6 => format!("(({text}).split({})).count", self.text_argument()),
            7 => format!(
                "({text}).replace(new RegExp({}), {})",
                self.text_pattern(),
                self.text_argument()
            ),
            8 => format!("{text} + ({})", self.atom()),
            _ => format!("({text}).length"),
        }
    }

    /// A text argument.
    fn text_argument(&mut self) -> String {
        (*self.rng.pick(TEXTS)).to_owned()
    }

    /// A pattern a text member takes.
    fn text_pattern(&mut self) -> String {
        let patterns = ["\"a\"", "\"b\"", "\"X\"", "\",\"", "\"(\"", "\"[0-9]\""];
        (*self.rng.pick(&patterns)).to_owned()
    }

    /// An integer argument.
    fn integer_argument(&mut self, depth: usize) -> String {
        if depth == 0 {
            return (*self.rng.pick(INTS)).to_owned();
        }
        if self.rng.chance(60) {
            (*self.rng.pick(INTS)).to_owned()
        } else {
            self.expr(depth - 1)
        }
    }

    /// `condition ? yes : no`.
    fn ternary(&mut self, depth: usize) -> String {
        if depth == 0 {
            return self.atom();
        }
        let condition = self.compare(depth - 1);
        let yes = self.expr(depth - 1);
        let no = self.expr(depth - 1);
        format!("({condition} ? {yes} : {no})")
    }
}

// --------------------------------------------------------------- the families

/// A family: the name it is reported by and the lines it generates.
type Family = fn(&mut Builder) -> Vec<String>;

/// The families, one per seam.
const FAMILIES: &[(&str, Family)] = &[
    ("arith", family_arith),
    ("compare", family_compare),
    ("branch", family_branch),
    ("compound-member", family_compound_member),
    ("compound-index", family_compound_index),
    ("dictionary", family_dictionary),
    ("array", family_array),
    ("accessor", family_accessor),
    ("inherit", family_inherit),
    ("throw", family_throw),
    ("string", family_string),
    ("convert", family_convert),
    ("incontextof", family_incontextof),
    ("closure", family_closure),
    ("indirect", family_indirect),
    ("index", family_index),
    ("if-chain", family_if_chain),
    ("loop", family_loop),
    ("switch", family_switch),
    ("property", family_property),
    ("delete", family_delete),
    ("typeops", family_typeops),
    ("chain", family_chain),
    ("closure-frame", family_closure_frame),
    ("math-arity", family_math_arity),
    ("container-arity", family_container_arity),
    ("string-arity", family_string_arity),
    ("date", family_date),
    ("sort-compare", family_sort_compare),
    ("throw-inspect", family_throw_inspect),
];

/// Bumped whenever a family, a table or the way they are combined changes.
const GENERATOR_VERSION: &str = "3";

/// A stable fingerprint of everything that decides what a generated program
/// is: the version marker, the family names and the scalar and member tables.
/// A report carries it, and a replay refuses a different one.
fn generator_digest() -> String {
    fn feed(hash: &mut u64, bytes: &[u8]) {
        for byte in bytes {
            *hash ^= u64::from(*byte);
            *hash = hash.wrapping_mul(0x100_0000_01b3);
        }
        *hash ^= 0xff;
        *hash = hash.wrapping_mul(0x100_0000_01b3);
    }

    fn feed_table(hash: &mut u64, table: &[&str]) {
        for item in table {
            feed(hash, item.as_bytes());
        }
    }

    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    feed(&mut hash, GENERATOR_VERSION.as_bytes());
    for (name, _family) in FAMILIES {
        feed(&mut hash, name.as_bytes());
    }
    feed(&mut hash, HELPER.as_bytes());
    for table in [
        INTS,
        REALS,
        TEXTS,
        BARE,
        OBJECTS,
        KEYS,
        ARITH,
        BITS,
        COMPARE,
        COMPOUND,
        CONDITIONS,
        VALUE_KINDS,
        SWITCH_LABELS,
        MATH_CALLS,
        CONTAINER_CALLS,
        STRING_CALLS,
        DATE_EPOCHS,
        DATE_MEMBERS,
        THROWNS,
    ] {
        feed_table(&mut hash, table);
    }
    format!("{hash:016x}")
}

/// One generated program: the family's lines, the helper first and the answer
/// last.
fn generate(seed: u64, index: u64, max_depth: usize) -> Program {
    let mut builder = Builder::new(case_rng(seed, index), max_depth.max(1));
    let family = FAMILIES[builder.rng.below(FAMILIES.len())];
    let mut lines = vec![String::from(HELPER)];
    lines.extend((family.1)(&mut builder));
    Program {
        family: family.0,
        lines,
    }
}

/// An arithmetic operator.
fn arith_operator(rng: &mut Rng) -> &'static str {
    if rng.chance(72) {
        rng.pick(ARITH)
    } else {
        rng.pick(BITS)
    }
}

/// Mixed-type arithmetic: two values from the whole pool through two
/// operators.
fn family_arith(builder: &mut Builder) -> Vec<String> {
    let first = builder.atom();
    let second = builder.atom();
    let third = builder.expr(builder.max_depth);
    let one = arith_operator(&mut builder.rng);
    let two = arith_operator(&mut builder.rng);
    vec![
        format!("var s0 = {first};"),
        format!("var s1 = {second};"),
        format!("out = ((s0 {one} s1) {two} {third});"),
    ]
}

/// A comparison in value position.
fn family_compare(builder: &mut Builder) -> Vec<String> {
    let first = builder.atom();
    let second = builder.atom();
    let one = *builder.rng.pick(COMPARE);
    let two = *builder.rng.pick(COMPARE);
    vec![
        format!("var s0 = {first};"),
        format!("var s1 = {second};"),
        format!("out = \"\" + (s0 {one} s1) + \":\" + (s1 {two} s0);"),
    ]
}

/// A comparison in branch position, through `if`, `? :` or `switch`.
fn family_branch(builder: &mut Builder) -> Vec<String> {
    let first = builder.atom();
    let second = builder.atom();
    let one = *builder.rng.pick(COMPARE);
    let two = *builder.rng.pick(COMPARE);
    let mut lines = vec![
        format!("var s0 = {first};"),
        format!("var s1 = {second};"),
        String::from("var r0 = \"\";"),
    ];
    match builder.rng.below(3) {
        0 => {
            lines.push(format!(
                "if (s0 {one} s1) {{ r0 = \"lt\"; }} else {{ r0 = \"ge\"; }}"
            ));
        }
        1 => {
            lines.push(format!("r0 = (s0 {one} s1) ? (\"lt\") : (\"ge\");"));
        }
        _ => {
            lines.push(String::from(
                "switch (s0) { case 7: r0 = \"seven\"; break; case \"7\": r0 = \"text\"; break; default: r0 = \"other\"; }",
            ));
        }
    }
    lines.push(format!(
        "out = r0 + \":\" + ((s0 {two} s1) ? \"p\" : \"n\");"
    ));
    lines
}

/// A compound assignment to a member.
fn family_compound_member(builder: &mut Builder) -> Vec<String> {
    let first = builder.atom();
    let operator = *builder.rng.pick(COMPOUND);
    let value = builder.atom();
    let mut lines = vec![
        String::from("var o0 = new Dictionary();"),
        format!("o0.m = {first};"),
        format!("o0.m {operator} {value};"),
    ];
    if builder.rng.chance(35) {
        lines.push(String::from("o0.m++;"));
    }
    lines.push(String::from("out = (\"\" + o0.m) + \":\" + typeof o0.m;"));
    lines
}

/// A compound assignment through an index.
fn family_compound_index(builder: &mut Builder) -> Vec<String> {
    builder.containers = vec![String::from("a0")];
    let first = builder.atom();
    let second = builder.atom();
    let key = (*builder.rng.pick(KEYS)).to_owned();
    let operator = *builder.rng.pick(COMPOUND);
    let value = builder.atom();
    vec![
        format!("var a0 = [{first}, {second}];"),
        format!("a0[{key}] {operator} {value};"),
        format!("out = a0.count + \":\" + (\"\" + a0[{key}]) + \":\" + typeof a0[{key}];"),
    ]
}

/// The dictionary operations: a write, an indirect write, `assign`, `clear`
/// and the members that report.
fn family_dictionary(builder: &mut Builder) -> Vec<String> {
    builder.containers = vec![String::from("d0")];
    let first = builder.atom();
    let second = builder.atom();
    let key = (*builder.rng.pick(KEYS)).to_owned();
    let third = builder.atom();
    vec![
        String::from("var d0 = new Dictionary();"),
        format!("d0.a = {first};"),
        format!("d0[{key}] = {second};"),
        format!("var d1 = new Dictionary(); d1.assign(d0); d1.b = {third};"),
        format!(
            "out = d1.count + \":\" + (\"\" + d0.a) + \":\" + (\"\" + d1[{key}]) + d0.clear() + \":\" + d0.count;"
        ),
    ]
}

/// The array operations: `add`, `insert`, `erase`, `remove`, `sort`,
/// `assign`, `clear`, `join`.
fn family_array(builder: &mut Builder) -> Vec<String> {
    builder.containers = vec![String::from("a0")];
    let first = builder.atom();
    let second = builder.atom();
    let third = builder.atom();
    let index = (*builder.rng.pick(INTS)).to_owned();
    let sort = match builder.rng.below(3) {
        0 => String::from("a0.sort();"),
        1 => String::from("a0.sort(\"-\");"),
        _ => String::from("a0.sort(function (x0, y0) { return x0 < y0; });"),
    };
    vec![
        format!("var a0 = [{first}, {second}];"),
        format!("a0.add({third});"),
        format!("a0.insert({index}, {third});"),
        sort,
        String::from("var a1 = new Array(); a1.assign(a0);"),
        format!("a1.erase({index}); a1.remove({index});"),
        String::from("var a2 = new Array(); a2.assign(a0); a2.clear();"),
        String::from(
            "out = a0.count + \":\" + a0.join(\",\") + \":\" + a1.count + \":\" + (\"\" + a1[0]) + \":\" + a2.count;",
        ),
    ]
}

/// An accessor pair, inside a class or at the top of the program, and one that
/// raises.
fn family_accessor(builder: &mut Builder) -> Vec<String> {
    let first = builder.atom();
    let second = builder.atom();
    match builder.rng.below(3) {
        0 => vec![
            format!(
                "class C0 {{ var v0; function C0() {{ this.v0 = {first}; }} property p0 {{ getter {{ return this.v0; }} setter(x0) {{ this.v0 = x0; }} }} }}"
            ),
            String::from("var c0 = new C0();"),
            format!("c0.p0 = {second};"),
            String::from("out = (\"\" + c0.p0) + \":\" + typeof c0.p0 + \":\" + (\"\" + c0.v0);"),
        ],
        1 => vec![
            String::from("var g0 = \"\";"),
            String::from(
                "property p0 { getter { return g0; } setter(x0) { g0 = \"<\" + x0 + \">\"; } }",
            ),
            format!("p0 = {second};"),
            String::from("out = (\"\" + p0) + \":\" + typeof p0;"),
        ],
        _ => {
            let message = builder.text_argument();
            vec![
                format!(
                    "property p0 {{ getter {{ throw new Exception({message}); }} setter(x0) {{ }} }}"
                ),
                String::from("var r0 = \"\";"),
                String::from(
                    "try { var z0 = p0; } catch (e0) { r0 = typeof e0 + \":\" + e0.message; }",
                ),
                String::from("out = r0;"),
            ]
        }
    }
}

/// Class inheritance: an overridden method, a `super` call, a constructor
/// chain and `instanceof`.
fn family_inherit(builder: &mut Builder) -> Vec<String> {
    let first = builder.atom();
    let second = builder.atom();
    let third = builder.atom();
    if builder.rng.chance(50) {
        return vec![
            format!("class A0 {{ function f0() {{ return {first}; }} }}"),
            format!(
                "class B0 extends A0 {{ function f0() {{ return (super.f0() + {second}); }} }}"
            ),
            String::from("var b0 = new B0();"),
            format!(
                "out = (\"\" + b0.f0()) + \":\" + (b0 instanceof A0) + \":\" + (b0 instanceof B0) + \":\" + (\"\" + {third});"
            ),
        ];
    }
    vec![
        format!("class A0 {{ var k0; function A0() {{ this.k0 = {first}; }} }}"),
        format!(
            "class B0 extends A0 {{ var k1; function B0() {{ super.A0(); this.k1 = {second}; }} }}"
        ),
        String::from("var b0 = new B0();"),
        String::from("out = (\"\" + b0.k0) + \":\" + (\"\" + b0.k1) + \":\" + typeof b0;"),
    ]
}

/// A raise the reporter collects: the thrown value, the class it is reported
/// by and the message it carries.
fn family_throw(builder: &mut Builder) -> Vec<String> {
    let thrown = match builder.rng.below(5) {
        0 => format!("new Exception({})", builder.text_argument()),
        1 => (*builder.rng.pick(INTS)).to_owned(),
        2 => (*builder.rng.pick(TEXTS)).to_owned(),
        3 => String::from("new Dictionary()"),
        _ => String::from("void"),
    };
    let mut lines = vec![String::from("var r0 = \"none\";")];
    if builder.rng.chance(40) {
        lines.push(format!("function f0() {{ throw {thrown}; }}"));
        lines.push(String::from("try { f0(); } catch (e0) {"));
    } else {
        lines.push(format!("try {{ throw {thrown}; }} catch (e0) {{"));
    }
    lines.extend([
        String::from("    r0 = typeof e0;"),
        String::from("    try { r0 = r0 + \"|\" + e0.message; } catch (m0) { r0 = r0 + \"|!\" + typeof m0; }"),
        String::from("}"),
        String::from("out = r0;"),
    ]);
    lines
}

/// One of the text members.
fn family_string(builder: &mut Builder) -> Vec<String> {
    let text = builder.text_argument();
    let call = match builder.rng.below(9) {
        0 => format!("s0.indexOf({})", builder.text_argument()),
        1 => format!(
            "s0.substr({}, {})",
            builder.integer_argument(builder.max_depth),
            builder.integer_argument(builder.max_depth)
        ),
        2 => format!(
            "s0.substring({}, {})",
            builder.integer_argument(builder.max_depth),
            builder.integer_argument(builder.max_depth)
        ),
        3 => String::from("s0.toLowerCase()"),
        4 => String::from("s0.toUpperCase()"),
        5 => String::from("s0.trim()"),
        6 => format!("(s0.split({})).count", builder.text_argument()),
        7 => format!(
            "s0.replace(new RegExp({}), {})",
            builder.text_pattern(),
            builder.text_argument()
        ),
        _ => String::from("s0.length"),
    };
    vec![
        format!("var s0 = {text};"),
        format!("out = (\"\" + {call}) + \":\" + s0.length + \":\" + typeof s0;"),
    ]
}

/// The four conversions and the two tests, each guarded so one refusal does not
/// hide the next.
fn family_convert(builder: &mut Builder) -> Vec<String> {
    let value = builder.atom();
    vec![
        format!("var s0 = {value};"),
        String::from("var r0 = typeof s0;"),
        String::from(
            "try { r0 = r0 + \"|\" + (string)(s0); } catch (e0) { r0 = r0 + \"|str:\" + e0.message; }",
        ),
        String::from(
            "try { r0 = r0 + \"|\" + (int)(s0); } catch (e0) { r0 = r0 + \"|int:\" + e0.message; }",
        ),
        String::from(
            "try { r0 = r0 + \"|\" + (real)(s0); } catch (e0) { r0 = r0 + \"|real:\" + e0.message; }",
        ),
        String::from(
            "try { r0 = r0 + \"|\" + $(s0); } catch (e0) { r0 = r0 + \"|char:\" + e0.message; }",
        ),
        String::from("var i0 = new Dictionary(); i0.k = s0;"),
        String::from(
            "try { invalidate i0; r0 = r0 + \"|inv:\" + typeof i0; } catch (e0) { r0 = r0 + \"|inv:\" + e0.message; }",
        ),
        String::from("out = r0;"),
    ]
}

/// A member called with an explicit receiver.
fn family_incontextof(builder: &mut Builder) -> Vec<String> {
    let first = builder.atom();
    let second = builder.atom();
    let index = (*builder.rng.pick(INTS)).to_owned();
    match builder.rng.below(5) {
        0 => vec![
            format!("var d0 = new Dictionary(); d0.k = {first};"),
            String::from("var d1 = new Dictionary();"),
            String::from("var v0 = (Dictionary.assign incontextof d1)(d0);"),
            format!("out = typeof v0 + \":\" + (\"\" + d1.k) + \":\" + (\"\" + {second});"),
        ],
        1 => vec![
            format!("var a0 = [{first}];"),
            String::from("var a1 = new Array();"),
            String::from("var v0 = (Array.assign incontextof a1)(a0);"),
            format!(
                "out = typeof v0 + \":\" + a1.count + \":\" + (\"\" + a1[0]) + \":\" + (\"\" + {second});"
            ),
        ],
        2 => vec![
            format!("var a0 = [{first}, {second}];"),
            String::from("var v0 = \"\";"),
            format!(
                "try {{ v0 = (Array.add incontextof a0)({index}); }} catch (e0) {{ v0 = \"raise|\" + e0.message; }}"
            ),
            String::from("out = v0 + \":\" + a0.count;"),
        ],
        3 => vec![
            format!("var d0 = new Dictionary(); d0.k = {first};"),
            String::from("var v0 = (Dictionary.clear incontextof d0)();"),
            String::from("out = typeof v0 + \":\" + (\"\" + d0.k) + \":\" + d0.count;"),
        ],
        _ => vec![
            format!("class C0 {{ var k0; function C0() {{ this.k0 = {first}; }} }}"),
            String::from("var c0 = new C0();"),
            format!(
                "out = (c0 incontextof C0) + \":\" + (c0 incontextof Dictionary) + \":\" + (\"\" + c0.k0) + \":\" + (\"\" + {second});"
            ),
        ],
    }
}

/// A closure: a value it captured, the same function under two names, and one
/// stored in a member.
fn family_closure(builder: &mut Builder) -> Vec<String> {
    let first = builder.atom();
    let second = builder.atom();
    match builder.rng.below(3) {
        0 => vec![
            format!("var k0 = {first};"),
            String::from("var f0 = function (x0) { return (x0 + k0); };"),
            String::from("var g0 = f0;"),
            format!(
                "out = (\"\" + f0({second})) + \":\" + (\"\" + g0({second})) + \":\" + typeof f0;"
            ),
        ],
        1 => vec![
            String::from("function o0(x0) { return (x0 * 2); }"),
            format!("function p0(x0) {{ return (o0(x0) + {first}); }}"),
            format!("out = (\"\" + p0({second})) + \":\" + typeof p0 + \":\" + (\"\" + {first});"),
        ],
        _ => vec![
            format!(
                "var d0 = new Dictionary(); d0.f = function (x0) {{ return (x0 + {first}); }};"
            ),
            format!("out = (\"\" + d0.f({second})) + \":\" + typeof d0.f;"),
        ],
    }
}

/// A method read as a value and called through the value.
fn family_indirect(builder: &mut Builder) -> Vec<String> {
    let first = builder.atom();
    let second = builder.atom();
    match builder.rng.below(4) {
        0 => vec![
            format!("var a0 = [{first}];"),
            String::from("var m0 = a0.add;"),
            String::from("var r0 = \"\";"),
            format!(
                "try {{ m0({second}); r0 = \"ok\"; }} catch (e0) {{ r0 = \"raise|\" + e0.message; }}"
            ),
            String::from("out = r0 + \":\" + a0.count;"),
        ],
        1 => vec![
            format!("var a0 = new Array(); a0[0] = {first};"),
            String::from("var m0 = a0.count;"),
            String::from("out = (\"\" + m0) + \":\" + typeof m0;"),
        ],
        2 => vec![
            format!("var s0 = {first};"),
            String::from("var m0 = s0.substr;"),
            String::from("out = typeof m0;"),
        ],
        _ => vec![
            format!("var d0 = new Dictionary(); d0.k = {first};"),
            String::from("var m0 = d0.clear;"),
            String::from("m0();"),
            format!("out = (\"\" + d0.k) + \":\" + d0.count + \":\" + (\"\" + {second});"),
        ],
    }
}

/// An index written and read with a key from the whole pool.
fn family_index(builder: &mut Builder) -> Vec<String> {
    let first = builder.atom();
    let key = (*builder.rng.pick(KEYS)).to_owned();
    let value = builder.atom();
    let mut lines = vec![format!("var a0 = [{first}];")];
    let container = if builder.rng.chance(50) {
        lines.push(format!("a0[{key}] = {value};"));
        "a0"
    } else {
        lines.push(format!("var d0 = new Dictionary(); d0[{key}] = {value};"));
        "d0"
    };
    lines.push(format!(
        "out = typeof {container}[{key}] + \":\" + (\"\" + {container}[{key}]) + \":\" + {container}.count;"
    ));
    lines
}

// ------------------------------------------------------- the extended grammar

/// Conditions drawn from every value kind, not only booleans.
const CONDITIONS: &[&str] = &[
    "w(0)",
    "w(1)",
    "w(-3)",
    "w(1.5)",
    "w(\"\")",
    "w(\"x\")",
    "w(new Dictionary())",
    "w(new Array())",
    "w(new Exception(\"m\"))",
    "void",
    "w(null)",
    "w(true)",
    "w(false)",
];

/// One value of each kind the membership and class tests meet.
const VALUE_KINDS: &[&str] = &[
    "w(7)",
    "w(1.5)",
    "w(\"s\")",
    "void",
    "w(null)",
    "w(true)",
    "w(new Dictionary())",
    "w(new Array())",
    "w(new Exception(\"m\"))",
    "w(function (x0) { return x0; })",
    "w(new Date(946684800000))",
];

/// Constant case labels: integers, reals and text, all behind the wrapper.
const SWITCH_LABELS: &[&str] = &["w(1)", "w(2)", "w(\"a\")", "w(\"b\")", "w(1.5)"];

/// Native math calls with a missing argument or an argument of the wrong kind.
const MATH_CALLS: &[&str] = &[
    "Math.abs()",
    "Math.floor(w(\"x\"), w(2))",
    "Math.pow(w(2))",
    "Math.min()",
    "Math.round(w(\"a\"), w(1))",
    "Math.sqrt(w(-1), w(3))",
    "Math.log()",
];

/// Container calls whose receiver or arguments are of the wrong kind.
const CONTAINER_CALLS: &[&str] = &[
    "a0.add()",
    "(Array.insert incontextof a0)(w(\"x\"), w(9), w(1))",
    "a0.sort(w(3))",
    "a0.join(w(new Dictionary()))",
    "d0.clear(w(1))",
    "(Dictionary.assign incontextof d0)(w(3))",
    "d0.assign(w(1), w(2))",
];

/// Text calls at negative, absent and past-the-end positions, with wrong kinds.
const STRING_CALLS: &[&str] = &[
    "s0.substr(w(-2), w(99))",
    "s0.substr(w(9), w(1))",
    "s0.indexOf(w(\"\"), w(-1))",
    "s0.indexOf(w(\"a\"), w(99))",
    "s0.replace(w(2), w(\"x\"))",
    "s0.charAt(w(-1))",
    "s0.charAt(w(99))",
    "s0.substr(w(1))",
    "s0.indexOf()",
];

/// Explicit epochs only: a date never reads the machine's clock here.
const DATE_EPOCHS: &[&str] = &[
    "w(0)",
    "w(-1000)",
    "w(86400000)",
    "w(946684800000)",
    "w(1234567890000)",
];

/// The date parts that take no arguments.
const DATE_MEMBERS: &[&str] = &[
    "getTime()",
    "getYear()",
    "getMonth()",
    "getDate()",
    "getHours()",
    "getMinutes()",
    "getSeconds()",
    "getTimezoneOffset()",
];

/// A thrown integer, real, text, octet, object and void, in that order.
const THROWNS: &[&str] = &["w(7)", "w(1.5)", "w(\"s\")", "w(new Dictionary())", "void"];

/// A condition from the pool of non-boolean value kinds.
fn condition(builder: &mut Builder) -> String {
    (*builder.rng.pick(CONDITIONS)).to_owned()
}

/// One guarded native call, appended as a line that reports its kind and text.
fn guarded_call(lines: &mut Vec<String>, number: usize, call: &str) {
    lines.push(format!(
        "try {{ var v{number} = {call}; r0 += \"|\" + typeof v{number} + \":\" + v{number}; }} catch (e{number}) {{ r0 += \"|!\" + e{number}.message; }}"
    ));
}

/// Nested `if`/`else` chains whose conditions are values of every kind.
fn family_if_chain(builder: &mut Builder) -> Vec<String> {
    let first = condition(builder);
    let second = condition(builder);
    let third = condition(builder);
    vec![
        String::from("var r0 = \"\";"),
        format!(
            "if ({first}) {{ if ({second}) {{ r0 += \"a\"; }} else {{ r0 += \"b\"; }} }} else if ({third}) {{ r0 += \"c\"; }} else {{ r0 += \"d\"; }}"
        ),
        format!("out = r0 + \":\" + typeof ({third});"),
    ]
}

/// Bounded loops: `while`, `do...while`, `for(;;)`, a break inside a switch in a
/// loop, a loop that never runs and one that runs exactly once.
fn family_loop(builder: &mut Builder) -> Vec<String> {
    match builder.rng.below(4) {
        0 => vec![
            String::from("var n0 = w(0); var r0 = \"\";"),
            String::from(
                "while (n0 < w(3)) { n0++; if (n0 == w(1)) { continue; } r0 += n0; if (n0 == w(2)) { break; } }",
            ),
            String::from("out = r0 + \":\" + n0;"),
        ],
        1 => vec![
            String::from("var n0 = w(0); var r0 = \"\";"),
            String::from(
                "do { n0++; if (n0 < w(2)) { continue; } r0 += \"d\"; } while (n0 < w(3));",
            ),
            String::from("out = r0 + \":\" + n0;"),
        ],
        2 => vec![
            String::from("var n0 = w(0); var r0 = \"\";"),
            String::from(
                "for (;;) { n0++; if (n0 == w(2)) { continue; } switch (n0) { case w(1): break; default: r0 += n0; } r0 += \".\"; if (n0 >= w(3)) { break; } }",
            ),
            String::from("out = r0 + \":\" + n0;"),
        ],
        _ => vec![
            String::from("var n0 = w(0); while (w(0)) { n0++; }"),
            String::from("do { n0++; } while (w(0));"),
            String::from("for (var i0 = w(0); i0 < w(1); i0++) { n0++; }"),
            String::from("out = n0 + \":\" + i0;"),
        ],
    }
}

/// A switch with duplicate labels, a fallthrough arm, a default and a string
/// subject. The labels are constant expressions behind the wrapper.
fn family_switch(builder: &mut Builder) -> Vec<String> {
    let start = builder.rng.below(SWITCH_LABELS.len());
    let subject = if builder.rng.chance(50) {
        (*builder.rng.pick(SWITCH_LABELS)).to_owned()
    } else {
        String::from("w(\"b\")")
    };
    let label =
        |offset: usize| -> &'static str { SWITCH_LABELS[(start + offset) % SWITCH_LABELS.len()] };
    vec![
        String::from("var r0 = \"\";"),
        format!(
            "switch ({subject}) {{ case {}: r0 += \"a\"; break; case {}: r0 += \"b\"; case {}: r0 += \"c\"; break; default: r0 += \"d\"; }}",
            label(0),
            label(0),
            label(1)
        ),
        format!("out = r0 + \":\" + typeof ({subject});"),
    ]
}

/// Properties on a class and on the plain object, with side effects in both
/// bodies, a named call through a getter and a getter that raises.
fn family_property(builder: &mut Builder) -> Vec<String> {
    match builder.rng.below(3) {
        0 => vec![
            format!(
                "class C0 {{ var v0; var log0; function C0() {{ this.v0 = {}; this.log0 = \"\"; }} property p0 {{ getter {{ this.log0 += \"G\"; return this.v0; }} setter(x0) {{ this.log0 += \"S\" + typeof x0; this.v0 = x0; }} }} }}",
                builder.atom()
            ),
            String::from("var c0 = new C0();"),
            format!("c0.p0 = {};", builder.atom()),
            String::from("out = (\"\" + c0.p0) + \":\" + c0.log0 + \":\" + (c0.p0 === void);"),
        ],
        1 => vec![
            String::from("global.log0 = \"\"; global.k0 = w(2);"),
            String::from(
                "property p0 { getter() { global.log0 += \"G\"; return function(x0) { return x0 + global.k0; }; } setter(x0) { global.log0 += \"S\" + typeof x0; } }",
            ),
            format!("p0 = {};", builder.atom()),
            String::from("out = (\"\" + p0(w(4))) + \":\" + global.log0 + \":\" + typeof p0;"),
        ],
        _ => vec![
            String::from("global.log0 = \"\";"),
            String::from(
                "property p0 { getter { global.log0 += \"G\"; throw new Exception(\"boom\"); } setter(x0) { global.log0 += \"S\" + typeof x0; } }",
            ),
            String::from("var r0 = \"\";"),
            String::from(
                "try { var z0 = p0; } catch (e0) { r0 = typeof e0 + \":\" + e0.message + \":\" + typeof e0.trace; }",
            ),
            String::from("out = r0 + \":\" + global.log0;"),
        ],
    }
}

/// A dictionary key, an array element and an absent key, each deleted.
fn family_delete(builder: &mut Builder) -> Vec<String> {
    vec![
        format!("var d0 = new Dictionary(); d0.k = {};", builder.atom()),
        String::from("var x0 = delete d0.k;"),
        String::from("var a0 = [w(1), w(2), w(3)]; var y0 = delete a0[w(1)];"),
        String::from("var z0 = delete d0[w(\"absent\")];"),
        String::from(
            "out = typeof d0.k + \":\" + d0.count + \":\" + typeof a0[w(1)] + \":\" + a0.count + \":\" + typeof x0 + \":\" + typeof y0 + \":\" + typeof z0;",
        ),
    ]
}

/// `typeof`, `in` and `instanceof` over three value kinds per program, plus a
/// dictionary that really has the key the membership test asks for.
fn family_typeops(builder: &mut Builder) -> Vec<String> {
    let start = builder.rng.below(VALUE_KINDS.len());
    let mut lines = vec![
        String::from(
            "function probe0(v0) { var r0 = typeof v0; try { r0 += \"|in:\" + (\"k\" in v0); } catch (e0) { r0 += \"|in!:\" + typeof e0; } try { r0 += \"|of:\" + (v0 instanceof \"Dictionary\"); } catch (e1) { r0 += \"|of!:\" + typeof e1; } return r0; }",
        ),
        String::from("var r0 = \"\";"),
    ];
    for offset in 0..3 {
        let value = VALUE_KINDS[(start + offset) % VALUE_KINDS.len()];
        lines.push(format!("var v{offset} = {value};"));
        lines.push(format!("r0 += \"|\" + probe0(v{offset});"));
    }
    lines.push(String::from("var d0 = new Dictionary(); d0.k = w(1);"));
    lines.push(String::from(
        "out = r0 + \":\" + (\"k\" in d0) + \":\" + (\"z\" in d0);",
    ));
    lines
}

/// Reads and writes through member chains, a nested index, an indexed call
/// result, a method on a literal and a write into a chain.
fn family_chain(builder: &mut Builder) -> Vec<String> {
    let literal_call = if builder.rng.chance(50) {
        "w(\"abc\").charAt(w(1))"
    } else {
        "w([w(1), w(2)]).join(w(\",\"))"
    };
    vec![
        format!(
            "var o0 = new Dictionary(); o0.b = new Dictionary(); o0.b.c = {};",
            builder.atom()
        ),
        String::from("var a0 = [w(1), w(2)]; a0[w(0)] = [w(3), w(4)];"),
        String::from("function f0() { return [w(5), w(6)]; }"),
        String::from("a0[w(1)] = new Dictionary(); a0[w(1)].c = w(9);"),
        format!(
            "out = (\"\" + o0.b.c) + \":\" + a0[w(0)][w(1)] + \":\" + (f0())[w(1)] + \":\" + {literal_call} + \":\" + a0[w(1)].c;"
        ),
    ]
}

/// A function value called later, two functions over one shared variable, a
/// bound method that outlives its frame and a member called through
/// `incontextof`.
fn family_closure_frame(builder: &mut Builder) -> Vec<String> {
    match builder.rng.below(4) {
        0 => vec![
            String::from(
                "global.k0 = w(2); var f0 = function(x0) { return x0 + global.k0; }; var g0 = f0;",
            ),
            format!(
                "out = (\"\" + f0({})) + \":\" + (\"\" + g0({})) + \":\" + typeof f0;",
                builder.atom(),
                builder.atom()
            ),
        ],
        1 => vec![
            String::from("global.k0 = w(2);"),
            String::from("var f0 = function(x0) { global.k0 += x0; return global.k0; };"),
            String::from("var g0 = function(x0) { global.k0 *= x0; return global.k0; };"),
            String::from("out = f0(w(1)) + \":\" + g0(w(2)) + \":\" + global.k0;"),
        ],
        2 => vec![
            String::from(
                "class C0 { var k; function C0(v0) { this.k = v0; } function f(z0) { return this.k + z0; } }",
            ),
            String::from("function make0(x0) { var c0 = new C0(x0); return c0.f; }"),
            String::from("var f0 = make0(w(3));"),
            String::from("out = (\"\" + f0(w(5))) + \":\" + typeof f0;"),
        ],
        _ => vec![
            format!(
                "var d0 = new Dictionary(); d0.k = {}; d0.f = function(x0) {{ return this.k + x0; }};",
                builder.atom()
            ),
            String::from("out = (\"\" + (d0.f incontextof d0)(w(6))) + \":\" + typeof d0.f;"),
        ],
    }
}

/// Math members called with too few arguments or an argument of the wrong kind.
fn family_math_arity(builder: &mut Builder) -> Vec<String> {
    let start = builder.rng.below(MATH_CALLS.len());
    let mut lines = vec![String::from("var r0 = \"\";")];
    for offset in 0..4 {
        guarded_call(
            &mut lines,
            offset,
            MATH_CALLS[(start + offset) % MATH_CALLS.len()],
        );
    }
    lines.push(String::from("out = r0;"));
    lines
}

/// Array and dictionary members called with the wrong receiver or arguments.
fn family_container_arity(builder: &mut Builder) -> Vec<String> {
    let start = builder.rng.below(CONTAINER_CALLS.len());
    let mut lines = vec![
        String::from("var a0 = [w(1), w(2)]; var d0 = new Dictionary(); d0.k = w(3);"),
        String::from("var r0 = \"\";"),
    ];
    for offset in 0..4 {
        guarded_call(
            &mut lines,
            offset,
            CONTAINER_CALLS[(start + offset) % CONTAINER_CALLS.len()],
        );
    }
    lines.push(String::from(
        "out = r0 + \":\" + a0.count + \":\" + d0.count;",
    ));
    lines
}

/// Text members at negative, out-of-range and wrongly typed positions.
fn family_string_arity(builder: &mut Builder) -> Vec<String> {
    let start = builder.rng.below(STRING_CALLS.len());
    let mut lines = vec![String::from("var s0 = w(\"abc\"); var r0 = \"\";")];
    for offset in 0..4 {
        guarded_call(
            &mut lines,
            offset,
            STRING_CALLS[(start + offset) % STRING_CALLS.len()],
        );
    }
    lines.push(String::from("out = r0 + \":\" + s0.length;"));
    lines
}

/// A date built from an explicit epoch, with two of its parts read back.
fn family_date(builder: &mut Builder) -> Vec<String> {
    let epoch = builder.rng.pick(DATE_EPOCHS);
    let first = builder.rng.pick(DATE_MEMBERS);
    let second = builder.rng.pick(DATE_MEMBERS);
    vec![
        format!("var d0 = new Date({epoch});"),
        String::from("var r0 = typeof d0;"),
        format!("try {{ r0 += \"|\" + d0.{first}; }} catch (e0) {{ r0 += \"!\" + e0.message; }}"),
        format!("try {{ r0 += \"|\" + d0.{second}; }} catch (e1) {{ r0 += \"!\" + e1.message; }}"),
        String::from("out = r0;"),
    ]
}

/// A sort comparator whose answer is a boolean, void, text, a number or an
/// object.
fn family_sort_compare(builder: &mut Builder) -> Vec<String> {
    let answer = match builder.rng.below(5) {
        0 => "return x0 < y0;",
        1 => "return;",
        2 => "return x0 < y0 ? w(\"yes\") : w(\"\");",
        3 => "return x0 - y0;",
        _ => "return new Dictionary();",
    };
    vec![
        String::from("var a0 = [w(3), w(1), w(2)];"),
        format!("a0.sort(function (x0, y0) {{ {answer} }});"),
        String::from("out = a0.join(\",\") + \":\" + typeof a0[0];"),
    ]
}

/// A throw of each value kind, with a guarded read of `message` and `trace`,
/// and a nested try inside a loop inside a function.
fn family_throw_inspect(builder: &mut Builder) -> Vec<String> {
    let thrown = *builder.rng.pick(THROWNS);
    if builder.rng.chance(60) {
        return vec![
            String::from("var r0 = \"\";"),
            format!("try {{ throw {thrown}; }} catch (e0) {{"),
            String::from("  r0 = typeof e0;"),
            String::from(
                "  try { r0 += \":\" + e0.message; } catch (m0) { r0 += \":!message:\" + typeof m0; }",
            ),
            String::from(
                "  try { var t0 = e0.trace; r0 += \":\" + typeof t0 + \":\" + (t0.length > 0); } catch (t1) { r0 += \":!trace:\" + typeof t1; }",
            ),
            String::from("}"),
            String::from("out = r0;"),
        ];
    }
    vec![
        String::from("function f0() {"),
        String::from("  var r0 = \"\";"),
        String::from("  for (var i0 = w(0); i0 < w(3); i0++) {"),
        String::from("    try {"),
        format!("      if (i0 == w(1)) {{ throw {thrown}; }}"),
        String::from("      try { throw w(\"inner\"); } catch (e1) { r0 += \"i\"; }"),
        String::from("      r0 += i0;"),
        String::from("    } catch (e0) {"),
        String::from("      r0 += \"T\" + typeof e0;"),
        String::from("      try { r0 += \":\" + e0.message; } catch (m0) { r0 += \":!message\"; }"),
        String::from(
            "      try { var t0 = e0.trace; r0 += \":\" + typeof t0; } catch (t1) { r0 += \":!trace\"; }",
        ),
        String::from("    }"),
        String::from("  }"),
        String::from("  return r0;"),
        String::from("}"),
        String::from("out = f0();"),
    ]
}
