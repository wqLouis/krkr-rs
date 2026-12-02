//! The C5 object-surface survey: one record per member, on both executors.
//!
//! The corpus drives two executors over one front end: the Rust executor with
//! the Rust natives, and the compiled engine's own entry. This example drives
//! the same pair, through `script_matrix` as a subprocess, and asks each side
//! the same questions about a class object, a throwaway instance or a value:
//! which names answer, in what order an object enumerates them, what `typeof`
//! answers for a name, what a callable answers for `length`, and whether a
//! write to a throwaway instance can be read back.
//!
//! Class objects are never written. The write probe always names a throwaway
//! instance, so a native setter cannot change a member the next probe reads.
//!
//! # How the order is observed
//!
//! The language has no member-enumeration statement. The observable route is
//! `Dictionary.assign`: it walks the source's members and writes them into a
//! throwaway dictionary, whose structured save lists its names in order. The
//! save goes to a file under the temporary corpus, which this example decodes
//! after each side has run. Values have no object to assign, so their order
//! column is the position in this instrument's candidate list; the report says
//! so rather than presenting a candidate list as an engine answer.
//!
//! The member set is the union of the names the two source trees register and
//! the names the two order walks produced. A name the source tables do not
//! have can still be found this way, and is reported as a gap, not smoothed
//! over. Nothing here changes a member set.
//!
//! ```sh
//! cargo build -p tjs --examples
//! ./target/debug/examples/object_surface
//! ```
//!
//! The report is `/tmp/c5-object-surface.md`; the raw records are also printed
//! one per line, so two runs can be diffed without the tables.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

/// The matrix example this survey drives, beside this binary.
const MATRIX: &str = "script_matrix";

/// The report this survey writes.
const REPORT: &str = "/tmp/c5-object-surface.md";

/// Names a member might have on either side.
const MATH_MEMBERS: &[&str] = &[
    "abs", "acos", "asin", "atan", "atan2", "ceil", "cos", "E", "exp", "floor", "LN10", "LN2",
    "log", "LOG10E", "LOG2E", "max", "min", "PI", "pow", "random", "round", "sin", "sqrt",
    "SQRT1_2", "SQRT2", "tan",
];

const DATE_MEMBERS: &[&str] = &[
    "finalize",
    "setYear",
    "setMonth",
    "setDate",
    "setHours",
    "setMinutes",
    "setSeconds",
    "setTime",
    "getDate",
    "getDay",
    "getHours",
    "getMinutes",
    "getMonth",
    "getSeconds",
    "getTime",
    "getTimezoneOffset",
    "getYear",
    "parse",
    "constructor",
    "toString",
];

const REGEXP_MEMBERS: &[&str] = &[
    "finalize",
    "compile",
    "_compile",
    "test",
    "match",
    "exec",
    "replace",
    "split",
    "matches",
    "start",
    "index",
    "lastIndex",
    "input",
    "lastMatch",
    "lastParen",
    "leftContext",
    "rightContext",
    "last",
    "constructor",
    "toString",
];

const EXCEPTION_MEMBERS: &[&str] = &[
    "finalize",
    "message",
    "trace",
    "name",
    "toString",
    "constructor",
];

const ARRAY_MEMBERS: &[&str] = &[
    "add",
    "assign",
    "assignStruct",
    "clear",
    "count",
    "erase",
    "find",
    "insert",
    "join",
    "length",
    "load",
    "loadStruct",
    "pack",
    "pop",
    "push",
    "remove",
    "reverse",
    "save",
    "saveStruct",
    "shift",
    "sort",
    "split",
    "unshift",
    "constructor",
    "toString",
];

const DICTIONARY_MEMBERS: &[&str] = &[
    "assign",
    "assignStruct",
    "clear",
    "load",
    "loadStruct",
    "save",
    "saveStruct",
    "count",
    "exists",
    "finalize",
    "getList",
    "member",
    "constructor",
    "toString",
];

const STRING_MEMBERS: &[&str] = &[
    "charAt",
    "indexOf",
    "toUpperCase",
    "toLowerCase",
    "substring",
    "substr",
    "sprintf",
    "replace",
    "escape",
    "split",
    "trim",
    "reverse",
    "repeat",
    "length",
    "concat",
    "slice",
    "match",
    "search",
    "toString",
];

const OCTET_MEMBERS: &[&str] = &["unpack", "length", "count", "slice", "toString"];

const SCALAR_MEMBERS: &[&str] = &[
    "length", "count", "toString", "valueOf", "unpack", "charAt", "sprintf",
];

/// What the expression a surface names is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A class object; the write probe uses a separate throwaway instance.
    Class,
    /// A throwaway instance; the write probe uses the same expression.
    Instance,
    /// A value; it has no object to enumerate or to write.
    Value,
}

