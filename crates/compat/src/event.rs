//! L1 → L3 event adaptation.
//!
//! L1 owns the event loop and pushes [`platform::PlatformEvent`]s; L3
//! maps them to the TJS-visible events the VM dispatches to script handlers.
//! [`EventAdapter::map`] is the mapping, [`EventAdapter::dispatch`] is the
//! delivery seam and [`EventAdapter::dispatch_frame`] is the batch the VM
//! host's frame body runs.
//!
//! L3 does **not** redeclare the platform event type: the event loop/type is
//! L1 and only the TJS mapping lives here.
#![allow(unsafe_code)]

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use api::host::TouchPhase;

use crate::collections::Map;
use crate::engine_api::HitCandidate;
use crate::engine_api::InputState;
use crate::engine_api::Scene;
use platform::{InputEvent, MouseButton, PlatformEvent};
use tjs::TjsValue;

use crate::natives::input::shift_state::{TVP_SS_ALT, TVP_SS_CTRL, TVP_SS_SHIFT};
use crate::natives::input::{MOUSE_CLICK_MAX_MOVE, mouse_button, shift_flags, vk_from_physical};
use crate::natives::visual::{ObjectKind, duplicate_object};
use crate::{CompatCtx, CompatError};

/// A TJS-visible event: the handler name and its positional arguments.
#[derive(Clone, Debug, PartialEq)]
pub struct TjsEvent {
    /// The handler/method name (e.g. `"onKeyDown"`).
    pub name: &'static str,
    /// The positional arguments handed to the handler, in the order the
    /// reference `Fire*`/`On*` method passes them.
    pub args: Vec<EventValue>,
}

impl TjsEvent {
    /// The argument list the window handler receives.
    ///
    /// The window and layer handlers differ only for the key events. The
    /// reference window `onKeyDown`/`onKeyUp` take `(key, shift)` and
    /// `onKeyPress` takes `(key)`
    /// (`reference/cpp/core/visual/WindowIntf.cpp:984-1010`,
    /// `reference/cpp/core/visual/WindowIntf.cpp:1130-1160`); the layer
    /// versions append the `process` flag
    /// (`reference/cpp/core/visual/LayerIntf.cpp:3844-3877`,
    /// `reference/cpp/core/visual/LayerIntf.cpp:10294-10319`). Every other
    /// input event carries the same arguments to both.
    fn window_args(&self) -> &[EventValue] {
        let count = match self.name {
            "onKeyDown" | "onKeyUp" => 2,
            "onKeyPress" => 1,
            _ => self.args.len(),
        };
        &self.args[..count.min(self.args.len())]
    }
}

/// A scalar event argument value.
#[derive(Clone, Debug, PartialEq)]
pub enum EventValue {
    /// A TJS integer.
    Int(i64),
    /// A TJS real.
    Real(f64),
    /// A TJS string.
    Str(String),
    /// A TJS boolean.
    Bool(bool),
}

/// Maps L1 platform events to TJS-visible events and delivers them.
///
/// The pointer position and shift mask are cached from the most recent
/// [`EventAdapter::apply_input_event`] so the state-free [`Self::map`] can
/// build the positional arguments the reference input events carry.
///
/// The adapter also holds the events a frame did not dispatch: the dispatch
/// budget stops a frame, and the next frame delivers what was left.
pub struct EventAdapter {
    /// The latest L2 pointer position in physical pixels.
    pointer: (f32, f32),
    /// The latest TVP `TVP_SS_*` shift mask.
    shift: u32,
    /// The events a frame did not dispatch, oldest first.
    deferred: VecDeque<PlatformEvent>,
    /// The wall-clock time one frame may spend dispatching events.
    dispatch_budget: Duration,
}

impl Default for EventAdapter {
    fn default() -> Self {
        Self {
            pointer: (0.0, 0.0),
            shift: 0,
            deferred: VecDeque::new(),
            dispatch_budget: Self::DEFAULT_DISPATCH_BUDGET,
        }
    }
}

impl EventAdapter {
    /// The default dispatch budget.
    ///
    /// A frame dispatches for at most this long and defers the rest to the
    /// next frame. A caller that must drain the whole batch in one frame uses
    /// [`EventAdapter::with_dispatch_budget`] with `Duration::MAX`.
    pub const DEFAULT_DISPATCH_BUDGET: Duration = Duration::from_millis(4);

    /// Create an adapter.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create an adapter whose frame dispatch budget is `budget`.
    ///
    /// The budget bounds the wall-clock time one frame spends dispatching
    /// events; the events that do not fit stay queued for the next frame.
    /// A budget of zero still dispatches one event per frame, so no event
    /// waits forever.
    pub fn with_dispatch_budget(budget: Duration) -> Self {
        Self {
            dispatch_budget: budget,
            ..Self::default()
        }
    }

    /// Map a platform event to the TJS-visible event it produces, or `None`
    /// for events the script surface ignores.
    pub fn map(&self, event: &PlatformEvent) -> Option<TjsEvent> {
        match event {
            // `OnResize` posts `onResize` with no arguments
            // (`reference/cpp/core/visual/WindowIntf.cpp:302-310`).
            PlatformEvent::Resized(_, _) => Some(TjsEvent {
                name: "onResize",
                args: Vec::new(),
            }),
            // The scale factor has no KAG handler; L2 tracks it if needed.
            PlatformEvent::ScaleFactorChanged(_) => None,
            // `OnClose` posts `onCloseQuery(true)`
            // (`reference/cpp/core/visual/WindowIntf.cpp:292-300`).
            PlatformEvent::CloseRequested => Some(TjsEvent {
                name: "onCloseQuery",
                args: vec![EventValue::Int(1)],
            }),
            // `OnActivate` posts `onActivate`/`onDeactivate` with no
            // arguments (`reference/cpp/core/visual/WindowIntf.cpp:556-570`).
            PlatformEvent::Focused(true) => Some(TjsEvent {
                name: "onActivate",
                args: Vec::new(),
            }),
            PlatformEvent::Focused(false) => Some(TjsEvent {
                name: "onDeactivate",
                args: Vec::new(),
            }),
            PlatformEvent::Input(input_event) => self.map_input(input_event),
        }
    }

