//! The C5 member-behaviour survey: one comparison per member and argument shape.
//!
//! The surface survey answers which names exist. This instrument answers what
//! those names *do*. Every case is a small script that calls one member on one
//! surface with one argument shape and leaves its answer in `out`. The case is
//! written into a temporary corpus and `script_matrix` runs the same text on
//! the Rust executor and on the compiled engine, so an answer here means
//! exactly what the matrix means by one: `ok|<kind>|<text>` or
//! `raise|<class>|<message kind>|<message>`. The two answers are compared
//! verbatim, after the same address normalisation the matrix applies, because
//! the wording of a raise is where a member can differ while its value looks
//! the same.
//!
//! The argument shapes follow a member's arity: a one-parameter member gets
//! every kind a script can pass, a two-parameter member gets the useful pairs,
//! a property is read and called and written on a fresh throwaway instance,
//! and `sort` gets comparators. A member that changes state is always called
//! on a fresh receiver, with the state read back after the call, so no shape
//! can see another shape's mutation.
//!
//! Two sources of noise are excluded. A date is always built from an explicit
//! epoch, never from the clock. `Math.random` is compared by kind and range
//! only: the two executors draw independently.
//!
//! ```sh
//! cargo build -p tjs --examples
//! ./target/debug/examples/member_behaviour
//! ```
//!
//! A recording keeps the compiled side's answer for every case. Writing one
//! is an explicit command that needs the compiled engine; a normal run never
//! writes it. Checking against a recording does not invoke the compiled side,
//! and reports `recorded-differs` where a live run would report a difference
//! between the two executors.
//!
//! ```sh
//! cargo run -p tjs --example member_behaviour -- \
//!     --record crates/tjs/tests/fixtures/member_behaviour_recorded.txt
//! cargo run -p tjs --example member_behaviour -- \
//!     --recorded crates/tjs/tests/fixtures/member_behaviour_recorded.txt
//! ```
//!
//! `--no-engine` selects the same recorded mode with the committed fixture
//! path. A missing record is a harness fault, not a pass, and a digest
//! mismatch stops the survey before any case is compared. `--resign` re-digests
//! a deliberately edited fixture for a negative control; it rewrites no answer.
//!
//! The report is `/tmp/c5-member-behaviour.md`. Every raw record is also
//! printed on standard output, so two runs can be diffed without the tables.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

/// The matrix this survey drives, beside this binary.
const MATRIX: &str = "script_matrix";

/// The report this survey writes.
const REPORT: &str = "/tmp/c5-member-behaviour.md";

/// The fixture written by `--no-engine`.
const DEFAULT_RECORDED_FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/member_behaviour_recorded.txt"
);

/// The declarations every case uses. `w` keeps a literal out of the constant
/// folder, so the instruction under test actually runs.
const PRELUDE: &str = "function w(x) { return x; }\nfunction cb7() { return 7; }\n";

/// The isolation declaration for the one class-static read whose answer
/// depends on whether an earlier case matched.
const ISOLATED_READ: &str = "// isolated: process-global state\n\
// The static is process-global, so this read must not inherit another case's match.\n";

/// How many parameters a member takes, for the purpose of choosing shapes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Arity {
    /// A value member, read rather than called.
    Property,
    /// A call that takes no parameter.
    Zero,
    /// A call with one required parameter.
    One,
    /// A call with two required parameters.
    Two,
    /// A call that takes any number of parameters.
    Variadic,
    /// A call whose parameter can be a comparator.
    Sort,
    /// The generator-backed random call: kind and range only.
    Random,
}

/// One script-visible member.
struct Member {
    /// The name a script writes.
    name: &'static str,
    /// How many parameters the call takes.
    arity: Arity,
}

/// Builds a member table entry.
const fn m(name: &'static str, arity: Arity) -> Member {
    Member { name, arity }
}

/// One argument shape.
struct Shape {
    /// The label in the report.
    name: &'static str,
    /// The comma-separated argument expressions; empty means no arguments.
    args: &'static str,
}

/// Builds a shape table entry.
const fn s(name: &'static str, args: &'static str) -> Shape {
    Shape { name, args }
}

const ARRAY_MEMBERS: &[Member] = &[
    m("add", Arity::One),
    m("assign", Arity::Two),
    m("assignStruct", Arity::Two),
    m("clear", Arity::Zero),
    m("count", Arity::Property),
    m("erase", Arity::One),
    m("find", Arity::One),
    m("insert", Arity::Two),
    m("join", Arity::One),
    m("length", Arity::Property),
    m("load", Arity::Two),
    m("loadStruct", Arity::Two),
    m("pack", Arity::Zero),
    m("pop", Arity::Zero),
    m("push", Arity::Variadic),
    m("remove", Arity::One),
    m("reverse", Arity::Zero),
    m("save", Arity::Two),
    m("saveStruct", Arity::Two),
    m("shift", Arity::Zero),
    m("sort", Arity::Sort),
    m("split", Arity::One),
    m("unshift", Arity::Variadic),
    m("constructor", Arity::One),
    m("toString", Arity::Zero),
];

const DICTIONARY_MEMBERS: &[Member] = &[
    m("assign", Arity::Two),
    m("assignStruct", Arity::Two),
    m("clear", Arity::Zero),
    m("load", Arity::Two),
    m("loadStruct", Arity::Two),
    m("save", Arity::Two),
    m("saveStruct", Arity::Two),
    m("count", Arity::Property),
    m("exists", Arity::One),
    m("finalize", Arity::Zero),
    m("getList", Arity::Zero),
    m("member", Arity::One),
    m("constructor", Arity::One),
    m("toString", Arity::Zero),
];