/// One surface the survey asks about.
struct Surface {
    /// The label in the report and in case names.
    name: &'static str,
    /// The expression whose members are read and enumerated.
    expr: &'static str,
    /// The throwaway instance a write probe uses.
    instance: Option<&'static str>,
    /// The candidate names, from both source trees.
    candidates: &'static [&'static str],
    /// Whether this is a class, an instance or a value.
    kind: Kind,
}

/// The surfaces, in report order.
const SURFACES: &[Surface] = &[
    Surface {
        name: "Array_class",
        expr: "Array",
        instance: Some("new Array()"),
        candidates: ARRAY_MEMBERS,
        kind: Kind::Class,
    },
    Surface {
        name: "Array_instance",
        expr: "new Array()",
        instance: Some("new Array()"),
        candidates: ARRAY_MEMBERS,
        kind: Kind::Instance,
    },
    Surface {
        name: "Dictionary_class",
        expr: "Dictionary",
        instance: Some("new Dictionary()"),
        candidates: DICTIONARY_MEMBERS,
        kind: Kind::Class,
    },
    Surface {
        name: "Dictionary_instance",
        expr: "new Dictionary()",
        instance: Some("new Dictionary()"),
        candidates: DICTIONARY_MEMBERS,
        kind: Kind::Instance,
    },
    Surface {
        name: "Math_class",
        expr: "Math",
        instance: None,
        candidates: MATH_MEMBERS,
        kind: Kind::Class,
    },
    Surface {
        name: "Date_class",
        expr: "Date",
        instance: Some("new Date()"),
        candidates: DATE_MEMBERS,
        kind: Kind::Class,
    },
    Surface {
        name: "Date_instance",
        expr: "new Date()",
        instance: Some("new Date()"),
        candidates: DATE_MEMBERS,
        kind: Kind::Instance,
    },
    Surface {
        name: "RegExp_class",
        expr: "RegExp",
        instance: Some("new RegExp(\"a\")"),
        candidates: REGEXP_MEMBERS,
        kind: Kind::Class,
    },
    Surface {
        name: "RegExp_instance",
        expr: "new RegExp(\"a\")",
        instance: Some("new RegExp(\"a\")"),
        candidates: REGEXP_MEMBERS,
        kind: Kind::Instance,
    },
    Surface {
        name: "Exception_class",
        expr: "Exception",
        instance: Some("new Exception(\"x\")"),
        candidates: EXCEPTION_MEMBERS,
        kind: Kind::Class,
    },
    Surface {
        name: "Exception_instance",
        expr: "new Exception(\"x\")",
        instance: Some("new Exception(\"x\")"),
        candidates: EXCEPTION_MEMBERS,
        kind: Kind::Instance,
    },
    Surface {
        name: "String_value",
        expr: "w(\"abc\")",
        instance: None,
        candidates: STRING_MEMBERS,
        kind: Kind::Value,
    },
    Surface {
        name: "Octet_value",
        expr: "w(<% 41 42 43 %>)",
        instance: None,
        candidates: OCTET_MEMBERS,
        kind: Kind::Value,
    },
    Surface {
        name: "Integer_value",
        expr: "w(7)",
        instance: None,
        candidates: SCALAR_MEMBERS,
        kind: Kind::Value,
    },
    Surface {
        name: "Real_value",
        expr: "w(1.5)",
        instance: None,
        candidates: SCALAR_MEMBERS,
        kind: Kind::Value,
    },
    Surface {
        name: "Void_value",
        expr: "w(void)",
        instance: None,
        candidates: SCALAR_MEMBERS,
        kind: Kind::Value,
    },
    Surface {
        name: "Null_value",
        expr: "w(null)",
        instance: None,
        candidates: SCALAR_MEMBERS,
        kind: Kind::Value,
    },
    Surface {
        name: "Boolean_value",
        expr: "w(true)",
        instance: None,
        candidates: SCALAR_MEMBERS,
        kind: Kind::Value,
    },
];

/// The script helper a probe case uses.
const PRELUDE: &str = r#"function w(x) { return x; }
function osLen(value) {
    var kind = "?";
    try { kind = typeof (value.length); }
    catch (e) { return "raise:" + ("" + e.message); }
    if (kind == "undefined") { return "none"; }
    var text = "?";
    try { text = "" + (value.length); }
    catch (e) { text = "raise:" + ("" + e.message); }
    return kind + ":" + text;
}
"#;

/// Which executor a matrix run asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Side {
    /// The compiled engine.
    Engine,
    /// The Rust executor.
    Rust,
}

impl Side {
    /// The word the matrix's `--side` takes.
    fn word(self) -> &'static str {
        match self {
            Side::Engine => "engine",
            Side::Rust => "rust",
        }
    }
}

