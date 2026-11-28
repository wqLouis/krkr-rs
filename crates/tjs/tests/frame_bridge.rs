//! The two bridge entries a native method uses to talk back to its caller,
//! against the engine's recorded answers.
//!
//! `tests/fixtures/frame_bridge.txt` holds what a native method observed when
//! the caller kept its answer and when the caller discarded it, and what a
//! script read after the native wrote its argument slot;
//! `crates/tjs/examples/frame_bridge_oracle.rs` records it. The first check
//! holds the record to the two rules it records — a kept answer is wanted and
//! a discarded one is not, and an argument write reaches the slot the script
//! passed — and the second asks the Rust executor for the same answers.
//!
//! A record that holds only the header is a failure, not a pass: the table
//! must be recorded before the check means anything.

use std::cell::Cell;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;

use tjs::Tjs2Engine;
use tjs::vm::runtime::bridge::{SharedGlobals, global_members, scope_global};
use tjs::vm::runtime::engine;
use tjs::vm::runtime::object::{CallerFrame, Dispatch, MemberFlags, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};

/// One recorded row.
struct Row {
    /// The id the recorder named the probe by.
    id: String,
    /// The script the recorder ran.
    script: String,
    /// Whether the script is an expression or a statement script.
    expression: bool,
    /// `ok`, `!compile` or `!raise`.
    status: String,
    /// What the probe read.
    answer: String,
}

#[test]
fn the_record_separates_a_kept_answer_from_a_discarded_one() {
    let rows = record();
    for (id, expected) in [
        ("outside_call", "1"),
        ("needed_expression", "1"),
        ("needed_assignment", "1"),
        ("needed_argument", "1"),
        ("needed_condition", "1"),
        ("needed_member_write", "1"),
        ("needed_array_element", "1"),
        ("needed_statement", "0"),
        ("needed_in_function_statement", "0"),
    ] {
        let row = rows
            .iter()
            .find(|row| row.id == id)
            .unwrap_or_else(|| panic!("the record holds no {id} row"));
        assert_eq!(
            (row.status.as_str(), row.answer.as_str()),
            ("ok", expected),
            "{id}: the flag the native observed"
        );
    }
    // The argument write: a variable and a function's parameter are slots the
    // script passed, so the write reaches them; a member's value is a copy,
    // so the member keeps its value.
    for (id, expected) in [
        ("stamp_variable", "0"),
        ("stamp_parameter", "0"),
        ("stamp_three_variables", "012"),
        ("stamp_member_value", "5"),
        ("stamp_no_arguments", "no-write"),
        ("stamp_out_of_range", "out-param index out of range"),
    ] {
        let row = rows
            .iter()
            .find(|row| row.id == id)
            .unwrap_or_else(|| panic!("the record holds no {id} row"));
        assert_eq!(row.answer, expected, "{id}: the script's answer");
    }
    // Writing a slot that no argument holds is a raise with the engine's own
    // message (`reference/krkr2/cpp/tjs2_abi.cpp:4203-4210`), and no call at
    // all is another (`:4197-4202`).
    let without_call = rows
        .iter()
        .find(|row| row.id == "set_arg_without_call")
        .expect("the record holds the no-call row");
    assert_eq!(
        without_call.answer,
        "no native method call is active on this engine"
    );
    // Keeping a result has no dedicated spelling: `void expr` does not
    // compile, so the bare statement is the only discarded form.
    let void = rows
        .iter()
        .find(|row| row.id == "needed_void")
        .expect("the record holds the void row");
    assert_eq!(
        (void.status.as_str(), void.answer.as_str()),
        ("!compile", "Syntax error (syntax error)")
    );
}

