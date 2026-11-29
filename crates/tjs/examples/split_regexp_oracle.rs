//! Records what the engine answers when a script splits an array with a
//! regular expression.
//!
//! `Array.split` takes a pattern, a text, a reserved slot and a flag that
//! drops the empty fields. The pattern may be a text or a `RegExp` object, and
//! the two take different paths inside the class: a text is a set of
//! characters, a `RegExp` is a match. The existing array record uses text
//! patterns only, so this recorder covers the object path: a match with no
//! group, a match with groups, the flags, a match that does not occur, the
//! text control, and the answer the member itself returns.
//!
//! Every probe names the call it makes, so the record is data rather than a
//! second script: `form` is what the probe reads back (`list` is the element
//! count and the joined fields, `ret` is whether the member answered the array
//! it split, `typeof_ret` is the kind of that answer). `pattern` is
//! `str:<text>`, `re:<source>` or `null`, `flags` is the regular-expression
//! flag text, and `purge` is a script literal.
//!
//! A probe the language raises records the raise as `!raise`. A probe that
//! never answers records `!hang`: an empty pattern matches the empty text at
//! the start and the split advances by the length of the match, so it never
//! leaves the first position. The table marks that row and never runs it; a
//! single probe can be run by name to see it for oneself:
//!
//! ```sh
//! timeout 3 cargo run -p tjs --example split_regexp_oracle -- regexp_empty_pattern
//! ```
//!
//! The record is written to `tests/fixtures/split_regexp.txt` atomically: the
//! whole table is written beside the fixture and renamed over it, so a failed
//! run leaves the old record in place.
//!
//! ```sh
//! cargo run -p tjs --example split_regexp_oracle
//! ```

use std::ffi::CStr;
use std::fs;
use std::path::PathBuf;
use std::ptr;

use tjs::vm::{
    TJS2_SCRIPT_OK, tjs2_script_compile, tjs2_script_error_message, tjs2_script_free,
    tjs2_script_status,
};
use tjs::{Tjs2Engine, TjsValue};

/// The fixture's first line, so that regenerating the record keeps the file
/// self-describing.
const HEADER: &str = "# the engine's answers, recorded by `crates/tjs/examples/split_regexp_oracle.rs`; regenerate with the command in the example's docs";

/// The kind a raised probe records.
const RAISED: &str = "!raise";

/// The kind a probe that never answers records.
const HANGS: &str = "!hang";

/// The script that builds the probe helpers.
///
/// The helpers are named functions because a script cannot declare one inside
/// an anonymous body, and they are deleted after the call so the global object
/// is left as it was.
const SETUP: &str = r#"function splitList(pattern, text, purge) {
    var a = new Array();
    a.split(pattern, text, void, purge);
    return (a.count) + ":" + (a.join("|"));
}
function splitReturn(pattern, text) {
    var a = new Array();
    var r = a.split(pattern, text);
    return (r instanceof Array) + ":" + (r.count);
}
function splitReturnType(pattern, text) {
    var a = new Array();
    return (typeof (a.split(pattern, text))) + ":";
}
function probeText(value) {
    return (typeof (value)) + ":" + ("" + value);
}
"#;

/// What one probe reads back from the split.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Form {
    /// The element count and the joined fields.
    List,
    /// Whether the member answered the array itself, and that array's count.
    Return,
    /// The kind of the member's answer.
    ReturnType,
    /// The value's own kind and text.
    Text,
}

impl Form {
    /// The word the record writes for this form.
    fn name(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Return => "ret",
            Self::ReturnType => "typeof_ret",
            Self::Text => "text",
        }
    }

    /// The helper the probe calls.
    fn helper(self) -> &'static str {
        match self {
            Self::List => "splitList",
            Self::Return => "splitReturn",
            Self::ReturnType => "splitReturnType",
            Self::Text => "probeText",
        }
    }
}

/// How the pattern is built.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pattern {
    /// A text: every character of it is a boundary.
    Text,
    /// A regular expression object, compiled from a source and a flag text.
    RegExp,
    /// TJS `null`.
    Null,
}

impl Pattern {
    /// The word the record writes for this pattern.
    fn name(self) -> &'static str {
        match self {
            Self::Text => "str",
            Self::RegExp => "re",
            Self::Null => "null",
        }
    }
}

