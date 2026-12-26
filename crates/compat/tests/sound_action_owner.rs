//! `WaveSoundBuffer` action-owner dispatch from the constructor's first
//! argument.
//!
//! The constructor stores its first argument as `ActionOwner`
//! (`reference/krkr2/cpp/core/sound/SoundBufferBaseIntf.cpp:44-45`), and the
//! native `onStatusChanged`/`onFadeCompleted`/`onLabel` members invoke
//! `actionOwner.action(event)` with the event dictionary built by
//! `TVP_ACTION_INVOKE_*` (`reference/krkr2/cpp/core/sound/WaveIntf.cpp:1195-1241`,
//! `reference/krkr2/cpp/core/base/EventIntf.h:208-234`).
//!
//! The call's result is discarded. An owner without an `action` member is
//! therefore an ordinary no-op: `tTJSCustomObject::FuncCall` returns
//! `TJS_E_MEMBERNOTFOUND` without raising
//! (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1200-1226`), and
//! `TVP_ACTION_INVOKE_END` ignores that return
//! (`reference/krkr2/cpp/core/base/EventIntf.h:225-234`).

mod common;

use std::cell::RefCell;
use std::sync::OnceLock;

use common::{Env, vm_lock};
use tjs::TjsValue;

thread_local! {
    static CAPTURED_LOGS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// A `log` sink that records every record on the calling thread.
struct CaptureLogger;

impl log::Log for CaptureLogger {
    fn enabled(&self, _metadata: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        CAPTURED_LOGS.with(|logs| {
            logs.borrow_mut()
                .push(format!("{} {}", record.level(), record.args()));
        });
    }

    fn flush(&self) {}
}

/// Install the capturing sink once per test binary, clear this thread's
/// buffer, run `f`, and return its result plus the thread's log lines.
fn capture_logs<R>(f: impl FnOnce() -> R) -> (R, Vec<String>) {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let _ = log::set_boxed_logger(Box::new(CaptureLogger));
        log::set_max_level(log::LevelFilter::Debug);
    });
    CAPTURED_LOGS.with(|logs| logs.borrow_mut().clear());
    let result = f();
    let logs = CAPTURED_LOGS.with(|logs| logs.borrow().clone());
    (result, logs)
}

/// Evaluate a string expression in the same shared globals the Rust tests run
/// their scripts in.
fn eval_str(env: &Env, expression: &str) -> String {
    match env.eval(expression) {
        Ok(TjsValue::String(value)) => value,
        Ok(other) => panic!("{expression:?} returned {other:?}, expected a string"),
        Err(error) => panic!("eval {expression:?} failed: {error}"),
    }
}

/// A script owner's `action(event)` receives all three sound events.
///
/// Reference: `TVP_ACTION_INVOKE_BEGIN` creates the dictionary and the three
/// natives call `actionOwner.action(event)`
/// (`reference/krkr2/cpp/core/sound/WaveIntf.cpp:1195-1241`,
/// `reference/krkr2/cpp/core/base/EventIntf.h:208-234`); the event dictionary
/// carries `type`, `target` and the event's own `status`/`name` member
/// (`reference/krkr2/cpp/core/base/EventIntf.cpp:709-736`). The constructor
/// stores `param[0]` and a subclass reaches it through `super`.
#[test]
fn action_owner_receives_status_label_and_fade_events() {
    let _lock = vm_lock();
    let env = Env::new();
    env.run_rust(
        "var status = ''; var label = ''; var fades = 0; var targets = 0; \
         class Listener { \
             var seen = []; \
             function Listener() {} \
             function action(ev) { \
                 seen.add(ev.type); \
                 if (ev.type == 'onStatusChanged') status = ev.status; \
                 if (ev.type == 'onLabel') label = ev.name; \
                 if (ev.type == 'onFadeCompleted') fades = fades + 1; \
                 if (ev.target === buffer) targets = targets + 1; \
             } \
         } \
         class Buffer extends WaveSoundBuffer { \
             function Buffer(owner) { super.WaveSoundBuffer(owner); } \
             function onStatusChanged(value) { super.onStatusChanged(value); } \
             function onLabel(value) { super.onLabel(value); } \
             function onFadeCompleted() { super.onFadeCompleted(); } \
         } \
         var listener = new Listener(); \
         var buffer = new Buffer(listener); \
         buffer.onStatusChanged('play'); \
         buffer.onLabel('mid'); \
         buffer.onFadeCompleted();",
    );
    assert_eq!(
        env.eval_rust_int("listener.seen.count"),
        3,
        "the action owner receives each sound event once"
    );
    assert_eq!(
        eval_str(&env, "listener.seen[0]"),
        "onStatusChanged",
        "onStatusChanged reaches the owner's action"
    );
    assert_eq!(
        eval_str(&env, "listener.seen[1]"),
        "onLabel",
        "onLabel reaches the owner's action"
    );
    assert_eq!(
        eval_str(&env, "listener.seen[2]"),
        "onFadeCompleted",
        "onFadeCompleted reaches the owner's action"
    );
    assert_eq!(eval_str(&env, "status"), "play", "the event carries status");
    assert_eq!(eval_str(&env, "label"), "mid", "the event carries name");
    assert_eq!(env.eval_rust_int("fades"), 1, "the fade event arrived");
    assert_eq!(
        env.eval_rust_int("targets"),
        3,
        "every event targets the buffer object"
    );
}

/// An action owner without `action` is a silent no-op, not a warning.
///
/// Reference: `TVP_ACTION_INVOKE_END` calls `FuncCall` and discards its
/// result (`reference/krkr2/cpp/core/base/EventIntf.h:225-234`); a missing
/// member returns `TJS_E_MEMBERNOTFOUND` without raising
/// (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1200-1226`). A sound owner
/// that relies on overriding the event members, passing its `this` to
/// `WaveSoundBuffer` without defining `action`, must dispatch those events
/// without reporting a failure.
#[test]
fn missing_action_member_is_not_reported() {
    let _lock = vm_lock();
    let env = Env::new();
    let (_, logs) = capture_logs(|| {
        env.run_rust(
            "class Owner { function Owner() {} } \
             class Buffer extends WaveSoundBuffer { \
                 function Buffer(owner) { super.WaveSoundBuffer(owner); } \
                 function onStatusChanged(value) { super.onStatusChanged(value); } \
                 function onLabel(value) { super.onLabel(value); } \
                 function onFadeCompleted() { super.onFadeCompleted(); } \
             } \
             var buffer = new Buffer(new Owner()); \
             buffer.onStatusChanged('play'); \
             buffer.onLabel('mid'); \
             buffer.onFadeCompleted();",
        );
    });
    let reported: Vec<&String> = logs
        .iter()
        .filter(|line| line.contains("compat.sound") || line.contains("action dispatch failed"))
        .collect();
    assert!(
        reported.is_empty(),
        "a missing action member is an ignored FuncCall result, not a warning: {reported:?}"
    );
}
