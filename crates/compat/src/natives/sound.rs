//! `WaveSoundBuffer` native class.
//!
//! Behavioral reference: `main`'s `crates/tvp-sound` (`wavesound.rs` +
//! `natives.rs`) and the reference C++
//! `reference/cpp/core/sound/WaveIntf.cpp` +
//! `reference/cpp/core/sound/win32/WaveImpl.cpp`. This is a reimplementation
//! on the layered API: the class composes the L2 sound model and
//! mixer and owns no process global — the one shared [`Mixer`] and the
//! per-object [`SoundBuffer`]/[`SoundChannel`]/[`SoundSource`] handles live in
//! [`CompatServices::state`].
//!
//! # Members
//!
//! The reference surface (33 members) is registered:
//!
//! * methods — `WaveSoundBuffer` (constructor), `open`, `play`, `stop`,
//!   `fade`, `stopFade`, `setPos`, `getVisBuffer`, the event forwarders
//!   `onStatusChanged`/`onFadeCompleted`/`onLabel`, and the static
//!   `freeDirectSound`;
//! * properties — `position`, `samplePosition`, `paused`, `totalTime`,
//!   `looping`, `volume`, `volume2`, `pan`, `posX`, `posY`, `posZ`, `status`,
//!   `frequency`, `bits`, `channels`, `flags`, `labels`, `filters`,
//!   `useVisBuffer`, and the static `globalVolume`/`globalFocusMode`.
//!
//! # TJS ↔ L2 translation
//!
//! The reference exposes volumes/pan on a `0..=100000` scale and positions in
//! milliseconds; the L2 mixer works in `0..=1`, `-1..=1` and seconds. Every
//! boundary divides/multiplies by [`TVP_VOLUME_SCALE`] or `1000` so the script
//! never sees a mixer-native scaled value. `samplePosition` is a granule count
//! (`position_seconds × sample_rate`); `totalTime` is milliseconds.
//!
//! # Opening a source
//!
//! L3 has no codec backend (the L1 `media` crate is not a dependency of
//! `compat`), so the host installs one with [`add_audio_decoder`]. `open`
//! reads the audio entry and its `<name>.sli` side-car through the attached L2
//! `engine_api::Storage`, parses the side-car with the module's
//! [`parse_sli`], and hands both to the decoder — a typed error
//! when no decoder or no storage is installed. The decoder returns a
//! [`SoundSource`] (materialized or incremental), which is stored both on the
//! L2 [`SoundBuffer`] and in the per-object handle.
//!
//! # Events
//!
//! [`sound_poll`] is the `sound_poll` step of the documented frame body
//! (`compat::frame::FrameBody`); the host calls it once per frame. It advances
//! the shared mixer to the engine's frame clock and forwards the L2
//! [`SoundEvent`]s the [`SoundBuffer::poll`] observed — `onStatusChanged(status)`,
//! `onFadeCompleted()` and `onLabel(name)` — to the object's class chain, so a
//! script subclass override runs first and may call `super`. The dispatch
//! happens with the state borrow released, so a handler may call back into the
//! natives.
//!
//! The reference delivers the three events through **the object** as well
//! (`TVPPostEvent(Owner, Owner, ...)` at `SoundBufferBaseIntf.cpp:83-90` and
//! `WaveIntf.cpp:897-908`), so a script override always wins over the native
//! member; the native members themselves then re-invoke the constructor's
//! **action owner** as `actionOwner.action(event)` with the reference event
//! dictionary (`{type, target, status|name}` — `EventIntf.h:208-234`,
//! `EventIntf.cpp:709-740`). `new WaveSoundBuffer(controller)` installs that
//! owner from `param[0]` (`SoundBufferBaseIntf.cpp:44-45`); a non-object
//! argument yields the reference's empty closure and is silently never invoked.
//!
//! Script-driven status changes (`open`/`play`/`stop`) are dispatched
//! **synchronously inside the call**, like the reference's `TVP_EPT_IMMEDIATE`
//! `SetStatus` (`SoundBufferBaseIntf.cpp:75-92`, `EventIntf.cpp:217-228`), and
//! they cancel the events still queued for that object (reference
//! `TVPCancelSourceEvents`, `SoundBufferBaseIntf.cpp:79-80`). Label and fade
//! completions were posted with `TVP_EPT_POST` in the reference, so they are
//! delivered at the next [`sound_poll`].
//!
//! A delivery a member body makes is queued on the instance that owns the
//! body's payload cell, and the instance runs it once that borrow is released
//! and before the member answers — still inside the call, but a handler may
//! read and write the buffer that dispatched it.
//!
//! # Fading
//!
//! The reference fade is driven by the 60 ms sound-buffer beat
//! (`TVP_SB_BEAT_INTERVAL`, `SoundBufferBaseImpl.h:19`): `Fade` stores
//! `TargetVolume`/`DeltaVolume`/`FadeCount`/`BlankLeft` and each beat clamps
//! the ramped volume back through `SetVolume`
//! (`SoundBufferBaseIntf.cpp:104-193`). This port reproduces that state
//! machine verbatim (integer delta, beat countdown, blank delay) on the
//! [`SoundObject`] and writes the stepped volume into the L2 channel on every
//! beat, so mid-fade `volume` readings, the `time < 60` instant completion,
//! the `stopFade` target jump and the "a fade survives `stop()`/`open()`"
//! behaviour all match the reference. The beat only advances when
//! [`sound_poll`] (or the frame body) runs, which is the port's frame clock.
//!
//! # Teardown
//!
//! `finalize` (which `invalidate` runs) tears the object down exactly
//! like the reference `Invalidate` chain (`WaveImpl.cpp:1960-1974`,
//! `WaveIntf.cpp:885-894`, `SoundBufferBaseIntf.cpp:46-55`) — playback stops
//! (the mixer channel is removed), every retained value (`filters`, `flags`,
//! `labels`, the action owner) is released, the cached `labels` dictionary is
//! invalidated, and no further events are dispatched. The dispatch-state entry
//! holds the script object only weakly, so releasing the last handle on the
//! object runs the same teardown: a buffer the script dropped stops playing
//! and leaves the state.
//!
//! # Deliberately deferred
//!
//! * `bits` reports `32` for a loaded source (the L2 pipeline is `f32`);
//!   `AudioSpec` carries no bit depth, so the reference's 16-bit WAV value
//!   cannot be reproduced truthfully.
//! * `getVisBuffer` copies the decoded samples around the channel's current
//!   play position into the caller's `dest` as interleaved signed 16-bit
//!   PCM (the reference `GetVisBuffer`, `WaveImpl.cpp:3401-3474`); it returns
//!   `0` when `useVisBuffer` is off, the buffer is not playing, or the
//!   requested layout is unsupported. `dest` must be a buffer registered
//!   through [`VisBufferRegistration`]; any other address raises a typed
//!   error, and the write is clamped to the registered length.
//! * `flags` returns the live `WaveFlags` proxy (cached per buffer, so
//!   `s.flags === s.flags`), and `labels` the cached dictionary of the loaded
//!   `.sli` labels (rebuilt only where the reference calls
//!   `RecreateWaveLabelsObject`, i.e. on a successful `.sli` read and on
//!   `invalidate`).
//! * `filters` is the reference's stable TJS array. A `PhaseVocoder` added to
//!   it is applied by `play` through the real DSP (pitch/time scaling);
//!   elements without a resolvable `interface` are skipped, as the reference
//!   `RebuildFilterChain` does.
//! * `frequency` is plain state, like the reference: `SetFrequency` only
//!   stores the value (`WaveImpl.cpp:3336-3342`) and `SetFrequencyToBuffer`
//!   is a no-op in the reference build (`WaveImpl.cpp:3329-3334`), so the
//!   member never changes the playback rate. `open` re-derives it from the
//!   source (`WaveImpl.cpp:3056`).
//! * `freeDirectSound` is a no-op — there is no DirectSound in this port.
//! * The reference constructor *requires* one argument (the action owner,
//!   `SoundBufferBaseIntf.cpp:32-33`); the port still accepts
//!   `new WaveSoundBuffer()` because three test suites outside this module
//!   construct without arguments, and stores `None` — the reference's empty
//!   closure — so the event forwarders stay silent, exactly like
//!   `new WaveSoundBuffer(null)` does.
#![allow(unsafe_code)]

use std::any::Any;
use std::cell::RefCell;
use std::ffi::c_void;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use api::media::AudioSpec;

use crate::engine_api::StorageReadError;
use crate::engine_api::{
    LoopCondition, LoopInfo, LoopLink, Mixer, SoundBuffer, SoundChannel, SoundError, SoundEvent,
    SoundLabel, SoundSource, Status,
};
use tjs::native_seam::{self, DropHook, MemberFn, NativeClass, NativeInstance, NativeObject};
use tjs::vm::runtime::bridge::{CHandle, scope_global};
use tjs::vm::runtime::object::{CustomObject, Dispatch, MemberFlags, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{
    DetachedValue, RetainedValue, Tjs2Engine, Tjs2ValueId, TjsValue, VAL_INTEGER, VAL_REAL,
    VAL_STRING, Value,
};

use crate::collections::Map;
use crate::native_util::{host_ref, value_as_string};
use crate::natives::construct;
use crate::natives::system::{resolve, tjs_string_to_integer, tjs_string_to_real, value_as_i64};
use crate::storage::strip_file_media;
use crate::{CompatCtx, CompatError, CompatServices};

mod phase_vocoder;
mod wave_flags;

use phase_vocoder::VocoderConfig;

// ---------------------------------------------------------------------------
// TVP `.sli` side-car reader (the engine model is generic)
// ---------------------------------------------------------------------------

/// Script volume/pan scale used by the reference `WaveSoundBuffer` natives
/// (`0..=100000`). The L2 mixer works in `0..=1`; L3 divides by this when
/// crossing the script boundary.
pub(crate) const TVP_VOLUME_SCALE: f64 = 100_000.0;

/// Errors produced while reading a TVP `.sli` side-car.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub(crate) enum SliError {
    /// The bytes are not one of the two supported `.sli` formats.
    #[error("invalid .sli data: {message}")]
    Invalid {
        /// Human-readable description of the failure.
        message: String,
    },
}

fn sli_error(message: impl Into<String>) -> SliError {
    SliError::Invalid {
        message: message.into(),
    }
}

/// Parse `.sli` bytes. A leading UTF-8 BOM is tolerated.
///
/// Returns [`SliError`] only when the text is not one of the two supported
/// formats; an empty/whitespace/comment-only file yields an empty
/// [`LoopInfo`].
pub(crate) fn parse_sli(bytes: &[u8]) -> Result<LoopInfo, SliError> {
    let text = String::from_utf8_lossy(bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let trimmed = text.trim_start();
    if trimmed.is_empty() {
        return Ok(LoopInfo::default());
    }
    if trimmed.starts_with('#') && !trimmed.starts_with("#2.") {
        return Ok(LoopInfo::default());
    }
    if !trimmed.starts_with('#') {
        return parse_old(trimmed);
    }
    parse_v2(trimmed)
}

/// Parse the reference condition spelling (case-insensitive).
fn parse_condition(text: &str) -> Option<LoopCondition> {
    match text.trim().to_ascii_lowercase().as_str() {
        "no" => Some(LoopCondition::None),
        "eq" => Some(LoopCondition::Equal),
        "ne" => Some(LoopCondition::NotEqual),
        "gt" => Some(LoopCondition::Greater),
        "ge" => Some(LoopCondition::GreaterOrEqual),
        "lt" => Some(LoopCondition::Lesser),
        "le" => Some(LoopCondition::LesserOrEqual),
        _ => None,
    }
}

/// Reference `tTVPWaveLoopManager::GetInt64` (`WaveLoopManager.cpp:963-989`):
/// skip leading whitespace, an optional `-` (plus spaces), then the leading
/// decimal digits. `None` only when the value is empty or just a sign; a
/// non-numeric value parses as `0`, exactly like the reference.
fn sli_get_int64(value: &str) -> Option<i64> {
    let bytes = value.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() && bytes[pos] <= 0x20 {
        pos += 1;
    }
    if pos >= bytes.len() {
        return None;
    }
    let mut negative = false;
    if bytes[pos] == b'-' {
        negative = true;
        pos += 1;
        while pos < bytes.len() && bytes[pos] <= 0x20 {
            pos += 1;
        }
        if pos >= bytes.len() {
            return None;
        }
    }
    let mut magnitude: i64 = 0;
    while pos < bytes.len() && bytes[pos].is_ascii_digit() {
        magnitude = magnitude
            .wrapping_mul(10)
            .wrapping_add(i64::from(bytes[pos] - b'0'));
        pos += 1;
    }
    Some(if negative { -magnitude } else { magnitude })
}

/// [`sli_get_int64`] narrowed to the port's `u64` sample positions. A
/// negative `.sli` value is unrepresentable here and becomes a typed error
/// (the reference stores an `i64`).
fn sli_get_u64(value: &str) -> Option<u64> {
    sli_get_int64(value).and_then(|value| u64::try_from(value).ok())
}

/// Reference `tTVPWaveLoopManager::GetBool` (`WaveLoopManager.cpp:992-1011`):
/// `True`/`False`/`Yes`/`No`, case-insensitive; anything else fails.
fn sli_get_bool(value: &str) -> Option<bool> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("yes") {
        Some(true)
    } else if value.eq_ignore_ascii_case("false") || value.eq_ignore_ascii_case("no") {
        Some(false)
    } else {
        None
    }
}

/// Old format: `LoopStart=<n>` / `LoopLength=<n>`.
fn parse_old(text: &str) -> Result<LoopInfo, SliError> {
    // Reference `ReadInformation` (`WaveLoopManager.cpp:1296-1316`) finds the
    // keys with `strstr` and parses each with `GetInt64`.
    let find = |key: &str| -> Option<&str> { text.find(key).map(|i| &text[i + key.len()..]) };
    let length = find("LoopLength=")
        .ok_or_else(|| sli_error("sli: missing LoopLength"))
        .and_then(|value| sli_get_u64(value).ok_or_else(|| sli_error("sli: invalid LoopLength")))?;
    let start = find("LoopStart=")
        .ok_or_else(|| sli_error("sli: missing LoopStart"))
        .and_then(|value| sli_get_u64(value).ok_or_else(|| sli_error("sli: invalid LoopStart")))?;
    Ok(LoopInfo::new(
        vec![LoopLink::new(
            start.saturating_add(length),
            start,
            false,
            LoopCondition::None,
            0,
            0,
        )],
        Vec::new(),
    ))
}

/// v2.00 format: `Link { … }` / `Label { … }` blocks.
fn parse_v2(text: &str) -> Result<LoopInfo, SliError> {
    let mut info = LoopInfo::default();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let c = bytes[i] as char;
        if c == '#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && (bytes[i] as char).is_ascii_alphabetic() {
            i += 1;
        }
        let word = &text[start..i];
        if word.eq_ignore_ascii_case("Link") || word.eq_ignore_ascii_case("Label") {
            while i < bytes.len() && (bytes[i] as char).is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() || bytes[i] != b'{' {
                return Err(sli_error(format!("sli: expected '{{' after {word}")));
            }
            let body_start = i + 1;
            let Some(rel_end) = text[body_start..].find('}') else {
                return Err(sli_error(format!("sli: unterminated {word} block")));
            };
            let body = &text[body_start..body_start + rel_end];
            i = body_start + rel_end + 1;
            if word.eq_ignore_ascii_case("Link") {
                info.links.push(parse_link(body)?);
            } else {
                info.labels.push(parse_label(body)?);
            }
        } else {
            return Err(sli_error(format!("sli: unexpected token '{word}'")));
        }
    }
    Ok(info)
}

/// Parse one `key=value;` block body into a [`LoopLink`].
fn parse_link(body: &str) -> Result<LoopLink, SliError> {
    let mut link = LoopLink::new(0, 0, false, LoopCondition::None, 0, 0);
    for (key, value) in entities(body) {
        match key.to_ascii_lowercase().as_str() {
            "from" => {
                link.from = sli_get_u64(&value).ok_or_else(|| sli_error("sli: invalid From"))?
            }
            "to" => link.to = sli_get_u64(&value).ok_or_else(|| sli_error("sli: invalid To"))?,
            "smooth" => {
                link.smooth =
                    sli_get_bool(&value).ok_or_else(|| sli_error("sli: invalid Smooth"))?
            }
            "condition" => {
                link.condition = parse_condition(&value)
                    .ok_or_else(|| sli_error(format!("sli: unknown Condition '{value}'")))?
            }
            "refvalue" => {
                link.ref_value =
                    sli_get_int64(&value).ok_or_else(|| sli_error("sli: invalid RefValue"))?
            }
            "condvar" => {
                link.cond_var =
                    sli_get_int64(&value).ok_or_else(|| sli_error("sli: invalid CondVar"))?
            }
            _ => return Err(sli_error(format!("sli: unknown Link key '{key}'"))),
        }
    }
    Ok(link)
}

/// Parse one `key=value;` block body into a [`SoundLabel`].
fn parse_label(body: &str) -> Result<SoundLabel, SliError> {
    let mut label = SoundLabel::new(0, String::new());
    for (key, value) in entities(body) {
        match key.to_ascii_lowercase().as_str() {
            "position" => {
                label.position =
                    sli_get_u64(&value).ok_or_else(|| sli_error("sli: invalid Position"))?
            }
            "name" => {
                let v = value.trim();
                label.name = v.trim_matches(|c| c == '\'' || c == '"').to_string();
            }
            _ => return Err(sli_error(format!("sli: unknown Label key '{key}'"))),
        }
    }
    Ok(label)
}