const MATH_MEMBERS: &[Member] = &[
    m("abs", Arity::One),
    m("acos", Arity::One),
    m("asin", Arity::One),
    m("atan", Arity::One),
    m("atan2", Arity::Two),
    m("ceil", Arity::One),
    m("cos", Arity::One),
    m("E", Arity::Property),
    m("exp", Arity::One),
    m("floor", Arity::One),
    m("LN10", Arity::Property),
    m("LN2", Arity::Property),
    m("log", Arity::One),
    m("LOG10E", Arity::Property),
    m("LOG2E", Arity::Property),
    m("max", Arity::Variadic),
    m("min", Arity::Variadic),
    m("PI", Arity::Property),
    m("pow", Arity::Two),
    m("random", Arity::Random),
    m("round", Arity::One),
    m("sin", Arity::One),
    m("sqrt", Arity::One),
    m("SQRT1_2", Arity::Property),
    m("SQRT2", Arity::Property),
    m("tan", Arity::One),
];

const DATE_MEMBERS: &[Member] = &[
    m("finalize", Arity::Zero),
    m("setYear", Arity::One),
    m("setMonth", Arity::One),
    m("setDate", Arity::One),
    m("setHours", Arity::One),
    m("setMinutes", Arity::One),
    m("setSeconds", Arity::One),
    m("setTime", Arity::One),
    m("getDate", Arity::Zero),
    m("getDay", Arity::Zero),
    m("getHours", Arity::Zero),
    m("getMinutes", Arity::Zero),
    m("getMonth", Arity::Zero),
    m("getSeconds", Arity::Zero),
    m("getTime", Arity::Zero),
    m("getTimezoneOffset", Arity::Zero),
    m("getYear", Arity::Zero),
    m("parse", Arity::One),
    m("constructor", Arity::One),
    m("toString", Arity::Zero),
];

const REGEXP_MEMBERS: &[Member] = &[
    m("finalize", Arity::Zero),
    m("compile", Arity::One),
    m("_compile", Arity::One),
    m("test", Arity::One),
    m("match", Arity::One),
    m("exec", Arity::One),
    m("replace", Arity::Two),
    m("split", Arity::One),
    m("matches", Arity::Property),
    m("start", Arity::Property),
    m("index", Arity::Property),
    m("lastIndex", Arity::Property),
    m("input", Arity::Property),
    m("lastMatch", Arity::Property),
    m("lastParen", Arity::Property),
    m("leftContext", Arity::Property),
    m("rightContext", Arity::Property),
    m("last", Arity::Property),
    m("constructor", Arity::One),
    m("toString", Arity::Zero),
];

const EXCEPTION_MEMBERS: &[Member] = &[
    m("finalize", Arity::Zero),
    m("message", Arity::Property),
    m("trace", Arity::Property),
    m("name", Arity::Property),
    m("toString", Arity::Zero),
    m("constructor", Arity::One),
];

const STRING_MEMBERS: &[Member] = &[
    m("charAt", Arity::One),
    m("indexOf", Arity::One),
    m("toUpperCase", Arity::Zero),
    m("toLowerCase", Arity::Zero),
    m("substring", Arity::Two),
    m("substr", Arity::Two),
    m("sprintf", Arity::Variadic),
    m("replace", Arity::Two),
    m("escape", Arity::Zero),
    m("split", Arity::One),
    m("trim", Arity::Zero),
    m("reverse", Arity::Zero),
    m("repeat", Arity::One),
    m("length", Arity::Property),
    m("concat", Arity::Variadic),
    m("slice", Arity::Two),
    m("match", Arity::One),
    m("search", Arity::One),
    m("toString", Arity::Zero),
];

const OCTET_MEMBERS: &[Member] = &[
    m("unpack", Arity::One),
    m("length", Arity::Property),
    m("count", Arity::Property),
    m("slice", Arity::Two),
    m("toString", Arity::Zero),
];

const SCALAR_MEMBERS: &[Member] = &[
    m("length", Arity::Property),
    m("count", Arity::Property),
    m("toString", Arity::Zero),
    m("valueOf", Arity::Zero),
    m("unpack", Arity::One),
    m("charAt", Arity::One),
    m("sprintf", Arity::Variadic),
];

/// One surface the survey asks about.
struct Surface {
    /// The label in the report and in a case's area.
    name: &'static str,
    /// The expression used for every read-only shape.
    expr: &'static str,
    /// A fresh instance for a shape that changes state; `None` for a value.
    instance: Option<&'static str>,
    /// An expression that reads the receiver's state after a mutation.
    state: Option<&'static str>,
    /// Statements that put a fresh instance into a known state.
    seed: &'static str,
    /// Its members.
    members: &'static [Member],
}

