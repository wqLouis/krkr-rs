//! A differential fuzzer over the object model and the variant system.
//!
//! A script is a tree of expressions, and the executor fuzzer compares two
//! answers to one tree. An object is a sequence of operations over live state:
//! a member is written and read later, a getter has a side effect, a class is
//! patched after an instance exists, an object is invalidated while a live
//! handle to it is still held. This generator emits a bounded sequence of operations
//! over a fixed pool of handles and then observes the state of that pool.
//!
//! ```sh
//! cargo build -p tjs --examples
//! ./target/debug/examples/object_fuzz --seed 1 --cases 200 --max-depth 2
//! ./target/debug/examples/object_fuzz --seed 1 --cases 200 --max-depth 3 --show-script
//! ./target/debug/examples/object_fuzz --seed 1 --cases 200 --json /tmp/object-fuzz.json
//! ./target/debug/examples/object_fuzz --replay 1:37:<generator-digest>
//! ```
//!
//! The matrix example sits beside this binary and runs one case through the
//! Rust executor and the compiled engine, so an answer means exactly what the
//! matrix means by one: `ok|<kind>|<text>` or
//! `raise|<class>|<message kind>|<message>`. Every case is a separate child
//! process with a deadline: a death is attributed by running each side alone,
//! and a death of the compiled side is recorded as a defect of that side, not
//! as a semantic difference.
//!
//! # Determinism
//!
//! A case is a function of `(seed, index, max-depth, generator)`: the random
//! stream is reseeded for every index, so a replay rebuilds byte-identical
//! script text and a subset gives the same programs as a whole campaign. The
//! script never reads a clock, never compares a random value, never touches
//! storage and never loops without a fixed bound. Dates take an explicit
//! epoch. Observation walks a sorted, fixed key list instead of an object's
//! member-enumeration order. The digest of the generator is printed in every
//! report, and a replay refuses a finding recorded with a different digest.
//!
//! # A case
//!
//! The fixture builds a class object, an instance of each native class, a
//! script class instance, a script subclass of a native class, a dictionary,
//! an array, an octet, a text, a function, a closure, null and a void slot.
//! Each operation is guarded, so a raise is recorded with its class and
//! message and the sequence continues. The last step prints the trace and, for
//! every handle, its kind, validity, class names, count, sorted keys and the
//! values at those keys. An unobserved write cannot diverge: the observation
//! is part of every program.
//!
//! `--json <path>` writes the campaign report to that file; bare `--json`
//! writes it to standard output. `--show-script` prints each program with both
//! answers. `--summary-file <path>` appends one campaign line with a single
//! write, so parallel campaigns cannot interleave their lines.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

/// The matrix example this harness drives.
const MATRIX: &str = "script_matrix";

/// Bumped whenever a family, a table, the fixture or the observation changes.
const GENERATOR_VERSION: &str = "3";

/// Keeps a literal out of the constant folder.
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
    /// One generated case, printed and compared.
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
    /// The deepest operation and argument shape.
    max_depth: usize,
    /// How long one matrix run may take before it is a hang.
    timeout: Duration,
    /// Whether a JSON report is requested.
    json: bool,
    /// Where the JSON report goes; empty means standard output.
    json_path: Option<PathBuf>,
    /// Print each generated program with both answers.
    show_script: bool,
    /// Append one campaign summary line to this file.
    summary_file: Option<PathBuf>,
    /// Run a replay despite a digest mismatch.
    force_replay: bool,
    /// Print at most this many finding groups; zero prints all.
    limit: usize,
    /// Print this many extra samples per group.
    show: usize,
    /// Reduce a found program by dropping operations it does not need.
    shrink: bool,
    /// Stop after this many hangs; zero never stops.
    hang_budget: usize,
    /// The matrix beside this binary.
    matrix: PathBuf,
}

