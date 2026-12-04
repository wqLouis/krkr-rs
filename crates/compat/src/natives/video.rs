//! The `VideoOverlay` native class.
//!
//! One Rust member table supplies the class's properties, playback methods and
//! class-named constructor. Each object carries its overlay id in a payload;
//! the per-binding dispatch state owns the playback machine, the host source,
//! the retained layer objects and the engine-anchored event receiver.
//!
//! Decoded frames come from the host through [`VideoSource`]. The frame body's
//! [`video_advance`] step advances every open overlay, presents the frame at
//! its current position and delivers the queued events to the script object
//! that owns it.

#![allow(unsafe_code)]

use std::cell::RefCell;
use std::ffi::c_void;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use crate::engine_api::Scene;
use crate::engine_api::{
    FrameCopy, PlayStatus, VideoBounds, VideoEvent, VideoOverlay, blit_frame_to_layer_opacity,
};
use crate::engine_api::{SoundError, SoundSource};
use api::error::MediaError;
use api::media::{DecodedAudio, RgbaFrame, VideoSpec};
use tjs::native_seam::{self, DropHook, MemberFn, NativeInstance, NativeObject};
use tjs::vm::runtime::bridge::{CHandle, retain_host_object};
use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{DetachedValue, MemberRead, NativeClass, Tjs2Engine, Tjs2ValueId, TjsValue};

use crate::collections::Map;
use crate::natives::sound::{SoundState, TVP_VOLUME_SCALE};
use crate::natives::system::{
    EngineBinding, frame_clock_f64, resolve, tjs_string_to_integer, tjs_string_to_real,
};
use crate::storage::strip_file_media;
use crate::{CompatCtx, CompatError, CompatServices};

// ---------------------------------------------------------------------------
// Host seam: decoded video data
// ---------------------------------------------------------------------------

/// Host-supplied decoded video data.
///
/// The host probes the container, decodes frames and hands both to the overlay
/// through this trait. `open` asks for the spec and the frame body asks for the
/// frame at the current position.
pub trait VideoSource {
    /// The decoded stream description for `path`, or `None` when the host has
    /// not decoded that file.
    fn spec(&self, path: &str) -> Option<VideoSpec>;

    /// The decoded frame at `at_ms` for `path`, or `None` when the host has no
    /// frame for that position.
    ///
    /// The frame is shared with the decoder, so the caller does not copy its
    /// pixels.
    fn frame_at(&mut self, path: &str, at_ms: i64) -> Option<Arc<RgbaFrame>>;

    /// The decoded audio track for `path`.
    ///
    /// `Ok(None)` reports that the stream has no audio track; `Err` is a
    /// decode failure (surfaced as a TJS error, never silence). The track is
    /// shared, so a source that decodes it once hands the same buffer to
    /// every caller. The default reports no audio, so a source that only
    /// serves video compiles unchanged.
    fn audio(&mut self, _path: &str) -> Result<Option<Arc<DecodedAudio>>, MediaError> {
        Ok(None)
    }
}

/// Ask a host [`VideoSource`] for a movie's decoded audio track.
///
/// `audio_streams == 0` means the container has no audio stream, so the host
/// is not asked at all. `Ok(None)` reports that the stream has no audio track;
/// `Err` is a real decode failure and is propagated to the caller, never
/// replaced with silence.
pub(crate) fn decoded_audio(
    source: &mut dyn VideoSource,
    path: &str,
    audio_streams: u32,
) -> Result<Option<Arc<DecodedAudio>>, MediaError> {
    if audio_streams == 0 {
        return Ok(None);
    }
    source.audio(path)
}

/// The default host source: a spec plus the pre-decoded frame buffer the host
/// registered. `frame_at` picks the last frame whose timestamp is at or before
/// the requested position (the first frame before the first timestamp).
struct BufferedSource {
    spec: VideoSpec,
    frames: Vec<RgbaFrame>,
}

impl VideoSource for BufferedSource {
    fn spec(&self, _path: &str) -> Option<VideoSpec> {
        Some(self.spec)
    }

    fn frame_at(&mut self, _path: &str, at_ms: i64) -> Option<Arc<RgbaFrame>> {
        let mut chosen = self.frames.first()?;
        for frame in &self.frames {
            if frame.pts_ms as i64 <= at_ms {
                chosen = frame;
            } else {
                break;
            }
        }
        Some(Arc::new(chosen.clone()))
    }
}

/// Install the host-decoded source.
pub(crate) fn set_source(services: &CompatServices, spec: VideoSpec, frames: Vec<RgbaFrame>) {
    let mut state = services.state::<VideoState>();
    state.source = Some(Box::new(BufferedSource { spec, frames }));
}

/// Install an arbitrary decoded [`VideoSource`] for `VideoOverlay`.
///
/// The source is owned by the host's dispatch state and lives as long as the
/// host does; it is called from the VM's single thread.
pub fn set_video_source(ctx: &CompatCtx, source: Box<dyn VideoSource>) {
    // SAFETY: the caller holds a live, bound context.
    let services = unsafe { ctx.services() };
    services.state::<VideoState>().source = Some(source);
}

// ---------------------------------------------------------------------------
// Per-family dispatch state
// ---------------------------------------------------------------------------

/// One overlay's playback value plus the dispatch fields the playback machine
/// does not carry.
struct VideoSlot {
    overlay: VideoOverlay,
    path: String,
    owner: Option<DetachedValue>,
    layer1: Option<LayerRef>,
    layer2: Option<LayerRef>,
    mixing_layer: Option<LayerRef>,
    mixing_layer_alpha: f64,
    mode: i64,
    audio_balance: i64,
    audio_volume: i64,
    enabled_audio_stream: i64,
    enabled_video_stream: i64,
    number_of_audio_stream: i64,
    number_of_video_stream: i64,
    movie_audio: Option<MovieAudio>,
}

impl VideoSlot {
    fn new() -> Self {
        Self {
            overlay: VideoOverlay::new(),
            path: String::new(),
            owner: None,
            layer1: None,
            layer2: None,
            mixing_layer: None,
            mixing_layer_alpha: 1.0,
            mode: 0,
            audio_balance: 0,
            audio_volume: 0,
            enabled_audio_stream: 0,
            enabled_video_stream: 0,
            number_of_audio_stream: 0,
            number_of_video_stream: 0,
            movie_audio: None,
        }
    }

    /// Push this slot's script volume/balance to the mixer voice.
    fn apply_audio(&self, services: &CompatServices) {
        if let Some(audio) = &self.movie_audio {
            audio.apply(
                services,
                SoundState::script_volume_to_gain(self.audio_volume),
                SoundState::script_pan_to_balance(self.audio_balance),
            );
        }
    }

    /// Sync the mixer voice with the overlay's current playback state.
    fn sync_audio(&self, services: &CompatServices, resync: Resync) {
        if let Some(audio) = &self.movie_audio {
            audio.sync(
                services,
                &self.overlay,
                SoundState::script_volume_to_gain(self.audio_volume),
                SoundState::script_pan_to_balance(self.audio_balance),
                resync,
            );
        }
    }

    /// Put the voice on the picture's position when the two have drifted apart.
    fn follow_audio(&self, services: &CompatServices) {
        if let Some(audio) = &self.movie_audio {
            audio.follow_picture(services, &self.overlay);
        }
    }

    /// Drop the mixer voice, if any.
    fn release_audio(&mut self, services: &CompatServices) {
        if let Some(audio) = self.movie_audio.take() {
            audio.detach(services);
        }
    }
}

/// The decoded movie audio and the shared-mixer voice it plays on.
///
/// The value registers the decoded track through [`SoundState`] and keeps only
/// the voice id; the overlay composes it and drives [`Self::sync`] from its own
/// transport. The voice keeps the mixer's own clock, so the picture only puts
/// it back onto its position on an explicit transport command or a real
/// divergence.
pub(crate) struct MovieAudio {
    source: Arc<SoundSource>,
    channel: u64,
}

/// When a movie's mixer voice is put back onto the picture's position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Resync {
    /// Reposition the voice now: a transport command or a loop restart.
    Force,
    /// Leave the voice where it is: the per-frame poll corrects a voice that
    /// has drifted from the picture.
    OnDrift,
}

/// The most the mixer voice may drift from the picture's position before the
/// per-frame poll corrects it, in seconds.
const MOVIE_DRIFT_SECS: f64 = 0.25;

impl MovieAudio {
    /// Wrap `decoded` in an L2 [`SoundSource`] and register it on the shared
    /// mixer as a foreign voice.
    pub(crate) fn attach(
        services: &CompatServices,
        decoded: Arc<DecodedAudio>,
    ) -> Result<Self, SoundError> {
        let source = Arc::new(SoundSource::new(decoded)?);
        let mut sound = services.state::<SoundState>();
        let channel = sound.add_foreign_voice(source.clone())?;
        Ok(Self { source, channel })
    }