/// One probe: what it builds, what it calls, and what it reads.
struct Probe {
    /// The id the record names the probe by.
    id: &'static str,
    /// What the probe reads back.
    form: Form,
    /// How the pattern is built.
    pattern: Pattern,
    /// The pattern's text: the delimiter text or the expression's source.
    source: &'static str,
    /// The regular expression's flag text; empty for a text pattern.
    flags: &'static str,
    /// The text the split runs over.
    text: &'static str,
    /// The purge argument, as a script literal.
    purge: &'static str,
}

/// One probe, built without the fields that are the same in most rows.
const fn probe(
    id: &'static str,
    form: Form,
    pattern: Pattern,
    source: &'static str,
    flags: &'static str,
    text: &'static str,
    purge: &'static str,
) -> Probe {
    Probe {
        id,
        form,
        pattern,
        source,
        flags,
        text,
        purge,
    }
}

/// The probes, in the order they run.
///
/// The text pattern is the control: the same call the existing array record
/// already holds. Everything after it differs only in the pattern's kind.
static PROBES: &[Probe] = &[
    // the control: a text pattern is a set of boundary characters
    probe(
        "string_control",
        Form::List,
        Pattern::Text,
        ",",
        "",
        "a,b,c",
        "void",
    ),
    probe(
        "string_control_purge",
        Form::List,
        Pattern::Text,
        ",",
        "",
        "a,,b",
        "true",
    ),
    // a regular expression without a group
    probe(
        "regexp_plain",
        Form::List,
        Pattern::RegExp,
        ",",
        "",
        "a,b,c",
        "void",
    ),
    probe(
        "regexp_plain_purge",
        Form::List,
        Pattern::RegExp,
        ",",
        "",
        "a,,b",
        "true",
    ),
    // the groups a match carries: are they fields?
    probe(
        "regexp_capture",
        Form::List,
        Pattern::RegExp,
        "(,)",
        "",
        "a,b,c",
        "void",
    ),
    probe(
        "regexp_capture_two_groups",
        Form::List,
        Pattern::RegExp,
        "(a)(b)",
        "",
        "xaby",
        "void",
    ),
    // the flags
    probe(
        "regexp_global_flag",
        Form::List,
        Pattern::RegExp,
        ",",
        "g",
        "a,b,c",
        "void",
    ),
    probe(
        "regexp_global_flag_purge",
        Form::List,
        Pattern::RegExp,
        ",",
        "g",
        "a,,b",
        "true",
    ),
    probe(
        "regexp_ignorecase_flag",
        Form::List,
        Pattern::RegExp,
        "A",
        "i",
        "aAa",
        "void",
    ),
    // a match of more than one character
    probe(
        "regexp_multichar",
        Form::List,
        Pattern::RegExp,
        "ab",
        "",
        "1ab2ab3",
        "void",
    ),
    probe(
        "regexp_class",
        Form::List,
        Pattern::RegExp,
        "[,;]",
        "",
        "a,b;c",
        "void",
    ),
    probe(
        "regexp_quantifier",
        Form::List,
        Pattern::RegExp,
        "[0-9]+",
        "",
        "a12b345c",
        "void",
    ),
    probe(
        "regexp_alternation",
        Form::List,
        Pattern::RegExp,
        "a|b",
        "",
        "cabd",
        "void",
    ),
    probe(
        "regexp_anchored_start",
        Form::List,
        Pattern::RegExp,
        "^a",
        "",
        "a,b",
        "void",
    ),
    // a pattern that does not occur
    probe(
        "regexp_no_match",
        Form::List,
        Pattern::RegExp,
        ";",
        "",
        "a,b",
        "void",
    ),
    // the ends and the empty fields
    probe(
        "regexp_leading",
        Form::List,
        Pattern::RegExp,
        ",",
        "",
        ",a",
        "void",
    ),
    probe(
        "regexp_leading_purge",
        Form::List,
        Pattern::RegExp,
        ",",
        "",
        ",a",
        "true",
    ),
    probe(
        "regexp_trailing",
        Form::List,
        Pattern::RegExp,
        ",",
        "",
        "a,",
        "void",
    ),
    probe(
        "regexp_trailing_purge",
        Form::List,
        Pattern::RegExp,
        ",",
        "",
        "a,",
        "true",
    ),
    probe(
        "regexp_consecutive",
        Form::List,
        Pattern::RegExp,
        ",",
        "",
        "a,,b",
        "void",
    ),
    probe(
        "regexp_consecutive_purge",
        Form::List,
        Pattern::RegExp,
        ",",
        "",
        "a,,b",
        "true",
    ),
    probe(
        "regexp_empty_text",
        Form::List,
        Pattern::RegExp,
        ",",
        "",
        "",
        "void",
    ),
    probe(
        "regexp_empty_text_purge",
        Form::List,
        Pattern::RegExp,
        ",",
        "",
        "",
        "true",
    ),
    // the pattern's own conversion: a null object, and an object that is not a
    // regular expression
    probe(
        "null_pattern",
        Form::List,
        Pattern::Null,
        "",
        "",
        "a,b",
        "void",
    ),
    // the pattern's own text
    probe("null_text", Form::Text, Pattern::Null, "", "", "", "void"),
    probe(
        "string_text",
        Form::Text,
        Pattern::Text,
        "[0-9]+",
        "",
        "",
        "void",
    ),
    probe(
        "null_pattern_plain",
        Form::List,
        Pattern::Null,
        "",
        "",
        "xbz",
        "void",
    ),
    // the purge flag's truthiness, on the object path
    probe(
        "regexp_purge_zero",
        Form::List,
        Pattern::RegExp,
        ",",
        "",
        "a,,b",
        "0",
    ),
    probe(
        "regexp_purge_two",
        Form::List,
        Pattern::RegExp,
        ",",
        "",
        "a,,b",
        "2",
    ),
    // the answer the member returns
    probe(
        "regexp_return",
        Form::Return,
        Pattern::RegExp,
        ",",
        "",
        "a,b",
        "void",
    ),
    probe(
        "string_return",
        Form::Return,
        Pattern::Text,
        ",",
        "",
        "a,b",
        "void",
    ),
    probe(
        "regexp_return_type",
        Form::ReturnType,
        Pattern::RegExp,
        ",",
        "",
        "a,b",
        "void",
    ),
    probe(
        "string_return_type",
        Form::ReturnType,
        Pattern::Text,
        ",",
        "",
        "a,b",
        "void",
    ),
];

