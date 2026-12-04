//! `LayerExMovie`: movie playback into a layer.
//!
//! Reference: `reference/cpp/plugins/layerExMovie.cpp`. The C++ class is a
//! `layerExBase_GL`-derived native instance attached to `Layer` with
//! `NCB_ATTACH_CLASS_WITH_HOOK`; it opens a movie, drives it from the
//! continuous-event hook and copies the decoded front buffer into the layer.
//!
//! The port uses the L2 `engine_api::VideoOverlay` playback machine for
//! the clock/loop/event state and the L2 `engine_api::layer_ops` primitives for
//! the per-frame copy. L3 does not link a decoder (the same rule as the
//! `VideoOverlay` native): decoded frames come from a host-installed
//! [`VideoSource`], set with [`set_movie_source`]. The host drives
//! [`movie_poll`] once per frame (the analogue of
//! `TVPAddContinuousEventHook`).
//!
//! Surface (reference `NCB_ATTACH_CLASS_WITH_HOOK(layerExMovie, Layer)`):
//! `Layer.openMovie` / `startMovie` / `stopMovie` / `isPlayingMovie`. The
//! `onStartMovie` / `onStopMovie` / `onUpdateMovie` callbacks are resolved on
//! the layer object by name when the event fires, so a script that defines
//! one gets it and one that does not is skipped.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::rc::Rc;

