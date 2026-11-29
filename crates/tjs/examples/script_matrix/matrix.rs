//! The script matrix: every case of the corpus run through both executors.
//!
//! The tree carries two executors over one front end. A case is a small
//! standalone script that leaves its answer in the global `out`; the same text
//! runs through the Rust executor ([`Tjs2Engine::exec_script_rust`]) and
//! through the compiled engine's own entry
//! ([`Tjs2Engine::exec_script_cpp`]), and the answers are compared. Every
//! report line names the executor it describes, so a line can never be read as
//! a comparison of one executor with itself.
//!
//! # The script a case becomes
//!
//! A case is a statement body, not a whole script: the matrix wraps it in a
//! reporter and runs the result as one block. The reporter is
//!
//! ```text
//! try { <case> ...report `out`... } catch (raised) { ...report the raise... }
//! ```
//!
//! so a raise is described by the same script on both sides and never depends
//! on how a host words an engine failure. The answer is one line of text:
//!
//! * `ok|<typeof out>|<text of out>` when the case answered,
//! * `raise|<class>|<typeof message>|<message>` when it raised, where a
//!   raised value that is not an object carries `!self` as the message kind
//!   and its own text as the message,
//! * `noanswer` when the case left no `out` at all.
//!
//! `class` is the raised value's `typeof`, and for an object the class the
//! object reports: `Object/exception` for a member of the `Exception` class,
//! `Object/object` for anything else. The text of a scalar is the language's
//! own conversion, so a case whose answer is a real compares the conversion
//! rule too; a case that wants an object's state asks for the state it means
//! (a member, a comparison, a rendered text) and not the object.
//!
//! # A case's obligations
//!
//! * it assigns `out` and does not `return` — a `return` skips the reporter;
//! * it leaves the global scope alone otherwise: names starting with `_mx` are
//!   the reporter's, and a case runs on an engine of its own so it cannot
//!   leak a name into another case;
//! * its comment names the rule it pins, with the engine source it cites.
//!
//! # The two executors are serialised by construction
//!
//! The binding between a harness and the VM is process-global and single, so
//! each side runs on a fresh engine that is dropped before the other side
//! starts. That also gives every case fresh globals.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use tjs::{Tjs2Engine, TjsValue};

/// The block name every case runs under.
pub const BLOCK_NAME: &str = "script_matrix";

/// The answer the reporter returns when the case left no `out`.
const NO_ANSWER: &str = "noanswer";

/// The reporter: the helper functions, defined once at the top of every case's
/// script.
///
/// Nothing here may raise: a raise from the reporter would be reported as the
/// case's own answer. `_mxScalar` therefore branches on `typeof` instead of
/// converting, and the two member reads of a raised object are guarded.
const PRELUDE: &str = r#"var _mxUnset = new Dictionary();
var out = _mxUnset;
function _mxScalar(value) {
    var kind = typeof value;
    if (kind == "Integer") { return "" + value; }
    if (kind == "Real") { return "" + value; }
    if (kind == "String") { return "" + value; }
    if (kind == "Octet") { return "<octet>"; }
    return "<" + kind + ">";
}
function _mxDescribe(raised) {
    var kind = typeof raised;
    if (kind != "Object") { return kind + "|!self|" + _mxScalar(raised); }
    var objectClass = "object";
    try {
        if (raised instanceof Exception) { objectClass = "exception"; }
    } catch (_mxInstanceof) {
        objectClass = "!instanceof";
    }
    var messageKind = "!none";
    var messageText = "";
    try {
        var message = raised.message;
        messageKind = typeof message;
        messageText = _mxScalar(message);
    } catch (_mxMissing) {
        messageKind = "!raise";
        messageText = _mxScalar(_mxMissing);
    }
    return kind + "/" + objectClass + "|" + messageKind + "|" + messageText;
}
"#;

/// One case of the corpus.
pub struct Case {
    /// The case's name: its path under the corpus root, without the extension.
    pub name: String,
    /// The corpus directory the case lives in; empty for a case at the root.
    pub area: String,
    /// The case's text.
    pub source: String,
}

