//! The script matrix: every case of the corpus run through both executors.
//!
//! Each case under the corpus directory is one small script that leaves its
//! answer in `out`; in live mode the matrix runs the same text through the Rust
//! executor and through the compiled engine's own entry and compares what came
//! back. The report names every case `SAME`, `DIVERGE`, `ERROR-ONE-SIDE` or
//! `UNANSWERED`, and every outcome it prints carries the executor that
//! produced it.
//!
//! ```sh
//! cargo run -p tjs --example script_matrix
//! cargo run -p tjs --example script_matrix -- --only arrays
//! cargo run -p tjs --example script_matrix -- --json
//! cargo run -p tjs --example script_matrix -- --dump --only operators/add_int
//! ```
//!
//! `--dump` prints the script a case runs as — the reporter included — so a
//! divergence can be reproduced by hand in an unmodified scope.
//!
//! A recording holds the compiled side's answer for every case. Writing one is
//! an explicit command that needs the compiled engine; a normal run never
//! writes it. Checking against a recording does not invoke the compiled side,
//! and reports `RECORDED-DIFFERS` where a live run would report `DIVERGE`.
//!
//! ```sh
//! cargo run -p tjs --example script_matrix -- \
//!     --record crates/tjs/tests/fixtures/script_matrix_recorded.txt
//! cargo run -p tjs --example script_matrix -- \
//!     --recorded crates/tjs/tests/fixtures/script_matrix_recorded.txt
//! ```
//!
//! `--no-engine` selects the same recorded mode with the committed fixture
//! path. A missing answer in a recording is a `HARNESS-FAULT`, never a pass,
//! and a digest mismatch stops the run before any case is compared. To check
//! one answer deliberately, edit it by hand, re-sign the file with `--resign`,
//! run the recorded check, and restore the file. An edit without re-signing
//! must fail on the digest. `--self-check` exercises that format without a
//! corpus or an engine.
//!
//! `--baseline <path>` writes the record of every case that is not `SAME`,
//! which is the file `crates/tjs/tests/script_matrix.rs` compares the live run
//! with. Writing it is deliberate: a fixed difference and a new one are both a
//! review.
//!
//! The exit status is 1 when any case diverges, raises on one side only,
//! leaves no answer, or disagrees with a recording. A corpus that runs no case
//! is an error, not a pass.

mod fixture;
mod matrix;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use fixture::{Answer, Recording};
use matrix::{Case, Outcome, Run, Sides, Status};

/// The fixture written by `--no-engine`.
const DEFAULT_RECORDED_FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/script_matrix_recorded.txt"
);

fn main() -> ExitCode {
    let options = match Options::parse() {
        Ok(options) => options,
        Err(message) => {
            eprintln!("script_matrix: {message}");
            return ExitCode::FAILURE;
        }
    };
    let cases = match matrix::load_corpus(&options.corpus) {
        Ok(cases) => cases,
        Err(message) => {
            eprintln!("script_matrix: {message}");
            return ExitCode::FAILURE;
        }
    };
    let selected: Vec<Case> = cases
        .into_iter()
        .filter(|case| options.selects(case))
        .collect();
    if selected.is_empty() {
        eprintln!(
            "script_matrix: no case under {} matched the filter",
            options.corpus.display()
        );
        return ExitCode::FAILURE;
    }
    if options.dump {
        for case in &selected {
            println!("===== {} =====", case.name);
            println!("{}", matrix::script_for(case));
        }
        return ExitCode::SUCCESS;
    }
    let result = match &options.mode {
        Mode::Live => live(&selected, &options),
        Mode::Record(path) => record(&selected, path, &options.generator, options.json),
        Mode::Recorded(path) => recorded(&selected, path, &options.generator, &options),
        Mode::Resign(path) => resign(path, &options.generator),
        Mode::SelfCheck => Ok(match fixture::self_check() {
            Ok(message) => {
                println!("{message}");
                ExitCode::SUCCESS
            }
            Err(message) => {
                eprintln!("script_matrix: fixture self-check failed: {message}");
                ExitCode::FAILURE
            }
        }),
    };
    match result {
        Ok(code) => code,
        Err(message) => {
            eprintln!("script_matrix: {message}");
            ExitCode::FAILURE
        }
    }
}