    /// Cache the L2 pointer position and shift mask after an input event is
    /// applied. [`Self::map`] reads them to build positional arguments.
    pub(crate) fn cache_input_state(&mut self, state: &InputState) {
        self.pointer = state.pointer();
        self.shift = shift_flags(state);
    }

    /// Map one raw input event to the TJS-visible event(s).
    ///
    /// The argument list is the reference `Fire*` positional list, not an
    /// event dictionary: `onMouseMove(x, y, shift)`,
    /// `onMouseDown`/`onMouseUp(x, y, button, shift)`,
    /// `onMouseWheel(shift, delta, x, y)`,
    /// `onKeyDown`/`onKeyUp(key, shift, process)`,
    /// `onKeyPress(key, process)` and
    /// the touch family `(x, y, cx, cy[, id])`
    /// (`reference/cpp/core/visual/LayerIntf.cpp:3410-3891`,
    /// `reference/cpp/core/visual/LayerIntf.cpp:10294-10319`).
    fn map_input(&self, input: &InputEvent) -> Option<TjsEvent> {
        let flags = i64::from(self.shift);
        let (pointer_x, pointer_y) = self.pointer_coordinates();
        match input {
            InputEvent::PointerMoved { x, y } => Some(TjsEvent {
                name: "onMouseMove",
                args: vec![
                    EventValue::Int(coordinate(*x)),
                    EventValue::Int(coordinate(*y)),
                    EventValue::Int(flags),
                ],
            }),
            // The pointer leaving the window is the window-level
            // `onMouseLeave` (`tTVPOnMouseLeaveInputEvent`,
            // `reference/cpp/core/visual/WindowIntf.h:479-485`); the layer
            // leave comes from the manager's tracking, emitted in
            // [`Self::dispatch`].
            InputEvent::PointerLeft => Some(TjsEvent {
                name: "onMouseLeave",
                args: Vec::new(),
            }),
            InputEvent::MouseButton { button, pressed } => Some(TjsEvent {
                name: if *pressed { "onMouseDown" } else { "onMouseUp" },
                args: vec![
                    EventValue::Int(pointer_x),
                    EventValue::Int(pointer_y),
                    EventValue::Int(mouse_button_code(*button)),
                    EventValue::Int(flags),
                ],
            }),
            InputEvent::Wheel { delta } => Some(TjsEvent {
                name: "onMouseWheel",
                args: vec![
                    EventValue::Int(flags),
                    EventValue::Int(wheel_delta(*delta)),
                    EventValue::Int(pointer_x),
                    EventValue::Int(pointer_y),
                ],
            }),
            InputEvent::Key { code, pressed } => Some(TjsEvent {
                name: if *pressed { "onKeyDown" } else { "onKeyUp" },
                args: vec![
                    EventValue::Int(i64::from(vk_from_physical(*code))),
                    EventValue::Int(flags),
                    EventValue::Int(1),
                ],
            }),
            // Committed text posts `onKeyPress(key, process)`
            // (`FireKeyPress`,
            // `reference/cpp/core/visual/LayerIntf.cpp:3868-3877`). The
            // reference platform posts nothing for an empty key
            // (`if(tjsNativeInstance && vk)`,
            // `reference/cpp/core/environ/impl/TVPWindow.cpp:909-919`).
            InputEvent::Text(text) if text.is_empty() => None,
            InputEvent::Text(text) => Some(TjsEvent {
                name: "onKeyPress",
                args: vec![EventValue::Str(text.clone()), EventValue::Int(1)],
            }),
            InputEvent::Touch { id, phase, x, y } => {
                let name = match phase {
                    TouchPhase::Started => "onTouchDown",
                    TouchPhase::Moved => "onTouchMove",
                    // The reference has no touch-cancel input event; a
                    // cancelled contact ends like an ended one
                    // (`tTVPOnTouchUpInputEvent`, `reference/cpp/core/visual/WindowIntf.h:601-614`).
                    TouchPhase::Ended | TouchPhase::Cancelled => "onTouchUp",
                };
                Some(TjsEvent {
                    name,
                    args: vec![
                        EventValue::Real(f64::from(*x)),
                        EventValue::Real(f64::from(*y)),
                        EventValue::Real(f64::from(*x)),
                        EventValue::Real(f64::from(*y)),
                        EventValue::Int(i64::from(*id as u32)),
                    ],
                })
            }
        }
    }

