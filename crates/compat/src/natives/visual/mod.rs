//! Visual native classes: `Window`, `Layer`, `Bitmap`, `Font`, `Timer`.
//!
//! Behavioral reference: `main`'s `crates/tvp-visual/src/natives/*` (window.rs,
//! layer.rs, bitmap.rs, font.rs, timer.rs) and the old `scene.rs`. This is a
//! reimplementation on the layered API: every class composes the L2
//! `engine_api::Scene` attached through [`CompatServices::scene`] and keeps no
//! engine state of its own. The old code hid that state in process globals;
//! here the per-family **dispatch** state (the id → script-object registries
//! and the `Timer` callback bindings) lives in [`CompatServices::state`]
//! (doc 08 §3.1); the generic input state and the timer schedule are L2 state
//! (`engine_api::InputState`, `engine_api::TimerState`) attached to
//! the services, and the per-object state lives in the native instance
//! payload.
//!
//! # Architecture
//!
//! The native class is constructed by `new Window()` / `new Layer(...)` /
//! ...; the **class-name method** (`Window`, `Layer`, ...) is the constructor
//! hook and returns the new scene id (the reference wrappers use it). The
//! instance payload holds the scene id; all persistent state is read and
//! written through the L2 [`Scene`] API, so the model is never duplicated.
//!
//! Cross-object properties (`Window.primaryLayer`, `Layer.parent`,
//! `Layer.window`, `Layer.children`, ...) return real TJS objects. The mapping
//! scene id → retained script object is the [`ObjectRegistry`] in
//! [`VisualState`]; each class registers its `objthis` at construction and
//! removes it on destroy.
//!
//! # Implemented
//!
//! * `Window`: constructor, `close`, `bringToFront`, `update`, `add`,
//!   `remove`, `setSize`, `setInnerSize`, `setPos`, `setMinSize`,
//!   `setMaxSize`, `setZoom`, `showModal`, `setMaskRegion`,
//!   `removeMaskRegion`, `hideMouseCursor`,
//!   `postInputEvent`, `getTouchPoint`, `getTouchVelocity`; properties `id`,
//!   `visible`, `caption`, `width`,
//!   `height`, `innerWidth`, `innerHeight`, `minWidth`, `minHeight`,
//!   `maxWidth`, `maxHeight`, `left`, `top`, `focusable`, `zoomNumer`,
//!   `zoomDenom`, `fullScreen`, `mainWindow`, `focusedLayer`, `primaryLayer`,
//!   `touchPointCount`, `waitVSync`, `enableTouch`, `hintDelay`,
//!   `mouseCursorState`, `imeMode`, `useMouseKey`, `trapKey`.
//! * `Layer`: constructor, `setPos`, `setSize`, `setSizeToImageSize`,
//!   `setImagePos`, `setImageSize`, `assignImages`,
//!   `copyFromBitmapToMainImage`, `independMainImage`, `bringToFront`,
//!   `getLayerAt`, `focus`, `update`, `setClip`,
//!   `getProvincePixel`, `setProvincePixel`, `fillRect`; the full property
//!   set used by KAG (`visible`, `opacity`, `width`, `height`, `left`, `top`,
//!   `type`, `hasImage`, the buffer/pitch properties, `absolute`/`order`,
//!   `cursorX`/`cursorY`, hit/attention/clip/focus properties, `window`,
//!   `parent`, `children`, `font`, ...).
//! * `Bitmap`: constructor, `getPixel`, `setPixel`, `getMaskPixel`,
//!   `setMaskPixel`, `independ`, `setSize`, `copyFrom`; properties `width`,
//!   `height`, `buffer`, `bufferForWrite`, `bufferPitch`, `loading`.
//! * `Font`: constructor; properties `face`, `height`, `color`, `bold`,
//!   `italic`, `strikeout`, `underline`, `angle`, `faceIsFileName`.
//! * `Timer`: constructor, `onTimer`; properties `interval`, `enabled`,
//!   `capacity`, `mode`; [`timer_posts_poll`] delivers the queued `onTimer`
//!   events through the object's `onTimer` member (so a script subclass
//!   override runs), and [`timer_poll`] delivers the same events for a host
//!   that advances the registry itself.
//!
//! # Deliberately deferred
//!
//! These members are **not registered** (calling them raises a TJS "member
//! not found", never a silent stub):
//!
//! * `Layer.colorize` / `Layer.noise` and the remaining `operate*`/`blend*`
//!   pile variants — L2 `engine_api::layer_ops` already implements the math
//!   (`colorize`, `noise`, `operate_rect`, ...); wiring them here is a
//!   mechanical follow-up rather than a missing primitive.
//!
//! # Timer polling
//!
//! The L2 `engine_api::TimerState` registry is advanced by the engine's frame
//! clock; its callbacks only queue `onTimer` events. [`timer_posts_poll`]
//! delivers those queued events and is the first step of the frame body
//! (`compat::frame::run_frame_body`). [`timer_poll`] delivers the same events
//! for a host or a test that advances the registry itself, and reports whether
//! any timer remains armed. Both are `pub` free functions (like
//! `system::continuous_handler_poll`) so the host can wire them without the
//! natives exposing anything else; the dispatch itself stays in L3.
#![allow(unsafe_code)]

use crate::{CompatCtx, CompatError};

mod bitmap;
pub(crate) use bitmap::{
    COLOR_KEY_NONE, PendingLoad, image_candidates, load_cached_storage_image, resolve_pending_load,
    resolved_image_name, set_index_plane_decoder, submit_pending_load,
};
pub(crate) mod common;
pub(crate) use common::{ObjectKind, duplicate_object, swap_red_blue};
pub(crate) use layer::{
    LayerExtras, LayerIndex, LayerInst, TransitionRuntimeState, clear_layer_focus, focus_layer,
    focus_layer_in_input_domain, from_native,
};
pub(crate) use timer::TimerPosts;
pub(crate) use window::WindowInst;
mod draw_device;
mod font;
mod layer;
mod timer;
mod window;

pub use timer::timer_poll;
// The frame body's own drain of the queued `onTimer` events: the frame body
// runs it, no host calls it.
pub(crate) use timer::timer_posts_poll;

/// The number of live `Timer` bindings in the dispatch state.
///
/// A host diagnostic: a binding is removed by the timer's destroy callback, so
/// a count that grows across create/drop cycles is a retention leak.
pub(crate) fn timer_count(services: &crate::CompatServices) -> usize {
    timer::binding_count(services)
}
// The tree-owner / frame-body hand-offs: the L4 frame body drains the host
// requests, advances transitions and composites the script-cached layers from
// its `frame_tail` step.
pub use layer::{
    advance_self_updating_transitions, advance_transitions, advance_transitions_timed, paint_poll,
    refresh_cached_layers, take_capture_releases,
};
pub use window::{take_bring_to_front_requests, take_update_requests};

/// Register the visual classes.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    window::register_window_class(ctx)?;
    // The draw-device classes are attached to the `Window` class object, so
    // `Window` must exist first.
    draw_device::register_draw_devices(ctx)?;
    layer::register_layer_class(ctx)?;
    bitmap::register_bitmap_class(ctx)?;
    font::register_font_class(ctx)?;
    timer::register_timer_class(ctx)?;
    Ok(())
}