/// Runs the live comparison, the original behaviour of the matrix.
fn live(cases: &[Case], options: &Options) -> Result<ExitCode, String> {
    let runs = matrix::run_all(cases, options.sides);
    if let Some(path) = &options.baseline {
        std::fs::write(path, matrix::baseline(&runs))
            .map_err(|error| format!("{} is not writable: {error}", path.display()))?;
        println!(
            "wrote {} ({} case(s) not SAME)",
            path.display(),
            differing(&runs)
        );
        return Ok(ExitCode::SUCCESS);
    }
    if options.json {
        println!("{}", matrix::json(&runs));
    } else {
        report(&runs, options);
    }
    Ok(if differing(&runs) == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// Writes the compiled side's answer for every case.
///
/// The engine must be present: a case the compiled side could not start at all
/// is not a recording, it is a failed recording run. A case whose compiled
/// answer is not a script answer is recorded as `engine-only`, so it is never
/// presented to a Rust side as a target it ought to reproduce.
fn record(cases: &[Case], path: &Path, generator: &str, json: bool) -> Result<ExitCode, String> {
    let runs = matrix::run_all(cases, Sides::Both);
    let commit = git(&["rev-parse", "--verify", "HEAD"])?;
    let status = git(&["status", "--porcelain"])?;
    let worktree = if status.is_empty() { "clean" } else { "dirty" };
    let mut answers = Vec::with_capacity(runs.len());
    for run in &runs {
        if let Outcome::Unanswered { reason } = &run.engine
            && reason.starts_with("!engine:")
        {
            return Err(format!(
                "the compiled engine did not start for {}: {reason}; nothing was recorded",
                run.name
            ));
        }
        answers.push(Answer {
            name: run.name.clone(),
            target: !matches!(run.engine, Outcome::Unanswered { .. }),
            text: run.engine.text(),
        });
    }
    let text = Recording::encode(generator, &commit, worktree, &answers)?;
    std::fs::write(path, text)
        .map_err(|error| format!("{} is not writable: {error}", path.display()))?;
    eprintln!(
        "script_matrix: wrote {} ({} case(s), {} target answer(s), generator {generator}, commit {commit})",
        path.display(),
        answers.len(),
        answers.iter().filter(|answer| answer.target).count()
    );
    if json {
        println!("{}", matrix::json(&runs));
    }
    Ok(ExitCode::SUCCESS)
}

/// Compares the Rust side with the recorded answers, without starting the
/// compiled side.
fn recorded(
    cases: &[Case],
    path: &Path,
    generator: &str,
    options: &Options,
) -> Result<ExitCode, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("{} is not readable: {error}", path.display()))?;
    let recording = Recording::read(&text, generator)?;
    let stale: Vec<&str> = recording
        .answers
        .iter()
        .filter(|answer| cases.iter().all(|case| case.name != answer.name))
        .map(|answer| answer.name.as_str())
        .collect();
    if !stale.is_empty() {
        return Err(format!(
            "the recording holds {} case(s) absent from this corpus: {}",
            stale.len(),
            stale.join(", ")
        ));
    }
    eprintln!(
        "script_matrix: recorded mode; the compiled engine is not invoked \
         (generator {}, commit {}, worktree {}, {} case(s), {})",
        recording.generator,
        recording.commit,
        recording.worktree,
        recording.count,
        recording.digest
    );
    let mut runs = matrix::run_all(cases, Sides::Rust);
    let mut verdicts = Vec::with_capacity(runs.len());
    for run in &mut runs {
        match recording.answer(&run.name) {
            None => {
                run.engine = Outcome::Unanswered {
                    reason: String::from("!missing-record"),
                };
                verdicts.push(RecordedStatus::Fault);
            }
            Some(answer) if !answer.target => {
                run.engine = Outcome::Unanswered {
                    reason: format!("!recorded-engine-only:{}", answer.text),
                };
                verdicts.push(RecordedStatus::EngineOnly);
            }
            Some(answer) => {
                run.engine = matrix::parse_outcome(&answer.text);
                verdicts.push(
                    if matrix::compare_outcomes(&run.rust, &run.engine) == Status::Same {
                        RecordedStatus::Same
                    } else {
                        RecordedStatus::Differs
                    },
                );
            }
        }
        run.status = matrix::compare_outcomes(&run.rust, &run.engine);
    }
    if options.json {
        println!("{}", recorded_json(&runs, &verdicts));
    } else {
        report_recorded(&runs, &verdicts, options.all);
    }
    let tally = RecordedTally::new(&verdicts);
    Ok(if tally.clear() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// The verdict of one case against its recorded answer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RecordedStatus {
    /// The Rust side and the recording agree.
    Same,
    /// The Rust side disagrees with a committed answer.
    Differs,
    /// The recording says the answer is only available on the compiled side.
    EngineOnly,
    /// The case has no recorded answer, or the recording could not be used.
    Fault,
}

impl RecordedStatus {
    /// The word a recorded report names this verdict by.
    fn word(self) -> &'static str {
        match self {
            Self::Same => "same",
            Self::Differs => "recorded-differs",
            Self::EngineOnly => "recorded-engine-only",
            Self::Fault => "harness-fault",
        }
    }
}

