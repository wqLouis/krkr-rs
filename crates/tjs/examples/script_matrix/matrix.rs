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
//! * its comment names the rule it pins, with the engine source it cites;
//! * a case that reads state that outlives one engine declares it in its
//!   leading comment with `// isolated: process-global state`.
//!
//! # The two executors are serialised by construction
//!
//! The binding between a harness and the VM is process-global and single, so
//! each side runs on a fresh engine that is dropped before the other side
//! starts. That gives every case fresh globals, but not a fresh process: a
//! static outside the engine keeps its value across cases. A marked case runs
//! alone in a child process, so its answer is the one a fresh process gives.
//! Every other case stays in the parent, and only marked cases pay for a
//! spawn. The parent re-invokes the matrix binary with `--only <case>` and an
//! environment variable naming the exact case; the child runs that one case
//! locally and writes its two answers to diagnostics. The count of isolated
//! cases is reported there too, so the JSON and record modes stay machine
//! readable. A marker that is not exactly the form above, or a child that
//! cannot be read, is a harness fault.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tjs::vm::runtime::stream::{self, FileStreams};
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

/// The declaration a case writes in its leading comment.
const ISOLATION_DECLARATION: &str = "isolated: process-global state";

/// The marker as it appears in the case file.
const ISOLATION_MARKER: &str = "// isolated: process-global state";

/// The environment variable that makes a re-invoked matrix its child.
///
/// The child is the same example binary, and the corpus runner has no option
/// for this internal protocol. The variable carries the exact case name, so a
/// child never runs the rest of the corpus and never spawns a child of its
/// own.
const ISOLATION_CHILD_ENV: &str = "KRKR_SCRIPT_MATRIX_ISOLATED_CASE";

/// The prefix of the child's answer line on its diagnostics stream.
const REPLY_PREFIX: &str = "@isolated-reply\t";

/// The lifespan a case needs to answer truthfully.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Isolation {
    /// Fresh engines in the shared process are enough.
    SharedProcess,
    /// The case must run alone in a child process.
    ProcessGlobal,
}

/// One case of the corpus.
pub struct Case {
    /// The case's name: its path under the corpus root, without the extension.
    pub name: String,
    /// The corpus directory the case lives in; empty for a case at the root.
    pub area: String,
    /// The corpus root, which a child process is pointed back at.
    pub root: PathBuf,
    /// The case's text.
    pub source: String,
    /// What the case declares about its lifespan.
    pub isolation: Isolation,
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

/// The word a report names a status by.
pub fn status_word(status: Status) -> &'static str {
    match status {
        Status::Same => "SAME",
        Status::Diverge => "DIVERGE",
        Status::ErrorOnlyOneSide => "ERROR-ONE-SIDE",
        Status::Unanswered => "UNANSWERED",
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
/// directory. A leading isolation declaration is parsed with the case; an
/// unrecognised one is an error. A missing root, an unreadable file and an
/// empty corpus are errors: a matrix that ran no case is not a green matrix.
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
        let isolation = isolation_for(&source, &name)?;
        cases.push(Case {
            name,
            area,
            root: root.to_owned(),
            source,
            isolation,
        });
    }
    if cases.is_empty() {
        return Err(format!(
            "the corpus directory {} holds no .tjs case",
            root.display()
        ));
    }
    Ok(cases)
}

/// Reads a case's leading comment for an isolation declaration.
///
/// The marker is an exact line in the leading comment block. A comment that
/// starts with the word `isolated` but is not the exact declaration, or a
/// declaration after the first statement, is a harness fault: the matrix
/// cannot honour a request it has not recognised. Prose that mentions the
/// word in passing is unaffected, because the comment must begin with it.
fn isolation_for(source: &str, name: &str) -> Result<Isolation, String> {
    let mut leading = true;
    let mut isolation = Isolation::SharedProcess;
    for line in source.lines() {
        let trimmed = line.trim();
        let comment = match trimmed.strip_prefix("//") {
            Some(comment) => comment.trim_start(),
            None => {
                if !trimmed.is_empty() {
                    leading = false;
                }
                continue;
            }
        };
        let first = comment.split_whitespace().next();
        if !first.is_some_and(|word| word.starts_with("isolat")) {
            continue;
        }
        if !leading {
            return Err(format!(
                "the case {name} declares isolation after its first statement"
            ));
        }
        if comment != ISOLATION_DECLARATION {
            return Err(format!(
                "the case {name} has an unknown isolation declaration {comment:?}; \
                 expected {ISOLATION_MARKER:?}"
            ));
        }
        if isolation == Isolation::ProcessGlobal {
            return Err(format!("the case {name} declares isolation twice"));
        }
        isolation = Isolation::ProcessGlobal;
    }
    Ok(isolation)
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

impl Sides {
    /// The word the command line names this selection by.
    fn word(self) -> &'static str {
        match self {
            Self::Both => "both",
            Self::Rust => "rust",
            Self::Compiled => "engine",
        }
    }
}

