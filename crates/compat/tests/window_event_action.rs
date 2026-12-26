//! Regression tests for the native `Window` and `Layer` event actions.
//!
//! A script subclass of `Window` overrides `action`; the native event
//! methods must dispatch to that subclass receiver, not to the native base
//! object. A `Layer` constructed with that window keeps it as its action
//! owner, and its native event methods forward to the owner with the layer as
//! the event target.

mod common;

use common::{Env, vm_lock};
use platform::{InputEvent, MouseButton, PlatformEvent};

fn run_script(env: &Env, compiled: bool, script: &str) {
    if compiled {
        env.run(script);
    } else {
        env.run_rust(script);
    }
}

fn read_int(env: &Env, compiled: bool, expression: &str) -> i64 {
    if compiled {
        env.eval_int(expression)
    } else {
        env.eval_rust_int(expression)
    }
}

/// A script subclass of `Window` receives the native window event handlers'
/// action on the subclass object, with the event dictionary naming that
/// receiver as the target.
///
/// reference/cpp/core/visual/WindowIntf.cpp:938-974 — `onResize`/`onClick`
/// build the event behind `TVP_ACTION_INVOKE_BEGIN(..., objthis)` and call
/// `TVP_ACTION_INVOKE_END(tTJSVariantClosure(objthis, objthis))`.
/// reference/cpp/core/visual/WindowIntf.cpp:997-1035 — `onMouseDown`,
/// `onMouseUp` and `onMouseMove` do the same with their positional members.
/// reference/cpp/core/visual/WindowIntf.cpp:1215-1238 — `onActivate` uses the
/// same receiver.
/// reference/cpp/core/base/EventIntf.h:208-238 — the macro checks the minimum
/// argument count, fills the event dictionary and invokes `action` on the
/// closure's object.
#[test]
fn window_subclass_action_receives_native_window_events() {
    let _lock = vm_lock();
    for compiled in [true, false] {
        let env = Env::new();
        run_script(
            &env,
            compiled,
            r#"
            class SubWindow extends Window {
                var calls = 0;
                var selfTargets = 0;
                var lastType = "";
                var lastX = -1;
                var lastY = -1;
                var lastButton = -1;
                var lastShift = -1;
                function SubWindow() { super.Window(); }
                function action(ev) {
                    calls = calls + 1;
                    lastType = "" + ev.type;
                    if (ev.target === this) selfTargets = selfTargets + 1;
                    if (ev.type === "onMouseDown") {
                        lastX = ev.x;
                        lastY = ev.y;
                        lastButton = ev.button;
                        lastShift = ev.shift;
                    }
                }
            }
            var w = new SubWindow();
            w.setSize(320, 240);
            w.onMouseMove(1, 2, 3);
            w.onMouseDown(4, 5, 0, 8);
            w.onMouseUp(6, 7, 0, 8);
            w.onClick(8, 9);
            w.onResize();
            w.onActivate();
            "#,
        );

        assert_eq!(
            read_int(&env, compiled, "w.calls"),
            6,
            "compiled={compiled}"
        );
        assert_eq!(
            read_int(&env, compiled, "w.selfTargets"),
            6,
            "the subclass receiver is the event target (compiled={compiled})"
        );
        assert_eq!(
            read_int(&env, compiled, "w.lastType === 'onActivate'"),
            1,
            "compiled={compiled}"
        );
        assert_eq!(
            read_int(&env, compiled, "w.lastX"),
            4,
            "compiled={compiled}"
        );
        assert_eq!(
            read_int(&env, compiled, "w.lastY"),
            5,
            "compiled={compiled}"
        );
        assert_eq!(
            read_int(&env, compiled, "w.lastButton"),
            0,
            "compiled={compiled}"
        );
        assert_eq!(
            read_int(&env, compiled, "w.lastShift"),
            8,
            "compiled={compiled}"
        );
    }
}