/// The counts of a recorded run.
#[derive(Default)]
struct RecordedTally {
    /// Cases compared.
    cases: usize,
    /// Cases that agreed with the recording.
    same: usize,
    /// Cases that disagreed with the recording.
    differs: usize,
    /// Cases the recording marks as compiled-side answers.
    engine_only: usize,
    /// Cases with no usable record.
    fault: usize,
}

impl RecordedTally {
    /// Counts one verdict for every case.
    fn new(verdicts: &[RecordedStatus]) -> Self {
        let mut tally = Self::default();
        for verdict in verdicts {
            tally.add(*verdict);
        }
        tally
    }

    /// Adds one case's verdict to the counts.
    fn add(&mut self, verdict: RecordedStatus) {
        self.cases += 1;
        match verdict {
            RecordedStatus::Same => self.same += 1,
            RecordedStatus::Differs => self.differs += 1,
            RecordedStatus::EngineOnly => self.engine_only += 1,
            RecordedStatus::Fault => self.fault += 1,
        }
    }

    /// Whether every case agreed with its record.
    fn clear(&self) -> bool {
        self.same == self.cases && self.cases > 0
    }
}

/// One case of a recorded report.
fn recorded_line(run: &Run, verdict: RecordedStatus) -> String {
    format!(
        "{} {}: rust=rust {} engine=recorded {}",
        RecordedStatus::word(verdict).to_uppercase(),
        run.name,
        matrix::visible(&run.rust.text()),
        matrix::visible(&run.engine.text())
    )
}

/// The recorded run as JSON, with the recorded verdict as its status.
fn recorded_json(runs: &[Run], verdicts: &[RecordedStatus]) -> String {
    let tally = RecordedTally::new(verdicts);
    let mut text = format!(
        "{{\"summary\":{{\"cases\":{},\"same\":{},\"recorded_differs\":{},\
         \"recorded_engine_only\":{},\"harness_fault\":{}}},\"cases\":[",
        tally.cases, tally.same, tally.differs, tally.engine_only, tally.fault
    );
    for (index, (run, verdict)) in runs.iter().zip(verdicts).enumerate() {
        if index > 0 {
            text.push(',');
        }
        let _ = write!(
            text,
            "{{\"name\":{},\"area\":{},\"status\":{},\"rust\":{},\"engine\":{}}}",
            json_string(&run.name),
            json_string(&run.area),
            json_string(verdict.word()),
            json_outcome(&run.rust),
            json_outcome(&run.engine)
        );
    }
    text.push_str("]}");
    text
}

/// One outcome as the JSON object the survey reads.
fn json_outcome(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Answer { kind, text } => format!(
            "{{\"outcome\":\"ok\",\"kind\":{},\"text\":{}}}",
            json_string(kind),
            json_string(text)
        ),
        Outcome::Raised {
            class,
            message_kind,
            message,
        } => format!(
            "{{\"outcome\":\"raise\",\"class\":{},\"message_kind\":{},\"message\":{}}}",
            json_string(class),
            json_string(message_kind),
            json_string(message)
        ),
        Outcome::Unanswered { reason } => format!(
            "{{\"outcome\":\"noanswer\",\"reason\":{}}}",
            json_string(reason)
        ),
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

/// Re-digests a deliberately edited fixture.
fn resign(path: &Path, generator: &str) -> Result<ExitCode, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("{} is not readable: {error}", path.display()))?;
    let resigned = Recording::resign(&text, generator)?;
    std::fs::write(path, resigned)
        .map_err(|error| format!("{} is not writable: {error}", path.display()))?;
    eprintln!(
        "script_matrix: re-digested {} for generator {generator}; no answer was re-recorded",
        path.display()
    );
    Ok(ExitCode::SUCCESS)
}