use crate::engine_api::{FrameCopy, VideoEvent, VideoOverlay, blit_frame_to_layer};
use api::blend::BlendMode;
use tjs::native_seam::{self, MemberFn};
use tjs::vm::runtime::natives::registry;
use tjs::vm::runtime::object::{Dispatch, MemberFlags, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::Variant;
use tjs::{RetainedValue, Tjs2Engine};

use super::{VideoSource, bound, engine_error, scene_mut, truthy, value_text};
use crate::collections::Map;
use crate::native_util::services;
use crate::natives::system::frame_clock_f64;
use crate::natives::video::{MovieAudio, Resync, decoded_audio, frame_resync};
use crate::natives::visual::LayerInst;
use crate::natives::visual::common::ObjectHandle;
use crate::storage::strip_file_media;
use crate::{CompatCtx, CompatError, CompatServices};

// ---------------------------------------------------------------------------
// Per-layer playback state
// ---------------------------------------------------------------------------

/// One open movie bound to a layer.
struct MovieSlot {
    /// Destination layer id.
    layer: u32,
    /// The L2 playback machine (position, loop, status, current frame).
    overlay: VideoOverlay,
    /// The path the source was opened with.
    path: String,
    /// The reference `alpha` flag (half-width alpha video).
    alpha: bool,
    /// Movie dimensions after the reference's alpha halving.
    movie_width: i32,
    movie_height: i32,
    /// Whether the continuous hook is active (reference `playing`).
    playing: bool,
    /// The decoded movie audio and the shared-mixer voice it plays on. The
    /// reference plays a movie layer's audio through the player's own sound
    /// device at the device defaults; `layerExMovie` registers no volume/pan
    /// members (`reference/cpp/plugins/layerExMovie.cpp:337-341`), so the
    /// unity gain and centre pan stay untouched.
    movie_audio: Option<MovieAudio>,
}

impl MovieSlot {
    fn new(layer: u32) -> Self {
        Self {
            layer,
            overlay: VideoOverlay::new(),
            path: String::new(),
            alpha: false,
            movie_width: 0,
            movie_height: 0,
            playing: false,
            movie_audio: None,
        }
    }

    /// Sync the mixer voice with the overlay's current playback state at the
    /// device defaults (unity gain, centre pan).
    fn sync_audio(&self, services: &CompatServices, resync: Resync) {
        if let Some(audio) = &self.movie_audio {
            audio.sync(services, &self.overlay, 1.0, 0.0, resync);
        }
    }

    /// Put the voice on the picture's position when the two have drifted
    /// apart.
    fn follow_audio(&self, services: &CompatServices) {
        let Some(audio) = &self.movie_audio else {
            return;
        };
        audio.follow_picture(services, &self.overlay);
    }

    /// Drop the mixer voice, if any.
    fn release_audio(&mut self, services: &CompatServices) {
        if let Some(audio) = self.movie_audio.take() {
            audio.detach(services);
        }
    }
}

/// The movie family's dispatch state.
struct LayerExMovieState {
    /// Host-installed decoded source (see [`set_movie_source`]).
    source: Option<Box<dyn VideoSource>>,
    /// Layer id → playback slot.
    slots: Map<u32, MovieSlot>,
    /// The engine clock's value at the last advance.
    last_advance_ms: f64,
}

impl Default for LayerExMovieState {
    fn default() -> Self {
        Self {
            source: None,
            // The slots are walked to dispatch the movie events, so the
            // table's order is fixed and the same in every run.
            slots: Map::with_hasher(crate::collections::hasher()),
            last_advance_ms: 0.0,
        }
    }
}

/// Install the decoded-movie source `LayerExMovie.openMovie` reads from.
///
/// L3 owns no decoder: the host installs the same [`VideoSource`] it uses for
/// `VideoOverlay` (or any other implementation) so `openMovie` can read the
/// stream metadata and the frame body can present frames.
///
/// The source is owned by the host's dispatch state and lives as long as the
/// host does; it is called from the VM's single thread.
pub fn set_movie_source(ctx: &CompatCtx, source: Box<dyn VideoSource>) {
    // SAFETY: the caller holds a live, bound context.
    let services = unsafe { ctx.services() };
    services.state::<LayerExMovieState>().source = Some(source);
}

// ---------------------------------------------------------------------------
// Core operations
// ---------------------------------------------------------------------------

/// The movie could not be opened.
///
/// The engine names the reason in the log and returns: the script sees no
/// exception, the layer keeps the size it had, and the movie stays closed.
/// The layer's own playback commands then skip, as they do for a movie that
/// was never opened.
fn movie_not_opened(reason: &str) {
    log::warn!("compat.layer: Layer.openMovie: {reason}");
}

/// Reference `layerExMovie::openMovie`: open the stream metadata, size the
/// layer, set its type, install the decoded audio track on the shared mixer
/// and enter the stopped state.
///
/// A movie that cannot be opened is not an error the script sees: the engine
/// names the reason in the log and returns, and the layer keeps its size.
fn open_movie(ctx: &CompatCtx, layer_id: u32, filename: &str, alpha: bool) -> Result<(), String> {
    // SAFETY: the caller holds a live, bound context.
    let services = unsafe { ctx.services() };
    // The reference opens the movie through `TVPCreateStream(filename, ...)`
    // (`reference/cpp/plugins/layerExMovie.cpp:160`), which normalizes the
    // media name before the storage lookup; the L2 namespace takes the bare
    // name. The script spelling stays in the diagnostics.
    let lookup = strip_file_media(filename);
    // A new open releases the movie the layer showed: the release is the
    // first thing the open does, so a file that cannot be opened leaves the
    // layer without a movie.
    {
        let mut state = services.state::<LayerExMovieState>();
        if let Some(slot) = state.slots.get_mut(&layer_id) {
            slot.release_audio(services);
            slot.overlay.close();
            slot.path.clear();
            slot.playing = false;
        }
    }
    let (spec, audio) = {
        let mut state = services.state::<LayerExMovieState>();
        let Some(source) = state.source.as_mut() else {
            movie_not_opened("no video source is installed");
            return Ok(());
        };
        let Some(spec) = source.spec(lookup) else {
            movie_not_opened(&format!("no video metadata for {filename:?}"));
            return Ok(());
        };
        let audio = decoded_audio(source.as_mut(), lookup, spec.audio_streams)
            .map_err(|error| format!("Layer.openMovie: {error}"))?;
        (spec, audio)
    };

    let (movie_width, movie_height) = if alpha {
        (spec.width / 2, spec.height)
    } else {
        (spec.width, spec.height)
    };
    {
        let scene = scene_mut(ctx)?;
        // The layer's image may still be decoding: the pixels are not there
        // yet, and the size change below preserves the decoded ones.
        let bitmap_id = scene.layer(layer_id).and_then(|layer| layer.bitmap);
        if let Some(bitmap_id) = bitmap_id {
            scene.resolve_bitmap(bitmap_id);
        }
        if !scene.set_layer_image_size(layer_id, movie_width, movie_height) {
            return Err("Layer.openMovie: could not allocate the movie image".to_string());
        }
        if let Some(layer) = scene.layer_mut(layer_id) {
            layer.rect.w = movie_width;
            layer.rect.h = movie_height;
            layer.image_width = movie_width;
            layer.image_height = movie_height;
            layer.blend = if alpha {
                BlendMode::SourceOver
            } else {
                BlendMode::Replace
            };
        }
    }

    let mut state = services.state::<LayerExMovieState>();
    let slot = state
        .slots
        .entry(layer_id)
        .or_insert_with(|| MovieSlot::new(layer_id));
    slot.release_audio(services);
    slot.overlay.close();
    slot.overlay
        .open(spec)
        .map_err(|error| format!("Layer.openMovie: {error}"))?;
    slot.path = lookup.to_string();
    slot.alpha = alpha;
    slot.movie_width = movie_width as i32;
    slot.movie_height = movie_height as i32;
    if let Some(decoded) = audio {
        match MovieAudio::attach(services, decoded) {
            Ok(movie_audio) => {
                slot.movie_audio = Some(movie_audio);
                slot.sync_audio(services, Resync::Force);
            }
            Err(error) => {
                slot.overlay.close();
                slot.path.clear();
                return Err(format!("Layer.openMovie: cannot play movie audio: {error}"));
            }
        }
    }
    Ok(())
}

/// Reference `layerExMovie::startMovie`: start playback and fire
/// `onStartMovie`.
///
/// A layer that shows no movie skips the command: the engine names the reason
/// in the log and returns, and the script sees no exception.
fn start_movie(
    ctx: &CompatCtx,
    host: &Tjs2Engine,
    layer_id: u32,
    looping: bool,
) -> Result<(), String> {
    // SAFETY: the caller holds a live, bound context.
    let services = unsafe { ctx.services() };
    {
        let mut state = services.state::<LayerExMovieState>();
        let Some(slot) = state.slots.get_mut(&layer_id) else {
            log::warn!("compat.layer: Layer.startMovie: no movie is open");
            return Ok(());
        };
        // The movie was stopped, so its player was released: the command
        // skips, as it does for a movie that was never opened.
        if !slot.overlay.is_open() {
            log::warn!("compat.layer: Layer.startMovie: the movie is closed");
            return Ok(());
        }
        slot.overlay.looping = looping;
        slot.overlay
            .play()
            .map_err(|error| format!("Layer.startMovie: {error}"))?;
        slot.playing = true;
        slot.sync_audio(services, Resync::Force);
    }
    dispatch_callback(ctx, host, layer_id, "onStartMovie");
    Ok(())
}

/// Reference `layerExMovie::stopMovie` (`reference/cpp/plugins/
/// layerExMovie.cpp:214-227`): stop the overlay, remove the continuous
/// hook, and *release* the movie (`clearMovie()`, `:219`), firing
/// `onStopMovie` only when it had been playing (`:220-226`). Releasing the
/// overlay means a later `startMovie` without a fresh `openMovie` finds no
/// movie; the playback command skips, like the
/// reference's silent `if(VideoOverlay)` skip (`:199`).
fn stop_movie(ctx: &CompatCtx, host: &Tjs2Engine, layer_id: u32) -> Result<(), String> {
    // SAFETY: the caller holds a live, bound context.
    let services = unsafe { ctx.services() };
    let was_playing = {
        let mut state = services.state::<LayerExMovieState>();
        let Some(slot) = state.slots.get_mut(&layer_id) else {
            return Ok(());
        };
        let was = slot.playing;
        let _ = slot.overlay.stop();
        slot.overlay.clear_frame();
        slot.overlay.close();
        slot.playing = false;
        slot.release_audio(services);
        was
    };
    if was_playing {
        dispatch_callback(ctx, host, layer_id, "onStopMovie");
    }
    Ok(())
}

/// Reference `layerExMovie::isPlayingMovie`.
fn is_playing(ctx: &CompatCtx, layer_id: u32) -> bool {
    // SAFETY: the caller holds a live, bound context.
    let services = unsafe { ctx.services() };
    let state = services.state::<LayerExMovieState>();
    state.slots.get(&layer_id).is_some_and(|slot| slot.playing)
}

/// Drop the movie state bound to `id`.
///
/// The layer's invalidate and destroy hooks call this. The slot owns the
/// overlay and the mixer voice, so dropping it releases both.
pub(crate) fn forget_layer(ctx: &CompatCtx, id: u32) {
    // SAFETY: the caller holds a live, bound context.
    let services = unsafe { ctx.services() };
    let Some(mut slot) = services.state::<LayerExMovieState>().slots.remove(&id) else {
        return;
    };
    slot.release_audio(services);
    slot.overlay.clear_frame();
    slot.overlay.close();
}

/// Invoke `layer.<member>` when the layer's script defines it, and skip the
/// event when it does not.
///
/// A handler is the layer's own member, read without running a property and
/// called only when the read found it; an absent handler is its own answer,
/// and the event is then skipped. The slot holds no script object, so the
/// receiver is resolved through the layer registry and retained for the call
/// only.
fn dispatch_callback(ctx: &CompatCtx, host: &Tjs2Engine, layer_id: u32, member: &str) {
    let Some(object) = registered_layer(ctx, layer_id) else {
        // No receiver is registered for this id: the layer was invalidated
        // (the destroy hook drops its entry) or never ran its `Layer`
        // constructor.
        log::debug!(
            "compat.layer: LayerExMovie: layer #{layer_id} has no script object for {member}"
        );
        return;
    };
    let name = TjsString::from(member);
    let handler = match object.prop_get(&name, MemberFlags::IGNORE_PROPERTY, Some(object.as_ref()))
    {
        Ok(Variant::Object(closure)) => closure,
        Ok(_) => {
            log::debug!(
                "compat.layer: LayerExMovie: layer #{layer_id}: {member} is not a callable"
            );
            return;
        }
        Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist) => {
            log::debug!("compat.layer: LayerExMovie: layer #{layer_id} defines no {member}");
            return;
        }
        Err(error) => {
            log::warn!(
                "compat.layer: LayerExMovie: layer #{layer_id}: {member} cannot be read: {error}"
            );
            return;
        }
    };
    // The handler is the value the layer's store holds, so the call is that
    // value's own call and not a named call on the layer: a script function
    // runs in the scope it was written in, where its `var`s live. A named
    // call would run it through the object's engine value, whose members are
    // published for the engine and whose scope is not the script's.
    let Some(function) = handler.object() else {
        log::debug!("compat.layer: LayerExMovie: layer #{layer_id}: {member} is null");
        return;
    };
    // The value is called, not the member, and with no fallback receiver: the
    // body then runs with the scope it was written in as its `this`, which is
    // where its `var`s live. A named call — or a call that hands it a receiver
    // — writes those names on the receiver instead.
    let answer = match host.retain_rust_object(Rc::clone(function)) {
        Ok(RetainedValue::Object(retained)) => host.call_value(retained.raw_id(), &[], None),
        Ok(RetainedValue::Value(_)) => {
            log::warn!("compat.layer: LayerExMovie: {member} is not a callable");
            return;
        }
        Err(error) => {
            log::warn!("compat.layer: LayerExMovie: {member} cannot be retained: {error}");
            return;
        }
    };
    let _ = handler;
    if let Err(error) = answer {
        log::warn!("compat.layer: LayerExMovie: {member}: {error}");
    }
}