/// Split a `key=value; key=value;` body into pairs (`GetEntityToken`).
fn entities(body: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for part in body.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some(eq) = part.find('=') {
            let key = part[..eq].trim().to_string();
            let value = part[eq + 1..].trim().to_string();
            if !key.is_empty() {
                out.push((key, value));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Host-supplied decode hook
// ---------------------------------------------------------------------------

/// A host-supplied audio decoder.
///
/// `open` reads the audio bytes and the optional `.sli` (already parsed into a
/// generic [`LoopInfo`]) from the attached L2 storage and calls this to build
/// a [`SoundSource`] — either a materialized buffer or an incremental stream
/// that decodes as playback reads it. The host (L4), which links the L1
/// `media` crate, installs it with [`add_audio_decoder`]. `hint` is the
/// storage name, used only for backend selection.
pub type AudioDecoder =
    Box<dyn Fn(&[u8], Option<LoopInfo>, Option<&str>) -> Result<Arc<SoundSource>, String>>;

/// Append a decoder to the per-engine chain.
///
/// `open` tries every installed decoder in order and uses the first that
/// succeeds, so format-specific plugin decoders (e.g. the `wutcwf` plugin's
/// TCWF decoder) compose with the host's general codec instead of replacing
/// it. The L4 host appends its `media` decoder; plugin `register` calls append
/// theirs. When no decoder matches, `open` reports every decoder's error,
/// joined in chain order.
///
/// The decoder is owned by the host's dispatch state and is called from the
/// VM's single thread; it lives as long as the host does.
pub fn add_audio_decoder(services: &CompatServices, decoder: AudioDecoder) {
    services.state::<SoundState>().decoders.push(decoder);
}

// ---------------------------------------------------------------------------
// Per-engine dispatch state (never a process global)
// ---------------------------------------------------------------------------

/// One live `WaveSoundBuffer`: the L2 script object state, the mixer channel
/// it plays on, and the L3 payload that outlives a callback.
///
/// The [`SoundChannel`] itself is owned by the shared [`Mixer`] (so the device
/// pull sees every voice); this handle keeps its id plus the matching
/// [`SoundBuffer`]/[`SoundSource`] the reference keeps in the native instance.
struct SoundObject {
    /// L2 script-object half: loaded source, loop flags, label bookkeeping.
    buffer: SoundBuffer,
    /// The mixer channel this object drives.
    channel_id: u64,
    /// The loaded decoded source, kept beside the buffer for the
    /// `frequency`/`channels`/`bits` translation.
    source: Option<Arc<SoundSource>>,
    /// The last successfully decoded format — the reference's `InputFormat`,
    /// assigned *before* the `.sli` parse (`WaveImpl.cpp:3054-3055`) and
    /// never zeroed by `Clear()` (`WaveImpl.cpp:2352-2370`). `bits`,
    /// `channels` and `totalTime` read it, not the decoder's presence, so a
    /// side-car failure still reports the format.
    format: Option<SoundFormat>,
    /// The script object the buffer's events are delivered through
    /// (reference `tTJSNI_BaseSoundBuffer::Owner`, `SoundBufferBaseIntf.h:45`),
    /// held weakly so the dispatch-state entry never roots the object it
    /// describes. `None` means no owner was recorded.
    self_object: Option<ObjectHandle>,
    /// Retained `param[0]`, the reference `ActionOwner` closure
    /// (`SoundBufferBaseIntf.cpp:44-45`); `None` is the reference's empty
    /// closure, which the native event members skip.
    action_owner: Option<Variant>,
    /// Stable `filters` array (reference `GetFiltersNoAddRef`).
    filters: Option<DetachedValue>,
    /// Cached `flags` proxy (reference `GetWaveFlagsObjectNoAddRef`), so
    /// `buffer.flags === buffer.flags` holds and the flag state stays live.
    flags_obj: Option<DetachedValue>,
    /// Cached `labels` dictionary (reference `GetWaveLabelsObjectNoAddRef`,
    /// `WaveIntf.cpp:1039-1043`): stable identity until the reference calls
    /// `RecreateWaveLabelsObject` (a successful `.sli` read, `WaveImpl.cpp:3083`,
    /// or `invalidate`, `WaveIntf.cpp:887`).
    labels_obj: Option<DetachedValue>,
    /// `useVisBuffer` (stored; see the module docs).
    use_vis_buffer: bool,
    /// `frequency`, stored verbatim like the reference `Frequency` field
    /// (`WaveImpl.cpp:3336-3342`): `0` before the first `open`, the source's
    /// sample rate after `open` (`WaveImpl.cpp:3056`), and whatever the
    /// script wrote in between — including `0` and negatives.
    frequency: i64,
    /// `paused` is settable before `play` (the reference keeps the flag on the
    /// buffer, not the device).
    paused: bool,
    /// True once `play` created the playback device for this object — the
    /// reference's `SoundBuffer != nullptr`, which `GetSamplePosition` /
    /// `GetPosition` require (`WaveImpl.cpp:3099-3100`, `3148-3149`). It is
    /// never cleared by `open` (the reference's device survives `Clear()`).
    device_ready: bool,
    /// The active reference fade (`tTJSNI_BaseSoundBuffer`'s
    /// `TargetVolume`/`DeltaVolume`/`FadeCount`/`BlankLeft`,
    /// `SoundBufferBaseIntf.cpp:160-167`).
    fade: Option<FadeState>,
    /// Milliseconds accumulated towards the next 60 ms fade beat.
    fade_tick_ms: f64,
    /// Events already posted with `TVP_EPT_POST` (labels, natural fade
    /// completions) waiting for the next [`sound_poll`].
    pending: Vec<(&'static str, Vec<TjsValue>)>,
}

/// One reference fade, in script volume scale — the fields of
/// `tTJSNI_BaseSoundBuffer` behind `Fade` (`SoundBufferBaseIntf.cpp:160-167`).
struct FadeState {
    /// `TargetVolume` (the unclamped script value; `SetVolume` clamps).
    to: i64,
    /// `DeltaVolume` — `(to - GetVolume()) * 60 / time`, integer arithmetic.
    delta: i64,
    /// `FadeCount` — `time / TVP_SB_BEAT_INTERVAL` remaining beat steps.
    count: i64,
    /// `BlankLeft` — the delay in milliseconds.
    blank: i64,
}

/// The reference `TVP_SB_BEAT_INTERVAL` (`SoundBufferBaseImpl.h:19`): the
/// sound-buffer timer fires every 60 ms and drives the fade ramp.
const BEAT_INTERVAL_MS: i64 = 60;

/// One decoded format as the reference keeps it in `InputFormat`
/// (`WaveImpl.h:96-98`): sample rate, channel count and total frames.
#[derive(Clone, Copy)]
struct SoundFormat {
    /// Samples per second.
    rate: u32,
    /// Channel count (1 or 2).
    channels: u32,
    /// Total sample frames.
    frames: u64,
}

/// `Sound` dispatch state, keyed by type inside
/// [`CompatServices::state`](crate::CompatServices::state).
pub struct SoundState {
    /// The single shared mixer (all objects play through it).
    mixer: Mixer,
    /// Live objects by id.
    objects: Map<u64, SoundObject>,
    /// Next object id (ids start at 1; 0 is the "not constructed" sentinel).
    next_id: u64,
    /// Milliseconds the frame clock read at the previous [`sound_poll`].
    last_poll_ms: u64,
    /// Whether [`sound_render`] advances the mixer by the frames it produces
    /// and [`sound_poll`] only dispatches events. The composition root enables
    /// this when it mixes on the frame loop; see [`set_sound_render_driven`].
    render_driven: bool,
    /// The installed decoder chain (see [`add_audio_decoder`]).
    decoders: Vec<AudioDecoder>,
    /// Live `PhaseVocoder` filters by `interface` token (the instance
    /// address), so `sound_play` can resolve the `filters` chain to DSP
    /// parameters. Entries are removed when the filter object is destroyed.
    vocoders: Map<usize, VocoderConfig>,
    /// Sample buffers a plugin registered as `getVisBuffer` destinations,
    /// keyed by address, holding the buffer length in `i16` samples. Only a
    /// registered destination is writable.
    vis_buffers: Map<usize, usize>,
    /// The script-visible `globalFocusMode`, stored verbatim like the
    /// reference static (`WaveImpl.cpp:1889-1891`, `WaveIntf.cpp:1616-1618`
    /// — the reference casts and stores without clamping).
    global_focus_mode: i32,
}

impl Default for SoundState {
    fn default() -> Self {
        Self {
            mixer: Mixer::default(),
            // The live objects are walked to dispatch their completion
            // events, so the table's order is fixed and the same in every
            // run.
            objects: Map::with_hasher(crate::collections::hasher()),
            next_id: 0,
            last_poll_ms: 0,
            render_driven: false,
            decoders: Vec::new(),
            vocoders: Map::default(),
            vis_buffers: Map::default(),
            global_focus_mode: 0,
        }
    }
}

impl SoundState {
    /// Attach a voice to the shared mixer and return its channel id.
    ///
    /// The caller owns the source: the channel carries no object id, so it is
    /// not a `SoundBuffer` script object, and the object lifecycle neither
    /// knows nor touches it. A movie's own audio takes this path, because the
    /// reference plays it through the movie player rather than a script
    /// `SoundBuffer` (`VideoOvlImpl.cpp:882-913`).
    ///
    /// # Errors
    ///
    /// [`SoundError::InvalidSpec`] when the mixer does not hand back the
    /// voice it just created.
    pub(crate) fn add_foreign_voice(
        &mut self,
        source: Arc<SoundSource>,
    ) -> Result<u64, SoundError> {
        let id = self.mixer.spawn_channel();
        let channel = self
            .mixer
            .channel(id)
            .ok_or_else(|| SoundError::InvalidSpec {
                message: format!("the mixer did not return the voice it created (id {id})"),
            })?;
        channel.play(source);
        Ok(id)
    }

    /// Mutable access to a foreign voice's channel, for its gain, pan and
    /// transport members.
    pub(crate) fn foreign_voice_mut(&mut self, id: u64) -> Option<&mut SoundChannel> {
        self.mixer.channel(id)
    }

    /// Detach a foreign voice and drop its channel.
    pub(crate) fn remove_foreign_voice(&mut self, id: u64) {
        self.mixer.remove_channel(id);
    }

    /// TVP's `0..=100000` volume scale as the mixer's `0..=1` gain.
    pub(crate) fn script_volume_to_gain(value: i64) -> f32 {
        (value as f64 / TVP_VOLUME_SCALE).clamp(0.0, 1.0) as f32
    }

    /// TVP's `-100000..=100000` pan scale as the mixer's `-1..=1` balance.
    pub(crate) fn script_pan_to_balance(value: i64) -> f32 {
        (value as f64 / TVP_VOLUME_SCALE).clamp(-1.0, 1.0) as f32
    }
}

/// Payload of one `WaveSoundBuffer` TJS object.
#[derive(Default)]
struct SoundInst {
    /// Registered object id (`None` until the constructor runs, and again once
    /// the playback state was torn down).
    id: Option<u64>,
    /// The instance's own dispatch handle, held weakly so the payload never
    /// roots its object. A member another module installs on this class needs
    /// it to run the object's script overrides through the engine.
    self_dispatch: Option<Weak<dyn Dispatch>>,
}

// ---------------------------------------------------------------------------
// Marshalling helpers
// ---------------------------------------------------------------------------

/// A native failure with the text a script sees.
fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

/// The write a class object answers for an instance property.
fn class_only() -> ObjectError {
    ObjectError::CallNotServed
}

/// Resolve the bound engine for a member and return its dispatch context.
fn bound(
    engine: *mut c_void,
) -> Result<(crate::natives::system::EngineBinding, CompatCtx), ObjectError> {
    let resolved = resolve(engine)
        .ok_or_else(|| engine_error("WaveSoundBuffer: compat context is not bound"))?;
    let ctx = resolved.ctx();
    Ok((resolved, ctx))
}

/// The registered object id of one instance's payload.
fn payload_id(payload: &SoundInst, what: &str) -> Result<u64, ObjectError> {
    payload
        .id
        .ok_or_else(|| engine_error(format!("WaveSoundBuffer.{what}: not constructed")))
}

/// TJS numeric coercion for the members that take a number.
fn variant_i64(value: &Variant) -> i64 {
    match value {
        Variant::Integer(number) => *number,
        Variant::Real(number) => *number as i64,
        Variant::String(text) => tjs_string_to_integer(&text.to_string()),
        Variant::Void | Variant::Object(_) | Variant::Octet(_) => 0,
    }
}

/// TJS numeric coercion for the real-valued members (`fade`, `setPos`).
fn variant_f64(value: &Variant) -> f64 {
    match value {
        Variant::Integer(number) => *number as f64,
        Variant::Real(number) => *number,
        Variant::String(text) => tjs_string_to_real(&text.to_string()),
        Variant::Void | Variant::Object(_) | Variant::Octet(_) => 0.0,
    }
}

/// TJS truth coercion for the flag-valued members.
fn variant_bool(value: &Variant) -> bool {
    match value {
        Variant::Integer(number) => *number != 0,
        Variant::Real(number) => *number != 0.0,
        Variant::String(text) => tjs_string_to_integer(&text.to_string()) != 0,
        Variant::Void => false,
        Variant::Object(_) | Variant::Octet(_) => true,
    }
}

/// TJS text coercion for the storage name.
fn variant_string(value: &Variant) -> String {
    match value {
        Variant::String(text) => text.to_string(),
        Variant::Integer(number) => number.to_string(),
        Variant::Real(number) => number.to_string(),
        Variant::Void | Variant::Object(_) | Variant::Octet(_) => String::new(),
    }
}

/// TJS numeric coercion for the real-valued members (`fade`, `setPos`).
fn value_as_f64(v: &Value) -> f64 {
    match v.ty {
        VAL_INTEGER => v.integer as f64,
        VAL_REAL => v.real,
        VAL_STRING => crate::natives::system::tjs_string_to_real(&value_as_string(v)),
        _ => 0.0,
    }
}

/// Write a real result into `out`.
fn set_real(out: *mut Value, value: f64) {
    if out.is_null() {
        return;
    }
    // SAFETY: the trampoline passes a valid out slot for the call.
    unsafe {
        (*out).ty = VAL_REAL;
        (*out).integer = 0;
        (*out).real = value;
        (*out).string = std::ptr::null();
        (*out).array = std::ptr::null();
        (*out).array_count = 0;
        (*out).retained = 0;
    }
}

/// Build the `WaveFlags` proxy that `flags` reports.
///
/// The proxy is an instance of the class the script scope publishes under the
/// name, built from that class's own member table. Constructing it here keeps
/// the getter free of any script compile or run.
fn build_flags_proxy(
    host: &Tjs2Engine,
    services: &CompatServices,
    id: u64,
) -> Result<DetachedValue, ObjectError> {
    let globals = services.script_globals();
    let scope = scope_global(&globals)
        .ok_or_else(|| engine_error("WaveSoundBuffer.flags: the script scope is not installed"))?;
    let name = TjsString::from("WaveFlags");
    let class = scope
        .prop_get(&name, MemberFlags::MUST_EXIST, None)
        .map_err(|error| engine_error(format!("WaveSoundBuffer.flags: {error}")))?;
    let Variant::Object(closure) = class else {
        return Err(engine_error(
            "WaveSoundBuffer.flags: WaveFlags is not a class",
        ));
    };
    let class = closure
        .object()
        .ok_or_else(|| engine_error("WaveSoundBuffer.flags: WaveFlags is not a class"))?;
    let buffer = i64::try_from(id)
        .map_err(|_| engine_error("WaveSoundBuffer.flags: the buffer id is out of range"))?;
    let created = class.create_new(&TjsString::new(), Some(&[Variant::Integer(buffer)]), None)?;
    let Variant::Object(created) = created else {
        return Err(engine_error(
            "WaveSoundBuffer.flags: the proxy was not built",
        ));
    };
    let proxy = created
        .object()
        .ok_or_else(|| engine_error("WaveSoundBuffer.flags: the proxy was not built"))?;
    retain_handle(host, Rc::clone(proxy))
}

/// The label list a buffer holds and the sample rate those labels are timed in.
///
/// A copy taken under the dispatch-state borrow, so the dictionary built from
/// it runs no engine call while that borrow is held.
struct LabelSnapshot {
    /// Sample rate of the loaded source, or `0` when nothing is loaded.
    rate: u32,
    /// The buffer's labels, in playback order.
    labels: Vec<SoundLabel>,
}

/// Copy the label list out of one buffer.
fn label_snapshot(object: &SoundObject) -> LabelSnapshot {
    LabelSnapshot {
        rate: object
            .source
            .as_ref()
            .map_or(0, |source| source.sample_rate()),
        labels: object.buffer.labels().to_vec(),
    }
}

/// Build the `labels` dictionary (`WaveLabels`):
/// `{ name: { name, samplePosition, position(ms) } }`.
///
/// The dictionary is the VM's own dictionary class, so no script is compiled
/// to build it.
fn build_labels(host: &Tjs2Engine, snapshot: &LabelSnapshot) -> Result<DetachedValue, String> {
    let rate = snapshot.rate;
    let labels = construct::dictionary(host)?;
    for label in &snapshot.labels {
        if label.name.is_empty() {
            continue;
        }
        let position = i64::try_from(label.position)
            .map_err(|_| "the label position does not fit in a 64-bit integer".to_string())?;
        let ms = if rate > 0 {
            position * 1000 / i64::from(rate)
        } else {
            0
        };
        let entry = construct::dictionary(host)?;
        host.set_member(
            entry.raw_id(),
            "name",
            &TjsValue::String(label.name.clone()),
        )?;
        host.set_member(
            entry.raw_id(),
            "samplePosition",
            &TjsValue::Integer(position),
        )?;
        host.set_member(entry.raw_id(), "position", &TjsValue::Integer(ms))?;
        let id = entry.raw_id().as_ptr() as usize as u64;
        host.set_member(labels.raw_id(), &label.name, &TjsValue::Retained(id))?;
        drop(entry);
    }
    Ok(labels)
}

/// Access an object and the shared mixer together (both are disjoint fields
/// of [`SoundState`], so the closure gets independent mutable borrows).
fn with_object<R>(
    services: &CompatServices,
    id: u64,
    f: impl FnOnce(&mut SoundObject, &mut Mixer) -> R,
) -> Option<R> {
    let mut state = services.state::<SoundState>();
    let SoundState { mixer, objects, .. } = &mut *state;
    objects.get_mut(&id).map(|object| f(object, mixer))
}

/// Resolve the `filters` array's `interface` tokens to their live
/// `PhaseVocoder` configs, in array order.
///
/// Elements that are not `PhaseVocoder` objects (no `interface`, or an
/// unknown token) are skipped, matching the reference
/// `RebuildFilterChain`'s `continue` on a failed property read.
fn collect_vocoder_configs(
    host: &Tjs2Engine,
    filters: Tjs2ValueId,
    vocoders: &Map<usize, VocoderConfig>,
) -> Vec<VocoderConfig> {
    let count = match host.member(filters, "count") {
        Ok(TjsValue::Integer(count)) => count,
        _ => return Vec::new(),
    };
    let mut configs = Vec::new();
    for index in 0..count {
        let Ok(TjsValue::Object) = host.member(filters, &index.to_string()) else {
            continue;
        };
        let Ok(element) = host.retain_value_detached(&TjsValue::Object) else {
            continue;
        };
        if let Ok(TjsValue::Integer(handle)) = host.member(element.raw_id(), "interface")
            && let Some(config) = vocoders.get(&(handle as usize))
        {
            configs.push(*config);
        }
    }
    configs
}

/// Resolve the object's `filters` chain and render the decoded source through
/// it, returning `None` when there is no source or no live `PhaseVocoder`.
///
/// The DSP runs with the state borrow released (it allocates heavily).
fn resolve_filtered_source(
    host: &Tjs2Engine,
    services: &CompatServices,
    id: u64,
) -> Result<Option<Arc<SoundSource>>, String> {
    let (raw_source, filters) = {
        let state = services.state::<SoundState>();
        let Some(object) = state.objects.get(&id) else {
            return Err("not constructed".to_string());
        };
        (
            object.source.clone(),
            object.filters.as_ref().map(|filters| filters.raw_id()),
        )
    };
    let configs = match filters {
        Some(filters) => {
            let state = services.state::<SoundState>();
            collect_vocoder_configs(host, filters, &state.vocoders)
        }
        None => Vec::new(),
    };
    match (&raw_source, configs.is_empty()) {
        (Some(source), false) => phase_vocoder::build_filtered_source(source.clone(), &configs)
            .map(Some)
            .map_err(|error| error.to_string()),
        _ => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// Reference fade state machine (`SoundBufferBaseIntf.cpp:104-193`)
// ---------------------------------------------------------------------------

/// Start a reference fade: `tTJSNI_BaseSoundBuffer::Fade`
/// (`SoundBufferBaseIntf.cpp:149-171`). `time` and `delay` must already be
/// validated (`time > 0`, `delay >= 0`, the caller's `TVPInvalidParam` check).
///
/// Returns the number of `onFadeCompleted` dispatches the caller must deliver
/// **synchronously**: interrupting a running fade posts one
/// (`StopFade(false, false)`, `SoundBufferBaseIntf.cpp:160-162`) and the
/// `FadeCount == 0 && BlankLeft == 0` instant completion posts another
/// (`SoundBufferBaseIntf.cpp:168-170`).
fn start_fade(
    object: &mut SoundObject,
    channel: &mut SoundChannel,
    to: i64,
    time: i64,
    delay: i64,
) -> u32 {
    let mut completions = 0;
    if object.fade.take().is_some() {
        // `if(InFading) StopFade(false, false);` — the volume is untouched.
        completions += 1;
    }
    let current = to_script_volume(channel.volume());
    // Reference: `DeltaVolume = (to - GetVolume()) * TVP_SB_BEAT_INTERVAL /
    // time; TargetVolume = to; FadeCount = time / TVP_SB_BEAT_INTERVAL;
    // BlankLeft = blanktime;` — integer arithmetic throughout.
    let fade = FadeState {
        to,
        delta: (to - current) * BEAT_INTERVAL_MS / time,
        count: time / BEAT_INTERVAL_MS,
        blank: delay,
    };
    if fade.count == 0 && fade.blank == 0 {
        // `if(FadeCount == 0 && BlankLeft == 0) StopFade(false, true);` —
        // the fade completes inside `Fade`, jumping straight to the target.
        channel.set_volume(SoundState::script_volume_to_gain(to));
        completions += 1;
    } else {
        object.fade = Some(fade);
    }
    completions
}

/// Reference `StopFade(false, true)` (`SoundBufferBaseIntf.cpp:174-193`):
/// only acts while fading — jumps to `TargetVolume` and reports completion.
/// Returns whether a fade was running (a no-op otherwise).
fn stop_fade(object: &mut SoundObject, channel: &mut SoundChannel) -> bool {
    let Some(fade) = object.fade.take() else {
        return false;
    };
    channel.set_volume(SoundState::script_volume_to_gain(fade.to));
    true
}

/// One reference fade beat — `tTJSNI_BaseSoundBuffer::TimerBeatHandler`
/// (`SoundBufferBaseIntf.cpp:104-128`): drain `BlankLeft`, then step
/// `FadeCount` times by `DeltaVolume`, clamped through `SetVolume`, and
/// finally complete with `StopFade(true, true)` (target volume).
///
/// Returns `true` when the beat completed the fade, so the caller can post
/// `onFadeCompleted` (`TVP_EPT_POST`, `SoundBufferBaseIntf.cpp:186-190`).
fn tick_fade(object: &mut SoundObject, channel: &mut SoundChannel) -> bool {
    let done = {
        let Some(fade) = object.fade.as_mut() else {
            return false;
        };
        if fade.blank > 0 {
            fade.blank = (fade.blank - BEAT_INTERVAL_MS).max(0);
            false
        } else if fade.count == 0 {
            // `time < 60` with a delay: `FadeCount` is 0, so the reference
            // never completes the fade (the `else if(FadeCount)` guard fails
            // forever) — it stays “fading” with a frozen volume.
            false
        } else if fade.count == 1 {
            true
        } else {
            fade.count -= 1;
            let volume = (to_script_volume(channel.volume()) + fade.delta).clamp(0, 100_000);
            channel.set_volume(SoundState::script_volume_to_gain(volume));
            false
        }
    };
    if done && let Some(fade) = object.fade.take() {
        channel.set_volume(SoundState::script_volume_to_gain(fade.to));
    }
    done
}

// ---------------------------------------------------------------------------
// Event delivery
// ---------------------------------------------------------------------------

/// The object one buffer's events are delivered to.
///
/// The handle is weak: the dispatch-state entry must not root the script
/// object, so a buffer the script released releases its mixer channel and its
/// retained values too.
type ObjectHandle = Weak<dyn Dispatch>;

/// Deliver one event through the object's class chain, so a script override
/// wins over the native member (reference: `TVPPostEvent(Owner, Owner, ...)` →
/// `Owner->FuncCall(<member>, ...)`, `SoundBufferBaseIntf.cpp:83-90`).
///
/// The caller must hold no payload borrow: a handler runs arbitrary script,
/// which may reach the object that dispatched it. A member body that is
/// running under its own payload borrow queues the delivery through
/// [`defer_event`] instead.
///
/// Failures are logged and never raised — the reference catches handler
/// exceptions per event (`EventIntf.cpp:224-226`,
/// `TVP_CATCH_AND_SHOW_SCRIPT_EXCEPTION`).
fn deliver_event(
    host: &Tjs2Engine,
    owner: Option<&ObjectHandle>,
    member: &'static str,
    args: &[TjsValue],
) {
    let Some(object) = owner.and_then(Weak::upgrade) else {
        return;
    };
    // Reference `tTVPEvent::Deliver` checks the event target with
    // `TJSIsObjectValid(Target->IsValid(...))` and drops the event when the
    // target was invalidated.
    if !object.is_valid() {
        return;
    }
    // The call runs through the engine entry: it looks the member up on the
    // object's own class chain and runs a script override with a machine.
    let retained = match retain_handle(host, object) {
        Ok(retained) => retained,
        Err(error) => {
            log::warn!("compat.sound: {member} could not be dispatched: {error}");
            return;
        }
    };
    if let Err(error) = host.call_member(retained.raw_id(), member, args) {
        log::warn!("WaveSoundBuffer: {member} handler failed: {error}");
    }
}

/// Queue one event delivery on the instance that owns the calling member's
/// payload.
///
/// The instance runs it once the member's payload borrow is released and
/// before the member returns, so a handler may read and write the object that
/// dispatched the event.
fn defer_event(
    host: &'static Tjs2Engine,
    receiver: &dyn Dispatch,
    owner: Option<ObjectHandle>,
    member: &'static str,
    args: Vec<TjsValue>,
) -> Result<(), ObjectError> {
    receiver.defer(Box::new(move || {
        deliver_event(host, owner.as_ref(), member, &args);
        Ok(Variant::Void)
    }))
}

/// The dispatch handle that owns one payload cell.
///
/// A member body records its deliveries here: the handle is the instance whose
/// `call_member` borrowed the payload, so it is also the instance that drains
/// them when the borrow ends.
fn owning_dispatch(payload: &SoundInst) -> Result<Rc<dyn Dispatch>, ObjectError> {
    payload_dispatch(payload).ok_or(ObjectError::InvalidObject)
}

/// Retain a Rust object in the engine's own table, so a member call on it
/// reaches the interpreter that runs script handlers.
pub(crate) fn retain_handle(
    host: &Tjs2Engine,
    object: Rc<dyn Dispatch>,
) -> Result<DetachedValue, ObjectError> {
    match host.retain_rust_object(object) {
        Ok(RetainedValue::Object(handle)) => Ok(handle),
        Ok(RetainedValue::Value(_)) => Err(engine_error(
            "WaveSoundBuffer: the object retained no handle",
        )),
        Err(error) => Err(engine_error(format!("WaveSoundBuffer: {error}"))),
    }
}

/// Whether the object recorded for a buffer is still there and was already
/// invalidated.
fn owner_invalidated(owner: Option<&ObjectHandle>) -> bool {
    match owner.and_then(Weak::upgrade) {
        Some(object) => !object.is_valid(),
        None => false,
    }
}

/// Volume/pan scale conversion for the script boundary.
fn to_script_volume(value: f32) -> i64 {
    (f64::from(value) * TVP_VOLUME_SCALE).round() as i64
}

fn to_script_pan(value: f32) -> i64 {
    (f64::from(value) * TVP_VOLUME_SCALE).round() as i64
}

/// Poll `id`'s buffer **right now** and queue the status transition it
/// observed, so the member that changed the status reports it before it
/// returns, through the instance's deferred deliveries.
///
/// A status change first cancels the events still queued for this object
/// (reference `TVPCancelSourceEvents(Owner)`, `SoundBufferBaseIntf.cpp:79-80`);
/// labels and natural fade completions stay queued for the next
/// [`sound_poll`], because the reference posted those with `TVP_EPT_POST`
/// (`WaveIntf.cpp:897-908`, `SoundBufferBaseIntf.cpp:186-190`).
///
/// The deliveries run when `receiver` drains them, which is after this
/// member's payload borrow ends.
fn drain_status_now(
    host: &'static Tjs2Engine,
    services: &CompatServices,
    id: u64,
    receiver: &dyn Dispatch,
) -> Result<(), ObjectError> {
    let mut immediate: Vec<(ObjectHandle, &'static str, Vec<TjsValue>)> = Vec::new();
    {
        let mut state = services.state::<SoundState>();
        let SoundState { mixer, objects, .. } = &mut *state;
        let Some(object) = objects.get_mut(&id) else {
            return Ok(());
        };
        let owner = object.self_object.clone();
        if let Some(channel) = mixer.channel(object.channel_id) {
            for event in object.buffer.poll(channel) {
                match event {
                    SoundEvent::StatusChanged(status) => {
                        object.pending.clear();
                        let Some(owner) = owner.clone() else {
                            continue;
                        };
                        immediate.push((
                            owner,
                            "onStatusChanged",
                            vec![TjsValue::String(status.as_str().to_string())],
                        ));
                    }
                    SoundEvent::FadeCompleted => {
                        object.pending.push(("onFadeCompleted", Vec::new()));
                    }
                    SoundEvent::Label(name) => {
                        object
                            .pending
                            .push(("onLabel", vec![TjsValue::String(name)]));
                    }
                }
            }
        }
    }
    for (owner, member, args) in immediate {
        defer_event(host, receiver, Some(owner), member, args)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------

/// Remove `id`'s object from the dispatch state: drop the mixer channel and
/// every retained value, and invalidate the cached `labels` dictionary — the
/// reference `Invalidate` chain (`WaveImpl.cpp:1960-1974` tears the device
/// down, `WaveIntf.cpp:885-894` recreates the labels object and releases
/// `Filters`, `SoundBufferBaseIntf.cpp:46-55` drops `Owner`/`ActionOwner`).
///
/// Returns whether an object was removed.
fn teardown(host: Option<&Tjs2Engine>, services: &CompatServices, id: u64) -> bool {
    let removed = {
        let mut state = services.state::<SoundState>();
        let SoundState { mixer, objects, .. } = &mut *state;
        objects.remove(&id).inspect(|object| {
            mixer.remove_channel(object.channel_id);
        })
    };
    let Some(object) = removed else {
        return false;
    };
    if let (Some(labels), Some(host)) = (&object.labels_obj, host) {
        // Reference `RecreateWaveLabelsObject` invalidates the dictionary so
        // scripts still holding it observe the invalidation too.
        if let Err(error) = host.invalidate_retained(labels.raw_id()) {
            log::warn!("WaveSoundBuffer: could not invalidate the labels object: {error}");
        }
    }
    // Dropping the object releases `action_owner`, `filters`,
    // `flags_obj` and `labels_obj` (reference: `Filters->Release()`,
    // `ActionOwner.Release()`).
    drop(object);
    true
}

/// The cleanup attached to a payload: the object leaves the dispatch state
/// when the script object that owns it is released.
fn cleanup(engine: *mut c_void) -> DropHook<SoundInst> {
    Rc::new(move |payload| {
        let Some(id) = payload.id.take() else {
            return;
        };
        let Some(resolved) = resolve(engine) else {
            // The binding is removed before the engine is destroyed, in which
            // case the state is dropped with the services anyway.
            return;
        };
        let ctx = resolved.ctx();
        // SAFETY: the resolved context is bound and alive.
        let services = unsafe { ctx.services() };
        teardown(Some(resolved.engine()), services, id);
    })
}

/// Make an instance whose payload releases its dispatch-state object.
fn make_instance(
    class: &Rc<NativeClass>,
    engine: *mut c_void,
) -> Result<Rc<NativeInstance<SoundInst>>, ObjectError> {
    let instance = NativeInstance::with_drop(
        class,
        "WaveSoundBuffer",
        SoundInst::default(),
        Some(cleanup(engine)),
    );
    {
        let dispatch: Rc<dyn Dispatch> = instance.clone();
        let cell = payload_cell(instance.as_ref())?;
        cell.borrow_mut().self_dispatch = Some(Rc::downgrade(&dispatch));
    }
    Ok(instance)
}

/// The dispatch handle a payload cell belongs to.
///
/// A member another module installs on this class has no payload type of its
/// own; the handle is what reaches the object and runs its script overrides.
pub(crate) fn payload_dispatch(payload: &dyn Any) -> Option<Rc<dyn Dispatch>> {
    let payload = payload.downcast_ref::<SoundInst>()?;
    payload.self_dispatch.as_ref()?.upgrade()
}

/// The dispatch handle of the buffer a class member was called on.
pub(crate) fn instance_dispatch(
    class: &NativeClass,
    objthis: Option<&dyn Dispatch>,
) -> Option<Rc<dyn Dispatch>> {
    let instance = class.instance_for_lookup(objthis)?;
    let cell = instance.payload().downcast_ref::<RefCell<SoundInst>>()?;
    let dispatch = cell.borrow().self_dispatch.clone()?;
    dispatch.upgrade()
}

/// Tear the buffer a class member was called on down to its unload state: the
/// mixer channel and every retained value go, exactly as [`finalize_object`]
/// leaves them, for a member another module installs under that name.
pub(crate) fn teardown_instance(
    engine: *mut c_void,
    class: &NativeClass,
    objthis: Option<&dyn Dispatch>,
) -> Result<(), ObjectError> {
    let Some(instance) = class.instance_for_lookup(objthis) else {
        return Ok(());
    };
    let Some(cell) = instance.payload().downcast_ref::<RefCell<SoundInst>>() else {
        return Ok(());
    };
    let id = cell.borrow_mut().id.take();
    let Some(id) = id else {
        return Ok(());
    };
    let (resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    teardown(Some(resolved.engine()), services, id);
    Ok(())
}

/// The payload cell of one instance.
fn payload_cell(instance: &dyn NativeObject) -> Result<&RefCell<SoundInst>, ObjectError> {
    instance
        .payload()
        .downcast_ref::<RefCell<SoundInst>>()
        .ok_or(ObjectError::InvalidObject)
}

/// Register one buffer in the dispatch state and record the script object its
/// events are delivered through.
fn construct_object(
    engine: *mut c_void,
    self_object: Option<&Rc<dyn Dispatch>>,
    payload: &mut SoundInst,
    arguments: &[Variant],
) -> Result<(), ObjectError> {
    if payload.id.is_some() {
        return Err(engine_error("WaveSoundBuffer: already constructed"));
    }
    let (resolved, ctx) = bound(engine)?;
    let host = resolved.engine();
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    // Reference `ActionOwner = param[0]->AsObjectClosure()`
    // (`SoundBufferBaseIntf.cpp:44-45`): *any* first argument is accepted, a
    // non-object yields the empty closure — here `None` — which the native
    // event members never invoke.
    let action_owner = match arguments.first() {
        Some(Variant::Object(closure)) if !closure.is_null() => {
            Some(Variant::Object(closure.clone()))
        }
        _ => None,
    };
    let filters = match construct::array(host) {
        Ok(array) => Some(array),
        Err(error) => {
            log::warn!("compat.sound: the filters array could not be created: {error}");
            None
        }
    };
    let owner = self_object.map(Rc::downgrade);
    let id = {
        let mut state = services.state::<SoundState>();
        let id = state.next_id.max(1);
        state.next_id = id + 1;
        let channel_id = state.mixer.spawn_channel();
        state.objects.insert(
            id,
            SoundObject {
                buffer: SoundBuffer::new(),
                channel_id,
                source: None,
                format: None,
                self_object: owner,
                action_owner,
                filters,
                flags_obj: None,
                labels_obj: None,
                use_vis_buffer: false,
                frequency: 0,
                paused: false,
                device_ready: false,
                fade: None,
                fade_tick_ms: 0.0,
                pending: Vec::new(),
            },
        );
        id
    };
    payload.id = Some(id);
    Ok(())
}

/// Install the class-named constructor on an object, so a script subclass
/// body reaches this class with `super.WaveSoundBuffer()`.
fn install_constructor(
    class: &Rc<NativeClass>,
    receiver: &Rc<dyn Dispatch>,
    engine: *mut c_void,
) -> Result<(), ObjectError> {
    let weak = Rc::downgrade(receiver);
    class.install_named_constructor(receiver, move |arguments, instance| {
        let self_object = weak.upgrade();
        let cell = payload_cell(instance.as_ref())?;
        construct_object(
            engine,
            self_object.as_ref(),
            &mut cell.borrow_mut(),
            arguments,
        )?;
        Ok(Variant::Void)
    })
}

/// The reference `Invalidate` chain for one `WaveSoundBuffer`
/// (`WaveImpl.cpp:1960-1974`, `WaveIntf.cpp:885-894`,
/// `SoundBufferBaseIntf.cpp:46-55`): playback stops (the mixer channel goes
/// away), every retained value is released, the cached `labels` dictionary is
/// invalidated, and — because the object id is cleared — no later poll
/// dispatches anything (`CanDeliverEvents = false`).
fn finalize_object(
    engine: *mut c_void,
    payload: &mut SoundInst,
    objthis: Option<&dyn Dispatch>,
) -> Result<Variant, ObjectError> {
    let Some(id) = payload.id.take() else {
        return Ok(Variant::Void);
    };
    let (resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    teardown(Some(resolved.engine()), services, id);
    if let Some(receiver) = objthis {
        receiver.invalidate();
    }
    Ok(Variant::Void)
}

// ---------------------------------------------------------------------------
// Methods
// ---------------------------------------------------------------------------

fn open_body(
    engine: *mut c_void,
    payload: &mut SoundInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(name_value) = arguments.first() else {
        return Err(engine_error(
            "WaveSoundBuffer.open: a storage name is required",
        ));
    };
    let name = variant_string(name_value);
    let id = payload_id(payload, "open")?;
    let (resolved, ctx) = bound(engine)?;
    let host = resolved.engine();
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };

    // Reference `Open` begins with `Clear()` (`WaveImpl.cpp:3041`): stop
    // playback, delete the loop manager (a *fresh* set of loop flags,
    // `WaveImpl.cpp:2358-2359`), `Paused = false` and
    // `SetStatus(ssUnload)` (`WaveImpl.cpp:2365,2369`) — even when a later
    // read fails, the buffer is left unloaded. The `Clear` status events
    // are `TVP_EPT_IMMEDIATE` (`SoundBufferBaseIntf.cpp:75-92`), so they
    // are dispatched inside this call.
    let mut immediate: Vec<(ObjectHandle, &'static str, Vec<TjsValue>)> = Vec::new();
    let owner;
    {
        let mut state = services.state::<SoundState>();
        let SoundState { mixer, objects, .. } = &mut *state;
        let Some(object) = objects.get_mut(&id) else {
            return Err(engine_error("WaveSoundBuffer.open: not constructed"));
        };
        owner = object.self_object.clone();
        let was_loaded = object.source.is_some();
        let was_playing = mixer
            .channel(object.channel_id)
            .is_some_and(|channel| channel.status() == Status::Play);
        if let Some(channel) = mixer.channel(object.channel_id) {
            channel.stop();
            channel.set_position(0.0);
        }
        object.buffer.close();
        object.buffer.flags_mut().reset();
        object.source = None;
        object.paused = false;
        if let Some(channel) = mixer.channel(object.channel_id) {
            // Sync the status bookkeeping with the channel's stale state;
            // the transitional event this poll observes is deliberately
            // discarded — the manual stop/unload dispatch below is the
            // reference's `Clear()` output.
            drop(object.buffer.poll(channel));
        }
        if was_loaded {
            // `Stop()` raises "stop" only when it was playing
            // (`WaveImpl.cpp:2989-2990`), then `SetStatus(ssUnload)`
            // raises "unload" — and each `SetStatus` first cancels the
            // queued events (`SoundBufferBaseIntf.cpp:79-80`).
            object.pending.clear();
            if let Some(owner) = owner.clone() {
                if was_playing {
                    immediate.push((
                        owner.clone(),
                        "onStatusChanged",
                        vec![TjsValue::String("stop".to_string())],
                    ));
                }
                immediate.push((
                    owner,
                    "onStatusChanged",
                    vec![TjsValue::String("unload".to_string())],
                ));
            }
        }
    }
    let receiver = owning_dispatch(payload)?;
    for (owner, member, args) in immediate {
        defer_event(host, receiver.as_ref(), Some(owner), member, args)?;
    }

    let Some(storage) = services.storage() else {
        return Err(engine_error("WaveSoundBuffer.open: no storage is attached"));
    };
    // The media prefix is L3 syntax; the L2 namespace resolves the bare name.
    let lookup = strip_file_media(&name);
    let audio = match host_ref(storage).read(lookup) {
        Ok(bytes) => bytes,
        Err(error) => {
            return Err(engine_error(format!(
                "WaveSoundBuffer.open: cannot read {name:?}: {error}"
            )));
        }
    };
    let sli_name = format!("{lookup}.sli");
    // The reference tests `TVPIsExistentStorage(sliname)` and only then
    // opens and reads it (`WaveImpl.cpp:3062-3082`); a missing side-car
    // is skipped, but a read failure after the existence check
    // propagates. The error is carried past the decode below so a
    // decoder failure still reports first, as in the reference.
    let (sli_bytes, sli_read_error) = match host_ref(storage).read(&sli_name) {
        Ok(bytes) => (Some(bytes), None),
        Err(StorageReadError::NotFound(_)) => (None, None),
        Err(error) => (None, Some(error)),
    };
    // The *parse* result is carried past the decode: the reference
    // creates the decoder and assigns `InputFormat`/`Frequency` *before*
    // it parses the side-car (`WaveImpl.cpp:3043-3056`) and only then
    // throws `TVPInvalidLoopInformation` (`WaveImpl.cpp:3077-3080`),
    // which leaves the freshly assigned format in place (`Clear()` never
    // zeroes it, `WaveImpl.cpp:2352-2370`). A decoder failure therefore
    // reports first, exactly like the reference's `Create` throwing
    // before the side-car is ever read.
    let sli_parsed: Option<Result<LoopInfo, SliError>> =
        sli_bytes.as_ref().map(|bytes| parse_sli(bytes));
    let sli_info = sli_parsed
        .as_ref()
        .and_then(|parsed| parsed.as_ref().ok())
        .cloned();
    // Call the decoder outside the state borrow (it may allocate; the
    // closure must not re-enter `CompatServices::state`).
    let source = {
        let state = services.state::<SoundState>();
        if state.decoders.is_empty() {
            return Err(engine_error(
                "WaveSoundBuffer.open: no audio decoder is installed",
            ));
        }
        let mut decoded = None;
        let mut errors: Vec<String> = Vec::new();
        for decoder in &state.decoders {
            match decoder(&audio, sli_info.clone(), Some(&name)) {
                Ok(source) => {
                    decoded = Some(source);
                    break;
                }
                Err(error) => errors.push(error),
            }
        }
        match decoded {
            Some(source) => source,
            None => {
                // Every decoder rejected the bytes: report *all* of them.
                // A single one's message would hide the rest — e.g. the
                // `wutcwf` TCWF mark error standing in for a `.ogg` the
                // host decoder could have read.
                let error = if errors.is_empty() {
                    "no decoder matched".to_string()
                } else {
                    errors.join("; ")
                };
                return Err(engine_error(format!(
                    "WaveSoundBuffer.open: cannot decode {name:?}: {error}"
                )));
            }
        }
    };
    // `InputFormat = FilterOutput->GetFormat();
    //  Frequency = InputFormat.SamplesPerSec;` (`WaveImpl.cpp:3054-3056`).
    let format = SoundFormat {
        rate: source.sample_rate(),
        channels: source.channels(),
        frames: source.frames(),
    };
    let stored = with_object(services, id, |object, _mixer| {
        object.format = Some(format);
        object.frequency = i64::from(format.rate);
    });
    if stored.is_none() {
        return Err(engine_error("WaveSoundBuffer.open: not constructed"));
    }
    if let Some(error) = sli_read_error {
        return Err(engine_error(format!(
            "WaveSoundBuffer.open: cannot read {sli_name:?}: {error}"
        )));
    }
    if let Some(Err(error)) = &sli_parsed {
        // Reference `TVPThrowExceptionMessage(TVPInvalidLoopInformation,
        // sliname)` + `Clear()` (`WaveImpl.cpp:3077-3080`): the buffer
        // stays unloaded — the clear phase above already ran — while the
        // just-assigned format survives.
        return Err(engine_error(format!(
            "WaveSoundBuffer.open: {name}.sli: {error}"
        )));
    }
    let installed = with_object(services, id, |object, mixer| {
        object.source = Some(source.clone());
        object.paused = false;
        object.buffer.open(source);
        if let Some(channel) = mixer.channel(object.channel_id) {
            // Load the source onto the channel so `status` reports
            // `"stop"` (the reference's post-`open` state) without
            // starting the decode-ahead worker; only `play` does that.
            // `looping` is *not* reset: the reference re-applies the
            // instance flag to the fresh loop manager
            // (`WaveImpl.cpp:3049`).
            if object.buffer.load_on(channel).is_err() {
                log::warn!(
                    "WaveSoundBuffer.open: the buffer had no source to load onto the channel"
                );
            }
        }
    });
    if installed.is_none() {
        return Err(engine_error("WaveSoundBuffer.open: not constructed"));
    }
    if sli_bytes.is_some() {
        // Reference `RecreateWaveLabelsObject()` after a successful `.sli`
        // read (`WaveImpl.cpp:3083`, `WaveIntf.cpp:910-918`): the cached
        // dictionary is invalidated so the next read rebuilds it from the
        // fresh loop manager. (A parse failure returned above, like the
        // reference, without recreating.)
        let cached = with_object(services, id, |object, _| object.labels_obj.take()).flatten();
        if let Some(labels) = cached
            && let Err(error) = host.invalidate_retained(labels.raw_id())
        {
            log::warn!("WaveSoundBuffer.open: could not invalidate the labels object: {error}");
        }
    }
    // `open` leaves the buffer stopped and reports that transition.
    drain_status_now(host, services, id, owning_dispatch(payload)?.as_ref())?;
    Ok(Variant::Void)
}

fn play_body(
    engine: *mut c_void,
    payload: &mut SoundInst,
    _arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let id = payload_id(payload, "play")?;
    let (resolved, ctx) = bound(engine)?;
    let host = resolved.engine();
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    let filtered = match resolve_filtered_source(host, services, id) {
        Ok(filtered) => filtered,
        Err(error) => {
            return Err(engine_error(format!(
                "WaveSoundBuffer.play: filter chain failed: {error}"
            )));
        }
    };
    let result = with_object(services, id, |object, mixer| -> Result<bool, String> {
        let Some(channel) = mixer.channel(object.channel_id) else {
            return Err("the mixer channel is gone".to_string());
        };
        if object.source.is_none() {
            // Reference `Play()`: `if(!Decoder) return;`
            // (`WaveImpl.cpp:2958-2959`) — silent, no status change.
            return Ok(false);
        }
        if channel.status() == Status::Play {
            // `if(BufferPlaying) return;` (`WaveImpl.cpp:2960-2961`).
            // `BufferPlaying` is false again once a non-looping track ran
            // out (`WaveImpl.cpp:2658-2662`), so `play` after the end
            // restarts it. `channel.status()` mirrors the flag exactly:
            // a paused buffer still reports `play`.
            return Ok(false);
        }
        // `StartPlay` resumes from the loop manager's position —
        // `Stop()` rewound it to 0 (`WaveImpl.cpp:2993-2994`), a
        // non-looping end resets it (`WaveImpl.cpp:2661-2662`), but a
        // script seek performed before `play` survives ("play from first
        // or current position", `WaveImpl.cpp:2956-2957`).
        let seek = if channel.is_done() {
            0.0
        } else {
            channel.position_seconds()
        };
        if filtered.is_some() {
            // The filter chain wraps the raw source, so only the filtered
            // render starts a decode-ahead worker; load the raw source
            // without starting it.
            object
                .buffer
                .load_on(channel)
                .map_err(|error| error.to_string())?;
        } else {
            object
                .buffer
                .play_on(channel)
                .map_err(|error| error.to_string())?;
        }
        if let Some(filtered) = &filtered {
            // Replace the raw source with the filtered render while
            // keeping the label cursor/flags `load_on` just reset.
            channel.play(filtered.clone());
            object.buffer.apply_flags_to(channel);
        }
        channel.set_position(seek);
        if object.paused {
            // `StartPlay` does not start the device while paused
            // (`WaveImpl.cpp:2920-2925`).
            channel.pause();
        }
        // The reference's secondary buffer survives `Clear()`
        // (`WaveImpl.cpp:2352-2370` never destroys it), so
        // `GetSamplePosition`/`GetPosition` start reporting real values
        // from the first `play` on (`WaveImpl.cpp:3099-3100`).
        object.device_ready = true;
        Ok(true)
    });
    match result {
        None => Err(engine_error("WaveSoundBuffer.play: not constructed")),
        Some(Err(error)) => Err(engine_error(format!("WaveSoundBuffer.play: {error}"))),
        Some(Ok(false)) => Ok(Variant::Void),
        Some(Ok(true)) => {
            // `play` reports the transition to the playing state.
            drain_status_now(host, services, id, owning_dispatch(payload)?.as_ref())?;
            Ok(Variant::Void)
        }
    }
}

fn stop_body(
    engine: *mut c_void,
    payload: &mut SoundInst,
    _arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let id = payload_id(payload, "stop")?;
    let (resolved, ctx) = bound(engine)?;
    let host = resolved.engine();
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    with_object(services, id, |object, mixer| {
        if let Some(channel) = mixer.channel(object.channel_id) {
            channel.stop();
            // The reference `Stop()` rewinds to the start
            // (`WaveImpl.cpp:2992-2994`). The fade state is deliberately
            // untouched: `Stop()` never cancels a fade
            // (`WaveImpl.cpp:2979-2995`).
            channel.set_position(0.0);
        }
    });
    // A stop reports the transition; an unloaded buffer reports nothing.
    drain_status_now(host, services, id, owning_dispatch(payload)?.as_ref())?;
    Ok(Variant::Void)
}

fn fade_body(
    engine: *mut c_void,
    payload: &mut SoundInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.len() < 2 {
        // `if(numparams < 2) return TJS_E_BADPARAMCOUNT;`
        // (`WaveIntf.cpp:1144-1145`).
        return Err(engine_error("WaveSoundBuffer.fade(to, timeMs[, delayMs])"));
    }
    // `to = (tjs_int)*param[0]; time = (tjs_int)*param[1];` and the delay
    // only counts when a third argument is present and not void
    // (`WaveIntf.cpp:1148-1153`).
    let to = variant_i64(&arguments[0]);
    let time = variant_i64(&arguments[1]);
    let delay = if arguments.len() >= 3 && !matches!(arguments[2], Variant::Void) {
        variant_i64(&arguments[2])
    } else {
        0
    };
    if time <= 0 || delay < 0 {
        // `if(time <= 0 || blanktime < 0) TVPThrowExceptionMessage(TVPInvalidParam);`
        // (`SoundBufferBaseIntf.cpp:155-156`), message "Invalid argument"
        // (`MsgIntfInc.h:15`).
        return Err(engine_error("WaveSoundBuffer.fade: Invalid argument"));
    }
    let id = payload_id(payload, "fade")?;
    let (resolved, ctx) = bound(engine)?;
    let host = resolved.engine();
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    let result = with_object(services, id, |object, mixer| {
        let completions = match mixer.channel(object.channel_id) {
            Some(channel) => start_fade(object, channel, to, time, delay),
            None => 0,
        };
        (completions, object.self_object.clone())
    });
    let Some((completions, owner)) = result else {
        return Err(engine_error("WaveSoundBuffer.fade: not constructed"));
    };
    // Reference `Fade` only manipulates the fade state — it never starts
    // playback (`SoundBufferBaseIntf.cpp:149-171`) — and the
    // `StopFade` calls it makes along the way post `onFadeCompleted`
    // with `TVP_EPT_IMMEDIATE` (`SoundBufferBaseIntf.cpp:186-190`).
    if completions > 0 {
        let receiver = owning_dispatch(payload)?;
        for _ in 0..completions {
            defer_event(
                host,
                receiver.as_ref(),
                owner.clone(),
                "onFadeCompleted",
                Vec::new(),
            )?;
        }
    }
    Ok(Variant::Void)
}

fn stop_fade_body(
    engine: *mut c_void,
    payload: &mut SoundInst,
    _arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let id = payload_id(payload, "stopFade")?;
    let (resolved, ctx) = bound(engine)?;
    let host = resolved.engine();
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    let result = with_object(services, id, |object, mixer| {
        let stopped = match mixer.channel(object.channel_id) {
            Some(channel) => stop_fade(object, channel),
            None => false,
        };
        (stopped, object.self_object.clone())
    });
    let Some((stopped, owner)) = result else {
        return Err(engine_error("WaveSoundBuffer.stopFade: not constructed"));
    };
    if stopped {
        // `_this->StopFade(false, true)`: jump to the target volume
        // and post `onFadeCompleted` immediately
        // (`WaveIntf.cpp:1161-1169`, `SoundBufferBaseIntf.cpp:174-193`).
        // With no fade running (`if(InFading)`) it is a strict no-op —
        // no event, no volume write.
        defer_event(
            host,
            owning_dispatch(payload)?.as_ref(),
            owner,
            "onFadeCompleted",
            Vec::new(),
        )?;
    }
    Ok(Variant::Void)
}

fn set_pos_body(
    engine: *mut c_void,
    payload: &mut SoundInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.len() < 3 {
        return Err(engine_error("WaveSoundBuffer.setPos(x, y, z)"));
    }
    let x = variant_f64(&arguments[0]) as f32;
    let y = variant_f64(&arguments[1]) as f32;
    let z = variant_f64(&arguments[2]) as f32;
    let id = payload_id(payload, "setPos")?;
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    with_object(services, id, |object, mixer| {
        if let Some(channel) = mixer.channel(object.channel_id) {
            channel.set_pos(x, y, z);
        }
    });
    Ok(Variant::Void)
}

/// Convert one float sample with the reference non-downmix scale
/// (`PCMConvertLoopFloat32ToInt16_c`, `WaveFormatConverter.cpp:40-57`):
/// `sample * 32767`, clipped to `i16` and rounded half away from zero.
fn float_to_i16(sample: f32) -> i16 {
    let value = sample * 32767.0;
    if value > 32767.0 {
        32767
    } else if value < -32768.0 {
        -32768
    } else if value < 0.0 {
        (value - 0.5) as i16
    } else {
        (value + 0.5) as i16
    }
}

/// Convert one frame with the reference downmix scale
/// (`TVPConvertFloatPCMTo16bits`, `WaveIntf.cpp:97-138`): the source channels
/// are summed at `32768 / channels` and rounded half away from zero.
fn downmix_to_i16(left: f32, right: f32, source_channels: u32) -> i16 {
    let scale = 32768.0 / source_channels as f32;
    let value = if source_channels == 1 {
        left * scale
    } else {
        left * scale + right * scale
    };
    if value > 0.0 {
        ((value + 0.5) as i32).min(32767) as i16
    } else {
        ((value - 0.5) as i32).max(-32768) as i16
    }
}

/// Registration of one caller-owned sample buffer as a legitimate
/// `getVisBuffer` destination for the duration of a plugin call.
///
/// The buffer must stay alive and hold at least `len` `i16` samples while the
/// registration is alive. [`sound_get_vis_buffer`] writes only into a
/// registered buffer and never past its length.
pub(crate) struct VisBufferRegistration<'a> {
    services: &'a CompatServices,
    ptr: usize,
}

impl<'a> VisBufferRegistration<'a> {
    /// Register `ptr` as a sample buffer of `len` `i16` samples.
    pub(crate) fn register(services: &'a CompatServices, ptr: *mut i16, len: usize) -> Self {
        services
            .state::<SoundState>()
            .vis_buffers
            .insert(ptr as usize, len);
        Self {
            services,
            ptr: ptr as usize,
        }
    }
}

impl Drop for VisBufferRegistration<'_> {
    fn drop(&mut self) {
        self.services
            .state::<SoundState>()
            .vis_buffers
            .remove(&self.ptr);
    }
}

/// The reference `GetVisBuffer` copy loop (`WaveImpl.cpp:3438-3470`): copy
/// `numsamples` frames from `source` at `position_seconds` (plus `ahead`)
/// into the caller's `dest`, converted to interleaved signed 16-bit PCM.
///
/// Returns the number of frames written. `0` when the count is not positive,
/// `dest` is null, or the requested layout is neither mono nor the source's
/// own layout. A decoder failure is a typed error. `dest` must point into a
/// buffer of `dest_len` `i16` samples; the write is clamped to it.
fn read_vis_buffer(
    source: &SoundSource,
    position_seconds: f64,
    numsamples: i32,
    channels: i32,
    ahead: i32,
    dest: *mut i16,
    dest_len: usize,
) -> Result<usize, SoundError> {
    let source_channels = source.channels();
    if i64::from(channels) != i64::from(source_channels) && channels != 1 {
        return Ok(0);
    }
    if numsamples <= 0 || dest.is_null() {
        return Ok(0);
    }
    let sample_rate = f64::from(source.sample_rate().max(1));
    let start = (position_seconds * sample_rate).floor() as i64 + i64::from(ahead);
    let downmix = channels == 1;
    // A frame occupies one `i16` when downmixing and two when interleaved.
    let per_frame = if downmix { 1 } else { 2 };
    let count = (numsamples as usize).min(dest_len / per_frame);
    for index in 0..count {
        let frame = start + index as i64;
        let (left, right) = if frame >= 0 {
            source.frame(frame as u64)?.unwrap_or((0.0, 0.0))
        } else {
            (0.0, 0.0)
        };
        // SAFETY: `dest` is a buffer registered through
        // `VisBufferRegistration` with `dest_len` `i16` samples, and `count`
        // is clamped so `index * per_frame + per_frame <= dest_len`.
        unsafe {
            if downmix {
                *dest.add(index) = downmix_to_i16(left, right, source_channels);
            } else {
                *dest.add(index * 2) = float_to_i16(left);
                *dest.add(index * 2 + 1) = float_to_i16(right);
            }
        }
    }
    Ok(count)
}

fn get_vis_buffer_body(
    engine: *mut c_void,
    payload: &mut SoundInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.len() < 3 {
        return Err(engine_error(
            "WaveSoundBuffer.getVisBuffer(dest, numsamples, channels[, ahead])",
        ));
    }
    // `tjs_int16 *dest = (tjs_int16 *)(tjs_int64)(*param[0]);`
    let dest = variant_i64(&arguments[0]) as usize as *mut i16;
    let numsamples = variant_i64(&arguments[1]) as i32;
    let channels = variant_i64(&arguments[2]) as i32;
    let ahead = if arguments.len() >= 4 {
        variant_i64(&arguments[3]) as i32
    } else {
        0
    };
    Ok(Variant::Integer(read_vis_samples(
        engine, payload, dest, numsamples, channels, ahead,
    )?))
}

/// The samples `getVisBuffer` copies out of one buffer's playback, with the
/// payload already resolved.
///
/// A member another module installs on this class runs while the payload is
/// borrowed, so it reaches the same reader through
/// [`read_vis_samples_from_payload`] instead of the member dispatch.
fn read_vis_samples(
    engine: *mut c_void,
    payload: &SoundInst,
    dest: *mut i16,
    numsamples: i32,
    channels: i32,
    ahead: i32,
) -> Result<i64, ObjectError> {
    let id = payload_id(payload, "getVisBuffer")?;
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    let registered = {
        let state = services.state::<SoundState>();
        state.vis_buffers.get(&(dest as usize)).copied()
    };
    let result = with_object(services, id, |object, mixer| -> Result<usize, SoundError> {
        if !object.use_vis_buffer || !object.device_ready || object.source.is_none() {
            return Ok(0);
        }
        let Some(channel) = mixer.channel(object.channel_id) else {
            return Ok(0);
        };
        if !channel.is_playing() {
            return Ok(0);
        }
        let Some(source) = channel.source() else {
            return Ok(0);
        };
        let Some(dest_len) = registered else {
            return Err(SoundError::Decode {
                message: "getVisBuffer destination is not a registered sample buffer".to_string(),
            });
        };
        read_vis_buffer(
            source,
            channel.position_seconds(),
            numsamples,
            channels,
            ahead,
            dest,
            dest_len,
        )
    });
    match result {
        None => Err(engine_error(
            "WaveSoundBuffer.getVisBuffer: not constructed",
        )),
        Some(Ok(count)) => Ok(count as i64),
        Some(Err(error)) => Err(engine_error(format!(
            "WaveSoundBuffer.getVisBuffer: {error}"
        ))),
    }
}

/// The samples this class copies for a member another module installs on it,
/// with that member's payload already borrowed.
pub(crate) fn read_vis_samples_from_payload(
    engine: *mut c_void,
    payload: &dyn Any,
    dest: *mut i16,
    numsamples: i32,
    channels: i32,
    ahead: i32,
) -> Result<i64, ObjectError> {
    let payload = payload
        .downcast_ref::<SoundInst>()
        .ok_or(ObjectError::InvalidObject)?;
    read_vis_samples(engine, payload, dest, numsamples, channels, ahead)
}

/// Enable the visualization buffer of the object a payload belongs to.
///
/// The constructor that a member another module installs on this class runs on
/// first use writes `useVisBuffer = 1`; that member already holds the payload,
/// so the flag is written through the dispatch state rather than by a member
/// write, and the read that follows sees it.
pub(crate) fn enable_vis_buffer(engine: *mut c_void, payload: &dyn Any) -> Result<(), ObjectError> {
    let payload = payload
        .downcast_ref::<SoundInst>()
        .ok_or(ObjectError::InvalidObject)?;
    let Some(id) = payload.id else {
        return Err(engine_error("WaveSoundBuffer: not constructed"));
    };
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    with_object(services, id, |object, _mixer| {
        object.use_vis_buffer = true;
    });
    Ok(())
}

// Event forwarders. The frame poll delivers the L2 events by name through the
// object's class chain, so a script override runs first; these native members
// exist so `super.onStatusChanged(...)` still resolves — and, like the
// reference natives, they re-invoke the constructor's action owner
// (`WaveIntf.cpp:1195-1241`).

/// One reference action member: the action name, the event member copied from
/// the first argument (`TVP_ACTION_INVOKE_MEMBER`), and the minimum argument
/// count.
struct ActionSpec {
    /// The member name, which is also the event dictionary's `type` and the
    /// name used in error messages (`onStatusChanged`, `onFadeCompleted`,
    /// `onLabel`).
    what: &'static str,
    /// The event member taken from the first argument, when the action takes
    /// one.
    arg_member: Option<&'static str>,
    /// The reference `argnum` the call must supply.
    required_args: usize,
}

/// The action event dictionary
/// (`TVPCreateEventObject` + `TVP_ACTION_INVOKE_MEMBER`,
/// `EventIntf.cpp:709-736` and `EventIntf.h:208-225`): a dictionary carrying
/// `type` (the event name), `target` (the object the native was invoked on)
/// and, for `onStatusChanged`/`onLabel`, the first argument as
/// `status`/`name`.
fn action_event(
    event_type: &str,
    target: Option<&Rc<dyn Dispatch>>,
    member: Option<(&str, Variant)>,
) -> Result<Variant, ObjectError> {
    let event: Rc<dyn Dispatch> = Rc::new(CustomObject::new([TjsString::from("Dictionary")]));
    event.prop_set(
        &TjsString::from("type"),
        MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY,
        &Variant::String(TjsString::from(event_type)),
        Some(event.as_ref()),
    )?;
    if let Some(target) = target {
        event.prop_set(
            &TjsString::from("target"),
            MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY,
            &Variant::Object(Closure::bound(Rc::clone(target))),
            Some(event.as_ref()),
        )?;
    }
    if let Some((name, value)) = member {
        event.prop_set(
            &TjsString::from(name),
            MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY,
            &value,
            Some(event.as_ref()),
        )?;
    }
    Ok(Variant::Object(Closure::bound(event)))
}

/// Shared body of the three native event members
/// (`WaveIntf.cpp:1195-1241` with `TVP_ACTION_INVOKE_*`, `EventIntf.h:208-234`):
///
/// * no action owner (the reference's empty `AsObjectClosure`) → nothing runs;
/// * a released or invalidated owner is skipped, which is the `if(obj.Object)`
///   guard plus the call's own validity check;
/// * otherwise the argument count is checked (`numparams < argnum` →
///   `TJS_E_BADPARAMCOUNT`, `EventIntf.h:213`) and
///   `actionOwner.action(event)` is invoked — its result is discarded, just
///   like the reference never inspects the `FuncCall` result.
///
/// The dispatch is queued on the calling instance, so a handler runs with the
/// state borrow and the member's payload borrow both released and may call
/// back into the natives.
fn forward_action(
    engine: *mut c_void,
    payload: &SoundInst,
    arguments: &[Variant],
    spec: ActionSpec,
) -> Result<Variant, ObjectError> {
    let id = payload_id(payload, spec.what)?;
    let (resolved, ctx) = bound(engine)?;
    let host = resolved.engine();
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    let (owner, target) = {
        let state = services.state::<SoundState>();
        match state.objects.get(&id) {
            Some(object) => (object.action_owner.clone(), object.self_object.clone()),
            None => (None, None),
        }
    };
    let Some(owner) = owner else {
        // `if(obj.Object)` (`WaveIntf.cpp:1197,1213,1227`): without an action
        // owner the native does nothing — and the argument count is never
        // checked either, because the check lives inside that guard.
        return Ok(Variant::Void);
    };
    let Some(action) = action_object(&owner) else {
        return Ok(Variant::Void);
    };
    // A buffer whose action was released runs nothing and answers void.
    if !action.is_valid() {
        return Ok(Variant::Void);
    }
    if arguments.len() < spec.required_args {
        return Err(engine_error(format!(
            "WaveSoundBuffer.{}: needs {} argument(s)",
            spec.what, spec.required_args
        )));
    }
    let target = target.and_then(|owner| owner.upgrade());
    let member = spec
        .arg_member
        .and_then(|name| arguments.first().map(|value| (name, value.clone())));
    let event = action_event(spec.what, target.as_ref(), member)?;
    let Variant::Object(closure) = &event else {
        return Ok(Variant::Void);
    };
    let Some(event_object) = closure.object().cloned() else {
        return Ok(Variant::Void);
    };
    let event_handle = retain_handle(host, event_object)?;
    let owner = retain_handle(host, action)?;
    // The event crosses as a retained handle: the call's copy consumes the
    // retention, so the release below is the idempotent one.
    let event_id = event_handle.raw_id().as_ptr() as usize as u64;
    // The reference never inspects this `FuncCall` result
    // (`EventIntf.h:227-234`): a plain object without an `action` member, a
    // throwing callback, and an already-invalidated action owner are all
    // swallowed by the delivery seam. The call must still happen; only its
    // failure is ignored.
    owning_dispatch(payload)?.defer(Box::new(move || {
        if let Err(error) =
            host.call_member(owner.raw_id(), "action", &[TjsValue::Retained(event_id)])
        {
            log::warn!(
                "compat.sound: {} action dispatch failed: {error}",
                spec.what
            );
        }
        Ok(Variant::Void)
    }))?;
    Ok(Variant::Void)
}

/// The object an action-owner value names, when it still names one.
fn action_object(owner: &Variant) -> Option<Rc<dyn Dispatch>> {
    let Variant::Object(closure) = owner else {
        return None;
    };
    closure.object().cloned()
}

// ---------------------------------------------------------------------------
// Properties
// ---------------------------------------------------------------------------

/// The value a channel-backed member reads, when the object and its channel
/// are still there.
fn channel_read<R>(
    services: &CompatServices,
    id: u64,
    read: impl FnOnce(&SoundObject, &SoundChannel) -> R,
) -> Option<R> {
    with_object(services, id, |object, mixer| {
        mixer
            .channel(object.channel_id)
            .map(|channel| read(&*object, &*channel))
    })
    .flatten()
}

/// A retained script object as a member value.
fn object_variant(host: &Tjs2Engine, raw: Tjs2ValueId) -> Result<Variant, ObjectError> {
    let duplicate = host
        .duplicate_retained(raw)
        .map_err(|error| engine_error(format!("WaveSoundBuffer: {error}")))?;
    let handle = CHandle::new(Rc::new(host.share()), duplicate)
        .map_err(|error| engine_error(format!("WaveSoundBuffer: {error}")))?;
    Ok(Variant::Object(Closure::bound(Rc::new(handle))))
}

// Reference `GetPosition` / `GetSamplePosition`: `if(!Decoder) return 0;` and
// `if(!SoundBuffer) return 0;` (`WaveImpl.cpp:3147-3152`, `3097-3102`) —
// nothing is observable before a source is open *and* the first `play`
// created the device.
fn position_get(engine: *mut c_void, id: u64) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    let value = channel_read(services, id, |object, channel| {
        if object.source.is_none() || !object.device_ready {
            0
        } else {
            (channel.position_seconds() * 1000.0).round() as i64
        }
    });
    Ok(Variant::Integer(value.unwrap_or(0)))
}

fn sample_position_get(engine: *mut c_void, id: u64) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    let value = channel_read(services, id, |object, channel| {
        if object.source.is_none() || !object.device_ready {
            0
        } else {
            let rate = object
                .source
                .as_ref()
                .map_or(0, |source| source.sample_rate());
            (channel.position_seconds() * f64::from(rate)).round() as i64
        }
    });
    Ok(Variant::Integer(value.unwrap_or(0)))
}

// Reference `GetTotalTime` is `TotalSamples * 1000 / SamplesPerSec`
// (`WaveImpl.cpp:3162-3165`) off the *stored* `InputFormat`, which survives a
// failed `open`. With an unloaded (zeroed) format that is an integer division
// by zero — undefined behaviour the port cannot reproduce, so it reports
// `0` there.
fn total_time_get(engine: *mut c_void, id: u64) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    let value = with_object(services, id, |object, _mixer| {
        object.format.map_or(0, |format| {
            if format.rate == 0 {
                0
            } else {
                (format.frames as f64 * 1000.0 / f64::from(format.rate)).round() as i64
            }
        })
    });
    Ok(Variant::Integer(value.unwrap_or(0)))
}

fn looping_get(engine: *mut c_void, id: u64) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    let value = channel_read(services, id, |_object, channel| i64::from(channel.looping));
    Ok(Variant::Integer(value.unwrap_or(0)))
}

fn volume_get(engine: *mut c_void, id: u64) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    let value = channel_read(services, id, |_object, channel| {
        to_script_volume(channel.volume())
    });
    Ok(Variant::Integer(value.unwrap_or(0)))
}

fn volume2_get(engine: *mut c_void, id: u64) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    let value = channel_read(services, id, |_object, channel| {
        to_script_volume(channel.volume2())
    });
    Ok(Variant::Integer(value.unwrap_or(0)))
}

fn pan_get(engine: *mut c_void, id: u64) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    let value = channel_read(services, id, |_object, channel| {
        to_script_pan(channel.pan())
    });
    Ok(Variant::Integer(value.unwrap_or(0)))
}

fn pos_component_get(engine: *mut c_void, id: u64, axis: usize) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    let value = channel_read(services, id, |_object, channel| {
        f64::from(channel.pos()[axis])
    });
    Ok(Variant::Real(value.unwrap_or(0.0)))
}

fn paused_get(engine: *mut c_void, id: u64) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    let value = with_object(services, id, |object, _mixer| i64::from(object.paused));
    Ok(Variant::Integer(value.unwrap_or(0)))
}

