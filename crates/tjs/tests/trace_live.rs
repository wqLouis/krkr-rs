//! The live stack trace against the engine's recorded answers.
//!
//! `tests/fixtures/trace_live.txt` holds the text `Scripts.getTraceString`
//! answers while a call is still running: at the top level, one, two and three
//! calls deep, from inside a native method a script called, from inside a
//! `try` block, from a class's method and from an anonymous function, with the
//! depth limit the caller passes. `crates/tjs/examples/trace_live_oracle.rs`
//! records it.
//!
//! The reference's trace is a list of frames, innermost first, each rendered
//! as the block's name and the line, then the context's kind and member, and
//! the frames joined by `" <-- "`
//! (`reference/krkr2/cpp/core/tjs2/tjsDebug.cpp:617-656`,
//! `reference/krkr2/cpp/core/tjs2/tjsInterCodeContext.cpp:286-289`,
//! `reference/krkr2/cpp/core/tjs2/tjsScriptBlock.cpp:173-186`). The checks
//! below hold the record to that shape, and then ask the Rust side for the
//! same text.
//!
//! A record that holds only the header is a failure, not a pass: the table
//! must be recorded before the check means anything.

use std::fs;
use std::path::PathBuf;
use std::rc::Rc;

use tjs::Tjs2Engine;
use tjs::vm::runtime::bridge::global_members;
use tjs::vm::runtime::engine;
use tjs::vm::runtime::exec::throw::FrameTrace;

/// The frames the record's traces are made of, joined by this text.
const DELIMITER: &str = " <-- ";

/// The context kinds the engine names in a frame.
const KINDS: &[&str] = &[
    "top level script",
    "function",
    "function expression",
    "property",
    "property setter",
    "property getter",
    "class",
    "super class getter proxy",
];

/// One recorded row.
struct Row {
    /// The id the recorder named the probe by.
    id: String,
    /// The expression the recorder evaluated.
    expression: String,
    /// The trace the engine answered.
    trace: String,
}

#[test]
fn the_record_holds_the_live_frames() {
    let rows = record();
    for row in &rows {
        let frames = frames(&row.trace);
        assert!(
            !frames.is_empty(),
            "{}: the trace has no frame: {:?}",
            row.id,
            row.trace
        );
        for frame in &frames {
            check_frame(&row.id, frame);
        }
        // The depth limit: a positive limit is the number of frames, and a
        // limit of zero and a negative limit are one frame
        // (`reference/krkr2/cpp/core/tjs2/tjsDebug.cpp:645-650`).
        let limit = limit_of(&row.expression);
        let expected_most = match limit {
            // A limit of zero is no limit at all, and a negative one is
            // consumed by the first frame (`tjsDebug.cpp:645-650`).
            0 => usize::MAX,
            limit if limit < 0 => 1,
            limit => usize::try_from(limit).unwrap_or(usize::MAX),
        };
        if frames.len() > expected_most {
            panic!(
                "{}: the limit {limit} answered {} frames: {:?}",
                row.id,
                frames.len(),
                row.trace
            );
        }
        // The native method the probes call is not a frame: the trace is the
        // script contexts, and the innermost one is the function that called
        // the method.
        assert!(
            !frames.iter().any(|frame| frame.contains("Probe")),
            "{}: the trace holds the native method's frame: {:?}",
            row.id,
            row.trace
        );
    }
    // The deepest probe: three calls plus the top level, innermost first.
    let deep = rows
        .iter()
        .find(|row| row.id == "three_calls")
        .map(|row| frames(&row.trace))
        .expect("the record holds the three-call probe");
    assert_eq!(
        deep.len(),
        5,
        "three calls and the top level are five frames"
    );
    let names: Vec<&str> = deep.iter().map(|frame| frame_member(frame)).collect();
    assert_eq!(
        names,
        [
            "traceFrame",
            "traceThird",
            "traceSecond",
            "traceFirst",
            "global"
        ],
        "the frames are innermost first"
    );
    // The class's method is a function context named after the method, and an
    // anonymous function is a function-expression context named `(anonymous)`.
    let method = rows
        .iter()
        .find(|row| row.id == "class_method")
        .expect("the record holds the class-method probe");
    assert!(
        method
            .trace
            .starts_with("trace_live(22)[(function) method]"),
        "the class method's frame is {:?}",
        method.trace
    );
    let anonymous = rows
        .iter()
        .find(|row| row.id == "anonymous_function")
        .expect("the record holds the anonymous-function probe");
    assert!(
        anonymous
            .trace
            .starts_with("trace_live(27)[(function expression) (anonymous)]"),
        "the anonymous function's frame is {:?}",
        anonymous.trace
    );
}

#[test]
#[ignore = "Scripts.getTraceString has no Rust entry yet, so a frame reads \
            \"inner at code position 3\" instead of naming its block, line and \
            context. TODO.md §6"]