    /// Remove the mixer voice.
    pub(crate) fn detach(&self, services: &CompatServices) {
        services
            .state::<SoundState>()
            .remove_foreign_voice(self.channel);
    }

    /// Push only the volume/pan (no playback-state change).
    fn apply(&self, services: &CompatServices, volume: f32, pan: f32) {
        let mut sound = services.state::<SoundState>();
        if let Some(channel) = sound.foreign_voice_mut(self.channel) {
            channel.set_volume(volume);
            channel.set_pan(pan);
        }
    }

    /// Push the volume/pan and the overlay's playback state, and place the
    /// voice on the overlay's position as `resync` asks.
    pub(crate) fn sync(
        &self,
        services: &CompatServices,
        overlay: &VideoOverlay,
        volume: f32,
        pan: f32,
        resync: Resync,
    ) {
        let mut sound = services.state::<SoundState>();
        let Some(channel) = sound.foreign_voice_mut(self.channel) else {
            return;
        };
        channel.set_volume(volume);
        channel.set_pan(pan);
        channel.looping = false;
        if !overlay.is_playing() {
            channel.pause();
            return;
        }
        if channel.is_paused() {
            channel.resume();
        }
        if !channel.is_playing() && !channel.is_done() {
            channel.play(self.source.clone());
        }
        let target = overlay.position_exact_ms() / 1000.0;
        if channel.is_done() {
            if resync == Resync::Force {
                channel.play(self.source.clone());
                channel.set_position(target);
            }
            return;
        }
        if resync == Resync::Force {
            channel.set_position(target);
        }
    }

    /// Put the voice on the picture's position when the two have drifted apart.
    pub(crate) fn follow_picture(&self, services: &CompatServices, overlay: &VideoOverlay) {
        let mut sound = services.state::<SoundState>();
        let Some(channel) = sound.foreign_voice_mut(self.channel) else {
            return;
        };
        if !channel.is_playing() || channel.is_done() {
            return;
        }
        let target = overlay.position_exact_ms() / 1000.0;
        let drift = channel.position_seconds() - target;
        if drift.abs() > MOVIE_DRIFT_SECS {
            channel.set_position(target);
        }
    }
}

/// A retained script `Layer` object plus its scene id.
struct LayerRef {
    keepalive: DetachedValue,
    id: u32,
}

/// The video family's dispatch state.
struct VideoState {
    overlays: Map<u32, VideoSlot>,
    next_id: u32,
    source: Option<Box<dyn VideoSource>>,
    last_advance_ms: f64,
}

impl Default for VideoState {
    fn default() -> Self {
        Self {
            overlays: Map::with_hasher(crate::collections::hasher()),
            next_id: 0,
            source: None,
            last_advance_ms: 0.0,
        }
    }
}

/// The payload of one `VideoOverlay` object.
#[derive(Default)]
struct VideoOverlayInst {
    id: Option<u32>,
    /// The instance's own dispatch handle, held weakly so the payload never
    /// roots its object. A member body records its script deliveries here,
    /// and the instance runs them once its payload borrow is released.
    self_dispatch: Option<Weak<dyn Dispatch>>,
}

/// The instance that owns one payload cell.
///
/// A member body queues its script deliveries on it: the handle is the
/// instance whose `call_member` borrowed the payload, so it is also the
/// instance that runs them when the borrow ends.
fn owning_dispatch(payload: &VideoOverlayInst) -> Result<Rc<dyn Dispatch>, ObjectError> {
    payload
        .self_dispatch
        .as_ref()
        .and_then(Weak::upgrade)
        .ok_or(ObjectError::InvalidObject)
}

// ---------------------------------------------------------------------------
// Marshalling
// ---------------------------------------------------------------------------

fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

/// A write to an instance member on the class object has no payload.
fn class_only() -> ObjectError {
    ObjectError::CallNotServed
}

fn bound(engine: *mut c_void, what: &str) -> Result<(EngineBinding, CompatCtx), ObjectError> {
    let resolved = resolve(engine)
        .ok_or_else(|| engine_error(format!("VideoOverlay.{what}: compat context is not bound")))?;
    let ctx = resolved.ctx();
    Ok((resolved, ctx))
}

fn variant_string(value: &Variant) -> String {
    match value {
        Variant::String(text) => text.to_string(),
        Variant::Integer(number) => number.to_string(),
        Variant::Real(number) => number.to_string(),
        Variant::Void | Variant::Object(_) | Variant::Octet(_) => String::new(),
    }
}

fn variant_bool(value: &Variant) -> bool {
    match value {
        Variant::Integer(number) => *number != 0,
        Variant::Real(number) => *number != 0.0,
        Variant::String(text) => tjs_string_to_integer(&text.to_string()) != 0,
        Variant::Void => false,
        Variant::Object(closure) if closure.is_null() => false,
        Variant::Object(_) | Variant::Octet(_) => true,
    }
}

fn variant_i64(value: &Variant) -> i64 {
    match value {
        Variant::Integer(number) => *number,
        Variant::Real(number) => *number as i64,
        Variant::String(text) => tjs_string_to_integer(&text.to_string()),
        Variant::Void | Variant::Object(_) | Variant::Octet(_) => 0,
    }
}

fn variant_f64(value: &Variant) -> f64 {
    match value {
        Variant::Integer(number) => *number as f64,
        Variant::Real(number) => *number,
        Variant::String(text) => tjs_string_to_real(&text.to_string()),
        Variant::Void | Variant::Object(_) | Variant::Octet(_) => 0.0,
    }
}

/// Retain an object argument, whether the script handed over an engine object
/// or a Rust object published through an engine anchor.
fn retain_argument(
    host: &Tjs2Engine,
    value: &Variant,
    services: &CompatServices,
    what: &str,
) -> Result<DetachedValue, ObjectError> {
    let Variant::Object(closure) = value else {
        return Err(engine_error(format!(
            "VideoOverlay.{what}: expected an object"
        )));
    };
    let object = closure
        .object()
        .ok_or_else(|| engine_error(format!("VideoOverlay.{what}: the object is null")))?;
    match object.engine_id() {
        Some(id) => host
            .duplicate_retained(id)
            .map_err(|error| engine_error(format!("VideoOverlay.{what}: {error}"))),
        None => retain_host_object(host, object, &services.script_globals())
            .map_err(|error| engine_error(format!("VideoOverlay.{what}: {error}"))),
    }
}

/// A retained object as a variant the member can return.
fn object_variant(host: &Tjs2Engine, raw: Tjs2ValueId) -> Result<Variant, ObjectError> {
    let duplicate = host
        .duplicate_retained(raw)
        .map_err(|error| engine_error(format!("VideoOverlay: {error}")))?;
    let handle = CHandle::new(Rc::new(host.share()), duplicate)?;
    Ok(Variant::Object(Closure::bound(Rc::new(handle))))
}

fn window_id(
    host: &Tjs2Engine,
    services: &CompatServices,
    value: &Variant,
) -> Result<u32, ObjectError> {
    let Variant::Object(closure) = value else {
        return Err(engine_error("VideoOverlay: specify a Window"));
    };
    if closure.is_null() {
        return Err(engine_error("VideoOverlay: specify a Window"));
    }
    let keepalive = retain_argument(host, value, services, "specify a Window")?;
    CompatCtx::native_instance_id(host, keepalive.raw_id(), &["Window"])
        .map_err(|error| engine_error(format!("VideoOverlay: specify a Window: {error}")))?
        .ok_or_else(|| engine_error("VideoOverlay: specify a Window"))
}

/// Resolve a layer argument to a retained object and its scene id.
fn resolve_layer_ref(
    host: &Tjs2Engine,
    services: &CompatServices,
    value: &Variant,
) -> Result<Option<LayerRef>, ObjectError> {
    let Variant::Object(closure) = value else {
        return Ok(None);
    };
    if closure.is_null() {
        return Ok(None);
    }
    let keepalive = retain_argument(host, value, services, "specify layer")?;
    let id = CompatCtx::native_instance_id(host, keepalive.raw_id(), &["Layer"])
        .map_err(|error| engine_error(format!("VideoOverlay: specify layer: {error}")))?
        .ok_or_else(|| engine_error("VideoOverlay: specify layer"))?;
    Ok(Some(LayerRef { keepalive, id }))
}

fn member_is_true(host: &Tjs2Engine, id: Tjs2ValueId, name: &str) -> bool {
    match host.member(id, name) {
        Ok(TjsValue::Integer(value)) => value != 0,
        Ok(TjsValue::Real(value)) => value != 0.0,
        _ => true,
    }
}