    /// Deliver one frame's platform events to the script handlers.
    ///
    /// This is the batch entry point the VM host's frame body uses: every
    /// event is applied to the L2 input state, mapped and delivered, in the
    /// order the platform produced them. Two of the deliveries are narrowed:
    ///
    /// * the window's `onMouseMove` is posted discardable, so a newer move of
    ///   the new batch replaces the pending one and the window's handler runs
    ///   once, with the newest position;
    /// * the layer's `onMouseMove` fires only when the pointer position changed
    ///   since the previous move; the hit test still runs on every move.
    ///
    /// Deferred moves have already waited a frame and each reaches the window.
    ///
    /// The default adapter drains the whole batch. A caller-provided finite
    /// budget stops the frame after an event was dispatched and keeps the
    /// rest queued for the next call, oldest first.
    pub fn dispatch_frame(
        &mut self,
        ctx: &mut CompatCtx,
        events: &[PlatformEvent],
    ) -> Result<(), CompatError> {
        let started = (self.dispatch_budget != Duration::MAX).then(|| Instant::now());
        // The events the last frame did not dispatch come first.
        let mut deferred = std::mem::take(&mut self.deferred);
        let deferred_len = deferred.len();
        // Only moves in the new batch replace one another. A move already in
        // the deferred queue is delivered even when the budget stops the frame.
        let last_move = events.iter().rposition(is_move_event);
        let mut queued = 0;
        let mut index = 0;
        loop {
            let event = if queued < deferred_len {
                &deferred[queued]
            } else if let Some(event) = events.get(index) {
                event
            } else {
                break;
            };
            self.apply_input_event(ctx, event);
            if let Some(mapped) = self.map(event) {
                // The layer's move event fires only when the pointer position
                // changed since the last move event.
                let deliver_layer_move =
                    mapped.name != "onMouseMove" || pointer_moved(ctx, &mapped);
                self.dispatch_event(
                    ctx,
                    &mapped,
                    queued < deferred_len || Some(index) == last_move,
                    deliver_layer_move,
                )?;
            }
            if queued < deferred_len {
                queued += 1;
            } else {
                index += 1;
            }
            // The budget is checked after the dispatch, so a frame always
            // delivers at least one event.
            if started.is_some_and(|started| started.elapsed() >= self.dispatch_budget) {
                break;
            }
        }
        // The events that did not fit stay queued, oldest first.
        deferred.drain(..queued);
        deferred.extend(events[index..].iter().cloned());
        self.deferred = deferred;
        Ok(())
    }

    /// Deliver a mapped event to the script handler that owns it.
    ///
    /// The reference posts every input event to the window **and** to the
    /// layer the manager resolves: `tTVPOnMouseDownInputEvent::Deliver` calls
    /// `window->OnMouseDown`, which posts `onMouseDown` to the window and
    /// then notifies the layer manager through the draw device
    /// (`reference/cpp/core/visual/WindowIntf.cpp:331-345`,
    /// `reference/cpp/core/visual/impl/DrawDevice.cpp:192-238`). The window
    /// handler is resolved first, then the layer
    /// (`onMouseMove`/`onMouseDown`/`onMouseUp` by hit test or mouse capture,
    /// key/wheel by focus, touch by hit test).
    ///
    /// A mapped `onMouseLeave` is the window-level event; the layer-level
    /// `onMouseEnter`/`onMouseLeave` are the manager's hit-test transitions
    /// (`reference/cpp/core/visual/LayerManager.cpp:424-468`). A mouse
    /// release additionally posts `onClick`/`onDoubleClick` when the
    /// press/release pair is a click
    /// (`reference/cpp/core/visual/WindowIntf.cpp:311-322`,
    /// `reference/cpp/core/visual/LayerManager.cpp:358-372`).
    ///
    /// A missing handler is a no-op; a throwing handler is logged and never
    /// aborts the frame.
    pub fn dispatch(&self, ctx: &mut CompatCtx, event: &TjsEvent) -> Result<(), CompatError> {
        self.dispatch_event(ctx, event, true, true)
    }

    /// Deliver a mapped event, leaving the move events out when the frame's
    /// batch says so.
    ///
    /// The window's move event is discardable, so a frame that collected a
    /// burst of moves delivers one move event to the window: the newest one.
    /// The layer's move event fires only when the pointer position changed.
    /// A single event is delivered whole.
    fn dispatch_event(
        &self,
        ctx: &mut CompatCtx,
        event: &TjsEvent,
        deliver_window_move: bool,
        deliver_layer_move: bool,
    ) -> Result<(), CompatError> {
        // A committed multi-character string is one `onKeyPress` per
        // character, matching the reference platform's per-`tjs_char`
        // post (`reference/cpp/core/environ/impl/TVPWindow.cpp:909-919`).
        if event.name == "onKeyPress"
            && let Some(EventValue::Str(text)) = event.args.first()
            && text.chars().count() > 1
        {
            for character in text.chars() {
                let single = TjsEvent {
                    name: "onKeyPress",
                    args: vec![EventValue::Str(character.to_string()), EventValue::Int(1)],
                };
                self.dispatch_event(ctx, &single, deliver_window_move, deliver_layer_move)?;
            }
            return Ok(());
        }

        // Pointer events resolve the captured/hit layer and update the mouse
        // capture. `onMouseLeave` is the window-level event and does not
        // perform a hit test.
        let pointer_layer = if is_pointer_event(event.name) {
            resolve_pointer(ctx, event.name)
        } else {
            None
        };

        // The window that receives the event is resolved once: the window
        // delivery, the enter a move posts and the click a release posts all
        // go to the same window. The pointer belongs to the window that owns
        // the layer it hit; a leave uses the last entered layer's window; a
        // window-only event belongs to the topmost window.
        let window = pointer_layer
            .and_then(|id| layer_window(ctx, id))
            .or_else(|| {
                (event.name == "onMouseLeave")
                    .then(|| last_mouse_layer(ctx))
                    .flatten()
                    .and_then(|id| layer_window(ctx, id))
            })
            .or_else(|| top_window(ctx));

        // The window receives every mapped event but its move event, which
        // is discardable: the pending move event is dropped when a newer one
        // arrives.
        if let Some(id) = window
            && (event.name != "onMouseMove" || deliver_window_move)
        {
            deliver_checked(ctx, event.name, event.window_args(), Target::Window(id));
        }

        // The layer receives the input events that hit it or have focus.
        let layer = match event.name {
            "onKeyDown" | "onKeyUp" | "onKeyPress" | "onMouseWheel" => {
                window.and_then(|window| focused_layer(ctx, window))
            }
            name if is_pointer_event(name) => pointer_layer,
            "onTouchDown" | "onTouchMove" | "onTouchUp" => self.touch_layer(ctx, event),
            _ => None,
        };

        // The targets this event is delivered to, for the input trace: the
        // window first, then the layer. A target the event is not delivered
        // to (a discarded window move, a move that did not change the
        // pointer position) is not a target.
        if log::log_enabled!(log::Level::Debug) {
            let name = event.name;
            let window_target =
                window.filter(|_| event.name != "onMouseMove" || deliver_window_move);
            let layer_target = layer.filter(|_| deliver_layer_move);
            match (window_target, layer_target) {
                (Some(window), Some(layer)) => {
                    log::debug!("event adapter: {name} -> window {window} and layer {layer}");
                }
                (Some(window), None) => {
                    log::debug!("event adapter: {name} -> window {window}");
                }
                (None, Some(layer)) => {
                    log::debug!("event adapter: {name} -> layer {layer}");
                }
                (None, None) => log::debug!("event adapter: {name} -> no target"),
            }
        }

        // Layer enter/leave is the manager's hit-test transition, checked
        // before the move/press delivery, exactly like `PrimaryMouseMove`
        // (`reference/cpp/core/visual/LayerManager.cpp:437-457`).
        if matches!(event.name, "onMouseMove" | "onMouseDown") {
            track_layer_enter_leave(ctx, layer);
        } else if event.name == "onMouseLeave" {
            if active_capture_layer(ctx).is_none() {
                track_layer_enter_leave(ctx, None);
            }
            set_pointer_inside(ctx, false);
        }

        if let Some(id) = layer
            && deliver_layer_move
        {
            deliver_layer_checked(ctx, event, id);
        }

        // A pointer move that re-enters the window posts the window-level
        // `onMouseEnter` (`tTVPOnMouseEnterInputEvent`,
        // `reference/cpp/core/visual/WindowIntf.h:473-478`).
        if event.name == "onMouseMove" && !pointer_inside(ctx) {
            set_pointer_inside(ctx, true);
            if let Some(id) = window {
                deliver_checked(ctx, "onMouseEnter", &[], Target::Window(id));
            }
        }

        // A mouse release completes a click or a double click.
        if event.name == "onMouseUp"
            && let Some(click) = self.click_event(ctx, event)
        {
            if let Some(id) = pointer_layer {
                deliver_layer_checked(ctx, &click, id);
            }
            if let Some(id) = window {
                deliver_checked(ctx, click.name, &click.args, Target::Window(id));
            }
        }
        Ok(())
    }