/// One matrix answer: the reporter's text, a raise, or the reason it gave none.
#[derive(Clone)]
struct Answer {
    /// The `out` the reporter saw.
    text: Option<String>,
    /// Why the run did not produce a text.
    reason: Option<String>,
    /// The message of a raise that escaped the reporter.
    message: Option<String>,
}

/// The two answers of one case.
struct Answers {
    /// The Rust executor's answer.
    rust: Answer,
    /// The compiled engine's answer.
    engine: Answer,
}

/// How a member compared.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// Both sides answered alike.
    Same,
    /// The engine has the member and the Rust side does not.
    MissingInRust,
    /// The Rust side has the member and the engine does not.
    ExtraInRust,
    /// Both have it, at a different enumeration position.
    OrderDiffers,
    /// Both have it, at the same position, and it answers differently.
    KindDiffers,
}

impl Verdict {
    /// The word in the report.
    fn word(self) -> &'static str {
        match self {
            Verdict::Same => "same",
            Verdict::MissingInRust => "missing-in-rust",
            Verdict::ExtraInRust => "extra-in-rust",
            Verdict::OrderDiffers => "order-differs",
            Verdict::KindDiffers => "kind-differs",
        }
    }
}

/// What one member answered on one side.
#[derive(Clone, PartialEq, Eq)]
struct Probe {
    /// Whether the name answered at all.
    present: bool,
    /// The answer, or `absent`.
    answer: String,
}

/// One comparable record.
struct Record {
    /// The surface this member belongs to.
    surface: String,
    /// The member name.
    name: String,
    /// The engine's enumeration position, when the surface has an order.
    order_engine: Option<usize>,
    /// The Rust side's enumeration position.
    order_rust: Option<usize>,
    /// What the engine answered.
    engine: Probe,
    /// What the Rust executor answered.
    rust: Probe,
    /// What a write to a throwaway instance read back on the engine.
    set_engine: String,
    /// What a write to a throwaway instance read back on the Rust side.
    set_rust: String,
    /// How the two compare.
    verdict: Verdict,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            println!("object_surface: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let executable =
        std::env::current_exe().map_err(|error| format!("this binary has no path: {error}"))?;
    let directory = executable
        .parent()
        .ok_or_else(|| format!("{} has no directory", executable.display()))?;
    let matrix = directory.join(MATRIX);
    if !matrix.is_file() {
        return Err(format!(
            "the matrix example is missing at {}; build both with `cargo build -p tjs --examples`",
            matrix.display()
        ));
    }
    let corpus = PathBuf::from(format!("/tmp/object_surface-{}", std::process::id()));
    clear(&corpus)?;
    fs::create_dir_all(&corpus)
        .map_err(|error| format!("{} is not created: {error}", corpus.display()))?;
    let survey = survey(&matrix, &corpus);
    let cleared = clear(&corpus);
    let records = survey?;
    cleared?;
    let report = report(&records);
    fs::write(REPORT, &report).map_err(|error| format!("{REPORT} is not writable: {error}"))?;
    println!("wrote {REPORT} ({} member record(s))", records.len());
    for record in &records {
        println!("{}", raw(record));
    }
    println!("{}", summary(&records));
    Ok(())
}

/// Removes the temporary corpus, from a path this process owns.
fn clear(corpus: &Path) -> Result<(), String> {
    match fs::remove_dir_all(corpus) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("{} is not removable: {error}", corpus.display())),
    }
}

/// Writes one case into the corpus.
fn put(corpus: &Path, name: &str, source: &str) -> Result<(), String> {
    let path = corpus.join(format!("{name}.tjs"));
    fs::write(&path, source).map_err(|error| format!("{} is not writable: {error}", path.display()))
}

/// Where one side's order save goes.
fn order_path(corpus: &Path, name: &str) -> PathBuf {
    corpus.join(format!("{name}.txt"))
}

/// The script that asks one side for an object's enumeration order.
fn order_script(surface: &Surface, path: &Path) -> String {
    let quoted = format!("{:?}", path.to_string_lossy());
    format!(
        r#"var target = new Dictionary();
var state = "!unrun";
try {{ (Dictionary.assign incontextof target)({expr}); state = "assigned"; }}
catch (e) {{ state = "raise:" + ("" + e.message); }}
if (state == "assigned") {{
    var frame = [target];
    try {{ frame.saveStruct({path}, ""); }}
    catch (e2) {{ state = "save:" + ("" + e2.message); }}
}}
out = state;
"#,
        expr = surface.expr,
        path = quoted
    )
}