/// What one executor answered for one case.
#[derive(Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The case answered: the `typeof` of `out`, and the text of `out`.
    Answer {
        /// `typeof out`.
        kind: String,
        /// The text of `out`.
        text: String,
    },
    /// The case raised: the raised value's class, the `typeof` of its message,
    /// and the message.
    Raised {
        /// `typeof` of the raised value, plus the object's class.
        class: String,
        /// `typeof` of the message the raised object carries.
        message_kind: String,
        /// The message itself.
        message: String,
    },
    /// The case left no answer, or the run failed before the reporter ran.
    Unanswered {
        /// Why there is no answer.
        reason: String,
    },
}

impl Outcome {
    /// The outcome as one line of text, for a report, a baseline or a diff.
    pub fn text(&self) -> String {
        match self {
            Outcome::Answer { kind, text } => format!("ok|{kind}|{text}"),
            Outcome::Raised {
                class,
                message_kind,
                message,
            } => format!("raise|{class}|{message_kind}|{message}"),
            Outcome::Unanswered { reason } => format!("{NO_ANSWER}|{reason}"),
        }
    }

    /// Whether this outcome is a raise.
    fn is_raised(&self) -> bool {
        matches!(self, Outcome::Raised { .. })
    }

    /// Whether this outcome is a plain answer.
    fn is_answer(&self) -> bool {
        matches!(self, Outcome::Answer { .. })
    }
}

/// How one case's two outcomes compare.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// The two executors answered the same thing.
    Same,
    /// Both answered, and the answers differ.
    Diverge,
    /// One raised and the other answered.
    ErrorOnlyOneSide,
    /// At least one side produced no answer: the case or the run is broken.
    Unanswered,
}

impl Status {
    /// The word a report names the status by.
    pub fn word(self) -> &'static str {
        match self {
            Status::Same => "SAME",
            Status::Diverge => "DIVERGE",
            Status::ErrorOnlyOneSide => "ERROR-ONE-SIDE",
            Status::Unanswered => "UNANSWERED",
        }
    }
}

/// One case, run on both sides.
pub struct Run {
    /// The case's name.
    pub name: String,
    /// The corpus directory the case lives in.
    pub area: String,
    /// The Rust executor's outcome.
    pub rust: Outcome,
    /// The compiled engine's outcome.
    pub engine: Outcome,
    /// How the two compare.
    pub status: Status,
}

/// The counts of one group of runs.
#[derive(Default, Clone, Copy)]
pub struct Tally {
    /// The number of cases.
    pub cases: usize,
    /// The number that agreed.
    pub same: usize,
    /// The number that disagreed.
    pub diverge: usize,
    /// The number where only one side raised.
    pub error_only_one_side: usize,
    /// The number with no answer on some side.
    pub unanswered: usize,
}

impl Tally {
    /// Adds one run's status to the counts.
    fn add(&mut self, status: Status) {
        self.cases += 1;
        match status {
            Status::Same => self.same += 1,
            Status::Diverge => self.diverge += 1,
            Status::ErrorOnlyOneSide => self.error_only_one_side += 1,
            Status::Unanswered => self.unanswered += 1,
        }
    }

    /// The number of cases that are not `SAME`.
    pub fn differ(&self) -> usize {
        self.diverge + self.error_only_one_side + self.unanswered
    }
}

/// Reads the corpus rooted at `root`.
///
/// The cases are the `.tjs` files under the root, in name order, so two runs
/// of the matrix run the same cases in the same order. The name is the file's
/// path under the root without the extension, and the area is its first
/// directory. A missing root, an unreadable file and an empty corpus are
/// errors: a matrix that ran no case is not a green matrix.
pub fn load_corpus(root: &Path) -> Result<Vec<Case>, String> {
    if !root.is_dir() {
        return Err(format!(
            "the corpus directory {} is missing",
            root.display()
        ));
    }
    let mut files = Vec::new();
    collect(root, root, &mut files)?;
    files.sort();
    let mut cases = Vec::with_capacity(files.len());
    for (name, path) in files {
        let source = fs::read_to_string(&path)
            .map_err(|error| format!("the case {} is unreadable: {error}", path.display()))?;
        let area = match name.split_once('/') {
            Some((area, _rest)) => area.to_owned(),
            None => String::new(),
        };
        cases.push(Case { name, area, source });
    }
    if cases.is_empty() {
        return Err(format!(
            "the corpus directory {} holds no .tjs case",
            root.display()
        ));
    }
    Ok(cases)
}