    /// The layer a touch event targets, honouring the touch capture
    /// (`SetTouchCapture`/`GetTouchCapture`,
    /// `reference/cpp/core/visual/LayerManager.cpp:516-553`).
    fn touch_layer(&self, ctx: &CompatCtx, event: &TjsEvent) -> Option<u32> {
        let id = match event.args.get(4) {
            Some(EventValue::Int(value)) if *value >= 0 => *value as u64,
            _ => return None,
        };
        let stored = {
            // SAFETY: a `CompatCtx` is only created for a bound, live engine.
            let services = unsafe { ctx.services() };
            services
                .state::<InputDispatchState>()
                .touch_capture
                .get(&id)
                .copied()
        };
        match event.name {
            "onTouchDown" => {
                let layer = touch_hit(ctx, event);
                if let Some(layer_id) = layer {
                    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
                    let services = unsafe { ctx.services() };
                    services
                        .state::<InputDispatchState>()
                        .touch_capture
                        .insert(id, layer_id);
                }
                layer
            }
            "onTouchUp" => {
                let layer = stored.or_else(|| touch_hit(ctx, event));
                // SAFETY: a `CompatCtx` is only created for a bound, live engine.
                let services = unsafe { ctx.services() };
                services
                    .state::<InputDispatchState>()
                    .touch_capture
                    .remove(&id);
                layer
            }
            _ => stored.or_else(|| touch_hit(ctx, event)),
        }
    }

    /// The `onClick`/`onDoubleClick` implied by a mouse release.
    ///
    /// The click sequence is the L2 [`InputState`] one: a release is a click
    /// when the current multi-click sequence has not timed out and the
    /// pointer has not moved past the sequence distance. The reference
    /// establishes the sequence in the platform gesture recognizer
    /// (`reference/cpp/core/visual/LayerManager.cpp:358-372`); the vendored
    /// source does not contain the recognizer, so the port reuses the
    /// `Mouse.getClickCount` sequence and its existence comes from the
    /// `layer.onClick`/`layer.onDoubleClick` natives.
    fn click_event(&self, ctx: &CompatCtx, event: &TjsEvent) -> Option<TjsEvent> {
        let index = match event.args.get(2)? {
            EventValue::Int(value) if *value >= 0 => *value as usize,
            _ => return None,
        };
        let button = mouse_button(index)?;
        let state = input(ctx)?;
        if !state.is_button_released(button) {
            return None;
        }
        let count = state.button_click_count(button);
        if count == 0 {
            return None;
        }
        let press = state.button_last_click_pos(button)?;
        let (pointer_x, pointer_y) = state.pointer();
        let max_move = MOUSE_CLICK_MAX_MOVE as f32;
        if (pointer_x - press.0).abs() > max_move || (pointer_y - press.1).abs() > max_move {
            return None;
        }
        let (x, y) = self.pointer_coordinates();
        let name = if count >= 2 {
            "onDoubleClick"
        } else {
            "onClick"
        };
        Some(TjsEvent {
            name,
            args: vec![EventValue::Int(x), EventValue::Int(y)],
        })
    }

    /// The cached pointer position as TJS integers.
    fn pointer_coordinates(&self) -> (i64, i64) {
        (coordinate(self.pointer.0), coordinate(self.pointer.1))
    }
}

/// The script object a mapped event is delivered to.
#[derive(Clone, Copy)]
pub(crate) enum Target {
    /// A scene window (focus, resize, close).
    Window(u32),
    /// A scene layer (pointer, key and touch events).
    Layer(u32),
}

