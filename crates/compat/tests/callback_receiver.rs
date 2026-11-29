//! A callback invoked later keeps the receiver its method was bound to.
//!
//! A closure is an object and a receiver (`reference/krkr2/cpp/core/tjs2/tjsVariant.h:179-199`).
//! The timer, continuous-handler and async-trigger paths all store a script
//! value and invoke it later, so the receiver must travel with the value. Each
//! case records the engine's answer first and requires the Rust executor to
//! answer the same.

mod common;

use common::{Env, vm_lock};

/// A timer action bound to an instance method increments the instance's member.
const TIMER: &str = r#"
class Counter {
    var hits = 0;
    function Counter() {}
    function tick() { hits++; }
}
var counter = new Counter();
var timer = new Timer(counter.tick, "");
timer.onTimer();
"#;

/// A continuous handler bound to an instance method increments its member.
const CONTINUOUS: &str = r#"
class Counter {
    var hits = 0;
    function Counter() {}
    function tick(now) { hits++; }
}
var counter = new Counter();
System.addContinuousHandler(counter.tick);
"#;

/// An async-trigger action bound to an instance method increments its member.
const ASYNC_TRIGGER: &str = r#"
class Counter {
    var hits = 0;
    function Counter() {}
    function tick(ev) { hits++; }
}
var counter = new Counter();
var trigger = new AsyncTrigger(counter.tick, "");
trigger.trigger();
"#;

fn engine_hits(script: &str, poll: fn(&Env)) -> i64 {
    let env = Env::new();
    env.run(script);
    poll(&env);
    env.eval_int("counter.hits")
}

fn rust_hits(script: &str, poll: fn(&Env)) -> i64 {
    let env = Env::with_storage();
    let path = env
        .game_dir()
        .expect("a mounted game directory")
        .join("case.tjs");
    std::fs::write(&path, script).expect("write the case script");
    env.run_rust_storage("case.tjs");
    poll(&env);
    env.eval_rust_int("counter.hits")
}

fn timer_poll(_env: &Env) {}

fn continuous_poll(env: &Env) {
    env.advance_clock(16.0);
    env.poll_continuous();
}

fn async_poll(env: &Env) {
    env.poll_async();
}

/// reference/krkr2/cpp/core/utils/TimerIntf.cpp:156-171 — the timer invokes
/// the constructor's action owner; the owner is the bound method's receiver.
#[test]
fn a_timer_action_keeps_its_receiver() {
    let _lock = vm_lock();
    assert_eq!(engine_hits(TIMER, timer_poll), 1, "the engine's answer");
    assert_eq!(
        rust_hits(TIMER, timer_poll),
        1,
        "the Rust executor's answer"
    );
}

/// reference/krkr2/cpp/core/environ/impl/SystemControl.cpp — the continuous
/// handler is delivered as the retained closure, with its own receiver.
#[test]
fn a_continuous_handler_keeps_its_receiver() {
    let _lock = vm_lock();
    assert_eq!(
        engine_hits(CONTINUOUS, continuous_poll),
        1,
        "the engine's answer"
    );
    assert_eq!(
        rust_hits(CONTINUOUS, continuous_poll),
        1,
        "the Rust executor's answer"
    );
}

/// reference/krkr2/cpp/core/base/EventIntf.cpp:1132-1147 — the trigger
/// invokes the retained action with the receiver it was constructed with.
#[test]
fn an_async_trigger_action_keeps_its_receiver() {
    let _lock = vm_lock();
    assert_eq!(
        engine_hits(ASYNC_TRIGGER, async_poll),
        1,
        "the engine's answer"
    );
    assert_eq!(
        rust_hits(ASYNC_TRIGGER, async_poll),
        1,
        "the Rust executor's answer"
    );
}