fn bits_get(engine: *mut c_void, id: u64) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    // The L2 pipeline is interleaved `f32`; there is no bit depth in
    // `AudioSpec`, so report the decoded sample width. The reference
    // reads `InputFormat.BitsPerSample`
    // (`WaveImpl.h:157-163`), which survives a failed `open`.
    let value = with_object(
        services,
        id,
        |object, _mixer| {
            if object.format.is_some() { 32 } else { 0 }
        },
    );
    Ok(Variant::Integer(value.unwrap_or(0)))
}

fn channels_get(engine: *mut c_void, id: u64) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    // Reference `GetChannels` reads `InputFormat.Channels`
    // (`WaveImpl.h:165-167`).
    let value = with_object(services, id, |object, _mixer| {
        object.format.map_or(0, |format| i64::from(format.channels))
    });
    Ok(Variant::Integer(value.unwrap_or(0)))
}

fn frequency_get(engine: *mut c_void, id: u64) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    // Reference `GetFrequency` returns the stored field verbatim
    // (`WaveImpl.h:230-232`): `0` before the first `open`, the
    // source rate after it (`WaveImpl.cpp:3056`), whatever the
    // script stored otherwise (`WaveImpl.cpp:3336-3342`).
    let value = with_object(services, id, |object, _mixer| object.frequency);
    Ok(Variant::Integer(value.unwrap_or(0)))
}

