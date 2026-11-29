//! The script matrix corpus against its recorded disagreements.
//!
//! Every case under `tests/corpus/` runs through both executors —
//! `Tjs2Engine::exec_script_rust` and the compiled engine's own entry — and the
//! answers are compared. `tests/fixtures/script_matrix.txt` holds the cases the
//! two disagree on, with both answers, so this check fails in three directions
//! that matter:
//!
//! * a **new** disagreement (the corpus grew, or an executor changed);
//! * a **fixed** disagreement (the record must lose the line in the same change
//!   that fixes it, or the record stops describing the tree);
//! * a case that **answers nowhere** — one that never sets `out`, or one the
//!   front end refuses — because a case that tests nothing is not a green case.
//!
//! The record is regenerated deliberately, after a review:
//!
//! ```sh
//! cargo run -p tjs --example script_matrix -- --baseline crates/tjs/tests/fixtures/script_matrix.txt
//! ```
//!
//! The comparison between the two executors is the matrix example's
//! ([`matrix`]), shared with this check so the two cannot drift apart. The
//! module names each executor on every line it writes (`rust=rust`,
//! `engine=cpp`), and the check below asserts that it does: a harness that
//! compared one executor with itself would report a green corpus that proves
//! nothing.
//!
//! The VM binding is process-global and single, so the check takes the crate's
//! VM lock and runs the two executors one after the other on fresh engines.

use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

#[path = "../examples/script_matrix/matrix.rs"]
mod matrix;

use matrix::{Outcome, Run, Sides, Status};

/// The C++ TJS2 VM keeps process-global state; serialize the tests.
static VM_LOCK: Mutex<()> = Mutex::new(());

fn vm_lock() -> MutexGuard<'static, ()> {
    VM_LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// The corpus this crate ships.
fn corpus_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/corpus")
}

/// The record of the cases the two executors disagree on.
fn record_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/script_matrix.txt")
}

/// The stack a corpus run gets.
///
/// A script's frames are the executor's, and a case may recurse a hundred
/// frames; a test thread's own stack is two mebibytes, which a run of the whole
/// corpus does not fit in.
const CORPUS_STACK: usize = 32 * 1024 * 1024;

/// Every case of the corpus, run on both executors.
///
/// The run happens on a thread of its own, because the stack it needs is larger
/// than a test thread's. The VM binding is process-global, so the thread takes
/// the same lock the other checks take.
fn run_corpus() -> Vec<Run> {
    let worker = std::thread::Builder::new()
        .stack_size(CORPUS_STACK)
        .spawn(|| {
            let _lock = vm_lock();
            let cases = match matrix::load_corpus(&corpus_dir()) {
                Ok(cases) => cases,
                Err(message) => panic!("the corpus does not load: {message}"),
            };
            assert!(
                cases.len() >= 300,
                "the corpus holds {} case(s); a corpus this small is not the matrix",
                cases.len()
            );
            matrix::run_all(&cases, Sides::Both)
        })
        .expect("the corpus thread starts");
    match worker.join() {
        Ok(runs) => runs,
        Err(_) => panic!("the corpus thread panicked"),
    }
}

/// One named case, run on the sides the caller asks for.
fn run_on(sides: Sides, name: &str) -> Vec<Run> {
    let cases = match matrix::load_corpus(&corpus_dir()) {
        Ok(cases) => cases,
        Err(message) => panic!("the corpus does not load: {message}"),
    };
    let selected: Vec<matrix::Case> = cases.into_iter().filter(|case| case.name == name).collect();
    assert_eq!(selected.len(), 1, "the corpus holds no case named {name}");
    matrix::run_all(&selected, sides)
}

/// Running one side alone reports the other side as not run, which is how a
/// case that takes the process down is attributed to an executor.
#[test]
fn a_side_selector_runs_one_executor() {
    let _lock = vm_lock();
    let rust = run_on(Sides::Rust, "operators/add_integer");
    assert_eq!(rust.len(), 1);
    assert!(matches!(&rust[0].rust, Outcome::Answer { text, .. } if text == "5"));
    assert!(
        matches!(&rust[0].engine, Outcome::Unanswered { reason } if reason == "!notrun"),
        "{}",
        matrix::line(&rust[0])
    );

    let compiled = run_on(Sides::Compiled, "operators/add_integer");
    assert!(matches!(&compiled[0].engine, Outcome::Answer { text, .. } if text == "5"));
    assert!(
        matches!(&compiled[0].rust, Outcome::Unanswered { reason } if reason == "!notrun"),
        "{}",
        matrix::line(&compiled[0])
    );
}