#[test]
fn the_rust_executor_reproduces_the_recorded_frames() {
    let rows = record();
    let mut failures = Vec::new();
    for row in &rows {
        if row.status != "ok" || row.script == "-" {
            continue;
        }
        let engine = match Tjs2Engine::new() {
            Ok(engine) => engine,
            Err(error) => panic!("the engine did not start: {error}"),
        };
        let setup = "function stampVariable() { var v = 7; Bridge.stamp(v); return \"\" + v; }\n\
                     function stampParameter() {\n\
                         function inner(x) { Bridge.stamp(x); return \"\" + x; }\n\
                         return inner(1);\n\
                     }\n\
                     function stampThree() {\n\
                         var a = 1, b = 2, c = 3;\n\
                         Bridge.stamp(a, b, c);\n\
                         return \"\" + a + b + c;\n\
                     }\n\
                     function stampMember() {\n\
                         var o = %[];\n\
                         o.v = 5;\n\
                         Bridge.stamp(o.v);\n\
                         return \"\" + o.v;\n\
                     }\n\
                     function stampNone() { Bridge.stamp(); return \"no-write\"; }\n\
                     function outOfRange() {\n\
                         try { Bridge.outOfRange(); return \"no-raise\"; }\n\
                         catch (e) { return e.message; }\n\
                     }\n\
                     function neededAsMemberWrite() {\n\
                         var o = %[];\n\
                         o.v = Bridge.needed();\n\
                         return \"done\";\n\
                     }\n";
        let globals = global_members();
        let engine = Rc::new(engine);
        let outcome = engine::run_with_members(
            Rc::clone(&engine),
            setup,
            "frame_bridge",
            Rc::clone(&globals),
        );
        if let Err(failure) = outcome {
            failures.push(format!("{}: the setup failed: {failure:?}", row.id));
            continue;
        }
        if let Err(reason) = publish_bridge(&globals) {
            failures.push(format!(
                "{}: the probe class was not published: {reason}",
                row.id
            ));
            continue;
        }
        let outcome = if row.expression {
            engine::eval_with_members(
                Rc::clone(&engine),
                &row.script,
                "frame_bridge_probe",
                Rc::clone(&globals),
            )
            .map_err(describe)
        } else {
            engine::run_with_members(
                Rc::clone(&engine),
                &row.script,
                "frame_bridge_probe",
                Rc::clone(&globals),
            )
            .map_err(describe)
        };
        match outcome {
            Ok(_) => {
                // The recorded answer is read from the global the probe wrote,
                // or from the flag the probe's native recorded.
                let read = match row.reads_global() {
                    Some(name) => engine::eval_with_members(
                        Rc::clone(&engine),
                        name,
                        "frame_bridge_read",
                        Rc::clone(&globals),
                    )
                    .map(|answer| match answer {
                        Variant::String(text) => text.to_string(),
                        Variant::Integer(value) => value.to_string(),
                        other => format!("{other:?}"),
                    })
                    .map_err(describe),
                    None => Err(String::from(
                        "the answer is the flag the native observed, which no script can read",
                    )),
                };
                match read {
                    Ok(answer) if answer == row.answer => {}
                    Ok(answer) => failures.push(format!(
                        "{}: the engine answered {:?}, the Rust executor answers {:?}",
                        row.id, row.answer, answer
                    )),
                    Err(reason) => failures.push(format!("{}: {reason}", row.id)),
                }
            }
            Err(reason) => failures.push(format!("{}: the script did not run: {reason}", row.id)),
        }
    }
    assert!(
        failures.is_empty(),
        "the Rust executor does not reproduce the recorded bridge answers:\n  {}",
        failures.join("\n  ")
    );
}

/// The probe class the scripts call.
///
/// It is the test's own object, published on the scope's global object, so the
/// two entries it uses are the executor's: `needed` reads the caller's frame,
/// and `stamp` writes the caller's argument slots.
struct Bridge {
    /// The answer `needed` observed last.
    last: Cell<i64>,
}

impl Bridge {
    /// The probe with no observation yet.
    fn new() -> Self {
        Self {
            last: Cell::new(-1),
        }
    }

    /// The member name as text.
    fn named(name: &TjsString, text: &str) -> bool {
        name.eq_str(text)
    }
}