fn member_as_f64(host: &Tjs2Engine, id: Tjs2ValueId, name: &str) -> Option<f64> {
    match host.member(id, name) {
        Ok(TjsValue::Integer(value)) => Some(value as f64),
        Ok(TjsValue::Real(value)) => Some(value),
        _ => None,
    }
}

/// Clear the mixing-layer binding, preserving the constructor window binding.
fn reset_mixing(slot: &mut VideoSlot) {
    let window = slot.overlay.binding().window;
    slot.overlay.unbind();
    if let Some(window) = window {
        slot.overlay.bind_window(window);
    }
    slot.mixing_layer = None;
    slot.mixing_layer_alpha = 1.0;
}

fn payload_id(payload: &VideoOverlayInst, what: &str) -> Result<u32, ObjectError> {
    payload
        .id
        .ok_or_else(|| engine_error(format!("VideoOverlay.{what}: object is not constructed")))
}

fn allocate_slot(services: &CompatServices) -> u32 {
    let mut state = services.state::<VideoState>();
    let id = state.next_id;
    state.next_id = state.next_id.wrapping_add(1);
    state.overlays.insert(id, VideoSlot::new());
    id
}

fn forget_overlay(services: &CompatServices, id: u32) -> bool {
    let mut state = services.state::<VideoState>();
    let Some(mut slot) = state.overlays.remove(&id) else {
        return false;
    };
    slot.overlay.close();
    slot.release_audio(services);
    true
}

fn with_slot<R>(
    engine: *mut c_void,
    id: u32,
    what: &str,
    f: impl FnOnce(&CompatCtx, &CompatServices, &mut VideoSlot) -> Result<R, ObjectError>,
) -> Result<R, ObjectError> {
    let (_resolved, ctx) = bound(engine, what)?;
    // SAFETY: the context is bound to a live engine and services.
    let services = unsafe { ctx.services() };
    let mut state = services.state::<VideoState>();
    let slot = state
        .overlays
        .get_mut(&id)
        .ok_or_else(|| engine_error(format!("VideoOverlay.{what}: object state is missing")))?;
    f(&ctx, services, slot)
}

/// Apply the stream selection the decoder can serve.
fn select_audio_stream(slot: &mut VideoSlot, stream: i64) -> Result<(), ObjectError> {
    let count = slot.overlay.spec().map_or(0, |spec| spec.audio_streams);
    let in_range = u32::try_from(stream).is_ok_and(|index| index < count);
    if !in_range || slot.enabled_audio_stream == stream {
        return Ok(());
    }
    Err(engine_error(
        "VideoOverlay.selectAudioStream: this decoder decodes a single audio stream",
    ))
}

fn select_video_stream(slot: &mut VideoSlot, stream: i64) -> Result<(), ObjectError> {
    let count = slot.overlay.spec().map_or(0, |spec| spec.video_streams);
    let in_range = u32::try_from(stream).is_ok_and(|index| index < count);
    if !in_range || slot.enabled_video_stream == stream {
        return Ok(());
    }
    Err(engine_error(
        "VideoOverlay.selectVideoStream: this decoder decodes a single video stream",
    ))
}

/// The attached L2 scene, mutably.
fn scene_mut<'a>(ctx: &CompatCtx) -> Result<&'a mut Scene, String> {
    // SAFETY: the host keeps the attached scene alive for the binding's
    // lifetime and the VM is single-threaded.
    let ptr = unsafe { ctx.services() }
        .scene()
        .ok_or_else(|| "VideoOverlay: no scene attached".to_string())?;
    // SAFETY: see above.
    Ok(unsafe { &mut *ptr })
}

// ---------------------------------------------------------------------------
// Event dispatch
// ---------------------------------------------------------------------------

/// A sink the event mapper calls for each queued [`VideoEvent`].
trait EventSink {
    /// Deliver `member` to the owner with `args`.
    fn deliver(&self, member: &str, args: &[TjsValue]) -> Result<(), String>;
}

/// Map queued L2 events to the script `on*` members.
fn dispatch_events_with(sink: &dyn EventSink, events: &[VideoEvent]) {
    for event in events {
        let (member, args) = match event {
            VideoEvent::StatusChanged(status) => (
                "onStatusChanged",
                vec![TjsValue::String(status.as_str().to_string())],
            ),
            VideoEvent::Period(reason) => ("onPeriod", vec![TjsValue::Integer(reason.code())]),
            VideoEvent::FrameUpdate(frame) => ("onFrameUpdate", vec![TjsValue::Integer(*frame)]),
            VideoEvent::TransitionComplete => continue,
        };
        if let Err(error) = sink.deliver(member, &args) {
            log::warn!("compat.video: {member} handler failed: {error}");
        }
    }
}

/// The real sink: call the member on the engine-owned anchor of the owner.
struct EngineSink<'a> {
    host: &'a Tjs2Engine,
    owner: Tjs2ValueId,
}

impl EventSink for EngineSink<'_> {
    fn deliver(&self, member: &str, args: &[TjsValue]) -> Result<(), String> {
        match self.host.member_read(self.owner, member) {
            Ok(MemberRead::Object(_)) => {}
            Ok(_) => return Ok(()),
            Err(error) => return Err(error),
        }
        self.host.call_member(self.owner, member, args).map(|_| ())
    }
}

fn dispatch_events(host: &Tjs2Engine, owner: Tjs2ValueId, events: &[VideoEvent]) {
    match host.is_valid(owner) {
        Ok(true) => {}
        Ok(false) => return,
        Err(error) => {
            log::warn!("compat.video: the event owner could not be checked: {error}");
            return;
        }
    }
    let sink = EngineSink { host, owner };
    dispatch_events_with(&sink, events);
}

/// The events one status list maps to.
fn status_events(statuses: &[PlayStatus]) -> Vec<VideoEvent> {
    statuses
        .iter()
        .copied()
        .map(VideoEvent::StatusChanged)
        .collect()
}

/// Queue the deliveries of one member's status list on the instance that owns
/// the member's payload.
///
/// The instance runs them once the member's payload borrow is released and
/// before the member answers, so a handler may read and write the overlay that
/// dispatched them.
fn defer_statuses(
    host: &'static Tjs2Engine,
    receiver: &dyn Dispatch,
    owner: Option<Tjs2ValueId>,
    statuses: &[PlayStatus],
) -> Result<(), ObjectError> {
    let (Some(owner), false) = (owner, statuses.is_empty()) else {
        return Ok(());
    };
    let events = status_events(statuses);
    receiver.defer(Box::new(move || {
        dispatch_events(host, owner, &events);
        Ok(Variant::Void)
    }))
}

// ---------------------------------------------------------------------------
// Member bodies
// ---------------------------------------------------------------------------

type VideoGetter = fn(&VideoSlot) -> Variant;
type VideoSetter =
    fn(&CompatCtx, &CompatServices, &mut VideoSlot, &Variant) -> Result<(), ObjectError>;
type VideoMethod = fn(
    &CompatCtx,
    &CompatServices,
    &mut VideoSlot,
    &[Variant],
) -> Result<Vec<PlayStatus>, ObjectError>;

fn property(
    engine: *mut c_void,
    what: &'static str,
    get: VideoGetter,
    set: Option<VideoSetter>,
) -> MemberFn {
    native_seam::property::<VideoOverlayInst>(
        move |payload| {
            let id = payload_id(payload, what)?;
            with_slot(engine, id, what, |_ctx, _services, slot| Ok(get(slot)))
        },
        set.map(|set| {
            move |payload: &mut VideoOverlayInst, value: &Variant| {
                let id = payload_id(payload, what)?;
                with_slot(engine, id, what, |ctx, services, slot| {
                    set(ctx, services, slot, value)?;
                    Ok(Variant::Void)
                })
            }
        }),
        class_only,
    )
}

fn method(engine: *mut c_void, what: &'static str, body: VideoMethod) -> MemberFn {
    native_seam::refused_instance::<VideoOverlayInst>(move |payload, arguments, _objthis| {
        let id = payload_id(payload, what)?;
        let receiver = owning_dispatch(payload)?;
        let (owner, statuses) = with_slot(engine, id, what, |ctx, services, slot| {
            let statuses = body(ctx, services, slot, arguments)?;
            Ok((slot.owner.as_ref().map(|owner| owner.raw_id()), statuses))
        })?;
        let host = bound(engine, what)?.0.engine();
        defer_statuses(host, receiver.as_ref(), owner, &statuses)?;
        Ok(Variant::Void)
    })
}

fn no_change() -> Vec<PlayStatus> {
    Vec::new()
}

