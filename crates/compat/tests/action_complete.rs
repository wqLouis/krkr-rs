//! A function literal stored in an action dictionary keeps its null receiver
//! through the dictionary clone, so `incontextof` binds it to the action
//! target and the completion method runs on that target.
//!
//! The action conversion deep-copies the action dictionary
//! (`reference/krkr2/cpp/plugins/scriptsEx.cpp:813-868`), and each member is
//! copied as the variant it was read as (`scriptsEx.cpp:785-805`). A member
//! read returns the stored value unchanged
//! (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1233-1273`), so a function
//! literal stored without a receiver keeps its null context through the clone.
//! `Scripts.isNullContext` tests that receiver pointer
//! (`scriptsEx.cpp:496-500`); a null context is rebound with
//! `incontextof` (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1272-1277`),
//! and a call without a receiver of its own uses the caller's receiver
//! (`tjsInterCodeExec.cpp:2111-2116`).

mod common;

use common::{Env, link_plugin, vm_lock};

const SCRIPT: &str = r#"
var clonedNullContext = 0;

function getCompleteFunc(complete, target) {
    if (Scripts.isNullContext(complete)) {
        return (complete incontextof target);
    }
    return complete;
}

class ActionSequense {
    var propName;
    var complete = void;
    var errorMessage = "";
    function ActionSequense(name) {
        propName = name;
    }
    function doComplete(target) {
        if (target isvalid) {
            if (this.complete !== void) {
                try {
                    var f = getCompleteFunc(this.complete, target);
                    f();
                } catch (e) {
                    errorMessage = errorMessage + e.message;
                }
            }
        }
    }
}

class WaveOwner {
    var stoppedCount = 0;
    var stoppedBy = null;
    function WaveOwner() {}
    function _stop() {
        stoppedCount = stoppedCount + 1;
        stoppedBy = this;
    }
    function stop(time) {
        var raw = %[
            visvalue: %[
                handler: "MoveAction",
                value: 0,
                time: time,
                nofast: 1,
                complete: function() { this._stop(); }
            ]
        ];
        var converted = Scripts.clone(raw);
        clonedNullContext = Scripts.isNullContext(converted.visvalue.complete);
        var sequence = new ActionSequense("visvalue");
        sequence.complete = converted.visvalue.complete;
        sequence.doComplete(this);
        return sequence;
    }
}

var owner = new WaveOwner();
var sequence = owner.stop(1);
"#;

#[test]
fn a_cloned_action_complete_runs_on_its_target() {
    let _lock = vm_lock();
    let env = Env::new();
    link_plugin(env.engine(), "ScriptsEx.dll");
    env.run(SCRIPT);

    assert_eq!(
        env.eval_int("clonedNullContext"),
        1,
        "the dictionary clone keeps the function literal's null receiver"
    );
    assert_eq!(
        env.eval_int("owner.stoppedCount"),
        1,
        "the completion method runs on the action target"
    );
    assert_eq!(
        env.eval_int("owner.stoppedBy === owner"),
        1,
        "this._stop() reaches the action target as its receiver"
    );
    assert_eq!(
        env.eval_int("sequence.errorMessage == ''"),
        1,
        "the completion call raises nothing"
    );
}