impl Options {
    /// The default deadline of one matrix run.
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
                    let depth = number(&mut arguments, "--max-depth")?;
                    options.max_depth = match usize::try_from(depth) {
                        Ok(depth) => depth,
                        Err(_) => return Err(format!("--max-depth {depth} is out of range")),
                    };
                    if options.max_depth > 8 {
                        return Err(String::from("--max-depth takes at most 8"));
                    }
                }
                "--timeout-ms" => {
                    let ms = number(&mut arguments, "--timeout-ms")?;
                    if ms == 0 {
                        return Err(String::from("--timeout-ms needs a positive deadline"));
                    }
                    options.timeout = Duration::from_millis(ms);
                }
                "--hang-budget" => {
                    let budget = number(&mut arguments, "--hang-budget")?;
                    options.hang_budget = match usize::try_from(budget) {
                        Ok(budget) => budget,
                        Err(_) => return Err(format!("--hang-budget {budget} is out of range")),
                    };
                }
                "--limit" => {
                    let limit = number(&mut arguments, "--limit")?;
                    options.limit = match usize::try_from(limit) {
                        Ok(limit) => limit,
                        Err(_) => return Err(format!("--limit {limit} is out of range")),
                    };
                }
                "--show" => {
                    let show = number(&mut arguments, "--show")?;
                    options.show = match usize::try_from(show) {
                        Ok(show) => show,
                        Err(_) => return Err(format!("--show {show} is out of range")),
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
                        "object_fuzz [--seed N] [--cases N] [--max-depth N] [--timeout-ms N] \
                         [--hang-budget N] [--limit N] [--show N] [--no-shrink] \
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

/// The matrix is found beside this binary, so a missing one is a startup
/// error: a harness that cannot ask the question must not report agreement.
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

/// The directory the one case of a matrix run lives in.
struct Corpus {
    /// The directory the matrix is pointed at.
    dir: PathBuf,
}

impl Corpus {
    /// A directory under the temporary directory, named for this process.
    fn new() -> Result<Self, String> {
        let dir = std::env::temp_dir().join(format!("object_fuzz-{}", std::process::id()));
        Ok(Self { dir })
    }

    /// Writes one program as the corpus's only case.
    fn put(&self, area: &str, index: u64, body: &str) -> Result<(), String> {
        self.clear()?;
        let directory = self.dir.join(area);
        fs::create_dir_all(&directory)
            .map_err(|error| format!("{} does not create: {error}", directory.display()))?;
        let path = directory.join(format!("case-{index}.tjs"));
        fs::write(&path, body)
            .map_err(|error| format!("{} is not writable: {error}", path.display()))
    }

    /// Empties the directory so a dead child cannot leave a case behind.
    fn clear(&self) -> Result<(), String> {
        match fs::remove_dir_all(&self.dir) {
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
    /// The two answer lines.
    Answered {
        /// The Rust executor's answer.
        rust: String,
        /// The compiled engine's answer.
        engine: String,
    },
    /// The process ended without a readable report.
    Died {
        /// Its signal or status, as text.
        signal: String,
        /// How it ended, with its first diagnostic line.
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

/// Runs the matrix over the corpus and reads its answers.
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
        std::thread::sleep(Duration::from_millis(2));
    }
    if hung {
        return MatrixRun::Hung {
            detail: format!("no answer within {} ms", timeout.as_millis()),
        };
    }
    let (status, stdout, stderr) = match collect(&mut child) {
        Ok(collected) => collected,
        Err(error) => return MatrixRun::Unreadable { detail: error },
    };
    match read_answers(&stdout) {
        Ok((rust, engine)) => MatrixRun::Answered { rust, engine },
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

/// Waits for the matrix and reads both streams.
fn collect(
    child: &mut std::process::Child,
) -> Result<(std::process::ExitStatus, String, String), String> {
    let status = child
        .wait()
        .map_err(|error| format!("cannot wait for the matrix: {error}"))?;
    let mut out = Vec::new();
    let mut diagnostics = Vec::new();
    if let Some(mut pipe) = child.stdout.take() {
        pipe.read_to_end(&mut out)
            .map_err(|error| format!("cannot read the matrix's answers: {error}"))?;
    }
    if let Some(mut pipe) = child.stderr.take() {
        pipe.read_to_end(&mut diagnostics)
            .map_err(|error| format!("cannot read the matrix's diagnostics: {error}"))?;
    }
    Ok((
        status,
        String::from_utf8_lossy(&out).into_owned(),
        String::from_utf8_lossy(&diagnostics).into_owned(),
    ))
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
    if let Err(error) = writeln!(std::io::stderr().lock(), "object_fuzz: {message}") {
        println!("object_fuzz: {message} (stderr: {error})");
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
fn read_answers(stdout: &str) -> Result<(String, String), String> {
    let trimmed = stdout.trim();
    let report = match Json::parse(trimmed) {
        Ok(report) => report,
        Err(first) => {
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
    let case = cases
        .first()
        .ok_or_else(|| String::from("the matrix's report holds no case"))?;
    let rust = case
        .field("rust")
        .and_then(answer_line)
        .ok_or_else(|| String::from("the matrix's report has no Rust answer"))?;
    let engine = case
        .field("engine")
        .and_then(answer_line)
        .ok_or_else(|| String::from("the matrix's report has no engine answer"))?;
    Ok((rust, engine))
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
    /// A string with its escapes resolved.
    Text(String),
    /// An object, in the order its members were written.
    Object(Vec<(String, Json)>),
    /// An array.
    List(Vec<Json>),
    /// A number, a boolean or null, whose value this harness never reads.
    Other,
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
            Some(b't') => self.literal("true"),
            Some(b'f') => self.literal("false"),
            Some(b'n') => self.literal("null"),
            Some(byte) if byte == b'-' || byte.is_ascii_digit() => self.number(),
            Some(byte) => Err(format!(
                "unexpected {:?} at byte {}",
                char::from(byte),
                self.at
            )),
            None => Err(String::from("the text ends where a value was expected")),
        }
    }

    /// Reads a fixed word whose value this harness never reads.
    fn literal(&mut self, word: &str) -> Result<Json, String> {
        if self.bytes[self.at..].starts_with(word.as_bytes()) {
            self.at += word.len();
            return Ok(Json::Other);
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

    /// Reads a number without keeping its value.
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
        Ok(Json::Other)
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
    /// The compiled engine took the process down: a defect, not a difference.
    EngineCrash,
    /// No answer within the deadline.
    Timeout,
    /// Neither side answered.
    Unanswered,
    /// The harness itself could not put the question.
    Harness,
    /// The generator could not produce a program, with its own failure detail.
    Refused,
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

    /// A run the harness could not put to either side.
    fn harness(detail: String) -> Self {
        Self {
            rust: format!("<harness: {detail}>"),
            engine: format!("<harness: {detail}>"),
            verdict: Verdict::Harness,
            detail,
        }
    }

    /// A case the generator refused before any side ran.
    fn refused(detail: String) -> Self {
        Self {
            rust: format!("<refused: {detail}>"),
            engine: format!("<refused: {detail}>"),
            verdict: Verdict::Refused,
            detail,
        }
    }

    /// Runs one program and compares the answers.
    fn of(corpus: &Corpus, matrix: &Path, body: &str, index: u64, options: &Options) -> Self {
        if let Err(error) = corpus.put("ops", index, body) {
            return Self::harness(error);
        }
        match drive(matrix, &corpus.dir, Side::Both, options.timeout) {
            MatrixRun::Answered { rust, engine } => classify(rust, engine),
            MatrixRun::Unreadable { detail } => Self::harness(detail),
            MatrixRun::Hung { detail } => Self::lost(Verdict::Timeout, detail),
            MatrixRun::Died { signal, detail } => {
                Self::attribute(corpus, matrix, options, signal, detail)
            }
        }
    }

    /// Says which side died when the two sides in one process do.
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
            MatrixRun::Answered { rust: answer, .. } => rust = answer,
            MatrixRun::Hung { detail } => return Self::lost(Verdict::Timeout, detail),
            MatrixRun::Unreadable { detail } => return Self::harness(detail),
            MatrixRun::Died { .. } => died_side = Some(Side::Rust),
        }
        if died_side.is_none() {
            match drive(matrix, &corpus.dir, Side::Compiled, options.timeout) {
                MatrixRun::Answered { engine: answer, .. } => engine = answer,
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

/// Whether a run is a finding: a difference, our own death, or a hang.
fn is_finding(run: &CaseRun) -> bool {
    match run.verdict {
        Verdict::Diverge | Verdict::RustCrash | Verdict::Timeout => true,
        Verdict::Same
        | Verdict::EngineCrash
        | Verdict::Unanswered
        | Verdict::Harness
        | Verdict::Refused => false,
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
        Verdict::Harness => "unanswered",
        Verdict::Refused => "refused",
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
                (
                    Answer::Raised(rust_class, rust_kind, rust_message),
                    Answer::Raised(engine_class, engine_kind, engine_message),
                ) => {
                    if rust_class != engine_class || rust_kind != engine_kind {
                        "raise-class"
                    } else if rust_message != engine_message {
                        "raise-message"
                    } else {
                        "raise-other"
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
    Raised(&'a str, &'a str, &'a str),
    /// Anything else.
    Other,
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
            let (Some(class), Some(message_kind), Some(message)) =
                (parts.next(), parts.next(), parts.next())
            else {
                return Answer::Other;
            };
            return Answer::Raised(class, message_kind, message);
        }
        Answer::Other
    }
}

impl PartialEq for Answer<'_> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Answer::Ok(a, b), Answer::Ok(c, d)) => a == c && b == d,
            (Answer::Raised(a, b, c), Answer::Raised(d, e, f)) => a == d && b == e && c == f,
            (Answer::Other, Answer::Other) => true,
            _ => false,
        }
    }
}

// ----------------------------------------------------------------- the random

/// A splitmix64 stream: deterministic, seedable and dependency-free.
struct Rng {
    /// The stream's state.
    state: u64,
}

/// A generator draw that cannot be used as an index.
struct GeneratorError {
    /// Why the draw cannot be used.
    detail: String,
}

impl std::fmt::Display for GeneratorError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.detail)
    }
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

    /// A value below `bound`, or the conversion failure that prevented one.
    fn below(&mut self, bound: usize) -> Result<usize, GeneratorError> {
        if bound <= 1 {
            return Ok(0);
        }
        let bound = match u64::try_from(bound) {
            Ok(bound) => bound,
            Err(error) => {
                return Err(GeneratorError {
                    detail: format!("the generator bound {bound} is not a u64: {error}"),
                });
            }
        };
        let draw = self.next() % bound;
        match usize::try_from(draw) {
            Ok(value) => Ok(value),
            Err(error) => Err(GeneratorError {
                detail: format!("the generator draw {draw} is not a usize: {error}"),
            }),
        }
    }

    /// One of `items`, or the failure that prevented an index.
    fn pick<'a, T>(&mut self, items: &'a [T]) -> Result<&'a T, GeneratorError> {
        let index = self.below(items.len())?;
        Ok(&items[index])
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

/// The stream of one case: a function of the seed and the index alone.
fn case_rng(seed: u64, index: u64) -> Rng {
    let mut stream = Rng::new(seed);
    stream.state = mix(stream.state ^ mix(index.wrapping_add(1)));
    stream.next();
    stream
}

// --------------------------------------------------------------- the fixtures

/// One handle in the pool.
struct Receiver {
    /// The script name of the handle.
    name: &'static str,
    /// The family of the value it holds.
    label: &'static str,
    /// Whether a member write is allowed on it.
    writable: bool,
    /// Whether it can be the destination of a container assignment.
    container: bool,
    /// Whether it may be invalidated.
    invalidatable: bool,
    /// Whether the class-name probe is withheld from this handle.
    ///
    /// Temporary: withheld from the class object while `ScriptClass instanceof
    /// "ScriptClass"` differs between the two sides. Remove this flag and the
    /// `withNames` branch when that fix lands, in the same change; an exclusion
    /// must not outlive the divergence it hides.
    class_object: bool,
}

/// The pool: every handle the operations and the observation can reach.
const RECEIVERS: &[Receiver] = &[
    Receiver {
        name: "r0",
        label: "class",
        writable: false,
        container: false,
        invalidatable: false,
        class_object: true,
    },
    Receiver {
        name: "r1",
        label: "array-instance",
        writable: true,
        container: true,
        invalidatable: true,
        class_object: false,
    },
    Receiver {
        name: "r2",
        label: "dictionary-instance",
        writable: true,
        container: true,
        invalidatable: true,
        class_object: false,
    },
    Receiver {
        name: "r3",
        label: "date-instance",
        writable: true,
        container: false,
        invalidatable: true,
        class_object: false,
    },
    Receiver {
        name: "r4",
        label: "regexp-instance",
        writable: true,
        container: false,
        invalidatable: true,
        class_object: false,
    },
    Receiver {
        name: "r5",
        label: "script-instance",
        writable: true,
        container: false,
        invalidatable: true,
        class_object: false,
    },
    Receiver {
        name: "r6",
        label: "native-subclass",
        writable: true,
        container: true,
        invalidatable: true,
        class_object: false,
    },
    Receiver {
        name: "r7",
        label: "dictionary",
        writable: true,
        container: true,
        invalidatable: true,
        class_object: false,
    },
    Receiver {
        name: "r8",
        label: "array",
        writable: true,
        container: true,
        invalidatable: true,
        class_object: false,
    },
    Receiver {
        name: "r9",
        label: "octet",
        writable: false,
        container: false,
        invalidatable: false,
        class_object: false,
    },
    Receiver {
        name: "r10",
        label: "text",
        writable: false,
        container: false,
        invalidatable: false,
        class_object: false,
    },
    Receiver {
        name: "r11",
        label: "function",
        writable: true,
        container: false,
        invalidatable: false,
        class_object: false,
    },
    Receiver {
        name: "r12",
        label: "closure",
        writable: true,
        container: false,
        invalidatable: false,
        class_object: false,
    },
    Receiver {
        name: "r13",
        label: "null",
        writable: false,
        container: false,
        invalidatable: false,
        class_object: false,
    },
    Receiver {
        name: "r14",
        label: "void",
        writable: false,
        container: false,
        invalidatable: false,
        class_object: false,
    },
];

/// The fixture. State lives on the global object because a function body in a
/// reporter block does not capture a `var` declared beside it.
const FIXTURE: &[&str] = &[
    HELPER,
    "global._ofTrace = \"\";",
    "global._ofDesc = function(v) {",
    "    var k = typeof v;",
    "    if (k == \"Integer\" || k == \"Real\" || k == \"String\") { return k + \":\" + v; }",
    "    if (k == \"Octet\") { return k + \":<octet>\"; }",
    "    return k + \":<value>\";",
    "};",
    "global._ofRec = function(tag, v) {",
    "    var text = \"!notext\";",
    "    try { text = global._ofDesc(v); } catch (_ofInner) { text = \"!notext\"; }",
    "    global._ofTrace += tag + \"=\" + text + \";\";",
    "};",
    "global._ofRaise = function(tag, e) {",
    "    var k = typeof e;",
    "    var m = \"!none\";",
    "    if (k == \"Object\") {",
    "        try { m = global._ofDesc(e.message); } catch (_ofInner2) { m = \"!nomsg\"; }",
    "    } else {",
    "        try { m = global._ofDesc(e); } catch (_ofInner3) { m = \"!nomsg\"; }",
    "    }",
    "    global._ofTrace += tag + \"!raise=\" + k + \":\" + m + \";\";",
    "};",
    "global._ofClasses = [\"Object\", \"Array\", \"Dictionary\", \"Date\", \"RegExp\", \"Exception\", \"Function\", \"ScriptClass\", \"NativeChild\"];",
    "global._ofKeys = [\"z\", \"b\", \"a\", \"k\", \"p\", \"x\", \"y\", \"0\", \"1\"];",
    "global._ofKeys.sort(function(l, r) { return l > r; });",
    "global._ofObserve = function(tag, obj, withNames) {",
    "    var line = tag + \"{\";",
    "    try { line += \"kind=\" + global._ofDesc(obj); } catch (_ofE1) { line += \"kind=!raise\"; }",
    "    try { line += \"|valid=\" + (isvalid obj); } catch (_ofE2) { line += \"|valid=!raise\"; }",
    "    if (withNames) {",
    "        var names = \"\";",
    "        for (var ci = 0; ci < global._ofClasses.count; ci++) {",
    "            try { if (obj instanceof global._ofClasses[ci]) { names += global._ofClasses[ci] + \",\"; } } catch (_ofE3) { names += \"!\" + global._ofClasses[ci] + \",\"; }",
    "        }",
    "        line += \"|classes=\" + names;",
    "    } else {",
    "        line += \"|classes=!skipped\";",
    "    }",
    "    var counts = \"\";",
    "    try { var ofCount = obj.count; if (typeof ofCount == \"Octet\") { counts += \"Octet\"; } else { counts += \"\" + ofCount; } } catch (_ofE4) { counts += \"!raise\"; }",
    "    line += \"|count=\" + counts;",
    "    var keys = \"\";",
    "    for (var ki = 0; ki < global._ofKeys.count; ki++) {",
    "        try { if (global._ofKeys[ki] in obj) { keys += global._ofKeys[ki] + \",\"; } } catch (_ofE5) { keys += \"!\" + global._ofKeys[ki] + \",\"; }",
    "    }",
    "    line += \"|keys=\" + keys;",
    "    var vals = \"\";",
    "    for (var vi = 0; vi < global._ofKeys.count; vi++) {",
    "        try { vals += global._ofKeys[vi] + \":\" + global._ofDesc(obj[global._ofKeys[vi]]) + \",\"; } catch (_ofE6) { vals += global._ofKeys[vi] + \":!raise,\"; }",
    "    }",
    "    line += \"|vals=\" + vals + \"}\";",
    "    return line;",
    "};",
    "class ScriptClass {",
    "    function ScriptClass() { this.k = 1; this.g = 0; }",
    "    function bump(x) { this.k += x; return this.k; }",
    "    property p { getter { this.g += 1; return this.k + this.g; } setter(v) { this.k = v; } }",
    "}",
    "class NativeChild extends Dictionary {",
    "    function NativeChild() { this.tag = \"child\"; }",
    "}",
    "var r0 = ScriptClass;",
    "var r1 = new Array();",
    "var r2 = new Dictionary();",
    "var r3 = new Date(0);",
    "var r4 = new RegExp(\"a\");",
    "var r5 = new ScriptClass();",
    "var r6 = new NativeChild();",
    "var r7 = new Dictionary();",
    "var r8 = new Array();",
    "var r9 = <% 41 42 %>;",
    "var r10 = \"abc\";",
    "var r11 = function(x) { return x; };",
    "global._ofCaptured = 9;",
    "var r12 = function() { global._ofCaptured += 1; return global._ofCaptured; };",
    "var r13 = null;",
    "var r14 = void;",
    "r1.push(1); r1.push(2); r2.a = 3; r7.b = 4; r8[0] = \"x\";",
];

/// Builds the final observation line: every handle, in pool order.
///
/// The class-object exclusion here is temporary; see `Receiver::class_object`.
fn observation() -> String {
    let mut line = String::from("out = \"trace{\" + global._ofTrace + \"}obs{\"");
    for receiver in RECEIVERS {
        let names = if receiver.class_object { 0 } else { 1 };
        let _ = write!(
            line,
            " + global._ofObserve(\"{}\", {}, {names})",
            receiver.name, receiver.name
        );
    }
    line.push_str(" + \"}\";");
    line
}

// --------------------------------------------------------------- the families

/// The name a family is reported by and the function that emits one step.
///
/// A failure to draw an index is returned, not turned into an operand.
type Family = fn(&mut Rng, usize, usize) -> Result<(&'static str, String), GeneratorError>;

/// All operation families, in report order.
const FAMILIES: &[(&str, Family)] = &[
    ("read-member", family_read),
    ("write-member", family_write),
    ("delete-member", family_delete),
    ("call-member", family_call),
    ("call-incontextof", family_context),
    ("assign-container", family_assign),
    ("invalidate", family_invalidate),
    ("typeops", family_typeops),
    ("native-call", family_native),
    ("class-patch", family_patch),
    ("property-clear", family_property),
    ("identity", family_identity),
];

/// The members a read, a write or a delete can name.
const MEMBERS: &[&str] = &[
    "k", "g", "a", "b", "tag", "p", "count", "length", "missing", "0", "1",
];

/// The calls a receiver can be asked to answer, with one argument shape each.
const CALLS: &[(&str, &str)] = &[
    ("bump", "w(1)"),
    ("bump", "w(-1)"),
    ("push", "w(7)"),
    ("pop", ""),
    ("join", "w(\",\")"),
    ("indexOf", "w(\"a\")"),
    ("test", "w(\"a\")"),
    ("getTime", ""),
    ("toString", ""),
    ("assign", "w(new Dictionary())"),
    ("clear", ""),
    ("sort", "function(l, r) { return l > r; }"),
    ("missing", "w(1)"),
];

/// Native members invoked through an explicit class object and receiver.
const CONTEXT_CALLS: &[(&str, &str, &str)] = &[
    ("Array", "push", "w(7)"),
    ("Array", "join", "w(\",\")"),
    ("Array", "pop", ""),
    ("Dictionary", "assign", "w(new Dictionary())"),
    ("Dictionary", "clear", ""),
    ("RegExp", "test", "w(\"a\")"),
    ("Date", "getTime", ""),
    ("ScriptClass", "bump", "w(1)"),
];

/// Classes whose container assignment can be asked to copy into a handle.
const CONTAINER_CLASSES: &[&str] = &["Dictionary", "Array"];

/// The shapes an argument to a member call can take.
const ARG_SHAPES: &[&str] = &[
    "w(1)",
    "w(-1)",
    "w(0)",
    "w(1.5)",
    "w(\"k\")",
    "w(\"\")",
    "w(<% 41 42 %>)",
    "void",
    "null",
    "w(new Dictionary())",
    "w(new Array())",
    "w(function(x) { return x; })",
    "r5",
    "r2",
    "r1",
];

/// Native calls that receive an object from the pool.
const NATIVE_CALLS: &[&str] = &[
    "Math.abs({a})",
    "Math.floor({a})",
    "new RegExp({a})",
    "Math.sqrt({a})",
];

/// Members a class can be patched with after an instance exists.
const PATCH_MEMBERS: &[&str] = &["bump", "extra", "missing"];

/// The class names a membership and class test can ask about.
const TEST_CLASSES: &[&str] = &[
    "Object",
    "Array",
    "Dictionary",
    "Date",
    "RegExp",
    "ScriptClass",
];

/// The keys an `in` test can ask about.
const TEST_KEYS: &[&str] = &["k", "p", "a", "missing"];

/// A member expression: an identifier is dotted, a numeric key is indexed.
fn member_expr(member: &str) -> String {
    if member.bytes().all(|byte| byte.is_ascii_digit()) {
        format!("[{member}]")
    } else {
        format!(".{member}")
    }
}

/// An argument expression, nested up to `max_depth` times so literals are not
/// folded and the call goes through the executor.
fn argument(rng: &mut Rng, max_depth: usize) -> Result<String, GeneratorError> {
    let mut text = (*rng.pick(ARG_SHAPES)?).to_owned();
    let wraps = 1 + rng.below(max_depth.max(1))?;
    for _ in 0..wraps {
        text = format!("w({text})");
    }
    Ok(text)
}

/// One guarded operation: a raise is recorded and the next step still runs.
fn guarded(step: usize, tag: &str, body: &str) -> String {
    format!("try {{ {body} }} catch (_ofOp{step}) {{ global._ofRaise(\"{tag}\", _ofOp{step}); }}")
}

/// Reading a member of any handle.
fn family_read(
    rng: &mut Rng,
    step: usize,
    _max_depth: usize,
) -> Result<(&'static str, String), GeneratorError> {
    let receiver = rng.pick(RECEIVERS)?.name;
    let member = member_expr(rng.pick(MEMBERS)?);
    let line = format!(
        "global._ofRec(\"read\", {receiver}{member}); global._ofRec(\"typeof\", typeof {receiver}{member});"
    );
    Ok(("read-member", guarded(step, "read", &line)))
}

/// Writing a member of a throwaway instance, never of a class object.
fn family_write(
    rng: &mut Rng,
    step: usize,
    max_depth: usize,
) -> Result<(&'static str, String), GeneratorError> {
    let writable: Vec<&Receiver> = RECEIVERS.iter().filter(|item| item.writable).collect();
    let receiver = rng.pick(&writable)?.name;
    let member = member_expr(rng.pick(MEMBERS)?);
    let value = argument(rng, max_depth)?;
    let line =
        format!("{receiver}{member} = {value}; global._ofRec(\"write\", {receiver}{member});");
    Ok(("write-member", guarded(step, "write", &line)))
}

/// Deleting a member and reading it back.
fn family_delete(
    rng: &mut Rng,
    step: usize,
    _max_depth: usize,
) -> Result<(&'static str, String), GeneratorError> {
    let writable: Vec<&Receiver> = RECEIVERS.iter().filter(|item| item.writable).collect();
    let receiver = rng.pick(&writable)?.name;
    let member = member_expr(rng.pick(MEMBERS)?);
    let line =
        format!("delete {receiver}{member}; global._ofRec(\"delete\", typeof {receiver}{member});");
    Ok(("delete-member", guarded(step, "delete", &line)))
}

/// Calling a member with one of the argument shapes.
fn family_call(
    rng: &mut Rng,
    step: usize,
    _max_depth: usize,
) -> Result<(&'static str, String), GeneratorError> {
    let receiver = rng.pick(RECEIVERS)?.name;
    let (member, args) = rng.pick(CALLS)?;
    let line = format!("global._ofRec(\"call\", {receiver}.{member}({args}));");
    Ok(("call-member", guarded(step, "call", &line)))
}

/// Calling a class's member with an explicit receiver.
fn family_context(
    rng: &mut Rng,
    step: usize,
    _max_depth: usize,
) -> Result<(&'static str, String), GeneratorError> {
    let receiver = rng.pick(RECEIVERS)?.name;
    let (owner, member, args) = rng.pick(CONTEXT_CALLS)?;
    let line =
        format!("global._ofRec(\"context\", ({owner}.{member} incontextof {receiver})({args}));");
    Ok(("call-incontextof", guarded(step, "context", &line)))
}

/// Assigning one container into another and reading the result back.
fn family_assign(
    rng: &mut Rng,
    step: usize,
    _max_depth: usize,
) -> Result<(&'static str, String), GeneratorError> {
    let containers: Vec<&Receiver> = RECEIVERS.iter().filter(|item| item.container).collect();
    let destination = rng.pick(&containers)?.name;
    let source = rng.pick(&containers)?.name;
    let owner = rng.pick(CONTAINER_CLASSES)?;
    let line = format!(
        "global._ofRec(\"assign\", ({owner}.assign incontextof {destination})({source})); global._ofRec(\"assign-count\", {destination}.count);"
    );
    Ok(("assign-container", guarded(step, "assign", &line)))
}

/// Invalidating an instance while other handles are still held.
fn family_invalidate(
    rng: &mut Rng,
    step: usize,
    _max_depth: usize,
) -> Result<(&'static str, String), GeneratorError> {
    let candidates: Vec<&Receiver> = RECEIVERS.iter().filter(|item| item.invalidatable).collect();
    let receiver = rng.pick(&candidates)?.name;
    let line = format!(
        "invalidate {receiver}; global._ofRec(\"invalid\", isvalid {receiver}); global._ofRec(\"invalid-member\", {receiver}.k);"
    );
    Ok(("invalidate", guarded(step, "invalid", &line)))
}

/// `typeof`, `in` and `instanceof` over one handle.
fn family_typeops(
    rng: &mut Rng,
    step: usize,
    _max_depth: usize,
) -> Result<(&'static str, String), GeneratorError> {
    let receiver = rng.pick(RECEIVERS)?.name;
    let key = rng.pick(TEST_KEYS)?;
    let class = rng.pick(TEST_CLASSES)?;
    let line = format!(
        "global._ofRec(\"typeops\", typeof {receiver} + \"|\" + (\"{key}\" in {receiver}) + \"|\" + ({receiver} instanceof \"{class}\"));"
    );
    Ok(("typeops", guarded(step, "typeops", &line)))
}

/// Passing a handle to a native and recording its answer.
fn family_native(
    rng: &mut Rng,
    step: usize,
    max_depth: usize,
) -> Result<(&'static str, String), GeneratorError> {
    let argument = argument(rng, max_depth)?;
    // Adding an octet and a text makes the compiled engine corrupt its
    // exception state, so those two operands are not paired here.
    let octet_argument = argument.contains("<%");
    let text_argument = argument.contains('"');
    let choices: Vec<&Receiver> = RECEIVERS
        .iter()
        .filter(|item| {
            !((item.name == "r9" && text_argument) || (item.name == "r10" && octet_argument))
        })
        .collect();
    let receiver = rng.pick(&choices)?.name;
    let template = rng.pick(NATIVE_CALLS)?;
    let call = template.replace("{a}", &format!("{receiver} + {argument}"));
    let line = format!("global._ofRec(\"native\", {call});");
    Ok(("native-call", guarded(step, "native", &line)))
}

/// Patching a class after an instance exists, then asking both instances.
fn family_patch(
    rng: &mut Rng,
    step: usize,
    max_depth: usize,
) -> Result<(&'static str, String), GeneratorError> {
    let member = rng.pick(PATCH_MEMBERS)?;
    let value = if rng.chance(60) {
        String::from("function(x) { return 7; }")
    } else {
        argument(rng, max_depth)?
    };
    let line = format!(
        "global._ofRec(\"patch-before\", r5.{member}(w(1))); ScriptClass.{member} = {value}; global._ofRec(\"patch-class\", ScriptClass.{member}); global._ofRec(\"patch-old\", r5.{member}(w(1))); global._ofRec(\"patch-new\", (new ScriptClass()).{member}(w(1)));"
    );
    Ok(("class-patch", guarded(step, "patch", &line)))
}

/// Deleting a getter property and re-adding it as a plain member.
fn family_property(
    rng: &mut Rng,
    step: usize,
    max_depth: usize,
) -> Result<(&'static str, String), GeneratorError> {
    let value = argument(rng, max_depth)?;
    let line = format!(
        "global._ofRec(\"prop-before\", r5.p); delete r5.p; global._ofRec(\"prop-deleted\", typeof r5.p); r5.p = {value}; global._ofRec(\"prop-readded\", r5.p);"
    );
    Ok(("property-clear", guarded(step, "property", &line)))
}

/// Comparing two handles with the strict identity operator.
fn family_identity(
    rng: &mut Rng,
    step: usize,
    _max_depth: usize,
) -> Result<(&'static str, String), GeneratorError> {
    let left = rng.pick(RECEIVERS)?.name;
    let right = rng.pick(RECEIVERS)?.name;
    let line = format!(
        "global._ofRec(\"identity\", ({left} === {right}) + \"|\" + ({left} === {left}) + \"|\" + ({right} === {right}));"
    );
    Ok(("identity", guarded(step, "identity", &line)))
}

/// Bumped whenever a family, a table, the fixture or the observation changes.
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
    feed(&mut hash, HELPER.as_bytes());
    for (name, _family) in FAMILIES {
        feed(&mut hash, name.as_bytes());
    }
    for table in [
        MEMBERS,
        ARG_SHAPES,
        CONTAINER_CLASSES,
        PATCH_MEMBERS,
        TEST_CLASSES,
        TEST_KEYS,
    ] {
        feed_table(&mut hash, table);
    }
    for (member, args) in CALLS {
        feed(&mut hash, member.as_bytes());
        feed(&mut hash, args.as_bytes());
    }
    for (owner, member, args) in CONTEXT_CALLS {
        feed(&mut hash, owner.as_bytes());
        feed(&mut hash, member.as_bytes());
        feed(&mut hash, args.as_bytes());
    }
    for template in NATIVE_CALLS {
        feed(&mut hash, template.as_bytes());
    }
    for receiver in RECEIVERS {
        feed(&mut hash, receiver.name.as_bytes());
        feed(&mut hash, receiver.label.as_bytes());
    }
    for line in FIXTURE {
        feed(&mut hash, line.as_bytes());
    }
    feed(&mut hash, observation().as_bytes());
    format!("{hash:016x}")
}

/// One generated program: its fixture, its operations and its observation.
struct Program {
    /// The families that occur in the sequence, in report order.
    families: Vec<&'static str>,
    /// Every line of the script.
    lines: Vec<String>,
    /// The index of the first operation line.
    op_start: usize,
    /// The index just past the last operation line.
    op_end: usize,
}

impl Program {
    /// The script text.
    fn text(&self) -> String {
        self.lines.join("\n")
    }
}

/// Generates one program from the seed, the index and the depth.
fn generate(seed: u64, index: u64, max_depth: usize) -> Result<Program, GeneratorError> {
    let mut rng = case_rng(seed, index);
    let depth = max_depth.max(1);
    let steps = 2 + rng.below(11.min(3 * depth + 2))?;
    let mut lines: Vec<String> = FIXTURE.iter().map(|line| (*line).to_owned()).collect();
    let op_start = lines.len();
    let mut seen: BTreeSet<&'static str> = BTreeSet::new();
    for step in 0..steps {
        let family = FAMILIES[rng.below(FAMILIES.len())?].1;
        let (name, line) = family(&mut rng, step, depth)?;
        seen.insert(name);
        lines.push(format!("// step {step:02} family={name}"));
        lines.push(line);
    }
    let op_end = lines.len();
    lines.push(observation());
    Ok(Program {
        families: {
            let mut order: Vec<&'static str> = Vec::with_capacity(seen.len());
            for (name, _family) in FAMILIES {
                if seen.contains(name) {
                    order.push(name);
                }
            }
            order
        },
        lines,
        op_start,
        op_end,
    })
}

// ------------------------------------------------------------------ a campaign

/// One case that is a finding.
struct Finding {
    /// The campaign seed.
    seed: u64,
    /// The case's index in the campaign.
    index: u64,
    /// The families that occur in the program.
    families: Vec<&'static str>,
    /// The program as generated.
    program: String,
    /// The program with the operations it does not need dropped.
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
    /// Cases where the Rust side died.
    rust_crash: usize,
    /// Cases where the compiled side died.
    engine_crash: usize,
    /// Cases where neither side died alone.
    engine_crash_unattributed: usize,
    /// Cases that outlived the deadline.
    hang: usize,
    /// Cases where neither side answered.
    unanswered: usize,
    /// Cases the front end refused, which are generator faults.
    refused: usize,
    /// Cases the harness could not run at all.
    harness: usize,
    /// Per family: findings, compiled-side crashes and cases seen.
    families: BTreeMap<&'static str, (usize, usize, usize)>,
}

impl Counts {
    /// Adds one case the generator refused before any side ran.
    fn add_refused(&mut self) {
        self.cases += 1;
        self.refused += 1;
    }

    /// Adds one case, counting every family that occurs in its sequence.
    fn add(&mut self, program: &Program, run: &CaseRun, refused: bool) {
        self.cases += 1;
        for family in &program.families {
            let entry = self.families.entry(family).or_insert((0, 0, 0));
            entry.2 += 1;
            if is_finding(run) {
                entry.0 += 1;
            }
            if run.verdict == Verdict::EngineCrash {
                entry.1 += 1;
            }
        }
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
            Verdict::Refused => self.refused += 1,
        }
    }

    /// Every case that is a finding.
    fn findings(&self) -> usize {
        self.diverge + self.rust_crash + self.hang
    }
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
    let mut scripts: Vec<(u64, Vec<&'static str>, String)> = Vec::new();
    let mut halted_at: Option<u64> = None;
    for index in 0..options.cases {
        let program = match generate(options.seed, index, options.max_depth) {
            Ok(program) => program,
            Err(error) => {
                let detail = format!("the generator refused {}:{index}: {error}", options.seed);
                let run = CaseRun::refused(detail.clone());
                if options.show_script {
                    println!(
                        "// verdict: {} detail: {}",
                        verdict_word(run.verdict),
                        visible(&run.detail)
                    );
                }
                if refused.len() < 8 {
                    refused.push((index, detail));
                }
                counts.add_refused();
                continue;
            }
        };
        let body = program.text();
        if options.show_script {
            if options.json {
                scripts.push((index, program.families.clone(), body.clone()));
            }
            println!(
                "// script seed:index = {}:{} max-depth {} families {} generator {}",
                options.seed,
                index,
                options.max_depth,
                program.families.join(","),
                generator_digest()
            );
            println!("{body}");
        }
        let run = CaseRun::of(&corpus, &options.matrix, &body, index, options);
        if options.show_script {
            println!("// verdict: {}", verdict_word(run.verdict));
            println!("// rust: {}", visible(&run.rust));
            println!("// engine: {}", visible(&run.engine));
        }
        let refused_here = run.rust.starts_with("noanswer|!failed:Syntax error")
            || run.engine.starts_with("noanswer|!failed:Syntax error");
        if refused_here && refused.len() < 8 {
            refused.push((index, run.rust.clone()));
        }
        counts.add(&program, &run, refused_here);
        let hung = run.verdict == Verdict::Timeout;
        let defect = run.verdict == Verdict::EngineCrash;
        if is_finding(&run) || defect {
            let minimal = if options.shrink {
                shrink(&corpus, &program, &run, options)
            } else {
                body.clone()
            };
            let finding = Finding {
                seed: options.seed,
                index,
                families: program.families.clone(),
                program: body,
                minimal,
                run,
            };
            if defect {
                defects.push(finding);
            } else {
                findings.push(finding);
            }
        }
        if hung && options.hang_budget > 0 && counts.hang >= options.hang_budget {
            halted_at = Some(index);
            break;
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
                if let Err(error) = fs::write(path, &report) {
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
        "object_fuzz: seed {}, {} case(s) run, max-depth {}, {} ms per case, {} group(s), generator {}",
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
        counts.engine_crash, counts.engine_crash_unattributed, counts.harness
    );
    println!();
    println!("family            findings  crashes / run");
    for (name, _family) in FAMILIES {
        match counts.families.get(name).copied() {
            Some((found, crashed, run)) => {
                println!("  {name:<16} {found:>4} {crashed:>8} / {run}");
            }
            None => println!("  {name:<16} not drawn"),
        }
    }
    if !refused.is_empty() {
        println!();
        println!("the front end refused these, so the generator, not the engine, is wrong:");
        for (index, answer) in refused {
            println!("  seed:index = {}:{index}  {answer}", options.seed);
        }
    }
    let shown = if options.limit == 0 {
        groups.len()
    } else {
        options.limit.min(groups.len())
    };
    for (number, group) in groups.iter().take(shown).enumerate() {
        let first = group.members[0];
        println!();
        println!(
            "FINDING {} — {} case(s), {}, families {}",
            number + 1,
            group.members.len(),
            group.label,
            first.families.join(",")
        );
        println!("  rust  : {}", visible(&first.run.rust));
        println!("  engine: {}", visible(&first.run.engine));
        println!(
            "  replay: object_fuzz --replay {}:{}:{} --max-depth {}",
            first.seed,
            first.index,
            generator_digest(),
            options.max_depth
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
                "  also {}:{} [{} | {}]",
                member.seed,
                member.index,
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
                .filter(|defect| signature(&defect.run) == *shape)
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

/// Reduces a program by dropping operation pairs it does not need.
fn shrink(corpus: &Corpus, program: &Program, run: &CaseRun, options: &Options) -> String {
    let wanted = (label(run), signature(run));
    let mut lines = program.lines.clone();
    let mut end = program.op_end;
    if end <= program.op_start {
        return program.text();
    }
    let mut pass = 0;
    while pass < 4 {
        let mut dropped = false;
        let mut at = program.op_start;
        while at + 1 < end {
            let mut shorter = lines.clone();
            shorter.remove(at);
            shorter.remove(at);
            let text = shorter.join("\n");
            let attempt = CaseRun::of(corpus, &options.matrix, &text, 0, options);
            if label(&attempt) == wanted.0 && signature(&attempt) == wanted.1 {
                lines = shorter;
                end -= 2;
                dropped = true;
            } else {
                at += 2;
            }
        }
        if !dropped {
            break;
        }
        pass += 1;
    }
    lines.join("\n")
}

// ------------------------------------------------------------------ the report

/// The machine's load, which decides whether a timing means anything.
fn load_average() -> String {
    match fs::read_to_string("/proc/loadavg") {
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
fn append_summary(path: &Path, line: &str) -> Result<(), String> {
    let mut file = fs::OpenOptions::new()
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
    scripts: &[(u64, Vec<&'static str>, String)],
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
    text.push_str(",\"families\":{");
    for (position, (name, _family)) in FAMILIES.iter().enumerate() {
        if position > 0 {
            text.push(',');
        }
        match counts.families.get(name).copied() {
            Some((found, crashed, run)) => {
                let _ = write!(
                    text,
                    "{}:{{\"findings\":{},\"crashes\":{},\"run\":{}}}",
                    json_string(name),
                    found,
                    crashed,
                    run
                );
            }
            None => {
                let _ = write!(text, "{}=null", json_string(name));
            }
        }
    }
    text.push('}');
    text.push_str(",\"refused\":[");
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
            "{{\"label\":{},\"count\":{},\"rust\":{},\"engine\":{},\"seed\":{},\"index\":{},\"families\":{},\"minimal\":{},\"program\":{}}}",
            json_string(group.label),
            group.members.len(),
            json_string(&first.run.rust),
            json_string(&first.run.engine),
            first.seed,
            first.index,
            json_string(&first.families.join(",")),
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
            "{{\"seed\":{},\"index\":{},\"families\":{},\"label\":{},\"verdict\":{},\"rust\":{},\"engine\":{},\"detail\":{},\"minimal\":{},\"program\":{}}}",
            finding.seed,
            finding.index,
            json_string(&finding.families.join(",")),
            json_string(label(&finding.run)),
            json_string(verdict_word(finding.run.verdict)),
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
            "{{\"seed\":{},\"index\":{},\"families\":{},\"label\":{},\"rust\":{},\"engine\":{},\"detail\":{},\"minimal\":{},\"program\":{}}}",
            defect.seed,
            defect.index,
            json_string(&defect.families.join(",")),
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
        for (position, (index, families, program)) in scripts.iter().enumerate() {
            if position > 0 {
                text.push(',');
            }
            let _ = write!(
                text,
                "{{\"index\":{index},\"families\":{},\"program\":{}}}",
                json_string(&families.join(",")),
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
        Verdict::Unanswered | Verdict::Harness => "unanswered",
        Verdict::Refused => "refused",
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

// ---------------------------------------------------------------- replay modes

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
    let program = match generate(seed, index, options.max_depth) {
        Ok(program) => program,
        Err(error) => {
            report_error(&format!("the generator refused {seed}:{index}: {error}"));
            return ExitCode::FAILURE;
        }
    };
    let body = program.text();
    println!(
        "// replay: seed:index = {seed}:{index}, max-depth {}, generator {current}",
        options.max_depth
    );
    println!("{body}");
    let corpus = match Corpus::new() {
        Ok(corpus) => corpus,
        Err(message) => {
            report_error(&message);
            return ExitCode::FAILURE;
        }
    };
    let run = CaseRun::of(&corpus, &options.matrix, &body, index, options);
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
    let run = CaseRun::of(&corpus, &options.matrix, &body, 0, options);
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
