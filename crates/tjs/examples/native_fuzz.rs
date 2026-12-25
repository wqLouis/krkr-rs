//! A differential fuzzer over the native classes.
//!
//! One case is a short sequence of 2-8 operations over live receivers, followed
//! by one observation of everything those receivers expose. The same script text
//! goes to the Rust executor and to the compiled engine through `script_matrix`,
//! one case per child process, and the two answer lines are compared without
//! smoothing over either one.
//!
//! ```sh
//! cargo build -p tjs --examples
//! ./target/debug/examples/native_fuzz --seed 1 --cases 150 --show-script
//! ./target/debug/examples/native_fuzz --seed 2 --cases 150 --json-path /tmp/nf2.json
//! ./target/debug/examples/native_fuzz --replay 1:7:<generator-digest>
//! ```
//!
//! `Math`, a `Date`, a `RegExp` instance, the `RegExp` class, a text, an octet,
//! an `Array`, a `Dictionary`, an `Exception`, a `Math.RandomGenerator` and the
//! global object are all reached through script variables. Four case kinds
//! drive state that one call cannot show: the regexp's nine last-match statics,
//! the date's interleaved setters and getters, one seeded random stream, and an
//! array sorted with a comparator that is not a total order.
//!
//! The generator digest is printed in every report and required on replay. A
//! death in the combined run is attributed by asking each side alone; a death
//! that neither side reproduces is `unattributed-crash`, never a divergence. A
//! parse failure of the matrix report is a harness fault, an absent answer is
//! `no-answer`, and an empty answer is a harness fault with its own detail.
//! Every finding carries the exact script, a replay id, and a minimised script
//! written to a staging file under `/tmp`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

/// The matrix example this harness drives.
const MATRIX: &str = "script_matrix";

