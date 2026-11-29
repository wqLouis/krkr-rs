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
    env.run_cpp(script);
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

/// An enabled timer that is invalidated before its deadline never acts.
///
/// reference/krkr2/cpp/core/utils/impl/TimerImpl.cpp:378-381 — `Invalidate`
/// removes the timer from the timer thread and cancels its events;
/// reference/krkr2/cpp/core/utils/TimerIntf.cpp:58-65 — the owner and action
/// are released and `Fire` returns while `Owner` is null.
const TIMER_INVALIDATED: &str = r#"
class Counter {
    var hits = 0;
    function Counter() {}
    function tick() { hits++; }
}
var counter = new Counter();
var timer = new Timer(counter.tick, "");
timer.interval = 10;
timer.enabled = true;
invalidate timer;
"#;

fn timer_poll_many(env: &Env) {
    for _ in 0..5 {
        env.poll_timer();
    }
}

#[test]
fn an_invalidated_timer_never_actions() {
    let _lock = vm_lock();
    assert_eq!(
        engine_hits(TIMER_INVALIDATED, timer_poll_many),
        0,
        "the engine's answer"
    );
    assert_eq!(
        rust_hits(TIMER_INVALIDATED, timer_poll_many),
        0,
        "the Rust executor's answer"
    );
}

/// A timer whose constructor value is not an object has no action owner, and
/// its native `onTimer` returns `TJS_S_OK` without invoking anything.
///
/// reference/krkr2/cpp/core/utils/TimerIntf.cpp:156-171 — the native
/// `onTimer` runs only `if(obj.Object)`.
const TIMER_WITHOUT_ACTION: &str = r#"
var hits = 0;
var timer = new Timer(42, "");
timer.onTimer();
"#;

#[test]
fn a_timer_without_an_action_is_a_silent_no_op() {
    let _lock = vm_lock();
    {
        let env = Env::new();
        env.run_cpp(TIMER_WITHOUT_ACTION);
        assert_eq!(env.eval_int("hits"), 0, "the engine's answer");
    }
    let env = Env::with_storage();
    let path = env
        .game_dir()
        .expect("a mounted game directory")
        .join("no_action.tjs");
    std::fs::write(&path, TIMER_WITHOUT_ACTION).expect("write the case script");
    env.run_rust_storage("no_action.tjs");
    assert_eq!(env.eval_rust_int("hits"), 0, "the Rust executor's answer");
}

/// An invalidated async trigger drops its pending fire and action.
///
/// reference/krkr2/cpp/core/base/EventIntf.cpp:1032-1039 — `Invalidate`
/// cancels the source events and releases `Owner` / `ActionOwner`.
const ASYNC_TRIGGER_INVALIDATED: &str = r#"
class Counter {
    var hits = 0;
    function Counter() {}
    function tick(ev) { hits++; }
}
var counter = new Counter();
var trigger = new AsyncTrigger(counter.tick, "");
trigger.trigger();
invalidate trigger;
"#;

#[test]
fn an_invalidated_async_trigger_never_actions() {
    let _lock = vm_lock();
    assert_eq!(
        engine_hits(ASYNC_TRIGGER_INVALIDATED, async_poll),
        0,
        "the engine's answer"
    );
    assert_eq!(
        rust_hits(ASYNC_TRIGGER_INVALIDATED, async_poll),
        0,
        "the Rust executor's answer"
    );
}

/// A sound buffer whose action owner was invalidated dispatches nothing.
///
/// reference/krkr2/cpp/core/sound/WaveIntf.cpp:1195-1208 — the native
/// `onStatusChanged` runs `actionOwner.action(event)` only inside
/// `if(obj.Object)` and never inspects the `FuncCall` result
/// (`reference/krkr2/cpp/core/base/EventIntf.h:227-234`), so a released or
/// invalid owner is a silent no-op.
const SOUND_WITHOUT_ACTION: &str = r#"
var hits = 0;
class Listener {
    function Listener() {}
    function action(ev) { hits++; }
}
var listener = new Listener();
var sound = new WaveSoundBuffer(listener);
invalidate listener;
sound.onStatusChanged("play");
"#;

#[test]
fn an_invalidated_sound_action_is_a_silent_no_op() {
    let _lock = vm_lock();
    {
        let env = Env::new();
        env.run_cpp(SOUND_WITHOUT_ACTION);
        assert_eq!(env.eval_int("hits"), 0, "the engine's answer");
    }
    let env = Env::with_storage();
    let path = env
        .game_dir()
        .expect("a mounted game directory")
        .join("sound_no_action.tjs");
    std::fs::write(&path, SOUND_WITHOUT_ACTION).expect("write the case script");
    env.run_rust_storage("sound_no_action.tjs");
    assert_eq!(env.eval_rust_int("hits"), 0, "the Rust executor's answer");
}