/// Appends every `.tjs` file under `directory`, as (name, path).
fn collect(
    root: &Path,
    directory: &Path,
    files: &mut Vec<(String, PathBuf)>,
) -> Result<(), String> {
    let entries = fs::read_dir(directory)
        .map_err(|error| format!("{} does not list: {error}", directory.display()))?;
    for entry in entries {
        let entry =
            entry.map_err(|error| format!("{} does not list: {error}", directory.display()))?;
        let path = entry.path();
        if path.is_dir() {
            collect(root, &path, files)?;
            continue;
        }
        if path.extension() != Some("tjs".as_ref()) {
            continue;
        }
        let name = match path.strip_prefix(root) {
            Ok(name) => name,
            Err(_) => {
                return Err(format!(
                    "{} is not under {}",
                    path.display(),
                    root.display()
                ));
            }
        };
        let name = name.to_string_lossy().replace('\\', "/");
        let name = match name.strip_suffix(".tjs") {
            Some(name) => name.to_owned(),
            None => name,
        };
        files.push((name, path));
    }
    Ok(())
}

/// The whole script a case runs as: the reporter, the case, the answer.
pub fn script_for(case: &Case) -> String {
    let mut script = String::with_capacity(PRELUDE.len() + case.source.len() + 512);
    script.push_str(PRELUDE);
    script.push_str("try {\n");
    script.push_str(&case.source);
    script.push_str("\n    if (out === _mxUnset) {\n        return \"");
    script.push_str(NO_ANSWER);
    script.push_str(
        "\";\n    }\n    var _mxKind = typeof out;\n    var _mxText = \"\";\n    try {\n        _mxText = _mxScalar(out);\n    } catch (_mxNoText) {\n        _mxText = \"<!notext>\";\n    }\n    return \"ok|\" + _mxKind + \"|\" + _mxText;\n} catch (_mxRaised) {\n    return \"raise|\" + _mxDescribe(_mxRaised);\n}\n",
    );
    script
}

/// Which executor a case runs on.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Sides {
    /// Both executors, which is the comparison.
    Both,
    /// The Rust executor only.
    Rust,
    /// The compiled engine only.
    Compiled,
}

/// Runs every case on the sides the caller asks for.
///
/// A run of one side alone exists to tell a crash or a divergence apart when a
/// case takes the process down: the crash leaves no report, so the side that
/// survives is the side that did not crash.
pub fn run_all(cases: &[Case], sides: Sides) -> Vec<Run> {
    let mut runs = Vec::with_capacity(cases.len());
    for case in cases {
        let script = script_for(case);
        let (rust, engine) = match sides {
            Sides::Both => (
                execute(&script, RustExecutor::Rust),
                execute(&script, RustExecutor::Compiled),
            ),
            Sides::Rust => {
                let rust = execute(&script, RustExecutor::Rust);
                let engine = Outcome::Unanswered {
                    reason: String::from("!notrun"),
                };
                (rust, engine)
            }
            Sides::Compiled => {
                let rust = Outcome::Unanswered {
                    reason: String::from("!notrun"),
                };
                let engine = execute(&script, RustExecutor::Compiled);
                (rust, engine)
            }
        };
        let status = classify_status(&rust, &engine);
        runs.push(Run {
            name: case.name.clone(),
            area: case.area.clone(),
            rust,
            engine,
            status,
        });
    }
    runs
}

/// Which executor a run goes through.
#[derive(Clone, Copy)]
enum RustExecutor {
    /// The Rust executor.
    Rust,
    /// The compiled engine's own entry.
    Compiled,
}

