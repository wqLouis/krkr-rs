//! The `Timer` action a **Rust-executed** script hands over.
//!
//! A game's storages run through the Rust executor, so the values its own
//! scripts hand to a native cross the object model twice: the function the
//! script names is a Rust object, published to the engine as a value the
//! engine can hold, and the engine's timer later calls it back. Every test
//! here drives that direction: the compiled VM accepts the same scripts
//! (`timer_behavior.rs` pins that side), so a failure here is the crossing,
//! not the timer.
//!
//! Reference: `new Timer(actionOwner[, actionName])` stores the owner and the
//! name (`reference/cpp/core/utils/TimerIntf.cpp:48-51`), and the native
//! `onTimer` invokes it — `owner.<name>(event)`, or `owner(event)` when the
//! name is empty (`TimerIntf.cpp:156-171`, `EventIntf.h:231-234`). The action
//! therefore runs **on the object the constructor was given**, with that
//! object as its `this`.

mod common;

use common::{Env, vm_lock};

/// `new Timer(fn, "")` from a Rust-executed script runs `fn` on every fire.
///
/// Reference: an empty action name is a default call of the owner itself —
/// `FuncCall(0, nullptr, ...)` (`TimerIntf.cpp:165`) — so the function is
/// invoked with the event dictionary as its only argument.
#[test]
fn a_rust_script_function_action_runs_when_the_timer_fires() {
    let _lock = vm_lock();
    let env = Env::new();
    env.run_rust(
        "var hits = 0; \
         function onTick(ev) { hits = hits + 1; } \
         var timer = new Timer(onTick, ''); \
         timer.interval = 10; \
         timer.enabled = true;",
    );
    env.poll_timer();
    assert_eq!(
        env.eval_rust_int("hits"),
        1,
        "the timer's action must run when the timer fires"
    );
    // The reference's dispatch never disables a timer because its action ran
    // or failed (`TimerIntf.cpp:169`).
    assert_eq!(
        env.eval_rust_int("timer.enabled"),
        1,
        "the timer stays enabled across a fire"
    );
}

/// A script class method handed to the timer keeps its instance as `this`.
///
/// Reference: the constructor keeps the action **value** the script passed
/// (`param[0]->AsObjectClosure()`, `TimerIntf.cpp:51`), and a method of an
/// instance carries that instance as its `ObjThis` (`tjsFunction.cpp`
/// `tTJSCustomObject::PropGet` returns the closure of the member with its
/// owner as `ObjThis`), so `owner.<member>` reached through the timer runs on
/// the instance the method belongs to. `TimerIntf.cpp:161-168` passes no
/// receiver of its own, so the closure's own is what the call uses.
///
/// This is the shape the game's own scene manager uses: its
/// `_sceneChangeTimer` is `new Timer(onWaitSceneChange, "")`, and the action
/// reads `_sceneObj` — a member of the object it belongs to.
#[test]
fn a_rust_script_method_action_runs_on_its_instance() {
    let _lock = vm_lock();
    let env = Env::new();
    env.run_rust(
        "class Holder { \
             var _count = 0; \
             var _timer; \
             function Holder() { \
                 _timer = new Timer(onTick, ''); \
                 _timer.interval = 10; \
                 _timer.enabled = true; \
             } \
             function onTick(ev) { _count = _count + 1; } \
         } \
         var holder = new Holder();",
    );
    env.poll_timer();
    assert_eq!(
        env.eval_rust_int("holder._count"),
        1,
        "the action runs with the object that holds it as its `this`"
    );
}

/// A named action member on a script object runs when the timer fires.
///
/// Reference: a non-empty action name is a member call on the owner —
/// `owner.<name>(event)` (`TimerIntf.cpp:156-171`), defaulting to
/// `TVPActionName == "action"` (`EventIntf.cpp:740`).
#[test]
fn a_rust_script_named_action_runs_when_the_timer_fires() {
    let _lock = vm_lock();
    let env = Env::new();
    env.run_rust(
        "class Owner { \
             var hits = 0; \
             function Owner() {} \
             function fire(ev) { hits = hits + 1; } \
         } \
         var owner = new Owner(); \
         var timer = new Timer(owner, 'fire'); \
         timer.interval = 10; \
         timer.enabled = true;",
    );
    env.poll_timer();
    assert_eq!(
        env.eval_rust_int("owner.hits"),
        1,
        "the named action member runs"
    );
}