/// The script that reads one candidate's answer on one side.
///
/// Each name is its own statement, with its own handler: a native read that
/// raises outside the handler must not silence the rest of the survey. Direct
/// member syntax is used because an indirect read followed by `typeof` answers
/// the value rather than its kind on both executors.
fn probe_script(surface: &Surface, name: &str) -> String {
    let mut script = String::from(PRELUDE);
    script.push_str("var target = ");
    script.push_str(surface.expr);
    script.push_str(";\nvar answer = \"!absent\";\n");
    script.push_str("try { var value = target.");
    script.push_str(name);
    script.push_str("; answer = typeof (value); ");
    script.push_str("if (answer != \"undefined\" && answer.indexOf(\"raise:\") < 0) { ");
    script.push_str("answer = answer + \"|len=\" + osLen(value); } } ");
    script.push_str("catch (e) { answer = \"raise:\" + (\"\" + e.message); }\n");
    if surface.kind == Kind::Value {
        script.push_str("if (answer == \"!absent\" || answer == \"undefined\" || ");
        script.push_str("answer.indexOf(\"does not exist\") >= 0 || ");
        script.push_str("answer.indexOf(\"raise:\") >= 0) { ");
        script.push_str("try { var called = target.");
        script.push_str(name);
        script.push_str("(); answer = \"call:\" + typeof (called) + \"|len=none\"; } ");
        script.push_str("catch (e2) { var text = \"\" + e2.message; ");
        script.push_str("if (text.indexOf(\"does not exist\") >= 0) { answer = \"!absent\"; } ");
        script.push_str("else { answer = \"raise:\" + text + \"|len=none\"; } } }\n");
    }
    script.push_str("out = answer;\n");
    script
}

/// The script that writes one candidate to a throwaway instance and reads it.
fn set_script(instance: &str, name: &str) -> String {
    let mut script = String::from(PRELUDE);
    script.push_str("var target = ");
    script.push_str(instance);
    script.push_str(";\nvar answer = \"n/a\";\n");
    script.push_str("try { target.");
    script.push_str(name);
    script.push_str(" = 12345; var text = \"!notext\"; ");
    script.push_str("try { text = \"\" + (target.");
    script.push_str(name);
    script.push_str("); } catch (e2) { text = \"!notext\"; } ");
    script.push_str("if (text == \"12345\") { answer = \"set\"; } ");
    script.push_str("else { answer = \"kept:\" + text; } } ");
    script.push_str("catch (e) { answer = \"raise:\" + (\"\" + e.message); }\n");
    script.push_str("out = answer;\n");
    script
}

/// Runs the matrix over the corpus for one side and reads its case answers.
fn drive(matrix: &Path, corpus: &Path, side: Side) -> Result<BTreeMap<String, Answers>, String> {
    let output = Command::new(matrix)
        .arg("--corpus")
        .arg(corpus)
        .arg("--json")
        .arg("--side")
        .arg(side.word())
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("{} does not start: {error}", matrix.display()))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    match read_answers(&stdout) {
        Ok(answers) => Ok(answers),
        Err(error) => {
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            let detail = stderr.lines().map(str::trim).find(|line| !line.is_empty());
            match detail {
                Some(line) => Err(format!(
                    "{side:?} matrix report is unreadable: {error}; the matrix said: {line}"
                )),
                None => Err(format!(
                    "{side:?} matrix report is unreadable: {error}; the matrix produced no diagnostics"
                )),
            }
        }
    }
}

/// Reads one case's two answers from the matrix's JSON report.
fn read_answers(stdout: &str) -> Result<BTreeMap<String, Answers>, String> {
    let report = JsonParser::new(stdout).parse()?;
    let cases = field(&report, "cases").ok_or("the report has no cases")?;
    let list = match cases {
        Json::Array(items) => items,
        _ => return Err("the report's cases are not a list".into()),
    };
    let mut answers = BTreeMap::new();
    for case in list {
        let name = field(case, "name")
            .and_then(as_text)
            .ok_or("a case has no name")?;
        let rust = read_answer(case, "rust")?;
        let engine = read_answer(case, "engine")?;
        answers.insert(name.to_owned(), Answers { rust, engine });
    }
    if answers.is_empty() {
        return Err("the report holds no case".into());
    }
    Ok(answers)
}

/// Reads one side out of one case.
fn read_answer(case: &Json, side: &str) -> Result<Answer, String> {
    let object = field(case, side).ok_or_else(|| format!("a case has no {side} answer"))?;
    Ok(Answer {
        text: field(object, "text").and_then(as_text).map(str::to_owned),
        reason: field(object, "reason").and_then(as_text).map(str::to_owned),
        message: field(object, "message")
            .and_then(as_text)
            .map(str::to_owned),
    })
}

/// The named field of a JSON object.
fn field<'a>(json: &'a Json, key: &str) -> Option<&'a Json> {
    match json {
        Json::Object(items) => items
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value),
        _ => None,
    }
}

/// A JSON value that is a string.
fn as_text(json: &Json) -> Option<&str> {
    match json {
        Json::Text(text) => Some(text),
        _ => None,
    }
}