fn close_method(
    _ctx: &CompatCtx,
    services: &CompatServices,
    slot: &mut VideoSlot,
    _arguments: &[Variant],
) -> Result<Vec<PlayStatus>, ObjectError> {
    slot.overlay.close();
    slot.release_audio(services);
    slot.path.clear();
    slot.number_of_audio_stream = 0;
    slot.number_of_video_stream = 0;
    slot.enabled_audio_stream = -1;
    slot.enabled_video_stream = -1;
    slot.audio_volume = 0;
    slot.audio_balance = 0;
    Ok(slot.overlay.take_status_events())
}

fn play_method(
    _ctx: &CompatCtx,
    services: &CompatServices,
    slot: &mut VideoSlot,
    _arguments: &[Variant],
) -> Result<Vec<PlayStatus>, ObjectError> {
    if slot.overlay.is_open() {
        slot.overlay
            .play()
            .map_err(|error| engine_error(format!("VideoOverlay.play: {error}")))?;
        slot.sync_audio(services, Resync::Force);
    }
    Ok(slot.overlay.take_status_events())
}

fn pause_method(
    _ctx: &CompatCtx,
    services: &CompatServices,
    slot: &mut VideoSlot,
    _arguments: &[Variant],
) -> Result<Vec<PlayStatus>, ObjectError> {
    if slot.overlay.is_open() {
        slot.overlay
            .pause()
            .map_err(|error| engine_error(format!("VideoOverlay.pause: {error}")))?;
        slot.sync_audio(services, Resync::Force);
    }
    Ok(slot.overlay.take_status_events())
}

fn stop_method(
    _ctx: &CompatCtx,
    services: &CompatServices,
    slot: &mut VideoSlot,
    _arguments: &[Variant],
) -> Result<Vec<PlayStatus>, ObjectError> {
    if slot.overlay.is_open() {
        slot.overlay
            .stop()
            .map_err(|error| engine_error(format!("VideoOverlay.stop: {error}")))?;
        slot.sync_audio(services, Resync::Force);
    }
    Ok(slot.overlay.take_status_events())
}

fn rewind_method(
    _ctx: &CompatCtx,
    services: &CompatServices,
    slot: &mut VideoSlot,
    _arguments: &[Variant],
) -> Result<Vec<PlayStatus>, ObjectError> {
    slot.overlay.rewind();
    slot.sync_audio(services, Resync::Force);
    Ok(slot.overlay.take_status_events())
}

fn prepare_method(
    _ctx: &CompatCtx,
    services: &CompatServices,
    slot: &mut VideoSlot,
    _arguments: &[Variant],
) -> Result<Vec<PlayStatus>, ObjectError> {
    if slot.overlay.is_open() && slot.mode == MODE_LAYER {
        slot.overlay
            .prepare()
            .map_err(|error| engine_error(format!("VideoOverlay.prepare: {error}")))?;
        slot.sync_audio(services, Resync::Force);
    }
    Ok(slot.overlay.take_status_events())
}

fn set_pos_method(
    ctx: &CompatCtx,
    _services: &CompatServices,
    slot: &mut VideoSlot,
    arguments: &[Variant],
) -> Result<Vec<PlayStatus>, ObjectError> {
    if arguments.len() < 2 {
        return Err(engine_error("VideoOverlay.setPos requires 2 arguments"));
    }
    let left = variant_i64(&arguments[0]) as i32;
    let top = variant_i64(&arguments[1]) as i32;
    if slot.mode == MODE_LAYER {
        let scene = scene_mut(ctx).map_err(engine_error)?;
        for layer in [slot.layer1.as_ref(), slot.layer2.as_ref()]
            .into_iter()
            .flatten()
        {
            if let Some(state) = scene.layer_mut(layer.id) {
                state.rect.x = left;
                state.rect.y = top;
            }
        }
    } else {
        slot.overlay.set_position(left, top);
    }
    Ok(no_change())
}

fn set_size_method(
    _ctx: &CompatCtx,
    _services: &CompatServices,
    slot: &mut VideoSlot,
    arguments: &[Variant],
) -> Result<Vec<PlayStatus>, ObjectError> {
    if arguments.len() < 2 {
        return Err(engine_error("VideoOverlay.setSize requires 2 arguments"));
    }
    let width = variant_i64(&arguments[0]).max(0) as u32;
    let height = variant_i64(&arguments[1]).max(0) as u32;
    if slot.mode != MODE_LAYER {
        slot.overlay.set_size(width, height);
    }
    Ok(no_change())
}

fn set_bounds_method(
    _ctx: &CompatCtx,
    _services: &CompatServices,
    slot: &mut VideoSlot,
    arguments: &[Variant],
) -> Result<Vec<PlayStatus>, ObjectError> {
    if arguments.len() < 4 {
        return Err(engine_error("VideoOverlay.setBounds requires 4 arguments"));
    }
    let bounds = VideoBounds::new(
        variant_i64(&arguments[0]) as i32,
        variant_i64(&arguments[1]) as i32,
        variant_i64(&arguments[2]).max(0) as u32,
        variant_i64(&arguments[3]).max(0) as u32,
    );
    if slot.mode != MODE_LAYER {
        slot.overlay.bounds = bounds;
    }
    Ok(no_change())
}

fn set_segment_loop_method(
    _ctx: &CompatCtx,
    _services: &CompatServices,
    slot: &mut VideoSlot,
    arguments: &[Variant],
) -> Result<Vec<PlayStatus>, ObjectError> {
    if arguments.len() < 2 {
        return Err(engine_error(
            "VideoOverlay.setSegmentLoop requires 2 arguments",
        ));
    }
    slot.overlay
        .set_segment_loop(variant_i64(&arguments[0]), variant_i64(&arguments[1]));
    Ok(no_change())
}

fn cancel_segment_loop_method(
    _ctx: &CompatCtx,
    _services: &CompatServices,
    slot: &mut VideoSlot,
    _arguments: &[Variant],
) -> Result<Vec<PlayStatus>, ObjectError> {
    slot.overlay.cancel_segment_loop();
    Ok(no_change())
}

fn set_period_event_method(
    _ctx: &CompatCtx,
    _services: &CompatServices,
    slot: &mut VideoSlot,
    arguments: &[Variant],
) -> Result<Vec<PlayStatus>, ObjectError> {
    let frame = match arguments.len() {
        0 => -1,
        1 => variant_i64(&arguments[0]),
        _ => return Ok(no_change()),
    };
    slot.overlay.set_period_event(frame);
    Ok(no_change())
}

fn cancel_period_event_method(
    _ctx: &CompatCtx,
    _services: &CompatServices,
    slot: &mut VideoSlot,
    _arguments: &[Variant],
) -> Result<Vec<PlayStatus>, ObjectError> {
    slot.overlay.cancel_period_event();
    Ok(no_change())
}

fn set_mixing_layer_method(
    ctx: &CompatCtx,
    services: &CompatServices,
    slot: &mut VideoSlot,
    arguments: &[Variant],
) -> Result<Vec<PlayStatus>, ObjectError> {
    let value = arguments
        .first()
        .ok_or_else(|| engine_error("VideoOverlay.setMixingLayer requires 1 argument"))?;
    // SAFETY: the context is bound to a live engine.
    let host = unsafe { ctx.engine() };
    let layer = resolve_layer_ref(host, services, value)?;
    let stored = match layer {
        Some(layer) if member_is_true(host, layer.keepalive.raw_id(), "visible") => {
            let opacity = member_as_f64(host, layer.keepalive.raw_id(), "opacity").unwrap_or(255.0);
            Some((layer, (opacity / 255.0).clamp(0.0, 1.0)))
        }
        _ => None,
    };
    match stored {
        Some((layer, alpha)) => {
            slot.overlay.bind_layer(layer.id);
            slot.overlay.set_binding_alpha(alpha as f32);
            slot.mixing_layer = Some(layer);
            slot.mixing_layer_alpha = alpha;
        }
        None => reset_mixing(slot),
    }
    Ok(no_change())
}

fn reset_mixing_layer_method(
    _ctx: &CompatCtx,
    _services: &CompatServices,
    slot: &mut VideoSlot,
    _arguments: &[Variant],
) -> Result<Vec<PlayStatus>, ObjectError> {
    reset_mixing(slot);
    Ok(no_change())
}

fn select_audio_stream_method(
    _ctx: &CompatCtx,
    _services: &CompatServices,
    slot: &mut VideoSlot,
    arguments: &[Variant],
) -> Result<Vec<PlayStatus>, ObjectError> {
    let stream = arguments
        .first()
        .ok_or_else(|| engine_error("VideoOverlay.selectAudioStream requires 1 argument"))?;
    let stream = variant_i64(stream);
    if slot.overlay.is_open() {
        select_audio_stream(slot, stream)?;
    }
    Ok(no_change())
}