/// Runs one script on a fresh engine of the named executor.
///
/// The engine is dropped before this returns, so the next call — of either
/// executor — starts on an empty VM, which is what the process-global binding
/// requires.
fn execute(script: &str, executor: RustExecutor) -> Outcome {
    let engine = match Tjs2Engine::new() {
        Ok(engine) => engine,
        Err(error) => {
            return Outcome::Unanswered {
                reason: format!("!engine:{error}"),
            };
        }
    };
    // The engine's log channel reports every raise it handles, including the
    // ones a case catches on purpose. The reporter already carries a raise's
    // text, so the channel is silenced and it cannot be silenced on one side
    // only: both executors go through here.
    // SAFETY: no user data is passed, so the callback has nothing to
    // dereference.
    unsafe { engine.set_log_cb(None, std::ptr::null_mut()) };
    let answer = match executor {
        RustExecutor::Rust => engine.exec_script_rust(script, BLOCK_NAME),
        RustExecutor::Compiled => engine.exec_script_cpp(script, BLOCK_NAME),
    };
    let outcome = match answer {
        Ok(TjsValue::String(text)) => classify(&text),
        Ok(other) => Outcome::Unanswered {
            reason: format!("!answer:{other:?}"),
        },
        Err(error) => Outcome::Unanswered {
            reason: format!(
                "!failed:{}",
                without_addresses(&strip_frame(&error.to_string()))
            ),
        },
    };
    drop(engine);
    outcome
}

/// Reads the reporter's answer line, without the process addresses in it.
fn classify(text: &str) -> Outcome {
    if text == NO_ANSWER {
        return Outcome::Unanswered {
            reason: text.to_owned(),
        };
    }
    if let Some(rest) = text.strip_prefix("ok|") {
        return match rest.split_once('|') {
            Some((kind, body)) => Outcome::Answer {
                kind: kind.to_owned(),
                text: without_addresses(body),
            },
            None => Outcome::Unanswered {
                reason: format!("!malformed:{text}"),
            },
        };
    }
    if let Some(rest) = text.strip_prefix("raise|") {
        let mut parts = rest.splitn(3, '|');
        let class = parts.next().unwrap_or(MISSING_PART);
        let message_kind = parts.next().unwrap_or(MISSING_PART);
        let message = parts.next().unwrap_or(MISSING_PART);
        return Outcome::Raised {
            class: class.to_owned(),
            message_kind: message_kind.to_owned(),
            message: without_addresses(message),
        };
    }
    Outcome::Unanswered {
        reason: format!("!malformed:{text}"),
    }
}

/// `text` with every process address replaced by `<address>`.
///
/// An object's text carries the two addresses it holds, and where an object was
/// allocated is not an answer. An address is at least ten hexadecimal digits; a
/// number a case prints in hexadecimal is shorter, so it survives and a text
/// divergence in one is still visible.
pub fn without_addresses(text: &str) -> String {
    const MARKER: &str = "0x";
    const SHORTEST_ADDRESS: usize = 10;
    if !text.contains(MARKER) {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        if text[index..].starts_with(MARKER) {
            let digits = bytes[index + MARKER.len()..]
                .iter()
                .take_while(|byte| byte.is_ascii_hexdigit())
                .count();
            if digits >= SHORTEST_ADDRESS {
                out.push_str("0x<address>");
                index += MARKER.len() + digits;
                continue;
            }
        }
        let character = text[index..].chars().next().unwrap_or('\u{fffd}');
        out.push(character);
        index += character.len_utf8();
    }
    out
}

/// The reason a case the front end refuses carries.
///
/// Both executors run one front end, so a case it refuses is a corpus bug and
/// not an outcome: the run reports it and the matrix fails, however equal the
/// two refusals are.
const SYNTAX_ERROR: &str = "!failed:Syntax error";

/// The text a raise part falls back to when the reporter's line is truncated.
///
/// `splitn(3, '|')` over a line the reporter built always yields three parts;
/// a line that does not is reported as truncated rather than silently read as
/// an empty message.
const MISSING_PART: &str = "!truncated";

