//! The precompiled-script loader: a corpus, and the two paths that must
//! answer alike.
//!
//! A game may ship `startup.tjs` and `patch.tjs` as compiled `TJS2100`
//! containers instead of text. The engine writes that container
//! (`Scripts.compileStorage`), and the executor reads it back through the
//! loader in the `tjs` crate. This file owns the evidence for both sides:
//!
//! * [`fixtures`] is the corpus. Each entry carries the text form, the flags
//!   the text is compiled with, and the values the text form answers, so the
//!   text path is checked first and a wrong fixture fails before the loader
//!   is asked anything.
//! * [`compiled_corpus_answers_like_its_text_form`] compiles each text form
//!   with the engine's own writer, runs the container through
//!   `Scripts.execStorage` / `Scripts.evalStorage`, and asserts that both
//!   paths answer the reference values.
//! * [`regenerate`] writes the same containers into `tests/fixtures/bytecode`
//!   so the corpus can be frozen as bytes. It is `#[ignore]`d: a test run
//!   never rewrites the tree.
//!
//! `reference/krkr2/cpp/core/base/ScriptMgnIntf.cpp:715-740`: an execution
//! storage is read as bytes first, and a `TJS2100` container runs as a script
//! block instead of being decoded as text.

mod common;

use std::path::{Path, PathBuf};

use common::vm_lock;
use tjs::TjsValue;

/// The storage entry a fixture runs through.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Entry {
    /// `Scripts.execStorage`: the storage is a script.
    Exec,
    /// `Scripts.evalStorage`: the storage is an expression.
    Eval,
}