/// The event adapter's window delivery reaches the subclass `action` for
/// pointer and window-lifecycle events instead of falling back to the native
/// base without `action`.
///
/// reference/cpp/core/visual/WindowIntf.cpp:938-1035 — native window handlers
/// forward to `objthis.action`; reference/cpp/core/base/EventIntf.h:208-238
/// — the action is called on the receiver object.
#[test]
fn event_adapter_delivers_window_events_to_a_subclass_action() {
    let _lock = vm_lock();
    for compiled in [true, false] {
        let env = Env::new();
        run_script(
            &env,
            compiled,
            r#"
            class SubWindow extends Window {
                var moves = 0;
                var downs = 0;
                var activations = 0;
                var resizes = 0;
                var wrongTargets = 0;
                function SubWindow() { super.Window(); }
                function action(ev) {
                    if (ev.target !== this) wrongTargets = wrongTargets + 1;
                    if (ev.type === "onMouseMove") moves = moves + 1;
                    else if (ev.type === "onMouseDown") downs = downs + 1;
                    else if (ev.type === "onActivate") activations = activations + 1;
                    else if (ev.type === "onResize") resizes = resizes + 1;
                }
            }
            var w = new SubWindow();
            w.setSize(320, 240);
            "#,
        );

        env.dispatch_events(&[
            PlatformEvent::Input(InputEvent::PointerMoved { x: 10.0, y: 20.0 }),
            PlatformEvent::Input(InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            }),
            PlatformEvent::Focused(true),
            PlatformEvent::Resized(640, 480),
        ]);

        assert_eq!(
            read_int(&env, compiled, "w.moves"),
            1,
            "compiled={compiled}"
        );
        assert_eq!(
            read_int(&env, compiled, "w.downs"),
            1,
            "compiled={compiled}"
        );
        assert_eq!(
            read_int(&env, compiled, "w.activations"),
            1,
            "compiled={compiled}"
        );
        assert_eq!(
            read_int(&env, compiled, "w.resizes"),
            1,
            "compiled={compiled}"
        );
        assert_eq!(
            read_int(&env, compiled, "w.wrongTargets"),
            0,
            "compiled={compiled}"
        );
    }
}

/// A layer's native event handler forwards to the action owner stored from the
/// constructor's first argument (the script subclass window), with the layer
/// as the event target and the positional arguments copied into the event
/// dictionary.
///
/// reference/cpp/core/visual/LayerIntf.cpp:476 — the constructor stores
/// `ActionOwner = param[0]`; reference/cpp/core/visual/LayerIntf.cpp:9974-10046
/// — `onClick`/`onDoubleClick`/`onMouseDown`/`onMouseUp`/`onMouseMove`
/// call `TVP_ACTION_INVOKE_BEGIN(..., objthis)` then
/// `TVP_ACTION_INVOKE_END(obj)`, so `target` is the layer and `action` runs
/// on the owner; reference/cpp/core/visual/LayerIntf.cpp:10059-10076 and
/// :10451-10463 — the zero-argument handlers forward the same way;
/// reference/cpp/core/base/EventIntf.h:208-238 — the event dictionary and the
/// minimum argument check.
#[test]
fn layer_native_events_forward_action_to_the_constructor_owner() {
    let _lock = vm_lock();
    for compiled in [true, false] {
        let env = Env::new();
        run_script(
            &env,
            compiled,
            r#"
            class SubWindow extends Window {
                var calls = 0;
                var layerTargets = 0;
                var ownCalls = 0;
                var lastType = "";
                var lastX = -1;
                var lastY = -1;
                var lastButton = -1;
                var lastShift = -1;
                var ownField = 7;
                function SubWindow() { super.Window(); }
                function action(ev) {
                    calls = calls + 1;
                    lastType = "" + ev.type;
                    if (ev.target === l) layerTargets = layerTargets + 1;
                    if (this.ownField === 7) ownCalls = ownCalls + 1;
                    if (ev.type === "onMouseDown") {
                        lastX = ev.x;
                        lastY = ev.y;
                        lastButton = ev.button;
                        lastShift = ev.shift;
                    }
                }
            }
            var w = new SubWindow();
            w.setSize(320, 240);
            var l = new Layer(w, null);
            l.setPos(0, 0);
            l.setSize(100, 50);
            l.visible = true;
            l.hitThreshold = 0;
            l.onMouseDown(11, 22, 0, 8);
            l.onClick(33, 44);
            l.onMouseEnter();
            "#,
        );

        assert_eq!(
            read_int(&env, compiled, "w.calls"),
            3,
            "compiled={compiled}"
        );
        assert_eq!(
            read_int(&env, compiled, "w.layerTargets"),
            3,
            "the layer is the event target, not the action owner (compiled={compiled})"
        );
        assert_eq!(
            read_int(&env, compiled, "w.ownCalls"),
            3,
            "action runs on the subclass window receiver (compiled={compiled})"
        );
        assert_eq!(
            read_int(&env, compiled, "w.lastType === 'onMouseEnter'"),
            1,
            "compiled={compiled}"
        );
        assert_eq!(
            read_int(&env, compiled, "w.lastX"),
            11,
            "compiled={compiled}"
        );
        assert_eq!(
            read_int(&env, compiled, "w.lastY"),
            22,
            "compiled={compiled}"
        );
        assert_eq!(
            read_int(&env, compiled, "w.lastButton"),
            0,
            "compiled={compiled}"
        );
        assert_eq!(
            read_int(&env, compiled, "w.lastShift"),
            8,
            "compiled={compiled}"
        );

        // reference/cpp/core/base/EventIntf.h:208-211 — a short argument list
        // is refused by the native handler while the action owner is present.
        if compiled {
            assert!(
                env.eval("l.onMouseMove(1, 2)").is_err(),
                "a short layer event argument list must raise"
            );
        }
        assert_eq!(
            read_int(&env, compiled, "w.calls"),
            3,
            "compiled={compiled}"
        );

        // reference/cpp/core/tjs2/tjsObject.cpp:1200-1229 — a script member on
        // the instance shadows the native method before the native handler runs.
        run_script(
            &env,
            compiled,
            r#"
            var overrideHits = 0;
            l.onClick = function(x, y) { overrideHits = overrideHits + 1; };
            l.onClick(1, 2);
            "#,
        );
        assert_eq!(
            read_int(&env, compiled, "overrideHits"),
            1,
            "compiled={compiled}"
        );
        assert_eq!(
            read_int(&env, compiled, "w.calls"),
            3,
            "a script override replaces the native forwarder (compiled={compiled})"
        );
    }
}