fn the_rust_side_answers_a_live_trace_in_the_recorded_form() {
    let rows = record();
    let recorded = rows
        .iter()
        .find(|row| row.id == "three_calls")
        .map(|row| frames(&row.trace))
        .expect("the record holds the three-call probe");
    // The Rust side's only trace is the one a failure carries; it is built as
    // the failure unwinds and each frame carries a name and a code position
    // (`tjs::vm::runtime::exec::throw::FrameTrace`).
    let engine = match Tjs2Engine::new() {
        Ok(engine) => engine,
        Err(error) => panic!("the engine did not start: {error}"),
    };
    let script = "function inner() { throw \"boom\"; }\n\
                  function middle() { inner(); }\n\
                  function outer() { middle(); }\n\
                  function wrapper() { outer(); }\n\
                  wrapper();\n";
    let failure = match engine::run_with_members(
        Rc::new(engine),
        script,
        "trace_live_probe",
        global_members(),
    ) {
        Ok(answer) => panic!("the script answered {answer:?} instead of failing"),
        Err(failure) => failure,
    };
    let rust_frames = &failure.trace;
    assert_eq!(
        rust_frames.len(),
        recorded.len(),
        "the Rust trace has {} frames, the engine's live trace has {}: {:?}",
        rust_frames.len(),
        recorded.len(),
        recorded
    );
    // The innermost frame is the one the record's first frame names.
    let rust = render(&rust_frames[0]);
    assert_eq!(
        rust, recorded[0],
        "the Rust frame is {:?}; the engine's frame names the block, the line, \
         the context kind and the member",
        rust
    );
}

/// The fixture the check reads.
fn record() -> Vec<Row> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/trace_live.txt");
    let text = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("the record {} is not readable: {error}", path.display()));
    let mut rows = Vec::new();
    for (number, line) in text.lines().enumerate() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let mut fields = line.split('\t');
        let mut next = |name: &str| -> String {
            match fields.next() {
                Some(field) => unescaped(field),
                None => panic!("line {} has no {name} column: {line:?}", number + 1),
            }
        };
        let row = Row {
            id: next("id"),
            expression: next("expression"),
            trace: next("trace"),
        };
        assert!(
            fields.next().is_none(),
            "line {} has more columns than the record defines: {line:?}",
            number + 1
        );
        rows.push(row);
    }
    assert!(
        !rows.is_empty(),
        "the record {} holds no row",
        path.display()
    );
    rows
}

/// The frames of one trace, innermost first.
fn frames(trace: &str) -> Vec<&str> {
    trace.split(DELIMITER).collect()
}

/// The limit the expression passes, or zero when it passes none.
fn limit_of(expression: &str) -> i32 {
    let start = match expression.rfind("trace(") {
        Some(start) => start + "trace(".len(),
        None => return 0,
    };
    let rest = &expression[start..];
    let end = rest.find(')').unwrap_or(rest.len());
    rest[..end].trim().parse::<i32>().unwrap_or(0)
}

/// The block name a frame names, before its line and its context.
fn frame_name(frame: &str) -> &str {
    match frame.find('(') {
        Some(end) => &frame[..end],
        None => frame,
    }
}

/// The member a frame names, inside its context.
fn frame_member(frame: &str) -> &str {
    let open = match frame.rfind('[') {
        Some(open) => open,
        None => return "",
    };
    let context = &frame[open + 1..frame.len().saturating_sub(1)];
    match context.split_once(") ") {
        Some((_, member)) => member,
        None => "",
    }
}

/// Refuses a frame that is not `name(line)[(kind) member]`.
fn check_frame(id: &str, frame: &str) {
    // the context: the last bracketed part of the frame
    let open = match frame.rfind('[') {
        Some(open) => open,
        None => panic!("{id}: the frame {frame:?} names no context"),
    };
    assert!(
        frame.ends_with(']'),
        "{id}: the frame {frame:?} does not end its context"
    );
    let context = &frame[open + 1..frame.len() - 1];
    let (kind, _member) = match context.split_once(") ") {
        Some((kind, member)) => (format!("{kind})"), member),
        None => (context.to_owned(), ""),
    };
    let kind = kind.trim_start_matches('(').trim_end_matches(')');
    assert!(
        KINDS.contains(&kind),
        "{id}: the frame {frame:?} names the context kind {kind:?}"
    );
    // the place: the name, then the line in parentheses
    let place = &frame[..open];
    let line_open = match place.rfind('(') {
        Some(line_open) => line_open,
        None => panic!("{id}: the frame {frame:?} names no line"),
    };
    assert!(
        place.ends_with(')'),
        "{id}: the frame {frame:?} does not close its line"
    );
    let line = &place[line_open + 1..place.len() - 1];
    assert!(
        line.parse::<u32>().is_ok(),
        "{id}: the frame {frame:?} names the line {line:?}"
    );
    assert!(
        !frame_name(frame).is_empty(),
        "{id}: the frame {frame:?} names no block"
    );
}

/// The text the runtime's own trace line renders a frame as
/// (`tjs::vm::runtime::exec::throw`).
fn render(frame: &FrameTrace) -> String {
    if frame.name.is_empty() {
        format!("at code position {}", frame.position)
    } else {
        format!("{} at code position {}", frame.name, frame.position)
    }
}

/// The text as the record writes it.
fn unescaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        if character != '\\' {
            out.push(character);
            continue;
        }
        match characters.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('\\') => out.push('\\'),
            Some('x') => {
                let high = characters.next().and_then(|c| c.to_digit(16));
                let low = characters.next().and_then(|c| c.to_digit(16));
                match (high, low) {
                    (Some(high), Some(low)) => {
                        let code = high * 16 + low;
                        match char::from_u32(code) {
                            Some(character) => out.push(character),
                            None => panic!("the record holds a broken escape: {text:?}"),
                        }
                    }
                    _ => panic!("the record holds a broken escape: {text:?}"),
                }
            }
            Some(other) => panic!("the record holds a broken escape: \\{other} in {text:?}"),
            None => panic!("the record ends inside an escape: {text:?}"),
        }
    }
    out
}