const SURFACES: &[Surface] = &[
    Surface {
        name: "Array_class",
        expr: "Array",
        instance: Some("new Array()"),
        state: Some("(\"\" + target.count) + \":\" + target.join(\",\")"),
        seed: "target[0] = 3; target[1] = 1; target[2] = 2;\n",
        members: ARRAY_MEMBERS,
    },
    Surface {
        name: "Array_instance",
        expr: "new Array()",
        instance: Some("new Array()"),
        state: Some("(\"\" + target.count) + \":\" + target.join(\",\")"),
        seed: "target[0] = 3; target[1] = 1; target[2] = 2;\n",
        members: ARRAY_MEMBERS,
    },
    Surface {
        name: "Dictionary_class",
        expr: "Dictionary",
        instance: Some("new Dictionary()"),
        state: Some("(\"\" + target.count) + \":\" + target.getList().join(\",\")"),
        seed: "target[\"a\"] = 3; target[\"b\"] = 1;\n",
        members: DICTIONARY_MEMBERS,
    },
    Surface {
        name: "Dictionary_instance",
        expr: "new Dictionary()",
        instance: Some("new Dictionary()"),
        state: Some("(\"\" + target.count) + \":\" + target.getList().join(\",\")"),
        seed: "target[\"a\"] = 3; target[\"b\"] = 1;\n",
        members: DICTIONARY_MEMBERS,
    },
    Surface {
        name: "Math_class",
        expr: "Math",
        instance: None,
        state: None,
        seed: "",
        members: MATH_MEMBERS,
    },
    Surface {
        name: "Date_class",
        expr: "Date",
        instance: Some("new Date(0)"),
        state: Some("\"\" + target.getTime()"),
        seed: "",
        members: DATE_MEMBERS,
    },
    Surface {
        name: "Date_instance",
        expr: "new Date(0)",
        instance: Some("new Date(0)"),
        state: Some("\"\" + target.getTime()"),
        seed: "",
        members: DATE_MEMBERS,
    },
    Surface {
        name: "RegExp_class",
        expr: "RegExp",
        instance: Some("new RegExp(\"a\")"),
        state: Some("\"\" + target.test(\"a\")"),
        seed: "",
        members: REGEXP_MEMBERS,
    },
    Surface {
        name: "RegExp_instance",
        expr: "new RegExp(\"a\")",
        instance: Some("new RegExp(\"a\")"),
        state: Some("\"\" + target.test(\"a\")"),
        seed: "",
        members: REGEXP_MEMBERS,
    },
    Surface {
        name: "Exception_class",
        expr: "Exception",
        instance: Some("new Exception(\"x\")"),
        state: Some("\"\" + target.message"),
        seed: "",
        members: EXCEPTION_MEMBERS,
    },
    Surface {
        name: "Exception_instance",
        expr: "new Exception(\"x\")",
        instance: Some("new Exception(\"x\")"),
        state: Some("\"\" + target.message"),
        seed: "",
        members: EXCEPTION_MEMBERS,
    },
    Surface {
        name: "String_value",
        expr: "w(\"abc\")",
        instance: None,
        state: None,
        seed: "",
        members: STRING_MEMBERS,
    },
    Surface {
        name: "Octet_value",
        expr: "w(<% 41 42 43 %>)",
        instance: None,
        state: None,
        seed: "",
        members: OCTET_MEMBERS,
    },
    Surface {
        name: "Integer_value",
        expr: "w(7)",
        instance: None,
        state: None,
        seed: "",
        members: SCALAR_MEMBERS,
    },
    Surface {
        name: "Real_value",
        expr: "w(1.5)",
        instance: None,
        state: None,
        seed: "",
        members: SCALAR_MEMBERS,
    },
    Surface {
        name: "Void_value",
        expr: "w(void)",
        instance: None,
        state: None,
        seed: "",
        members: SCALAR_MEMBERS,
    },
    Surface {
        name: "Null_value",
        expr: "w(null)",
        instance: None,
        state: None,
        seed: "",
        members: SCALAR_MEMBERS,
    },
    Surface {
        name: "Boolean_value",
        expr: "w(true)",
        instance: None,
        state: None,
        seed: "",
        members: SCALAR_MEMBERS,
    },
];

const ZERO_SHAPES: &[Shape] = &[s("none", ""), s("arity3", "w(1), w(2), w(3)")];

const ONE_SHAPES: &[Shape] = &[
    s("none", ""),
    s("integer", "w(1)"),
    s("real_zero", "w(0.0)"),
    s("real_negzero", "w(-0.0)"),
    s("real_nan", "w(0.0) / w(0.0)"),
    s("real_huge", "w(1e300)"),
    s("text_empty", "w(\"\")"),
    s("text_number", "w(\"42\")"),
    s("text_surrogate", "w(\"😀\".charAt(1))"),
    s("octet", "w(<% 41 42 %>)"),
    s("void", "w(void)"),
    s("null", "w(null)"),
    s("dictionary", "w(new Dictionary())"),
    s("array", "w([1, 2, 3])"),
    s("callable", "w(cb7)"),
    s("arity3", "w(1), w(2), w(3)"),
];

const TWO_SHAPES: &[Shape] = &[
    s("none", ""),
    s("one_integer", "w(1)"),
    s("two_integers", "w(1), w(2)"),
    s("two_reals", "w(0.0), w(-0.0)"),
    s("two_texts", "w(\"\"), w(\"42\")"),
    s("arity3", "w(1), w(2), w(3)"),
];

const VARIADIC_SHAPES: &[Shape] = &[
    s("none", ""),
    s("one_integer", "w(1)"),
    s("three_integers", "w(1), w(2), w(3)"),
    s("mixed", "w(1), w(\"2\"), w(<% 41 %>)"),
];

const PROPERTY_SHAPES: &[Shape] = &[s("read", ""), s("call0", ""), s("arity1", "w(1)")];

const SORT_SHAPES: &[Shape] = &[
    s("none", ""),
    s("comparator", "function(x, y) { return x > y; }"),
    s("comparator_string", "\"-\""),
    s("comparator_bad", "w(1)"),
];

const RANDOM_SHAPES: &[Shape] = &[s("kind_and_range", "")];

/// The shapes of one arity, plus the destructive shape where a fresh instance
/// exists.
fn shapes(arity: Arity, surface: &Surface) -> Vec<&'static Shape> {
    let base: &[Shape] = match arity {
        Arity::Property => PROPERTY_SHAPES,
        Arity::Zero => ZERO_SHAPES,
        Arity::One => ONE_SHAPES,
        Arity::Two => TWO_SHAPES,
        Arity::Variadic => VARIADIC_SHAPES,
        Arity::Sort => SORT_SHAPES,
        Arity::Random => RANDOM_SHAPES,
    };
    let mut list: Vec<&'static Shape> = base.iter().collect();
    if surface.instance.is_some() && surface.state.is_some() {
        list.push(&DESTRUCTIVE);
    }
    list
}