/// Runs every case on the sides the caller asks for.
///
/// A marked case is handed to a child process, which runs that case alone.
/// Every other case stays in this process with the rest of the corpus. A run
/// of one side alone exists to tell a crash or a divergence apart when a case
/// takes the process down: the crash leaves no report, so the side that
/// survives is the side that did not crash.
pub fn run_all(cases: &[Case], sides: Sides) -> Vec<Run> {
    if let Ok(name) = std::env::var(ISOLATION_CHILD_ENV) {
        return run_isolation_child(cases, sides, &name);
    }
    let isolated = cases
        .iter()
        .filter(|case| case.isolation == Isolation::ProcessGlobal)
        .count();
    let mut runs = Vec::with_capacity(cases.len());
    for case in cases {
        match case.isolation {
            Isolation::SharedProcess => runs.extend(run_local(std::slice::from_ref(case), sides)),
            Isolation::ProcessGlobal => runs.push(run_isolated(case, sides)),
        }
    }
    eprintln!("script_matrix: {isolated} case(s) isolated (one fresh child process each)");
    runs
}

/// The child's whole job: run one named case locally and answer the parent.
///
/// The parent also passes `--only <name>` when it starts this process, so the
/// corpus runner selects that case; the exact name here is authoritative. The
/// answer goes to diagnostics because the runner owns standard output for its
/// usual report. A name that does not select exactly one case is a fault, not
/// a case run silently in the parent.
fn run_isolation_child(cases: &[Case], sides: Sides, name: &str) -> Vec<Run> {
    let mut matching = cases
        .iter()
        .enumerate()
        .filter(|(_, case)| case.name == name);
    let Some((index, _)) = matching.next() else {
        eprintln!(
            "{REPLY_PREFIX}{}\t\t",
            json_string(&format!("!fault:the child has no case named {name:?}"))
        );
        return Vec::new();
    };
    if matching.next().is_some() {
        eprintln!(
            "{REPLY_PREFIX}{}\t\t",
            json_string(&format!(
                "!fault:the child has more than one case named {name:?}"
            ))
        );
        return Vec::new();
    }
    let runs = run_local(std::slice::from_ref(&cases[index]), sides);
    eprintln!("{REPLY_PREFIX}{}", reply_line(&runs[0]));
    runs
}

/// Runs cases here, without spending a process on any of them.
///
/// The isolation child calls this after selecting one marked case, so a child
/// never spawns a child of its own.
pub fn run_local(cases: &[Case], sides: Sides) -> Vec<Run> {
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
        let status = compare_outcomes(&rust, &engine);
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

/// Runs one marked case in a child and reads its two outcomes back.
///
/// A child that cannot be started, or that does not answer for exactly this
/// case, is a harness fault: it is reported as an unanswered run rather than
/// being replaced with a local answer.
fn run_isolated(case: &Case, sides: Sides) -> Run {
    let (rust, engine) = match isolated_reply(case, sides) {
        Ok(outcomes) => outcomes,
        Err(fault) => {
            let outcome = Outcome::Unanswered {
                reason: format!("!isolation:{fault}"),
            };
            (outcome.clone(), outcome)
        }
    };
    let status = compare_outcomes(&rust, &engine);
    Run {
        name: case.name.clone(),
        area: case.area.clone(),
        rust,
        engine,
        status,
    }
}

/// Asks the child for the case's two outcomes.
fn isolated_reply(case: &Case, sides: Sides) -> Result<(Outcome, Outcome), String> {
    let binary = matrix_binary()?;
    let output = Command::new(&binary)
        .arg("--corpus")
        .arg(&case.root)
        .arg("--only")
        .arg(&case.name)
        .arg("--side")
        .arg(sides.word())
        .env(ISOLATION_CHILD_ENV, &case.name)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("{} does not start: {error}", binary.display()))?;
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let mut replies = stderr
        .lines()
        .filter_map(|line| line.strip_prefix(REPLY_PREFIX));
    let reply = replies.next().ok_or_else(|| {
        match stderr.lines().map(str::trim).find(|line| !line.is_empty()) {
            Some(line) => format!("the child sent no reply; it said: {line}"),
            None => String::from("the child sent no reply"),
        }
    })?;
    if replies.next().is_some() {
        return Err(String::from("the child sent more than one reply"));
    }
    let (name, rust, engine) = decode_child_reply(reply)?;
    if let Some(fault) = name.strip_prefix("!fault:") {
        return Err(format!("the child reported a fault: {fault}"));
    }
    if name != case.name {
        return Err(format!(
            "the child answered {name:?}, not the isolated case {:?}",
            case.name
        ));
    }
    Ok((rust, engine))
}