/// Mouse state with no L2 home: the layer that captured the mouse and the
/// layer the pointer last entered. It lives in
/// [`CompatServices::state`](crate::CompatServices::state), keyed by type,
/// like the other dispatch state.
#[derive(Default)]
struct InputDispatchState {
    /// The layer that received `onMouseDown` and owns the following
    /// `onMouseMove`/`onMouseUp` until every mouse button is released.
    mouse_capture: Option<u32>,
    /// The layer that received the last `onMouseEnter` (the manager's
    /// `LastMouseMoveSent`), for the enter/leave transition.
    last_mouse_layer: Option<u32>,
    /// The layer that captured each active touch contact
    /// (`SetTouchCapture`), so a drag stays on the pressed layer.
    touch_capture: Map<u64, u32>,
    /// Whether the pointer is currently inside the window (the window-level
    /// enter/leave transition).
    pointer_inside: bool,
    /// The pointer position of the last move event, in window pixels.
    last_move_position: Option<(i64, i64)>,
}

/// Whether the event is a pointer event that hit-tests the layer tree.
fn is_pointer_event(name: &str) -> bool {
    matches!(name, "onMouseMove" | "onMouseDown" | "onMouseUp")
}

/// Whether a platform event is a pointer move.
fn is_move_event(event: &PlatformEvent) -> bool {
    matches!(event, PlatformEvent::Input(InputEvent::PointerMoved { .. }))
}

/// Whether the pointer position changed since the last move event.
///
/// The position of every move event is recorded, so a move that repeats the
/// previous position reports no change.
fn pointer_moved(ctx: &CompatCtx, event: &TjsEvent) -> bool {
    let position = match (event.args.first(), event.args.get(1)) {
        (Some(EventValue::Int(x)), Some(EventValue::Int(y))) => Some((*x, *y)),
        _ => None,
    };
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    let mut state = services.state::<InputDispatchState>();
    let previous = state.last_move_position;
    state.last_move_position = position;
    previous != position
}

/// Resolve a pointer event's layer, honouring the mouse capture.
fn resolve_pointer(ctx: &CompatCtx, name: &str) -> Option<u32> {
    let captured = active_capture_layer(ctx);
    let hit = captured.or_else(|| {
        let (x, y) = pointer(ctx)?;
        hit_layer(ctx, x, y)
    });
    if name == "onMouseDown" {
        // The reference press path sets the mouse capture and fires
        // `onMouseDown`; it never moves layer focus
        // (`reference/cpp/core/visual/LayerManager.cpp:374-399`).
        match hit {
            Some(id) => set_capture_layer(ctx, Some(id)),
            None => set_capture_layer(ctx, None),
        }
    } else if name == "onMouseUp" && !any_mouse_button_down(ctx) {
        set_capture_layer(ctx, None);
    }
    hit
}

/// The layer under a window-space point, in the topmost window that has one.
///
/// The hit test reads a layer's main image, so the images of the window it
/// tests are waited for first: a load whose decode is still running leaves the
/// bitmap with the probed size and no pixels.
///
/// The windows are drawn in the order the scene holds them, so the last
/// visible window is the one on top: the pointer belongs to it, and a window
/// below is only searched when the window on top has no layer at the point.
fn hit_layer(ctx: &CompatCtx, x: i32, y: i32) -> Option<u32> {
    let roots: Vec<(u32, u32)> = {
        let scene = scene_mut(ctx)?;
        scene
            .windows
            .iter()
            .filter(|window| window.visible)
            .filter_map(|window| window.primary_layer.map(|primary| (window.id, primary)))
            .collect()
    };
    for (window, primary) in roots.into_iter().rev() {
        {
            let scene = scene_mut(ctx)?;
            resolve_layer_images(scene, window);
        }
        if let Some(layer) = hit_test(ctx, primary, x, y, false, false) {
            return Some(layer);
        }
    }
    None
}

/// The layer at the point, with the `onHitTest` hook the hit test fires.
///
/// The hit test posts `onHitTest` to the layer that hits geometrically and
/// takes the layer's hit flag as the result: the flag starts accepted, the
/// event may clear it, and a cleared flag sends the search on to the layer
/// behind. The event is delivered synchronously, inside the hit test, and the
/// layer that receives it is the layer's own script object.
///
/// The scene is read and written one step at a time, and no borrow of it is
/// live while the event runs: the handler is free to change the layer tree.
pub(crate) fn hit_test(
    ctx: &CompatCtx,
    layer_id: u32,
    x: i32,
    y: i32,
    exclude_self: bool,
    get_disabled: bool,
) -> Option<u32> {
    let mut after = None;
    loop {
        let candidate = {
            let scene = scene(ctx)?;
            scene.layer_hit_next(layer_id, x, y, exclude_self, after)
        }?;
        after = Some(candidate.layer);
        {
            let scene = scene_mut(ctx)?;
            scene.set_hit_test_accepted(candidate.layer, true);
        }
        deliver_hit_test(ctx, &candidate);
        let accepted = {
            let scene = scene(ctx)?;
            scene
                .layer(candidate.layer)
                .map(|layer| layer.hit_test_accepted)
        };
        match accepted {
            Some(true) => {
                let scene = scene(ctx)?;
                return scene.layer_hit_outcome(candidate.layer, get_disabled);
            }
            // The layer cleared its hit flag: the search continues behind it.
            Some(false) => continue,
            // The layer is gone: it cannot be hit.
            None => continue,
        }
    }
}

/// Deliver the `onHitTest` event to the hit layer.
///
/// The event carries the point in the layer's own coordinates and `true` as
/// the third argument.
fn deliver_hit_test(ctx: &CompatCtx, candidate: &HitCandidate) {
    deliver_checked(
        ctx,
        "onHitTest",
        &[
            EventValue::Int(i64::from(candidate.x)),
            EventValue::Int(i64::from(candidate.y)),
            EventValue::Bool(true),
        ],
        Target::Layer(candidate.layer),
    );
}