fn no_op_method(
    _ctx: &CompatCtx,
    _services: &CompatServices,
    _slot: &mut VideoSlot,
    _arguments: &[Variant],
) -> Result<Vec<PlayStatus>, ObjectError> {
    Ok(no_change())
}

// -- property bodies --------------------------------------------------------

fn left_get(slot: &VideoSlot) -> Variant {
    Variant::Integer(i64::from(slot.overlay.bounds.left))
}

fn left_set(
    ctx: &CompatCtx,
    _services: &CompatServices,
    slot: &mut VideoSlot,
    value: &Variant,
) -> Result<(), ObjectError> {
    let left = variant_i64(value) as i32;
    if slot.mode == MODE_LAYER {
        let scene = scene_mut(ctx).map_err(engine_error)?;
        for layer in [slot.layer1.as_ref(), slot.layer2.as_ref()]
            .into_iter()
            .flatten()
        {
            if let Some(state) = scene.layer_mut(layer.id) {
                state.rect.x = left;
            }
        }
    } else {
        let top = slot.overlay.bounds.top;
        slot.overlay.set_position(left, top);
    }
    Ok(())
}

fn top_get(slot: &VideoSlot) -> Variant {
    Variant::Integer(i64::from(slot.overlay.bounds.top))
}

fn top_set(
    ctx: &CompatCtx,
    _services: &CompatServices,
    slot: &mut VideoSlot,
    value: &Variant,
) -> Result<(), ObjectError> {
    let top = variant_i64(value) as i32;
    if slot.mode == MODE_LAYER {
        let scene = scene_mut(ctx).map_err(engine_error)?;
        for layer in [slot.layer1.as_ref(), slot.layer2.as_ref()]
            .into_iter()
            .flatten()
        {
            if let Some(state) = scene.layer_mut(layer.id) {
                state.rect.y = top;
            }
        }
    } else {
        let left = slot.overlay.bounds.left;
        slot.overlay.set_position(left, top);
    }
    Ok(())
}

fn width_get(slot: &VideoSlot) -> Variant {
    Variant::Integer(i64::from(slot.overlay.bounds.width))
}

fn width_set(
    _ctx: &CompatCtx,
    _services: &CompatServices,
    slot: &mut VideoSlot,
    value: &Variant,
) -> Result<(), ObjectError> {
    if slot.mode != MODE_LAYER {
        let height = slot.overlay.bounds.height;
        slot.overlay
            .set_size(variant_i64(value).max(0) as u32, height);
    }
    Ok(())
}

fn height_get(slot: &VideoSlot) -> Variant {
    Variant::Integer(i64::from(slot.overlay.bounds.height))
}

fn height_set(
    _ctx: &CompatCtx,
    _services: &CompatServices,
    slot: &mut VideoSlot,
    value: &Variant,
) -> Result<(), ObjectError> {
    if slot.mode != MODE_LAYER {
        let width = slot.overlay.bounds.width;
        slot.overlay
            .set_size(width, variant_i64(value).max(0) as u32);
    }
    Ok(())
}

fn visible_get(slot: &VideoSlot) -> Variant {
    Variant::Integer(i64::from(slot.overlay.visible()))
}

fn visible_set(
    ctx: &CompatCtx,
    _services: &CompatServices,
    slot: &mut VideoSlot,
    value: &Variant,
) -> Result<(), ObjectError> {
    let visible = variant_bool(value);
    slot.overlay.set_visible(visible);
    if slot.overlay.is_open() && slot.mode == MODE_LAYER {
        let scene = scene_mut(ctx).map_err(engine_error)?;
        for layer in [slot.layer1.as_ref(), slot.layer2.as_ref()]
            .into_iter()
            .flatten()
        {
            if let Some(state) = scene.layer_mut(layer.id) {
                state.visible = visible;
            }
        }
    }
    Ok(())
}

fn position_get(slot: &VideoSlot) -> Variant {
    Variant::Integer(if slot.overlay.is_open() {
        slot.overlay.position_ms()
    } else {
        0
    })
}

fn position_set(
    _ctx: &CompatCtx,
    services: &CompatServices,
    slot: &mut VideoSlot,
    value: &Variant,
) -> Result<(), ObjectError> {
    if slot.overlay.is_open() {
        slot.overlay.seek_ms(variant_i64(value));
        slot.sync_audio(services, Resync::Force);
    }
    Ok(())
}

fn frame_get(slot: &VideoSlot) -> Variant {
    Variant::Integer(if slot.overlay.is_open() {
        slot.overlay.frame()
    } else {
        0
    })
}

fn frame_set(
    _ctx: &CompatCtx,
    services: &CompatServices,
    slot: &mut VideoSlot,
    value: &Variant,
) -> Result<(), ObjectError> {
    if slot.overlay.is_open() {
        slot.overlay.seek_frame(variant_i64(value));
        slot.sync_audio(services, Resync::Force);
    }
    Ok(())
}

fn loop_get(slot: &VideoSlot) -> Variant {
    Variant::Integer(i64::from(slot.overlay.looping))
}

fn loop_set(
    _ctx: &CompatCtx,
    _services: &CompatServices,
    slot: &mut VideoSlot,
    value: &Variant,
) -> Result<(), ObjectError> {
    slot.overlay.looping = variant_bool(value);
    Ok(())
}

fn mode_get(slot: &VideoSlot) -> Variant {
    Variant::Integer(slot.mode)
}

fn mode_set(
    _ctx: &CompatCtx,
    _services: &CompatServices,
    slot: &mut VideoSlot,
    value: &Variant,
) -> Result<(), ObjectError> {
    if !slot.overlay.is_open() {
        slot.mode = variant_i64(value);
    }
    Ok(())
}

fn play_rate_get(slot: &VideoSlot) -> Variant {
    Variant::Real(if slot.overlay.is_open() {
        slot.overlay.play_rate
    } else {
        0.0
    })
}

fn play_rate_set(
    _ctx: &CompatCtx,
    _services: &CompatServices,
    slot: &mut VideoSlot,
    value: &Variant,
) -> Result<(), ObjectError> {
    if slot.overlay.is_open() {
        slot.overlay.play_rate = variant_f64(value);
    }
    Ok(())
}

fn period_event_frame_get(slot: &VideoSlot) -> Variant {
    Variant::Integer(slot.overlay.period_event().unwrap_or(-1))
}

fn period_event_frame_set(
    _ctx: &CompatCtx,
    _services: &CompatServices,
    slot: &mut VideoSlot,
    value: &Variant,
) -> Result<(), ObjectError> {
    slot.overlay.set_period_event(variant_i64(value));
    Ok(())
}

fn segment_loop_start_get(slot: &VideoSlot) -> Variant {
    Variant::Integer(match slot.overlay.segment_loop() {
        Some((start, _)) => start,
        None => -1,
    })
}

fn segment_loop_end_get(slot: &VideoSlot) -> Variant {
    Variant::Integer(match slot.overlay.segment_loop() {
        Some((_, end)) => end,
        None => -1,
    })
}

fn audio_balance_get(slot: &VideoSlot) -> Variant {
    Variant::Integer(if slot.overlay.is_open() {
        slot.audio_balance
    } else {
        0
    })
}

fn audio_balance_set(
    _ctx: &CompatCtx,
    services: &CompatServices,
    slot: &mut VideoSlot,
    value: &Variant,
) -> Result<(), ObjectError> {
    if slot.overlay.is_open() {
        slot.audio_balance = variant_i64(value);
        slot.apply_audio(services);
    }
    Ok(())
}

fn audio_volume_get(slot: &VideoSlot) -> Variant {
    Variant::Integer(if slot.overlay.is_open() {
        slot.audio_volume
    } else {
        0
    })
}

fn audio_volume_set(
    _ctx: &CompatCtx,
    services: &CompatServices,
    slot: &mut VideoSlot,
    value: &Variant,
) -> Result<(), ObjectError> {
    if slot.overlay.is_open() {
        slot.audio_volume = variant_i64(value);
        slot.apply_audio(services);
    }
    Ok(())
}

fn enabled_audio_stream_get(slot: &VideoSlot) -> Variant {
    Variant::Integer(if slot.overlay.is_open() {
        slot.enabled_audio_stream
    } else {
        -1
    })
}

fn enabled_audio_stream_set(
    _ctx: &CompatCtx,
    _services: &CompatServices,
    slot: &mut VideoSlot,
    value: &Variant,
) -> Result<(), ObjectError> {
    if slot.overlay.is_open() {
        select_audio_stream(slot, variant_i64(value))?;
    }
    Ok(())
}

