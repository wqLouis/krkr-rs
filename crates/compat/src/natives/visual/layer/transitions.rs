//! `Layer` transitions (group 3): `beginTransition` / `stopTransition`.
//!
//! Reference: the native `beginTransition`/`stopTransition` members and
//! `tTJSNI_BaseLayer::StartTransition` / `InternalStopTransition`
//! (`reference/cpp/core/visual/LayerIntf.cpp:7770-8058`, `:9815-9858`) and
//! the L2 transition state machine they drive. The transition state
//! is stored per layer in [`LayerExtras`](super::LayerExtras);
//! [`advance_transitions`] is the frame step the frame body calls (it
//! advances the machine by the frame's elapsed milliseconds, stops
//! transitions the reference stops per tick, and fires
//! `onTransitionCompleted`). [`advance_self_updating_transitions`] is the
//! post-projection step for transitions whose destination was drawn.
//!
//! `onTransitionCompleted` itself is a no-op assignable handler (see
//! [`super::events`]); [`advance_transitions`] / [`end_transition`]
//! dispatch it by name on the destination layer object, so a script
//! subclass override wins — the reference fires it as a synchronous event
//! at the destination's owner (`LayerIntf.cpp:8000-8015`).
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::rc::Rc;
use std::time::Instant;

use crate::engine_api::Scene;
use crate::engine_api::{
    DecodedImageMode, EffectDraw, RuleMask, ScrollFrom, ScrollStay, Trans, TransError, TransKind,
};
use tjs::vm::runtime::object::{Dispatch, MemberFlags, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::Variant;
use tjs::{DetachedValue, TjsValue};

use super::super::bitmap::{COLOR_KEY_NONE, load_cached_storage_image};
use super::super::common::{ObjectKind, duplicate_object, scene_mut, scene_ref};
use super::{
    LayerInst, LayerTransition, bound, engine_error, layer_id, object_argument_id, option_object,
    variant_text, variant_truthy,
};
use crate::collections::Map;
use crate::native_util::services;
use crate::natives::system::{frame_clock_ms, tjs_string_to_real};
use crate::natives::tjsnum::tjs_string_to_integer;

/// Per-transition state that is not part of the parent's `LayerTransition`:
/// the script-driven update mode, the retained tick callback and what the
/// transition has already reported.
#[derive(Default)]
pub(crate) struct TransitionRuntimeState {
    entries: Map<u32, TransitionRuntime>,
}

struct TransitionRuntime {
    self_update: bool,
    callback: Option<DetachedValue>,
    /// Whether the cross-fade that stands in for a kind that cannot draw has
    /// been reported.
    cross_fade_reported: bool,
    /// Whether a frame that was not drawn has been reported.
    skipped_reported: bool,
}

/// `Layer.beginTransition(name [, withchildren [, transwith [, options]]])`.
///
/// The order of error precedence:
///
/// 1. the transition source is required and must be a `Layer`
///    (`TVPSpecifyLayer`);
/// 2. a layer already inside a transition is rejected
///    (`TVPCurrentTransitionMustBeStopping`);
/// 3. a source that is itself transitioning *from this* layer is rejected
///    (`TVPTransitionMutualSource`);
/// 4. the provider checks the source sizes and then parses and validates its
///    options while the script is inside the call; `time` is required and a
///    missing or non-numeric value raises;
/// 5. without children both endpoints must have a main image.
///
/// The options object's `selfupdate` and `callback` members are captured
/// before the transition is registered.
///
/// `withchildren` defaults to `true` and selects the whole layer tree:
/// caching is enabled for both layers and each frame blends the fully
/// rendered subtrees. Without it the main images are blended.
pub(super) fn begin_transition(
    engine: *mut c_void,
    payload: &LayerInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.is_empty() {
        return Err(engine_error("Layer.beginTransition requires a name"));
    }
    let id = layer_id(payload, "beginTransition")?;
    let (host, ctx) = bound(engine).map_err(engine_error)?;
    let result: Result<(), String> = (|| {
        let name = variant_text(&arguments[0]);
        // `withchildren` defaults to true; a `void` argument keeps the
        // default.
        let with_children = match arguments.get(1) {
            Some(value) if !matches!(value, Variant::Void) => variant_truthy(value),
            _ => true,
        };
        // The transition source is required by the reference
        // (`TVPSpecifyLayer`); an object of another class or an unresolvable
        // one is the same rejection.
        let source = match arguments.get(2) {
            Some(value) if matches!(value, Variant::Object(_)) => object_argument_id(
                host.engine(),
                value,
                &["Layer"],
                "Layer.beginTransition: transwith is not a Layer",
            )
            .ok()
            .flatten()
            .ok_or_else(|| "Layer.beginTransition: transwith is not a Layer".to_string())?,
            _ => return Err("Layer.beginTransition: transwith is required".into()),
        };
        // The options object is retained once for every reader below, and
        // its raw dispatch is kept for the members whose value is code.
        let option_value = arguments.get(3);
        let options = option_object(host.engine(), option_value)?;
        let option_dispatch = match option_value {
            Some(Variant::Object(closure)) => closure.object().cloned(),
            _ => None,
        };
        // `StartTransition` rejects a second transition on the same layer up
        // front, then the mutual-source cycle.
        {
            let extras = services(&ctx).layer_extras();
            if extras.transitions.contains_key(&id) {
                return Err(
                    "Layer.beginTransition: a transition is already running on this layer \
                     (reference: TVPCurrentTransitionMustBeStopping)"
                        .into(),
                );
            }
            if extras
                .transitions
                .get(&source)
                .is_some_and(|entry| entry.source == id)
            {
                return Err(
                    "Layer.beginTransition: the transition source is already transitioning \
                     from this layer (reference: TVPTransitionMutualSource)"
                        .into(),
                );
            }
        }
        let scene = scene_ref(&ctx)?;
        let Some(dest_layer) = scene.layer(id) else {
            return Err("Layer.beginTransition: this layer no longer exists".into());
        };
        let source_layer = scene
            .layer(source)
            .ok_or_else(|| "Layer.beginTransition: transwith is not a Layer".to_string())?;
        // The provider receives the source sizes: the layer rects when the
        // whole subtree is transitioned, the MainImage sizes otherwise.
        let (dest_size, source_size) = if with_children {
            (
                Some((dest_layer.rect.w, dest_layer.rect.h)),
                Some((source_layer.rect.w, source_layer.rect.h)),
            )
        } else {
            (main_image_size(scene, id), main_image_size(scene, source))
        };
        // The provider's up-front size check runs before it parses options.
        if let (Some(dest_size), Some(source_size)) = (dest_size, source_size)
            && dest_size != source_size
        {
            return Err(format!(
                "Layer.beginTransition: transition source size mismatch: destination \
                 {}x{}, source {}x{}",
                dest_size.0, dest_size.1, source_size.0, source_size.1
            ));
        }
        let has_images = dest_layer.bitmap.is_some() && source_layer.bitmap.is_some();
        let mut trans = build_transition(&ctx, host.engine(), &name, options.as_ref(), dest_size)?;
        // The mix the transition runs is the one the destination's own alpha
        // handling selects, and the destination's type decides that. The type
        // is read once, when the transition starts, and holds for the whole
        // run.
        trans.dest_alpha = super::blend::dest_alpha(dest_layer.blend);
        // The transition's elapsed time is the difference between the
        // engine's clock and the tick it starts at, so the phase follows the
        // clock rather than the frames that happen to run.
        // SAFETY: the caller resolved `ctx` from the installed binding.
        let services = unsafe { ctx.services() };
        let start_tick = frame_clock_ms(services).map_err(|error| error.to_string())?;
        trans.start_at(start_tick);
        // Without children both endpoints must have a main image. The
        // provider parses its options first, so a missing `time` wins over
        // this check.
        if !with_children && !has_images {
            return Err(
                "Layer.beginTransition: Transition source and destination must have image".into(),
            );
        }
        let (self_update, callback) =
            transition_options(host.engine(), options.as_ref(), option_dispatch.as_ref())?;
        // Caching is enabled for both layers while a whole-subtree transition
        // runs; the frame step renders each subtree into its cache. Without
        // children the frame step blends the two main images into the
        // destination's self image, which the layer keeps drawing beside its
        // live children.
        if with_children {
            let scene = scene_mut(&ctx)?;
            scene.inc_cache_enabled_count(id);
            scene.inc_cache_enabled_count(source);
        }
        // SAFETY: the caller resolved `ctx` from the installed binding.
        let mut extras = unsafe { ctx.services() }.layer_extras();
        extras.transitions.insert(
            id,
            LayerTransition {
                trans,
                source,
                with_children,
            },
        );
        // SAFETY: see above.
        let mut runtime = unsafe { ctx.services() }.transition_runtime();
        runtime.entries.insert(
            id,
            TransitionRuntime {
                self_update,
                callback,
                cross_fade_reported: false,
                skipped_reported: false,
            },
        );
        Ok(())
    })();
    result.map_err(engine_error)?;
    Ok(Variant::Void)
}

/// `stopTransition()`.
///
/// The reference's `StopTransition` runs the full `InternalStopTransition`
/// teardown even for a manually stopped transition
/// (`LayerIntf.cpp:8033-8036`, `:7950-8031`): the `ttExchange` layer
/// exchange happens and `onTransitionCompleted` is fired synchronously —
/// this forwards to [`end_transition`], which does both. The event is
/// gated by the source being alive (`transsrcalive`, `:7997-8004`), so a
/// transition whose source was invalidated completes silently.
pub(super) fn layer_stop_transition(
    engine: *mut c_void,
    inst: &mut LayerInst,
    _arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(id) = inst.id else {
        return Err(crate::native_util::engine_error(
            "Layer.stopTransition: this layer is not constructed",
        ));
    };
    let (_host, ctx) = bound(engine).map_err(|_| {
        crate::native_util::engine_error("Layer.stopTransition: compat context is not bound")
    })?;
    let source = {
        // SAFETY: the caller resolved `ctx` from the installed binding.
        unsafe { ctx.services() }
            .layer_extras()
            .transitions
            .get(&id)
            .map(|entry| entry.source)
    };
    match source {
        Some(source) => {
            // `InternalStopTransition`'s `transsrcalive` gate
            // (LayerIntf.cpp:7997-8004): a source that has been invalidated
            // suppresses the event but still runs the exchange.
            let event = object_alive(&ctx, ObjectKind::Layer, source);
            end_transition(&ctx, id, source, event);
        }
        // `InternalStopTransition` only acts while `InTransition`
        // (LayerIntf.cpp:7950): stopping a layer without a transition is a
        // silent no-op.
        None => log::debug!("Layer.stopTransition: layer {id} had no active transition"),
    }
    Ok(Variant::Void)
}

/// A layer's main-image size in pixels, or `None` when it has no image.
fn main_image_size(scene: &Scene, id: u32) -> Option<(u32, u32)> {
    scene
        .layer(id)
        .and_then(|layer| layer.bitmap)
        .and_then(|bitmap| bitmap_size(scene, bitmap))
}

/// The size of the bitmap `id` in pixels.
fn bitmap_size(scene: &Scene, id: u32) -> Option<(u32, u32)> {
    scene.bitmap(id).map(|bitmap| (bitmap.width, bitmap.height))
}

/// Build the L2 transition for a script name.
///
/// The names are the engine's own providers (`crossfade`, `scroll`,
/// `universal`, `mask`) plus the seven `extrans.dll` providers, matched the
/// way the reference's provider table is looked up: an exact, case-sensitive
/// `ttstr` hash key with no silent fallback in this port
/// (`TVPFindTransHandlerProvider`, `reference/cpp/core/visual/TransIntf.cpp:296-299,331-341`
/// — the reference falls back to `crossfade` with a message box on a miss;
/// a reported fallback to the cross-fade here).
///
/// An empty method name is the KAG default: a transition whose `method` is
/// `""` (the `normal`/`500sec`/`300secNosync` entries in the game's
/// `transitions` table) resolves to the reference's `crossfade` fallback,
/// so it maps to [`TransKind::CrossFade`] rather than being treated as an
/// unknown name.
///
/// Defaults are the reference's (`wave.cpp:327-331`, `mosaic.cpp:436-445`,
/// `turn.cpp:555-563`, `rotatetrans.cpp:183-193,284-291,453-465`,
/// `ripple.cpp:1574-1627`); every option is read through
/// [`options_number`] / [`options_text`] and validated inside L2, so an
/// out-of-range value is a typed error rather than a silent clamp.
///
/// `dest_size` is the destination main-image size — the reference's `src1`
/// (`LayerIntf.cpp:7827-7831`) — used where a provider validates an option
/// against the image (`ripple.cpp:1598-1627`).
fn build_transition(
    ctx: &crate::CompatCtx,
    host: &tjs::Tjs2Engine,
    name: &str,
    options: Option<&DetachedValue>,
    dest_size: Option<(u32, u32)>,
) -> Result<Trans, String> {
    let time = || options_duration(host, options);
    match name {
        // `""` is the KAG default method; `TVPFindTransHandlerProvider`
        // misses the empty key and falls back to `crossfade`
        // (`reference/cpp/core/visual/TransIntf.cpp:331-341`).
        "crossfade" | "fade" | "" => Trans::cross_fade(time()?).map_err(|error| error.to_string()),
        "scroll" | "slide" | "push" => {
            let duration = time()?;
            let from = scroll_from(host, options)?;
            let stay = scroll_stay(host, options)?;
            Trans::scroll(duration, from, stay).map_err(|error| error.to_string())
        }
        "universal" => {
            // The universal provider reads `time` first, then `vague`
            // (default 64) and a required `rule` image.
            let duration = time()?;
            let vague = option_int(host, options, &["vague"])?.unwrap_or(64);
            let rule = rule_mask(ctx, host, options)?;
            Trans::universal(duration, vague, rule).map_err(|error| error.to_string())
        }
        "mask" => {
            // The reference's `universal` with a hard threshold.
            let duration = time()?;
            let rule = rule_mask(ctx, host, options)?;
            Trans::mask(duration, rule).map_err(|error| error.to_string())
        }
        "wave" => {
            let duration = time()?;
            Trans::new(
                TransKind::Wave {
                    max_height: option_int(host, options, &["maxh"])?.unwrap_or(50),
                    max_omega: option_float(host, options, &["maxomega"])?.unwrap_or(0.2),
                    background1: option_color(host, options, &["bgcolor1"])?.unwrap_or(0),
                    background2: option_color(host, options, &["bgcolor2"])?.unwrap_or(0),
                    wave_type: option_int(host, options, &["wavetype"])?.unwrap_or(0),
                },
                duration,
            )
            .map_err(|error| error.to_string())
        }
        "mosaic" => {
            let duration = time()?;
            Trans::new(
                TransKind::Mosaic {
                    max_size: option_int(host, options, &["maxsize"])?.unwrap_or(30),
                },
                duration,
            )
            .map_err(|error| error.to_string())
        }
        "turn" => {
            let duration = time()?;
            Trans::new(
                TransKind::Turn {
                    background: option_color(host, options, &["bgcolor"])?.unwrap_or(0),
                },
                duration,
            )
            .map_err(|error| error.to_string())
        }
        "rotatezoom" => {
            let duration = time()?;
            Trans::new(
                TransKind::RotateZoom {
                    factor: option_float(host, options, &["factor"])?.unwrap_or(1.0),
                    accel: option_float(host, options, &["accel"])?.unwrap_or(0.0),
                    twist: option_float(host, options, &["twist"])?.unwrap_or(2.0),
                    twist_accel: option_float(host, options, &["twistaccel"])?.unwrap_or(-2.0),
                    center: rotation_center(host, options, dest_size)?,
                },
                duration,
            )
            .map_err(|error| error.to_string())
        }
        "rotatevanish" => {
            let duration = time()?;
            Trans::new(
                TransKind::RotateVanish {
                    accel: option_float(host, options, &["accel"])?.unwrap_or(2.0),
                    twist: option_float(host, options, &["twist"])?.unwrap_or(2.0),
                    twist_accel: option_float(host, options, &["twistaccel"])?.unwrap_or(2.0),
                    center: rotation_center(host, options, dest_size)?,
                },
                duration,
            )
            .map_err(|error| error.to_string())
        }
        "rotateswap" => {
            // The reference's `rotateswap` provider reads only `time`,
            // `bgcolor` and `twist` (`rotatetrans.cpp:453-465`) — it has no
            // `centerx`/`centery` option, so a supplied centre is dropped
            // here instead of moving the pivot.
            let duration = time()?;
            Trans::new(
                TransKind::RotateSwap {
                    background: option_color(host, options, &["bgcolor"])?.unwrap_or(0),
                    twist: option_float(host, options, &["twist"])?.unwrap_or(1.0),
                    center: None,
                },
                duration,
            )
            .map_err(|error| error.to_string())
        }
        "ripple" => {
            // The ripple provider reads `time` first, then validates its
            // options in its start step.
            let duration = time()?;
            let center = rotation_center(host, options, dest_size)?;
            // `ripple` validates its options in `StartTransition` in this
            // order (`ripple.cpp:1596-1627`): centre inside the image, then
            // `rwidth`, `roundness` and the `maxdrift` range (all three
            // inside L2's construction checks), then `maxdrift` below both
            // image dimensions. The size-dependent halves run here so they
            // surface during `beginTransition`, like the reference.
            if let Some((width, height)) = dest_size {
                let (center_x, center_y) =
                    center.unwrap_or(((width >> 1) as i32, (height >> 1) as i32));
                if center_x < 0
                    || center_y < 0
                    || center_x as u32 >= width
                    || center_y as u32 >= height
                {
                    return Err(
                        "invalid transition option centerx: centerx and centery must be inside \
                         the source image"
                            .to_string(),
                    );
                }
            }
            let max_drift = option_int(host, options, &["maxdrift"])?.unwrap_or(24);
            let trans = Trans::new(
                TransKind::Ripple {
                    center,
                    map_width: option_int(host, options, &["rwidth"])?.unwrap_or(128),
                    roundness: option_float(host, options, &["roundness"])?.unwrap_or(1.0) as f32,
                    speed: option_float(host, options, &["speed"])?.unwrap_or(6.0) as f32,
                    max_drift,
                },
                duration,
            )
            .map_err(|error| error.to_string())?;
            // `Trans::new` already rejected a `maxdrift` outside `0..=127`,
            // so the remaining failure is the size bound.
            if let Some((width, height)) = dest_size
                && ((max_drift as u32) >= width || (max_drift as u32) >= height)
            {
                return Err(
                    "invalid transition option maxdrift: maxdrift must be lesser than both image \
                     width and height"
                        .to_string(),
                );
            }
            Ok(trans)
        }
        other => {
            // A name no provider answers is drawn as the cross-fade, the way
            // the provider lookup falls back, and the fallback is reported.
            log::warn!(
                "compat.layer: an unknown transition is drawn as a cross-fade \
                 transition={other} fallback=crossfade"
            );
            Ok(Trans::cross_fade(time()?)
                .map_err(|error| error.to_string())?
                .with_fallback())
        }
    }
}

/// Load the `rule` option as an 8-bit rule graphic.
///
/// Reference: `tTVPUniversalTransHandlerProvider::StartTransition` →
/// `imagepro->LoadImage(rulename, 8, …)` (`TransIntf.cpp:812-821`), which
/// decodes the graphic in `glmGrayscale` and tiles it when it is smaller
/// than the source (`GraphicsLoaderIntf.cpp:1689-1696`). L3 reads it
/// through the same storage + image-decoder pair `Layer.loadImages` uses,
/// then hands the grayscale to L2 as a [`RuleMask`].
///
/// The load goes through the scene's decoded-image cache — the same cache
/// `Layer.loadImages` uses — so a repeated transition with the same rule
/// decodes it once. The colour key is the port's `COLOR_KEY_NONE`: the
/// graphic keeps its own alpha, and the rule's grayscale comes from the
/// decoded pixels.
fn rule_mask(
    ctx: &crate::CompatCtx,
    host: &tjs::Tjs2Engine,
    options: Option<&DetachedValue>,
) -> Result<RuleMask, String> {
    let name = options_text(host, options, "rule").ok_or_else(|| {
        "Layer.beginTransition: this transition requires a `rule` image \
         (reference: TVPSpecifyOption)"
            .to_string()
    })?;
    // The rule graphic goes through the same decoded-image cache as every
    // other load, so a repeated transition does not decode it again.
    let image = load_cached_storage_image(ctx, &name, COLOR_KEY_NONE, DecodedImageMode::Full)
        .map_err(|error| error.message())?;
    RuleMask::from_rgba(image.width, image.height, &image.rgba).map_err(|error| error.to_string())
}

/// An integer option (`tjs_int` in the reference).
fn option_int(
    host: &tjs::Tjs2Engine,
    options: Option<&DetachedValue>,
    names: &[&str],
) -> Result<Option<i32>, String> {
    Ok(options_number(host, options, names)?.map(|value| value as i32))
}

/// A real option (`double` in the reference).
fn option_float(
    host: &tjs::Tjs2Engine,
    options: Option<&DetachedValue>,
    names: &[&str],
) -> Result<Option<f64>, String> {
    options_number(host, options, names)
}

/// A colour option (`tjs_uint32` in the reference, `0xAARRGGBB`).
fn option_color(
    host: &tjs::Tjs2Engine,
    options: Option<&DetachedValue>,
    names: &[&str],
) -> Result<Option<i64>, String> {
    Ok(options_number(host, options, names)?.map(|value| value as i64))
}

/// The `centerx`/`centery` pair shared by the rotate and ripple providers.
///
/// The reference reads the two options independently and defaults each to
/// half the source-1 (destination) size (`ripple.cpp:1574,1593-1596`,
/// `rotatetrans.cpp:186-187,206-209`), so supplying one without the other
/// is legal here too: the missing side takes the reference default from
/// `dest_size`. Returning `None` leaves the default to L2, which computes
/// the same image centre.
fn rotation_center(
    host: &tjs::Tjs2Engine,
    options: Option<&DetachedValue>,
    dest_size: Option<(u32, u32)>,
) -> Result<Option<(i32, i32)>, String> {
    let x = option_int(host, options, &["centerx"])?;
    let y = option_int(host, options, &["centery"])?;
    let missing = || {
        "Layer.beginTransition: centerx/centery needs a destination image to default the other \
         side"
            .to_string()
    };
    match (x, y) {
        (None, None) => Ok(None),
        (Some(x), Some(y)) => Ok(Some((x, y))),
        (Some(x), None) => dest_size
            .map(|(_, height)| Some((x, (height / 2) as i32)))
            .ok_or_else(missing),
        (None, Some(y)) => dest_size
            .map(|(width, _)| Some(((width / 2) as i32, y)))
            .ok_or_else(missing),
    }
}

/// The `from` option of `scroll`: a number (`tTVPScrollTransFrom`,
/// `TransIntf.h:118`) or the port's string alias.
fn scroll_from(
    host: &tjs::Tjs2Engine,
    options: Option<&DetachedValue>,
) -> Result<ScrollFrom, String> {
    match options_number(host, options, &["from"])? {
        // The reference casts the number straight to the enum
        // (`TransIntf.cpp:1097-1102`); an out-of-range value has no
        // reference meaning, so it is a typed error here.
        Some(value) => match value as i32 {
            0 => Ok(ScrollFrom::Left),
            1 => Ok(ScrollFrom::Top),
            2 => Ok(ScrollFrom::Right),
            3 => Ok(ScrollFrom::Bottom),
            other => Err(format!(
                "Layer.beginTransition: invalid transition option from: {other} is not a \
                 tTVPScrollTransFrom value (0..3)"
            )),
        },
        // Compat extension: a string direction (the reference only reads a
        // number here; a non-numeric string converts to 0 = `sttLeft`).
        None => Ok(options_text(host, options, "from")
            .map(|value| scroll_from_text(&value))
            .unwrap_or(ScrollFrom::Left)),
    }
}

/// The `stay` option of `scroll`: a number (`tTVPScrollTransStay`,
/// `TransIntf.h:119`) or the port's string alias.
fn scroll_stay(
    host: &tjs::Tjs2Engine,
    options: Option<&DetachedValue>,
) -> Result<ScrollStay, String> {
    match options_number(host, options, &["stay"])? {
        // Numeric cast like [`scroll_from`] (`TransIntf.cpp:1104-1108`).
        Some(value) => match value as i32 {
            0 => Ok(ScrollStay::NoStay),
            1 => Ok(ScrollStay::StayDest),
            2 => Ok(ScrollStay::StaySrc),
            other => Err(format!(
                "Layer.beginTransition: invalid transition option stay: {other} is not a \
                 tTVPScrollTransStay value (0..2)"
            )),
        },
        None => Ok(options_text(host, options, "stay")
            .map(|value| scroll_stay_text(&value))
            .unwrap_or(ScrollStay::NoStay)),
    }
}

fn scroll_from_text(value: &str) -> ScrollFrom {
    match value.to_ascii_lowercase().as_str() {
        "top" | "up" => ScrollFrom::Top,
        "right" => ScrollFrom::Right,
        "bottom" | "down" => ScrollFrom::Bottom,
        _ => ScrollFrom::Left,
    }
}

fn scroll_stay_text(value: &str) -> ScrollStay {
    match value.to_ascii_lowercase().as_str() {
        "dest" | "destination" => ScrollStay::StayDest,
        "src" | "source" => ScrollStay::StaySrc,
        _ => ScrollStay::NoStay,
    }
}

/// Read the required real-valued `time` option.
///
/// A missing or non-numeric member is an error, and values below 2 are
/// clamped to 2. The cast truncates toward zero before the clamp, so a
/// fractional time runs for its whole-millisecond part.
fn options_duration(
    host: &tjs::Tjs2Engine,
    options: Option<&DetachedValue>,
) -> Result<f64, String> {
    let value = options_time(host, options)
        .ok_or_else(|| "Layer.beginTransition: Specify option time".to_string())?;
    // Non-finite values have no defined `tjs_int64` cast in the reference;
    // they pass through to L2, which rejects them as a typed
    // `InvalidDuration` instead of clamping.
    if !value.is_finite() {
        return Ok(value);
    }
    Ok(value.trunc().max(2.0))
}

/// The numeric `time` member, converted with the engine's integer coercion
/// (a numeric string is accepted, an absent or `void` member is not).
fn options_time(host: &tjs::Tjs2Engine, options: Option<&DetachedValue>) -> Option<f64> {
    let object = options?;
    match host.member(object.raw_id(), "time") {
        Ok(TjsValue::Real(number)) => Some(number),
        Ok(TjsValue::Integer(number)) => Some(number as f64),
        Ok(TjsValue::String(text)) => Some(tjs_string_to_integer(&text) as f64),
        _ => None,
    }
}

/// The `selfupdate`/`callback` members of the options object.
///
/// `selfupdate` is false unless the member is present and non-void, and is
/// read through integer coercion; `callback` is retained only when it is an
/// object/function. A scalar callback is rejected here because the options
/// reader takes its object closure while the script is still inside
/// `beginTransition`; a null closure is retained and fails at the first tick.
fn transition_options(
    host: &tjs::Tjs2Engine,
    options: Option<&DetachedValue>,
    options_object: Option<&Rc<dyn Dispatch>>,
) -> Result<(bool, Option<DetachedValue>), String> {
    let Some(object) = options else {
        return Ok((false, None));
    };
    let Some(options_object) = options_object else {
        return Err("Layer.beginTransition: the options object cannot be read".to_string());
    };
    let self_update = match host.member(object.raw_id(), "selfupdate") {
        Ok(TjsValue::Void) => false,
        Ok(value) => match value {
            TjsValue::Integer(number) => number != 0,
            TjsValue::Real(number) => number != 0.0,
            TjsValue::String(text) => tjs_string_to_integer(&text) != 0,
            TjsValue::Octet(bytes) => !bytes.is_empty(),
            TjsValue::Object | TjsValue::Retained(_) => true,
            TjsValue::Void => false,
        },
        Err(error) => {
            log::debug!("Layer.beginTransition: cannot read option selfupdate: {error}");
            false
        }
    };
    let callback = match option_member(options_object, "callback") {
        Ok(Variant::Void) => None,
        Ok(Variant::Object(closure)) => Some(host.retain_closure(&closure).map_err(|error| {
            format!("Layer.beginTransition: cannot retain the transition callback: {error}")
        })?),
        Ok(other) => {
            return Err(format!(
                "Layer.beginTransition: transition option callback must be a function, got {other:?}"
            ));
        }
        Err(error) => {
            log::debug!("Layer.beginTransition: cannot read option callback: {error}");
            None
        }
    };
    Ok((self_update, callback))
}

/// Read one member of the options object directly, without the engine's
/// member-read receiver binding, and serve an object value's default member
/// when it has one.
fn option_member(object: &Rc<dyn Dispatch>, name: &str) -> Result<Variant, String> {
    let key = TjsString::from(name);
    let value = object
        .prop_get(&key, MemberFlags::NONE, Some(object.as_ref()))
        .map_err(|error| error.to_string())?;
    let Variant::Object(closure) = &value else {
        return Ok(value);
    };
    let Some(held) = closure.object() else {
        return Ok(value);
    };
    let receiver = closure.objthis().unwrap_or(object);
    match held.prop_get_default(Some(receiver.as_ref())) {
        Ok(answer) => Ok(answer),
        Err(
            ObjectError::InvalidType | ObjectError::NotImplemented | ObjectError::InvalidObject,
        ) => Ok(value),
        Err(error) => Err(error.to_string()),
    }
}

/// Call the transition tick callback and convert its result with the
/// integer cast.
fn transition_tick(host: &tjs::Tjs2Engine, callback: &DetachedValue) -> Result<f64, String> {
    let result = host
        .call_detached(callback, &[])
        .map_err(|error| format!("Layer.beginTransition: transition callback failed: {error}"))?;
    match result {
        TjsValue::Void => Ok(0.0),
        TjsValue::Integer(number) => Ok(number as f64),
        TjsValue::Real(number) => Ok(number),
        TjsValue::String(text) => Ok(tjs_string_to_integer(&text) as f64),
        TjsValue::Octet(_) => {
            Err("Layer.beginTransition: transition callback must return a numeric tick".to_string())
        }
        TjsValue::Object | TjsValue::Retained(_) => {
            Err("Layer.beginTransition: transition callback must return a numeric tick".to_string())
        }
    }
}

fn options_number(
    host: &tjs::Tjs2Engine,
    options: Option<&DetachedValue>,
    names: &[&str],
) -> Result<Option<f64>, String> {
    let Some(object) = options else {
        return Ok(None);
    };
    for name in names {
        match host.member(object.raw_id(), name) {
            Ok(TjsValue::Void) => {}
            Ok(TjsValue::Real(number)) => return Ok(Some(number)),
            Ok(TjsValue::Integer(number)) => return Ok(Some(number as f64)),
            Ok(TjsValue::String(text)) => {
                if let Some(number) = numeric_string(&text) {
                    return Ok(Some(number));
                }
            }
            Ok(TjsValue::Octet(_) | TjsValue::Object | TjsValue::Retained(_)) => {
                return Err(format!(
                    "Layer.beginTransition: invalid transition option {name}: value is not a number"
                ));
            }
            Err(error) => {
                return Err(format!(
                    "Layer.beginTransition: cannot read option {name}: {error}"
                ));
            }
        }
    }
    Ok(None)
}

/// The numeric prefix of a string, using the engine's real-number coercion.
/// A non-numeric string yields `None` so the caller can try its textual alias.
fn numeric_string(text: &str) -> Option<f64> {
    let mut rest = text;
    if let Some(stripped) = rest.strip_prefix(['+', '-']) {
        rest = stripped;
    }
    rest = rest.trim_start_matches(' ');
    let starts_number = rest.as_bytes().first().is_some_and(u8::is_ascii_digit);
    let starts_keyword = ["true", "false", "NaN", "Infinity"]
        .iter()
        .any(|keyword| rest.starts_with(keyword));
    if starts_number || starts_keyword {
        Some(tjs_string_to_real(text))
    } else {
        None
    }
}

fn options_text(
    host: &tjs::Tjs2Engine,
    options: Option<&DetachedValue>,
    name: &str,
) -> Option<String> {
    let object = options?;
    match host.member(object.raw_id(), name) {
        Ok(TjsValue::String(text)) => Some(text),
        _ => None,
    }
}

/// Whether a script object of `kind` is still alive (registered and not
/// invalidated).
///
/// The registry entry outlives `invalidate obj;` — the `Layer`/`Window`
/// classes release it only at destroy — so the registration alone does not
/// prove the object is usable. The validity read separates the two: an
/// invalidated object still resolves through the registry and answers that it
/// is no longer valid, which is the shut-down flag that gates both the event
/// and the peer teardown.
fn object_alive(ctx: &crate::CompatCtx, kind: ObjectKind, id: u32) -> bool {
    // SAFETY: the caller resolved `ctx` from the installed binding.
    let host = unsafe { ctx.engine() };
    // The registry entry outlives `invalidate obj;`, so the object is still
    // found after it was invalidated; the validity read is what separates a
    // usable object from a shut-down one.
    let Some(object) = duplicate_object(ctx, host, kind, id) else {
        return false;
    };
    match host.is_valid(object.raw_id()) {
        Ok(valid) => valid,
        Err(error) => {
            log::warn!(
                "compat.layer: transition cannot read the target object {id}'s validity: {error}"
            );
            false
        }
    }
}

/// Whether the draw report contains transition `dest` or its source: a drawn
/// descendant means the layer's subtree was drawn, and a drawn cached ancestor
/// reports the descendants it covered.
fn drawn_signal(scene: &Scene, drawn: &[u32], dest: u32, source: u32) -> bool {
    drawn
        .iter()
        .any(|&id| layer_within(scene, id, dest) || layer_within(scene, id, source))
}

/// Whether `node` is `root` or one of its descendants.
fn layer_within(scene: &Scene, node: u32, root: u32) -> bool {
    let mut current = Some(node);
    while let Some(id) = current {
        if id == root {
            return true;
        }
        current = scene.layer(id).and_then(|layer| layer.parent);
    }
    false
}

/// Advance every active transition to the engine's clock and tear down the
/// finished or stopped ones.
///
/// Each step produces one frame, so a running transition is visible frame by
/// frame. A host that composites the projection records the frame on the layer
/// (`composite_transition`); every other host blends it with [`Trans::apply`]
/// into the destination's transition frame, which the projection draws in place
/// of the subtree and whose children stay inside it. A transition without
/// children blends the two main images into the destination's self image
/// instead, which the projection draws in place of its own image while the
/// children stay live. The frame the transition completes on is released with
/// the caches, and the teardown clears the recorded frame (or the self image).
///
/// Like the reference's per-tick `InvokeTransition`
/// (`LayerIntf.cpp:8047-8061`), a transition whose destination node is no
/// longer visible is stopped at that frame without rendering it
/// (`:8056-8060`), and like its `Invalidate` (`:517-521`) a transition
/// whose destination or source script object has died is torn down without
/// the completion event (`:7997-8004`). The frame body calls this from its
/// `frame_tail` step; the completion handler
/// (`onTransitionCompleted`) is dispatched here through the object member
/// so a script subclass override runs (reference `LayerIntf.cpp:8000-8015`
/// fires the event synchronously on the layer with `(dest, src)`).
///
/// It first runs the frame's `onPaint` dispatch ([`super::paint_poll`]),
/// mirroring the reference's `tTJSNI_BaseLayer::BeforeCompletion`
/// (`LayerIntf.cpp:6390-6404`), which fires the `onPaint` event and then
/// processes the transition in the same pre-draw step.
///
/// A self-updating transition is not stepped here. It is advanced by
/// [`advance_self_updating_transitions`] once the projection reports that its
/// layer was drawn.
///
/// # Errors
///
/// Returns the failure of one transition step as a message; the remaining
/// transitions still advance.
pub fn advance_transitions(ctx: &crate::CompatCtx) -> Result<(), String> {
    advance_transitions_timed(ctx).map(|_| ())
}

/// [`advance_transitions`], with the paint handlers' own duration and the
/// transition step's.
///
/// The frame body takes the two apart because they are different work with
/// different remedies: a paint handler runs the game's own script, while the
/// step blends the transition's endpoints. Returned in milliseconds, in the
/// order the two run.
///
/// # Errors
///
/// Returns the failure as [`advance_transitions`] does.
pub fn advance_transitions_timed(ctx: &crate::CompatCtx) -> Result<(f64, f64), String> {
    let started = Instant::now();
    super::paint_poll(ctx)?;
    let painted = started.elapsed().as_secs_f64() * 1000.0;
    let started = Instant::now();
    advance(ctx, None)?;
    let advanced = started.elapsed().as_secs_f64() * 1000.0;
    Ok((painted, advanced))
}

/// Advance the self-updating transitions whose layer the projection drew.
///
/// `drawn_layers` is the projection's actual emit report, including the
/// descendants covered by a drawn cached ancestor. A transition whose
/// destination or source subtree is in that report performs its step; one that
/// was not drawn keeps its place until a frame draws it.
///
/// # Errors
///
/// Returns the failure of one transition step as a message; the remaining
/// transitions still advance.
pub fn advance_self_updating_transitions(
    ctx: &crate::CompatCtx,
    drawn_layers: &[u32],
) -> Result<(), String> {
    advance(ctx, Some(drawn_layers))
}

fn advance(ctx: &crate::CompatCtx, drawn_layers: Option<&[u32]>) -> Result<(), String> {
    // The transition's phase follows the engine's clock.
    // SAFETY: the caller resolved `ctx` from the installed binding.
    let services = unsafe { ctx.services() };
    let clock_tick = frame_clock_ms(services).map_err(|error| error.to_string())?;
    let active: Vec<(u32, u32, bool)> = {
        // SAFETY: the caller resolved `ctx` from the installed binding.
        let services = unsafe { ctx.services() };
        services
            .layer_extras()
            .transitions
            .iter()
            .map(|(&id, entry)| (id, entry.source, entry.with_children))
            .collect()
    };
    // `(destination, source, fire_event)`.
    let mut ended: Vec<(u32, u32, bool)> = Vec::new();
    for (id, source, with_children) in active {
        // A dead endpoint tears the transition down without the event: both
        // the destination's `Owner` and the source's `Shutdown` gate the
        // dispatch (LayerIntf.cpp:7997-8004).
        if !object_alive(ctx, ObjectKind::Layer, id)
            || !object_alive(ctx, ObjectKind::Layer, source)
        {
            ended.push((id, source, false));
            continue;
        }
        let (self_update, callback) = {
            // SAFETY: see above.
            let services = unsafe { ctx.services() };
            let runtime = services.transition_runtime();
            let Some(entry) = runtime.entries.get(&id) else {
                return Err(format!(
                    "Layer.beginTransition: transition {id} has no runtime state"
                ));
            };
            let callback = match &entry.callback {
                Some(callback) => Some(
                    // SAFETY: see above.
                    unsafe { ctx.engine() }
                        .duplicate_retained(callback.raw_id())
                        .map_err(|error| {
                            format!(
                                "Layer.beginTransition: cannot retain the transition callback: \
                                 {error}"
                            )
                        })?,
                ),
                None => None,
            };
            (entry.self_update, callback)
        };
        match drawn_layers {
            None if self_update => {
                // A self-updating transition is not on the continuous hook:
                // it is stepped by the draw that reports its layer.
                continue;
            }
            None => {}
            Some(_) if !self_update => continue,
            Some(drawn_layers) => {
                let scene = scene_ref(ctx)?;
                if !drawn_signal(scene, drawn_layers, id, source) {
                    continue;
                }
            }
        }
        // The callback supplies the tick before the visibility check.
        let tick = match callback {
            Some(callback) => {
                // SAFETY: see above.
                Some(transition_tick(unsafe { ctx.engine() }, &callback)?)
            }
            None => None,
        };
        // An invisible destination stops at that frame, before rendering
        // (LayerIntf.cpp:8056-8060).
        if !scene_ref(ctx)?.node_visible(id) {
            ended.push((id, source, true));
            continue;
        }
        let done = {
            // SAFETY: see above.
            let services = unsafe { ctx.services() };
            let mut extras = services.layer_extras();
            let Some(entry) = extras.transitions.get_mut(&id) else {
                continue;
            };
            match tick {
                Some(tick) => {
                    // The script's tick is the transition's elapsed time: the
                    // handler's tick count starts at zero when the script
                    // supplies the tick.
                    entry.trans.seek_ms(tick);
                }
                None => {
                    // The phase follows the engine's clock: the elapsed time
                    // is the difference between the clock and the tick the
                    // transition started at.
                    entry.trans.advance_to(clock_tick);
                }
            }
            let done = entry.trans.is_complete();
            // Render this frame through the borrowed machine — the same
            // `Process` write into the destination the reference performs
            // per tick; no per-frame clone of the transition (or its rule
            // image) is needed.
            composite_transition(ctx, id, source, &entry.trans, with_children)?;
            done
        };
        if done {
            ended.push((id, source, true));
        }
    }
    for (id, source, event) in ended {
        // The teardown removes the entry before the dispatch, so a handler
        // that starts a new transition for this layer registers cleanly (the
        // reference releases its transition state before firing the
        // synchronous event, LayerIntf.cpp:7991-8015).
        end_transition(ctx, id, source, event);
    }
    Ok(())
}

/// End the transition running on `dest` (reference
/// `tTJSNI_BaseLayer::InternalStopTransition`, `LayerIntf.cpp:7950-8031`):
/// release the transition state, run the `ttExchange` teardown (the two
/// layers exchange position, visibility and sibling order,
/// `:7969-7991`) and, when `event` is set, fire `onTransitionCompleted`
/// through the object (the reference's synchronous event, `:7997-8015`).
fn end_transition(ctx: &crate::CompatCtx, dest: u32, source: u32, event: bool) {
    // SAFETY: the caller resolved `ctx` from the installed binding.
    unsafe { ctx.services() }
        .transition_runtime()
        .entries
        .remove(&dest);
    // SAFETY: see above.
    let removed = unsafe { ctx.services() }
        .layer_extras()
        .transitions
        .remove(&dest);
    let Some(entry) = removed else {
        // `InternalStopTransition` only acts while `InTransition`
        // (LayerIntf.cpp:7950).
        log::debug!("Layer.end_transition: layer {dest} had no active transition");
        return;
    };
    // A whole-subtree transition disabled caching on both layers and releases
    // the caches here (`DecCacheEnabledCount`, LayerIntf.cpp:7961-7964),
    // before the exchange.
    if entry.with_children
        && let Ok(scene) = scene_mut(ctx)
    {
        scene.dec_cache_enabled_count(dest);
        scene.dec_cache_enabled_count(source);
    }
    // The exchange happens before the event gate in the reference
    // (LayerIntf.cpp:7969-7991 vs `:7997`), so a handler observes the
    // exchanged layers. `InternalStopTransition` uses `Exchange` when the
    // transition ran with children and `Swap` (which also exchanges the
    // layers' direct children) otherwise (`:7969-7987`).
    // SAFETY: see above.
    if let Ok(scene) = scene_mut(ctx) {
        // A childless transition drew its frames in the layer's self image;
        // the teardown leaves the layer drawing its own image again.
        scene.set_transition_self_image(dest, None);
        scene.set_effect(dest, None);
        exchange_layers(scene, dest, source, !entry.with_children);
        // The endpoints' device surfaces go with the transition: the
        // surfaces their composites were drawn into are released when it
        // ends. The engine owns the surfaces, so it releases them.
        scene.request_device_surface_release(dest);
        scene.request_device_surface_release(source);
    }
    if event {
        dispatch_transition_completed(ctx, dest, source);
    }
}

/// The reference `tTJSNI_BaseLayer::Exchange` (`LayerIntf.cpp:754-979`) as
/// the `ttExchange` teardown uses it (`:7969-7991`): the two layers trade
/// places in the tree — parent, sibling order and primary slot — and then
/// the teardown swaps their position and visibility (`SetPosition`,
/// `:7988-7989`; `SetVisible`, `:7990-7991`). `swap_children` selects the
/// `Swap` form (`:260-263`), which also exchanges the layers' direct
/// children; `InternalStopTransition` uses it when the transition ran
/// without children (`:7969-7987`).
fn exchange_layers(scene: &mut Scene, dest: u32, source: u32, swap_children: bool) {
    if dest == source {
        return;
    }
    let (Some(dest_layer), Some(source_layer)) = (scene.layer(dest), scene.layer(source)) else {
        return;
    };
    let (dest_x, dest_y, dest_visible, dest_order) = (
        dest_layer.rect.x,
        dest_layer.rect.y,
        dest_layer.visible,
        dest_layer.z_order,
    );
    let (source_x, source_y, source_visible, source_order) = (
        source_layer.rect.x,
        source_layer.rect.y,
        source_layer.visible,
        source_layer.z_order,
    );
    let dest_parent = dest_layer.parent;
    let source_parent = source_layer.parent;
    let dest_window = dest_layer.window;
    let source_window = source_layer.window;
    let dest_primary = dest_layer.is_primary;
    let source_primary = source_layer.is_primary;
    let dest_children = dest_layer.children.clone();
    let source_children = source_layer.children.clone();
    let dest_index = child_index(scene, dest);
    let source_index = child_index(scene, source);
    let dest_ancestor = ancestor_child(scene, dest, source);
    let source_ancestor = ancestor_child(scene, source, dest);

    if dest_parent == source_parent {
        // Siblings: the shared parent's child list is the render order, so
        // swapping the two entries reproduces `SetOrderIndex` exactly.
        if let Some(parent) = dest_parent {
            if let Some(layer) = scene.layer_mut(parent) {
                let i = layer.children.iter().position(|&child| child == dest);
                let j = layer.children.iter().position(|&child| child == source);
                if let (Some(i), Some(j)) = (i, j) {
                    layer.children.swap(i, j);
                }
            }
        } else if dest_window == source_window
            && let Some(window) = scene.window_mut(dest_window)
        {
            let i = window.layers.iter().position(|&child| child == dest);
            let j = window.layers.iter().position(|&child| child == source);
            if let (Some(i), Some(j)) = (i, j) {
                window.layers.swap(i, j);
            }
        }
    } else {
        detach_layer(scene, dest);
        detach_layer(scene, source);
        // An ancestor exchange detaches the intermediate layer so the
        // subtree can change place (`LayerIntf.cpp:790-909`).
        let intermediate = dest_ancestor.or(source_ancestor);
        if let Some(intermediate) = intermediate {
            detach_layer(scene, intermediate);
        }
        match (dest_ancestor, source_ancestor) {
            (Some(intermediate), None) => {
                // `dest` is a descendant of `source`.
                let source_join = if dest_parent == Some(source) {
                    Some(dest)
                } else {
                    dest_parent
                };
                insert_layer(scene, dest, source_parent, source_index);
                insert_layer(scene, source, source_join, dest_index);
                if intermediate != dest {
                    insert_layer(scene, intermediate, Some(dest), None);
                }
            }
            (None, Some(intermediate)) => {
                // `source` is a descendant of `dest`.
                let dest_join = if source_parent == Some(dest) {
                    Some(source)
                } else {
                    source_parent
                };
                insert_layer(scene, dest, dest_join, source_index);
                insert_layer(scene, source, dest_parent, dest_index);
                if intermediate != source {
                    insert_layer(scene, intermediate, Some(source), None);
                }
            }
            _ => {
                insert_layer(scene, dest, source_parent, source_index);
                insert_layer(scene, source, dest_parent, dest_index);
            }
        }
    }

    // `SetPosition`/`SetVisible` (`LayerIntf.cpp:7988-7991`) and the sibling
    // order (`SetOrderIndex`, `:961-977`).
    if let Some(layer) = scene.layer_mut(dest) {
        layer.rect.x = source_x;
        layer.rect.y = source_y;
        layer.visible = source_visible;
        layer.z_order = source_order;
    }
    if let Some(layer) = scene.layer_mut(source) {
        layer.rect.x = dest_x;
        layer.rect.y = dest_y;
        layer.visible = dest_visible;
        layer.z_order = dest_order;
    }

    // The primary slot follows the layer (`DetachPrimary`/`AttachPrimary`,
    // `LayerIntf.cpp:800-822`).
    if dest_primary && let Some(window) = scene.window_mut(dest_window) {
        window.primary_layer = Some(source);
    }
    if source_primary && let Some(window) = scene.window_mut(source_window) {
        window.primary_layer = Some(dest);
    }
    if let Some(layer) = scene.layer_mut(dest) {
        layer.is_primary = source_primary;
    }
    if let Some(layer) = scene.layer_mut(source) {
        layer.is_primary = dest_primary;
    }

    // The `Swap` form also exchanges the layers' direct children
    // (`LayerIntf.cpp:817-909`).
    if swap_children {
        if let Some(layer) = scene.layer_mut(dest) {
            layer.children.clone_from(&source_children);
        }
        if let Some(layer) = scene.layer_mut(source) {
            layer.children.clone_from(&dest_children);
        }
        for &child in &source_children {
            if let Some(layer) = scene.layer_mut(child) {
                layer.parent = Some(dest);
            }
        }
        for &child in &dest_children {
            if let Some(layer) = scene.layer_mut(child) {
                layer.parent = Some(source);
            }
        }
    }
}

/// The index of `id` in its parent's child list (or its window's root list).
fn child_index(scene: &Scene, id: u32) -> Option<usize> {
    let layer = scene.layer(id)?;
    match layer.parent {
        Some(parent) => scene
            .layer(parent)?
            .children
            .iter()
            .position(|&child| child == id),
        None => scene
            .window(layer.window)?
            .layers
            .iter()
            .position(|&child| child == id),
    }
}

/// Remove `id` from its parent's child list (or its window's root list).
fn detach_layer(scene: &mut Scene, id: u32) {
    let (parent, window) = match scene.layer(id) {
        Some(layer) => (layer.parent, layer.window),
        None => return,
    };
    match parent {
        Some(parent) => {
            if let Some(layer) = scene.layer_mut(parent) {
                layer.children.retain(|&child| child != id);
            }
        }
        None => {
            if let Some(window) = scene.window_mut(window) {
                window.layers.retain(|&child| child != id);
            }
        }
    }
    if let Some(layer) = scene.layer_mut(id) {
        layer.parent = None;
    }
}

/// Insert `id` under `parent` (or the window root list) at `index`.
fn insert_layer(scene: &mut Scene, id: u32, parent: Option<u32>, index: Option<usize>) {
    if let Some(layer) = scene.layer_mut(id) {
        layer.parent = parent;
    }
    match parent {
        Some(parent) => {
            if let Some(layer) = scene.layer_mut(parent) {
                let index = index
                    .unwrap_or(layer.children.len())
                    .min(layer.children.len());
                layer.children.insert(index, id);
            }
        }
        None => {
            let window = scene.layer(id).map(|layer| layer.window);
            if let Some(window) = window
                && let Some(state) = scene.window_mut(window)
            {
                let index = index.unwrap_or(state.layers.len()).min(state.layers.len());
                state.layers.insert(index, id);
            }
        }
    }
}

/// The child of `ancestor` on the path down to `id`, or `None` when `id` is
/// not a proper descendant of `ancestor`.
fn ancestor_child(scene: &Scene, id: u32, ancestor: u32) -> Option<u32> {
    if id == ancestor {
        return None;
    }
    let mut child = id;
    let mut current = scene.layer(id)?.parent;
    while let Some(parent) = current {
        if parent == ancestor {
            return Some(child);
        }
        child = parent;
        current = scene.layer(parent)?.parent;
    }
    None
}

/// Fire `onTransitionCompleted(dest, src)` on the destination layer object.
///
/// The lookup goes **through the object**, exactly like the reference's
/// synchronous event (`LayerIntf.cpp:8000-8015`), so a script subclass that
/// overrides `onTransitionCompleted` runs instead of the native no-op
/// default. The reference fires the event only when the destination's owner
/// is alive and the source has not shut down (`:7997-8004`) — a dead source
/// suppresses the event entirely rather than passing a null argument.
/// Handler failures are logged like the other layer event handlers and never
/// abort the frame.
fn dispatch_transition_completed(ctx: &crate::CompatCtx, dest: u32, src: u32) {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let host = unsafe { ctx.engine() };
    // The source half of the `transsrcalive` gate (LayerIntf.cpp:7997-8004).
    let Some(src_object) = duplicate_object(ctx, host, ObjectKind::Layer, src) else {
        log::debug!("transition for layer {dest}: source is gone; skipping onTransitionCompleted");
        return;
    };
    // The target handle: its retention is released by `Drop` (call_member
    // never consumes the *target* id).
    let Some(target) = duplicate_object(ctx, host, ObjectKind::Layer, dest) else {
        log::debug!("transition for layer {dest}: object is gone; skipping onTransitionCompleted");
        return;
    };
    // The `(dest, src)` arguments are separate retentions: an argument id is
    // consumed by the argument conversion before the call runs, so it must
    // not double as the target id (the target lookup would fail afterwards).
    let Some(dest_arg) = duplicate_object(ctx, host, ObjectKind::Layer, dest) else {
        return;
    };
    let src_value = TjsValue::Retained(src_object.raw_id().as_ptr() as usize as u64);
    // Consumed by the argument conversion below (see the menu click
    // dispatch: on an early error the forget leaks instead of risking a
    // double release).
    std::mem::forget(src_object);
    let args = [
        TjsValue::Retained(dest_arg.raw_id().as_ptr() as usize as u64),
        src_value,
    ];
    let result = host.call_member(target.raw_id(), "onTransitionCompleted", &args);
    std::mem::forget(dest_arg);
    if let Err(error) = result {
        log::warn!("Layer {dest}: onTransitionCompleted handler failed: {error}");
    }
    // `target` drops here, releasing its retention (never consumed).
}

/// Render one transition frame.
///
/// A host that composites transition frames records the frame the projection
/// draws: the two sources placed inside a frame that stands in for the
/// destination's subtree (with children) or for its own image (without). Every
/// other host blends that frame into a bitmap — the destination's transition
/// frame for a whole subtree, its self image otherwise — and the projection
/// draws the bitmap. Both main images stay read-only: a MainImage is what
/// script pixel reads, saves and piled copies observe.
///
/// A backend that can run effect pipelines takes neither route: the
/// transition records the custom-shader draw the projection draws, and no
/// bitmap is written at all.
///
/// A kind that cannot draw its frame is drawn as the cross-fade, and the
/// fallback is reported. A frame whose sources are gone is not drawn, and
/// that is reported as well: the transition keeps its place, and the layer
/// shows the content it showed before.
fn composite_transition(
    ctx: &crate::CompatCtx,
    id: u32,
    source: u32,
    trans: &Trans,
    with_children: bool,
) -> Result<(), String> {
    let scene = scene_mut(ctx)?;
    let (src1, src2, w, h) = if with_children {
        transition_sources_subtree(scene, id, source)?
    } else {
        // The endpoints' own images are gone: there is nothing to blend, so
        // the frame is not drawn and the transition keeps its place.
        match transition_sources_self(scene, id, source) {
            Ok(sources) => sources,
            Err(reason) => {
                report_skipped_frame(ctx, id, trans, &reason);
                return Ok(());
            }
        }
    };
    // The generic effect path: the projection draws the transition with a
    // shader, so nothing is written into a bitmap.
    let effect: Option<EffectDraw> =
        scene.transition_effect_draw(trans, src1, src2, (w, h), with_children);
    if let Some(effect) = effect {
        // The device draws the frame, so the endpoints' content is composited
        // on the device: the engine runs the request before the frame is
        // drawn, and the shader samples the content the composite wrote.
        if with_children {
            scene.request_device_composite(id);
            if source != id {
                scene.request_device_composite(source);
            }
        }
        scene.set_effect(id, Some(effect));
        return Ok(());
    }
    // The CPU blend: the endpoints' content is composited on the CPU, which
    // is the exact path. The blend reads the two composites while it writes
    // the frame, so the composite cannot wait for the device.
    if with_children {
        transition_sources_composite(scene, id, source)?;
    }
    // The blend needs a frame of its own, distinct from the content it reads,
    // whatever the destination's content happens to be.
    let target = if with_children {
        crate::engine_api::layer_ops::ensure_transition_display(scene, id, w, h).ok_or_else(
            || "Layer.beginTransition: cannot allocate the transition frame".to_string(),
        )?
    } else {
        crate::engine_api::layer_ops::ensure_transition_self_image(scene, id, w, h).ok_or_else(
            || "Layer.beginTransition: cannot allocate the transition self image".to_string(),
        )?
    };
    // The blend writes into the target and reads both sources, so all three
    // must hold the pixels their size names. The target is the frame the
    // blend writes: a cached frame that carries a layer's main image rather
    // than its own pixels is a target the blend cannot write into.
    {
        let target_state = scene
            .bitmap(target)
            .ok_or_else(|| "Layer.beginTransition: the transition frame is missing".to_string())?;
        super::util::bitmap_holds_pixels(target_state, "transition target")?;
    }
    // The blend reads both sources while it writes the target, so the three
    // must be distinct bitmaps. A source whose image is still decoding waits
    // for the decode: the blend would otherwise read a blank. A source that
    // resolved without its pixels is an error rather than a blank frame.
    scene.resolve_bitmap(src1);
    scene.resolve_bitmap(src2);
    {
        let src1_state = scene
            .bitmap(src1)
            .ok_or_else(|| "Layer.beginTransition: the transition source is missing".to_string())?;
        super::util::bitmap_holds_pixels(src1_state, "transition source")?;
        let src2_state = scene
            .bitmap(src2)
            .ok_or_else(|| "Layer.beginTransition: the transition source is missing".to_string())?;
        super::util::bitmap_holds_pixels(src2_state, "transition source")?;
    }
    let Some((target, src1_bitmap, src2_bitmap)) = scene.bitmap_mut_with_refs(target, src1, src2)
    else {
        return Err("Layer.beginTransition: the transition bitmaps are not distinct".to_string());
    };
    let region = Trans::full_region(target);
    // The kind that cannot draw its frame is drawn as the cross-fade, and the
    // fallback is reported: a fallback nobody reports is a silent one.
    if let Some(reason) = trans.apply_with_fallback(target, src1_bitmap, src2_bitmap, region) {
        report_cross_fade(ctx, id, trans, &reason);
    }
    Ok(())
}

/// Report the cross-fade that stands in for a kind that cannot draw.
///
/// The kind fails on every tick of the transition, and the reader needs one
/// record per transition, not one per frame.
fn report_cross_fade(ctx: &crate::CompatCtx, id: u32, trans: &Trans, reason: &TransError) {
    // SAFETY: the caller resolved `ctx` from the installed binding.
    let mut runtime = unsafe { ctx.services() }.transition_runtime();
    let Some(entry) = runtime.entries.get_mut(&id) else {
        return;
    };
    if entry.cross_fade_reported {
        return;
    }
    entry.cross_fade_reported = true;
    let kind = trans.kind().name();
    log::warn!(
        "compat.layer: the transition is drawn as a cross-fade transition={kind} reason={reason}"
    );
}

/// Report a transition frame that was not drawn.
///
/// The endpoints' images are gone, so there is nothing to blend. The report
/// is made once per transition.
fn report_skipped_frame(ctx: &crate::CompatCtx, id: u32, trans: &Trans, reason: &str) {
    // SAFETY: the caller resolved `ctx` from the installed binding.
    let mut runtime = unsafe { ctx.services() }.transition_runtime();
    let Some(entry) = runtime.entries.get_mut(&id) else {
        return;
    };
    if entry.skipped_reported {
        return;
    }
    entry.skipped_reported = true;
    let kind = trans.kind().name();
    log::warn!("compat.layer: the transition frame is not drawn transition={kind} reason={reason}");
}

/// The two sources of a whole-subtree transition and their shared size: the
/// destination's composited subtree content and the source layer's.
///
/// The content's identity is settled here, without touching a pixel: the
/// device path draws the tree on the device — the engine runs the request
/// before the frame is drawn — and the CPU path composites it on the CPU,
/// which is the exact path. A trivial layer's content is its MainImage,
/// which is read as a source and never written.
///
/// A transition's tick changes the transition's own frame, not the pixels of
/// the two endpoints, so the endpoints' composites stay valid and the step
/// reads them as they are: the frame is blended from the two composites the
/// endpoints already hold.
fn transition_sources_subtree(
    scene: &mut Scene,
    dest: u32,
    source: u32,
) -> Result<(u32, u32, u32, u32), String> {
    let dst_content = scene.subtree_content_id(dest).ok_or_else(|| {
        "Layer.beginTransition: cannot render the destination subtree".to_string()
    })?;
    let src_content = scene.subtree_content_id(source).ok_or_else(|| {
        "Layer.beginTransition: cannot render the transition source subtree".to_string()
    })?;
    // The source layer draws its rendered content. A layer that is its own
    // transition source keeps the destination's slots instead.
    if source != dest {
        scene.set_cache_bitmap(source, Some(src_content));
    }
    let (w, h) = bitmap_size(scene, dst_content).ok_or_else(|| {
        "Layer.beginTransition: the transition destination content is missing".to_string()
    })?;
    Ok((dst_content, src_content, w, h))
}

/// The endpoints' subtrees composited on the CPU: the exact path.
///
/// The blend reads the two composites while it writes the frame, so the
/// composites cannot wait for the device.
fn transition_sources_composite(scene: &mut Scene, dest: u32, source: u32) -> Result<(), String> {
    crate::engine_api::layer_ops::render_layer_subtree(scene, dest).ok_or_else(|| {
        "Layer.beginTransition: cannot render the destination subtree".to_string()
    })?;
    crate::engine_api::layer_ops::render_layer_subtree(scene, source).ok_or_else(|| {
        "Layer.beginTransition: cannot render the transition source subtree".to_string()
    })?;
    Ok(())
}

/// The two sources of a transition without children and their shared size: the
/// destination's and the source layer's own main images.
///
/// Neither main image is written; the frame blends them, so its children keep
/// drawing live. The endpoints' images can be gone while the transition runs:
/// the caller then does not draw the frame and reports why.
fn transition_sources_self(
    scene: &mut Scene,
    dest: u32,
    source: u32,
) -> Result<(u32, u32, u32, u32), String> {
    let dest_bitmap = scene
        .layer(dest)
        .ok_or_else(|| "the transition destination is gone".to_string())?
        .bitmap
        .ok_or_else(|| "the transition destination has no image".to_string())?;
    let (w, h) = bitmap_size(scene, dest_bitmap)
        .ok_or_else(|| "the transition destination image is missing".to_string())?;
    let source_bitmap = scene
        .layer(source)
        .and_then(|layer| layer.bitmap)
        .ok_or_else(|| "the transition source has no image".to_string())?;
    Ok((dest_bitmap, source_bitmap, w, h))
}