/// Waits for the main images of `window`'s layers.
///
/// A layer can carry an image whose decode is still running: the bitmap then
/// has the probed size and no pixels. A hit test that reads those pixels waits
/// here first, and only for this window's layers — a decode for another window
/// stays with the frame's image barrier.
pub(crate) fn resolve_layer_images(scene: &mut Scene, window: u32) {
    // Nothing is decoding in the steady state, and the walk below allocates.
    if !scene.has_pending_images() {
        return;
    }
    let bitmap_ids: Vec<u32> = scene
        .window_layer_order(window)
        .into_iter()
        .filter_map(|id| scene.layer(id).and_then(|layer| layer.bitmap))
        .collect();
    for bitmap_id in bitmap_ids {
        scene.resolve_bitmap(bitmap_id);
    }
}

/// Hit-test a touch event's window-space point.
fn touch_hit(ctx: &CompatCtx, event: &TjsEvent) -> Option<u32> {
    let x = match event.args.first()? {
        EventValue::Real(value) => *value,
        EventValue::Int(value) => *value as f64,
        _ => return None,
    };
    let y = match event.args.get(1)? {
        EventValue::Real(value) => *value,
        EventValue::Int(value) => *value as f64,
        _ => return None,
    };
    hit_layer(ctx, x.round() as i32, y.round() as i32)
}

/// The focused layer of `window`.
fn focused_layer(ctx: &CompatCtx, window: u32) -> Option<u32> {
    scene(ctx)?
        .windows
        .iter()
        .find(|candidate| candidate.id == window)
        .and_then(|candidate| candidate.focused_layer)
}

/// The topmost visible window's id.
///
/// The scene draws its windows in order, so the last visible window is the
/// one on top and owns the pointer.
fn top_window(ctx: &CompatCtx) -> Option<u32> {
    let window = scene(ctx)?.windows.iter().rev().find(|w| w.visible)?;
    Some(window.id)
}

/// The window a layer belongs to.
fn layer_window(ctx: &CompatCtx, layer_id: u32) -> Option<u32> {
    let layer = scene(ctx)?.layer(layer_id)?;
    Some(layer.window)
}

/// The attached scene, or `None` when the host did not attach one.
fn scene(ctx: &CompatCtx) -> Option<&Scene> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    let scene = services.scene()?;
    // SAFETY: `attach_scene` keeps the pointer valid while the binding is
    // installed.
    Some(unsafe { &*scene })
}

/// The attached scene, mutably, or `None` when the host did not attach one.
fn scene_mut<'a>(ctx: &CompatCtx) -> Option<&'a mut Scene> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    let scene = services.scene()?;
    // SAFETY: `attach_scene` keeps the pointer valid while the binding is
    // installed, and the VM is single-threaded.
    Some(unsafe { &mut *scene })
}

/// The attached input state, or `None` when the host did not attach one.
fn input<'a>(ctx: &CompatCtx) -> Option<&'a InputState> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    let input = services.input()?;
    // SAFETY: `attach_input` keeps the pointer valid while the binding is
    // installed.
    Some(unsafe { &*input })
}

/// The current pointer position in window pixels.
fn pointer(ctx: &CompatCtx) -> Option<(i32, i32)> {
    let (x, y) = input(ctx)?.pointer();
    Some((x.round() as i32, y.round() as i32))
}

/// Whether a standard mouse button is held.
fn any_mouse_button_down(ctx: &CompatCtx) -> bool {
    let Some(input) = input(ctx) else {
        return false;
    };
    input.is_button_down(MouseButton::Left)
        || input.is_button_down(MouseButton::Right)
        || input.is_button_down(MouseButton::Middle)
}

/// The layer that captured the mouse, if it is still in the scene.
fn active_capture_layer(ctx: &CompatCtx) -> Option<u32> {
    let stored = capture_layer(ctx);
    let captured = stored.filter(|id| scene(ctx).is_some_and(|scene| scene.layer(*id).is_some()));
    if stored.is_some() && captured.is_none() {
        set_capture_layer(ctx, None);
    }
    captured
}

/// The layer that last received `onMouseEnter`.
fn last_mouse_layer(ctx: &CompatCtx) -> Option<u32> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    services.state::<InputDispatchState>().last_mouse_layer
}

/// Whether the pointer is currently inside the window.
fn pointer_inside(ctx: &CompatCtx) -> bool {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    services.state::<InputDispatchState>().pointer_inside
}

/// Set the pointer-inside flag.
fn set_pointer_inside(ctx: &CompatCtx, inside: bool) {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    services.state::<InputDispatchState>().pointer_inside = inside;
}

/// Fire the layer enter/leave transition for a new hit layer.
///
/// The reference tracks `LastMouseMoveSent` and fires `onMouseLeave` on the
/// previous layer and `onMouseEnter` on the new one
/// (`reference/cpp/core/visual/LayerManager.cpp:437-457`).
fn track_layer_enter_leave(ctx: &CompatCtx, new_layer: Option<u32>) {
    let previous = {
        // SAFETY: a `CompatCtx` is only created for a bound, live engine.
        let services = unsafe { ctx.services() };
        services.state::<InputDispatchState>().last_mouse_layer
    };
    if previous == new_layer {
        return;
    }
    if let Some(old) = previous
        && scene(ctx).is_some_and(|scene| scene.layer(old).is_some())
    {
        deliver_checked(ctx, "onMouseLeave", &[], Target::Layer(old));
    }
    if let Some(new) = new_layer {
        deliver_checked(ctx, "onMouseEnter", &[], Target::Layer(new));
    }
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    services.state::<InputDispatchState>().last_mouse_layer = new_layer;
}

fn primary_offset(scene: &Scene, layer_id: u32) -> (i64, i64) {
    let mut offset = (0i64, 0i64);
    let mut current = scene.layer(layer_id);
    while let Some(layer) = current {
        if layer.is_primary {
            break;
        }
        offset.0 += i64::from(layer.rect.x);
        offset.1 += i64::from(layer.rect.y);
        current = layer.parent.and_then(|parent| scene.layer(parent));
    }
    offset
}