/// A regular expression's own text is not recorded: the text carries the
/// object's address, so no two runs answer the same string, and a development
/// build appends the object's type to it. The split rows above say what the
/// member does with the object, which is the part with a rule.
///
/// The probe whose pattern matches the empty text: it never leaves the first
/// position.
const HANGING_PROBE: &str = "regexp_empty_pattern";

fn main() {
    let engine = match Tjs2Engine::new() {
        Ok(engine) => engine,
        Err(error) => fail(format_args!("the engine did not start: {error}")),
    };
    if let Err(error) = engine.exec_script_discard_cpp(SETUP, "split_regexp") {
        fail(format_args!("the engine rejected the setup: {error}"));
    }
    let only = std::env::args().nth(1);
    if let Some(id) = only {
        run_one(&engine, &id);
        return;
    }
    let mut table = String::new();
    table.push_str(HEADER);
    table.push('\n');
    for probe in PROBES {
        let row = record(&engine, probe);
        table.push_str(&row);
    }
    table.push_str(&format!(
        "{HANGING_PROBE}\t{}\t{}\t\t\t\tvoid\t{HANGS}\t\n",
        Form::List.name(),
        Pattern::RegExp.name(),
    ));
    let path = fixture_path();
    let temporary = path.with_extension("txt.tmp");
    if let Err(error) = fs::write(&temporary, table) {
        fail(format_args!(
            "the temporary record {} is not writable: {error}",
            temporary.display()
        ));
    }
    if let Err(error) = fs::rename(&temporary, &path) {
        fail(format_args!(
            "the record could not be renamed to {}: {error}",
            path.display()
        ));
    }
    println!("wrote {}", path.display());
}

/// The fixture the record is written to and the check reads.
fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/split_regexp.txt")
}

/// Runs one probe and prints its answer without writing the record.
///
/// This is the way to see a probe the table marks as one that never answers:
/// the caller bounds it with `timeout`.
fn run_one(engine: &Tjs2Engine, id: &str) {
    if id == HANGING_PROBE {
        let expression = format!(
            "{}(new RegExp(\"\"), \"abc\", void, void)",
            Form::List.helper()
        );
        println!("{id}: running {expression}");
        let answer = answer(engine, &expression, id);
        println!("{id}: {answer:?}");
        return;
    }
    match PROBES.iter().find(|probe| probe.id == id) {
        Some(probe) => {
            println!("{}", record(engine, probe).trim_end());
        }
        None => fail(format_args!(
            "no probe is named {id}; the table holds {} entries",
            PROBES.len()
        )),
    }
}