/// The script object a layer registered, without retaining it.
fn registered_layer(ctx: &CompatCtx, layer_id: u32) -> Option<Rc<dyn Dispatch>> {
    // SAFETY: the caller holds a live, bound context.
    let services = unsafe { ctx.services() };
    let state = services.visual_state();
    match state.objects.layers.get(&layer_id)? {
        ObjectHandle::Runtime(object) => object.upgrade(),
    }
}

/// Copy the overlay's current frame into the bound layer.
fn copy_frame(ctx: &CompatCtx, slot: &MovieSlot) {
    let Some(frame) = slot.overlay.current_frame() else {
        return;
    };
    let Ok(scene) = scene_mut(ctx) else {
        return;
    };
    // The layer's image may still be decoding: the pixels are not there yet,
    // and the copy writes into them.
    let bitmap_id = scene.layer(slot.layer).and_then(|layer| layer.bitmap);
    if let Some(bitmap_id) = bitmap_id {
        scene.resolve_bitmap(bitmap_id);
    }
    // The picture is copied with the "Copy" render method, or with
    // "CopyColor" when the movie's alpha is on: the colour is written and
    // the destination's alpha is kept.
    let copy = if slot.alpha {
        FrameCopy::KeepAlpha
    } else {
        FrameCopy::Replace
    };
    if !blit_frame_to_layer(scene, slot.layer, frame, copy) {
        log::warn!(
            "LayerExMovie: layer #{} has no image to copy into",
            slot.layer
        );
    }
}

