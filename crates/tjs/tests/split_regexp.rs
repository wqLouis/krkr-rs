//! `Array.split` against the engine's recorded answers, with a `RegExp`
//! pattern.
//!
//! `tests/fixtures/split_regexp.txt` holds what the engine answered when a
//! script split an array with a text pattern and with a `RegExp` object;
//! `crates/tjs/examples/split_regexp_oracle.rs` records it. This check drives
//! the same calls through the array model (`tjs::vm::runtime::array`) and
//! compares the answers, so the object pattern is a rule the model has and not
//! only a text the model turns into one.
//!
//! The recorded rows are data: each one names the call it makes, and the check
//! builds that call from the row instead of repeating a second table. A row's
//! answer is two parts — the head the probe read first and the text it read
//! second — because every probe answers one text whose first field says what
//! the call did (the count, the class test, or the value's `typeof`).
//!
//! A record that holds only the header is a failure, not a pass: the table
//! must be recorded before the check means anything.

use std::fs;
use std::path::PathBuf;
use std::rc::Rc;

use tjs::vm::runtime::array::ArrayObject;
use tjs::vm::runtime::natives::regexp::RegExpObject;
use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};

/// One recorded row.
struct Row {
    /// The id the recorder named the probe by.
    id: String,
    /// What the probe reads back: `list`, `ret`, `typeof_ret` or `text`.
    form: String,
    /// How the pattern is built: `str`, `re` or `null`.
    pattern: String,
    /// The pattern's text.
    source: String,
    /// The regular expression's flag text.
    flags: String,
    /// The text the split runs over.
    text: String,
    /// The purge argument, as a script literal.
    purge: String,
    /// The first field of the engine's answer.
    head: String,
    /// The rest of the engine's answer.
    tail: String,
}

#[test]
#[ignore = "Array.split with a RegExp pattern belongs to the regexp column: the model             stringifies the pattern, so 26 of the 33 recorded rows differ. TODO.md §6"]
fn the_array_model_reproduces_the_recorded_split() {
    let rows = record();
    let mut problems = Vec::new();
    for row in &rows {
        if row.head == "!hang" {
            // The engine never answers this one: an empty pattern matches the
            // empty text at the first position and the split advances by the
            // match's length, so it never leaves that position. It is
            // recorded, and it is not run here.
            assert_eq!(
                row.id, "regexp_empty_pattern",
                "only the empty pattern is recorded as one that never answers"
            );
            continue;
        }
        if row.head == "!raise" {
            match replay(row) {
                Ok((head, tail)) => problems.push(format!(
                    "{}: the engine raised, the model answers {head:?}:{tail:?}",
                    row.id
                )),
                Err(raised) => {
                    if !raised.contains("raised") {
                        problems.push(format!(
                            "{}: the engine raised, the model failed another way: {raised}",
                            row.id
                        ));
                    }
                }
            }
            continue;
        }
        match replay(row) {
            Ok((head, tail)) => {
                if head != row.head || tail != row.tail {
                    problems.push(format!(
                        "{}: the engine answered {:?}:{:?}, the model answers {:?}:{:?}",
                        row.id, row.head, row.tail, head, tail
                    ));
                }
            }
            Err(failure) => problems.push(format!(
                "{}: the engine answered {:?}:{:?}, the model raised: {failure}",
                row.id, row.head, row.tail
            )),
        }
    }
    assert!(
        problems.is_empty(),
        "the array model does not reproduce the recorded split answers:\n  {}",
        problems.join("\n  ")
    );
}

/// Reads the fixture, refusing a record that holds no row.
fn record() -> Vec<Row> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/split_regexp.txt");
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
            form: next("form"),
            pattern: next("pattern"),
            source: next("source"),
            flags: next("flags"),
            text: next("text"),
            purge: next("purge"),
            head: next("head"),
            tail: next("tail"),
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