fn enabled_video_stream_get(slot: &VideoSlot) -> Variant {
    Variant::Integer(if slot.overlay.is_open() {
        slot.enabled_video_stream
    } else {
        -1
    })
}

fn enabled_video_stream_set(
    _ctx: &CompatCtx,
    _services: &CompatServices,
    slot: &mut VideoSlot,
    value: &Variant,
) -> Result<(), ObjectError> {
    if slot.overlay.is_open() {
        select_video_stream(slot, variant_i64(value))?;
    }
    Ok(())
}

fn mixing_movie_alpha_get(slot: &VideoSlot) -> Variant {
    Variant::Real(if slot.overlay.is_open() { 1.0 } else { 0.0 })
}

fn mixing_movie_bg_get(slot: &VideoSlot) -> Variant {
    Variant::Integer(if slot.overlay.is_open() {
        0xFF00_0000_i64
    } else {
        0
    })
}

fn inert_set(
    _ctx: &CompatCtx,
    _services: &CompatServices,
    _slot: &mut VideoSlot,
    _value: &Variant,
) -> Result<(), ObjectError> {
    Ok(())
}

fn backend_real_get(_slot: &VideoSlot) -> Variant {
    Variant::Real(-1.0)
}

fn original_width_get(slot: &VideoSlot) -> Variant {
    Variant::Integer(match slot.overlay.spec() {
        Some(spec) => i64::from(spec.width),
        None => 0,
    })
}

fn original_height_get(slot: &VideoSlot) -> Variant {
    Variant::Integer(match slot.overlay.spec() {
        Some(spec) => i64::from(spec.height),
        None => 0,
    })
}

fn number_of_frame_get(slot: &VideoSlot) -> Variant {
    Variant::Integer(slot.overlay.total_frames())
}

fn fps_get(slot: &VideoSlot) -> Variant {
    Variant::Real(slot.overlay.fps())
}

fn total_time_get(slot: &VideoSlot) -> Variant {
    Variant::Integer(slot.overlay.duration_ms())
}

fn number_of_audio_stream_get(slot: &VideoSlot) -> Variant {
    Variant::Integer(slot.number_of_audio_stream)
}

fn number_of_video_stream_get(slot: &VideoSlot) -> Variant {
    Variant::Integer(slot.number_of_video_stream)
}

// ---------------------------------------------------------------------------
// One Rust member table
// ---------------------------------------------------------------------------

fn drop_hook(engine: *mut c_void) -> DropHook<VideoOverlayInst> {
    Rc::new(move |payload| {
        let Some(id) = payload.id.take() else {
            return;
        };
        if let Some(resolved) = resolve(engine) {
            let ctx = resolved.ctx();
            // SAFETY: the resolved context is bound and alive.
            let services = unsafe { ctx.services() };
            forget_overlay(services, id);
        }
    })
}

fn make_instance(
    class: &Rc<NativeClass>,
    engine: *mut c_void,
) -> Result<Rc<NativeInstance<VideoOverlayInst>>, ObjectError> {
    let (resolved, ctx) = bound(engine, "VideoOverlay")?;
    // SAFETY: the context is bound to a live engine.
    let services = unsafe { ctx.services() };
    let id = allocate_slot(services);
    let instance = NativeInstance::with_drop(
        class,
        "VideoOverlay",
        VideoOverlayInst {
            id: Some(id),
            self_dispatch: None,
        },
        Some(drop_hook(engine)),
    );
    let receiver: Rc<dyn Dispatch> = instance.clone();
    instance
        .payload()
        .downcast_ref::<RefCell<VideoOverlayInst>>()
        .ok_or(ObjectError::InvalidObject)?
        .borrow_mut()
        .self_dispatch = Some(Rc::downgrade(&receiver));
    match retain_host_object(resolved.engine(), &receiver, &services.script_globals()) {
        Ok(owner) => {
            let mut state = services.state::<VideoState>();
            let slot = state
                .overlays
                .get_mut(&id)
                .ok_or_else(|| engine_error("VideoOverlay: object state is missing"))?;
            slot.owner = Some(owner);
        }
        Err(error) => {
            forget_overlay(services, id);
            return Err(engine_error(format!(
                "VideoOverlay: cannot publish the event owner: {error}"
            )));
        }
    }
    Ok(instance)
}

fn install_constructor(
    class: &Rc<NativeClass>,
    receiver: &Rc<dyn Dispatch>,
    engine: *mut c_void,
) -> Result<(), ObjectError> {
    class.install_named_constructor(receiver, move |arguments, instance| {
        let cell = instance
            .payload()
            .downcast_ref::<RefCell<VideoOverlayInst>>()
            .ok_or(ObjectError::InvalidObject)?;
        let id = cell.borrow().id.ok_or(ObjectError::InvalidObject)?;
        bind_window(engine, id, arguments)
    })?;
    Ok(())
}

fn bind_window(
    engine: *mut c_void,
    id: u32,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let (resolved, ctx) = bound(engine, "VideoOverlay")?;
    // SAFETY: the context is bound to a live engine.
    let services = unsafe { ctx.services() };
    let value = arguments
        .first()
        .ok_or_else(|| engine_error("VideoOverlay: a Window argument is required"))?;
    let window = window_id(resolved.engine(), services, value)?;
    with_slot(engine, id, "VideoOverlay", |_ctx, _services, slot| {
        slot.overlay.bind_window(window);
        Ok(Variant::Void)
    })
}

fn open_method(
    engine: *mut c_void,
    id: u32,
    receiver: &dyn Dispatch,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let (resolved, ctx) = bound(engine, "open")?;
    // SAFETY: the context is bound to a live engine.
    let services = unsafe { ctx.services() };
    let path_value = arguments
        .first()
        .ok_or_else(|| engine_error("VideoOverlay.open requires 1 argument"))?;
    let path = variant_string(path_value);
    let lookup = strip_file_media(&path);
    let (spec, audio) = {
        let mut state = services.state::<VideoState>();
        let source = state.source.as_mut().ok_or_else(|| {
            engine_error(format!("VideoOverlay.open: no decoded source for {path:?}"))
        })?;
        let spec = source.spec(lookup).ok_or_else(|| {
            engine_error(format!("VideoOverlay.open: no decoded source for {path:?}"))
        })?;
        let audio = decoded_audio(source.as_mut(), lookup, spec.audio_streams)
            .map_err(|error| engine_error(format!("VideoOverlay.open: {error}")))?;
        (spec, audio)
    };
    let owner = with_slot(engine, id, "open", |_ctx, _services, slot| {
        slot.release_audio(services);
        slot.overlay
            .open(spec)
            .map_err(|error| engine_error(format!("VideoOverlay.open: {error}")))?;
        slot.path = lookup.to_string();
        slot.number_of_audio_stream = i64::from(spec.audio_streams);
        slot.number_of_video_stream = i64::from(spec.video_streams);
        slot.enabled_audio_stream = if spec.audio_streams > 0 {
            i64::from(spec.audio_stream)
        } else {
            -1
        };
        slot.enabled_video_stream = if spec.video_streams > 0 {
            i64::from(spec.video_stream)
        } else {
            -1
        };
        if spec.audio_streams > 0 {
            slot.audio_volume = TVP_VOLUME_SCALE as i64;
            slot.audio_balance = 0;
        } else {
            slot.audio_volume = 0;
            slot.audio_balance = 0;
        }
        if let Some(decoded) = audio {
            match MovieAudio::attach(services, decoded) {
                Ok(movie_audio) => {
                    slot.movie_audio = Some(movie_audio);
                    slot.sync_audio(services, Resync::Force);
                }
                Err(error) => {
                    slot.overlay.close();
                    slot.path.clear();
                    slot.number_of_audio_stream = 0;
                    slot.number_of_video_stream = 0;
                    slot.enabled_audio_stream = -1;
                    slot.enabled_video_stream = -1;
                    slot.audio_volume = 0;
                    slot.audio_balance = 0;
                    return Err(engine_error(format!(
                        "VideoOverlay.open: cannot play movie audio: {error}"
                    )));
                }
            }
        }
        Ok((
            slot.owner.as_ref().map(|owner| owner.raw_id()),
            slot.overlay.take_status_events(),
        ))
    })?;
    defer_statuses(resolved.engine(), receiver, owner.0, &owner.1)?;
    Ok(Variant::Void)
}