fn status_get(engine: *mut c_void, id: u64) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    let status = with_object(services, id, |object, mixer| {
        if object.source.is_none() {
            // No decoder: the reference reports `ssUnload`
            // (`SoundBufferBaseIntf.cpp:56-63`) regardless of the
            // device's stale state.
            return Some(Status::Unload);
        }
        mixer
            .channel(object.channel_id)
            .map(|channel| channel.status())
    })
    .flatten();
    let Some(status) = status else {
        return Ok(Variant::String(TjsString::from(Status::Unload.as_str())));
    };
    Ok(Variant::String(TjsString::from(status.as_str())))
}

fn use_vis_buffer_get(engine: *mut c_void, id: u64) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    let value = with_object(services, id, |object, _mixer| {
        i64::from(object.use_vis_buffer)
    });
    Ok(Variant::Integer(value.unwrap_or(0)))
}

fn flags_get(engine: *mut c_void, id: u64) -> Result<Variant, ObjectError> {
    let (resolved, ctx) = bound(engine)?;
    let host = resolved.engine();
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    // Reference `GetWaveFlagsObjectNoAddRef`: one proxy per buffer,
    // built from the owning buffer and cached.
    let cached = with_object(services, id, |object, _mixer| {
        object.flags_obj.as_ref().map(|flags| flags.raw_id())
    })
    .flatten();
    let raw = match cached {
        Some(raw) => raw,
        None => {
            let object = build_flags_proxy(host, services, id)?;
            let raw = object.raw_id();
            let stored = with_object(services, id, |slot, _mixer| {
                slot.flags_obj = Some(object);
            });
            if stored.is_none() {
                return Err(engine_error("WaveSoundBuffer.flags: not constructed"));
            }
            raw
        }
    };
    object_variant(host, raw)
}