/// The matrix example the parent re-invokes.
///
/// The parent is normally that example itself. The corpus check includes this
/// module in a test binary under `target/debug/deps`, so the example is looked
/// up beside it and then in the neighbouring `examples` directory. A missing
/// binary is an error, never a local answer.
fn matrix_binary() -> Result<PathBuf, String> {
    let current =
        std::env::current_exe().map_err(|error| format!("this binary has no path: {error}"))?;
    let directory = current
        .parent()
        .ok_or_else(|| format!("{} has no directory", current.display()))?;
    let beside = directory.join("script_matrix");
    if beside.is_file() {
        return Ok(beside);
    }
    let in_examples = directory
        .parent()
        .map(|parent| parent.join("examples").join("script_matrix"));
    if let Some(path) = in_examples.filter(|path| path.is_file()) {
        return Ok(path);
    }
    Err(format!(
        "the matrix example is missing beside {}; build both with \
         `cargo build -p tjs --examples`",
        current.display()
    ))
}

/// The child's reply: one escaped line naming the case and its two outcomes.
fn reply_line(run: &Run) -> String {
    format!(
        "{}\t{}\t{}",
        json_string(&run.name),
        json_string(&run.rust.text()),
        json_string(&run.engine.text())
    )
}

/// Reads one line of a child's reply.
fn decode_child_reply(text: &str) -> Result<(String, Outcome, Outcome), String> {
    let mut lines = text.lines().filter(|line| !line.is_empty());
    let line = lines.next().ok_or("the child sent no reply")?;
    if lines.next().is_some() {
        return Err("the child sent more than one reply".to_owned());
    }
    let mut fields = line.split('\t');
    let name = decode_quoted(fields.next().ok_or("the reply has no case name")?)?;
    let rust = decode_outcome(&decode_quoted(
        fields.next().ok_or("the reply has no rust outcome")?,
    )?)?;
    let engine = decode_outcome(&decode_quoted(
        fields.next().ok_or("the reply has no engine outcome")?,
    )?)?;
    if fields.next().is_some() {
        return Err("the reply has too many fields".to_owned());
    }
    Ok((name, rust, engine))
}

/// Reads the JSON string a child escapes one field with.
fn decode_quoted(field: &str) -> Result<String, String> {
    let mut characters = field.chars();
    if characters.next() != Some('"') {
        return Err(format!("a reply field {field:?} is not a string"));
    }
    let mut text = String::new();
    loop {
        match characters.next() {
            Some('"') => return Ok(text),
            Some('\\') => match characters.next() {
                Some('n') => text.push('\n'),
                Some('r') => text.push('\r'),
                Some('t') => text.push('\t'),
                Some('"') => text.push('"'),
                Some('\\') => text.push('\\'),
                Some('u') => {
                    let mut value = 0u32;
                    for _ in 0..4 {
                        let digit = characters
                            .next()
                            .and_then(|character| character.to_digit(16))
                            .ok_or("a reply field has a bad unicode escape")?;
                        value = value * 16 + digit;
                    }
                    let character = char::from_u32(value)
                        .ok_or("a reply field has a bad unicode code point")?;
                    text.push(character);
                }
                Some(other) => {
                    return Err(format!("a reply field has a bad escape \\{other}"));
                }
                None => return Err("a reply field ends in an escape".to_owned()),
            },
            Some(character) => text.push(character),
            None => return Err("a reply field is unterminated".to_owned()),
        }
    }
}

/// Reads one outcome line as the shape the reporter produces.
pub fn parse_outcome(text: &str) -> Outcome {
    match text.strip_prefix("noanswer|") {
        Some(reason) => Outcome::Unanswered {
            reason: reason.to_owned(),
        },
        None => classify(text),
    }
}

/// Reads one escaped outcome as the shape the reporter produces.
fn decode_outcome(text: &str) -> Result<Outcome, String> {
    Ok(parse_outcome(text))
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
    // A bare engine has no storage namespace, so the matrix is the composition
    // root for the save/load members: it installs the local file host the
    // compiled engine has by its own stream factories.
    if stream::host().is_none() {
        stream::install(std::sync::Arc::new(FileStreams::local(PathBuf::new())));
    }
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
        RustExecutor::Rust => engine.exec_script(script, BLOCK_NAME),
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

/// `text` with every process address turned into `<address>`.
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

/// Compares two outcomes with the rule the live matrix uses.
///
/// A raise a handler cannot catch — a conversion failure the language makes
/// outside the catch machinery — leaves the script before the reporter runs, so
/// the run itself fails. The failure the host sees is then the outcome, and two
/// equal failures are an agreement; a case that never answered at all is not.
pub fn compare_outcomes(rust: &Outcome, engine: &Outcome) -> Status {
    classify_status(rust, engine)
}

/// The comparison rule behind [`compare_outcomes`].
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
        status_word(run.status),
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
            status_word(run.status),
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
            json_string(status_word(run.status)),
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