/// One fixture of the corpus.
struct Fixture {
    /// The fixture's name; its storages are `<stem>.tjs` and `<stem>.tjsb`.
    stem: &'static str,
    /// The script's text form.
    source: String,
    /// The `isresult` flag the text is compiled with.
    isresult: bool,
    /// The `outputdebug` flag the text is compiled with.
    outputdebug: bool,
    /// The `isexpression` flag the text is compiled with.
    isexpression: bool,
    /// The entry the storage is run through.
    entry: Entry,
    /// The expressions to read, and the value each must answer.
    ///
    /// A script fixture's probes are read after its storage ran. An
    /// expression fixture's probe is the whole read, and `{name}` in it is
    /// replaced by the storage's own name.
    probes: Vec<(&'static str, Expected)>,
}

/// The value a probe must answer.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Expected {
    /// An integral value.
    Integer(i64),
    /// A real value.
    Real(f64),
    /// A text value.
    Text(&'static str),
    /// A byte string.
    Octet(&'static [u8]),
}

impl Expected {
    /// Whether `value` is this value.
    ///
    /// The comparison is by kind as well as by value, so a real `1.0` and an
    /// integer `1` are different answers and are not held equal.
    fn is(self, value: &TjsValue) -> bool {
        match (self, value) {
            (Self::Integer(expected), TjsValue::Integer(value)) => expected == *value,
            (Self::Real(expected), TjsValue::Real(value)) => expected == *value,
            (Self::Text(expected), TjsValue::String(value)) => expected == value,
            (Self::Octet(expected), TjsValue::Octet(value)) => expected == value.as_slice(),
            _ => false,
        }
    }
}

/// The number of locals the large table declares.
const LARGE_TABLE_LOCALS: i64 = 256;

/// The sum the large table computes: the locals hold `1000 + index`.
const LARGE_TABLE_SUM: i64 =
    LARGE_TABLE_LOCALS * 1000 + LARGE_TABLE_LOCALS * (LARGE_TABLE_LOCALS - 1) / 2;

/// The large table's source: one local per line, each with its own constant,
/// and a result that reads every one of them.
fn large_table_source() -> String {
    let mut source = String::new();
    for index in 0..LARGE_TABLE_LOCALS {
        source.push_str(&format!("var local{index} = {};\n", 1000 + index));
    }
    source.push_str("var result = (");
    for index in 0..LARGE_TABLE_LOCALS {
        if index > 0 {
            source.push_str(" + ");
        }
        source.push_str(&format!("local{index}"));
    }
    source.push_str(");\n");
    source
}

/// The corpus.
///
/// Every fixture is a whole script or expression: it declares what it uses,
/// computes one value, and stores it where a probe can read it. The corpus
/// covers the constant kinds, the arithmetic and the calls, a class with
/// methods, a context object, the protected region, the text and byte-string
/// constants, and a constant area large enough to need its own register
/// window.
fn fixtures() -> Vec<Fixture> {
    vec![
        Fixture {
            stem: "arith_calls",
            // The calls, the loop, the arithmetic and the shifts:
            // 1^2 + ... + 10^2 is 385, doubled is 770; 1<<4 is 16, 256>>2 is
            // 64, 7>>>1 is 3 and 7%3 is 1.
            source: "\
function square(n) { return n * n; }
function total(n) {
  var sum = 0;
  var i = 1;
  while (i <= n) {
    sum = sum + square(i);
    i = i + 1;
  }
  return sum;
}
var result = total(10) * 2 + (1 << 4) + (256 >> 2) + (7 >>> 1) - (7 % 3);
"
            .to_string(),
            isresult: true,
            outputdebug: true,
            isexpression: false,
            entry: Entry::Exec,
            probes: vec![("result", Expected::Integer(770 + 16 + 64 + 3 - 1))],
        },
        Fixture {
            stem: "class_methods",
            // A class with a constructor, a method that writes a member and a
            // method that reads one: 10 + 3*2 then + 3*3.
            source: "\
class Counter {
  var value;
  var step;
  function Counter(start, stepSize) { value = start; step = stepSize; }
  function bump(n) { value = value + step * n; return value; }
  function current() { return value; }
}
var counter = new Counter(10, 3);
counter.bump(2);
counter.bump(3);
var result = counter.current();
"
            .to_string(),
            isresult: true,
            outputdebug: true,
            isexpression: false,
            entry: Entry::Exec,
            probes: vec![("result", Expected::Integer(25))],
        },
        Fixture {
            stem: "context_object",
            // A dictionary whose member is a function, called in the context
            // of the dictionary: the function reads the receiver's own name
            // member, so 1 + 2 + 3 is the receiver's three characters.
            source: "\
var base = 100;
var holder = %[
  name: \"kag\",
  add: function(a, b) { return a + b + this.name.length; },
];
var add = holder.add;
var result = (add incontextof holder)(1, 2);
"
            .to_string(),
            isresult: true,
            outputdebug: true,
            isexpression: false,
            entry: Entry::Exec,
            probes: vec![("result", Expected::Integer(6))],
        },
        Fixture {
            stem: "try_catch",
            // A protected region that throws, catches, rethrows and catches
            // again: one for the inner catch, ten for the outer, seven after.
            source: "\
var result = 0;
try {
  try {
    throw \"boom\";
  } catch (inner) {
    result = result + 1;
    throw inner;
  }
} catch (outer) {
  result = result + (outer == \"boom\" ? 10 : 100);
}
result = result + 7;
"
            .to_string(),
            isresult: true,
            outputdebug: true,
            isexpression: false,
            entry: Entry::Exec,
            probes: vec![("result", Expected::Integer(18))],
        },
        Fixture {
            stem: "text_octet",
            // The text holds a tab, a backslash, a quote and a character
            // outside ASCII; the byte string is a value of its own kind.
            source: "\
var text = \"krkr-rs: \" + \"日本語\" + \"\\t\" + \"\\\\\" + \"\\\"\";
var bytes = <% 00 01 FE FF %>;
var result = text.length + bytes.length;
"
            .to_string(),
            isresult: true,
            outputdebug: true,
            isexpression: false,
            entry: Entry::Exec,
            probes: vec![
                ("result", Expected::Integer(19)),
                ("text", Expected::Text("krkr-rs: 日本語\t\\\"")),
                ("bytes", Expected::Octet(&[0x00, 0x01, 0xFE, 0xFF])),
            ],
        },
        Fixture {
            stem: "constants",
            // The integer kinds the container carries inside a signed
            // 32-bit value: a byte, a short, a 32-bit integer and a real. A
            // constant outside that range is not here: the writer this tree
            // links classifies such a constant with the host's `long` bounds,
            // which are 64-bit on this platform, and truncates it to 32 bits
            // instead of writing the 64-bit kind the container defines.
            source: "\
var small = -128 + 127;
var narrow = 30000 - 60000;
var integer = 1000000000 + 1000000000;
var floating = 1.5 * 4.0 - 0.25;
var result = small;
"
            .to_string(),
            isresult: true,
            outputdebug: true,
            isexpression: false,
            entry: Entry::Exec,
            probes: vec![
                ("result", Expected::Integer(-1)),
                ("narrow", Expected::Integer(-30000)),
                ("integer", Expected::Integer(2000000000)),
                ("floating", Expected::Real(5.75)),
            ],
        },
        Fixture {
            stem: "expression",
            // An expression-shaped storage: the top level keeps the value,
            // and `Scripts.evalStorage` answers it.
            source: "1 + 2 * 3 + int(4.5)".to_string(),
            isresult: true,
            outputdebug: false,
            isexpression: true,
            entry: Entry::Eval,
            probes: vec![(
                "Scripts.evalStorage(\"{name}\")",
                Expected::Integer(1 + 6 + 4),
            )],
        },
        Fixture {
            stem: "large_table",
            // Two hundred and fifty-six locals: the constant area holds one
            // integer and one name per local, and the frame is wide enough
            // to need every register the container can carry.
            source: large_table_source(),
            isresult: true,
            outputdebug: false,
            isexpression: false,
            entry: Entry::Exec,
            probes: vec![("result", Expected::Integer(LARGE_TABLE_SUM))],
        },
        Fixture {
            stem: "large_table_debug",
            // The same script with the source positions the debug flag adds.
            source: large_table_source(),
            isresult: true,
            outputdebug: true,
            isexpression: false,
            entry: Entry::Exec,
            probes: vec![("result", Expected::Integer(LARGE_TABLE_SUM))],
        },
    ]
}

/// The fixture's directory of frozen bytes.
fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bytecode")
}

/// A fresh environment with `fixture`'s text form written into it.
fn env_with_text(fixture: &Fixture) -> (common::Env, String) {
    let env = common::Env::with_storage();
    let dir = env
        .game_dir()
        .expect("the temporary game directory")
        .clone();
    let name = format!("{}.tjs", fixture.stem);
    std::fs::write(dir.join(&name), &fixture.source).expect("write the text form");
    (env, name)
}

/// Compiles `fixture`'s text into `env`'s game directory and answers the
/// container's bytes.
fn compile(env: &common::Env, fixture: &Fixture) -> Vec<u8> {
    let dir = env
        .game_dir()
        .expect("the temporary game directory")
        .clone();
    let source_name = format!("{}.tjs", fixture.stem);
    let output = dir.join(format!("{}.tjsb", fixture.stem));
    env.run(&format!(
        "Scripts.compileStorage({source_name:?}, {:?}, {}, {}, {});",
        output.to_string_lossy(),
        u8::from(fixture.isresult),
        u8::from(fixture.outputdebug),
        u8::from(fixture.isexpression),
    ));
    let bytes = std::fs::read(&output).expect("the compiler wrote the container");
    assert_eq!(
        &bytes[..8],
        b"TJS2100\0",
        "{}: the writer emits the container's tag",
        fixture.stem
    );
    bytes
}

/// A fresh environment holding `bytes` under `fixture`'s container name.
fn env_with_container(fixture: &Fixture, bytes: &[u8]) -> (common::Env, String) {
    let env = common::Env::with_storage();
    let dir = env
        .game_dir()
        .expect("the temporary game directory")
        .clone();
    let name = format!("{}.tjsb", fixture.stem);
    std::fs::write(dir.join(&name), bytes).expect("write the container");
    (env, name)
}

/// Runs the fixture's storage under `name` through its entry and answers the
/// probes in order.
fn run_and_probe(env: &common::Env, fixture: &Fixture, name: &str) -> Vec<TjsValue> {
    match fixture.entry {
        Entry::Exec => {
            env.run(&format!("Scripts.execStorage({name:?});"));
            fixture
                .probes
                .iter()
                .map(|(probe, _)| env.eval_ok(probe))
                .collect()
        }
        Entry::Eval => fixture
            .probes
            .iter()
            .map(|(probe, _)| env.eval_ok(&probe.replace("{name}", name)))
            .collect(),
    }
}

/// Every text form answers the values the corpus says it does.
///
/// The text path is the oracle's path, so a fixture whose text form answers
/// something else is a wrong fixture and not a wrong loader; this test runs
/// before the loader's own, and its failures are read first.
#[test]
fn text_forms_answer_the_reference_values() {
    let _lock = vm_lock();
    for fixture in fixtures() {
        let (env, name) = env_with_text(&fixture);
        let answers = run_and_probe(&env, &fixture, &name);
        for ((probe, expected), answer) in fixture.probes.iter().zip(answers) {
            assert!(
                expected.is(&answer),
                "{}: {probe:?} answered {answer:?}",
                fixture.stem
            );
        }
    }
}

/// The engine's own container executes and answers what the text form
/// answered.
///
/// The container is compiled here rather than committed, so the test reads
/// the bytes the writer in this tree produces: a writer change that the
/// loader does not follow fails here, and no frozen byte can hide the
/// disagreement.
#[test]
fn compiled_corpus_answers_like_its_text_form() {
    let _lock = vm_lock();
    for fixture in fixtures() {
        let (text_env, text_name) = env_with_text(&fixture);
        let text_answers = run_and_probe(&text_env, &fixture, &text_name);
        let bytes = compile(&text_env, &fixture);
        drop(text_env);

        let (byte_env, byte_name) = env_with_container(&fixture, &bytes);
        let byte_answers = run_and_probe(&byte_env, &fixture, &byte_name);
        for ((probe, expected), (text, byte)) in fixture
            .probes
            .iter()
            .zip(text_answers.into_iter().zip(byte_answers))
        {
            assert!(
                expected.is(&text),
                "{}: the text form of {probe:?} answered {text:?}",
                fixture.stem
            );
            assert_eq!(
                text, byte,
                "{}: the compiled form of {probe:?} answered {byte:?}, the text form {text:?}",
                fixture.stem
            );
        }
    }
}

/// Writes the corpus's containers into `tests/fixtures/bytecode`.
///
/// The frozen bytes let a load test run without a compiler. Run it by hand
/// after a fixture's text or flags change:
///
/// ```text
/// cargo test -p compat --test bytecode_loader -- --ignored regenerate
/// ```
#[test]
#[ignore = "writes the fixture directory; run it by hand"]
fn regenerate() {
    let _lock = vm_lock();
    let dir = fixtures_dir();
    std::fs::create_dir_all(&dir).expect("create the fixture directory");
    for fixture in fixtures() {
        let (env, _) = env_with_text(&fixture);
        let bytes = compile(&env, &fixture);
        std::fs::write(dir.join(format!("{}.tjs", fixture.stem)), &fixture.source)
            .expect("write the text form");
        std::fs::write(dir.join(format!("{}.tjsb", fixture.stem)), &bytes)
            .expect("write the container");
    }
}

/// The frozen corpus executes and answers what its text form answers.
///
/// The bytes in `tests/fixtures/bytecode` are the writer's output for
/// [`fixtures`], frozen so this test reads a container nobody compiled in this
/// run: a reader that drifts from the container it was written for answers a
/// different value here even though the writer in this tree still agrees with
/// it. [`regenerate`] is the only thing that writes them.
#[test]
fn frozen_corpus_answers_like_its_text_form() {
    let _lock = vm_lock();
    for fixture in fixtures() {
        let frozen = fixtures_dir().join(format!("{}.tjsb", fixture.stem));
        let bytes = std::fs::read(&frozen).unwrap_or_else(|error| {
            panic!(
                "{}: the committed container is not there ({}): {error}",
                fixture.stem,
                frozen.display()
            )
        });
        let (text_env, text_name) = env_with_text(&fixture);
        let text_answers = run_and_probe(&text_env, &fixture, &text_name);
        drop(text_env);
        let (byte_env, byte_name) = env_with_container(&fixture, &bytes);
        let byte_answers = run_and_probe(&byte_env, &fixture, &byte_name);
        for ((probe, expected), (text, byte)) in fixture
            .probes
            .iter()
            .zip(text_answers.into_iter().zip(byte_answers))
        {
            assert!(
                expected.is(&text),
                "{}: the text form of {probe:?} answered {text:?}",
                fixture.stem
            );
            assert_eq!(
                text, byte,
                "{}: the frozen container's {probe:?} answered {byte:?}, the text form {text:?}",
                fixture.stem
            );
        }
    }
}