/// The one shape that changes state, always on a fresh throwaway instance.
static DESTRUCTIVE: Shape = Shape {
    name: "destructive",
    args: "",
};

/// One generated case.
struct Case {
    /// The matrix's case name: `<surface>/<file>`.
    name: String,
    /// The file this case lives in, under the surface's area.
    file: String,
    /// The surface this case belongs to.
    surface: &'static str,
    /// The member this case calls.
    member: &'static str,
    /// The shape this case passes.
    shape: &'static str,
    /// The script text.
    source: String,
}

fn main() -> ExitCode {
    let options = match Options::parse() {
        Ok(options) => options,
        Err(message) => {
            println!("member_behaviour: {message}");
            return ExitCode::FAILURE;
        }
    };
    match run(&options) {
        Ok((summary, clean)) => {
            println!("{summary}");
            if clean {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(message) => {
            println!("member_behaviour: {message}");
            ExitCode::FAILURE
        }
    }
}

/// Which comparison this survey performs.
enum Mode {
    /// Both executors, which is the live survey.
    Live,
    /// Write the compiled answers to a fixture.
    Record(PathBuf),
    /// Compare the Rust side with a fixture; never start the compiled side.
    Recorded(PathBuf),
    /// Re-digest a deliberately edited fixture.
    Resign(PathBuf),
}

/// The command line.
struct Options {
    /// The comparison mode.
    mode: Mode,
    /// The generator name written to, and required of, a recording.
    generator: String,
}

impl Options {
    /// Reads the arguments, refusing an unknown one rather than guessing.
    fn parse() -> Result<Self, String> {
        let mut arguments = std::env::args().skip(1);
        let mut options = Self {
            mode: Mode::Live,
            generator: String::from("member_behaviour"),
        };
        while let Some(argument) = arguments.next() {
            match argument.as_str() {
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
                    Mode::Record(_) | Mode::Resign(_) => {
                        return Err(String::from(
                            "--no-engine cannot be combined with another recording mode",
                        ));
                    }
                },
                "--generator" => match arguments.next() {
                    Some(value) => {
                        if value.is_empty() || value.chars().any(char::is_control) {
                            return Err(String::from("--generator needs a plain name"));
                        }
                        options.generator = value.to_owned();
                    }
                    None => return Err(String::from("--generator needs a name")),
                },
                "--help" | "-h" => {
                    println!(
                        "member_behaviour [--record <path> | --recorded <path> | --no-engine | \
                         --resign <path>] [--generator <name>]"
                    );
                    std::process::exit(0);
                }
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        Ok(options)
    }
}

fn run(options: &Options) -> Result<(String, bool), String> {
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
    if let Mode::Resign(path) = &options.mode {
        return resign(&matrix, path, &options.generator);
    }
    let corpus = PathBuf::from(format!("/tmp/member_behaviour-{}", std::process::id()));
    clear(&corpus)?;
    fs::create_dir_all(&corpus)
        .map_err(|error| format!("{} is not created: {error}", corpus.display()))?;
    let result = sweep(&matrix, &corpus, options);
    let cleared = clear(&corpus);
    let records = result?;
    cleared?;
    let report = report(&records);
    fs::write(REPORT, &report).map_err(|error| format!("{REPORT} is not writable: {error}"))?;
    println!("wrote {REPORT} ({} case(s))", records.len());
    for record in &records {
        println!("{}", raw(record));
    }
    let clean = match &options.mode {
        Mode::Recorded(_) => records.iter().all(|record| !record.verdict.differs()),
        Mode::Live | Mode::Record(_) | Mode::Resign(_) => true,
    };
    Ok((summary(&records), clean))
}

/// Re-digests a deliberately edited fixture through the shared matrix.
fn resign(matrix: &Path, path: &Path, generator: &str) -> Result<(String, bool), String> {
    let status = Command::new(matrix)
        .arg("--resign")
        .arg(path)
        .arg("--generator")
        .arg(generator)
        .stdin(Stdio::null())
        .status()
        .map_err(|error| format!("{} does not start: {error}", matrix.display()))?;
    if status.success() {
        Ok((format!("re-digested {}", path.display()), true))
    } else {
        Err(format!("the matrix could not re-digest {}", path.display()))
    }
}

/// Removes a corpus this process owns.
fn clear(corpus: &Path) -> Result<(), String> {
    match fs::remove_dir_all(corpus) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("{} is not removable: {error}", corpus.display())),
    }
}

/// Writes one case into its surface's area.
fn put(corpus: &Path, case: &Case) -> Result<(), String> {
    let directory = corpus.join(case.surface);
    fs::create_dir_all(&directory)
        .map_err(|error| format!("{} is not created: {error}", directory.display()))?;
    let path = directory.join(format!("{}.tjs", case.file));
    fs::write(&path, &case.source)
        .map_err(|error| format!("{} is not writable: {error}", path.display()))
}

/// Generates all cases, runs one matrix over them and reads every answer.
fn sweep(matrix: &Path, corpus: &Path, options: &Options) -> Result<Vec<Record>, String> {
    let mut cases: Vec<Case> = Vec::new();
    for surface in SURFACES {
        for member in surface.members {
            for shape in shapes(member.arity, surface) {
                let index = cases.len();
                let file = format!("{}_{:05}", member.name, index);
                let mut source = script(surface, member, shape);
                if surface.name == "RegExp_class" && member.name == "last" && shape.name == "read" {
                    let mut marked = String::from(ISOLATED_READ);
                    marked.push_str(&source);
                    source = marked;
                }
                let case = Case {
                    name: format!("{}/{}", surface.name, file),
                    file,
                    surface: surface.name,
                    member: member.name,
                    shape: shape.name,
                    source,
                };
                put(corpus, &case)?;
                cases.push(case);
            }
        }
    }
    let answers = drive(matrix, corpus, options)?;
    let mut records = Vec::with_capacity(cases.len());
    for case in &cases {
        let pair = answers
            .get(&case.name)
            .ok_or_else(|| format!("the matrix report has no answer for {}", case.name))?;
        let verdict = pair.verdict();
        records.push(Record {
            surface: case.surface,
            member: case.member,
            shape: case.shape,
            rust: pair.rust.clone(),
            engine: pair.engine.clone(),
            verdict,
        });
    }
    Ok(records)
}

/// Builds one case's script.
fn script(surface: &Surface, member: &Member, shape: &Shape) -> String {
    if shape.name == "destructive" {
        return destructive(surface, member);
    }
    if member.arity == Arity::Random {
        let mut text = String::from(PRELUDE);
        text.push_str(
            "var a = Math.random(); var b = Math.random(); var c = Math.random();\n\
             var kinds = typeof a + \",\" + typeof b + \",\" + typeof c;\n\
             var inRange = a >= 0 && a < 1 && b >= 0 && b < 1 && c >= 0 && c < 1;\n",
        );
        text.push_str("out = kinds + \"|\" + (inRange ? \"in-range\" : \"out-of-range\");\n");
        return text;
    }
    let mut text = String::from(PRELUDE);
    let _ = writeln!(text, "var target = {};", surface.expr);
    if shape.name == "read" {
        let _ = writeln!(text, "out = target.{};", member.name);
    } else {
        let _ = writeln!(text, "out = target.{}({});", member.name, shape.args);
    }
    text
}

/// Builds the destructive case: a fresh receiver, a known seed, one call,
/// then a state read. A write to a value member is followed by the same read.
fn destructive(surface: &Surface, member: &Member) -> String {
    let instance = match surface.instance {
        Some(instance) => instance,
        None => {
            return script(
                surface,
                member,
                &Shape {
                    name: "none",
                    args: "",
                },
            );
        }
    };
    let state = match surface.state {
        Some(state) => state,
        None => {
            return script(
                surface,
                member,
                &Shape {
                    name: "none",
                    args: "",
                },
            );
        }
    };
    let mut text = String::from(PRELUDE);
    let _ = writeln!(text, "var target = {instance};");
    text.push_str(surface.seed);
    if member.arity == Arity::Property {
        let _ = writeln!(text, "target.{} = 12345;", member.name);
        let _ = writeln!(
            text,
            "out = typeof target.{} + \"|\" + ({state});",
            member.name
        );
    } else {
        let args = match member.arity {
            Arity::Zero => "",
            Arity::One | Arity::Random => "w(0)",
            Arity::Two => "w(0), w(9)",
            Arity::Variadic => "w(9)",
            Arity::Sort => "function(x, y) { return x > y; }",
            Arity::Property => "",
        };
        let _ = writeln!(
            text,
            "var result = target.{}({args});\nout = typeof result + \"|\" + ({state});",
            member.name
        );
    }
    text
}

/// One matrix run over the whole corpus.
///
/// Live and recording runs ask both sides for every case. A recorded check
/// passes the fixture to the matrix, which runs only the Rust side and puts
/// the recorded answer in the report's engine field.
fn drive(
    matrix: &Path,
    corpus: &Path,
    options: &Options,
) -> Result<BTreeMap<String, Pair>, String> {
    let mut command = Command::new(matrix);
    command.arg("--corpus").arg(corpus).arg("--json");
    match &options.mode {
        Mode::Live => {}
        Mode::Record(path) => {
            command
                .arg("--record")
                .arg(path)
                .arg("--generator")
                .arg(&options.generator);
        }
        Mode::Recorded(path) => {
            command
                .arg("--recorded")
                .arg(path)
                .arg("--generator")
                .arg(&options.generator);
        }
        Mode::Resign(path) => {
            command
                .arg("--resign")
                .arg(path)
                .arg("--generator")
                .arg(&options.generator);
        }
    }
    let output = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("{} does not start: {error}", matrix.display()))?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    match parse_answers(&stdout) {
        Ok(answers) => Ok(answers),
        Err(error) => {
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            let first = stderr.lines().map(str::trim).find(|line| !line.is_empty());
            let detail = match first {
                Some(line) => format!("diagnostics: {line}"),
                None => String::from("no diagnostics line"),
            };
            Err(format!(
                "the matrix report is unreadable: {error}; {detail}"
            ))
        }
    }
}