/// Compares the two outcomes.
///
/// A raise a handler cannot catch — a conversion failure the language makes
/// outside the catch machinery — leaves the script before the reporter runs, so
/// the run itself fails. The failure the host sees is then the outcome, and two
/// equal failures are an agreement; a case that never answered at all is not.
fn classify_status(rust: &Outcome, engine: &Outcome) -> Status {
    if (!rust.is_answer() && !rust.is_raised()) || (!engine.is_answer() && !engine.is_raised()) {
        return match (rust, engine) {
            (Outcome::Unanswered { reason: left }, Outcome::Unanswered { reason: right })
                if left == right
                    && left.starts_with("!failed:")
                    && !left.starts_with(SYNTAX_ERROR) =>
            {
                Status::Same
            }
            _ => Status::Unanswered,
        };
    }
    if rust.is_raised() != engine.is_raised() {
        return Status::ErrorOnlyOneSide;
    }
    if rust == engine {
        Status::Same
    } else {
        Status::Diverge
    }
}

/// A failure text without the leading `name(line): ` frame the executors add.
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
    let rest = &text[close + 1..];
    rest.trim_start_matches([':', ' ']).to_owned()
}

/// The whole-corpus counts and the per-area counts.
pub fn tally(runs: &[Run]) -> (Tally, BTreeMap<String, Tally>) {
    let mut whole = Tally::default();
    let mut areas: BTreeMap<String, Tally> = BTreeMap::new();
    for run in runs {
        whole.add(run.status);
        areas.entry(run.area.clone()).or_default().add(run.status);
    }
    (whole, areas)
}

/// One run as a report line.
///
/// Every outcome carries the executor that produced it, so a line that names
/// two outcomes names two executors.
pub fn line(run: &Run) -> String {
    format!(
        "{} {}: rust=rust {} engine=cpp {}",
        run.status.word(),
        run.name,
        visible(&run.rust.text()),
        visible(&run.engine.text())
    )
}

/// The baseline record: every case that is not `SAME`, one line each.
///
/// A line is `<status>\t<name>\t<rust=rust outcome>\t<engine=cpp outcome>`, so
/// the record says which executors produced the two outcomes as well as the
/// names of the cases. The test that runs the corpus compares this text with
/// the committed record, so a new difference and a fixed one are both a
/// failure until the record is regenerated.
pub fn baseline(runs: &[Run]) -> String {
    let mut text = String::new();
    text.push_str(HEADER);
    text.push('\n');
    for run in runs {
        if run.status == Status::Same {
            continue;
        }
        let _ = writeln!(
            text,
            "{}\t{}\trust=rust {}\tengine=cpp {}",
            run.status.word(),
            run.name,
            visible(&run.rust.text()),
            visible(&run.engine.text())
        );
    }
    text
}

/// The first line of the baseline record.
pub const HEADER: &str = "# every case whose two executors disagree, recorded by `crates/tjs/examples/script_matrix`; the corpus test in `crates/tjs/tests/script_matrix.rs` compares this record with the live run";

/// The matrix as JSON.
pub fn json(runs: &[Run]) -> String {
    let (whole, areas) = tally(runs);
    let mut text = String::new();
    text.push_str("{\"summary\":");
    text.push_str(&json_tally(&whole));
    text.push_str(",\"areas\":");
    text.push('{');
    let mut first = true;
    for (area, counts) in &areas {
        if !first {
            text.push(',');
        }
        first = false;
        let _ = write!(text, "{}:{}", json_string(area), json_tally(counts));
    }
    text.push('}');
    text.push_str(",\"cases\":[");
    for (index, run) in runs.iter().enumerate() {
        if index > 0 {
            text.push(',');
        }
        let _ = write!(
            text,
            "{{\"name\":{},\"area\":{},\"status\":{},\"rust\":{},\"engine\":{}}}",
            json_string(&run.name),
            json_string(&run.area),
            json_string(run.status.word()),
            json_side(&run.rust),
            json_side(&run.engine)
        );
    }
    text.push_str("]}");
    text
}

/// One side of a JSON case.
fn json_side(outcome: &Outcome) -> String {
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

/// One tally as a JSON object.
fn json_tally(tally: &Tally) -> String {
    format!(
        "{{\"cases\":{},\"same\":{},\"diverge\":{},\"error_only_one_side\":{},\"unanswered\":{}}}",
        tally.cases, tally.same, tally.diverge, tally.error_only_one_side, tally.unanswered
    )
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

/// The text with its control characters escaped, so one outcome stays on one
/// line of a report and a record.
pub fn visible(text: &str) -> String {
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
