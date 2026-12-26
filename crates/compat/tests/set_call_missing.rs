//! `Scripts.setCallMissing` on a scope global that has the engine's global
//! object behind it as a fallback.
//!
//! A fresh scope global owns its members and wraps the engine's global object
//! as a fallback. Enabling the missing handler on the passed object must reach
//! that scope global, not only the fallback behind it.

mod common;

use std::rc::Rc;

use common::{Env, vm_lock};
use tjs::Variant;
use tjs::vm::runtime::bridge::{SharedGlobals, global_members};
use tjs::vm::runtime::engine as runtime_engine;

/// Runs `script` in a fresh scope whose global object has the engine's global
/// object as its fallback, and answers the value the script produced.
fn run_in(env: &Env, globals: &SharedGlobals, script: &str) -> Variant {
    let engine = Rc::new(env.engine().share());
    runtime_engine::run_with_members(engine, script, "set_call_missing", Rc::clone(globals))
        .unwrap_or_else(|failure| {
            panic!(
                "the script did not run: {} — {}\n{script}",
                failure.diagnostic(),
                failure.message()
            )
        })
}

/// The text a script value holds.
fn text(value: Variant) -> String {
    match value {
        Variant::String(text) => text.to_string(),
        other => panic!("the answer is not a text: {other:?}"),
    }
}

/// `Scripts.setCallMissing(global)` enables the handler on the scope global
/// itself, and an absent read, write and call each run it once.
///
/// Reference: `Scripts.setCallMissing` applies `TJS_CII_SET_MISSING` directly to
/// the passed object (`reference/krkr2/cpp/core/base/ScriptMgnIntf.cpp:1474-1496`);
/// an absent member read, write and named call each consult the `missing`
/// member once (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1276-1311`,
/// `reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1352-1375`,
/// `reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1200-1241`).
#[test]
fn set_call_missing_on_a_scope_global_runs_once_per_access() {
    let _lock = vm_lock();
    let env = Env::new();
    let globals = global_members();
    let answer = run_in(
        &env,
        &globals,
        r#"
global.hits = 0;
global.seen = '';
global.readValue = 0;
global.callCaught = 0;
function missing(set, name, value) {
    global.hits = global.hits + 1;
    global.seen = global.seen + (set ? 'set:' : 'get:') + name + ';';
    return true;
}
Scripts.setCallMissing(global);
global.readValue = global.absentRead;
global.absentWrite = 7;
try { global.absentCall(); } catch (e) { global.callCaught = 1; }
return global.hits + '|' + global.seen + '|' + global.callCaught;
"#,
    );
    assert_eq!(
        text(answer),
        "3|get:absentRead;set:absentWrite;get:absentCall;|1",
        "each absent access runs the scope global's handler exactly once"
    );
}

/// The handler's thrown value crosses an absent read, write and call
/// unchanged, and each access runs the handler once.
///
/// Reference: `Scripts.setCallMissing` enables the `missing` member on the
/// passed object (`reference/krkr2/cpp/core/base/ScriptMgnIntf.cpp:1474-1496`);
/// `CallGetMissing` and `CallSetMissing` let a throw from the handler escape
/// unchanged (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:413-490`), and the
/// read, write and named-call lookups invoke it once
/// (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1295-1302`,
/// `reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1366-1375`,
/// `reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1200-1241`).
#[test]
fn set_call_missing_on_a_scope_global_preserves_thrown_values() {
    let _lock = vm_lock();
    let env = Env::new();
    let globals = global_members();
    let answer = run_in(
        &env,
        &globals,
        r#"
global.hits = 0;
global.readValue = 0;
global.readResult = '';
global.writeResult = '';
global.callResult = '';
function missing(set, name, value) {
    global.hits = global.hits + 1;
    throw %[ marker: 'MissingMarker', flag: set, name: name ];
}
function describe(e) {
    if (typeof e.marker != 'undefined') return e.marker + ':' + e.flag + ':' + e.name;
    if (typeof e.message != 'undefined') return 'NOTTHROWN:' + e.message;
    return 'NOTTHROWN:' + typeof e;
}
Scripts.setCallMissing(global);
try { global.readValue = global.absentRead; } catch (e) { global.readResult = describe(e); }
try { global.absentWrite = 1; } catch (e) { global.writeResult = describe(e); }
try { global.absentCall(); } catch (e) { global.callResult = describe(e); }
return global.hits + '|' + global.readResult + '|' + global.writeResult + '|' + global.callResult;
"#,
    );
    assert_eq!(
        text(answer),
        "3|MissingMarker:0:absentRead|MissingMarker:1:absentWrite|MissingMarker:0:absentCall",
        "the thrown value reaches every catch unchanged, once per access"
    );
}
