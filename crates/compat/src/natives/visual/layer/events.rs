//! `Layer` event-handler members (group 2, plus the focus/transition
//! handlers).
//!
//! The reference declares these as native methods
//! (`TJS_BEGIN_NATIVE_METHOD_DECL(onClick)` …) that forward to the action
//! owner. The L3 event adapter / `BitmapLayerTreeOwner` (a separate agent)
//! dispatches them by name at runtime, so they are registered here as
//! assignable instance methods with a no-op default — exactly the same shape
//! `Timer.onTimer` and `MenuItem.onClick` use. A script override
//! (`layer.onClick = function …`) shadows the method; the adapter resolves
//! the object member by name and calls it.
//!
//! `onHitTest` is the one member that is not a no-op: the member is a plain
//! setter for the layer's hit flag, and the hit test reads that flag back
//! after it delivered the event, so the member is written out here.
//!
//! Argument counts follow the reference exactly: every handler builds its
//! event object behind `TVP_ACTION_INVOKE_BEGIN(argnum, …)`
//! (`reference/cpp/core/base/EventIntf.h:208-211`), whose first statement is
//! `if(numparams < (argnum)) return TJS_E_BADPARAMCOUNT;`. The check sits
//! inside `if(obj.Object)` on the action owner
//! (`reference/cpp/core/visual/LayerIntf.cpp:9970-9984`), and a normally
//! constructed layer always has one: the reference constructor stores
//! `ActionOwner = param[0]` (`LayerIntf.cpp:476`), i.e. the window object
//! passed to `new Layer(window, parent)`. The one exception is `onHitTest`,
//! whose check is unconditional (`LayerIntf.cpp:9960-9961`). Handlers with
//! `argnum == 0` (`onPaint`, `onMouseEnter`, …) can never fail the check.

use std::ffi::c_void;

use tjs::vm::runtime::object::ObjectError;
use tjs::vm::runtime::variant::Variant;

use super::super::common::scene_mut;
use super::{LayerInst, bound};
use crate::native_util::{engine_error, variant_bool};

/// Define one event handler method with its reference `TVP_ACTION_INVOKE_BEGIN`
/// argument count.
macro_rules! event_method {
    ($name:ident, $method:literal, 0) => {
        pub(super) fn $name(
            _engine: *mut c_void,
            _inst: &mut LayerInst,
            _arguments: &[Variant],
        ) -> Result<Variant, ObjectError> {
            Ok(Variant::Void)
        }
    };
    ($name:ident, $method:literal, $argnum:expr) => {
        pub(super) fn $name(
            _engine: *mut c_void,
            _inst: &mut LayerInst,
            arguments: &[Variant],
        ) -> Result<Variant, ObjectError> {
            if arguments.len() < $argnum {
                return Err(engine_error(concat!(
                    "Layer.",
                    $method,
                    ": requires ",
                    stringify!($argnum),
                    " arguments"
                )));
            }
            Ok(Variant::Void)
        }
    };
}

// The argument counts are the reference `TVP_ACTION_INVOKE_BEGIN(n, …)`
// literals (`reference/cpp/core/visual/LayerIntf.cpp:9944-10472`); each is
// paired with the member the reference registers at the same site.
event_method!(on_before_focus, "onBeforeFocus", 3);
event_method!(on_blur, "onBlur", 1);
event_method!(on_click, "onClick", 2);
event_method!(on_double_click, "onDoubleClick", 2);
event_method!(on_focus, "onFocus", 1);
event_method!(on_key_down, "onKeyDown", 3);
event_method!(on_key_press, "onKeyPress", 2);
event_method!(on_key_up, "onKeyUp", 3);
event_method!(on_mouse_down, "onMouseDown", 4);
event_method!(on_mouse_enter, "onMouseEnter", 0);
event_method!(on_mouse_leave, "onMouseLeave", 0);
event_method!(on_mouse_move, "onMouseMove", 3);
event_method!(on_mouse_up, "onMouseUp", 4);
event_method!(on_mouse_wheel, "onMouseWheel", 4);
event_method!(on_multi_touch, "onMultiTouch", 0);
event_method!(on_node_disabled, "onNodeDisabled", 0);
event_method!(on_node_enabled, "onNodeEnabled", 0);
event_method!(on_paint, "onPaint", 0);
event_method!(on_search_next_focusable, "onSearchNextFocusable", 1);
event_method!(on_search_prev_focusable, "onSearchPrevFocusable", 1);
event_method!(on_touch_down, "onTouchDown", 5);
event_method!(on_touch_move, "onTouchMove", 5);
event_method!(on_touch_rotate, "onTouchRotate", 6);
event_method!(on_touch_scaling, "onTouchScaling", 5);
event_method!(on_touch_up, "onTouchUp", 5);
event_method!(on_transition_completed, "onTransitionCompleted", 2);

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