/// The whole survey: order first, then the answers over the union of names.
fn survey(matrix: &Path, corpus: &Path) -> Result<Vec<Record>, String> {
    let mut order_cases = Vec::new();
    for surface in SURFACES {
        if surface.kind == Kind::Value {
            continue;
        }
        let case = format!("order_{}", surface.name);
        put(
            corpus,
            &case,
            &order_script(surface, &order_path(corpus, &case)),
        )?;
        order_cases.push((case, surface.name));
    }

    let mut orders: HashMap<(String, Side), Vec<String>> = HashMap::new();
    for side in [Side::Engine, Side::Rust] {
        let answers = drive(matrix, corpus, side)?;
        for (case, surface) in &order_cases {
            let answer = answers
                .get(case)
                .ok_or_else(|| format!("the {side:?} report has no {case}"))?;
            let text = answer_for(case, side, answer)?;
            if text == "assigned" {
                let bytes = fs::read(order_path(corpus, case)).map_err(|error| {
                    format!(
                        "{} is not readable: {error}",
                        order_path(corpus, case).display()
                    )
                })?;
                let names = ordered_names(&decode_utf16(&bytes)?)?;
                orders.insert(((*surface).to_owned(), side), names);
            }
        }
    }

    let mut member_cases: Vec<(String, String, String, Option<String>)> = Vec::new();
    for surface in SURFACES {
        let names = candidates(surface, &orders);
        for (index, name) in names.iter().enumerate() {
            let probe = format!("probe_{}_{:03}", surface.name, index);
            put(corpus, &probe, &probe_script(surface, name))?;
            let set = match surface.instance {
                Some(instance) => {
                    let case = format!("set_{}_{:03}", surface.name, index);
                    put(corpus, &case, &set_script(instance, name))?;
                    Some(case)
                }
                None => None,
            };
            member_cases.push((surface.name.to_owned(), name.clone(), probe, set));
        }
    }

    let rust = drive(matrix, corpus, Side::Rust)?;
    let engine = drive(matrix, corpus, Side::Engine)?;
    let mut records = Vec::new();
    for (surface, name, probe_case, set_case) in &member_cases {
        let rust_case = rust
            .get(probe_case)
            .ok_or_else(|| format!("the Rust report has no {probe_case}"))?;
        let engine_case = engine
            .get(probe_case)
            .ok_or_else(|| format!("the engine report has no {probe_case}"))?;
        let rust_probe = classify(&answer_or_raise(probe_case, Side::Rust, rust_case)?);
        let engine_probe = classify(&answer_or_raise(probe_case, Side::Engine, engine_case)?);
        if !rust_probe.present && !engine_probe.present {
            continue;
        }
        let (set_rust, set_engine) = match set_case {
            Some(case) => {
                let rust_case = rust
                    .get(case)
                    .ok_or_else(|| format!("the Rust report has no {case}"))?;
                let engine_case = engine
                    .get(case)
                    .ok_or_else(|| format!("the engine report has no {case}"))?;
                (
                    answer_or_raise(case, Side::Rust, rust_case)?,
                    answer_or_raise(case, Side::Engine, engine_case)?,
                )
            }
            None => (String::from("n/a"), String::from("n/a")),
        };
        let order_engine = orders.get(&(surface.clone(), Side::Engine));
        let order_rust = orders.get(&(surface.clone(), Side::Rust));
        let position = |list: Option<&Vec<String>>| -> Option<usize> {
            match list {
                None => None,
                Some(values) => values
                    .iter()
                    .position(|value| value == name)
                    .map(|index| index + 1),
            }
        };
        let order_engine = position(order_engine);
        let order_rust = position(order_rust);
        let verdict = verdict(&engine_probe, &rust_probe, order_engine, order_rust);
        records.push(Record {
            surface: surface.clone(),
            name: name.clone(),
            order_engine,
            order_rust,
            engine: engine_probe,
            rust: rust_probe,
            set_engine,
            set_rust,
            verdict,
        });
    }
    Ok(records)
}

/// The candidate names of a surface, with the observed order names added.
fn candidates(surface: &Surface, orders: &HashMap<(String, Side), Vec<String>>) -> Vec<String> {
    let mut names: Vec<String> = surface
        .candidates
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    for side in [Side::Engine, Side::Rust] {
        if let Some(observed) = orders.get(&(surface.name.to_owned(), side)) {
            for name in observed {
                if !names.iter().any(|known| known == name) {
                    names.push(name.clone());
                }
            }
        }
    }
    names
}

/// The text of one side of an order case.
fn answer_for<'a>(case: &str, side: Side, answers: &'a Answers) -> Result<&'a str, String> {
    let answer = match side {
        Side::Rust => &answers.rust,
        Side::Engine => &answers.engine,
    };
    match (&answer.text, &answer.reason) {
        (Some(text), _) => Ok(text),
        (None, Some(reason)) => Err(format!("{case} answered no text: {reason}")),
        (None, None) => Err(format!("{case} has no answer")),
    }
}