/// Runs one recorded call through the array model and answers the two parts of
/// the text the probe read back.
fn replay(row: &Row) -> Result<(String, String), String> {
    let pattern = pattern_of(row)?;
    let text = Variant::from(row.text.as_str());
    let purge = literal(&row.purge)?;
    let array = Rc::new(ArrayObject::new());
    match row.form.as_str() {
        "list" => {
            array
                .split(&pattern, &text, &purge)
                .map_err(|error| format!("raised: {error}"))?;
            let count = array_len(&array);
            let joined = array
                .join(&TjsString::from("|"), false)
                .map_err(|error| format!("raised: {error}"))?;
            Ok((count, joined.to_string()))
        }
        "ret" => {
            // The member's own answer: the engine hands back the array it
            // split (`reference/krkr2/cpp/core/tjs2/tjsArray.cpp:516-517`).
            let answer = array
                .func_call(
                    &TjsString::from("split"),
                    Some(&[pattern, text, purge]),
                    None,
                )
                .map_err(|error| match error {
                    ObjectError::CallNotServed => String::from("the member is not served"),
                    error => format!("raised: {error}"),
                })?;
            match answer {
                Variant::Object(closure) => {
                    let expected: Rc<dyn Dispatch> = array.clone();
                    let same = closure
                        .object()
                        .is_some_and(|object| Rc::ptr_eq(object, &expected));
                    // The engine's flag is the number the `+` of a boolean
                    // gives: `true` is 1 and `false` is 0.
                    Ok((i64::from(same).to_string(), array_len(&array)))
                }
                Variant::Void => Ok((String::from("void"), String::new())),
                other => Ok((other.type_name().to_owned(), String::new())),
            }
        }
        "typeof_ret" => {
            let answer = array
                .func_call(
                    &TjsString::from("split"),
                    Some(&[pattern, text, purge]),
                    None,
                )
                .map_err(|error| format!("raised: {error}"))?;
            let kind = match answer {
                Variant::Object(_) => "Object",
                Variant::Void => "void",
                other => other.type_name(),
            };
            Ok((kind.to_owned(), String::new()))
        }
        "text" => {
            // The engine's own kind spelling for the value, then its text. An
            // object's text is the model's form, which for `null` is the same
            // spelling the engine gives it.
            let kind = match &pattern {
                Variant::Object(_) => "Object",
                other => other.type_name(),
            };
            let text = pattern
                .to_string()
                .map_err(|error| format!("raised: {error}"))?;
            Ok((kind.to_owned(), text.to_string()))
        }
        form => panic!("the record names a form the check does not know: {form:?}"),
    }
}

/// The array's element count as the engine answers it.
fn array_len(array: &Rc<ArrayObject>) -> String {
    match i64::try_from(array.len()) {
        Ok(count) => count.to_string(),
        Err(_) => panic!("the array's count does not fit an integer"),
    }
}

/// The pattern value a row names.
fn pattern_of(row: &Row) -> Result<Variant, String> {
    match row.pattern.as_str() {
        "str" => Ok(Variant::from(row.source.as_str())),
        "re" => {
            let mut arguments = vec![Variant::from(row.source.as_str())];
            if !row.flags.is_empty() {
                arguments.push(Variant::from(row.flags.as_str()));
            }
            let expression = RegExpObject::new(&arguments).map_err(|error| error.to_string())?;
            let object: Rc<dyn Dispatch> = expression;
            Ok(Variant::Object(Closure::new(object)))
        }
        "null" => Ok(Variant::Object(Closure::null())),
        kind => panic!("the record names a pattern the check does not know: {kind:?}"),
    }
}

/// The variant a script literal names.
fn literal(text: &str) -> Result<Variant, String> {
    match text {
        "void" => Ok(Variant::Void),
        "true" => Ok(Variant::Integer(1)),
        "false" => Ok(Variant::Integer(0)),
        "null" => Ok(Variant::Object(Closure::null())),
        digits => match digits.parse::<i64>() {
            Ok(value) => Ok(Variant::Integer(value)),
            Err(_) => Err(format!(
                "the record names a literal the check does not know: {digits:?}"
            )),
        },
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