fn video_class(engine: *mut c_void) -> Rc<NativeClass> {
    let mut table: Vec<(&'static str, MemberFn)> = vec![
        (
            "VideoOverlay",
            native_seam::instance::<VideoOverlayInst>(move |payload, arguments, _objthis| {
                let id = payload_id(payload, "VideoOverlay")?;
                bind_window(engine, id, arguments)
            }),
        ),
        (
            "open",
            native_seam::refused_instance::<VideoOverlayInst>(
                move |payload, arguments, _objthis| {
                    let id = payload_id(payload, "open")?;
                    let receiver = owning_dispatch(payload)?;
                    open_method(engine, id, receiver.as_ref(), arguments)
                },
            ),
        ),
        ("close", method(engine, "close", close_method)),
        ("play", method(engine, "play", play_method)),
        ("pause", method(engine, "pause", pause_method)),
        ("stop", method(engine, "stop", stop_method)),
        ("rewind", method(engine, "rewind", rewind_method)),
        ("prepare", method(engine, "prepare", prepare_method)),
        ("setPos", method(engine, "setPos", set_pos_method)),
        ("setSize", method(engine, "setSize", set_size_method)),
        ("setBounds", method(engine, "setBounds", set_bounds_method)),
        (
            "setSegmentLoop",
            method(engine, "setSegmentLoop", set_segment_loop_method),
        ),
        (
            "cancelSegmentLoop",
            method(engine, "cancelSegmentLoop", cancel_segment_loop_method),
        ),
        (
            "setPeriodEvent",
            method(engine, "setPeriodEvent", set_period_event_method),
        ),
        (
            "cancelPeriodEvent",
            method(engine, "cancelPeriodEvent", cancel_period_event_method),
        ),
        (
            "setMixingLayer",
            method(engine, "setMixingLayer", set_mixing_layer_method),
        ),
        (
            "resetMixingLayer",
            method(engine, "resetMixingLayer", reset_mixing_layer_method),
        ),
        (
            "selectAudioStream",
            method(engine, "selectAudioStream", select_audio_stream_method),
        ),
        (
            "onStatusChanged",
            method(engine, "onStatusChanged", no_op_method),
        ),
        (
            "onCallbackCommand",
            method(engine, "onCallbackCommand", no_op_method),
        ),
        ("onPeriod", method(engine, "onPeriod", no_op_method)),
        (
            "onFrameUpdate",
            method(engine, "onFrameUpdate", no_op_method),
        ),
        (
            "finalize",
            native_seam::instance::<VideoOverlayInst>(move |payload, _arguments, _objthis| {
                if let Some(id) = payload.id.take() {
                    let (_resolved, ctx) = bound(engine, "finalize")?;
                    // SAFETY: the context is bound to a live engine.
                    let services = unsafe { ctx.services() };
                    forget_overlay(services, id);
                }
                Ok(Variant::Void)
            }),
        ),
    ];

    let ro = |name: &'static str, get: VideoGetter| property(engine, name, get, None);
    let rw = |name: &'static str, get: VideoGetter, set: VideoSetter| {
        property(engine, name, get, Some(set))
    };
    table.extend([
        ("left", rw("left", left_get, left_set)),
        ("top", rw("top", top_get, top_set)),
        ("width", rw("width", width_get, width_set)),
        ("height", rw("height", height_get, height_set)),
        ("visible", rw("visible", visible_get, visible_set)),
        ("position", rw("position", position_get, position_set)),
        ("frame", rw("frame", frame_get, frame_set)),
        ("loop", rw("loop", loop_get, loop_set)),
        ("mode", rw("mode", mode_get, mode_set)),
        ("playRate", rw("playRate", play_rate_get, play_rate_set)),
        (
            "periodEventFrame",
            rw(
                "periodEventFrame",
                period_event_frame_get,
                period_event_frame_set,
            ),
        ),
        (
            "segmentLoopStartFrame",
            ro("segmentLoopStartFrame", segment_loop_start_get),
        ),
        (
            "segmentLoopEndFrame",
            ro("segmentLoopEndFrame", segment_loop_end_get),
        ),
        (
            "audioBalance",
            rw("audioBalance", audio_balance_get, audio_balance_set),
        ),
        (
            "audioVolume",
            rw("audioVolume", audio_volume_get, audio_volume_set),
        ),
        (
            "enabledAudioStream",
            rw(
                "enabledAudioStream",
                enabled_audio_stream_get,
                enabled_audio_stream_set,
            ),
        ),
        (
            "enabledVideoStream",
            rw(
                "enabledVideoStream",
                enabled_video_stream_get,
                enabled_video_stream_set,
            ),
        ),
        (
            "mixingMovieAlpha",
            rw("mixingMovieAlpha", mixing_movie_alpha_get, inert_set),
        ),
        (
            "mixingMovieBGColor",
            rw("mixingMovieBGColor", mixing_movie_bg_get, inert_set),
        ),
        ("contrast", rw("contrast", backend_real_get, inert_set)),
        ("contrastRangeMin", ro("contrastRangeMin", backend_real_get)),
        ("contrastRangeMax", ro("contrastRangeMax", backend_real_get)),
        (
            "contrastDefaultValue",
            ro("contrastDefaultValue", backend_real_get),
        ),
        ("contrastStepSize", ro("contrastStepSize", backend_real_get)),
        ("brightness", rw("brightness", backend_real_get, inert_set)),
        (
            "brightnessRangeMin",
            ro("brightnessRangeMin", backend_real_get),
        ),
        (
            "brightnessRangeMax",
            ro("brightnessRangeMax", backend_real_get),
        ),
        (
            "brightnessDefaultValue",
            ro("brightnessDefaultValue", backend_real_get),
        ),
        (
            "brightnessStepSize",
            ro("brightnessStepSize", backend_real_get),
        ),
        ("hue", rw("hue", backend_real_get, inert_set)),
        ("hueRangeMin", ro("hueRangeMin", backend_real_get)),
        ("hueRangeMax", ro("hueRangeMax", backend_real_get)),
        ("hueDefaultValue", ro("hueDefaultValue", backend_real_get)),
        ("hueStepSize", ro("hueStepSize", backend_real_get)),
        ("saturation", rw("saturation", backend_real_get, inert_set)),
        (
            "saturationRangeMin",
            ro("saturationRangeMin", backend_real_get),
        ),
        (
            "saturationRangeMax",
            ro("saturationRangeMax", backend_real_get),
        ),
        (
            "saturationDefaultValue",
            ro("saturationDefaultValue", backend_real_get),
        ),
        (
            "saturationStepSize",
            ro("saturationStepSize", backend_real_get),
        ),
        ("originalWidth", ro("originalWidth", original_width_get)),
        ("originalHeight", ro("originalHeight", original_height_get)),
        ("numberOfFrame", ro("numberOfFrame", number_of_frame_get)),
        ("fps", ro("fps", fps_get)),
        ("totalTime", ro("totalTime", total_time_get)),
        (
            "numberOfAudioStream",
            ro("numberOfAudioStream", number_of_audio_stream_get),
        ),
        (
            "numberOfVideoStream",
            ro("numberOfVideoStream", number_of_video_stream_get),
        ),
    ]);

    for (name, slot_layer) in [("layer1", true), ("layer2", false)] {
        let get_engine = engine;
        let get_name: &'static str = if slot_layer { "layer1" } else { "layer2" };
        table.push((
            name,
            native_seam::property::<VideoOverlayInst>(
                move |payload| {
                    let id = payload_id(payload, get_name)?;
                    let (_resolved, ctx) = bound(get_engine, get_name)?;
                    // SAFETY: the context is bound to a live engine.
                    let host = unsafe { ctx.engine() };
                    // SAFETY: the context is bound to live services.
                    let services = unsafe { ctx.services() };
                    let raw = {
                        let state = services.state::<VideoState>();
                        let layer = state.overlays.get(&id).and_then(|slot| {
                            if slot_layer {
                                slot.layer1.as_ref()
                            } else {
                                slot.layer2.as_ref()
                            }
                        });
                        layer.map(|layer| layer.keepalive.raw_id())
                    };
                    match raw {
                        Some(raw) => object_variant(host, raw),
                        None => Ok(Variant::Object(Closure::null())),
                    }
                },
                Some({
                    let set_engine = engine;
                    move |payload: &mut VideoOverlayInst, value: &Variant| {
                        let id = payload_id(payload, get_name)?;
                        let (resolved, ctx) = bound(set_engine, get_name)?;
                        // SAFETY: the context is bound to live services.
                        let services = unsafe { ctx.services() };
                        let layer = resolve_layer_ref(resolved.engine(), services, value)?;
                        with_slot(set_engine, id, get_name, |_ctx, _services, slot| {
                            if slot_layer {
                                slot.layer1 = layer;
                            } else {
                                slot.layer2 = layer;
                            }
                            Ok(Variant::Void)
                        })
                    }
                }),
                class_only,
            ),
        ));
    }

    let class = NativeClass::new(
        "VideoOverlay",
        Rc::new(()),
        table,
        Some(Rc::new(move |class, arguments| {
            let instance = make_instance(class, engine)?;
            let receiver: Rc<dyn Dispatch> = instance.clone();
            let cell = instance
                .payload()
                .downcast_ref::<RefCell<VideoOverlayInst>>()
                .ok_or(ObjectError::InvalidObject)?;
            let id = payload_id(&cell.borrow(), "VideoOverlay")?;
            bind_window(engine, id, arguments)?;
            install_constructor(class, &receiver, engine)?;
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    );
    class.set_base_constructor(move |class, receiver| {
        let instance = make_instance(class, engine)?;
        let native: Rc<dyn NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        install_constructor(class, receiver, engine)?;
        Ok(Some(instance))
    });
    class
}

// ---------------------------------------------------------------------------
// Frame-body poll
// ---------------------------------------------------------------------------

/// `vomLayer`: the decoded frame is assigned to `layer1`/`layer2`.
const MODE_LAYER: i64 = 1;
/// `vomMixer`: the frame is presented through the mixing layer.
const MODE_MIXER: i64 = 2;

/// Advance every open overlay, present the host frame and dispatch its events.
///
/// # Errors
///
/// Returns [`CompatError::Engine`] when the engine clock or a scene update
/// fails.
pub fn video_advance(ctx: &CompatCtx, max_step_ms: f64) -> Result<(), CompatError> {
    // SAFETY: `ctx` is bound to a live engine.
    let host = unsafe { ctx.engine() };
    // SAFETY: `ctx` is bound to live services.
    let services = unsafe { ctx.services() };
    let mut pending: Vec<(Tjs2ValueId, Vec<VideoEvent>)> = Vec::new();
    let mut dead: Vec<u32> = Vec::new();
    {
        let mut state = services.state::<VideoState>();
        let mut source = state.source.take();
        let now_ms = frame_clock_f64(services)?;
        let dt = (now_ms - state.last_advance_ms).max(0.0).min(max_step_ms);
        state.last_advance_ms = now_ms;
        for (id, slot) in state.overlays.iter_mut() {
            if !slot.overlay.is_open() {
                continue;
            }
            let Some(owner) = slot.owner.as_ref() else {
                dead.push(*id);
                continue;
            };
            let owner_id = owner.raw_id();
            match host.is_valid(owner_id) {
                Ok(true) => {}
                Ok(false) => {
                    dead.push(*id);
                    continue;
                }
                Err(error) => {
                    log::warn!("compat.video: the overlay owner could not be checked: {error}");
                    dead.push(*id);
                    continue;
                }
            }
            slot.overlay.advance(dt);
            slot.follow_audio(services);
            let presented = present(&mut source, slot);
            composite_overlay(ctx, slot);
            if presented {
                slot.overlay.complete_prepare();
            }
            slot.sync_audio(services, frame_resync(&slot.overlay));
            let events = slot.overlay.poll();
            if !events.is_empty() {
                pending.push((owner_id, events));
            }
        }
        state.source = source;
    }
    for id in dead {
        forget_overlay(services, id);
    }
    for (owner, events) in pending {
        dispatch_events(host, owner, &events);
    }
    Ok(())
}

/// The resync policy for one frame of a movie.
pub(crate) fn frame_resync(overlay: &VideoOverlay) -> Resync {
    if overlay.restarted_at_loop() {
        Resync::Force
    } else {
        Resync::OnDrift
    }
}

/// Present the host frame at the overlay's current position, if any.
fn present(source: &mut Option<Box<dyn VideoSource>>, slot: &mut VideoSlot) -> bool {
    let Some(source) = source.as_mut() else {
        return false;
    };
    let at = slot.overlay.position_ms();
    let Some(frame) = source.frame_at(&slot.path, at) else {
        return false;
    };
    if let Err(error) = slot.overlay.present_frame(frame) {
        log::warn!("compat.video: inconsistent decoded frame: {error}");
        return false;
    }
    true
}

/// Composite the overlay's current frame into the layer(s) the mode selects.
fn composite_overlay(ctx: &CompatCtx, slot: &VideoSlot) {
    if !slot.overlay.is_playing() {
        return;
    }
    let Some(frame) = slot.overlay.current_frame() else {
        return;
    };
    match slot.mode {
        MODE_LAYER => {
            for layer in [slot.layer1.as_ref(), slot.layer2.as_ref()]
                .into_iter()
                .flatten()
            {
                prepare_layer_for_frame(ctx, layer.id, frame);
                composite_frame(ctx, layer.id, frame, false, 255);
            }
        }
        MODE_MIXER => {
            if let Some(layer) = slot.mixing_layer.as_ref() {
                let opacity = (slot.mixing_layer_alpha * 255.0).clamp(0.0, 255.0).round() as u8;
                composite_frame(ctx, layer.id, frame, true, opacity);
            }
        }
        _ => {}
    }
}

/// Size `layer_id`'s MainImage and rectangle to the frame when they differ.
fn prepare_layer_for_frame(ctx: &CompatCtx, layer_id: u32, frame: &RgbaFrame) {
    let Ok(scene) = scene_mut(ctx) else {
        return;
    };
    let matches = scene.layer(layer_id).is_some_and(|layer| {
        layer.image_width == frame.width && layer.image_height == frame.height
    });
    if !matches && !scene.set_layer_image_size(layer_id, frame.width, frame.height) {
        return;
    }
    if let Some(layer) = scene.layer_mut(layer_id)
        && (layer.rect.w != frame.width || layer.rect.h != frame.height)
    {
        layer.rect.w = frame.width;
        layer.rect.h = frame.height;
    }
}

/// Blit `frame` into `layer_id`'s MainImage with `opacity`.
fn composite_frame(
    ctx: &CompatCtx,
    layer_id: u32,
    frame: &RgbaFrame,
    source_over: bool,
    opacity: u8,
) {
    let Ok(scene) = scene_mut(ctx) else {
        return;
    };
    let copy = if source_over {
        FrameCopy::Composite { opacity }
    } else {
        FrameCopy::Replace
    };
    blit_frame_to_layer_opacity(scene, layer_id, frame, copy);
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

/// Register the `VideoOverlay` class through the Rust member-table seam.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let raw = unsafe { ctx.engine() }.raw() as *mut c_void;
    ctx.register_rust_class(video_class(raw))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct FakeSink {
        calls: RefCell<Vec<(String, Vec<TjsValue>)>>,
    }

    impl EventSink for FakeSink {
        fn deliver(&self, member: &str, args: &[TjsValue]) -> Result<(), String> {
            self.calls
                .borrow_mut()
                .push((member.to_string(), args.to_vec()));
            Ok(())
        }
    }

    // reference/cpp/core/visual/VideoOvlIntf.cpp:91-110
    #[test]
    fn dispatch_maps_events_to_script_members() {
        let sink = FakeSink {
            calls: RefCell::new(Vec::new()),
        };
        let events = vec![
            VideoEvent::StatusChanged(PlayStatus::Play),
            VideoEvent::Period(engine::video::PeriodReason::SegmentLoop),
            VideoEvent::FrameUpdate(7),
            VideoEvent::TransitionComplete,
        ];
        dispatch_events_with(&sink, &events);
        let calls = sink.calls.borrow();
        assert_eq!(calls.len(), 3, "TransitionComplete has no script member");
        assert_eq!(
            calls[0],
            (
                "onStatusChanged".to_string(),
                vec![TjsValue::String("play".to_string())]
            )
        );
        assert_eq!(
            calls[1],
            ("onPeriod".to_string(), vec![TjsValue::Integer(3)])
        );
        assert_eq!(
            calls[2],
            ("onFrameUpdate".to_string(), vec![TjsValue::Integer(7)])
        );
    }

    // reference/cpp/core/visual/impl/VideoOvlImpl.cpp:132-160
    #[test]
    fn buffered_source_selects_the_frame_at_a_position() {
        let frame = |pts_ms: u64| RgbaFrame::new(1, 1, pts_ms, vec![0; 4]);
        let mut source = BufferedSource {
            spec: VideoSpec {
                width: 1,
                height: 1,
                fps: 30.0,
                total_frames: Some(3),
                sample_rate: 0,
                channels: 0,
                ..VideoSpec::default()
            },
            frames: vec![frame(0), frame(100), frame(200)],
        };
        assert_eq!(source.frame_at("x", 0).unwrap().pts_ms, 0);
        assert_eq!(source.frame_at("x", 150).unwrap().pts_ms, 100);
        assert_eq!(source.frame_at("x", 9999).unwrap().pts_ms, 200);
        assert!(
            BufferedSource {
                spec: source.spec,
                frames: Vec::new(),
            }
            .frame_at("x", 0)
            .is_none()
        );
    }
}