/// The cases that must not be in the record: a case that answered nowhere is a
/// broken case, and a corpus that keeps one is testing nothing.
#[test]
fn no_case_is_left_without_an_answer() {
    let runs = run_corpus();
    let unanswered: Vec<&Run> = runs
        .iter()
        .filter(|run| run.status == Status::Unanswered)
        .collect();
    assert!(
        unanswered.is_empty(),
        "{} case(s) answered nowhere; a case must set `out` or raise:\n{}",
        unanswered.len(),
        unanswered
            .iter()
            .map(|run| matrix::line(run))
            .collect::<Vec<String>>()
            .join("\n")
    );
}

/// The live run against the recorded disagreements.
#[test]
fn the_disagreements_are_the_recorded_ones() {
    let runs = run_corpus();
    let live = matrix::baseline(&runs);
    let recorded = match fs::read_to_string(record_path()) {
        Ok(text) => text,
        Err(error) => panic!("{} is unreadable: {error}", record_path().display()),
    };
    if live == recorded {
        return;
    }
    let (counts, _areas) = matrix::tally(&runs);
    let differing: Vec<&Run> = runs
        .iter()
        .filter(|run| run.status != Status::Same)
        .collect();
    let live_lines: Vec<&str> = live.lines().collect();
    let recorded_lines: Vec<&str> = recorded.lines().collect();
    let mut differences = String::new();
    for line in &live_lines {
        if !recorded_lines.contains(line) {
            differences.push_str(&format!("  live, not recorded: {line}\n"));
        }
    }
    for line in &recorded_lines {
        if !live_lines.contains(line) {
            differences.push_str(&format!("  recorded, not live: {line}\n"));
        }
    }
    panic!(
        "the corpus and the record disagree.\n{differences}\nthe live run, \
         {} case(s) of which {} are not SAME:\n{}\n\nregenerate the record with:\n  \
         cargo run -p tjs --example script_matrix -- --baseline {}",
        counts.cases,
        counts.differ(),
        differing
            .iter()
            .map(|run| matrix::line(run))
            .collect::<Vec<String>>()
            .join("\n"),
        record_path().display()
    );
}

/// Every line of a report names the executor the outcome came from.
///
/// The two executors run one front end and answer similar text, so a report
/// that did not name them could compare one side with itself and read green.
/// The lines are built here from hand-made runs, so the check does not depend on
/// the corpus holding a disagreement.
#[test]
fn every_outcome_names_its_executor() {
    let run = Run {
        name: String::from("area/case"),
        area: String::from("area"),
        rust: Outcome::Answer {
            kind: String::from("Integer"),
            text: String::from("1"),
        },
        engine: Outcome::Answer {
            kind: String::from("Integer"),
            text: String::from("2"),
        },
        status: Status::Diverge,
    };
    let line = matrix::line(&run);
    assert!(line.contains("DIVERGE area/case"), "{line}");
    assert!(line.contains("rust=rust ok|Integer|1"), "{line}");
    assert!(line.contains("engine=cpp ok|Integer|2"), "{line}");

    let record = matrix::baseline(std::slice::from_ref(&run));
    assert!(
        record.contains("DIVERGE\tarea/case\trust=rust ok|Integer|1\tengine=cpp ok|Integer|2"),
        "{record}"
    );

    let json = matrix::json(std::slice::from_ref(&run));
    assert!(json.contains("\"status\":\"DIVERGE\""), "{json}");
    assert!(json.contains("\"rust\":{\"outcome\":\"ok\""), "{json}");
    assert!(json.contains("\"engine\":{\"outcome\":\"ok\""), "{json}");
    assert!(json.contains("\"cases\":1"), "{json}");
    assert!(json.contains("\"diverge\":1"), "{json}");

    // A same case is in the report and not in the record.
    let same = Run {
        rust: run.rust.clone(),
        engine: run.rust.clone(),
        status: Status::Same,
        ..run
    };
    assert!(
        matrix::baseline(std::slice::from_ref(&same))
            .lines()
            .count()
            == 1
    );
}

/// A process address is not an answer, and a short hexadecimal number still is.
///
/// The matrix blanks the addresses out of a text before comparing, because an
/// object's text carries the two addresses it holds and where an object was
/// allocated is not observable to a script. The rule must not reach a
/// hexadecimal number a case prints, or it would hide a difference in one.
#[test]
fn an_address_is_blanked_and_a_short_number_is_not() {
    assert_eq!(
        matrix::without_addresses("(object 0x563ce73eb230:0x563ce73eb230)"),
        "(object 0x<address>:0x<address>)"
    );
    assert_eq!(
        matrix::without_addresses("(object 0x0:0x0)"),
        "(object 0x0:0x0)"
    );
    assert_eq!(matrix::without_addresses("0x1f"), "0x1f");
    assert_eq!(matrix::without_addresses("0xdeadbeef"), "0xdeadbeef");
    assert_eq!(matrix::without_addresses("0x1234567890"), "0x<address>");
}