/// One side's answer to a write case, including a raise that escaped it.
fn answer_or_raise(case: &str, side: Side, answers: &Answers) -> Result<String, String> {
    let answer = match side {
        Side::Rust => &answers.rust,
        Side::Engine => &answers.engine,
    };
    match (&answer.text, &answer.message) {
        (Some(text), _) => Ok(text.clone()),
        (None, Some(message)) => Ok(format!("!raise:{message}")),
        (None, None) => match &answer.reason {
            Some(reason) => Err(format!("{case} answered no write result: {reason}")),
            None => Err(format!("{case} has no write result")),
        },
    }
}

/// Whether an answer means the name exists, and its comparable answer text.
fn classify(answer: &str) -> Probe {
    let absent = answer == "!absent"
        || answer == "absent"
        || answer == "undefined"
        || answer.contains("does not exist");
    Probe {
        present: !absent,
        answer: if absent {
            String::from("absent")
        } else {
            answer.to_owned()
        },
    }
}

/// The verdict for one member.
fn verdict(
    engine: &Probe,
    rust: &Probe,
    order_engine: Option<usize>,
    order_rust: Option<usize>,
) -> Verdict {
    match (engine.present, rust.present) {
        (false, true) => Verdict::ExtraInRust,
        (true, false) => Verdict::MissingInRust,
        (false, false) => Verdict::Same,
        (true, true) => {
            if order_engine != order_rust {
                Verdict::OrderDiffers
            } else if engine.answer != rust.answer {
                Verdict::KindDiffers
            } else {
                Verdict::Same
            }
        }
    }
}

/// Decodes the structured save's UTF-16 file, including its byte-order mark.
fn decode_utf16(bytes: &[u8]) -> Result<String, String> {
    if !bytes.len().is_multiple_of(2) {
        return Err("the order save has an odd byte count".into());
    }
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        units.push(u16::from_le_bytes([pair[0], pair[1]]));
    }
    let body = match units.first() {
        Some(&0xfeff) => &units[1..],
        _ => &units[..],
    };
    char::decode_utf16(body.iter().copied())
        .map(|unit| unit.map_err(|error| format!("the order save has a bad unit: {error}")))
        .collect()
}

/// The member names a structured save lists, in the order it lists them.
fn ordered_names(text: &str) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if !trimmed.starts_with('"') {
            continue;
        }
        let rest = &trimmed[1..];
        let end = rest
            .find('"')
            .ok_or_else(|| format!("an order save line has no closing quote: {line:?}"))?;
        let name = &rest[..end];
        if !name.is_empty()
            && name
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '_')
        {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

/// The table, the summary and the raw records.
fn report(records: &[Record]) -> String {
    let mut text = String::from("# C5 object surface\n\n");
    text.push_str("The engine is the oracle. `order` is the position in the object's\n");
    text.push_str("enumeration walk for objects, and in this instrument's candidate list\n");
    text.push_str("for values. `set` is a write to a throwaway instance, never to a class\n");
    text.push_str("object; `n/a` means there is no writable instance to probe.\n\n");
    for surface in SURFACES {
        let rows: Vec<&Record> = records
            .iter()
            .filter(|record| record.surface == surface.name)
            .collect();
        text.push_str(&format!("## {}\n\n", surface.name));
        text.push_str("| member | order E/R | engine | rust | set E/R | verdict |\n");
        text.push_str("|---|---|---|---|---|---|\n");
        for record in rows {
            text.push_str(&format!(
                "| `{}` | {}/{} | `{}` | `{}` | {}/{} | {} |\n",
                record.name,
                cell(record.order_engine),
                cell(record.order_rust),
                record.engine.answer,
                record.rust.answer,
                record.set_engine,
                record.set_rust,
                record.verdict.word()
            ));
        }
        text.push('\n');
    }
    text.push_str("## Summary\n\n");
    text.push_str(
        "| surface | same | missing-in-rust | extra-in-rust | order-differs | kind-differs |\n",
    );
    text.push_str("|---|---:|---:|---:|---:|---:|\n");
    for surface in SURFACES {
        let counts = counts(records, surface.name);
        text.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} |\n",
            surface.name, counts[0], counts[1], counts[2], counts[3], counts[4]
        ));
    }
    let all = [0usize, 1, 2, 3, 4].map(|index| {
        records
            .iter()
            .filter(|record| verdict_index(record.verdict) == index)
            .count()
    });
    text.push_str(&format!(
        "| **all** | {} | {} | {} | {} | {} |\n\n",
        all[0], all[1], all[2], all[3], all[4]
    ));
    let mut worst: Option<(&str, usize)> = None;
    for surface in SURFACES {
        let counts = counts(records, surface.name);
        let differing = counts[1] + counts[2] + counts[3] + counts[4];
        match worst {
            Some((_, best)) if differing <= best => {}
            _ => worst = Some((surface.name, differing)),
        }
    }
    match worst {
        Some((name, count)) => text.push_str(&format!(
            "Worst surface: `{name}` with {count} differing member(s).\n\n"
        )),
        None => text.push_str("No surface was surveyed.\n\n"),
    }
    text.push_str("## Raw records\n\n");
    text.push_str("```text\n");
    for record in records {
        text.push_str(&raw(record));
        text.push('\n');
    }
    text.push_str("```\n");
    text
}