/// One provenance line from the repository the matrix was built in.
fn git(arguments: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(env!("CARGO_MANIFEST_DIR"))
        .args(arguments)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| format!("git does not start: {error}"))?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(format!(
            "git {} failed: {}",
            arguments.join(" "),
            if error.is_empty() {
                format!("status {}", output.status)
            } else {
                error
            }
        ));
    }
    String::from_utf8(output.stdout)
        .map(|text| text.trim().to_owned())
        .map_err(|error| format!("git {} printed invalid text: {error}", arguments.join(" ")))
}

/// The number of runs that are not `SAME`.
fn differing(runs: &[Run]) -> usize {
    matrix::tally(runs).0.differ()
}

/// Prints the live report: the cases that need attention, then the counts.
fn report(runs: &[Run], options: &Options) {
    for run in runs {
        if run.status == Status::Same && !options.all {
            continue;
        }
        println!("{}", matrix::line(run));
    }
    let (whole, areas) = matrix::tally(runs);
    println!();
    for (area, counts) in &areas {
        let name = if area.is_empty() {
            "(root)"
        } else {
            area.as_str()
        };
        println!(
            "  {name:14} {} case(s): {} same, {} diverge, {} error-one-side, {} unanswered",
            counts.cases,
            counts.same,
            counts.diverge,
            counts.error_only_one_side,
            counts.unanswered
        );
    }
    println!(
        "{} case(s): {} same, {} diverge, {} error-one-side, {} unanswered (rust=rust vs engine=cpp)",
        whole.cases, whole.same, whole.diverge, whole.error_only_one_side, whole.unanswered
    );
}

/// Prints the recorded report, naming the fixture as the other side.
fn report_recorded(runs: &[Run], verdicts: &[RecordedStatus], all: bool) {
    for (run, verdict) in runs.iter().zip(verdicts) {
        if *verdict == RecordedStatus::Same && !all {
            continue;
        }
        println!("{}", recorded_line(run, *verdict));
    }
    let mut areas: BTreeMap<&str, RecordedTally> = BTreeMap::new();
    for (run, verdict) in runs.iter().zip(verdicts) {
        areas.entry(run.area.as_str()).or_default().add(*verdict);
    }
    let whole = RecordedTally::new(verdicts);
    println!();
    for (area, counts) in &areas {
        let name = if area.is_empty() { "(root)" } else { area };
        println!(
            "  {name:14} {} case(s): {} same, {} recorded-differs, {} recorded-engine-only, {} harness-fault",
            counts.cases, counts.same, counts.differs, counts.engine_only, counts.fault
        );
    }
    println!(
        "{} case(s): {} same, {} recorded-differs, {} recorded-engine-only, {} harness-fault (rust=rust vs engine=recorded)",
        whole.cases, whole.same, whole.differs, whole.engine_only, whole.fault
    );
}

/// Which comparison this run performs.
enum Mode {
    /// Both executors, which is the live comparison.
    Live,
    /// Write the compiled answers to a fixture.
    Record(PathBuf),
    /// Compare the Rust side with a fixture; never start the compiled side.
    Recorded(PathBuf),
    /// Re-digest a deliberately edited fixture.
    Resign(PathBuf),
    /// Check the fixture format without a corpus or an engine.
    SelfCheck,
}

/// The command line.
struct Options {
    /// The corpus directory.
    corpus: PathBuf,
    /// Substrings a case's name must hold; empty means every case.
    only: Vec<String>,
    /// Print every case's outcome, `SAME` included.
    all: bool,
    /// Print the matrix as JSON.
    json: bool,
    /// Print the script each case runs as.
    dump: bool,
    /// Which executors to run in live mode.
    sides: Sides,
    /// Write the record of the cases that are not `SAME`.
    baseline: Option<PathBuf>,
    /// The comparison mode.
    mode: Mode,
    /// The generator name written to, and required of, a recording.
    generator: String,
}

impl Options {
    /// The corpus the crate ships, unless one is named.
    const DEFAULT_CORPUS: &'static str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/corpus");