/// The layer that captured the mouse, if any.
fn capture_layer(ctx: &CompatCtx) -> Option<u32> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    services.state::<InputDispatchState>().mouse_capture
}

/// Set (or clear) the mouse-capturing layer.
fn set_capture_layer(ctx: &CompatCtx, layer: Option<u32>) {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    services.state::<InputDispatchState>().mouse_capture = layer;
}

/// Deliver a mapped event and report a missing or throwing handler.
fn deliver_checked(ctx: &CompatCtx, name: &str, args: &[EventValue], target: Target) {
    let result = deliver_with(ctx, name, target, || {
        args.iter().map(event_value_to_tjs).collect()
    });
    report_delivery(name, result);
}

/// Deliver a layer event with its first two positional arguments in layer coordinates.
fn deliver_layer_checked(ctx: &CompatCtx, event: &TjsEvent, layer_id: u32) {
    let positional = matches!(
        event.name,
        "onMouseMove"
            | "onMouseDown"
            | "onMouseUp"
            | "onClick"
            | "onDoubleClick"
            | "onTouchDown"
            | "onTouchMove"
            | "onTouchUp"
    );
    let result = deliver_with(ctx, event.name, Target::Layer(layer_id), || {
        if positional {
            layer_event_values(ctx, event, layer_id)
        } else {
            event.args.iter().map(event_value_to_tjs).collect()
        }
    });
    report_delivery(event.name, result);
}

fn layer_event_values(ctx: &CompatCtx, event: &TjsEvent, layer_id: u32) -> Vec<TjsValue> {
    match (event.args.first(), event.args.get(1)) {
        (Some(EventValue::Int(x)), Some(EventValue::Int(y))) => {
            let (offset_x, offset_y) =
                scene(ctx).map_or((0, 0), |scene| primary_offset(&scene, layer_id));
            let mut values = Vec::with_capacity(event.args.len());
            values.push(TjsValue::Integer(x.saturating_sub(offset_x)));
            values.push(TjsValue::Integer(y.saturating_sub(offset_y)));
            values.extend(event.args.iter().skip(2).map(event_value_to_tjs));
            values
        }
        (Some(EventValue::Real(x)), Some(EventValue::Real(y))) => {
            let (offset_x, offset_y) =
                scene(ctx).map_or((0, 0), |scene| primary_offset(&scene, layer_id));
            let mut values = Vec::with_capacity(event.args.len());
            values.push(TjsValue::Real(*x - offset_x as f64));
            values.push(TjsValue::Real(*y - offset_y as f64));
            values.extend(event.args.iter().skip(2).map(event_value_to_tjs));
            values
        }
        _ => event.args.iter().map(event_value_to_tjs).collect(),
    }
}

fn report_delivery(name: &str, result: Result<(), String>) {
    if let Err(error) = result {
        if is_missing_member(&error) {
            log::debug!("event adapter: {name} has no handler ({error})");
        } else if !is_invalid_object(&error) {
            log::warn!("event adapter: {name} dispatch failed ({error})");
        }
    }
}

/// Call `name` on the target's registered script object with `args` as
/// positional arguments.
fn deliver_with<F>(ctx: &CompatCtx, name: &str, target: Target, values: F) -> Result<(), String>
where
    F: FnOnce() -> Vec<TjsValue>,
{
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let host = unsafe { ctx.engine() };
    let (kind, id) = match target {
        Target::Window(id) => (ObjectKind::Window, id),
        Target::Layer(id) => (ObjectKind::Layer, id),
    };
    let Some(object) = duplicate_object(ctx, host, kind, id) else {
        return Err(format!("event target {id} has no script object"));
    };
    if invalidated_answer(host.is_valid(object.raw_id())) {
        return Ok(());
    }
    let values = values();
    host.call_member(object.raw_id(), name, &values).map(|_| ())
}

/// Whether the engine answered that the target was invalidated.
fn invalidated_answer(answer: Result<bool, String>) -> bool {
    matches!(answer, Ok(false))
}

/// Whether a member call failed because the member is absent.
fn is_missing_member(error: &str) -> bool {
    error.contains("does not exist")
}

/// The invalid-object failure as the two executors spell it.
///
/// The same rule is reached through two implementations: the Rust object
/// surface reports `"the object is invalid"`, while the compiled VM keeps its
/// historical spelling `"The object is already invalidated"`. Both name the
/// same condition; this one list is the only place the spellings live.
const INVALID_OBJECT: &[&str] = &["the object is invalid", "The object is already invalidated"];

/// Whether a dispatch reached an object that had already been invalidated.
///
/// The event delivery drops a subscriber that no longer exists instead of
/// reporting it; the subscriber is left in whatever list named it, so the
/// list's own length and order are unchanged and it is skipped again on the
/// next encounter.
fn is_invalid_object(error: &str) -> bool {
    INVALID_OBJECT
        .iter()
        .any(|spelling| error.contains(spelling))
}

/// Drop the mouse capture (the `releaseCapture` path).
pub(crate) fn release_mouse_capture(ctx: &CompatCtx) {
    set_capture_layer(ctx, None);
}

/// Round a logical coordinate to the TJS integer the event handlers receive.
fn coordinate(value: f32) -> i64 {
    i64::from(value.round() as i32)
}

/// The reference wheel delta for one scroll notch.
///
/// The Cocos window layer posts `±120` per notch
/// (`reference/cpp/core/environ/impl/TVPWindow.cpp:109-115`); the scripts read
/// the delta in those units.
const WHEEL_DELTA: f32 = 120.0;

/// Convert a platform scroll amount into the reference wheel-delta units.
fn wheel_delta(value: f32) -> i64 {
    coordinate(value * WHEEL_DELTA)
}