fn labels_get(engine: *mut c_void, id: u64) -> Result<Variant, ObjectError> {
    let (resolved, ctx) = bound(engine)?;
    let host = resolved.engine();
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    // Reference `GetWaveLabelsObjectNoAddRef` caches the dictionary
    // (`WaveIntf.cpp:1041-1043`): repeated reads yield the *same*
    // object until `RecreateWaveLabelsObject` invalidates it (a
    // successful `.sli` read, `WaveImpl.cpp:3083`, or `invalidate`).
    let cached = with_object(services, id, |object, _mixer| {
        object.labels_obj.as_ref().map(DetachedValue::raw_id)
    })
    .flatten();
    let raw = match cached {
        Some(raw) => raw,
        None => {
            // The label list is copied out under the state borrow; the
            // dictionary is built from that copy with no state borrow held.
            let snapshot = with_object(services, id, |object, _mixer| label_snapshot(object));
            let Some(snapshot) = snapshot else {
                return Err(engine_error("WaveSoundBuffer.labels: not constructed"));
            };
            let object = build_labels(host, &snapshot).map_err(|error| {
                engine_error(format!(
                    "WaveSoundBuffer.labels: could not build the dictionary: {error}"
                ))
            })?;
            let raw = object.raw_id();
            let stored = with_object(services, id, |slot, _mixer| {
                slot.labels_obj = Some(object);
            });
            if stored.is_none() {
                return Err(engine_error("WaveSoundBuffer.labels: not constructed"));
            }
            raw
        }
    };
    object_variant(host, raw)
}

