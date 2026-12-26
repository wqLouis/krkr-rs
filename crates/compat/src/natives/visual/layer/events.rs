//! `Layer` event-handler members.
//!
//! A native handler forwards its event to the action owner stored by the
//! constructor: it builds an event dictionary with `type`, `target` (the
//! layer receiver) and the handler's named members, validates the required
//! argument count when the owner is present, and queues
//! `action(event)` on that owner. A script override shadows the native
//! method through normal member lookup.
//!
//! `onHitTest` is the one member that is not a forwarder: it is a plain
//! setter for the layer's hit flag, which the hit test reads back after it
//! delivered the event.

use std::ffi::c_void;

use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::variant::Variant;

use super::super::common::scene_mut;
use super::super::window::{ActionEvent, EventMember, dispatch_action_event, retain_receiver};
use super::{LayerInst, bound};
use crate::native_util::{engine_error, object_is_valid, services, variant_bool};

/// Define one event handler method with its required argument count and the
/// members copied from the positional arguments into the event dictionary.
macro_rules! event_method {
    ($name:ident, $method:literal, $argnum:expr, $members:expr) => {
        pub(super) fn $name(
            engine: *mut c_void,
            inst: &mut LayerInst,
            arguments: &[Variant],
            objthis: Option<&dyn Dispatch>,
        ) -> Result<Variant, ObjectError> {
            dispatch_event(engine, inst, objthis, $method, $argnum, $members, arguments)
        }
    };
}

// Each handler carries its required argument count and the named members
// it copies from the positional arguments.
event_method!(
    on_before_focus,
    "onBeforeFocus",
    3,
    &[("layer", 0), ("blurred", 1), ("direction", 2)]
);
event_method!(on_blur, "onBlur", 1, &[("focused", 0)]);
event_method!(on_click, "onClick", 2, &[("x", 0), ("y", 1)]);
event_method!(on_double_click, "onDoubleClick", 2, &[("x", 0), ("y", 1)]);
event_method!(on_focus, "onFocus", 1, &[("blurred", 0), ("direction", 1)]);
event_method!(
    on_key_down,
    "onKeyDown",
    3,
    &[("key", 0), ("shift", 1), ("process", 2)]
);
event_method!(on_key_press, "onKeyPress", 2, &[("key", 0), ("process", 1)]);
event_method!(
    on_key_up,
    "onKeyUp",
    3,
    &[("key", 0), ("shift", 1), ("process", 2)]
);
event_method!(
    on_mouse_down,
    "onMouseDown",
    4,
    &[("x", 0), ("y", 1), ("button", 2), ("shift", 3)]
);
event_method!(on_mouse_enter, "onMouseEnter", 0, &[]);
event_method!(on_mouse_leave, "onMouseLeave", 0, &[]);
event_method!(
    on_mouse_move,
    "onMouseMove",
    3,
    &[("x", 0), ("y", 1), ("shift", 2)]
);
event_method!(
    on_mouse_up,
    "onMouseUp",
    4,
    &[("x", 0), ("y", 1), ("button", 2), ("shift", 3)]
);
event_method!(
    on_mouse_wheel,
    "onMouseWheel",
    4,
    &[("shift", 0), ("delta", 1), ("x", 2), ("y", 3)]
);
event_method!(on_multi_touch, "onMultiTouch", 0, &[]);
event_method!(on_node_disabled, "onNodeDisabled", 0, &[]);
event_method!(on_node_enabled, "onNodeEnabled", 0, &[]);
event_method!(on_paint, "onPaint", 0, &[]);
event_method!(
    on_search_next_focusable,
    "onSearchNextFocusable",
    1,
    &[("layer", 0)]
);
event_method!(
    on_search_prev_focusable,
    "onSearchPrevFocusable",
    1,
    &[("layer", 0)]
);
event_method!(
    on_touch_down,
    "onTouchDown",
    5,
    &[("x", 0), ("y", 1), ("cx", 2), ("cy", 3), ("id", 4)]
);
event_method!(
    on_touch_move,
    "onTouchMove",
    5,
    &[("x", 0), ("y", 1), ("cx", 2), ("cy", 3), ("id", 4)]
);
event_method!(
    on_touch_rotate,
    "onTouchRotate",
    6,
    &[
        ("startangle", 0),
        ("currentangle", 1),
        ("distance", 2),
        ("cx", 3),
        ("cy", 4),
        ("flag", 5),
    ]
);
event_method!(
    on_touch_scaling,
    "onTouchScaling",
    5,
    &[
        ("startdistance", 0),
        ("currentdistance", 1),
        ("cx", 2),
        ("cy", 3),
        ("flag", 4),
    ]
);
event_method!(
    on_touch_up,
    "onTouchUp",
    5,
    &[("x", 0), ("y", 1), ("cx", 2), ("cy", 3), ("id", 4)]
);
event_method!(
    on_transition_completed,
    "onTransitionCompleted",
    2,
    &[("dest", 0), ("src", 1)]
);

fn dispatch_event(
    engine: *mut c_void,
    inst: &mut LayerInst,
    objthis: Option<&dyn Dispatch>,
    event_type: &str,
    required_args: usize,
    members: &[EventMember],
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(owner) = inst.action_owner.as_ref() else {
        return Ok(Variant::Void);
    };
    if arguments.len() < required_args {
        return Err(engine_error(format!(
            "Layer.{event_type}: requires {required_args} arguments"
        )));
    }
    let (resolved, ctx) = bound(engine).map_err(engine_error)?;
    let host = resolved.engine();
    if !object_is_valid(host, owner) {
        return Ok(Variant::Void);
    }
    let what = format!("Layer.{event_type}");
    let receiver =
        objthis.ok_or_else(|| engine_error(format!("{what}: the layer receiver is missing")))?;
    let globals = services(&ctx).script_globals();
    let target = retain_receiver(host, &globals, receiver, &what)?;
    dispatch_action_event(
        host,
        receiver,
        ActionEvent {
            owner,
            target: &target,
            what: &what,
            event_type,
        },
        arguments,
        members,
    )?;
    Ok(Variant::Void)
}

/// `Layer.onHitTest(x, y, hit)` - set the layer's hit flag.
///
/// The member requires three arguments and stores the third one's truthiness
/// as the layer's hit flag. The action owner is not called, so the member is
/// a plain setter.
pub(super) fn on_hit_test(
    engine: *mut c_void,
    inst: &mut LayerInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.len() < 3 {
        return Err(engine_error("Layer.onHitTest: requires 3 arguments"));
    }
    let hit = variant_bool(&arguments[2]);
    let (_resolved, ctx) =
        bound(engine).map_err(|_| engine_error("Layer.onHitTest: compat context is not bound"))?;
    let Some(id) = inst.id else {
        return Err(engine_error(
            "Layer.onHitTest: this layer is not constructed",
        ));
    };
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    scene.set_hit_test_accepted(id, hit);
    Ok(Variant::Void)
}
