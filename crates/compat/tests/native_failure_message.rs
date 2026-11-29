//! A native member's own failure reaches the script that called it.
//!
//! A native reports a failure by naming it — a storage that is not there, an
//! argument it cannot use — and the reference hands the caller that failure:
//! `tTJSVariantClosure::FuncCall` calls the object's own entry and lets the
//! exception it raises travel
//! (`reference/krkr2/cpp/core/tjs2/tjsVariant.h:219-231`). The caller
//! therefore reads the storage's or the native's own message
//! (`reference/krkr2/cpp/core/tjs2/tjsError.h:245-253`), never a summary of
//! it.
//!
//! The two executors answer one script the same way here: the compiled VM
//! reports what the native said, so the Rust executor must too. A call that
//! failed is not a value that cannot be called, and reporting it as one hides
//! the reason a game stopped.

mod common;

use std::sync::{Mutex, Once};

use common::{Env, vm_lock};

struct Capture;

static RECORDS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static LOGGER: Capture = Capture;

impl log::Log for Capture {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Warn
    }

    fn log(&self, record: &log::Record<'_>) {
        if let Ok(mut records) = RECORDS.lock() {
            records.push(format!("{}: {}", record.target(), record.args()));
        }
    }

    fn flush(&self) {}
}

/// Installs the capture once per test binary; the tests are serialized by
/// [`vm_lock`], so each one reads only what it wrote.
fn install_capture() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if log::set_logger(&LOGGER).is_ok() {
            log::set_max_level(log::LevelFilter::Warn);
        }
    });
}

fn drain() -> Vec<String> {
    match RECORDS.lock() {
        Ok(mut records) => std::mem::take(&mut *records),
        Err(_) => Vec::new(),
    }
}

/// The Rust executor's failure for `script`, as its own message.
fn rust_failure(env: &Env, script: &str) -> String {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        env.run_rust(script);
    }));
    match outcome {
        Ok(()) => "ok".to_string(),
        Err(payload) => payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_else(|| "<panic>".to_string()),
    }
}

/// A native's message reaches the script unchanged, in both executors.
///
/// Reference: the native raises its own failure
/// (`reference/krkr2/cpp/core/tjs2/tjsError.h:245-253`) and the caller's call
/// entry hands it back rather than replacing it
/// (`reference/krkr2/cpp/core/tjs2/tjsVariant.h:219-231`).
#[test]
fn a_failed_native_call_keeps_its_own_message() {
    let _lock = vm_lock();
    let env = Env::with_storage();

    for (case, script, expected) in [
        (
            "a storage that is not there",
            "Scripts.execStorage('nope.tjs');",
            "storage not found: nope.tjs",
        ),
        (
            "a constructor that refuses its arguments",
            "new Timer();",
            "constructor requires an action owner",
        ),
    ] {
        let rust = rust_failure(&env, script);
        assert!(
            rust.contains(expected),
            "{case}: the Rust executor answered {rust:?}, which does not name {expected:?}"
        );
        let compiled = env
            .engine()
            .exec_script_discard_cpp(script, "probe")
            .expect_err(&format!("{case}: the compiled VM must raise"));
        let compiled = compiled.to_string();
        assert!(
            compiled.contains(expected),
            "{case}: the compiled VM answered {compiled:?}"
        );
    }
}

/// A timer action that fails reports the native's message, not "not callable".
///
/// Reference: the timer invokes the constructor's action
/// (`reference/krkr2/cpp/core/utils/TimerIntf.cpp:156-171`); the action's own
/// call reports what the native it called reported, and the reference's call
/// entry hands that back unchanged
/// (`reference/krkr2/cpp/core/tjs2/tjsVariant.h:219-231`).
#[test]
fn a_timer_action_reports_the_message_of_the_native_it_called() {
    let _lock = vm_lock();
    install_capture();
    // A mounted storage is what lets the action reach a storage and fail to
    // find the script it names.
    let env = Env::with_storage();
    drain();
    env.run_rust(
        "var hits = 0; \
         function onTick(ev) { hits = hits + 1; Scripts.execStorage('nope.tjs'); } \
         var timer = new Timer(onTick, ''); \
         timer.interval = 10; \
         timer.enabled = true;",
    );
    env.poll_timer();
    let warnings = drain();
    let dispatch: Vec<&String> = warnings
        .iter()
        .filter(|line| line.contains("action dispatch failed"))
        .collect();
    assert_eq!(
        dispatch.len(),
        1,
        "the failed action must be reported once; captured {warnings:?}"
    );
    let reported = dispatch[0];
    assert!(
        reported.contains("storage not found: nope.tjs"),
        "the report names the native's failure; it said {reported:?}"
    );
    assert!(
        !reported.contains("Not a function or invalid method/property type"),
        "a call that failed is not a value that cannot be called: {reported:?}"
    );
    // The action ran before it failed, so the timer is still the script's own
    // to disarm — the reference never disables a timer for a delivery failure
    // (`reference/krkr2/cpp/core/utils/TimerIntf.cpp:156-171`).
    assert_eq!(env.eval_rust_int("hits"), 1, "the action ran");
    assert_eq!(
        env.eval_rust_int("timer.enabled"),
        1,
        "the timer stays enabled"
    );
}