/// Both sides' answers to one case.
#[derive(Clone)]
struct Pair {
    /// The Rust executor's answer.
    rust: Outcome,
    /// The compiled engine's answer, or the recorded one.
    engine: Outcome,
    /// The matrix's verdict word for the pair.
    status: String,
}

impl Pair {
    /// The survey's verdict, taking a recorded verdict over a plain comparison.
    fn verdict(&self) -> Verdict {
        match self.status.as_str() {
            "recorded-differs" => Verdict::RecordedDiffers,
            "recorded-engine-only" => Verdict::RecordedEngineOnly,
            "harness-fault" => Verdict::HarnessFault,
            _ => compare(&self.rust, &self.engine),
        }
    }
}

/// One answer, as the matrix words it.
#[derive(Clone)]
enum Outcome {
    /// A value: its kind and its text.
    Ok { kind: String, text: String },
    /// A raise: its class, its message's kind and its message.
    Raise {
        class: String,
        message_kind: String,
        message: String,
    },
    /// No answer, with the reason the matrix gave.
    NoAnswer { reason: String },
}

impl Outcome {
    /// The one-line form, the same form `diff_fuzz` reports.
    fn line(&self) -> String {
        match self {
            Self::Ok { kind, text } => format!("ok|{kind}|{text}"),
            Self::Raise {
                class,
                message_kind,
                message,
            } => format!("raise|{class}|{message_kind}|{message}"),
            Self::NoAnswer { reason } => format!("noanswer|{reason}"),
        }
    }
}