/// The record line of one probe.
fn record(engine: &Tjs2Engine, probe: &Probe) -> String {
    let pattern = match (probe.pattern, probe.source, probe.flags) {
        (Pattern::Text, text, _) => format!("\"{}\"", script_text(text)),
        (Pattern::RegExp, source, "") => format!("new RegExp(\"{}\")", script_text(source)),
        (Pattern::RegExp, source, flags) => format!(
            "new RegExp(\"{}\", \"{}\")",
            script_text(source),
            script_text(flags)
        ),
        (Pattern::Null, _, _) => String::from("null"),
    };
    let expression = match probe.form {
        Form::Text => format!("{}({pattern})", probe.form.helper()),
        _ => format!(
            "{}({pattern}, \"{}\", {})",
            probe.form.helper(),
            script_text(probe.text),
            probe.purge
        ),
    };
    let answer = answer(engine, &expression, probe.id);
    let (kind, text) = match answer {
        Answer::Answered(kind, text) => (kind, escaped(&text)),
        Answer::Raised => (String::from(RAISED), String::new()),
    };
    format!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
        probe.id,
        probe.form.name(),
        probe.pattern.name(),
        escaped(probe.source),
        escaped(probe.flags),
        escaped(probe.text),
        probe.purge,
        kind,
        text,
    )
}

/// What one probe answered.
#[derive(Debug)]
enum Answer {
    /// The kind the answer's `typeof` reports, and its text.
    Answered(String, String),
    /// The probe raised.
    Raised,
}

/// Evaluates one probe, which must compile.
///
/// The call is compiled first, so a probe the front end refuses is told apart
/// from a raise: it never reaches a rule, and the recorder stops rather than
/// record it as the rule's answer.
fn answer(engine: &Tjs2Engine, call: &str, probe: &str) -> Answer {
    if let Err(message) = compiles(call) {
        fail(format_args!(
            "probe {probe}: the expression does not compile (!compile): {message}"
        ));
    }
    match engine.eval(call, "split_regexp_probe") {
        Ok(TjsValue::String(text)) => match text.split_once(':') {
            Some((kind, value)) => Answer::Answered(kind.to_owned(), value.to_owned()),
            None => fail(format_args!(
                "probe {probe}: the answer has no kind and text: {text:?}"
            )),
        },
        Ok(other) => fail(format_args!(
            "probe {probe}: the answer is not a text: {other:?}"
        )),
        Err(_raised) => Answer::Raised,
    }
}

/// Whether the front end compiles the call, and why it does not.
fn compiles(expression: &str) -> Result<(), String> {
    let units: Vec<u16> = expression.encode_utf16().collect();
    let length = u32::try_from(units.len()).expect("a probe expression fits a 32-bit length");
    // SAFETY: the units are readable for `length` code units, the null values
    // pointer means "no conditional-compilation values", and the handle is
    // freed before this returns.
    unsafe {
        let script = tjs2_script_compile(units.as_ptr(), length, 1, 1, ptr::null());
        if script.is_null() {
            return Err(String::from("the front end answered no handle"));
        }
        let status = tjs2_script_status(script);
        if status == TJS2_SCRIPT_OK {
            tjs2_script_free(script);
            return Ok(());
        }
        let message = tjs2_script_error_message(script);
        let message = if message.is_null() {
            String::from("the front end gave no message")
        } else {
            // SAFETY: the handle owns a NUL-terminated message, live until the
            // handle is freed below.
            CStr::from_ptr(message).to_string_lossy().into_owned()
        };
        tjs2_script_free(script);
        Err(message)
    }
}

/// The text as the inside of a script string literal.
fn script_text(text: &str) -> String {
    let mut literal = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\\' => literal.push_str("\\\\"),
            '"' => literal.push_str("\\\""),
            character => literal.push(character),
        }
    }
    literal
}

/// The text escaped so that one probe stays on one line.
///
/// A tab, a newline and a backslash are written as their two-character
/// escapes, and a code unit below `0x20` is written as `\xNN`.
fn escaped(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\t' => escaped.push_str("\\t"),
            '\n' => escaped.push_str("\\n"),
            '\\' => escaped.push_str("\\\\"),
            character if character < ' ' => {
                escaped.push_str(&format!("\\x{:02x}", u32::from(character)));
            }
            character => escaped.push(character),
        }
    }
    escaped
}

/// Reports the failure and exits without writing a record.
fn fail(message: std::fmt::Arguments<'_>) -> ! {
    eprintln!("split_regexp_oracle: {message}");
    std::process::exit(1)
}