// ---------------------------------------------------------------------------
// Frame body
// ---------------------------------------------------------------------------

/// Advance every playing movie to the engine's clock, present the frame
/// at the new position, copy it into the layer, sync the movie's audio voice
/// and dispatch the `onUpdateMovie` / `onStopMovie` callbacks.
///
/// The host calls this once per frame (reference
/// `layerExMovie::OnContinuousCallback`). It is a free function (like
/// `compat::video_poll`) so a host can drive it directly. The picture's
/// clock is the engine's; the host bounds the step by the same cap its audio
/// pump puts on one frame's playback (`max_step_ms`), so the picture and the
/// sound fall behind together.
///
/// # Errors
///
/// Returns [`CompatError::Engine`] when a movie cannot be advanced or its
/// frame cannot be composited into the layer.
pub fn movie_poll(ctx: &CompatCtx, max_step_ms: f64) -> Result<(), CompatError> {
    // SAFETY: `ctx` is only created for a bound, live engine, so its VM pointer is valid for `movie_poll`.
    let host = unsafe { ctx.engine() };
    // SAFETY: the caller holds a live, bound context.
    let services = unsafe { ctx.services() };
    let dispatch: Vec<(u32, &'static str)> = {
        let mut state = services.state::<LayerExMovieState>();
        let mut source = state.source.take();
        let mut dispatch = Vec::new();
        // The engine clock's elapsed time is the picture's step.
        let now_ms = frame_clock_f64(services)?;
        let dt = (now_ms - state.last_advance_ms).max(0.0).min(max_step_ms);
        state.last_advance_ms = now_ms;
        for (&layer_id, slot) in state.slots.iter_mut() {
            if !slot.overlay.is_open() || !slot.playing {
                continue;
            }
            // The clock moves first, then the frame is fetched once, so the
            // copy below shows the frame belonging to the new clock value.
            slot.overlay.advance(dt);
            slot.follow_audio(services);
            present(&mut source, slot);
            let events = slot.overlay.poll();
            slot.sync_audio(services, frame_resync(&slot.overlay));
            copy_frame(ctx, slot);

            let mut ended = false;
            for event in &events {
                match event {
                    VideoEvent::FrameUpdate(_) => dispatch.push((layer_id, "onUpdateMovie")),
                    VideoEvent::TransitionComplete => ended = true,
                    // Status changes and period events have no movie callback
                    // (the reference `layerExMovie` only handles update/end).
                    VideoEvent::StatusChanged(_) | VideoEvent::Period(_) => {}
                }
            }
            if ended && !slot.overlay.looping {
                // Reference `onEnded` posts `stopMovie` for a non-looping
                // movie (`reference/cpp/plugins/layerExMovie.cpp:281-289`),
                // which stops playback, releases the overlay through
                // `clearMovie()` and fires `onStopMovie` (`:214-227`).
                let _ = slot.overlay.stop();
                slot.overlay.clear_frame();
                slot.overlay.close();
                slot.playing = false;
                slot.release_audio(services);
                dispatch.push((layer_id, "onStopMovie"));
            }
        }
        state.source = source;
        dispatch
    };
    for (layer_id, member) in dispatch {
        dispatch_callback(ctx, host, layer_id, member);
    }
    Ok(())
}

