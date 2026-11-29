//! A script function stored on an object is called by the call that names it.
//!
//! A call that names a member looks the name up in the object's own member
//! table and invokes the value it reaches
//! (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1200-1231`). A native class's
//! instance is one such object: the class's non-static members are copied into
//! the instance's own table at construction
//! (`reference/krkr2/cpp/core/tjs2/tjsNative.cpp:344-370`), so the member a
//! script stores and the member a class declares are reached by the same rule,
//! and a function a script stores on a date, a generator, a pattern or a
//! container is code that call runs.
//!
//! Every case runs one text twice, inside one engine instance: once through the
//! engine's own VM, whose answers the assertions below record, and once through
//! the Rust executor (`Scripts.exec`), which is what a game's scenario scripts
//! run on. The second run has to answer what the first one does.
//!
//! # The free name a stored function reads
//!
//! A function body reads and writes a name that is not its own through the
//! caller's receiver, with the global object behind it
//! (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:188-320`: the frame's
//! `this`-proxy asks the receiver, and asks the global object only when the
//! receiver answers "no such member"). A date, a generator, a pattern and a
//! layer answer that for a name they do not hold, so their stored function's
//! `hits` is the global and it climbs 10, 20. A dictionary answers an absent
//! key with the empty value instead (`reference/krkr2/cpp/core/tjs2/tjsDictionary.cpp:732-745`),
//! which is an answer and not a miss, so the read stops there and the function
//! computes 0 + 10 on every call: the engine's own answers for a function
//! stored on a dictionary are 10 and 10. The call runs both times; what does
//! not climb is the global the free name would otherwise reach.
//!
//! The recorded answers, from the engine's own VM, are the `hits` pair each
//! case of [`INSTANCES`] carries, with `typeof d.foo` `"Object"` and
//! `d.foo === saved` 1 for every case.

mod common;

use common::{Env, vm_lock};
use tjs::TjsValue;

/// The class instances the cases store the function on: the name the case is
/// known by, the expression that builds the object, and the engine's own
/// answers for `hits` after the first and the second call.
///
/// A date, a random generator and a pattern are instances the class object
/// builds on the Rust side; a dictionary is the container whose own table is
/// consulted first. All four answer a member read from the instance's table.
const INSTANCES: &[(&str, &str, (i64, i64))] = &[
    ("date", "new Date()", (10, 20)),
    ("generator", "new Math.RandomGenerator()", (10, 20)),
    ("pattern", "new RegExp('ab')", (10, 20)),
    ("dictionary", "new Dictionary()", (10, 10)),
];

/// What the probes read after one run of the text.
struct Answers {
    /// `hits` after the first call.
    after_one: i64,
    /// `hits` after the second call.
    after_two: i64,
    /// `typeof d.foo`.
    kind: String,
    /// `d.foo === saved`.
    same: i64,
}

impl Answers {
    /// Asserts the answers the engine's own VM recorded for the text.
    ///
    /// `label` names the case and the executor the answers came from, so a
    /// failure says which of the two runs diverged.
    fn assert_recorded(&self, label: &str, after_two: i64) {
        // `reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1225-1229` — the value the
        // named member holds is called, so the function's own write reaches the
        // global it names.
        assert_eq!(self.after_one, 10, "{label}: hits after the first call");
        assert_eq!(
            self.after_two, after_two,
            "{label}: hits after the second call"
        );
        // `reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2600-2636` — a
        // function value is an object, and that is the kind `typeof` spells.
        assert_eq!(self.kind, "Object", "{label}: typeof d.foo");
        // `reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1266-1272` — a member read
        // answers the value the write stored (`:1416-1420`), so both sides are
        // one object.
        assert_eq!(self.same, 1, "{label}: d.foo === saved");
    }
}

/// The text a case runs: a function that writes a global, stored on the object
/// `object` names, read back, and called twice.
///
/// The text carries no quote and no line break, so [`executor_run`] can hand it
/// to `Scripts.exec` as the body of a double-quoted script literal.
fn stored_function_script(object: &str) -> String {
    format!(
        "var hits = 0; \
         var saved = function () {{ hits = hits + 10; }}; \
         var d = {object}; \
         d.foo = saved; \
         var same = (d.foo === saved); \
         var kind = typeof d.foo; \
         d.foo(); \
         var after_one = hits; \
         d.foo(); \
         var after_two = hits;"
    )
}

/// Runs `script` through the Rust executor.
///
/// `Scripts.exec` compiles and runs the text in the compatibility surface's own
/// scope (`reference/krkr2/cpp/core/base/ScriptMgnIntf.cpp:1385-1438`), which is
/// the executor a game's scenario scripts run on.
fn executor_run(env: &Env, script: &str) {
    env.run(&format!("Scripts.exec(\"{script}\");"));
}