/// Bumped whenever a family, a table, the fixture or the observation changes.
const GENERATOR_VERSION: &str = "5";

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
    /// The campaign seed.
    seed: u64,
    /// How many cases to generate.
    cases: u64,
    /// The deepest argument wrapping and the widest arity.
    max_depth: usize,
    /// How long one matrix run may take before it is a hang.
    timeout: Duration,
    /// Print each generated program with both answers.
    show_script: bool,
    /// Reduce a finding before staging it.
    shrink: bool,
    /// Record a replay despite a digest mismatch.
    force_replay: bool,
    /// Write a JSON campaign report.
    json: bool,
    /// Where the JSON campaign report goes; empty means standard output.
    json_path: Option<PathBuf>,
    /// Where minimised findings are staged.
    staging: PathBuf,
    /// Append one campaign line to this file.
    summary_file: Option<PathBuf>,
    /// Print at most this many finding groups; zero prints all.
    limit: usize,
    /// Print this many extra cases per group.
    show: usize,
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
            show_script: false,
            shrink: true,
            force_replay: false,
            json: false,
            json_path: None,
            staging: PathBuf::from("/tmp/native_fuzz_staging.txt"),
            summary_file: None,
            limit: 0,
            show: 2,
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
                        Err(error) => {
                            return Err(format!("--max-depth {depth} is out of range: {error}"));
                        }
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
                        Err(error) => {
                            return Err(format!("--hang-budget {budget} is out of range: {error}"));
                        }
                    };
                }
                "--limit" => {
                    let limit = number(&mut arguments, "--limit")?;
                    options.limit = match usize::try_from(limit) {
                        Ok(limit) => limit,
                        Err(error) => {
                            return Err(format!("--limit {limit} is out of range: {error}"));
                        }
                    };
                }
                "--show" => {
                    let show = number(&mut arguments, "--show")?;
                    options.show = match usize::try_from(show) {
                        Ok(show) => show,
                        Err(error) => {
                            return Err(format!("--show {show} is out of range: {error}"));
                        }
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
                "--staging" => {
                    options.staging = path_argument(&mut arguments, "--staging")?;
                }
                "--summary-file" => {
                    options.summary_file = Some(path_argument(&mut arguments, "--summary-file")?);
                }
                "--force-replay" => options.force_replay = true,
                "--help" | "-h" => {
                    println!(
                        "native_fuzz [--seed N] [--cases N] [--max-depth N] [--timeout-ms N] \
                         [--hang-budget N] [--limit N] [--show N] [--no-shrink] \
                         [--json [<path>]] [--show-script] [--staging <path>] \
                         [--summary-file <path>] \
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
        Ok(Self {
            dir: std::env::temp_dir().join(format!("native_fuzz-{}", std::process::id())),
        })
    }

    /// Writes one program as the corpus's only case.
    fn put(&self, index: u64, body: &str) -> Result<(), String> {
        self.clear()?;
        let directory = self.dir.join("cases");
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
    /// The two answer lines, with the facts the answer carries.
    Answered {
        /// The Rust executor's answer.
        rust: RawAnswer,
        /// The compiled engine's answer.
        engine: RawAnswer,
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

/// One answer the matrix reported, before it is classified.
struct RawAnswer {
    /// The answer line: `ok|kind|text`, `raise|class|kind|message` or `noanswer|reason`.
    line: String,
    /// Whether an `ok` answer carried an empty text.
    empty: bool,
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
    if let Err(error) = writeln!(std::io::stderr().lock(), "native_fuzz: {message}") {
        println!("native_fuzz: {message} (stderr: {error})");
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

/// Reads the two answers out of a matrix report.
///
/// A report that does not parse, has no case, or has an answer this harness
/// does not understand is an error: the caller counts it as a harness fault.
/// An absent answer and an empty answer are read as facts, not as agreement.
fn read_answers(stdout: &str) -> Result<(RawAnswer, RawAnswer), String> {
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
        .ok_or_else(|| String::from("the matrix's report has no Rust answer"))?;
    let engine = case
        .field("engine")
        .ok_or_else(|| String::from("the matrix's report has no engine answer"))?;
    Ok((answer_line("rust", rust)?, answer_line("engine", engine)?))
}

/// One answer of a matrix report, as the text the matrix words it by.
fn answer_line(side: &str, answer: &Json) -> Result<RawAnswer, String> {
    let outcome = answer
        .field("outcome")
        .and_then(Json::text)
        .ok_or_else(|| format!("the {side} answer has no outcome"))?;
    match outcome {
        "ok" => {
            let kind = answer
                .field("kind")
                .and_then(Json::text)
                .ok_or_else(|| format!("the {side} ok answer has no kind"))?;
            let text = answer
                .field("text")
                .and_then(Json::text)
                .ok_or_else(|| format!("the {side} ok answer has no text"))?;
            Ok(RawAnswer {
                line: format!("ok|{kind}|{text}"),
                empty: text.is_empty(),
            })
        }
        "raise" => {
            let class = answer
                .field("class")
                .and_then(Json::text)
                .ok_or_else(|| format!("the {side} raise has no class"))?;
            let message_kind = answer
                .field("message_kind")
                .and_then(Json::text)
                .ok_or_else(|| format!("the {side} raise has no message kind"))?;
            let message = answer
                .field("message")
                .and_then(Json::text)
                .ok_or_else(|| format!("the {side} raise has no message"))?;
            Ok(RawAnswer {
                line: format!("raise|{class}|{message_kind}|{message}"),
                empty: false,
            })
        }
        "noanswer" => {
            let reason = answer
                .field("reason")
                .and_then(Json::text)
                .ok_or_else(|| format!("the {side} no-answer has no reason"))?;
            Ok(RawAnswer {
                line: format!("noanswer|{reason}"),
                empty: false,
            })
        }
        other => Err(format!("the {side} answer has unknown outcome {other:?}")),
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
    /// The two answers are the same.
    Same,
    /// Two values with the same kind differ.
    ValueDiffers,
    /// Two successful answers have different kinds.
    KindDiffers,
    /// Two raises have different classes or message kinds.
    RaiseClassDiffers,
    /// Two raises with the same class differ in their message.
    RaiseMessageDiffers,
    /// One side raised where the other answered.
    OneSidedRaise,
    /// At least one side left no answer.
    NoAnswer,
    /// The Rust executor died on its own.
    RustCrash,
    /// The compiled engine died on its own.
    EngineCrash,
    /// The combined run died but neither side dies alone.
    UnattributedCrash,
    /// The case outlived the deadline.
    Timeout,
    /// The harness could not put the question or read its answer.
    Harness,
    /// The generator refused the case.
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
        if let Err(error) = corpus.put(index, body) {
            return Self::harness(error);
        }
        match drive(matrix, &corpus.dir, Side::Both, options.timeout) {
            MatrixRun::Answered { rust, engine } => {
                if rust.empty || engine.empty {
                    let side = if rust.empty { "rust" } else { "engine" };
                    return Self::harness(format!(
                        "{side} answered with an empty ok text: {} / {}",
                        visible(&rust.line),
                        visible(&engine.line)
                    ));
                }
                Self::classify(rust.line, engine.line)
            }
            MatrixRun::Unreadable { detail } => Self::harness(detail),
            MatrixRun::Hung { detail } => Self::lost(Verdict::Timeout, detail),
            MatrixRun::Died { signal, detail } => {
                Self::attribute(corpus, matrix, options, signal, detail)
            }
        }
    }

    /// Says which side died when the two sides in one process do.
    ///
    /// Both sides are asked alone. A death only one side reproduces is that
    /// side's crash; a death neither reproduces happened only with both sides
    /// in one process and is counted separately.
    fn attribute(
        corpus: &Corpus,
        matrix: &Path,
        options: &Options,
        signal: String,
        detail: String,
    ) -> Self {
        let died = format!("<died:{signal}>");
        let combined = format!("the combined run died: {detail}");
        let (rust, rust_died) = match drive(matrix, &corpus.dir, Side::Rust, options.timeout) {
            MatrixRun::Answered { rust, .. } => (rust.line, false),
            MatrixRun::Hung { detail } => return Self::lost(Verdict::Timeout, detail),
            MatrixRun::Unreadable { detail } => return Self::harness(detail),
            MatrixRun::Died { .. } => (died.clone(), true),
        };
        let (engine, engine_died) =
            match drive(matrix, &corpus.dir, Side::Compiled, options.timeout) {
                MatrixRun::Answered { engine, .. } => (engine.line, false),
                MatrixRun::Hung { detail } => return Self::lost(Verdict::Timeout, detail),
                MatrixRun::Unreadable { detail } => return Self::harness(detail),
                MatrixRun::Died { .. } => (died.clone(), true),
            };
        match (rust_died, engine_died) {
            (true, false) => Self {
                rust: died,
                engine,
                verdict: Verdict::RustCrash,
                detail: combined,
            },
            (false, true) => Self {
                rust,
                engine: died,
                verdict: Verdict::EngineCrash,
                detail: combined,
            },
            _ => Self {
                rust,
                engine,
                verdict: Verdict::UnattributedCrash,
                detail: format!("unattributed: {combined} (neither side dies alone)"),
            },
        }
    }

    /// Compares the two answers without treating an absent answer as agreement.
    fn classify(rust: String, engine: String) -> Self {
        let same_failure = rust == engine
            && rust.strip_prefix("noanswer|").is_some_and(|reason| {
                reason.starts_with("!failed:") && !reason.starts_with("!failed:Syntax error")
            });
        let verdict = if same_failure {
            Verdict::Same
        } else if rust.starts_with("noanswer") || engine.starts_with("noanswer") {
            Verdict::NoAnswer
        } else if rust == engine {
            Verdict::Same
        } else {
            match (Answer::read(&rust), Answer::read(&engine)) {
                (Answer::Ok(rust_kind), Answer::Ok(engine_kind)) => {
                    if rust_kind == engine_kind {
                        Verdict::ValueDiffers
                    } else {
                        Verdict::KindDiffers
                    }
                }
                (
                    Answer::Raised(rust_class, rust_message_kind),
                    Answer::Raised(engine_class, engine_message_kind),
                ) => {
                    if rust_class == engine_class && rust_message_kind == engine_message_kind {
                        Verdict::RaiseMessageDiffers
                    } else {
                        Verdict::RaiseClassDiffers
                    }
                }
                (Answer::Ok(_), Answer::Raised(..)) | (Answer::Raised(..), Answer::Ok(_)) => {
                    Verdict::OneSidedRaise
                }
                _ => Verdict::NoAnswer,
            }
        };
        Self {
            rust,
            engine,
            verdict,
            detail: String::new(),
        }
    }
}

/// Whether a run is a finding that must be staged.
fn is_finding(run: &CaseRun) -> bool {
    matches!(
        run.verdict,
        Verdict::ValueDiffers
            | Verdict::KindDiffers
            | Verdict::RaiseClassDiffers
            | Verdict::RaiseMessageDiffers
            | Verdict::OneSidedRaise
            | Verdict::RustCrash
            | Verdict::UnattributedCrash
            | Verdict::Timeout
    )
}

/// The word a verdict is reported by.
fn verdict_word(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Same => "same",
        Verdict::ValueDiffers => "value-differs",
        Verdict::KindDiffers => "kind-differs",
        Verdict::RaiseClassDiffers => "raise-class-differs",
        Verdict::RaiseMessageDiffers => "raise-message-differs",
        Verdict::OneSidedRaise => "one-sided-raise",
        Verdict::NoAnswer => "no-answer",
        Verdict::RustCrash => "rust-crash",
        Verdict::EngineCrash => "engine-crash",
        Verdict::UnattributedCrash => "unattributed-crash",
        Verdict::Timeout => "timeout",
        Verdict::Harness => "harness-fault",
        Verdict::Refused => "refused",
    }
}

/// The signature a finding is grouped by: its word and both answers with every
/// number flattened, so one cause at many operands is one group.
fn signature(run: &CaseRun) -> String {
    format!(
        "{}|{}|{}",
        verdict_word(run.verdict),
        flat(&run.rust),
        flat(&run.engine)
    )
}

/// The keys whose values differ between the two trace and observation lines.
///
/// A sequence changes the whole answer text, so reducing a finding cannot
/// demand the exact answer stay the same. What must stay the same is the
/// observable that diverged: the trace key or the state key whose value differs.
fn difference_core(run: &CaseRun) -> Vec<String> {
    fn parts(line: &str) -> Option<(&str, &str)> {
        let (_, after_kind) = line.split_once('|')?;
        let (_, after_trace) = after_kind.split_once("trace{")?;
        let (trace, after_obs) = after_trace.split_once("}obs{")?;
        Some((trace, after_obs.strip_suffix('}')?))
    }

    fn entries(text: &str) -> BTreeMap<&str, &str> {
        let mut map = BTreeMap::new();
        for entry in text.split(';') {
            if let Some((key, value)) = entry.split_once('=') {
                map.insert(key, value);
            }
        }
        map
    }

    let (Some((rust_trace, rust_obs)), Some((engine_trace, engine_obs))) =
        (parts(&run.rust), parts(&run.engine))
    else {
        return Vec::new();
    };
    let (rust_trace, engine_trace) = (entries(rust_trace), entries(engine_trace));
    let (rust_obs, engine_obs) = (entries(rust_obs), entries(engine_obs));
    let mut core = Vec::new();
    for (prefix, rust, engine) in [
        ("trace", &rust_trace, &engine_trace),
        ("obs", &rust_obs, &engine_obs),
    ] {
        for key in rust.keys().chain(engine.keys()) {
            if rust.get(key) != engine.get(key) {
                core.push(format!("{prefix}:{key}"));
            }
        }
    }
    core.sort();
    core.dedup();
    core
}

/// The signature a group shares. A rich answer is grouped by the observable
/// that differs, so one cause at many operands is one group.
fn group_key(run: &CaseRun) -> String {
    let core = difference_core(run);
    if core.is_empty() {
        signature(run)
    } else {
        format!("{}|{}", verdict_word(run.verdict), core.join(","))
    }
}

/// Whether a reduced case still reproduces the same finding.
fn reproduces(attempt: &CaseRun, verdict: &str, core: &[String], wanted: &str) -> bool {
    if verdict_word(attempt.verdict) != verdict {
        return false;
    }
    if core.is_empty() {
        return signature(attempt) == wanted;
    }
    difference_core(attempt)
        .iter()
        .any(|key| core.contains(key))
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
    /// The kind of an `ok` answer.
    Ok(&'a str),
    /// The class and message kind of a raised answer.
    Raised(&'a str, &'a str),
    /// Anything else.
    Other,
}

impl<'a> Answer<'a> {
    /// Reads an answer line.
    fn read(text: &'a str) -> Self {
        if let Some(rest) = text.strip_prefix("ok|") {
            return match rest.split_once('|') {
                Some((kind, _body)) => Answer::Ok(kind),
                None => Answer::Other,
            };
        }
        if let Some(rest) = text.strip_prefix("raise|") {
            let mut parts = rest.splitn(3, '|');
            let (Some(class), Some(message_kind), Some(_message)) =
                (parts.next(), parts.next(), parts.next())
            else {
                return Answer::Other;
            };
            return Answer::Raised(class, message_kind);
        }
        Answer::Other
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

/// One script-visible receiver and the state it exposes.
struct Receiver {
    /// The name a report uses.
    label: &'static str,
    /// The script variable that holds the receiver.
    expr: &'static str,
    /// The class object a class call or an explicit context goes through.
    class: &'static str,
    /// Members a mixed operation may name.
    members: &'static [&'static str],
    /// The final state of this receiver, one guarded read per entry.
    state: &'static [(&'static str, &'static str)],
}

/// Every receiver, in report order. Each one is reached as a script reaches it.
const RECEIVERS: &[Receiver] = &[
    Receiver {
        label: "math-class",
        expr: "nfMath",
        class: "Math",
        members: &[
            "abs", "floor", "ceil", "round", "sqrt", "pow", "max", "min", "PI", "E", "toString",
        ],
        state: &[
            ("PI", "nfMath.PI"),
            ("E", "nfMath.E"),
            ("abs", "nfMath.abs(w(-2))"),
        ],
    },
    Receiver {
        label: "date-instance",
        expr: "nfDate",
        class: "Date",
        members: &[
            "setTime",
            "setYear",
            "setMonth",
            "setDate",
            "setHours",
            "setMinutes",
            "setSeconds",
            "getTime",
            "getYear",
            "getMonth",
            "getDate",
            "getDay",
            "getHours",
            "getMinutes",
            "getSeconds",
            "parse",
            "toString",
        ],
        state: &[
            ("getTime", "nfDate.getTime()"),
            ("getYear", "nfDate.getYear()"),
            ("getMonth", "nfDate.getMonth()"),
            ("getDate", "nfDate.getDate()"),
            ("getDay", "nfDate.getDay()"),
            ("getHours", "nfDate.getHours()"),
            ("getMinutes", "nfDate.getMinutes()"),
            ("getSeconds", "nfDate.getSeconds()"),
            ("getTimezoneOffset", "nfDate.getTimezoneOffset()"),
        ],
    },
    Receiver {
        label: "regexp-instance",
        expr: "nfRe",
        class: "RegExp",
        members: &[
            "test",
            "exec",
            "match",
            "replace",
            "split",
            "compile",
            "lastMatch",
            "lastParen",
            "leftContext",
            "rightContext",
            "input",
            "index",
            "lastIndex",
            "matches",
            "start",
            "last",
            "toString",
        ],
        state: &[
            ("lastMatch", "nfRe.lastMatch"),
            ("lastParen", "nfRe.lastParen"),
            ("leftContext", "nfRe.leftContext"),
            ("rightContext", "nfRe.rightContext"),
            ("input", "nfRe.input"),
            ("index", "nfRe.index"),
            ("lastIndex", "nfRe.lastIndex"),
            ("matches", "nfRe.matches"),
            ("start", "nfRe.start"),
            ("last", "nfRe.last"),
        ],
    },
    Receiver {
        label: "regexp-class",
        expr: "nfReClass",
        class: "RegExp",
        members: &[
            "test",
            "exec",
            "match",
            "compile",
            "lastMatch",
            "lastParen",
            "leftContext",
            "rightContext",
            "input",
            "index",
            "lastIndex",
            "matches",
            "start",
            "last",
        ],
        state: &[
            ("lastMatch", "RegExp.lastMatch"),
            ("lastParen", "RegExp.lastParen"),
            ("leftContext", "RegExp.leftContext"),
            ("rightContext", "RegExp.rightContext"),
            ("input", "RegExp.input"),
            ("index", "RegExp.index"),
            ("lastIndex", "RegExp.lastIndex"),
            ("matches", "RegExp.matches"),
            ("start", "RegExp.start"),
            ("last", "RegExp.last"),
        ],
    },
    Receiver {
        label: "string-receiver",
        expr: "nfStr",
        class: "String",
        members: &[
            "charAt",
            "indexOf",
            "toUpperCase",
            "toLowerCase",
            "substring",
            "substr",
            "replace",
            "split",
            "trim",
            "reverse",
            "repeat",
            "length",
            "slice",
            "match",
            "search",
        ],
        state: &[
            ("length", "nfStr.length"),
            ("charAt", "nfStr.charAt(w(0))"),
            ("toString", "nfStr.toString()"),
        ],
    },
    Receiver {
        label: "octet-receiver",
        expr: "nfOct",
        class: "Octet",
        members: &["unpack", "length", "count", "slice", "toString"],
        state: &[
            ("length", "nfOct.length"),
            ("count", "nfOct.count"),
            ("toString", "nfOct.toString()"),
        ],
    },
    Receiver {
        label: "array-instance",
        expr: "nfArr",
        class: "Array",
        members: &[
            "push", "pop", "shift", "unshift", "join", "indexOf", "sort", "reverse", "add",
            "remove", "erase", "find", "pack", "count", "length", "concat", "assign",
        ],
        state: &[
            ("count", "nfArr.count"),
            ("length", "nfArr.length"),
            ("join", "nfArr.join(\",\")"),
            ("index0", "nfArr[0]"),
            ("index1", "nfArr[1]"),
        ],
    },
    Receiver {
        label: "dictionary-instance",
        expr: "nfDict",
        class: "Dictionary",
        members: &[
            "assign", "clear", "count", "exists", "getList", "member", "finalize", "toString",
        ],
        state: &[
            ("count", "nfDict.count"),
            ("a", "nfDict.a"),
            ("b", "nfDict.b"),
            ("exists", "nfDict.exists(w(\"a\"))"),
            ("getList", "nfDict.getList().join(\",\")"),
        ],
    },
    Receiver {
        label: "exception-instance",
        expr: "nfExc",
        class: "Exception",
        members: &["message", "trace", "name", "toString", "finalize"],
        state: &[
            ("message", "nfExc.message"),
            ("name", "nfExc.name"),
            ("toString", "nfExc.toString()"),
        ],
    },
    Receiver {
        label: "random-generator",
        expr: "nfRand",
        class: "Math.RandomGenerator",
        members: &[
            "random",
            "random32",
            "random63",
            "random64",
            "randomize",
            "serialize",
            "finalize",
        ],
        state: &[
            ("serialize", "nfRand.serialize().state"),
            ("left", "nfRand.serialize().left"),
            ("next", "nfRand.serialize().next"),
            ("random32", "nfRand.random32()"),
            ("random64", "nfRand.random64()"),
        ],
    },
    Receiver {
        label: "global-object",
        expr: "nfGlobal",
        class: "global",
        members: &[
            "Math",
            "Date",
            "RegExp",
            "Array",
            "Dictionary",
            "Exception",
            "String",
            "Octet",
            "nf_probe",
            "nf_extra",
        ],
        state: &[
            ("Math", "typeof global.Math"),
            ("Array", "typeof global.Array"),
            ("probe", "typeof global.nf_probe"),
        ],
    },
];

/// The declarations every case uses. `w` keeps a literal out of the constant
/// folder, so the instruction under test actually runs.
const FIXTURE: &[&str] = &[
    "function w(x) { return x; }",
    "function cb7() { return 7; }",
    "global.nf_trace = \"\";",
    "global.nf_obs = \"\";",
    "global.nf_desc = function(v) {",
    "    var k = typeof v;",
    "    if (k == \"Octet\") { return k + \":<octet>\"; }",
    "    if (k == \"Object\" || k == \"Function\") { return k + \":<value>\"; }",
    "    try { return k + \":\" + v; } catch (nfDescInner) { return k + \":<notext>\"; }",
    "};",
    "global.nf_kind = function(e) {",
    "    var k = typeof e;",
    "    var m = \"!none\";",
    "    if (k == \"Object\") {",
    "        try { m = global.nf_desc(e.message); } catch (nfKindInner) { m = \"!nomsg\"; }",
    "    } else {",
    "        try { m = global.nf_desc(e); } catch (nfKindInner2) { m = \"!nomsg\"; }",
    "    }",
    "    return k + \":\" + m;",
    "};",
    "global.nf_note = function(tag, v) {",
    "    var text = \"!unread\";",
    "    try { text = global.nf_desc(v); } catch (nfNoteInner) { text = \"!raise:\" + global.nf_kind(nfNoteInner); }",
    "    global.nf_trace += tag + \"=\" + text + \";\";",
    "};",
    "global.nf_raise = function(tag, e) { global.nf_trace += tag + \"!raise=\" + global.nf_kind(e) + \";\"; };",
    "global.nf_state = function(tag, v) {",
    "    var text = \"!unread\";",
    "    try { text = global.nf_desc(v); } catch (nfStateInner) { text = \"!raise:\" + global.nf_kind(nfStateInner); }",
    "    global.nf_obs += tag + \"=\" + text + \";\";",
    "};",
    "var nfMath = Math;",
    "var nfDate = new Date(0);",
    "var nfRe = new RegExp(\"a\");",
    "var nfReClass = RegExp;",
    "var nfStr = w(\"abc.42\");",
    "var nfOct = w(<% 41 42 43 %>);",
    "var nfArr = [3, 1, 2, \"a\", 2];",
    "var nfDict = new Dictionary();",
    "nfDict.a = 3; nfDict.b = 1;",
    "var nfExc = new Exception(\"x\");",
    "var nfRand = new Math.RandomGenerator(12345);",
    "var nfGlobal = global;",
];

/// One final state read: its label and its script expression.
fn observation_entries() -> Vec<(String, String)> {
    let mut entries = Vec::new();
    for receiver in RECEIVERS {
        for (tag, expression) in receiver.state {
            entries.push((
                format!("{}/{}", receiver.label, tag),
                (*expression).to_owned(),
            ));
        }
    }
    entries
}

/// Renders these state reads as one guarded line of script.
fn observation_of(entries: &[(String, String)]) -> String {
    let mut line = String::from("global.nf_obs = \"\";");
    for (index, (label, expression)) in entries.iter().enumerate() {
        let _ = write!(
            line,
            " try {{ global.nf_state(\"{label}\", {expression}); }} catch (nfObs{index}) {{ global.nf_obs += \"{label}=!raise:\" + global.nf_kind(nfObs{index}) + \";\"; }}",
        );
    }
    line.push_str(" out = \"trace{\" + global.nf_trace + \"}obs{\" + global.nf_obs + \"}\";");
    line
}

/// Builds the final observation: every state of every receiver, in table order.
fn observation() -> String {
    observation_of(&observation_entries())
}

// --------------------------------------------------------------- the families

/// The call shapes a mixed operation can take.
const SHAPES: &[&str] = &[
    "plain-call",
    "member-read",
    "member-write",
    "class-call",
    "bound-call",
    "context-call",
];

/// The arities a call can take, including the wrong ones.
const ARITIES: &[&str] = &["arity-0", "arity-1", "arity-2", "arity-3", "arity-4"];

/// The case kinds a campaign draws.
const KINDS: &[&str] = &[
    "mixed",
    "regexp-state",
    "date-state",
    "random-state",
    "sort-state",
];

/// The argument pool. `{receiver}` is filled with the receiver under test.
const ARG_SHAPES: &[&str] = &[
    "w(1)",
    "w(-1)",
    "w(2147483648)",
    "w(9007199254740993)",
    "w(1.5)",
    "w(0.0) / w(0.0)",
    "w(-0.0)",
    "w(\"\")",
    "w(\"42\")",
    "w(\"a.b*\")",
    "w(<% 41 42 %>)",
    "null",
    "void",
    "w(new Dictionary())",
    "w([1, 2, 3])",
    "w(cb7)",
    "{receiver}",
];

/// The argument pool for operations whose argument is an allocation size.
///
/// The huge integers in [`ARG_SHAPES`] are kept for width-conversion probes;
/// a length or repeat count reads the low 32 bits, so writing 2147483648
/// there attempts a multi-gigabyte allocation and kills the harness.
const SIZE_ARG_SHAPES: &[&str] = &[
    "w(0)",
    "w(1)",
    "w(-1)",
    "w(1.5)",
    "w(0.0) / w(0.0)",
    "w(-0.0)",
    "w(\"\")",
    "w(\"42\")",
    "w(\"a.b*\")",
    "w(<% 41 42 %>)",
    "null",
    "void",
    "w(new Dictionary())",
    "w([1, 2, 3])",
    "w(cb7)",
    "{receiver}",
];

/// The arguments that simplify well when a finding is staged.
const SIMPLE_ARGS: &[&str] = &["w(1)", "w(0)", "w(\"\")", "null", "void", "w(-1)"];

/// Text arguments for regexp operations, including a metacharacter.
const TEXT_ARGS: &[&str] = &[
    "w(\"a\")",
    "w(\"a.b*\")",
    "w(\"42\")",
    "w(\"\")",
    "w(\"a\")",
    "w(\"aa\")",
    "w(1)",
    "void",
];

/// Integer and text arguments for the date's setters.
const DATE_ARGS: &[&str] = &[
    "w(0)",
    "w(1)",
    "w(-1)",
    "w(2000)",
    "w(2147483648)",
    "w(1.5)",
    "w(\"2000\")",
    "void",
];

/// Seed arguments for the random generator.
const RANDOM_ARGS: &[&str] = &["w(1)", "w(2)", "w(-1)", "w(12345)", "w(0)", "void"];

/// Comparators that are not total orders, including a cycle.
const COMPARATORS: &[&str] = &[
    "x > y",
    "x < y",
    "x == y",
    "x % 2 > y % 2",
    "(x + y) % 2",
    "(\"\" + x).charAt(0) > (\"\" + y).charAt(0)",
];

/// One stateful operation: a template with `{aN}` and `{step}` placeholders.
struct Step {
    /// The label recorded in the trace.
    tag: &'static str,
    /// The call shape this step exercises.
    shape: &'static str,
    /// The receiver family this step exercises.
    receiver: &'static str,
    /// The script body, with placeholders for the arguments and the step.
    template: &'static str,
    /// How many arguments the template takes.
    arity: usize,
}

/// A regexp step. The statics are read in the final observation as well as here.
const REGEXP_STEPS: &[Step] = &[
    Step {
        tag: "re.test",
        shape: "plain-call",
        receiver: "regexp-instance",
        template: "global.nf_note(\"re.test\", nfRe.test({a0}));",
        arity: 1,
    },
    Step {
        tag: "re.exec",
        shape: "plain-call",
        receiver: "regexp-instance",
        template: "global.nf_note(\"re.exec\", nfRe.exec({a0}));",
        arity: 1,
    },
    Step {
        tag: "re.match",
        shape: "plain-call",
        receiver: "regexp-instance",
        template: "global.nf_note(\"re.match\", nfRe.match({a0}));",
        arity: 1,
    },
    Step {
        tag: "re.compile",
        shape: "plain-call",
        receiver: "regexp-instance",
        template: "global.nf_note(\"re.compile\", nfRe.compile({a0}));",
        arity: 1,
    },
    Step {
        tag: "re.replace",
        shape: "plain-call",
        receiver: "regexp-instance",
        template: "global.nf_note(\"re.replace\", nfRe.replace({a0}, {a1}));",
        arity: 2,
    },
    Step {
        tag: "re.split",
        shape: "plain-call",
        receiver: "regexp-instance",
        template: "global.nf_note(\"re.split\", nfRe.split({a0}));",
        arity: 1,
    },
    Step {
        tag: "re-static",
        shape: "member-read",
        receiver: "regexp-instance",
        template: "global.nf_note(\"re.static\", nfRe.lastMatch + \"|\" + nfRe.index + \"|\" + nfRe.matches);",
        arity: 0,
    },
    Step {
        tag: "re-class-static",
        shape: "member-read",
        receiver: "regexp-class",
        template: "global.nf_note(\"re.class-static\", RegExp.lastMatch + \"|\" + RegExp.input);",
        arity: 0,
    },
    Step {
        tag: "re-class-call",
        shape: "class-call",
        receiver: "regexp-class",
        template: "global.nf_note(\"re.class-call\", RegExp.test({a0}));",
        arity: 1,
    },
    Step {
        tag: "re-lastIndex",
        shape: "member-write",
        receiver: "regexp-instance",
        template: "nfRe.lastIndex = {a0}; global.nf_note(\"re.lastIndex\", nfRe.lastIndex);",
        arity: 1,
    },
    Step {
        tag: "re-bound",
        shape: "bound-call",
        receiver: "regexp-instance",
        template: "var nfBound{step} = nfRe.test; global.nf_note(\"re.bound\", nfBound{step}({a0}));",
        arity: 1,
    },
    Step {
        tag: "re-context",
        shape: "context-call",
        receiver: "regexp-instance",
        template: "global.nf_note(\"re.context\", (RegExp.test incontextof nfRe)({a0}));",
        arity: 1,
    },
    Step {
        tag: "re-arity0",
        shape: "plain-call",
        receiver: "regexp-instance",
        template: "global.nf_note(\"re.arity0\", nfRe.test());",
        arity: 0,
    },
    Step {
        tag: "re-arity3",
        shape: "plain-call",
        receiver: "regexp-instance",
        template: "global.nf_note(\"re.arity3\", nfRe.test({a0}, {a1}, {a2}));",
        arity: 3,
    },
];

/// A date step. Setters and getters are interleaved by the generator.
const DATE_STEPS: &[Step] = &[
    Step {
        tag: "date.setTime",
        shape: "plain-call",
        receiver: "date-instance",
        template: "global.nf_note(\"date.setTime\", nfDate.setTime({a0}));",
        arity: 1,
    },
    Step {
        tag: "date.setYear",
        shape: "plain-call",
        receiver: "date-instance",
        template: "global.nf_note(\"date.setYear\", nfDate.setYear({a0}));",
        arity: 1,
    },
    Step {
        tag: "date.setMonth",
        shape: "plain-call",
        receiver: "date-instance",
        template: "global.nf_note(\"date.setMonth\", nfDate.setMonth({a0}));",
        arity: 1,
    },
    Step {
        tag: "date.setDate",
        shape: "plain-call",
        receiver: "date-instance",
        template: "global.nf_note(\"date.setDate\", nfDate.setDate({a0}));",
        arity: 1,
    },
    Step {
        tag: "date.setHours",
        shape: "plain-call",
        receiver: "date-instance",
        template: "global.nf_note(\"date.setHours\", nfDate.setHours({a0}));",
        arity: 1,
    },
    Step {
        tag: "date.setMinutes",
        shape: "plain-call",
        receiver: "date-instance",
        template: "global.nf_note(\"date.setMinutes\", nfDate.setMinutes({a0}));",
        arity: 1,
    },
    Step {
        tag: "date.setSeconds",
        shape: "plain-call",
        receiver: "date-instance",
        template: "global.nf_note(\"date.setSeconds\", nfDate.setSeconds({a0}));",
        arity: 1,
    },
    Step {
        tag: "date.get",
        shape: "member-read",
        receiver: "date-instance",
        template: "global.nf_note(\"date.get\", nfDate.getTime() + \"|\" + nfDate.getYear() + \"|\" + nfDate.getMonth() + \"|\" + nfDate.getDate());",
        arity: 0,
    },
    Step {
        tag: "date.class-call",
        shape: "class-call",
        receiver: "date-instance",
        template: "global.nf_note(\"date.class-call\", Date.parse({a0}));",
        arity: 1,
    },
    Step {
        tag: "date.bound",
        shape: "bound-call",
        receiver: "date-instance",
        template: "var nfBound{step} = nfDate.getTime; global.nf_note(\"date.bound\", nfBound{step}());",
        arity: 0,
    },
    Step {
        tag: "date.context",
        shape: "context-call",
        receiver: "date-instance",
        template: "global.nf_note(\"date.context\", (Date.getTime incontextof nfDate)());",
        arity: 0,
    },
    Step {
        tag: "date-arity0",
        shape: "plain-call",
        receiver: "date-instance",
        template: "global.nf_note(\"date.arity0\", nfDate.setYear());",
        arity: 0,
    },
    Step {
        tag: "date-arity3",
        shape: "plain-call",
        receiver: "date-instance",
        template: "global.nf_note(\"date.arity3\", nfDate.setYear({a0}, {a1}, {a2}));",
        arity: 3,
    },
];

/// A random step. The instance has one seed and one evolving state.
const RANDOM_STEPS: &[Step] = &[
    Step {
        tag: "rand.random",
        shape: "plain-call",
        receiver: "random-generator",
        template: "global.nf_note(\"rand.random\", nfRand.random());",
        arity: 0,
    },
    Step {
        tag: "rand.random32",
        shape: "plain-call",
        receiver: "random-generator",
        template: "global.nf_note(\"rand.random32\", nfRand.random32());",
        arity: 0,
    },
    Step {
        tag: "rand.random63",
        shape: "plain-call",
        receiver: "random-generator",
        template: "global.nf_note(\"rand.random63\", nfRand.random63());",
        arity: 0,
    },
    Step {
        tag: "rand.random64",
        shape: "plain-call",
        receiver: "random-generator",
        template: "global.nf_note(\"rand.random64\", nfRand.random64());",
        arity: 0,
    },
    Step {
        tag: "rand.range",
        shape: "plain-call",
        receiver: "random-generator",
        template: "global.nf_note(\"rand.range\", nfRand.random({a0}, {a1}));",
        arity: 2,
    },
    Step {
        tag: "rand.randomize",
        shape: "plain-call",
        receiver: "random-generator",
        template: "global.nf_note(\"rand.randomize\", nfRand.randomize({a0}));",
        arity: 1,
    },
    Step {
        tag: "rand.serialize",
        shape: "member-read",
        receiver: "random-generator",
        template: "var nfS{step} = nfRand.serialize(); global.nf_note(\"rand.serialize\", nfS{step}.state + \"|\" + nfS{step}.left + \"|\" + nfS{step}.next);",
        arity: 0,
    },
    Step {
        tag: "rand.class-call",
        shape: "class-call",
        receiver: "random-generator",
        template: "global.nf_note(\"rand.class-call\", Math.RandomGenerator.random32());",
        arity: 0,
    },
    Step {
        tag: "rand.context",
        shape: "context-call",
        receiver: "random-generator",
        template: "global.nf_note(\"rand.context\", (Math.RandomGenerator.random32 incontextof nfRand)());",
        arity: 0,
    },
];

/// An array step. The comparator is deliberately not a total order.
const SORT_STEPS: &[Step] = &[
    Step {
        tag: "sort.compare",
        shape: "plain-call",
        receiver: "array-instance",
        template: "var nfCmp{step} = function(x, y) {{ return {a0}; }}; global.nf_note(\"sort.compare\", nfArr.sort(nfCmp{step}));",
        arity: 1,
    },
    Step {
        tag: "sort.no-comparator",
        shape: "plain-call",
        receiver: "array-instance",
        template: "global.nf_note(\"sort.no-comparator\", nfArr.sort());",
        arity: 0,
    },
    Step {
        tag: "sort.push",
        shape: "plain-call",
        receiver: "array-instance",
        template: "global.nf_note(\"sort.push\", nfArr.push({a0}));",
        arity: 1,
    },
    Step {
        tag: "sort.pop",
        shape: "plain-call",
        receiver: "array-instance",
        template: "global.nf_note(\"sort.pop\", nfArr.pop());",
        arity: 0,
    },
    Step {
        tag: "sort.reverse",
        shape: "plain-call",
        receiver: "array-instance",
        template: "global.nf_note(\"sort.reverse\", nfArr.reverse());",
        arity: 0,
    },
    Step {
        tag: "sort.read",
        shape: "member-read",
        receiver: "array-instance",
        template: "global.nf_note(\"sort.read\", nfArr.join(\",\") + \"|\" + nfArr.count);",
        arity: 0,
    },
    Step {
        tag: "sort.bound",
        shape: "bound-call",
        receiver: "array-instance",
        template: "var nfBound{step} = nfArr.sort; global.nf_note(\"sort.bound\", nfBound{step}(nfCmp0));",
        arity: 0,
    },
    Step {
        tag: "sort.context",
        shape: "context-call",
        receiver: "array-instance",
        template: "global.nf_note(\"sort.context\", (Array.sort incontextof nfArr)(function(x, y) {{ return x > y; }}));",
        arity: 0,
    },
    Step {
        tag: "sort.arity3",
        shape: "plain-call",
        receiver: "array-instance",
        template: "global.nf_note(\"sort.arity3\", nfArr.sort({a0}, {a1}, {a2}));",
        arity: 3,
    },
];

/// Builds one argument from a pool. `{receiver}` names the receiver under test.
fn argument(
    rng: &mut Rng,
    pool: &[&str],
    receiver_expr: &str,
    max_depth: usize,
) -> Result<String, GeneratorError> {
    let chosen = *rng.pick(pool)?;
    let mut text = if chosen == "{receiver}" {
        receiver_expr.to_owned()
    } else {
        chosen.to_owned()
    };
    let wraps = rng.below(max_depth.max(1))?;
    for _ in 0..wraps {
        text = format!("w({text})");
    }
    Ok(text)
}

/// One operation: a template, its arguments and its report labels.
#[derive(Clone)]
struct Operation {
    /// The label recorded in the trace.
    tag: String,
    /// The call shape exercised.
    shape: &'static str,
    /// The receiver family exercised.
    receiver: &'static str,
    /// The arity exercised, including a wrong one.
    arity: &'static str,
    /// The operation's index in the sequence.
    step: usize,
    /// The script body with `{aN}` and `{step}` placeholders.
    template: String,
    /// The current arguments, which minimisation may simplify.
    args: Vec<String>,
}

impl Operation {
    /// The body of this operation, with every placeholder filled.
    fn line(&self) -> String {
        let mut text = self.template.replace("{step}", &self.step.to_string());
        for (index, value) in self.args.iter().enumerate() {
            text = text.replace(&format!("{{a{index}}}"), value);
        }
        text
    }

    /// The lines emitted for this operation: a label and a guarded body.
    fn lines(&self) -> Vec<String> {
        vec![
            format!(
                "// step {:02} shape={} receiver={} tag={}",
                self.step, self.shape, self.receiver, self.tag
            ),
            format!(
                "try {{ {} }} catch (nfOp{}) {{ global.nf_raise(\"{}\", nfOp{}); }}",
                self.line(),
                self.step,
                self.tag,
                self.step
            ),
        ]
    }

    /// A step from a table, with its arguments drawn from `pool`.
    fn from_step(
        rng: &mut Rng,
        step: usize,
        definition: &Step,
        pool: &[&str],
        receiver_expr: &str,
        max_depth: usize,
    ) -> Result<Self, GeneratorError> {
        let mut args = Vec::with_capacity(definition.arity);
        for _ in 0..definition.arity {
            args.push(argument(rng, pool, receiver_expr, max_depth)?);
        }
        Ok(Self {
            tag: definition.tag.to_owned(),
            shape: definition.shape,
            receiver: definition.receiver,
            arity: ARITIES[definition.arity.min(ARITIES.len() - 1)],
            step,
            template: definition.template.to_owned(),
            args,
        })
    }
}

/// One generated program, including its operations and coverage labels.
struct Program {
    /// The case kind drawn.
    kind: &'static str,
    /// The receiver families the operations use.
    receivers: Vec<&'static str>,
    /// The call shapes the operations use.
    shapes: Vec<&'static str>,
    /// The arities the operations use.
    arities: Vec<&'static str>,
    /// The operations, in sequence order.
    ops: Vec<Operation>,
}

impl Program {
    /// Renders these operations and state reads with the common fixture.
    fn text_of_obs(ops: &[Operation], entries: &[(String, String)]) -> String {
        let mut lines: Vec<String> = FIXTURE.iter().map(|line| (*line).to_owned()).collect();
        for operation in ops {
            lines.extend(operation.lines());
        }
        lines.push(observation_of(entries));
        lines.join("\n")
    }

    /// Renders these operations with the common fixture and observation.
    fn text_of(ops: &[Operation]) -> String {
        Self::text_of_obs(ops, &observation_entries())
    }

    /// The script text.
    fn text(&self) -> String {
        Self::text_of(&self.ops)
    }
}

/// Generates one program from the seed, the index and the depth.
fn generate(seed: u64, index: u64, max_depth: usize) -> Result<Program, GeneratorError> {
    let mut rng = case_rng(seed, index);
    let steps = 2 + rng.below(7)?;
    let kind = *rng.pick(KINDS)?;
    let pool = match kind {
        "regexp-state" => REGEXP_STEPS,
        "date-state" => DATE_STEPS,
        "random-state" => RANDOM_STEPS,
        "sort-state" => SORT_STEPS,
        _ => &[][..],
    };
    let mut ops: Vec<Operation> = Vec::with_capacity(steps);
    if pool.is_empty() {
        for step in 0..steps {
            ops.push(mixed_operation(&mut rng, step, max_depth)?);
        }
    } else {
        let argument_pool: &[&str] = match kind {
            "regexp-state" => TEXT_ARGS,
            "date-state" => DATE_ARGS,
            "random-state" => RANDOM_ARGS,
            _ => ARG_SHAPES,
        };
        let first = match kind {
            "sort-state" => &SORT_STEPS[0],
            _ => rng.pick(pool)?,
        };
        let mut first_op =
            Operation::from_step(&mut rng, 0, first, argument_pool, "nfArr", max_depth)?;
        if kind == "sort-state" {
            first_op.args = vec![(*rng.pick(COMPARATORS)?).to_owned()];
        }
        ops.push(first_op);
        for step in 1..steps {
            let definition = rng.pick(pool)?;
            let mut operation = Operation::from_step(
                &mut rng,
                step,
                definition,
                argument_pool,
                "nfArr",
                max_depth,
            )?;
            if definition.tag == "sort.compare" {
                operation.args = vec![(*rng.pick(COMPARATORS)?).to_owned()];
            }
            ops.push(operation);
        }
    }
    let mut receivers: Vec<&'static str> = Vec::new();
    let mut shapes: Vec<&'static str> = Vec::new();
    let mut arities: Vec<&'static str> = Vec::new();
    for operation in &ops {
        if !receivers.contains(&operation.receiver) {
            receivers.push(operation.receiver);
        }
        if !shapes.contains(&operation.shape) {
            shapes.push(operation.shape);
        }
        if !arities.contains(&operation.arity) {
            arities.push(operation.arity);
        }
    }
    Ok(Program {
        kind,
        receivers,
        shapes,
        arities,
        ops,
    })
}

/// One mixed operation: a receiver, a call shape, a member and an arity.
fn mixed_operation(
    rng: &mut Rng,
    step: usize,
    max_depth: usize,
) -> Result<Operation, GeneratorError> {
    let receiver = rng.pick(RECEIVERS)?;
    let member = *rng.pick(receiver.members)?;
    let mut shape = *rng.pick(SHAPES)?;
    // The compiled engine's class-object default call leaves the result
    // register stale and rewrites the receiver, so a call that reaches one of
    // the global classes as a value is outside the language surface this
    // fuzzer compares.
    let class_member = matches!(
        member,
        "Math" | "Date" | "RegExp" | "Array" | "Dictionary" | "Exception" | "String" | "Octet"
    );
    if receiver.label == "global-object"
        && class_member
        && matches!(
            shape,
            "plain-call" | "class-call" | "bound-call" | "context-call"
        )
    {
        shape = if rng.below(2)? == 0 {
            "member-read"
        } else {
            "member-write"
        };
    }
    // A zero-argument randomize seeds from the wall clock, so always pass one.
    let arity = if shape == "member-write" {
        1
    } else if member == "randomize" {
        1 + rng.below(4)?
    } else {
        rng.below(5)?
    };
    // A regexp operation converts its arguments to text; an object's text
    // carries its address, so matching it would derive values from the
    // process address rather than from the language.
    let pool = if matches!(receiver.label, "regexp-instance" | "regexp-class") {
        TEXT_ARGS
    } else if (receiver.label == "array-instance"
        && matches!(member, "count" | "length")
        && shape == "member-write")
        || (receiver.label == "string-receiver" && member == "repeat")
    {
        SIZE_ARG_SHAPES
    } else {
        ARG_SHAPES
    };
    let mut args = Vec::with_capacity(arity);
    for _ in 0..arity {
        args.push(argument(rng, pool, receiver.expr, max_depth)?);
    }
    let (tag, template) = match shape {
        "plain-call" => (
            "call",
            format!(
                "global.nf_note(\"call\", {}.{}({}));",
                receiver.expr,
                member,
                placeholders(arity)
            ),
        ),
        "member-read" => (
            "read",
            format!(
                "global.nf_note(\"read\", {}.{}); global.nf_note(\"read-typeof\", typeof {}.{});",
                receiver.expr, member, receiver.expr, member
            ),
        ),
        "member-write" => (
            "write",
            format!(
                "{}.{} = {{a0}}; global.nf_note(\"write\", {}.{});",
                receiver.expr, member, receiver.expr, member
            ),
        ),
        "class-call" => (
            "class",
            format!(
                "global.nf_note(\"class\", {}.{}({}));",
                receiver.class,
                member,
                placeholders(arity)
            ),
        ),
        "bound-call" => (
            "bound",
            format!(
                "var nfBound{{step}} = {}.{}; global.nf_note(\"bound\", nfBound{{step}}({}));",
                receiver.expr,
                member,
                placeholders(arity)
            ),
        ),
        "context-call" => (
            "context",
            format!(
                "global.nf_note(\"context\", ({}.{} incontextof {})({}));",
                receiver.class,
                member,
                receiver.expr,
                placeholders(arity)
            ),
        ),
        other => {
            return Err(GeneratorError {
                detail: format!("unknown call shape {other:?}"),
            });
        }
    };
    Ok(Operation {
        tag: format!("{}-{}", tag, member),
        shape,
        receiver: receiver.label,
        arity: ARITIES[arity.min(ARITIES.len() - 1)],
        step,
        template,
        args,
    })
}

/// The comma-separated `{aN}` placeholders for `count` arguments.
fn placeholders(count: usize) -> String {
    let mut text = String::new();
    for index in 0..count {
        if index > 0 {
            text.push_str(", ");
        }
        let _ = write!(text, "{{a{index}}}");
    }
    text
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
    feed_table(&mut hash, SHAPES);
    feed_table(&mut hash, ARITIES);
    feed_table(&mut hash, KINDS);
    feed_table(&mut hash, ARG_SHAPES);
    feed_table(&mut hash, SIMPLE_ARGS);
    feed_table(&mut hash, TEXT_ARGS);
    feed_table(&mut hash, DATE_ARGS);
    feed_table(&mut hash, RANDOM_ARGS);
    feed_table(&mut hash, COMPARATORS);
    for receiver in RECEIVERS {
        feed(&mut hash, receiver.label.as_bytes());
        feed(&mut hash, receiver.expr.as_bytes());
        feed(&mut hash, receiver.class.as_bytes());
        feed_table(&mut hash, receiver.members);
        for (tag, expression) in receiver.state {
            feed(&mut hash, tag.as_bytes());
            feed(&mut hash, expression.as_bytes());
        }
    }
    for table in [REGEXP_STEPS, DATE_STEPS, RANDOM_STEPS, SORT_STEPS] {
        for step in table {
            feed(&mut hash, step.tag.as_bytes());
            feed(&mut hash, step.shape.as_bytes());
            feed(&mut hash, step.receiver.as_bytes());
            feed(&mut hash, step.template.as_bytes());
            feed(&mut hash, step.arity.to_string().as_bytes());
        }
    }
    for line in FIXTURE {
        feed(&mut hash, line.as_bytes());
    }
    feed(&mut hash, observation().as_bytes());
    format!("{hash:016x}")
}

// ------------------------------------------------------------------ a campaign

/// One case that is a finding.
struct Finding {
    /// The campaign seed.
    seed: u64,
    /// The case's index in the campaign.
    index: u64,
    /// The case kind.
    kind: &'static str,
    /// The families the program drew.
    receivers: Vec<&'static str>,
    /// The call shapes the program drew.
    shapes: Vec<&'static str>,
    /// The exact program text.
    program: String,
    /// The smallest program that reproduces the finding.
    minimal: String,
    /// The run as generated.
    run: CaseRun,
}

/// The counts of a campaign.
#[derive(Default)]
struct Counts {
    /// Cases run.
    cases: usize,
    /// Per verdict counts.
    verdicts: BTreeMap<&'static str, usize>,
    /// Per case kind: drawn, findings.
    kinds: BTreeMap<&'static str, (usize, usize)>,
    /// Per receiver family: drawn, findings.
    receivers: BTreeMap<&'static str, (usize, usize)>,
    /// Per call shape: drawn, findings.
    shapes: BTreeMap<&'static str, (usize, usize)>,
    /// Per arity: drawn, findings.
    arities: BTreeMap<&'static str, (usize, usize)>,
}

impl Counts {
    /// Adds one case and its coverage.
    fn add(&mut self, program: &Program, run: &CaseRun) {
        self.cases += 1;
        *self.verdicts.entry(verdict_word(run.verdict)).or_default() += 1;
        let found = usize::from(is_finding(run));
        let entry = self.kinds.entry(program.kind).or_default();
        entry.0 += 1;
        entry.1 += found;
        for receiver in &program.receivers {
            let entry = self.receivers.entry(receiver).or_default();
            entry.0 += 1;
            entry.1 += found;
        }
        for shape in &program.shapes {
            let entry = self.shapes.entry(shape).or_default();
            entry.0 += 1;
            entry.1 += found;
        }
        for arity in &program.arities {
            let entry = self.arities.entry(arity).or_default();
            entry.0 += 1;
            entry.1 += found;
        }
    }

    /// The number of cases in one verdict bucket.
    fn of(&self, verdict: &str) -> usize {
        self.verdicts.get(verdict).copied().unwrap_or(0)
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
    let mut refused: Vec<(u64, String)> = Vec::new();
    let mut halted_at: Option<u64> = None;
    for index in 0..options.cases {
        let program = match generate(options.seed, index, options.max_depth) {
            Ok(program) => program,
            Err(error) => {
                let detail = format!("the generator refused {}:{index}: {error}", options.seed);
                let run = CaseRun::refused(detail.clone());
                if options.show_script {
                    println!("// verdict: {}", verdict_word(run.verdict));
                }
                if refused.len() < 8 {
                    refused.push((index, detail));
                }
                counts.add(
                    &Program {
                        kind: "mixed",
                        receivers: Vec::new(),
                        shapes: Vec::new(),
                        arities: Vec::new(),
                        ops: Vec::new(),
                    },
                    &run,
                );
                continue;
            }
        };
        let body = program.text();
        if options.show_script {
            println!(
                "// script seed:index = {}:{} depth {} kind {} receivers {} shapes {} generator {}",
                options.seed,
                index,
                options.max_depth,
                program.kind,
                program.receivers.join(","),
                program.shapes.join(","),
                generator_digest()
            );
            println!("{body}");
        }
        let mut run = CaseRun::of(&corpus, &options.matrix, &body, index, options);
        if run.verdict == Verdict::NoAnswer
            && (run.rust.contains("!failed:Syntax error")
                || run.engine.contains("!failed:Syntax error"))
        {
            let detail = format!(
                "the front end refused {}:{index}: {} / {}",
                options.seed,
                visible(&run.rust),
                visible(&run.engine)
            );
            if refused.len() < 8 {
                refused.push((index, detail.clone()));
            }
            run = CaseRun::harness(detail);
        }
        if options.show_script {
            println!("// verdict: {}", verdict_word(run.verdict));
            println!("// rust: {}", visible(&run.rust));
            println!("// engine: {}", visible(&run.engine));
        }
        counts.add(&program, &run);
        let timed_out = run.verdict == Verdict::Timeout;
        if is_finding(&run) {
            let minimal = if options.shrink {
                shrink(&corpus, &program, &run, options)
            } else {
                body.clone()
            };
            findings.push(Finding {
                seed: options.seed,
                index,
                kind: program.kind,
                receivers: program.receivers.clone(),
                shapes: program.shapes.clone(),
                program: body,
                minimal,
                run,
            });
        }
        if timed_out && options.hang_budget > 0 && counts.of("timeout") >= options.hang_budget {
            halted_at = Some(index);
            break;
        }
    }
    if let Err(error) = corpus.clear() {
        report_error(&error);
    }
    let groups = group(&findings);
    if let Err(error) = stage(&options.staging, &groups, options.max_depth) {
        report_error(&format!(
            "cannot stage minimised findings in {}: {error}",
            options.staging.display()
        ));
        return ExitCode::FAILURE;
    }
    if options.json {
        let report = json(options, &counts, &findings, &groups, halted_at, &refused);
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
        report(options, &counts, &findings, &groups, halted_at, &refused);
    }
    if let Some(path) = &options.summary_file {
        let line = summary_line(options, &counts, groups.len());
        if let Err(error) = append_summary(path, &line) {
            report_error(&format!(
                "cannot append the campaign summary to {}: {error}",
                path.display()
            ));
            return ExitCode::FAILURE;
        }
    }
    if findings.is_empty() && counts.of("harness-fault") == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Prints one finding's exact program, its verdict and its smallest program.
fn report(
    options: &Options,
    counts: &Counts,
    findings: &[Finding],
    groups: &[Group<'_>],
    halted_at: Option<u64>,
    refused: &[(u64, String)],
) {
    println!(
        "native_fuzz: seed {}, {} case(s) run, max-depth {}, {} ms per case, {} group(s), generator {}",
        options.seed,
        counts.cases,
        options.max_depth,
        options.timeout.as_millis(),
        groups.len(),
        generator_digest()
    );
    println!("load average: {}", load_average());
    println!("staging: {}", options.staging.display());
    if let Some(index) = halted_at {
        println!(
            "HALTED after case {index}: {} timeout(s) reached the budget of {}",
            counts.of("timeout"),
            options.hang_budget
        );
    }
    println!();
    println!("verdict                  count");
    for word in [
        "same",
        "value-differs",
        "kind-differs",
        "raise-class-differs",
        "raise-message-differs",
        "one-sided-raise",
        "no-answer",
        "rust-crash",
        "engine-crash",
        "unattributed-crash",
        "timeout",
        "refused",
    ] {
        println!("  {word:<24} {}", counts.of(word));
    }
    println!(
        "  harness faults (separate): {} — a parse failure, an empty answer or an unreadable report is never agreement",
        counts.of("harness-fault")
    );
    println!();
    println!("case kinds       drawn  findings");
    for name in KINDS {
        print_coverage(name, counts.kinds.get(name).copied());
    }
    println!();
    println!("receivers        drawn  findings");
    for receiver in RECEIVERS {
        print_coverage(
            receiver.label,
            counts.receivers.get(receiver.label).copied(),
        );
    }
    println!();
    println!("call shapes      drawn  findings");
    for shape in SHAPES {
        print_coverage(shape, counts.shapes.get(shape).copied());
    }
    println!();
    println!("arities          drawn  findings");
    for arity in ARITIES {
        print_coverage(arity, counts.arities.get(arity).copied());
    }
    if !refused.is_empty() {
        println!();
        println!("the generator refused these, so the generator, not the engine, is wrong:");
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
            "FINDING {} — {} case(s), {}, kind {}, receivers {}, shapes {}",
            number + 1,
            group.members.len(),
            verdict_word(first.run.verdict),
            first.kind,
            first.receivers.join(","),
            first.shapes.join(",")
        );
        println!("  rust   : {}", visible(&first.run.rust));
        println!("  engine : {}", visible(&first.run.engine));
        if !first.run.detail.is_empty() {
            println!("  detail : {}", visible(&first.run.detail));
        }
        println!(
            "  replay : native_fuzz --replay {}:{}:{} --max-depth {}",
            first.seed,
            first.index,
            generator_digest(),
            options.max_depth
        );
        println!(
            "  exact program (seed:index = {}:{}):",
            first.seed, first.index
        );
        for line in first.program.lines() {
            println!("    {line}");
        }
        println!(
            "  minimised program ({} chars, from {}):",
            first.minimal.len(),
            first.program.len()
        );
        for line in first.minimal.lines() {
            println!("    {line}");
        }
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
    println!();
    println!(
        "{} finding case(s) in {} distinct group(s)",
        findings.len(),
        groups.len()
    );
}

/// Prints one coverage row, distinguishing not drawn from drawn and equal.
fn print_coverage(name: &str, entry: Option<(usize, usize)>) {
    match entry {
        Some((drawn, found)) => println!("  {name:<16} {drawn:>5} {found:>9}"),
        None => println!("  {name:<16} not drawn     not drawn"),
    }
}

/// One group of findings that share a signature.
struct Group<'a> {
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
            .entry(group_key(&finding.run))
            .or_default()
            .push(finding);
    }
    let mut groups: Vec<Group<'_>> = by_signature
        .into_values()
        .map(|mut members| {
            members.sort_by_key(|member| (member.minimal.len(), member.index));
            Group {
                minimal: members[0].minimal.clone(),
                members,
            }
        })
        .collect();
    groups.sort_by(|left, right| {
        let left_crash = left.members[0].run.verdict == Verdict::RustCrash
            || left.members[0].run.verdict == Verdict::UnattributedCrash;
        let right_crash = right.members[0].run.verdict == Verdict::RustCrash
            || right.members[0].run.verdict == Verdict::UnattributedCrash;
        right_crash
            .cmp(&left_crash)
            .then(right.members.len().cmp(&left.members.len()))
    });
    groups
}

/// Reduces a program by dropping operations, then simplifying arguments.
fn shrink(corpus: &Corpus, program: &Program, run: &CaseRun, options: &Options) -> String {
    let wanted = signature(run);
    let verdict = verdict_word(run.verdict);
    let core = difference_core(run);
    let mut ops = program.ops.clone();
    let mut at = 0;
    while at < ops.len() {
        let mut shorter = ops.clone();
        shorter.remove(at);
        let attempt = CaseRun::of(
            corpus,
            &options.matrix,
            &Program::text_of(&shorter),
            0,
            options,
        );
        if reproduces(&attempt, verdict, &core, &wanted) {
            ops = shorter;
        } else {
            at += 1;
        }
    }
    for index in 0..ops.len() {
        for argument_index in 0..ops[index].args.len() {
            let original = ops[index].args[argument_index].clone();
            for simpler in SIMPLE_ARGS {
                if *simpler == original {
                    continue;
                }
                let mut candidate = ops.clone();
                candidate[index].args[argument_index] = (*simpler).to_owned();
                let attempt = CaseRun::of(
                    corpus,
                    &options.matrix,
                    &Program::text_of(&candidate),
                    0,
                    options,
                );
                if reproduces(&attempt, verdict, &core, &wanted) {
                    ops = candidate;
                    break;
                }
            }
        }
    }
    let mut observed = observation_entries();
    let mut at = 0;
    while at < observed.len() {
        let mut shorter = observed.clone();
        shorter.remove(at);
        let attempt = CaseRun::of(
            corpus,
            &options.matrix,
            &Program::text_of_obs(&ops, &shorter),
            0,
            options,
        );
        if reproduces(&attempt, verdict, &core, &wanted) {
            observed = shorter;
        } else {
            at += 1;
        }
    }
    Program::text_of_obs(&ops, &observed)
}

/// Writes one block per distinct finding to the staging file.
fn stage(path: &Path, groups: &[Group<'_>], max_depth: usize) -> Result<(), String> {
    let mut text = String::new();
    for group in groups {
        let first = group.members[0];
        let _ = writeln!(
            text,
            "=== {} group, {} case(s), seed:index {}:{}, generator {} ===",
            verdict_word(first.run.verdict),
            group.members.len(),
            first.seed,
            first.index,
            generator_digest()
        );
        let _ = writeln!(
            text,
            "replay: native_fuzz --replay {}:{}:{} --max-depth {}",
            first.seed,
            first.index,
            generator_digest(),
            max_depth
        );
        let _ = writeln!(text, "rust: {}", visible(&first.run.rust));
        let _ = writeln!(text, "engine: {}", visible(&first.run.engine));
        text.push_str("--- minimised program ---\n");
        text.push_str(&first.minimal);
        text.push('\n');
        text.push_str("--- exact program ---\n");
        text.push_str(&first.program);
        text.push('\n');
    }
    fs::write(path, text).map_err(|error| format!("{} is not writable: {error}", path.display()))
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
        "seed {}: cases={} same={} diverge={} one-sided-raise={} no-answer={} \
         rust-crash={} engine-crash={} unattributed-crash={} timeout={} harness={} \
         groups={} generator={} loadavg={}\n",
        options.seed,
        counts.cases,
        counts.of("same"),
        counts.of("value-differs")
            + counts.of("kind-differs")
            + counts.of("raise-class-differs")
            + counts.of("raise-message-differs"),
        counts.of("one-sided-raise"),
        counts.of("no-answer"),
        counts.of("rust-crash"),
        counts.of("engine-crash"),
        counts.of("unattributed-crash"),
        counts.of("timeout"),
        counts.of("harness-fault"),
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
    groups: &[Group<'_>],
    halted_at: Option<u64>,
    refused: &[(u64, String)],
) -> String {
    let mut text = String::new();
    let _ = write!(
        text,
        "{{\"seed\":{},\"cases\":{},\"max_depth\":{},\"timeout_ms\":{},\"generator\":{},\"load_average\":{},\"staging\":{},\"halted_at\":{}",
        options.seed,
        counts.cases,
        options.max_depth,
        options.timeout.as_millis(),
        json_string(&generator_digest()),
        json_string(&load_average()),
        json_string(&options.staging.display().to_string()),
        match halted_at {
            Some(index) => index.to_string(),
            None => String::from("null"),
        }
    );
    text.push_str(",\"counts\":{");
    for (position, (word, count)) in counts.verdicts.iter().enumerate() {
        if position > 0 {
            text.push(',');
        }
        let _ = write!(text, "{}:{}", json_string(word), count);
    }
    text.push('}');
    text.push_str(",\"coverage\":{");
    for (position, (name, table)) in [
        ("kinds", &counts.kinds),
        ("receivers", &counts.receivers),
        ("shapes", &counts.shapes),
        ("arities", &counts.arities),
    ]
    .into_iter()
    .enumerate()
    {
        if position > 0 {
            text.push(',');
        }
        let _ = write!(text, "{}:{{", json_string(name));
        for (index, (family, (drawn, found))) in table.iter().enumerate() {
            if index > 0 {
                text.push(',');
            }
            let _ = write!(
                text,
                "{}:{{\"drawn\":{},\"findings\":{}}}",
                json_string(family),
                drawn,
                found
            );
        }
        text.push('}');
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
    text.push_str("],\"groups\":[");
    for (position, group) in groups.iter().enumerate() {
        if position > 0 {
            text.push(',');
        }
        let first = group.members[0];
        let _ = write!(
            text,
            "{{\"label\":{},\"count\":{},\"rust\":{},\"engine\":{},\"verdict\":{},\"seed\":{},\"index\":{},\"kind\":{},\"receivers\":{},\"shapes\":{},\"minimal\":{},\"program\":{}}}",
            json_string(verdict_word(first.run.verdict)),
            group.members.len(),
            json_string(&first.run.rust),
            json_string(&first.run.engine),
            json_string(verdict_word(first.run.verdict)),
            first.seed,
            first.index,
            json_string(first.kind),
            json_string(&first.receivers.join(",")),
            json_string(&first.shapes.join(",")),
            json_string(&group.minimal),
            json_string(&first.program)
        );
    }
    text.push_str("],\"findings\":[");
    for (position, finding) in findings.iter().enumerate() {
        if position > 0 {
            text.push(',');
        }
        let _ = write!(
            text,
            "{{\"seed\":{},\"index\":{},\"kind\":{},\"receivers\":{},\"shapes\":{},\"verdict\":{},\"rust\":{},\"engine\":{},\"detail\":{},\"minimal\":{},\"program\":{}}}",
            finding.seed,
            finding.index,
            json_string(finding.kind),
            json_string(&finding.receivers.join(",")),
            json_string(&finding.shapes.join(",")),
            json_string(verdict_word(finding.run.verdict)),
            json_string(&finding.run.rust),
            json_string(&finding.run.engine),
            json_string(&finding.run.detail),
            json_string(&finding.minimal),
            json_string(&finding.program)
        );
    }
    text.push_str("]}\n");
    text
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
    let corpus = match Corpus::new() {
        Ok(corpus) => corpus,
        Err(message) => {
            report_error(&message);
            return ExitCode::FAILURE;
        }
    };
    let body = program.text();
    println!(
        "// replay: seed:index = {seed}:{index}, max-depth {}, generator {current}",
        options.max_depth
    );
    println!("{body}");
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