fn filters_get(engine: *mut c_void, id: u64) -> Result<Variant, ObjectError> {
    let (resolved, ctx) = bound(engine)?;
    let host = resolved.engine();
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    let filters = with_object(services, id, |object, _mixer| {
        object.filters.as_ref().map(|filters| filters.raw_id())
    })
    .flatten();
    let Some(raw) = filters else {
        return Err(engine_error("WaveSoundBuffer.filters: not constructed"));
    };
    object_variant(host, raw)
}

/// Reference `SetPosition`/`SetSamplePosition` (the setters that also touch
/// the [`SoundObject`] are written out explicitly — see
/// `WaveImpl.cpp:3131-3160`).
fn position_set(engine: *mut c_void, id: u64, value: &Variant) -> Result<Variant, ObjectError> {
    let ms = variant_i64(value);
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    with_object(services, id, |object, mixer| {
        // The reference casts through `tjs_uint64`
        // (`WaveIntf.cpp:1257-1263`) so a negative value wraps huge
        // and the `TotalSamples <= possamples` guard silently ignores
        // it (`WaveImpl.cpp:3131-3136`); a position at or past the
        // end is ignored the same way. With no decoder there is no
        // loop manager — the reference would dereference null, the
        // port skips the write and the getter reports 0 regardless
        // (`WaveImpl.cpp:3147-3152`).
        let Some(source) = object.source.as_ref() else {
            return;
        };
        if ms < 0 {
            return;
        }
        let seconds = ms as f64 / 1000.0;
        if seconds >= source.duration_seconds() {
            return;
        }
        if let Some(channel) = mixer.channel(object.channel_id) {
            channel.set_position(seconds);
        }
    });
    Ok(Variant::Void)
}

fn sample_position_set(
    engine: *mut c_void,
    id: u64,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let samples = variant_i64(value);
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    with_object(services, id, |object, mixer| {
        // Reference `SetSamplePosition`: a negative value wraps huge
        // through `tjs_uint64` and the `TotalSamples <= possamples`
        // guard ignores it, as does a seek past the end
        // (`WaveImpl.cpp:3131-3136`, `WaveIntf.cpp:1275-1284`);
        // without a decoder there is no loop manager to seek.
        let Some(source) = object.source.as_ref() else {
            return;
        };
        if samples < 0 || samples as u64 >= source.frames() {
            return;
        }
        let rate = source.sample_rate();
        if rate > 0
            && let Some(channel) = mixer.channel(object.channel_id)
        {
            channel.set_position(samples as f64 / f64::from(rate));
        }
    });
    Ok(Variant::Void)
}

fn paused_set(engine: *mut c_void, id: u64, value: &Variant) -> Result<Variant, ObjectError> {
    let paused = variant_bool(value);
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    with_object(services, id, |object, mixer| {
        object.paused = paused;
        if let Some(channel) = mixer.channel(object.channel_id) {
            if paused {
                channel.pause();
            } else {
                channel.resume();
            }
        }
    });
    Ok(Variant::Void)
}

fn looping_set(engine: *mut c_void, id: u64, value: &Variant) -> Result<Variant, ObjectError> {
    let looping = variant_bool(value);
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    with_object(services, id, |object, mixer| {
        if let Some(channel) = mixer.channel(object.channel_id) {
            channel.looping = looping;
        }
    });
    Ok(Variant::Void)
}

fn volume_set(engine: *mut c_void, id: u64, value: &Variant) -> Result<Variant, ObjectError> {
    let gain = SoundState::script_volume_to_gain(variant_i64(value));
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    with_object(services, id, |object, mixer| {
        if let Some(channel) = mixer.channel(object.channel_id) {
            channel.set_volume(gain);
        }
    });
    Ok(Variant::Void)
}

fn volume2_set(engine: *mut c_void, id: u64, value: &Variant) -> Result<Variant, ObjectError> {
    let gain = SoundState::script_volume_to_gain(variant_i64(value));
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    with_object(services, id, |object, mixer| {
        if let Some(channel) = mixer.channel(object.channel_id) {
            channel.set_volume2(gain);
        }
    });
    Ok(Variant::Void)
}

fn pan_set(engine: *mut c_void, id: u64, value: &Variant) -> Result<Variant, ObjectError> {
    let balance = SoundState::script_pan_to_balance(variant_i64(value));
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    with_object(services, id, |object, mixer| {
        if let Some(channel) = mixer.channel(object.channel_id) {
            channel.set_pan(balance);
        }
    });
    Ok(Variant::Void)
}

fn pos_component_set(
    engine: *mut c_void,
    id: u64,
    value: &Variant,
    axis: usize,
) -> Result<Variant, ObjectError> {
    let component = variant_f64(value) as f32;
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    with_object(services, id, |object, mixer| {
        if let Some(channel) = mixer.channel(object.channel_id) {
            let mut pos = channel.pos();
            pos[axis] = component;
            channel.set_pos(pos[0], pos[1], pos[2]);
        }
    });
    Ok(Variant::Void)
}

fn frequency_set(engine: *mut c_void, id: u64, value: &Variant) -> Result<Variant, ObjectError> {
    // Reference `SetFrequency((tjs_int)*param)` stores verbatim — no clamp,
    // no reset sentinel (`WaveImpl.cpp:3336-3342`); the member has no
    // playback effect because `SetFrequencyToBuffer` is a no-op
    // (`WaveImpl.cpp:3329-3334`).
    let frequency = variant_i64(value);
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    with_object(services, id, |object, _mixer| {
        object.frequency = frequency;
    });
    Ok(Variant::Void)
}

/// Reference `totalTime` setter: registered but marked "not yet implemented"
/// (`WaveIntf.cpp:1319-1330`) — the write succeeds and changes nothing (it
/// must not raise like the `TJS_DENY_NATIVE_PROP_SETTER` members).
fn total_time_set(engine: *mut c_void, _id: u64, _value: &Variant) -> Result<Variant, ObjectError> {
    bound(engine)?;
    Ok(Variant::Void)
}

fn use_vis_buffer_set(
    engine: *mut c_void,
    id: u64,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let enabled = variant_bool(value);
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    with_object(services, id, |object, _mixer| {
        object.use_vis_buffer = enabled;
    });
    Ok(Variant::Void)
}

// ---------------------------------------------------------------------------
// Static members
// ---------------------------------------------------------------------------

fn global_volume_get(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    let volume = services.state::<SoundState>().mixer.global_volume();
    Ok(Variant::Integer(to_script_volume(volume)))
}

fn global_volume_set(engine: *mut c_void, value: &Variant) -> Result<Variant, ObjectError> {
    let volume = SoundState::script_volume_to_gain(variant_i64(value));
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    services
        .state::<SoundState>()
        .mixer
        .set_global_volume(volume);
    Ok(Variant::Void)
}

fn global_focus_mode_get(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    // The reference getter just re-casts the stored static — no clamping
    // (`WaveIntf.cpp:1609-1613`, stored at `WaveImpl.cpp:1889-1891`).
    let mode = services.state::<SoundState>().global_focus_mode;
    Ok(Variant::Integer(i64::from(mode)))
}

fn global_focus_mode_set(engine: *mut c_void, value: &Variant) -> Result<Variant, ObjectError> {
    // Reference `SetGlobalFocusMode((tTVPSoundGlobalFocusMode)(tjs_int)*param)`
    // stores whatever integer the script wrote (`WaveIntf.cpp:1616-1618`).
    let mode = variant_i64(value) as i32;
    let (_resolved, ctx) = bound(engine)?;
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    let mut state = services.state::<SoundState>();
    state.global_focus_mode = mode;
    // The L2 mixer only understands the three documented modes; out-of-range
    // values fall back to “never mute”, the reference's `switch(mode)`
    // behaviour of `SetVolumeToSoundBuffer` (no case matches → no muting).
    state
        .mixer
        .set_global_focus_mode(if (0..=2).contains(&mode) { mode } else { 0 });
    Ok(Variant::Void)
}

// ---------------------------------------------------------------------------
// The member table
// ---------------------------------------------------------------------------