/// How one pair compared.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// The two answers are identical.
    Same,
    /// Both answered, with different text of the same kind.
    ValueDiffers,
    /// Both answered, with different kinds.
    KindDiffers,
    /// Both raised, with different raised classes.
    RaiseClassDiffers,
    /// Both raised with the same class, but a different message.
    RaiseMessageDiffers,
    /// One raised where the other answered.
    OneSidedRaise,
    /// At least one side gave no answer.
    NoAnswer,
    /// The Rust side disagrees with a recorded answer.
    RecordedDiffers,
    /// The recording says only the compiled side can produce the answer.
    RecordedEngineOnly,
    /// The fixture could not be used; the case was not compared.
    HarnessFault,
}

impl Verdict {
    /// The word in the report.
    fn word(self) -> &'static str {
        match self {
            Self::Same => "same",
            Self::ValueDiffers => "value-differs",
            Self::KindDiffers => "kind-differs",
            Self::RaiseClassDiffers => "raise-class-differs",
            Self::RaiseMessageDiffers => "raise-message-differs",
            Self::OneSidedRaise => "one-sided-raise",
            Self::NoAnswer => "no-answer",
            Self::RecordedDiffers => "recorded-differs",
            Self::RecordedEngineOnly => "recorded-engine-only",
            Self::HarnessFault => "harness-fault",
        }
    }

    /// Whether this is a finding.
    fn differs(self) -> bool {
        self != Self::Same
    }
}

/// Compares two answers without smoothing over any part of either one.
fn compare(rust: &Outcome, engine: &Outcome) -> Verdict {
    match (rust, engine) {
        (Outcome::NoAnswer { .. }, _) | (_, Outcome::NoAnswer { .. }) => Verdict::NoAnswer,
        (
            Outcome::Ok {
                kind: a_kind,
                text: a_text,
            },
            Outcome::Ok {
                kind: b_kind,
                text: b_text,
            },
        ) => {
            if a_kind != b_kind {
                Verdict::KindDiffers
            } else if a_text != b_text {
                Verdict::ValueDiffers
            } else {
                Verdict::Same
            }
        }
        (Outcome::Raise { .. }, Outcome::Ok { .. })
        | (Outcome::Ok { .. }, Outcome::Raise { .. }) => Verdict::OneSidedRaise,
        (
            Outcome::Raise {
                class: a_class,
                message_kind: a_kind,
                message: a_message,
            },
            Outcome::Raise {
                class: b_class,
                message_kind: b_kind,
                message: b_message,
            },
        ) => {
            if a_class != b_class {
                Verdict::RaiseClassDiffers
            } else if a_kind != b_kind || a_message != b_message {
                Verdict::RaiseMessageDiffers
            } else {
                Verdict::Same
            }
        }
    }
}

/// One comparison.
struct Record {
    /// The surface.
    surface: &'static str,
    /// The member.
    member: &'static str,
    /// The argument shape.
    shape: &'static str,
    /// The Rust side's answer.
    rust: Outcome,
    /// The engine's answer.
    engine: Outcome,
    /// How they compared.
    verdict: Verdict,
}

/// Reads every case name and both outcomes from the matrix's JSON report.
///
/// A report that cannot be parsed is a harness fault. It is never turned into
/// an empty set of answers, and a missing case is not an empty answer.
fn parse_answers(stdout: &str) -> Result<BTreeMap<String, Pair>, String> {
    let report = match JsonParser::new(stdout).parse() {
        Ok(report) => report,
        Err(error) => return Err(format!("the matrix's report does not parse: {error}")),
    };
    let cases = match field(&report, "cases") {
        Some(Json::Array(cases)) => cases,
        Some(_) => return Err("the matrix's cases are not a list".into()),
        None => return Err("the matrix's report has no cases".into()),
    };
    let mut answers = BTreeMap::new();
    for case in cases {
        let name = field(case, "name")
            .and_then(as_text)
            .ok_or("a case has no name")?;
        let rust = read_outcome(case, "rust")?;
        let engine = read_outcome(case, "engine")?;
        let status = field(case, "status")
            .and_then(as_text)
            .ok_or("a case has no status")?
            .to_owned();
        answers.insert(
            name.to_owned(),
            Pair {
                rust,
                engine,
                status,
            },
        );
    }
    if answers.is_empty() {
        return Err("the matrix's report holds no case".into());
    }
    Ok(answers)
}

/// Reads one side out of one case.
fn read_outcome(case: &Json, side: &str) -> Result<Outcome, String> {
    let object = match field(case, side) {
        Some(object) => object,
        None => return Err(format!("a case has no {side} answer")),
    };
    let outcome = match field(object, "outcome").and_then(as_text) {
        Some(outcome) => outcome,
        None => return Err(format!("a case's {side} answer has no outcome")),
    };
    match outcome {
        "ok" => Ok(Outcome::Ok {
            kind: required_text(object, "kind")?,
            text: without_addresses(&required_text(object, "text")?),
        }),
        "raise" => Ok(Outcome::Raise {
            class: without_addresses(&required_text(object, "class")?),
            message_kind: required_text(object, "message_kind")?,
            message: without_addresses(&required_text(object, "message")?),
        }),
        "noanswer" => Ok(Outcome::NoAnswer {
            reason: without_addresses(&required_text(object, "reason")?),
        }),
        other => Err(format!("unknown {side} outcome {other:?}")),
    }
}

/// A required string field of one answer.
fn required_text(object: &Json, key: &str) -> Result<String, String> {
    match field(object, key).and_then(as_text) {
        Some(text) => Ok(text.to_owned()),
        None => Err(format!("an answer has no {key} text")),
    }
}