/// Present the host frame at the overlay's current position, if any.
///
/// The frame is shared with the host, so presenting it copies no pixels.
fn present(source: &mut Option<Box<dyn VideoSource>>, slot: &mut MovieSlot) {
    let Some(source) = source.as_mut() else {
        return;
    };
    let at = slot.overlay.position_ms();
    if let Some(frame) = source.frame_at(&slot.path, at)
        && let Err(error) = slot.overlay.present_frame(frame)
    {
        log::warn!("LayerExMovie: inconsistent decoded frame: {error}");
    }
}

// ---------------------------------------------------------------------------
// `Layer` members
// ---------------------------------------------------------------------------

/// `Layer.openMovie(filename, alpha)`.
fn open_movie_member(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    if arguments.len() < 2 {
        return Err(engine_error("Layer.openMovie requires 2 arguments"));
    }
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let filename = value_text(arguments.first());
    let alpha = arguments.get(1).is_some_and(truthy);
    open_movie(&ctx, layer_id, &filename, alpha).map_err(engine_error)?;
    Ok(Variant::Void)
}

/// `Layer.startMovie(loop)`.
fn start_movie_member(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    if arguments.is_empty() {
        return Err(engine_error("Layer.startMovie requires 1 argument"));
    }
    let (resolved, ctx) = bound(engine).map_err(engine_error)?;
    let looping = arguments.first().is_some_and(truthy);
    start_movie(&ctx, resolved.engine(), layer_id, looping).map_err(engine_error)?;
    Ok(Variant::Void)
}

