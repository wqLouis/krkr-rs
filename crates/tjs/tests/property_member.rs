//! A member whose value is a property object takes the write: the property's
//! setter runs and the member keeps the object.
//!
//! The name such a member is filed under does not matter to the rule. A name a
//! class the engine publishes stands for — `Math`, `Date`, `Array` — is a member
//! of the global scope all the same, and the write that finds the property the
//! member holds hands the write to it instead of writing over it. The write
//! spells itself three ways in this scope and the engine answers each one, so
//! each is pinned below: `this.<name>`, the bare name, and a `var` declaration.
//!
//! Every expectation is the engine's own. The recorded answer above each
//! assertion was taken from the engine itself, one `exec_script_cpp` per text,
//! with the text this file runs, and the test asks the engine again on every
//! run, so the record cannot drift from the oracle it came from.
//!
//! reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1585-1657 — a write finds the member
//! it names (making it when the flags ask for that, which leaves a member that
//! is already there alone) and then hands the write to the member's value when
//! that value is an object, so a property object's setter runs and the member
//! keeps the object. The shipped copy the engine is built from is
//! `crates/tjs/cpp/tjs2/tjsObject.cpp:1585-1657`.

use std::rc::Rc;
use std::sync::{Mutex, MutexGuard};

use tjs::Tjs2Engine;
use tjs::TjsValue;
use tjs::vm::runtime::bridge::global_members;
use tjs::vm::runtime::engine::run_with_members;
use tjs::vm::runtime::variant::Variant;

/// The C++ TJS2 VM is single-threaded; serialize the tests.
static VM_LOCK: Mutex<()> = Mutex::new(());

fn vm_lock() -> MutexGuard<'static, ()> {
    VM_LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// The text the Rust executor answers `script` with.
fn answer(script: &str) -> String {
    let engine = Rc::new(Tjs2Engine::new().expect("the engine starts"));
    match run_with_members(
        Rc::clone(&engine),
        script,
        "property_member",
        global_members(),
    ) {
        Ok(Variant::String(text)) => text.to_string(),
        Ok(other) => panic!("the answer is not a text: {other:?}\n{script}"),
        Err(failure) => panic!(
            "the script did not run: {} — {}\n{script}",
            failure.diagnostic(),
            failure.message()
        ),
    }
}

/// The text the engine answers `script` with.
fn engine_answer(script: &str) -> String {
    let engine = Tjs2Engine::new().expect("the engine starts");
    match engine.exec_script_cpp(script, "property_member") {
        Ok(TjsValue::String(text)) => text,
        Ok(other) => panic!("the engine answered {other:?}\n{script}"),
        Err(error) => panic!("the engine did not run the script: {error:?}\n{script}"),
    }
}

/// A property the script leaves in the global scope: its getter answers the log
/// the setter writes, so the log says whether the setter ran and a read says
/// whether the member still holds the property.
const HOLDER: &str = r#"
var log = "";
property Math {
    getter { return "getter:" + log; }
    setter(v) { log = log + "set" + v; }
}
"#;

/// A write to the member the name `Math` stands for hands the write to the
/// property that member holds: both writes run the setter, and the member still
/// holds the property afterwards.
///
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1608-1611 — the member-ensuring
/// spelling finds the member that is already there and does not replace it;
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1639-1657 — the write is then
/// handed to the member's value, which is the property object, so its setter
/// runs and the member keeps it. The engine answers this script
/// `set5set6|getter:set5set6`.
#[test]
fn a_member_holding_a_property_takes_an_ensuring_write() {
    let _lock = vm_lock();
    let script = format!("{HOLDER}this.Math = 5;\nthis.Math = 6;\nreturn log + \"|\" + Math;\n");
    assert_eq!(engine_answer(&script), "set5set6|getter:set5set6");
    assert_eq!(answer(&script), "set5set6|getter:set5set6");
}

/// A name a published class stands for is a member of the scope even when the
/// script has written nothing of that name yet, so a write without the
/// member-ensuring spelling makes the member here instead of reaching the class
/// the name stands for.
///
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1585-1657 — the write finds the
/// member the name already is, and the class object it holds does not take a
/// null-name write, so the value lands on the member. The engine answers this
/// script `Integer`.
#[test]
fn a_published_name_a_script_writes_becomes_its_own_member() {
    let _lock = vm_lock();
    let script = r#"
var log = "";
Math = 5;
return typeof Math;
"#;
    assert_eq!(engine_answer(script), "Integer");
    assert_eq!(answer(script), "Integer");
}

/// The bare name reaches the same property, and a `var` declaration does not:
/// the engine's `var` spelling writes over the member instead of going through
/// it, so the setter never runs and the member is the value the declaration gave
/// it.
///
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1639-1657 — the delegation is
/// skipped for the spelling that ignores properties, which is the one a
/// declaration is written with. The engine answers the two scripts
/// `set5|getter:set5` and `|5`.
#[test]
fn the_other_write_spellings_answer_what_the_engine_answers() {
    let _lock = vm_lock();
    let bare = format!("{HOLDER}Math = 5;\nreturn log + \"|\" + Math;\n");
    assert_eq!(engine_answer(&bare), "set5|getter:set5");
    assert_eq!(answer(&bare), "set5|getter:set5");

    let declared = format!("{HOLDER}var Math = 5;\nreturn log + \"|\" + Math;\n");
    assert_eq!(engine_answer(&declared), "|5");
    assert_eq!(answer(&declared), "|5");
}