/// The verdict counts of one surface, in verdict order.
fn counts(records: &[Record], surface: &str) -> [usize; 5] {
    let mut counts = [0usize; 5];
    for record in records {
        if record.surface == surface {
            counts[verdict_index(record.verdict)] += 1;
        }
    }
    counts
}

/// The column a verdict belongs to.
fn verdict_index(verdict: Verdict) -> usize {
    match verdict {
        Verdict::Same => 0,
        Verdict::MissingInRust => 1,
        Verdict::ExtraInRust => 2,
        Verdict::OrderDiffers => 3,
        Verdict::KindDiffers => 4,
    }
}

/// One optional position as a table cell.
fn cell(position: Option<usize>) -> String {
    match position {
        Some(value) => value.to_string(),
        None => String::from("-"),
    }
}

/// One diffable line for a record.
fn raw(record: &Record) -> String {
    format!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
        record.surface,
        record.name,
        cell(record.order_engine),
        cell(record.order_rust),
        record.engine.answer,
        record.rust.answer,
        record.set_engine,
        record.set_rust,
        record.verdict.word()
    )
}

/// The short console summary.
fn summary(records: &[Record]) -> String {
    let mut text = String::from("verdict counts: ");
    for index in 0..5 {
        if index > 0 {
            text.push_str(", ");
        }
        let count = records
            .iter()
            .filter(|record| verdict_index(record.verdict) == index)
            .count();
        let word = match index {
            0 => Verdict::Same,
            1 => Verdict::MissingInRust,
            2 => Verdict::ExtraInRust,
            3 => Verdict::OrderDiffers,
            _ => Verdict::KindDiffers,
        };
        text.push_str(&format!("{}={}", word.word(), count));
    }
    text
}

/// A JSON value, read without a dependency.
#[derive(Clone, Debug)]
enum Json {
    /// `null`.
    Null,
    /// A boolean.
    Bool,
    /// A number.
    Number,
    /// A string.
    Text(String),
    /// An array.
    Array(Vec<Json>),
    /// An object's fields, in report order.
    Object(Vec<(String, Json)>),
}

/// The smallest JSON reader that can read the matrix's report.
struct JsonParser<'a> {
    /// The bytes of the report.
    bytes: &'a [u8],
    /// The position of the next byte.
    at: usize,
}

impl<'a> JsonParser<'a> {
    /// A parser over one report.
    fn new(text: &'a str) -> Self {
        Self {
            bytes: text.as_bytes(),
            at: 0,
        }
    }

    /// Reads the whole report, refusing trailing text.
    fn parse(mut self) -> Result<Json, String> {
        let value = self.value()?;
        self.whitespace();
        if self.at == self.bytes.len() {
            Ok(value)
        } else {
            Err("text follows the JSON report".into())
        }
    }

    /// Skips JSON whitespace.
    fn whitespace(&mut self) {
        while let Some(byte) = self.bytes.get(self.at) {
            if byte.is_ascii_whitespace() {
                self.at += 1;
            } else {
                break;
            }
        }
    }

    /// Reads one value.
    fn value(&mut self) -> Result<Json, String> {
        self.whitespace();
        let byte = *self
            .bytes
            .get(self.at)
            .ok_or_else(|| "the JSON report ends early".to_string())?;
        match byte {
            b'{' => self.object(),
            b'[' => self.array(),
            b'"' => Ok(Json::Text(self.string()?)),
            b't' => {
                self.literal("true")?;
                Ok(Json::Bool)
            }
            b'f' => {
                self.literal("false")?;
                Ok(Json::Bool)
            }
            b'n' => {
                self.literal("null")?;
                Ok(Json::Null)
            }
            b'-' | b'0'..=b'9' => self.number(),
            other => Err(format!(
                "unexpected JSON byte {:?} at {}",
                other as char, self.at
            )),
        }
    }

    /// Reads a fixed literal.
    fn literal(&mut self, word: &str) -> Result<(), String> {
        if self.bytes[self.at..].starts_with(word.as_bytes()) {
            self.at += word.len();
            Ok(())
        } else {
            Err(format!("a JSON literal is broken at {}", self.at))
        }
    }