/// `Layer.stopMovie()`.
fn stop_movie_member(
    engine: *mut c_void,
    _arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    let (resolved, ctx) = bound(engine).map_err(engine_error)?;
    stop_movie(&ctx, resolved.engine(), layer_id).map_err(engine_error)?;
    Ok(Variant::Void)
}

/// `Layer.isPlayingMovie()`.
fn is_playing_movie_member(
    engine: *mut c_void,
    _arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    Ok(Variant::Integer(i64::from(is_playing(&ctx, layer_id))))
}

/// Attach the movie members to the `Layer` class.
pub(super) fn attach(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let engine = unsafe { ctx.engine() }.raw() as *mut c_void;
    let globals = services(ctx).script_globals();
    let add_member = |name: &'static str, function: MemberFn| {
        registry::add_member(&globals, "Layer", name, function).map_err(|error| {
            CompatError::Register(format!("layerEx: could not add Layer.{name}: {error}"))
        })
    };
    add_member(
        "openMovie",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                let layer_id = payload
                    .scene_id()
                    .ok_or_else(|| engine_error("this layer is not constructed"))?;
                open_movie_member(engine, arguments, layer_id)
            },
        ),
    )?;
    add_member(
        "startMovie",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                let layer_id = payload
                    .scene_id()
                    .ok_or_else(|| engine_error("this layer is not constructed"))?;
                start_movie_member(engine, arguments, layer_id)
            },
        ),
    )?;
    add_member(
        "stopMovie",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                let layer_id = payload
                    .scene_id()
                    .ok_or_else(|| engine_error("this layer is not constructed"))?;
                stop_movie_member(engine, arguments, layer_id)
            },
        ),
    )?;
    add_member(
        "isPlayingMovie",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                let layer_id = payload
                    .scene_id()
                    .ok_or_else(|| engine_error("this layer is not constructed"))?;
                is_playing_movie_member(engine, arguments, layer_id)
            },
        ),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CompatHost;
    use crate::engine_api::{FrameClock, Scene};
    use api::media::VideoSpec;
    use std::sync::{Arc, MutexGuard};
    use tjs::TjsValue;

    fn vm_lock() -> MutexGuard<'static, ()> {
        crate::native_util::test_vm_lock()
    }

    struct TestSource {
        spec: VideoSpec,
        frames: Vec<api::media::RgbaFrame>,
    }

    impl VideoSource for TestSource {
        fn spec(&self, _path: &str) -> Option<VideoSpec> {
            Some(self.spec)
        }

        fn frame_at(&mut self, _path: &str, at_ms: i64) -> Option<Arc<api::media::RgbaFrame>> {
            let mut chosen = self.frames.first()?.clone();
            for frame in &self.frames {
                if frame.pts_ms as i64 <= at_ms {
                    chosen = frame.clone();
                } else {
                    break;
                }
            }
            Some(Arc::new(chosen))
        }
    }

    struct Env {
        host: CompatHost,
        engine: Box<Tjs2Engine>,
        scene: Box<Scene>,
        /// The engine's frame clock: the movie's picture follows it.
        clock: std::cell::RefCell<Box<FrameClock>>,
    }

    impl Env {
        fn new() -> Self {
            let engine = Box::new(Tjs2Engine::new().expect("create engine"));
            let mut scene = Box::new(Scene::default());
            let mut clock = Box::new(FrameClock::new());
            let mut host = CompatHost::new();
            // SAFETY: the boxed scene and clock outlive the host (declared
            // after it).
            unsafe {
                host.services_mut()
                    .attach_scene(scene.as_mut() as *mut Scene);
                host.services_mut()
                    .attach_clock(clock.as_mut() as *mut FrameClock);
            }
            host.install(&engine).expect("install compat surface");
            Self {
                host,
                engine,
                scene,
                clock: std::cell::RefCell::new(clock),
            }
        }

        /// Move the engine's clock forward by `dt_ms` and advance the movie.
        fn advance_movie(&self, dt_ms: f64) {
            self.clock.borrow_mut().advance(dt_ms);
            let ctx = self.host.ctx().expect("bound context");
            movie_poll(&ctx, f64::MAX).expect("poll");
        }

        /// Run a script through the engine's own script entry.
        ///
        /// The compiled entry cannot be evidence for a member write: a
        /// `PropSet` from it lands on the anchor's dictionary and never reaches
        /// the object the member serves, so `l.onStartMovie = fn` would be lost.
        fn run(&self, script: &str) {
            self.engine
                .exec_script(script, "layer-ex-movie-unit")
                .unwrap_or_else(|error| panic!("exec {script:?} failed: {error}"));
        }

        fn eval_int(&self, expression: &str) -> i64 {
            match self.engine.eval(expression, "layer-ex-movie-unit") {
                Ok(TjsValue::Integer(value)) => value,
                other => panic!("{expression:?} returned {other:?}"),
            }
        }

        /// The scene id of the layer the first test scripts create, read from
        /// the L2 scene the unit test owns. The reference resolves a `Layer`
        /// through `NativeInstanceSupport(TJS_NIS_GETINSTANCE,
        /// tTJSNC_Layer::ClassID, …)` (`reference/cpp/core/visual/
        /// VideoOvlIntf.cpp:382-403`, the `setMixingLayer` shape) — there is no
        /// `Layer.id` script member — so the assertion must not read one.
        fn layer_id(&self) -> u32 {
            self.scene
                .layers
                .iter()
                .find(|layer| layer.name == "movie")
                .expect("the movie test layer")
                .id
        }

        fn bitmap_color(&self, x: u32, y: u32) -> [u8; 4] {
            let id = self.layer_id();
            let bitmap_id = self
                .scene
                .layer(id)
                .and_then(|layer| layer.bitmap)
                .expect("layer bitmap");
            let bitmap = self.scene.bitmap(bitmap_id).expect("bitmap");
            let offset = bitmap.pixel_offset(x, y).expect("pixel in range");
            [
                bitmap.rgba[offset],
                bitmap.rgba[offset + 1],
                bitmap.rgba[offset + 2],
                bitmap.rgba[offset + 3],
            ]
        }
    }

    fn frame(color: [u8; 4]) -> api::media::RgbaFrame {
        let mut rgba = Vec::with_capacity(16 * 4);
        for _ in 0..16 {
            rgba.extend_from_slice(&color);
        }
        api::media::RgbaFrame::new(4, 4, 0, rgba)
    }

    fn spec() -> VideoSpec {
        VideoSpec {
            width: 4,
            height: 4,
            fps: 10.0,
            total_frames: Some(10),
            sample_rate: 0,
            channels: 0,
            ..VideoSpec::default()
        }
    }

    #[test]
    fn open_sizes_the_layer_and_playback_copies_frames() {
        // `layerExMovie::openMovie` sizes the layer to the movie and
        // `onUpdate` copies the current front buffer into the MainImage
        // (`reference/cpp/plugins/layerExMovie.cpp:154-196` and `:254-275`),
        // driven here through the port's `movie_poll`.
        let _lock = vm_lock();
        let env = Env::new();
        env.run(
            "var w = new Window(); var l = new Layer(w, null); l.name = 'movie'; \
             l.setImageSize(4, 4);",
        );
        let ctx = env.host.ctx().expect("bound context");
        set_movie_source(
            &ctx,
            Box::new(TestSource {
                spec: spec(),
                frames: vec![frame([255, 0, 0, 255])],
            }),
        );
        let id = env.layer_id();
        open_movie(&ctx, id, "movie.mpg", false).expect("open");
        start_movie(&ctx, &env.engine, id, false).expect("start");
        env.advance_movie(50.0);
        assert_eq!(env.bitmap_color(1, 1), [255, 0, 0, 255]);
        assert!(is_playing(&ctx, id));
    }

    #[test]
    fn callbacks_fire_through_the_layer_object() {
        // `onStartMovie`/`onUpdateMovie`/`onStopMovie` are invoked on the
        // layer object (`reference/cpp/plugins/layerExMovie.cpp:205,222,274`),
        // so a script override on the instance is what fires.
        let _lock = vm_lock();
        let env = Env::new();
        env.run("Plugins.link('layerExMovie.dll');");
        env.run(
            "var w = new Window(); var l = new Layer(w, null); l.setImageSize(4, 4); \
             var started = 0; var updated = 0; var stopped = 0; \
             l.onStartMovie = function() { started = 1; }; \
             l.onUpdateMovie = function() { updated = 1; }; \
             l.onStopMovie = function() { stopped = 1; };",
        );
        let ctx = env.host.ctx().expect("bound context");
        set_movie_source(
            &ctx,
            Box::new(TestSource {
                spec: spec(),
                frames: vec![frame([0, 255, 0, 255])],
            }),
        );
        env.run("l.openMovie('movie.mpg', false); l.startMovie(false);");
        assert_eq!(env.eval_int("started"), 1);
        env.advance_movie(50.0);
        assert_eq!(env.eval_int("updated"), 1);
        env.run("l.stopMovie();");
        assert_eq!(env.eval_int("stopped"), 1);
    }

    #[test]
    fn open_without_a_source_raises() {
        // The reference logs and returns when the stream cannot be opened
        // (`reference/cpp/plugins/layerExMovie.cpp:160-166`); the port owns
        // no decoder and reports the missing source as a typed error.
        let _lock = vm_lock();
        let env = Env::new();
        env.run(
            "var w = new Window(); var l = new Layer(w, null); \
             var caught = 0; \
             try { l.openMovie('movie.mpg', false); } catch (e) { caught = 1; }",
        );
        assert_eq!(env.eval_int("caught"), 1);
    }
}