/// The one member table the `WaveSoundBuffer` class publishes.
fn wave_sound_buffer_class(engine: *mut c_void) -> Rc<NativeClass> {
    let mut table: Vec<(&'static str, MemberFn)> = Vec::new();

    table.push((
        "WaveSoundBuffer",
        native_seam::refused_instance::<SoundInst>(move |payload, arguments, _objthis| {
            // The class-named constructor of an object that already went
            // through it: the second call reports "already constructed".
            construct_object(engine, None, payload, arguments)?;
            Ok(Variant::Void)
        }),
    ));
    table.push((
        "finalize",
        native_seam::refused_instance::<SoundInst>(move |payload, _arguments, objthis| {
            finalize_object(engine, payload, objthis)
        }),
    ));
    table.push((
        "open",
        native_seam::refused_instance::<SoundInst>(move |payload, arguments, _objthis| {
            open_body(engine, payload, arguments)
        }),
    ));
    table.push((
        "play",
        native_seam::refused_instance::<SoundInst>(move |payload, arguments, _objthis| {
            play_body(engine, payload, arguments)
        }),
    ));
    table.push((
        "stop",
        native_seam::refused_instance::<SoundInst>(move |payload, arguments, _objthis| {
            stop_body(engine, payload, arguments)
        }),
    ));
    table.push((
        "fade",
        native_seam::refused_instance::<SoundInst>(move |payload, arguments, _objthis| {
            fade_body(engine, payload, arguments)
        }),
    ));
    table.push((
        "stopFade",
        native_seam::refused_instance::<SoundInst>(move |payload, arguments, _objthis| {
            stop_fade_body(engine, payload, arguments)
        }),
    ));
    table.push((
        "setPos",
        native_seam::refused_instance::<SoundInst>(move |payload, arguments, _objthis| {
            set_pos_body(engine, payload, arguments)
        }),
    ));
    table.push((
        "getVisBuffer",
        native_seam::refused_instance::<SoundInst>(move |payload, arguments, _objthis| {
            get_vis_buffer_body(engine, payload, arguments)
        }),
    ));
    table.push((
        "onStatusChanged",
        native_seam::refused_instance::<SoundInst>(move |payload, arguments, _objthis| {
            // `TVP_ACTION_INVOKE_BEGIN(1, "onStatusChanged", objthis)` +
            // `TVP_ACTION_INVOKE_MEMBER("status")` (`WaveIntf.cpp:1195-1208`).
            forward_action(
                engine,
                payload,
                arguments,
                ActionSpec {
                    what: "onStatusChanged",
                    arg_member: Some("status"),
                    required_args: 1,
                },
            )
        }),
    ));
    table.push((
        "onFadeCompleted",
        native_seam::refused_instance::<SoundInst>(move |payload, arguments, _objthis| {
            // `TVP_ACTION_INVOKE_BEGIN(0, "onFadeCompleted", objthis)` — no
            // argument, no count requirement (`WaveIntf.cpp:1210-1222`).
            forward_action(
                engine,
                payload,
                arguments,
                ActionSpec {
                    what: "onFadeCompleted",
                    arg_member: None,
                    required_args: 0,
                },
            )
        }),
    ));
    table.push((
        "onLabel",
        native_seam::refused_instance::<SoundInst>(move |payload, arguments, _objthis| {
            // `TVP_ACTION_INVOKE_BEGIN(1, "onLabel", objthis)` +
            // `TVP_ACTION_INVOKE_MEMBER("name")` (`WaveIntf.cpp:1224-1241`).
            forward_action(
                engine,
                payload,
                arguments,
                ActionSpec {
                    what: "onLabel",
                    arg_member: Some("name"),
                    required_args: 1,
                },
            )
        }),
    ));
    table.extend([
        (
            "freeDirectSound",
            native_seam::static_member(move |_class, _arguments, _objthis| {
                bound(engine)?;
                // There is no DirectSound device in this port.
                Ok(Variant::Void)
            }),
        ),
        (
            "globalVolume",
            native_seam::class_property(
                move || global_volume_get(engine),
                Some(move |value: &Variant| global_volume_set(engine, value)),
            ),
        ),
        (
            "globalFocusMode",
            native_seam::class_property(
                move || global_focus_mode_get(engine),
                Some(move |value: &Variant| global_focus_mode_set(engine, value)),
            ),
        ),
    ]);

    table.push((
        "position",
        native_seam::property::<SoundInst>(
            move |payload| position_get(engine, payload_id(payload, "position")?),
            Some(move |payload: &mut SoundInst, value: &Variant| {
                position_set(engine, payload_id(payload, "position")?, value)
            }),
            class_only,
        ),
    ));
    table.push((
        "samplePosition",
        native_seam::property::<SoundInst>(
            move |payload| sample_position_get(engine, payload_id(payload, "samplePosition")?),
            Some(move |payload: &mut SoundInst, value: &Variant| {
                sample_position_set(engine, payload_id(payload, "samplePosition")?, value)
            }),
            class_only,
        ),
    ));
    table.push((
        "paused",
        native_seam::property::<SoundInst>(
            move |payload| paused_get(engine, payload_id(payload, "paused")?),
            Some(move |payload: &mut SoundInst, value: &Variant| {
                paused_set(engine, payload_id(payload, "paused")?, value)
            }),
            class_only,
        ),
    ));
    table.push((
        "totalTime",
        native_seam::property::<SoundInst>(
            move |payload| total_time_get(engine, payload_id(payload, "totalTime")?),
            Some(move |payload: &mut SoundInst, value: &Variant| {
                total_time_set(engine, payload_id(payload, "totalTime")?, value)
            }),
            class_only,
        ),
    ));
    table.push((
        "looping",
        native_seam::property::<SoundInst>(
            move |payload| looping_get(engine, payload_id(payload, "looping")?),
            Some(move |payload: &mut SoundInst, value: &Variant| {
                looping_set(engine, payload_id(payload, "looping")?, value)
            }),
            class_only,
        ),
    ));
    table.push((
        "volume",
        native_seam::property::<SoundInst>(
            move |payload| volume_get(engine, payload_id(payload, "volume")?),
            Some(move |payload: &mut SoundInst, value: &Variant| {
                volume_set(engine, payload_id(payload, "volume")?, value)
            }),
            class_only,
        ),
    ));
    table.push((
        "volume2",
        native_seam::property::<SoundInst>(
            move |payload| volume2_get(engine, payload_id(payload, "volume2")?),
            Some(move |payload: &mut SoundInst, value: &Variant| {
                volume2_set(engine, payload_id(payload, "volume2")?, value)
            }),
            class_only,
        ),
    ));
    table.push((
        "pan",
        native_seam::property::<SoundInst>(
            move |payload| pan_get(engine, payload_id(payload, "pan")?),
            Some(move |payload: &mut SoundInst, value: &Variant| {
                pan_set(engine, payload_id(payload, "pan")?, value)
            }),
            class_only,
        ),
    ));
    for (name, axis) in [("posX", 0usize), ("posY", 1), ("posZ", 2)] {
        table.push((
            name,
            native_seam::property::<SoundInst>(
                move |payload| pos_component_get(engine, payload_id(payload, name)?, axis),
                Some(move |payload: &mut SoundInst, value: &Variant| {
                    pos_component_set(engine, payload_id(payload, name)?, value, axis)
                }),
                class_only,
            ),
        ));
    }
    table.push((
        "status",
        native_seam::property::<SoundInst>(
            move |payload| status_get(engine, payload_id(payload, "status")?),
            None::<fn(&mut SoundInst, &Variant) -> Result<Variant, ObjectError>>,
            class_only,
        ),
    ));
    table.push((
        "frequency",
        native_seam::property::<SoundInst>(
            move |payload| frequency_get(engine, payload_id(payload, "frequency")?),
            Some(move |payload: &mut SoundInst, value: &Variant| {
                frequency_set(engine, payload_id(payload, "frequency")?, value)
            }),
            class_only,
        ),
    ));
    table.push((
        "bits",
        native_seam::property::<SoundInst>(
            move |payload| bits_get(engine, payload_id(payload, "bits")?),
            None::<fn(&mut SoundInst, &Variant) -> Result<Variant, ObjectError>>,
            class_only,
        ),
    ));
    table.push((
        "channels",
        native_seam::property::<SoundInst>(
            move |payload| channels_get(engine, payload_id(payload, "channels")?),
            None::<fn(&mut SoundInst, &Variant) -> Result<Variant, ObjectError>>,
            class_only,
        ),
    ));
    table.push((
        "flags",
        native_seam::property::<SoundInst>(
            move |payload| flags_get(engine, payload_id(payload, "flags")?),
            None::<fn(&mut SoundInst, &Variant) -> Result<Variant, ObjectError>>,
            class_only,
        ),
    ));
    table.push((
        "labels",
        native_seam::property::<SoundInst>(
            move |payload| labels_get(engine, payload_id(payload, "labels")?),
            None::<fn(&mut SoundInst, &Variant) -> Result<Variant, ObjectError>>,
            class_only,
        ),
    ));
    table.push((
        "filters",
        native_seam::property::<SoundInst>(
            move |payload| filters_get(engine, payload_id(payload, "filters")?),
            None::<fn(&mut SoundInst, &Variant) -> Result<Variant, ObjectError>>,
            class_only,
        ),
    ));
    table.push((
        "useVisBuffer",
        native_seam::property::<SoundInst>(
            move |payload| use_vis_buffer_get(engine, payload_id(payload, "useVisBuffer")?),
            Some(move |payload: &mut SoundInst, value: &Variant| {
                use_vis_buffer_set(engine, payload_id(payload, "useVisBuffer")?, value)
            }),
            class_only,
        ),
    ));
    table.push(("PhaseVocoder", phase_vocoder::nested_class_property(engine)));

    let class = NativeClass::new(
        "WaveSoundBuffer",
        Rc::new(()),
        table,
        Some(Rc::new(move |class, arguments| {
            let instance = make_instance(class, engine)?;
            let receiver: Rc<dyn Dispatch> = instance.clone();
            {
                let cell = payload_cell(instance.as_ref())?;
                construct_object(engine, Some(&receiver), &mut cell.borrow_mut(), arguments)?;
            }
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
// Per-frame poll
// ---------------------------------------------------------------------------

/// Advance the shared mixer by `dt` seconds and dispatch the events the L2
/// buffers observed. The state borrow is released before any script handler
/// runs, so a handler may call back into the natives.
fn advance_and_dispatch(ctx: &mut CompatCtx, dt: f64) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };

    // An instance the script invalidated without finalizing stops with this
    // frame: its entry leaves the dispatch state exactly as a released one
    // does, so its channel and retained values go with it.
    let invalidated: Vec<u64> = {
        let state = services.state::<SoundState>();
        state
            .objects
            .iter()
            .filter(|(_, object)| owner_invalidated(object.self_object.as_ref()))
            .map(|(id, _)| *id)
            .collect()
    };
    if !invalidated.is_empty() {
        // SAFETY: a `CompatCtx` is only created for a bound, live engine.
        let host = unsafe { ctx.engine() };
        for id in invalidated {
            teardown(Some(host), services, id);
        }
    }

    // Collect `(object, member, args)` triples with the borrow held, then
    // release it before any script handler runs.
    let mut dispatches: Vec<(ObjectHandle, &'static str, Vec<TjsValue>)> = Vec::new();
    {
        let mut state = services.state::<SoundState>();
        let SoundState {
            mixer,
            objects,
            render_driven,
            ..
        } = &mut *state;
        if dt > 0.0 && !*render_driven {
            mixer.advance(dt);
        }
        for object in objects.values_mut() {
            let owner = object.self_object.clone();
            // The reference's 60 ms sound-buffer beat drives the fade ramp
            // (`SoundBufferBaseIntf.cpp:104-128`); a natural completion is
            // posted with `TVP_EPT_POST` (`SoundBufferBaseIntf.cpp:186-190`)
            // and delivered with this frame's other queued events.
            if dt > 0.0 {
                object.fade_tick_ms += dt * 1000.0;
                let mut completions = 0u32;
                while object.fade_tick_ms >= BEAT_INTERVAL_MS as f64 {
                    object.fade_tick_ms -= BEAT_INTERVAL_MS as f64;
                    if object.fade.is_some()
                        && let Some(channel) = mixer.channel(object.channel_id)
                        && tick_fade(object, channel)
                    {
                        completions += 1;
                    }
                }
                for _ in 0..completions {
                    object.pending.push(("onFadeCompleted", Vec::new()));
                }
            }
            // Queued (`TVP_EPT_POST`) events first: they were posted before
            // anything this poll observes. A buffer with no recorded owner
            // still polls; its events have nowhere to go.
            let queued = std::mem::take(&mut object.pending);
            if let Some(owner) = &owner {
                for (member, args) in queued {
                    dispatches.push((owner.clone(), member, args));
                }
            }
            let Some(channel) = mixer.channel(object.channel_id) else {
                continue;
            };
            // Always poll — the watermark/status bookkeeping must advance
            // even when the script object handle is absent.
            let events = object.buffer.poll(channel);
            let Some(owner) = &owner else {
                continue;
            };
            for event in events {
                match event {
                    SoundEvent::StatusChanged(status) => dispatches.push((
                        owner.clone(),
                        "onStatusChanged",
                        vec![TjsValue::String(status.as_str().to_string())],
                    )),
                    SoundEvent::FadeCompleted => {
                        dispatches.push((owner.clone(), "onFadeCompleted", Vec::new()));
                    }
                    SoundEvent::Label(name) => {
                        dispatches.push((owner.clone(), "onLabel", vec![TjsValue::String(name)]));
                    }
                }
            }
        }
    }

    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let host = unsafe { ctx.engine() };
    for (owner, member, args) in &dispatches {
        deliver_event(host, Some(owner), member, args);
    }
    Ok(())
}

/// The `sound_poll` step of the documented frame body (`compat::frame`).
///
/// Forwards the L2 playback events to the object's `onStatusChanged`/
/// `onFadeCompleted`/`onLabel` handlers. The host calls it once per frame.
///
/// When the mixer is render-driven ([`set_sound_render_driven`]) the render
/// seam has already advanced it, so this step only dispatches; otherwise it
/// first advances the shared mixer to the engine's frame clock.
///
/// # Errors
///
/// Returns [`CompatError::Engine`] when the host attached no frame clock: a
/// playback position without a clock would be a time the game never reached.
pub fn sound_poll(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    let Some(clock) = services.clock() else {
        return Err(CompatError::Engine(
            "sound_poll: the frame clock is not attached".into(),
        ));
    };
    let dt = {
        let mut state = services.state::<SoundState>();
        // SAFETY: `attach_clock` guarantees the pointer stays valid.
        let now_ms = unsafe { &*clock }.now_ms();
        // The first poll advances by the time elapsed since 0; timestamps that
        // move backwards advance by 0 (the same rule as `Mixer::advance_to`).
        let dt = now_ms.saturating_sub(state.last_poll_ms) as f64 / 1000.0;
        state.last_poll_ms = now_ms;
        dt
    };
    advance_and_dispatch(ctx, dt)
}

/// Selects the mixer clock source.
///
/// A host that mixes on the frame loop (the L1 device is fed by
/// [`sound_render`]) calls this once at startup. The render seam then advances
/// the mixer by exactly the frames it produces ([`Mixer::mix_advancing`]) and
/// [`sound_poll`] only dispatches events, so a stalled frame cannot move the
/// playback position past the audio that was rendered. When disabled, the
/// frame poll advances the mixer to the L1 clock and [`sound_render`] samples
/// it without advancing.
pub fn set_sound_render_driven(services: &CompatServices, enabled: bool) {
    services.state::<SoundState>().render_driven = enabled;
}

/// Render the mixer's current output into `out` (interleaved, `out_spec`).
///
/// This is the L3↔L2 side of the playback path: L1 owns the audio device,
/// L2 owns the mixing ([`Mixer::mix`]), and this is the thin adapter that
/// hands the composition root a buffer to `write` to the device. When the
/// mixer is render-driven ([`set_sound_render_driven`]) it advances by the
/// frames it renders ([`Mixer::mix_advancing`]); otherwise it samples the
/// current mix without advancing and the frame poll owns the clock.
///
/// `out.len()` must be a whole number of frames (`len % channels == 0`); a
/// partial frame is a typed error rather than a truncated write.
///
/// # Errors
///
/// Returns [`CompatError::Engine`] when the channel count does not fit in
/// memory, when `out.len()` is not a whole number of frames, or when the
/// mixer cannot render the requested layout.
pub fn sound_render(
    ctx: &CompatCtx,
    out: &mut [f32],
    out_spec: AudioSpec,
) -> Result<(), CompatError> {
    let channels = usize::try_from(out_spec.channels.max(1)).map_err(|_| {
        CompatError::Engine(format!(
            "sound_render: channel count {} does not fit in memory",
            out_spec.channels
        ))
    })?;
    if !out.len().is_multiple_of(channels) {
        return Err(CompatError::Engine(format!(
            "sound_render: {} samples is not a whole number of {channels}-channel frames",
            out.len()
        )));
    }
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    let mut state = services.state::<SoundState>();
    let result = if state.render_driven {
        state.mixer.mix_advancing(out, out_spec)
    } else {
        state.mixer.mix(out, out_spec)
    };
    result.map_err(|error| CompatError::Engine(format!("sound_render: {error}")))
}

/// Set the latency between the rendered position and the audible one, in
/// seconds.
///
/// The audio device holds a queue of rendered samples, so a voice's rendered
/// position runs ahead of the position the sound has reached. The
/// composition root reads the queue's depth from the device and hands it
/// here, so the mixer can report where a voice has actually reached.
///
/// The value is the device's queue depth in seconds; the mixer reads it on
/// its next advance and it never reaches a script.
pub fn set_output_latency(ctx: &CompatCtx, seconds: f64) {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    services
        .state::<SoundState>()
        .mixer
        .set_output_latency(seconds);
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

/// The number of live `WaveSoundBuffer` objects in the dispatch state.
///
/// A host diagnostic: the buffer's cleanup removes the object, so a count that
/// grows across create/drop cycles is a retention leak.
pub(crate) fn object_count(services: &CompatServices) -> usize {
    services.state::<SoundState>().objects.len()
}

/// Register the `WaveSoundBuffer` class.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let engine = unsafe { ctx.engine().raw() as *mut c_void };
    ctx.register_rust_class(wave_sound_buffer_class(engine))?;
    // `WaveSoundBuffer.flags` builds a `WaveFlags` proxy, so the class must
    // exist before a script reads `flags`.
    wave_flags::register(ctx)?;
    // The reference attaches the `PhaseVocoder` class to the `WaveSoundBuffer`
    // class object (`ScriptMgnIntf.cpp`), so scripts use
    // `new WaveSoundBuffer.PhaseVocoder()`. The nested member is registered in
    // `phase_vocoder::register`; no global alias is published.
    phase_vocoder::register(ctx)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CompatHost;
    use crate::engine_api::Storage;
    use api::fs::{FsPath, OpenMode};
    use api::media::{AudioSpec, DecodedAudio};
    use fs::FileSystem;
    use std::f64::consts::PI;

    /// Serialize the tests that share the process-global VM binding (also
    /// shared with the other in-crate unit-test modules).
    fn vm_lock() -> std::sync::MutexGuard<'static, ()> {
        crate::native_util::test_vm_lock()
    }

    /// A synthetic mono/stereo sine tone as an L2 source.
    fn tone(rate: u32, channels: u32, seconds: f64, info: Option<LoopInfo>) -> Arc<SoundSource> {
        let frames = (rate as f64 * seconds) as usize;
        let mut interleaved =
            Vec::with_capacity(frames * usize::try_from(channels).expect("channel count fits"));
        for frame in 0..frames {
            let value = (2.0 * PI * 440.0 * frame as f64 / f64::from(rate)).sin() as f32 * 0.5;
            for _ in 0..channels {
                interleaved.push(value);
            }
        }
        let spec = AudioSpec {
            sample_rate: rate,
            channels,
            total_frames: Some(frames as u64),
        };
        Arc::new(
            SoundSource::with_loops(Arc::new(DecodedAudio::new(spec, interleaved)), info)
                .expect("valid source"),
        )
    }

    /// A foreign voice plays through the one shared mixer without becoming a
    /// script object, exposes its channel for the gain and pan a movie's own
    /// members set, and is dropped on removal.
    ///
    /// reference/cpp/core/visual/impl/VideoOvlImpl.cpp:882-913
    #[test]
    fn foreign_voice_attaches_sets_gain_and_releases() {
        let mut state = SoundState::default();
        assert!(state.objects.is_empty(), "the mixer starts with no objects");

        let id = state
            .add_foreign_voice(tone(44_100, 2, 0.1, None))
            .expect("the mixer returns the voice it created");
        assert!(
            state.objects.is_empty(),
            "a foreign voice is not a script-visible SoundBuffer object"
        );
        assert!(
            state.foreign_voice_mut(id).is_some_and(|c| c.is_playing()),
            "attaching starts the voice"
        );

        // The script scale is 0..=100000; the mixer works in 0..=1 and -1..=1.
        let channel = state
            .foreign_voice_mut(id)
            .expect("the voice has a channel");
        channel.set_volume(SoundState::script_volume_to_gain(50_000));
        channel.set_pan(SoundState::script_pan_to_balance(-50_000));
        let channel = state
            .foreign_voice_mut(id)
            .expect("the voice still has a channel");
        assert_eq!(channel.volume(), 0.5);
        assert_eq!(channel.pan(), -0.5);

        state.remove_foreign_voice(id);
        assert!(
            state.foreign_voice_mut(id).is_none(),
            "release drops the channel"
        );
        assert!(state.objects.is_empty(), "release leaves the objects alone");
    }

    /// An in-memory L2 storage populated with the given entries.
    fn mount_memory(files: &[(&str, &[u8])]) -> Storage {
        let fs = FileSystem::memory();
        for (path, data) in files {
            let path_obj = std::path::Path::new(path);
            if let Some(parent) = path_obj.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(&fs, &FsPath::host(parent)).expect("create parent dirs");
            }
            let file =
                fs::open(&fs, &FsPath::host(path), OpenMode::Write).expect("open memory file");
            fs::write_at(&fs, &file, 0, data).expect("write memory file");
            fs::flush(&fs, &file).expect("flush memory file");
        }
        Storage::mount_archives(fs, "/", [] as [&str; 0]).expect("mount")
    }

    /// A bound VM + host + attached in-memory storage with a stub decoder.
    ///
    /// Fields drop in declaration order: the host first (removing the binding
    /// and releasing every retained script object), then the engine, then the
    /// storage (which outlives the binding).
    struct Env {
        host: CompatHost,
        engine: Box<Tjs2Engine>,
        _storage: Box<Storage>,
    }

    impl Env {
        fn new(sli: Option<&str>) -> Env {
            let engine = Box::new(Tjs2Engine::new().expect("create engine"));
            let sli_bytes = sli.unwrap_or("").as_bytes();
            let mut storage = Box::new(mount_memory(&[
                ("tone.wav", b"RIFF"),
                ("tone.wav.sli", sli_bytes),
            ]));
            let mut host = CompatHost::new();
            // SAFETY: the boxed storage outlives the host (it is declared
            // after `host`, so it drops later), matching `attach_storage`.
            unsafe {
                host.services_mut()
                    .attach_storage(storage.as_mut() as *mut Storage);
            }
            host.install(&engine).expect("install compat surface");
            // A stub decoder: the L2 source is synthesized, ignoring the bytes
            // (the `.sli` parsed by `open` is still attached to it).
            add_audio_decoder(
                host.services(),
                Box::new(
                    |_bytes: &[u8], info: Option<LoopInfo>, _hint: Option<&str>| {
                        Ok(tone(44_100, 1, 1.0, info))
                    },
                ),
            );
            Env {
                host,
                engine,
                _storage: storage,
            }
        }

        /// Run a script through the engine's own script entry.
        ///
        /// This is the entry the engine and every game use. The compiled entry
        /// cannot be evidence for a member write: a `PropSet` from it lands on
        /// the anchor's dictionary and never reaches the object the member
        /// serves, so `s.looping = true` would be lost before the test saw it.
        fn run_rust(&self, script: &str) {
            self.engine
                .exec_script(script, "sound-unit")
                .unwrap_or_else(|error| panic!("exec {script:?} failed: {error}"));
        }

        fn eval_int(&self, expression: &str) -> i64 {
            match self.engine.eval(expression, "sound-unit") {
                Ok(TjsValue::Integer(value)) => value,
                other => panic!("{expression:?} returned {other:?}, expected an integer"),
            }
        }

        fn eval_str(&self, expression: &str) -> String {
            match self.engine.eval(expression, "sound-unit") {
                Ok(TjsValue::String(value)) => value,
                other => panic!("{expression:?} returned {other:?}, expected a string"),
            }
        }

        /// Advance the shared mixer and dispatch events (the frame poll's
        /// core, without the wall-clock).
        fn advance(&self, dt: f64) {
            let mut ctx = self.host.ctx().expect("bound host");
            advance_and_dispatch(&mut ctx, dt).expect("advance");
        }
    }

    /// Install per-instance event handlers on a fresh `WaveSoundBuffer`; a
    /// native method can be shadowed by an own property, and the poll
    /// dispatches through the object's member lookup.
    const EVENT_SCRIPT: &str = "\
        var events = [];\
        var s = new WaveSoundBuffer();\
        s.onStatusChanged = function(status) { events.add('status:' + status); };\
        s.onFadeCompleted = function() { events.add('fade'); };\
        s.onLabel = function(name) { events.add('label:' + name); };\
        ";

    #[test]
    fn open_reports_metadata_and_the_stop_status() {
        let _lock = vm_lock();
        let env = Env::new(None);
        env.run_rust("var s = new WaveSoundBuffer(); s.open('tone.wav');");
        assert_eq!(env.eval_int("s.totalTime"), 1000, "1 s = 1000 ms");
        assert_eq!(env.eval_int("s.channels"), 1);
        assert_eq!(env.eval_int("s.bits"), 32, "the engine pipeline is f32");
        assert_eq!(env.eval_int("s.frequency"), 44_100);
        // `status` derives from the loaded (unstarted) channel, so `open`
        // already reports `stop` (the reference's post-open state).
        assert_eq!(env.eval_str("s.status"), "stop");
        env.advance(0.0);
        assert_eq!(env.eval_str("s.status"), "stop");
    }

    #[test]
    fn play_advances_and_fires_status_events() {
        let _lock = vm_lock();
        let env = Env::new(None);
        env.run_rust(EVENT_SCRIPT);
        env.run_rust("s.open('tone.wav'); s.play();");
        env.advance(0.4);
        assert_eq!(env.eval_int("s.position"), 400);
        assert_eq!(env.eval_str("s.status"), "play");
        // Reference `SetStatus` is `TVP_EPT_IMMEDIATE` (`WaveImpl.cpp:3086`,
        // `2976-2977`): `open` raises "stop" and `play` raises "play"
        // *inside the call*, so both are queued before the first poll.
        assert_eq!(env.eval_int("events.count"), 2);
        assert_eq!(env.eval_str("events[0]"), "status:stop");
        assert_eq!(env.eval_str("events[1]"), "status:play");
        // Finish the non-looping track; the next poll reports `stop`.
        env.advance(0.7);
        assert_eq!(env.eval_str("s.status"), "stop");
        assert_eq!(env.eval_str("events[events.count - 1]"), "status:stop");
    }

    #[test]
    fn play_while_paused_does_not_restart() {
        let _lock = vm_lock();
        let env = Env::new(None);
        env.run_rust(
            "var s = new WaveSoundBuffer(); s.open('tone.wav'); s.paused = true; s.play();",
        );
        env.advance(0.3);
        assert_eq!(env.eval_int("s.position"), 0, "paused does not advance");
        assert_eq!(env.eval_int("s.paused"), 1);
        env.run_rust("s.paused = false;");
        env.advance(0.2);
        assert_eq!(env.eval_int("s.position"), 200);
        // `play` while started is a no-op and keeps the position.
        env.run_rust("s.play();");
        assert_eq!(env.eval_int("s.position"), 200);
    }

    #[test]
    fn fade_completion_fires_on_fade_completed() {
        let _lock = vm_lock();
        let env = Env::new(None);
        env.run_rust(EVENT_SCRIPT);
        env.run_rust("s.open('tone.wav'); s.play();");
        // `time = 50` is below the 60 ms beat: the reference completes the
        // fade *inside* `Fade` (`SoundBufferBaseIntf.cpp:168-170`) — volume
        // jumps to the target and `onFadeCompleted` is posted before `fade`
        // returns.
        env.run_rust("s.fade(0, 50);");
        assert_eq!(env.eval_str("events[events.count - 1]"), "fade");
        assert_eq!(env.eval_int("s.volume"), 0);
        // A later poll raises nothing new for that fade.
        env.advance(0.08);
        assert_eq!(env.eval_str("events[events.count - 1]"), "fade");
        assert_eq!(env.eval_int("s.volume"), 0);
    }

    #[test]
    fn sli_labels_fire_on_label() {
        let _lock = vm_lock();
        let env = Env::new(Some("#2.00\nLabel { Position=8820; Name='mid'; }\n"));
        env.run_rust(EVENT_SCRIPT);
        env.run_rust("s.open('tone.wav'); s.play();");
        // 8820 granules at 44.1 kHz is 0.2 s; the label also appears in the
        // `labels` dictionary.
        assert_eq!(env.eval_int("s.labels.mid.samplePosition"), 8820);
        assert_eq!(env.eval_int("s.labels.mid.position"), 200);
        env.advance(0.25);
        assert_eq!(env.eval_str("events[events.count - 1]"), "label:mid");
    }

    #[test]
    fn looping_keeps_the_buffer_playing() {
        let _lock = vm_lock();
        let env = Env::new(None);
        env.run_rust(
            "var s = new WaveSoundBuffer(); s.open('tone.wav'); s.looping = true; s.play();",
        );
        env.advance(2.5);
        assert_eq!(env.eval_str("s.status"), "play");
        assert!(env.eval_int("s.position") < 1000);
    }

    #[test]
    fn phase_vocoder_filter_time_stretches_playback() {
        let _lock = vm_lock();
        let env = Env::new(None);
        // A 1 s tone stretched 2x is still playing at 1.5 s; without the
        // filter it would have stopped.
        env.run_rust(
            "var s = new WaveSoundBuffer(); s.open('tone.wav'); \
             var pv = new WaveSoundBuffer.PhaseVocoder(); pv.time = 2.0; \
             s.filters.add(pv); s.play();",
        );
        env.advance(1.5);
        assert_eq!(env.eval_str("s.status"), "play");
    }

    #[test]
    fn phase_vocoder_dsp_time_stretches_and_pitch_shifts() {
        use phase_vocoder::{PhaseVocoderDsp, VocoderConfig};

        let rate = 44_100u32;
        let frames = rate as usize;
        let input: Vec<f32> = (0..frames)
            .map(|i| (2.0 * PI * 440.0 * i as f64 / f64::from(rate)).sin() as f32 * 0.5)
            .collect();

        // time = 2 -> roughly twice the output frames.
        let mut stretch = PhaseVocoderDsp::new(
            rate,
            1,
            VocoderConfig {
                window: 4096,
                overlap: 0,
                pitch: 1.0,
                time: 2.0,
            },
        );
        let stretched = stretch.process(&input);
        assert!(
            stretched.len() > frames * 3 / 2 && stretched.len() < frames * 5 / 2,
            "unexpected stretched length: {}",
            stretched.len()
        );
        assert!(stretched.iter().all(|sample| sample.is_finite()));

        // Identity: pitch = 1, time = 1 should reconstruct the 440 Hz tone.
        let mut identity = PhaseVocoderDsp::new(
            rate,
            1,
            VocoderConfig {
                window: 4096,
                overlap: 0,
                pitch: 1.0,
                time: 1.0,
            },
        );
        let ident = identity.process(&input);
        let ident_freq = dominant_frequency(&ident, rate);
        assert!(
            (ident_freq - 440.0).abs() < 80.0,
            "identity expected ~440 Hz, got {ident_freq}"
        );

        // pitch = 2 -> the dominant frequency roughly doubles.
        let mut shift = PhaseVocoderDsp::new(
            rate,
            1,
            VocoderConfig {
                window: 4096,
                overlap: 0,
                pitch: 2.0,
                time: 1.0,
            },
        );
        let shifted = shift.process(&input);
        assert!(!shifted.is_empty());
        let frequency = dominant_frequency(&shifted, rate);
        assert!(
            (frequency - 880.0).abs() < 120.0,
            "expected ~880 Hz, got {frequency}"
        );
    }

    /// Dominant frequency estimate via zero-crossing rate (mono).
    fn dominant_frequency(samples: &[f32], rate: u32) -> f64 {
        let crossings = samples
            .windows(2)
            .filter(|pair| (pair[0] < 0.0) != (pair[1] < 0.0))
            .count();
        let seconds = samples.len() as f64 / f64::from(rate);
        crossings as f64 / 2.0 / seconds
    }

    #[test]
    fn sli_parser_reads_v2_and_old() {
        let text = b"#2.00\n# Sound Loop Information\nLink { From=6821039; To=1242931; Smooth=False; Condition=no; RefValue=0; CondVar=0; }\n";
        let info = parse_sli(text).expect("parse v2");
        assert_eq!(info.links.len(), 1);
        let link = info.active_link().expect("active link");
        assert_eq!(link.from, 6_821_039);
        assert_eq!(link.to, 1_242_931);
        assert_eq!(link.condition, LoopCondition::None);

        let info = parse_sli(b"LoopStart=1000\nLoopLength=500\n").expect("parse old");
        let link = info.active_link().unwrap();
        assert_eq!(link.from, 1500);
        assert_eq!(link.to, 1000);

        // Labels and conditions round-trip.
        let text = b"#2.00\nLabel { Position=42; Name='chorus'; }\nLink { From=100; To=10; Smooth=True; Condition=eq; RefValue=1; CondVar=2; }\n";
        let info = parse_sli(text).expect("parse labels");
        assert_eq!(info.labels.len(), 1);
        assert_eq!(info.labels[0].position, 42);
        assert_eq!(info.labels[0].name, "chorus");
        assert_eq!(info.links[0].condition, LoopCondition::Equal);
        assert!(info.active_link().is_none(), "conditional is not default");

        // Empty/comment-only files are empty, not errors.
        assert!(parse_sli(b"").unwrap().links.is_empty());
        assert!(parse_sli(b"# comment\n").unwrap().links.is_empty());
    }

    #[test]
    fn sli_parser_rejects_malformed_input() {
        let error = parse_sli(b"#2.00\nBogus { From=1; }\n").expect_err("bogus token");
        assert!(matches!(error, SliError::Invalid { .. }));
        assert!(
            error.to_string().contains("Bogus"),
            "unexpected message: {error}"
        );

        let error = parse_sli(b"#2.00\nLink { From=1; To=2; Condition=nope; }\n")
            .expect_err("unknown condition");
        assert!(
            error.to_string().contains("Condition"),
            "unexpected: {error}"
        );
    }

    /// A source built from explicit interleaved `f32` samples at 1 kHz.
    fn source_from(interleaved: &[f32], channels: u32) -> Arc<SoundSource> {
        let frames = interleaved.len() / usize::try_from(channels).expect("channel count fits");
        let spec = AudioSpec {
            sample_rate: 1000,
            channels,
            total_frames: Some(frames as u64),
        };
        Arc::new(
            SoundSource::new(Arc::new(DecodedAudio::new(spec, interleaved.to_vec())))
                .expect("valid source"),
        )
    }

    /// `PCMConvertLoopFloat32ToInt16_c` (`WaveFormatConverter.cpp:40-57`):
    /// `sample * 32767`, clipped and rounded half away from zero.
    #[test]
    fn float_to_i16_matches_the_reference_rounding() {
        assert_eq!(float_to_i16(0.0), 0);
        assert_eq!(float_to_i16(0.5), 16384);
        assert_eq!(float_to_i16(-0.5), -16384);
        assert_eq!(float_to_i16(1.0), 32767);
        assert_eq!(float_to_i16(-1.0), -32767);
        assert_eq!(float_to_i16(2.0), 32767);
        assert_eq!(float_to_i16(-1.5), -32768);
    }

    /// `TVPConvertFloatPCMTo16bits` downmix (`WaveIntf.cpp:97-138`): the
    /// source channels are summed at `32768 / channels` and rounded half
    /// away from zero.
    #[test]
    fn downmix_to_i16_matches_the_reference_rounding() {
        assert_eq!(downmix_to_i16(0.5, 0.5, 1), 16384);
        assert_eq!(downmix_to_i16(0.5, 0.5, 2), 16384);
        assert_eq!(downmix_to_i16(0.5, -0.5, 2), 0);
        assert_eq!(downmix_to_i16(1.0, 1.0, 2), 32767);
        assert_eq!(downmix_to_i16(-1.0, 0.0, 1), -32768);
    }

    /// Registering a buffer as a `getVisBuffer` destination makes it
    /// discoverable while the registration is alive and removes it when the
    /// guard drops, so a stale address is never writable.
    #[test]
    fn vis_buffer_registration_tracks_the_live_buffer() {
        let services = CompatServices::new();
        let mut buffer = [0i16; 4];
        let ptr = buffer.as_mut_ptr() as usize;
        let registration =
            VisBufferRegistration::register(&services, buffer.as_mut_ptr(), buffer.len());
        assert_eq!(
            services
                .state::<SoundState>()
                .vis_buffers
                .get(&ptr)
                .copied(),
            Some(4)
        );
        drop(registration);
        assert!(
            !services
                .state::<SoundState>()
                .vis_buffers
                .contains_key(&ptr)
        );
    }

    /// `GetVisBuffer` copies from the current position plus `ahead`, downmixes
    /// for `channels == 1`, and copies interleaved for the source's own layout
    /// (`WaveImpl.cpp:3401-3474`).
    #[test]
    fn read_vis_buffer_copies_the_reference_layout() {
        // Mono source: the downmix path uses the 32768 scale.
        let mono = source_from(&[0.0, 0.25, -0.5, 1.0], 1);
        let mut buffer = [0i16; 4];
        let count = read_vis_buffer(&mono, 0.0, 4, 1, 0, buffer.as_mut_ptr(), buffer.len())
            .expect("mono read");
        assert_eq!(count, 4);
        assert_eq!(buffer, [0, 8192, -16384, 32767]);

        // Stereo source, `channels == 2`: interleaved at the 32767 scale.
        let stereo = source_from(&[0.0, 1.0, 0.5, -0.5], 2);
        let mut buffer = [0i16; 4];
        let count = read_vis_buffer(&stereo, 0.0, 2, 2, 0, buffer.as_mut_ptr(), buffer.len())
            .expect("stereo read");
        assert_eq!(count, 2);
        assert_eq!(buffer, [0, 32767, 16384, -16384]);

        // The copy starts at the playback position plus `ahead`.
        let count = read_vis_buffer(&stereo, 0.001, 1, 2, 0, buffer.as_mut_ptr(), buffer.len())
            .expect("positioned read");
        assert_eq!(count, 1);
        assert_eq!(buffer, [16384, -16384, 16384, -16384]);
        let count = read_vis_buffer(&stereo, 0.0, 1, 2, 1, buffer.as_mut_ptr(), buffer.len())
            .expect("ahead read");
        assert_eq!(count, 1);
        assert_eq!(buffer, [16384, -16384, 16384, -16384]);

        // A destination shorter than `numsamples` clamps the write to it.
        let count = read_vis_buffer(&mono, 0.0, 4, 1, 0, buffer.as_mut_ptr(), buffer.len())
            .expect("clamped read");
        assert_eq!(count, 4);
        let count = read_vis_buffer(&mono, 0.0, 4, 1, 0, buffer.as_mut_ptr(), 2)
            .expect("short destination");
        assert_eq!(count, 2);

        // An unsupported layout, a non-positive count and a null destination
        // all report no samples.
        assert_eq!(
            read_vis_buffer(&stereo, 0.0, 1, 3, 0, buffer.as_mut_ptr(), buffer.len())
                .expect("layout"),
            0
        );
        assert_eq!(
            read_vis_buffer(&stereo, 0.0, 0, 2, 0, buffer.as_mut_ptr(), buffer.len())
                .expect("zero count"),
            0
        );
        assert_eq!(
            read_vis_buffer(&stereo, 0.0, 1, 2, 0, std::ptr::null_mut(), 0).expect("null dest"),
            0
        );
    }

    /// Reference: `Decode` feeds the DSP one hop at a time and emits exactly
    /// the committed hop (`reference/cpp/core/sound/PhaseVocoderFilter.cpp:277-370`,
    /// `reference/cpp/core/sound/PhaseVocoderDSP.cpp:336-426`); the streaming
    /// chain must therefore produce the same PCM as processing the whole
    /// buffer at once.
    #[test]
    fn streaming_chain_matches_whole_buffer_process() {
        use crate::engine_api::AudioStream;
        use phase_vocoder::{FilterChainStream, PhaseVocoderDsp, VocoderConfig};

        let rate = 44_100u32;
        let channels = 1usize;
        let frames = rate as usize * 2;
        let input: Vec<f32> = (0..frames)
            .map(|i| (2.0 * PI * 440.0 * i as f64 / f64::from(rate)).sin() as f32 * 0.5)
            .collect();
        let config = VocoderConfig {
            window: 4096,
            overlap: 0,
            pitch: 1.3,
            time: 1.5,
        };

        let mut whole = PhaseVocoderDsp::new(rate, channels, config);
        let expected = whole.process(&input);

        let spec = AudioSpec {
            sample_rate: rate,
            channels: u32::try_from(channels).expect("channel count fits"),
            total_frames: Some(frames as u64),
        };
        let base = Arc::new(
            SoundSource::with_loops(Arc::new(DecodedAudio::new(spec, input)), None).expect("base"),
        );
        let mut stream = FilterChainStream::new(base, vec![config]).expect("chain");
        let mut observed = vec![0.0f32; expected.len()];
        let mut filled = 0usize;
        while filled < expected.len() {
            let n = stream.read(&mut observed[filled..]).expect("read");
            if n == 0 {
                break;
            }
            filled += n;
        }
        assert_eq!(filled, expected.len());
        assert_eq!(observed, expected);
    }

    /// Reference `GetInt64` parses the leading decimal digits after optional
    /// whitespace and a sign, and only fails on an empty value
    /// (`reference/cpp/core/sound/WaveLoopManager.cpp:963-989`).
    #[test]
    fn sli_get_int64_parses_the_reference_prefix() {
        assert_eq!(sli_get_int64("12abc"), Some(12));
        assert_eq!(sli_get_int64(" -42"), Some(-42));
        assert_eq!(sli_get_int64("abc"), Some(0));
        assert_eq!(sli_get_int64(""), None);
        assert_eq!(sli_get_int64("-"), None);
    }

    /// Reference `GetBool` accepts `True`/`False`/`Yes`/`No`
    /// (`reference/cpp/core/sound/WaveLoopManager.cpp:992-1011`).
    #[test]
    fn sli_get_bool_accepts_the_reference_spellings() {
        assert_eq!(sli_get_bool("yes"), Some(true));
        assert_eq!(sli_get_bool("FALSE"), Some(false));
        assert_eq!(sli_get_bool("maybe"), None);
    }

    /// An unknown `Link` key fails the reference parse
    /// (`reference/cpp/core/sound/WaveLoopManager.cpp:1178-1200`).
    #[test]
    fn sli_rejects_unknown_keys() {
        assert!(parse_sli(b"#2.00\nLink { From=1; Bogus=2; }\n").is_err());
    }
}