    /// Reads a number as text.
    fn number(&mut self) -> Result<Json, String> {
        let start = self.at;
        while let Some(byte) = self.bytes.get(self.at) {
            if byte.is_ascii_digit() || matches!(byte, b'-' | b'+' | b'.' | b'e' | b'E') {
                self.at += 1;
            } else {
                break;
            }
        }
        if self.at == start {
            return Err("a JSON number is empty".into());
        }
        Ok(Json::Number)
    }

    /// Reads an array.
    fn array(&mut self) -> Result<Json, String> {
        self.at += 1;
        let mut items = Vec::new();
        loop {
            self.whitespace();
            let byte = *self
                .bytes
                .get(self.at)
                .ok_or_else(|| "a JSON array ends early".to_string())?;
            if byte == b']' {
                self.at += 1;
                return Ok(Json::Array(items));
            }
            items.push(self.value()?);
            self.whitespace();
            let next = *self
                .bytes
                .get(self.at)
                .ok_or_else(|| "a JSON array has no closing bracket".to_string())?;
            match next {
                b',' => self.at += 1,
                b']' => {
                    self.at += 1;
                    return Ok(Json::Array(items));
                }
                other => return Err(format!("a JSON array has byte {:?}", other as char)),
            }
        }
    }

    /// Reads an object.
    fn object(&mut self) -> Result<Json, String> {
        self.at += 1;
        let mut fields = Vec::new();
        loop {
            self.whitespace();
            let byte = *self
                .bytes
                .get(self.at)
                .ok_or_else(|| "a JSON object ends early".to_string())?;
            if byte == b'}' {
                self.at += 1;
                return Ok(Json::Object(fields));
            }
            if byte != b'"' {
                return Err("a JSON object has a key that is not a string".into());
            }
            let key = self.string()?;
            self.whitespace();
            let colon = *self
                .bytes
                .get(self.at)
                .ok_or_else(|| "a JSON object has no colon".to_string())?;
            if colon != b':' {
                return Err("a JSON object has no colon".into());
            }
            self.at += 1;
            let value = self.value()?;
            fields.push((key, value));
            self.whitespace();
            let next = *self
                .bytes
                .get(self.at)
                .ok_or_else(|| "a JSON object has no closing brace".to_string())?;
            match next {
                b',' => self.at += 1,
                b'}' => {
                    self.at += 1;
                    return Ok(Json::Object(fields));
                }
                other => return Err(format!("a JSON object has byte {:?}", other as char)),
            }
        }
    }

    /// Reads a JSON string, including the escapes the matrix report uses.
    fn string(&mut self) -> Result<String, String> {
        let quote = *self
            .bytes
            .get(self.at)
            .ok_or_else(|| "a JSON string ends early".to_string())?;
        if quote != b'"' {
            return Err("a JSON string has no opening quote".into());
        }
        self.at += 1;
        let mut text = String::new();
        loop {
            let byte = *self
                .bytes
                .get(self.at)
                .ok_or_else(|| "a JSON string has no closing quote".to_string())?;
            self.at += 1;
            match byte {
                b'"' => return Ok(text),
                b'\\' => {
                    let escape = *self
                        .bytes
                        .get(self.at)
                        .ok_or_else(|| "a JSON string has no escape".to_string())?;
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
                            let code = self.hex4()?;
                            let character = char::from_u32(code)
                                .ok_or_else(|| format!("a JSON escape {code:#x} is not a unit"))?;
                            text.push(character);
                        }
                        other => {
                            return Err(format!("a JSON string has escape {:?}", other as char));
                        }
                    }
                }
                other if other < 0x20 => {
                    return Err(format!("a JSON string has control byte {other:#x}"));
                }
                other if other < 0x80 => text.push(other as char),
                _ => {
                    let start = self.at - 1;
                    let tail = std::str::from_utf8(&self.bytes[start..])
                        .map_err(|error| format!("a JSON string is not UTF-8: {error}"))?;
                    let character = tail
                        .chars()
                        .next()
                        .ok_or_else(|| "a JSON string has no character".to_string())?;
                    text.push(character);
                    self.at = start + character.len_utf8();
                }
            }
        }
    }

    /// Reads the four hex digits of a Unicode escape.
    fn hex4(&mut self) -> Result<u32, String> {
        let mut value = 0u32;
        for _ in 0..4 {
            let byte = *self
                .bytes
                .get(self.at)
                .ok_or_else(|| "a JSON Unicode escape ends early".to_string())?;
            self.at += 1;
            let digit = match byte {
                b'0'..=b'9' => u32::from(byte - b'0'),
                b'a'..=b'f' => u32::from(byte - b'a') + 10,
                b'A'..=b'F' => u32::from(byte - b'A') + 10,
                other => {
                    return Err(format!(
                        "a JSON Unicode escape has byte {:?}",
                        other as char
                    ));
                }
            };
            value = value * 16 + digit;
        }
        Ok(value)
    }
}