impl Dispatch for Bridge {
    fn prop_get(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        if Self::named(name, "last") {
            return Ok(Variant::Integer(self.last.get()));
        }
        Err(if flags.contains(MemberFlags::MUST_EXIST) {
            ObjectError::MemberMustExist
        } else {
            ObjectError::MemberNotFound
        })
    }

    fn prop_set(
        &self,
        name: &TjsString,
        _flags: MemberFlags,
        value: &Variant,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        if !Self::named(name, "last") {
            return Err(ObjectError::CallNotServed);
        }
        let Variant::Integer(value) = value else {
            return Err(ObjectError::CallNotServed);
        };
        self.last.set(*value);
        Ok(())
    }

    fn delete_member(
        &self,
        _name: &TjsString,
        _flags: MemberFlags,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        Err(ObjectError::MemberNotFound)
    }

    fn enum_members(
        &self,
        flags: MemberFlags,
        callback: &mut dyn FnMut(&TjsString, u32, &Variant) -> bool,
    ) -> Result<(), ObjectError> {
        let value = if flags.contains(MemberFlags::ENUM_NO_VALUE) {
            Variant::Void
        } else {
            Variant::Integer(self.last.get())
        };
        callback(&TjsString::from("last"), 0, &value);
        Ok(())
    }

    fn is_instance_of(
        &self,
        class: &TjsString,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<bool, ObjectError> {
        Ok(Self::named(class, "Object") || Self::named(class, "Bridge"))
    }

    fn class_names(&self) -> Vec<TjsString> {
        vec![TjsString::from("Bridge")]
    }

    fn add_class_name(&self, _name: &TjsString) -> Result<(), ObjectError> {
        Ok(())
    }

    fn is_valid(&self) -> bool {
        true
    }

    fn invalidate(&self) -> bool {
        false
    }

    fn func_call_with_caller(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        _objthis: Option<&dyn Dispatch>,
        caller: &mut dyn CallerFrame,
    ) -> Option<Result<Variant, ObjectError>> {
        if Self::named(name, "needed") {
            let needed = if caller.result_needed() { 1 } else { 0 };
            self.last.set(needed);
            return Some(Ok(Variant::Integer(needed)));
        }
        if Self::named(name, "stamp") {
            let arguments = argv.unwrap_or(&[]);
            for index in 0..arguments.len() {
                let value = Variant::String(TjsString::from(index.to_string()));
                if let Err(error) = caller.set_arg(index, &value) {
                    return Some(Err(error));
                }
            }
            return Some(Ok(Variant::Void));
        }
        if Self::named(name, "outOfRange") {
            let index = argv.map_or(0, |arguments| arguments.len());
            return Some(
                caller
                    .set_arg(index, &Variant::Integer(1))
                    .map(|()| Variant::Void),
            );
        }
        None
    }
}

/// Publishes the probe class on the scope's global object.
fn publish_bridge(globals: &SharedGlobals) -> Result<(), ObjectError> {
    let global = scope_global(globals).ok_or(ObjectError::InvalidObject)?;
    let bridge: Rc<dyn Dispatch> = Rc::new(Bridge::new());
    global.prop_set(
        &TjsString::from("Bridge"),
        MemberFlags::ENSURE,
        &Variant::Object(Closure::bound(bridge)),
        None,
    )
}

impl Row {
    /// The global the recorder read for this row, when the row's answer is a
    /// script-visible value.
    fn reads_global(&self) -> Option<&'static str> {
        match self.id.as_str() {
            id if id.starts_with("stamp_") => Some("result"),
            id if id.starts_with("needed_") => Some("Bridge.last"),
            _ => None,
        }
    }
}

/// The reason a script did not answer, with the line it names.
fn describe(failure: engine::ScriptFailure) -> String {
    match failure.line() {
        Some(line) => format!("{} at line {line}", failure.error),
        None => failure.error.to_string(),
    }
}

/// The fixture the check reads.
fn record() -> Vec<Row> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/frame_bridge.txt");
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
            script: next("script"),
            expression: next("expression") == "true",
            status: next("status"),
            answer: next("answer"),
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