/// The answers the probes left on the global object.
///
/// The engine reads them, so a value the Rust executor produced is one that
/// crossed the boundary rather than one read from its own store.
fn answers(env: &Env) -> Answers {
    Answers {
        after_one: env.eval_int("after_one"),
        after_two: env.eval_int("after_two"),
        same: env.eval_int("same"),
        kind: match env.eval_ok("kind") {
            TjsValue::String(text) => text,
            other => panic!("typeof d.foo answered {other:?}, expected a text"),
        },
    }
}

/// The text a case runs with the arguments probe: a function that takes a
/// number and answers twice it, stored on the object `object` names and called
/// twice with the same argument.
fn stored_function_arguments_script(object: &str) -> String {
    format!(
        "var d = {object}; \
         d.f = function (a) {{ return a * 2; }}; \
         var first = d.f(3); \
         var second = d.f(3);"
    )
}

/// The text a case runs with the counter on the receiver: the object holds the
/// name the stored function reads and writes, so each call's write lands on the
/// object the call was made on.
fn receiver_counter_script(object: &str) -> String {
    format!(
        "var d = {object}; \
         d.hits = 0; \
         var saved = function () {{ hits = hits + 10; }}; \
         d.foo = saved; \
         d.foo(); \
         var after_one = d.hits; \
         d.foo(); \
         var after_two = d.hits;"
    )
}

/// The counter pair a run of [`receiver_counter_script`] leaves.
fn receiver_counter_answers(env: &Env) -> (i64, i64) {
    (env.eval_int("after_one"), env.eval_int("after_two"))
}

/// The answers the arguments probe left on the global object.
fn argument_answers(env: &Env) -> (i64, i64) {
    (env.eval_int("first"), env.eval_int("second"))
}

/// The class instances answer a named call with the member they hold.
#[test]
fn a_function_stored_on_an_instance_is_called_by_the_member_call() {
    let _lock = vm_lock();
    let env = Env::new();
    for &(case, object, recorded) in INSTANCES {
        let script = stored_function_script(object);

        env.run_cpp(&script);
        answers(&env).assert_recorded(&format!("{case} (engine)"), recorded.1);

        executor_run(&env, &script);
        answers(&env).assert_recorded(&format!("{case} (executor)"), recorded.1);
    }
}

/// Both calls run the stored function, for every instance.
///
/// The counter is the receiver's own member, so the free name the body reads
/// and writes is the object's and each call's write lands there: a receiver
/// that answers its own members climbs 10, 20 on the engine
/// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:188-320`).
#[test]
fn a_function_stored_on_an_instance_runs_on_every_call() {
    let _lock = vm_lock();
    let env = Env::new();
    for &(case, object, _) in INSTANCES {
        let script = receiver_counter_script(object);

        env.run_cpp(&script);
        assert_eq!(
            receiver_counter_answers(&env),
            (10, 20),
            "{case} (engine): every call runs the stored function"
        );

        executor_run(&env, &script);
        assert_eq!(
            receiver_counter_answers(&env),
            (10, 20),
            "{case} (executor): every call runs the stored function"
        );
    }
}

/// A stored function's arguments and answer are the call's, on both calls.
#[test]
fn a_function_stored_on_an_instance_takes_its_arguments_twice() {
    let _lock = vm_lock();
    let env = Env::new();
    for &(case, object, _) in INSTANCES {
        let script = stored_function_arguments_script(object);

        env.run_cpp(&script);
        assert_eq!(
            argument_answers(&env),
            (6, 6),
            "{case}: the engine calls the stored function with its argument twice"
        );

        executor_run(&env, &script);
        assert_eq!(
            argument_answers(&env),
            (6, 6),
            "{case}: the executor calls the stored function with its argument twice"
        );
    }
}

/// An engine class's instance answers the same way: the member the script
/// stored is the member the call names, whichever executor runs the call.
#[test]
fn a_function_stored_on_a_layer_is_called_by_the_member_call() {
    let _lock = vm_lock();
    let env = Env::new();
    env.run_cpp("var win = new Window(); var layer = new Layer(win, null);");
    let script = stored_function_script("layer");

    env.run_cpp(&script);
    answers(&env).assert_recorded("layer (engine)", 20);

    executor_run(&env, &script);
    answers(&env).assert_recorded("layer (executor)", 20);

    let counter = receiver_counter_script("layer");
    env.run_cpp(&counter);
    assert_eq!(
        receiver_counter_answers(&env),
        (10, 20),
        "layer (engine): every call runs the stored function"
    );
    executor_run(&env, &counter);
    assert_eq!(
        receiver_counter_answers(&env),
        (10, 20),
        "layer (executor): every call runs the stored function"
    );
}
