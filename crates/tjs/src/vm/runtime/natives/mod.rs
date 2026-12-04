//! The built-in classes' rules.
//!
//! Each module here is a table of what the class publishes and the function
//! behind each entry, not a class object: the object itself — its statics, its
//! construction, its class name — belongs to the layer that registers classes,
//! which is [`registry`]. What is here is the part a script's answer depends
//! on, and every answer is recorded from the engine before it is written.
//!
//! [`string`] is the same table for the two values that are not objects: the
//! engine registers no class for a text or a byte string, and the two of them
//! answer a call from their own surface.

pub mod config;
pub mod date;
pub mod date_parse;
pub mod exception;
pub mod math;
pub mod random;
pub mod regexp;
pub mod registry;
pub mod seam;
pub mod string;

use crate::vm::runtime::object::ObjectError;
use crate::vm::runtime::string::TjsString;
use crate::vm::runtime::variant::{Variant, VariantError, conversion_message};

/// The 32-bit integer a value names when it is read as an index or a count.
///
/// The engine reads these through a 32-bit integer, so a converted value
/// outside that width wraps to its low 32 bits and not-a-number reads as zero.
pub(crate) fn index_of(value: &Variant) -> Result<i64, VariantError> {
    Ok(i64::from(value.to_integer()? as i32))
}

/// The surface error a refused native conversion raises.
///
/// The message quotes the operand the conversion was asked of, which the failure
/// itself names.
pub(crate) fn conversion_error(error: VariantError) -> ObjectError {
    let message = match error {
        VariantError::Convert { to, value } => {
            TjsString::from(conversion_message(&value.to_string(), to))
        }
        VariantError::IntegerOutOfRange => TjsString::from("The integer result is out of range"),
        VariantError::DivideByZero => TjsString::from("Division by zero"),
    };
    ObjectError::Engine(message)
}

#[cfg(test)]
mod tests {
    //! Native refusals reach the script with the engine's own message.
    //!
    //! The array range checks are at
    //! `reference/krkr2/cpp/core/tjs2/tjsArray.cpp:793-840` and
    //! `reference/krkr2/cpp/core/tjs2/tjsArray.cpp:1506-1529`; `Array.pack`
    //! performs its work only for a requested result at
    //! `reference/krkr2/cpp/core/tjs2/tjsArray.cpp:981-988`; the conversion text
    //! is at `reference/krkr2/cpp/core/tjs2/tjsVariant.h:862-948` and
    //! `reference/krkr2/cpp/core/tjs2/tjsError.h:250-253`; `Math.max` reads each
    //! argument as a real at `reference/krkr2/cpp/core/tjs2/tjsMath.cpp:238-245`;
    //! a pattern compilation failure is raised at
    //! `reference/krkr2/cpp/core/tjs2/tjsRegExp.cpp:627-654`; the date instance
    //! check and parser refusal are at
    //! `reference/krkr2/cpp/core/tjs2/tjsDate.cpp:334-341` and
    //! `reference/krkr2/cpp/core/tjs2/tjsDateParser.cpp:59-70`; a non-bit format
    //! character is refused at
    //! `reference/krkr2/cpp/core/tjs2/tjsOctPack.cpp:130-165`.

    use crate::vm::runtime::test_support::vm_lock;
    use crate::{Tjs2Engine, TjsValue};

    /// Compares both executors with the compiled engine's live answer.
    fn compare_script_answer(name: &str, script: &str) -> Result<TjsValue, String> {
        let engine = Tjs2Engine::new().expect("the compiled engine starts");
        let compiled = engine
            .exec_script_cpp(script, name)
            .map_err(|error| error.to_string());
        drop(engine);

        let engine = Tjs2Engine::new().expect("the Rust engine starts");
        let rust = engine
            .exec_script(script, name)
            .map_err(|error| error.to_string());
        assert_eq!(rust, compiled, "{name}: the Rust executor's live answer");
        compiled
    }

    /// Compares both executors and requires the script's catch to produce a
    /// message.
    fn assert_script_answer(name: &str, script: &str) {
        match compare_script_answer(name, script) {
            Ok(TjsValue::String(_)) => {}
            other => panic!("{name}: the script did not report a message: {other:?}"),
        }
    }

    /// Compares a successful control's actual result with the compiled engine.
    fn assert_script_succeeds(name: &str, script: &str) {
        match compare_script_answer(name, script) {
            Ok(_) => {}
            Err(error) => panic!("{name}: the valid control raised: {error}"),
        }
    }

    #[test]
    fn native_refusals_match_engine() {
        let _lock = vm_lock();
        for (name, body) in [
            (
                "erase past the end",
                "var a = new Array(); a[0] = 1; a.erase(9);",
            ),
            (
                "erase before the start",
                "var a = new Array(); a[0] = 1; a.erase(-9);",
            ),
            (
                "erase an octet index",
                "var a = new Array(); a[0] = 1; a.erase(<%01%>);",
            ),
            (
                "insert past the end",
                "var a = new Array(); a[0] = 1; a.insert(9, 'x');",
            ),
            (
                "insert before the start",
                "var a = new Array(); a[0] = 1; a.insert(-9, 'x');",
            ),
            (
                "insert an octet index",
                "var a = new Array(); a[0] = 1; a.insert(<%00%>, 2);",
            ),
            (
                "math maximum with an octet",
                "global.mathMaximum = Math.max(<%01%>, 1);",
            ),
            (
                "regular expression with an unmatched parenthesis",
                "new RegExp('(');",
            ),
            ("date parse on the class", "Date.parse('2000/01/02');"),
            ("date getter on the class", "Date.getTime();"),
            ("date setter on the class", "Date.setYear(2000);"),
            (
                "date parse on an instance",
                "var d = new Date(0); d.parse('2000/01/02');",
            ),
            (
                "pack a non-bit character",
                "var a = new Array(); a[0] = 65; global.packed = a.pack('b');",
            ),
            (
                "pack an unknown template character",
                "var a = new Array(); a[0] = 1; global.packed = a.pack('q');",
            ),
            (
                "pack an unknown hex character",
                "var a = new Array(); a[0] = 'g'; global.packed = a.pack('h');",
            ),
        ] {
            let script = format!("try {{ {body} }} catch (e) {{ return e.message; }}");
            assert_script_answer(name, &script);
        }

        for (name, body) in [
            (
                "erase a valid index",
                "var a = new Array(); a[0] = 1; a[1] = 2; return a.erase(1);",
            ),
            (
                "erase a valid index leaves the tail",
                "var a = new Array(); a[0] = 1; a[1] = 2; a.erase(1); return a.count + ':' + a[1];",
            ),
            (
                "insert a valid index",
                "var a = new Array(); a[0] = 1; a[1] = 2; return a.insert(1, 'x');",
            ),
            (
                "insert a valid index moves the tail",
                "var a = new Array(); a[0] = 1; a[1] = 2; a.insert(1, 'x'); return a.count + ':' + a[1];",
            ),
        ] {
            assert_script_succeeds(name, body);
        }
    }
}