/// The shift mask the reference `onKeyUp` handler receives from a posted
/// event: `TVP_TShiftState_From_uint32(shift)` — the TVP `ssShift`/`ssCtrl`/
/// `ssAlt` bits mapped to the Windows `MK_SHIFT`/`MK_CONTROL`/`MK_ALT` bits —
/// OR-ed with the held mouse buttons (`reference/cpp/core/visual/impl/WindowImpl.cpp:53-67`,
/// `reference/cpp/core/environ/impl/TVPWindow.h:437-441`).
pub(crate) fn key_up_shift(ctx: &CompatCtx, shift: i64) -> i64 {
    const MK_LBUTTON: i64 = 0x0001;
    const MK_RBUTTON: i64 = 0x0002;
    const MK_SHIFT: i64 = 0x0004;
    const MK_CONTROL: i64 = 0x0008;
    const MK_MBUTTON: i64 = 0x0010;
    const MK_ALT: i64 = 0x0020;

    let shift = shift as u32;
    let mut result = 0i64;
    if shift & TVP_SS_SHIFT != 0 {
        result |= MK_SHIFT;
    }
    if shift & TVP_SS_CTRL != 0 {
        result |= MK_CONTROL;
    }
    if shift & TVP_SS_ALT != 0 {
        result |= MK_ALT;
    }
    if let Some(input) = input(ctx) {
        if input.is_button_down(MouseButton::Left) {
            result |= MK_LBUTTON;
        }
        if input.is_button_down(MouseButton::Right) {
            result |= MK_RBUTTON;
        }
        if input.is_button_down(MouseButton::Middle) {
            result |= MK_MBUTTON;
        }
    }
    result
}

/// Convert a mapped event argument to the TJS value the handler receives.
fn event_value_to_tjs(value: &EventValue) -> TjsValue {
    match value {
        EventValue::Int(value) => TjsValue::Integer(*value),
        EventValue::Real(value) => TjsValue::Real(*value),
        EventValue::Str(value) => TjsValue::String(value.clone()),
        EventValue::Bool(value) => TjsValue::Integer(i64::from(*value)),
    }
}

/// The TVP mouse-button code (`mbLeft` = 0 … `mbX2` = 4).
fn mouse_button_code(button: MouseButton) -> i64 {
    match button {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::Back => 3,
        MouseButton::Forward => 4,
        MouseButton::Other(code) => i64::from(code),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine_api::Rect;

    /// Both executors' invalid-object spellings name the rule; no other
    /// failure is mistaken for it.
    #[test]
    fn the_invalid_object_rule_names_both_surfaces() {
        for spelling in INVALID_OBJECT {
            assert!(
                is_invalid_object(&format!("the object surface failed: {spelling}")),
                "{spelling:?} is the invalid-object rule"
            );
        }
        assert!(!is_invalid_object("the member does not exist"));
        assert!(!is_invalid_object(
            "Not a function or invalid method/property type"
        ));
    }

    /// A failed validity question is not an invalidated-object answer.
    ///
    /// reference/krkr2/cpp/core/base/EventIntf.cpp:97-99 — only a target whose
    /// validity answer is false is dropped.
    #[test]
    fn only_a_known_invalid_answer_drops_the_target() {
        assert!(invalidated_answer(Ok(false)));
        assert!(!invalidated_answer(Ok(true)));
        assert!(!invalidated_answer(Err("the object is not known".into())));
    }

    /// The window receives the whole argument list except for the key prefixes.
    ///
    /// reference/krkr2/cpp/core/visual/WindowIntf.cpp:984-1010,1130-1160 — the
    /// window key handlers take two arguments and `onKeyPress` takes one.
    #[test]
    fn the_window_argument_list_is_a_borrowed_prefix() {
        let key = TjsEvent {
            name: "onKeyDown",
            args: vec![EventValue::Int(13), EventValue::Int(1), EventValue::Int(1)],
        };
        assert_eq!(
            key.window_args(),
            &[EventValue::Int(13), EventValue::Int(1)]
        );

        let press = TjsEvent {
            name: "onKeyPress",
            args: vec![EventValue::Str("x".into()), EventValue::Int(1)],
        };
        assert_eq!(press.window_args(), &[EventValue::Str("x".into())]);

        let short = TjsEvent {
            name: "onKeyUp",
            args: vec![EventValue::Int(13)],
        };
        assert_eq!(short.window_args(), &[EventValue::Int(13)]);
    }

    /// A non-primary root contributes its own rectangle to layer-local input coordinates.
    ///
    /// reference/krkr2/cpp/core/visual/LayerIntf.cpp:2282-2300 —
    /// `FromPrimaryCoordinates` subtracts every non-primary layer's rect.
    #[test]
    fn a_non_primary_root_contributes_its_own_offset() {
        let mut scene = Scene::default();
        let window = scene.add_window("input", (320, 240));
        let primary = scene.add_layer(window, None);
        scene
            .layer_mut(primary)
            .expect("the primary layer")
            .is_primary = true;
        let root = scene.add_layer(window, None);
        scene.layer_mut(root).expect("the root layer").rect = Rect::new(40, 30, 100, 50);
        let child = scene.add_layer(window, Some(root));
        scene.layer_mut(child).expect("the child layer").rect = Rect::new(5, 7, 20, 20);

        assert_eq!(primary_offset(&scene, primary), (0, 0));
        assert_eq!(primary_offset(&scene, root), (40, 30));
        // reference/krkr2/cpp/core/visual/LayerIntf.cpp:2282-2300
        assert_eq!(primary_offset(&scene, child), (45, 37));
    }

    /// The production adapter bounds one frame's dispatch, and a whole batch
    /// is still available to a caller that asks for it.
    #[test]
    fn the_default_budget_bounds_a_frame_and_can_be_lifted() {
        assert_eq!(
            EventAdapter::DEFAULT_DISPATCH_BUDGET,
            Duration::from_millis(4)
        );
        let unbounded = EventAdapter::with_dispatch_budget(Duration::MAX);
        assert_eq!(unbounded.dispatch_budget, Duration::MAX);
    }
}