/// An address has at least ten hexadecimal digits, so a short number written
/// in hexadecimal survives. The matrix normalises its answers already; doing
/// it here too keeps a raw record safe if a case reports an address itself.
fn without_addresses(text: &str) -> String {
    const MARKER: &str = "0x";
    const SHORTEST_ADDRESS: usize = 10;
    if !text.contains(MARKER) {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < bytes.len() {
        if text[at..].starts_with(MARKER) {
            let digits = bytes[at + MARKER.len()..]
                .iter()
                .take_while(|byte| byte.is_ascii_hexdigit())
                .count();
            if digits >= SHORTEST_ADDRESS {
                out.push_str("0x<address>");
                at += MARKER.len() + digits;
                continue;
            }
        }
        match text[at..].chars().next() {
            Some(character) => {
                out.push(character);
                at += character.len_utf8();
            }
            None => break,
        }
    }
    out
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

/// A JSON string, when this is one.
fn as_text(json: &Json) -> Option<&str> {
    match json {
        Json::Text(text) => Some(text),
        _ => None,
    }
}

/// The part of JSON the matrix report uses.
enum Json {
    /// A string.
    Text(String),
    /// An array.
    Array(Vec<Json>),
    /// An object's fields, in report order.
    Object(Vec<(String, Json)>),
    /// A value this survey never reads.
    Other,
}

/// The smallest JSON reader for the matrix's report.
struct JsonParser<'a> {
    /// The report's bytes.
    bytes: &'a [u8],
    /// Where the next byte is.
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

    /// Reads one whole value, refusing trailing text.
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
        let byte = match self.bytes.get(self.at) {
            Some(byte) => *byte,
            None => return Err("the report ends early".into()),
        };
        match byte {
            b'"' => Ok(Json::Text(self.string()?)),
            b'[' => self.array(),
            b'{' => self.object(),
            b't' => self.literal("true"),
            b'f' => self.literal("false"),
            b'n' => self.literal("null"),
            b'-' | b'0'..=b'9' => self.number(),
            other => Err(format!(
                "unexpected JSON byte {:?} at {}",
                other as char, self.at
            )),
        }
    }

    /// Reads a fixed literal.
    fn literal(&mut self, word: &str) -> Result<Json, String> {
        if self.bytes[self.at..].starts_with(word.as_bytes()) {
            self.at += word.len();
            Ok(Json::Other)
        } else {
            Err(format!("a JSON literal is broken at {}", self.at))
        }
    }

    /// Reads a number this survey does not interpret.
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
        Ok(Json::Other)
    }

    /// Reads an array.
    fn array(&mut self) -> Result<Json, String> {
        self.at += 1;
        let mut items = Vec::new();
        loop {
            self.whitespace();
            let byte = match self.bytes.get(self.at) {
                Some(byte) => *byte,
                None => return Err("a JSON array ends early".into()),
            };
            if byte == b']' {
                self.at += 1;
                return Ok(Json::Array(items));
            }
            items.push(self.value()?);
            self.whitespace();
            let byte = match self.bytes.get(self.at) {
                Some(byte) => *byte,
                None => return Err("a JSON array has no closing bracket".into()),
            };
            match byte {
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
            let byte = match self.bytes.get(self.at) {
                Some(byte) => *byte,
                None => return Err("a JSON object ends early".into()),
            };
            if byte == b'}' {
                self.at += 1;
                return Ok(Json::Object(fields));
            }
            if byte != b'"' {
                return Err("a JSON object has a key that is not a string".into());
            }
            let key = self.string()?;
            self.whitespace();
            let byte = match self.bytes.get(self.at) {
                Some(byte) => *byte,
                None => return Err("a JSON object has no colon".into()),
            };
            if byte != b':' {
                return Err("a JSON object has no colon".into());
            }
            self.at += 1;
            let value = self.value()?;
            fields.push((key, value));
            self.whitespace();
            let byte = match self.bytes.get(self.at) {
                Some(byte) => *byte,
                None => return Err("a JSON object has no closing brace".into()),
            };
            match byte {
                b',' => self.at += 1,
                b'}' => {
                    self.at += 1;
                    return Ok(Json::Object(fields));
                }
                other => return Err(format!("a JSON object has byte {:?}", other as char)),
            }
        }
    }

    /// Reads a JSON string with the escapes the matrix writes.
    fn string(&mut self) -> Result<String, String> {
        let byte = match self.bytes.get(self.at) {
            Some(byte) => *byte,
            None => return Err("a JSON string ends early".into()),
        };
        if byte != b'"' {
            return Err("a JSON string has no opening quote".into());
        }
        self.at += 1;
        let mut text = String::new();
        loop {
            let byte = match self.bytes.get(self.at) {
                Some(byte) => *byte,
                None => return Err("a JSON string has no closing quote".into()),
            };
            self.at += 1;
            match byte {
                b'"' => return Ok(text),
                b'\\' => {
                    let escape = match self.bytes.get(self.at) {
                        Some(escape) => *escape,
                        None => return Err("a JSON string has no escape".into()),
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
                            let code = self.hex4()?;
                            match char::from_u32(code) {
                                Some(character) => text.push(character),
                                None => {
                                    return Err(format!("a JSON escape {code:#x} is not a unit"));
                                }
                            }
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
                    let character = match tail.chars().next() {
                        Some(character) => character,
                        None => return Err("a JSON string has no character".into()),
                    };
                    text.push(character);
                    self.at = start + character.len_utf8();
                }
            }
        }
    }

    /// Reads four hexadecimal digits of a Unicode escape.
    fn hex4(&mut self) -> Result<u32, String> {
        let mut value = 0u32;
        for _ in 0..4 {
            let byte = match self.bytes.get(self.at) {
                Some(byte) => *byte,
                None => return Err("a JSON Unicode escape ends early".into()),
            };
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

/// The Markdown report: a table per surface, the counts, the offenders, the
/// raw records.
fn report(records: &[Record]) -> String {
    let mut text = String::from("# C5 member behaviour\n\n");
    text.push_str("The engine is the oracle. Every row is one case: one surface, one\n");
    text.push_str("member and one argument shape, run through `script_matrix` on both\n");
    text.push_str("executors. Answers are the matrix's `ok|<kind>|<text>` and\n");
    text.push_str("`raise|<class>|<message kind>|<message>`, with addresses normalised.\n");
    text.push_str("Messages are compared verbatim. `Math.random` is compared by kind and\n");
    text.push_str("range only; dates use explicit epochs. A `destructive` shape runs on\n");
    text.push_str("a fresh instance and reads the state back. An absent answer (`noanswer`)\n");
    text.push_str("and an empty value (`ok|...|`) are different findings. Nothing here\n");
    text.push_str("changes code.\n\n");
    for surface in SURFACES {
        let rows: Vec<&Record> = records
            .iter()
            .filter(|record| record.surface == surface.name)
            .collect();
        let _ = writeln!(text, "## {}\n", surface.name);
        text.push_str("| member | shape | engine | rust | verdict |\n");
        text.push_str("|---|---|---|---|---|\n");
        for record in rows {
            let _ = writeln!(
                text,
                "| `{}` | `{}` | `{}` | `{}` | {} |",
                record.member,
                record.shape,
                cell(&record.engine.line()),
                cell(&record.rust.line()),
                record.verdict.word()
            );
        }
        text.push('\n');
    }
    text.push_str("## Summary\n\n");
    text.push_str("| surface | cases | same | differing | value | kind | raise class | raise message | one-sided raise | no answer | recorded-differs | engine-only | harness-fault |\n");
    text.push_str("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n");
    for surface in SURFACES {
        let counts = counts(records, surface.name);
        let differing = counts[0] - counts[1];
        let _ = writeln!(
            text,
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            surface.name,
            counts[0],
            counts[1],
            differing,
            counts[2],
            counts[3],
            counts[4],
            counts[5],
            counts[6],
            counts[7],
            counts[8],
            counts[9],
            counts[10]
        );
    }
    let all = counts(records, "");
    let _ = writeln!(
        text,
        "| **all** | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
        all[0],
        all[1],
        all[0] - all[1],
        all[2],
        all[3],
        all[4],
        all[5],
        all[6],
        all[7],
        all[8],
        all[9],
        all[10]
    );
    text.push_str("## Worst offenders\n\n");
    text.push_str("Ranked by the number of shapes that differ, then by name.\n\n");
    let mut offenders: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for record in records {
        if record.verdict.differs() {
            let key = (record.surface.to_owned(), record.member.to_owned());
            let shapes = match offenders.entry(key) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => entry.insert(Vec::new()),
            };
            shapes.push(format!("{} ({})", record.shape, record.verdict.word()));
        }
    }
    let mut ranked: Vec<(&(String, String), &Vec<String>)> = offenders.iter().collect();
    ranked.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(b.0)));
    if ranked.is_empty() {
        text.push_str("No shape differed.\n\n");
    } else {
        for (index, (key, shapes)) in ranked.iter().enumerate() {
            let _ = writeln!(
                text,
                "{}. `{}.{}` — {} differing shape(s): {}",
                index + 1,
                key.0,
                key.1,
                shapes.len(),
                shapes.join(", ")
            );
        }
        text.push('\n');
    }
    text.push_str("## Raw records\n\n```text\n");
    for record in records {
        text.push_str(&raw(record));
        text.push('\n');
    }
    text.push_str("```\n");
    text
}

/// Counts in order: cases, same, value, kind, raise class, raise message,
/// one-sided raise, no answer, recorded-differs, recorded-engine-only,
/// harness-fault. An empty surface name means all records.
fn counts(records: &[Record], surface: &str) -> [usize; 11] {
    let mut counts = [0usize; 11];
    for record in records {
        if !surface.is_empty() && record.surface != surface {
            continue;
        }
        counts[0] += 1;
        let index = match record.verdict {
            Verdict::Same => 1,
            Verdict::ValueDiffers => 2,
            Verdict::KindDiffers => 3,
            Verdict::RaiseClassDiffers => 4,
            Verdict::RaiseMessageDiffers => 5,
            Verdict::OneSidedRaise => 6,
            Verdict::NoAnswer => 7,
            Verdict::RecordedDiffers => 8,
            Verdict::RecordedEngineOnly => 9,
            Verdict::HarnessFault => 10,
        };
        counts[index] += 1;
    }
    counts
}

/// One record as a line that can be diffed between two runs.
fn raw(record: &Record) -> String {
    format!(
        "{}\t{}\t{}\t{}\t{}\t{}",
        record.surface,
        record.member,
        record.shape,
        record.rust.line(),
        record.engine.line(),
        record.verdict.word()
    )
}

/// A Markdown cell with the characters that would break its table escaped.
fn cell(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('|', "\\|")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

/// The console summary.
fn summary(records: &[Record]) -> String {
    let counts = counts(records, "");
    format!(
        "verdict counts: cases={}, same={}, differing={}, value={}, kind={}, \
         raise-class={}, raise-message={}, one-sided-raise={}, no-answer={}, \
         recorded-differs={}, recorded-engine-only={}, harness-fault={}",
        counts[0],
        counts[1],
        counts[0] - counts[1],
        counts[2],
        counts[3],
        counts[4],
        counts[5],
        counts[6],
        counts[7],
        counts[8],
        counts[9],
        counts[10]
    )
}