    /// Reads the arguments, refusing an unknown one rather than guessing.
    fn parse() -> Result<Self, String> {
        let mut arguments = std::env::args().skip(1);
        let mut options = Self {
            corpus: PathBuf::from(Self::DEFAULT_CORPUS),
            only: Vec::new(),
            all: false,
            json: false,
            dump: false,
            sides: Sides::Both,
            baseline: None,
            mode: Mode::Live,
            generator: String::from("script_matrix"),
        };
        while let Some(argument) = arguments.next() {
            match argument.as_str() {
                "--corpus" => match arguments.next() {
                    Some(value) => options.corpus = PathBuf::from(value),
                    None => return Err(String::from("--corpus needs a directory")),
                },
                "--only" => match arguments.next() {
                    Some(value) => options.only.push(value),
                    None => return Err(String::from("--only needs a substring")),
                },
                "--baseline" => match arguments.next() {
                    Some(value) => options.baseline = Some(PathBuf::from(value)),
                    None => return Err(String::from("--baseline needs a path")),
                },
                "--record" => match arguments.next() {
                    Some(value) => {
                        if !matches!(options.mode, Mode::Live) {
                            return Err(String::from(
                                "--record cannot be combined with a recorded mode",
                            ));
                        }
                        options.mode = Mode::Record(PathBuf::from(value));
                    }
                    None => return Err(String::from("--record needs a path")),
                },
                "--recorded" => match arguments.next() {
                    Some(value) => {
                        if !matches!(options.mode, Mode::Live) {
                            return Err(String::from(
                                "--recorded cannot be combined with another recording mode",
                            ));
                        }
                        options.mode = Mode::Recorded(PathBuf::from(value));
                    }
                    None => return Err(String::from("--recorded needs a path")),
                },
                "--no-engine" => match &options.mode {
                    Mode::Live => {
                        options.mode = Mode::Recorded(PathBuf::from(DEFAULT_RECORDED_FIXTURE));
                    }
                    Mode::Recorded(path) if path == Path::new(DEFAULT_RECORDED_FIXTURE) => {}
                    Mode::Recorded(_) => {
                        return Err(String::from(
                            "--no-engine uses the committed fixture; drop --recorded first",
                        ));
                    }
                    Mode::Record(_) | Mode::Resign(_) | Mode::SelfCheck => {
                        return Err(String::from(
                            "--no-engine cannot be combined with another recording mode",
                        ));
                    }
                },
                "--resign" => match arguments.next() {
                    Some(value) => {
                        if !matches!(options.mode, Mode::Live) {
                            return Err(String::from(
                                "--resign cannot be combined with another recording mode",
                            ));
                        }
                        options.mode = Mode::Resign(PathBuf::from(value));
                    }
                    None => return Err(String::from("--resign needs a path")),
                },
                "--self-check" => {
                    if !matches!(options.mode, Mode::Live) {
                        return Err(String::from(
                            "--self-check cannot be combined with another mode",
                        ));
                    }
                    options.mode = Mode::SelfCheck;
                }
                "--generator" => match arguments.next() {
                    Some(value) => {
                        if value.is_empty() || value.chars().any(char::is_control) {
                            return Err(String::from("--generator needs a plain name"));
                        }
                        options.generator = value.to_owned();
                    }
                    None => return Err(String::from("--generator needs a name")),
                },
                "--all" => options.all = true,
                "--json" => options.json = true,
                "--dump" => options.dump = true,
                "--side" => match arguments.next() {
                    Some(value) => match value.as_str() {
                        "rust" => options.sides = Sides::Rust,
                        "engine" => options.sides = Sides::Compiled,
                        "both" => options.sides = Sides::Both,
                        other => {
                            return Err(format!(
                                "--side takes rust, engine or both, not {other:?}"
                            ));
                        }
                    },
                    None => return Err(String::from("--side needs rust, engine or both")),
                },
                "--help" | "-h" => {
                    println!(
                        "script_matrix [--corpus <dir>] [--only <substring>]... [--all] [--json] \
                         [--dump] [--side rust|engine|both] [--baseline <path>] \
                         [--record <path> | --recorded <path> | --no-engine | --resign <path>] \
                         [--generator <name> | --self-check]"
                    );
                    std::process::exit(0);
                }
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        if !matches!(options.mode, Mode::Live) {
            if options.dump {
                return Err(String::from(
                    "--dump cannot be combined with a recording mode",
                ));
            }
            if !options.only.is_empty() {
                return Err(String::from(
                    "--only cannot be combined with a recording: a fixture holds the whole case set",
                ));
            }
            if options.baseline.is_some() {
                return Err(String::from(
                    "--baseline cannot be combined with a recording",
                ));
            }
            if options.sides != Sides::Both {
                return Err(String::from(
                    "--side cannot be combined with a recording: the mode selects the sides",
                ));
            }
        } else if options.generator != "script_matrix" {
            return Err(String::from("--generator is only for a recording"));
        }
        Ok(options)
    }

    /// Whether a case is in the selection.
    fn selects(&self, case: &Case) -> bool {
        if self.only.is_empty() {
            return true;
        }
        self.only.iter().any(|needle| case.name.contains(needle))
    }
}