/// Pointer events through the adapter reach both the window subclass action
/// and the layer owner action without losing either target.
///
/// reference/cpp/core/visual/LayerIntf.cpp:476 and :9974-10053 — the layer
/// native forwards its events to the constructor owner with the layer as the
/// event target; reference/cpp/core/visual/WindowIntf.cpp:997-1035 — the
/// window native forwards to the window subclass receiver.
#[test]
fn event_adapter_dispatches_layer_events_to_the_window_subclass_owner() {
    let _lock = vm_lock();
    for compiled in [true, false] {
        let env = Env::new();
        run_script(
            &env,
            compiled,
            r#"
            class SubWindow extends Window {
                var windowEvents = 0;
                var layerMoves = 0;
                var layerDowns = 0;
                var layerUps = 0;
                var layerClicks = 0;
                var wrongTargets = 0;
                function SubWindow() { super.Window(); }
                function action(ev) {
                    if (ev.target === w) windowEvents = windowEvents + 1;
                    else if (ev.target === l) {
                        if (ev.type === "onMouseMove") layerMoves = layerMoves + 1;
                        else if (ev.type === "onMouseDown") layerDowns = layerDowns + 1;
                        else if (ev.type === "onMouseUp") layerUps = layerUps + 1;
                        else if (ev.type === "onClick") layerClicks = layerClicks + 1;
                    } else wrongTargets = wrongTargets + 1;
                }
            }
            var w = new SubWindow();
            w.setSize(320, 240);
            var l = new Layer(w, null);
            l.setPos(0, 0);
            l.setSize(100, 50);
            l.visible = true;
            l.hitThreshold = 0;
            "#,
        );

        env.dispatch_events(&[
            PlatformEvent::Input(InputEvent::PointerMoved { x: 10.0, y: 10.0 }),
            PlatformEvent::Input(InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
            }),
            PlatformEvent::Input(InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            }),
        ]);

        assert_eq!(
            read_int(&env, compiled, "w.layerMoves"),
            1,
            "compiled={compiled}"
        );
        assert_eq!(
            read_int(&env, compiled, "w.layerDowns"),
            1,
            "compiled={compiled}"
        );
        assert_eq!(
            read_int(&env, compiled, "w.layerUps"),
            1,
            "compiled={compiled}"
        );
        assert_eq!(
            read_int(&env, compiled, "w.layerClicks"),
            1,
            "compiled={compiled}"
        );
        assert_eq!(
            read_int(&env, compiled, "w.wrongTargets"),
            0,
            "compiled={compiled}"
        );
        assert!(
            read_int(&env, compiled, "w.windowEvents") >= 4,
            "the window receiver still gets its own events (compiled={compiled})"
        );
    }
}
