//! `System` native class.
//!
//! `System` is the process and OS fact class. It composes the L2
//! `engine_api::Storage`, `engine_api::Scene` and `engine_api::FrameClock`
//! services, the `tjs` VM and the per-engine dispatch state kept in
//! [`CompatServices::state`] — it owns no process global.
//!
//! # Implemented members
//!
//! Methods: `inform`, `getTickCount`, `getArgument`, `setArgument`,
//! `createAppLock`, `exit`, `terminate`, `dumpHeap`, `nullpo`, `showVersion`,
//! `inputString`, `toActualColor`, `createUUID`, `assignMessage`,
//! `doCompact`, `readRegValue`, `touchImages`, `addContinuousHandler`,
//! `removeContinuousHandler`, `getKeyState`, `shellExecute`, `system`,
//! `clearGraphicCache`.
//!
//! Properties: `exePath`, `dataPath`, `personalPath`, `savedGamesPath`,
//! `exeName`, `title`, `eventDisabled`, `screenWidth`, `screenHeight`,
//! `versionString`, `versionInformation`, `platformName`, `osName`,
//! `processorNum`, `exeBits`, `osBits`, `graphicCacheLimit`,
//! `exitOnWindowClose`, `exitOnNoWindowStartup`, `drawThreadNum`,
//! `appDataPath`, `desktopLeft`, `desktopTop`, `desktopWidth`,
//! `desktopHeight`, `touchDevice`.
//!
//! # Composition
//!
//! `getTickCount` reads the attached L2 `engine_api::FrameClock`: the
//! tick count is the engine's frame clock, the value the frame advances and
//! the timer registry is fired against, so the script and the game share one
//! clock.
//!
//! `getKeyState` reads the attached L2 `engine_api::InputState`
//! (TVP virtual-key codes and pad/`VK_PADANY` semantics are the same as the
//! `Key` class); `touchDevice` derives its touch-capability bits from the
//! active contacts in the same L2 state; `clearGraphicCache` clears the
//! attached L2 `engine_api::Scene`'s decoded-image cache and releases every
//! bitmap it no longer references
//! (`engine_api::Scene::clear_decoded_image_cache`,
//! `engine_api::Scene::collect_unused_bitmaps`) — the L2 counterpart of the
//! reference's graphic cache.
//!
//! # Host-facts seam
//!
//! `desktopLeft`/`Top`/`Width`/`Height` are genuine host facts with no L2
//! counterpart. They compose the closure seam installed through
//! [`CompatHost`](crate::CompatHost)
//! ([`set_desktop_rect`](crate::CompatHost::set_desktop_rect)); when the fact
//! is unset the member raises a typed error and never returns a silent
//! default. `appDataPath` is not a host fact: the reference's
//! `TVPGetAppDataPath()` returns `TVPGetAppPath()`
//! (`reference/cpp/core/base/impl/SystemImpl.cpp:366-380`, `:819`), so it
//! reuses the application-path helper alongside `exePath`. `shellExecute` and
//! `system` match the reference's inert values instead of consulting a host
//! seam.
//!
//! # Command-line arguments
//!
//! `getArgument`/`setArgument` mirror the reference's `TVPProgramArguments`:
//! an ordered vector of `name=value` strings matched by prefix, where the
//! matched entry's next character must be `=` or the end of the string. A
//! value-less entry reads back as `"yes"`. The vector lives in
//! [`SystemState`], not a process global.
#![allow(unsafe_code)]

use std::cell::RefCell;
use std::ffi::{c_char, c_void};
use std::path::Path;
use std::rc::Rc;

use api::config::CacheLimit;
use tjs::native_seam::{self, MemberFn, NativeClass};
use tjs::vm::runtime::bridge::{CHandle, retain_host_object};
use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{
    DetachedValue, Engine, RetainedValue, Tjs2Engine, TjsValue, VAL_INTEGER, VAL_NULL, VAL_REAL,
    VAL_STRING, VAL_VOID, Value,
};

use crate::binding;
use crate::collections::Set;
use crate::engine_api::{DecodedImageKey, DecodedImageMode};
use crate::host::host_desktop_rect;
use crate::native_util::{host_ref, services, value_as_string};
use crate::natives::input::vk_pressed;
use crate::natives::visual::{
    COLOR_KEY_NONE, PendingLoad, load_cached_storage_image, resolve_pending_load,
    submit_pending_load,
};
use crate::script::{ScriptOptions, ScriptScope};
use crate::{CompatCtx, CompatError, CompatServices};

// ---------------------------------------------------------------------------
// Per-engine dispatch state (never a process global)
// ---------------------------------------------------------------------------

/// One registered continuous handler: the retained closure plus its
/// **identity** — the `(Object, ObjThis)` pair the reference's
/// `TVPAddContinuousHandler`/`TVPRemoveContinuousHandler` compare with
/// `std::find`.
struct ContinuousHandler {
    value: DetachedValue,
    key: (usize, usize),
}

/// `System` dispatch state, keyed by type inside
/// [`CompatServices::state`](crate::CompatServices::state).
struct SystemState {
    /// Ordered `name=value` command-line arguments.
    arguments: Vec<String>,
    /// Pending `System.exit`/`System.terminate` code, consumed once.
    exit_request: Option<i32>,
    /// `System.title`.
    title: String,
    /// `System.eventDisabled`.
    event_disabled: bool,
    /// `System.exitOnWindowClose`.
    exit_on_window_close: bool,
    /// `System.exitOnNoWindowStartup`.
    exit_on_no_window_startup: bool,
    /// `System.drawThreadNum` (stored for compatibility).
    draw_thread_num: i64,
    /// Frame clock of the last automatic compact, or `None` before the first
    /// check (the reference `LastCompactedTick`,
    /// `reference/cpp/core/environ/impl/SystemControl.cpp:52`).
    last_compacted_ms: Option<u64>,
    /// Frame clock of the last periodic object rehash.
    last_rehashed_ms: u64,
    /// Counter mixed into `createUUID` seeds (keeps the UUID generator
    /// stateless without a process global).
    uuid_counter: u64,
    /// Registered `addContinuousHandler` callbacks. A slot is `None` while
    /// its handler runs or after it was removed.
    continuous: Vec<Option<ContinuousHandler>>,
    /// Identity of the handler currently being delivered, if any.
    current_continuous: Option<(usize, usize)>,
    /// Set when `removeContinuousHandler` targets the running handler.
    remove_current_continuous: bool,
    /// Virtual-key codes already observed by a `getKeyState` query since they
    /// went down (the reference scancode `0x10` "pressed since last query"
    /// bit).
    key_query_seen: Set<u32>,
}

impl Default for SystemState {
    fn default() -> Self {
        Self {
            arguments: Vec::new(),
            exit_request: None,
            title: String::new(),
            event_disabled: false,
            // The reference's `EXIT_ON_WINDOW_CLOSE` defaults to true.
            exit_on_window_close: true,
            // The reference's `TVPTerminateOnNoWindowStartup` defaults to true
            // (`SysInitImpl.cpp:383`).
            exit_on_no_window_startup: true,
            draw_thread_num: 0,
            last_compacted_ms: None,
            last_rehashed_ms: 0,
            uuid_counter: 0,
            continuous: Vec::new(),
            current_continuous: None,
            remove_current_continuous: false,
            key_query_seen: Set::default(),
        }
    }
}

/// Scratch storage for native string results, kept in the per-engine dispatch
/// state so a returned `out.string` stays valid until the C++ trampoline
/// copies it after the callback returns. Owned here rather than in a
/// thread-local so the only process-wide state stays the documented binding.
#[derive(Default)]
struct StringScratch(Vec<u8>);

/// Atomically consume the pending `System.exit`/`System.terminate` request.
///
/// Returns the code recorded by the most recent call and clears it so a
/// request is reported **exactly once**; the host's frame loop polls this and
/// maps it to its own exit path.
///
/// The request is consumed by this call: the next call reports `None` until a
/// script calls `System.exit` or `System.terminate` again.
#[must_use]
pub fn take_exit_request(services: &CompatServices) -> Option<i32> {
    services.state::<SystemState>().exit_request.take()
}

/// Advance every `System.addContinuousHandler` callback once, passing the
/// current tick count (ms) — the reference's `TVPDeliverContinuousEvent`.
///
/// Returns whether any handler remains. A handler that raises a TJS error is
/// removed (as in the reference); a callback may register or remove handlers,
/// and a newly registered handler is delivered in the same pass. The
/// per-engine state borrow is released across each callback so a re-entrant
/// `System` call cannot panic on the `RefCell`.
///
/// # Errors
///
/// Returns [`CompatError::Engine`] when the handler list cannot be read
/// from the dispatch state. A handler that raises is removed and logged, not
/// reported as an error.
pub fn continuous_handler_poll(ctx: &mut CompatCtx) -> Result<bool, CompatError> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let engine = unsafe { ctx.engine() };
    let services = services(ctx);
    let tick = tick_count_ms(services).map_err(CompatError::Engine)?;
    let mut index = 0usize;
    loop {
        // Root the handler for the call, leaving a tombstone in its slot.
        let taken = {
            let mut state = services.state::<SystemState>();
            if index >= state.continuous.len() {
                break;
            }
            state.continuous[index].take()
        };
        if let Some(handler) = taken {
            {
                let mut state = services.state::<SystemState>();
                state.current_continuous = Some(handler.key);
                state.remove_current_continuous = false;
            }
            let callback = engine.call_detached(&handler.value, &[TjsValue::Integer(tick)]);
            if let Err(e) = &callback {
                log::warn!(
                    "System.addContinuousHandler: handler raised an error and was removed: {e}"
                );
            }
            let callback_ok = callback.is_ok();
            let removed = {
                let mut state = services.state::<SystemState>();
                state.current_continuous = None;
                std::mem::replace(&mut state.remove_current_continuous, false)
            };
            if callback_ok && !removed {
                let mut state = services.state::<SystemState>();
                if index < state.continuous.len() && state.continuous[index].is_none() {
                    state.continuous[index] = Some(handler);
                } else {
                    // The slot was consumed/moved: keep the handler alive at
                    // the end rather than losing it.
                    state.continuous.push(Some(handler));
                }
            }
        }
        index += 1;
    }
    let mut state = services.state::<SystemState>();
    state.continuous.retain(|slot| slot.is_some());
    Ok(!state.continuous.is_empty())
}

/// The idle interval after which the frame body runs the TJS collector.
///
/// The reference `SystemWatchTimerTimer` delivers `TVP_COMPACT_LEVEL_IDLE`
/// once the frame clock is more than 4000 ms past the last compact
/// (`reference/cpp/core/environ/impl/SystemControl.cpp:174-179`), and that
/// callback runs `tTJS::DoGarbageCollection`
/// (`reference/cpp/core/base/ScriptMgnIntf.cpp:377-386`).
const COMPACT_INTERVAL_MS: u64 = 4000;

/// The interval after which the frame body requests a TJS object rehash.
///
/// The call only bumps the rebuild magic; an object rebuilds its member table
/// on its next property access. The frame body starts from zero, so the first
/// due tick is the one after the interval.
const REHASH_INTERVAL_MS: u64 = 1500;

/// Whether the periodic rehash is due at `tick`, recording it when it is.
///
/// The check is strict: a tick exactly one interval past the last one is not
/// due, matching the frame body's `tick > last + interval` rule.
fn rehash_due(state: &mut SystemState, tick: u64) -> bool {
    if tick <= state.last_rehashed_ms.saturating_add(REHASH_INTERVAL_MS) {
        return false;
    }
    state.last_rehashed_ms = tick;
    true
}

/// Record the periodic rehash interval on the frame clock.
///
/// The member map grows itself when an insertion fills it, so the poll has
/// no rebuild to request: it only reports whether the interval elapsed.
/// Returns whether the interval elapsed this frame.
///
/// # Errors
///
/// Returns [`CompatError::Engine`] when the host attached no frame clock: the
/// interval is measured against the engine's clock, and a rehash paced by no
/// clock would fire at no defined rate.
pub fn rehash_poll(ctx: &mut CompatCtx) -> Result<bool, CompatError> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    let tick = frame_clock_ms(services)?;
    let due = {
        let mut state = services.state::<SystemState>();
        rehash_due(&mut state, tick)
    };
    Ok(due)
}

/// The engine frame clock's millisecond value.
///
/// The housekeeping intervals are paced by the engine's clock, the same time
/// base the script's tick count reads.
///
/// # Errors
///
/// Returns [`CompatError::Engine`] when the host attached no frame clock.
pub(crate) fn frame_clock_ms(services: &CompatServices) -> Result<u64, CompatError> {
    let Some(clock) = services.clock() else {
        return Err(CompatError::Engine(
            "the frame clock is not attached".into(),
        ));
    };
    // SAFETY: `attach_clock` guarantees the pointer stays valid.
    Ok(unsafe { &*clock }.now_ms())
}

/// The engine frame clock's millisecond value, with its fractional part.
///
/// # Errors
///
/// Returns [`CompatError::Engine`] when the host attached no frame clock.
pub(crate) fn frame_clock_f64(services: &CompatServices) -> Result<f64, CompatError> {
    let Some(clock) = services.clock() else {
        return Err(CompatError::Engine(
            "the frame clock is not attached".into(),
        ));
    };
    // SAFETY: `attach_clock` guarantees the pointer stays valid.
    Ok(unsafe { &*clock }.now_f64())
}

/// Run the TJS collector when the idle interval has elapsed.
///
/// This is the automatic half of `System.doCompact`: the reference's idle
/// check (`SystemControl.cpp:174-179`) is not driven from a script, and
/// without it a long run never compacts the VM at all. Returns whether the
/// collector ran this frame. On the first call the interval starts, matching
/// the reference's `LastCompactedTick = 0` initial state, so the first pass is
/// one interval after the frame clock's zero.
///
/// The collector compacts the variant stack and the string heap. The
/// vendored VM leaves `TJSVariantArrayStackCompactNow` empty, so
/// `tTJS::DoGarbageCollection` is paired with an explicit stack compact on
/// the FFI side (see `tjs2_do_gc`).
///
/// # Errors
///
/// Returns [`CompatError::Engine`] when the host attached no frame clock: the
/// interval is measured against the engine's clock.
pub fn compact_poll(ctx: &mut CompatCtx) -> Result<bool, CompatError> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let engine = unsafe { ctx.engine() };
    // SAFETY: see above.
    let services = unsafe { ctx.services() };
    let tick = frame_clock_ms(services)?;
    let due = {
        let mut state = services.state::<SystemState>();
        match state.last_compacted_ms {
            Some(last) if tick.saturating_sub(last) <= COMPACT_INTERVAL_MS => false,
            Some(_) => {
                state.last_compacted_ms = Some(tick);
                true
            }
            None => {
                state.last_compacted_ms = Some(tick);
                false
            }
        }
    };
    if !due {
        return Ok(false);
    }
    if let Err(error) = engine.do_gc() {
        log::warn!("idle compact: TJS garbage collection failed: {error}");
    }
    Ok(true)
}

// ---------------------------------------------------------------------------
// Marshalling helpers
// ---------------------------------------------------------------------------

/// Whether `System.eventDisabled` currently suppresses immediate events
/// (reference `TVPGetSystemEventDisabledState`, `EventImpl.cpp:100-102`).
/// `TVPPostEvent` drops immediate events while it is set
/// (`EventIntf.cpp:210-224`).
pub(crate) fn system_events_disabled(services: &CompatServices) -> bool {
    services.state::<SystemState>().event_disabled
}

/// Resolve the installed engine → context binding for a native callback.
///
/// `None` means the binding is not installed; callers turn that into a typed
/// callback error.
pub(crate) fn resolve(engine: *mut c_void) -> Option<EngineBinding> {
    binding::resolve(engine as *mut Engine).map(EngineBinding)
}

/// Thin wrapper so the rest of the file can name the resolved binding without
/// depending on the (private) `binding` module path in every signature.
pub(crate) struct EngineBinding(crate::binding::Resolved);

impl EngineBinding {
    /// A registration/dispatch context for the bound VM.
    pub(crate) fn ctx(&self) -> CompatCtx {
        self.0.ctx()
    }

    /// The host engine.
    pub(crate) fn engine(&self) -> &'static tjs::Tjs2Engine {
        self.0.engine()
    }
}

/// TJS `operator bool` coercion (`tjs2/tjsVariant.h:913-935`): integers and
/// reals are non-zero, strings are `AsInteger() != 0` (so `"0"` and
/// non-numeric text are *false*, unlike a non-empty check), void is false,
/// `null` — a `tvtObject` with a null pointer (`tjs2_abi.cpp:525-527`) — is
/// false, and any other object is `Object != nullptr`, i.e. true.
pub(crate) fn value_as_bool(v: &Value) -> bool {
    match v.ty {
        VAL_INTEGER => v.integer != 0,
        VAL_REAL => v.real != 0.0,
        VAL_STRING => tjs_string_to_integer(&value_as_string(v)) != 0,
        VAL_VOID | VAL_NULL => false,
        _ => true,
    }
}

/// TJS `AsInteger` coercion (`tjs2/tjsVariant.h:862-877`).
///
/// Objects (including `null` and arrays) raise a conversion error in the
/// reference — use [`try_value_as_i64`] where that error must surface. The
/// loose form keeps returning `0` for them so call sites that only ever see
/// script scalars stay unchanged.
pub(crate) fn value_as_i64(v: &Value) -> i64 {
    match v.ty {
        VAL_INTEGER => v.integer,
        VAL_REAL => v.real as i64,
        VAL_STRING => tjs_string_to_integer(&value_as_string(v)),
        _ => 0,
    }
}

// `tjs_string_to_integer` lives in the standalone `tjsnum` module so the
// KAG attribute walk can include it without the rest of `system`.
pub(crate) use crate::natives::tjsnum::tjs_string_to_integer;

/// The reference `TJSStringToReal` (`tjs2/tjsVariant.cpp:309-313`): the same
/// lexer number grammar as [`tjs_string_to_integer`], but a decimal token with
/// a point or exponent keeps its fractional value (`"12.5abc"` is `12.5`);
/// every other form converts through its integer value, exactly as the
/// reference's `AsReal()` does for an integer variant. Anything unparsable
/// yields `0.0`; trailing garbage is ignored.
pub(crate) fn tjs_string_to_real(s: &str) -> f64 {
    let bytes = s.as_bytes();
    let mut pos = 0usize;
    let mut negative = false;
    if pos < bytes.len() && (bytes[pos] == b'+' || bytes[pos] == b'-') {
        negative = bytes[pos] == b'-';
        pos += 1;
        while pos < bytes.len() && bytes[pos] == b' ' {
            pos += 1;
        }
    }
    let rest = &s[pos..];
    let apply_sign = |value: f64| if negative { -value } else { value };
    let word_follows = |after: &str| {
        after
            .chars()
            .next()
            .is_some_and(|c| c.is_alphabetic() || c == '_')
    };
    for (keyword, value) in [
        ("true", 1.0f64),
        ("false", 0.0f64),
        ("NaN", f64::NAN),
        ("Infinity", f64::INFINITY),
    ] {
        if let Some(after) = rest.strip_prefix(keyword)
            && !word_follows(after)
        {
            return apply_sign(value);
        }
    }
    let digits = rest.as_bytes();
    if digits.len() >= 2 && digits[0] == b'0' && (digits[1] == b'x' || digits[1] == b'X') {
        return apply_sign(crate::natives::tjsnum::parse_radix(&rest[2..], 16) as f64);
    }
    if digits.len() >= 2 && digits[0] == b'0' && (digits[1] == b'b' || digits[1] == b'B') {
        return apply_sign(crate::natives::tjsnum::parse_radix(&rest[2..], 2) as f64);
    }
    if digits.first() == Some(&b'0') && digits.len() > 1 {
        match digits[1] {
            b'.' | b'e' | b'E' => {}
            b'p' | b'P' => return 0.0,
            _ => return apply_sign(crate::natives::tjsnum::parse_radix(rest, 8) as f64),
        }
    }
    apply_sign(parse_decimal_real(rest))
}

/// Parse a leading decimal number token as a real (`TJSExtractNumber` +
/// `TJSParseDecimalReal`, `tjsLex.cpp:447-509`): digits with at most one `.`
/// and one `e`/`E` exponent. A token without a point or exponent keeps the
/// reference's wrapping integer value; an unparsable prefix is `0.0`.
fn parse_decimal_real(s: &str) -> f64 {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut seen_point = false;
    let mut seen_exp = false;
    let mut end = 0usize;
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_ascii_digit() {
            i += 1;
            end = i;
        } else if c == b'.' && !seen_point && !seen_exp {
            seen_point = true;
            i += 1;
        } else if (c == b'e' || c == b'E') && !seen_exp {
            seen_exp = true;
            i += 1;
            while i < bytes.len() && bytes[i] == b' ' {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
                i += 1;
            }
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
                end = i;
            }
        } else {
            break;
        }
    }
    if end == 0 {
        return 0.0;
    }
    let token = &s[..end];
    if seen_point || seen_exp {
        token
            .parse::<f64>()
            .or_else(|_| match token.find(['e', 'E']) {
                Some(exp) if exp > 0 => token[..exp].parse::<f64>().map_err(|_| ()),
                _ => Err(()),
            })
            .unwrap_or(0.0)
    } else {
        token
            .bytes()
            .filter(u8::is_ascii_digit)
            .fold(0i64, |value, digit| {
                value.wrapping_mul(10).wrapping_add(i64::from(digit - b'0'))
            }) as f64
    }
}

/// Write a string result into a native callback's out slot.
///
/// The bytes live in [`StringScratch`] inside the per-engine services, so the
/// pointer stays valid after this returns until the C++ trampoline copies it.
pub(crate) fn set_string_out(ctx: &CompatCtx, out: *mut Value, s: &str) {
    if out.is_null() {
        return;
    }
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    let mut scratch = services.state::<StringScratch>();
    scratch.0.clear();
    scratch.0.extend_from_slice(s.as_bytes());
    scratch.0.push(0);
    // SAFETY: the trampoline passes a valid out slot for the call.
    unsafe {
        (*out).ty = VAL_STRING;
        (*out).integer = 0;
        (*out).real = 0.0;
        (*out).string = scratch.0.as_ptr() as *const c_char;
        (*out).array = std::ptr::null();
        (*out).array_count = 0;
        (*out).retained = 0;
    }
}

/// The script's tick count in milliseconds: the clock source, read now.
///
/// The tick count and the frame clock are one base read at two moments: the
/// frame clock is the source sampled at each frame boundary, and this is the
/// source sampled when the script asks. A host that attached a source which
/// measures real time therefore hands the script a clock that moves inside a
/// frame — a script that waits on the tick count makes progress even though no
/// frame is running, and a frame that takes a second does not hide that second
/// from the script.
///
/// The reading is never behind the frame clock: a source whose origin is later
/// than the frame's (or a source that injected a fixed frame time) cannot report
/// a time the frame has already passed, so the later of the two is the tick
/// count.
///
/// # Errors
///
/// Returns the message for a host that attached no clock: a tick count without
/// a frame clock would be a time the game never reached.
fn tick_count_ms(services: &CompatServices) -> Result<i64, String> {
    let Some(clock) = services.clock() else {
        return Err("System.getTickCount: clock is not attached".to_owned());
    };
    // SAFETY: `attach_clock` guarantees the pointer stays valid.
    let frame_ms = unsafe { &*clock }.now_f64();
    let now_ms = match services.frame_time() {
        // SAFETY: `attach_frame_time` guarantees the pointer stays valid, and
        // it is the same source the engine paces the frames from.
        Some(source) => unsafe { &*source }.now_ms().max(frame_ms),
        // No source: the frame clock is the whole time this host has.
        None => frame_ms,
    };
    // A negative reading counts as zero; the clock never runs backwards.
    i64::try_from(now_ms.max(0.0) as u64)
        .map_err(|_| "System.getTickCount: the clock is out of tick range".to_owned())
}

// ---------------------------------------------------------------------------
// Command-line arguments
// ---------------------------------------------------------------------------

/// Reference-prefix lookup: `name` matches an entry whose next character after
/// the prefix is `=` (value) or end-of-string (`"yes"`).
pub(crate) fn get_command_line(services: &CompatServices, name: &str) -> Option<String> {
    let state = services.state::<SystemState>();
    for entry in state.arguments.iter() {
        if let Some(rest) = entry.strip_prefix(name) {
            if rest.is_empty() {
                return Some("yes".to_string());
            }
            if let Some(value) = rest.strip_prefix('=') {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// Reference `TVPSetCommandLine`: rewrite the first prefix-matching entry to
/// `name=value`, or insert a new entry at the front when none matches.
fn set_command_line(services: &CompatServices, name: &str, value: &str) {
    let mut state = services.state::<SystemState>();
    let new_entry = format!("{name}={value}");
    for entry in state.arguments.iter_mut() {
        if let Some(rest) = entry.strip_prefix(name)
            && (rest.is_empty() || rest.starts_with('='))
        {
            *entry = new_entry;
            return;
        }
    }
    state.arguments.insert(0, new_entry);
}

// ---------------------------------------------------------------------------
// L2 service helpers (Storage / Scene)
// ---------------------------------------------------------------------------

/// The project directory of the attached L2 storage, if any.
///
/// The project directory is the root of the storage's disk namespace and the
/// application path the script-visible system paths report, so it is the
/// folder the project archive lives in — not necessarily the launch
/// directory.
fn project_dir(ctx: &CompatCtx) -> Option<std::path::PathBuf> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine, and the
    // host keeps the attached storage alive for the binding's lifetime.
    let ptr = unsafe { ctx.services() }.storage()?;
    Some(host_ref(ptr).app_dir().to_path_buf())
}

/// The reference storage-name form of a native host path:
/// `TVPNormalizeStorageName` prepends the local media and domain `file://.` to
/// an absolute path (`TVPPreNormalizeStorageName`,
/// `reference/cpp/core/base/impl/StorageImpl.cpp:422-467`) and the file media
/// lowercases the domain and path and unifies `\` to `/`
/// (`tTVPFileMedia::NormalizeDomainName`/`NormalizePathName`,
/// `reference/cpp/core/base/impl/StorageImpl.cpp:95-117`, applied at
/// `reference/cpp/core/base/StorageIntf.cpp:362-369`). A non-absolute path is
/// returned as-is.
fn normalize_host_path(path: &Path) -> String {
    let native = path.to_string_lossy().replace('\\', "/");
    if native.starts_with('/') {
        format!("file://.{}", native.to_ascii_lowercase())
    } else {
        native
    }
}

/// The reference application-path form: normalized and carrying the trailing
/// `/` the reference's `TVPExtractStoragePath` keeps
/// (`reference/cpp/core/base/StorageIntf.cpp:837-859`).
fn normalized_app_path(path: &Path) -> String {
    let normalized = normalize_host_path(path);
    if normalized.ends_with('/') {
        normalized
    } else {
        format!("{normalized}/")
    }
}

/// The logical screen size: the first window's primary-layer rect, or its
/// client size while it has no primary layer, or `(0, 0)` when no window
/// exists yet (the reference's unset default).
fn screen_size(ctx: &CompatCtx) -> (u32, u32) {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine, and the
    // host keeps the attached scene alive for the binding's lifetime.
    let Some(ptr) = (unsafe { ctx.services() }).scene() else {
        return (0, 0);
    };
    let scene = host_ref(ptr);
    let Some(window) = scene.windows.first() else {
        return (0, 0);
    };
    window
        .primary_layer
        .and_then(|primary| scene.layer(primary))
        .map_or(window.inner_size, |layer| (layer.rect.w, layer.rect.h))
}

// ---------------------------------------------------------------------------
// System methods
// ---------------------------------------------------------------------------

fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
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

fn string_variant(text: impl Into<String>) -> Variant {
    Variant::String(TjsString::from(text.into()))
}

fn retained_to_variant(host: &Tjs2Engine, value: RetainedValue) -> Result<Variant, ObjectError> {
    match value {
        RetainedValue::Value(TjsValue::Void) => Ok(Variant::Void),
        RetainedValue::Value(TjsValue::Integer(i)) => Ok(Variant::Integer(i)),
        RetainedValue::Value(TjsValue::Real(r)) => Ok(Variant::Real(r)),
        RetainedValue::Value(TjsValue::String(s)) => Ok(Variant::String(TjsString::from(s))),
        RetainedValue::Value(TjsValue::Octet(bytes)) => {
            Ok(Variant::Octet(tjs::vm::runtime::octet::Octet::from(bytes)))
        }
        RetainedValue::Value(TjsValue::Object | TjsValue::Retained(_)) => Ok(Variant::Void),
        RetainedValue::Object(dv) => {
            let handle = CHandle::new(Rc::new(host.share()), dv)?;
            Ok(Variant::Object(Closure::bound(Rc::new(handle))))
        }
    }
}

fn object_identity(object: &Rc<dyn Dispatch>) -> usize {
    match object.engine_id() {
        Some(id) => id.as_ptr() as usize,
        None => match object.object_id() {
            Some(id) => id as usize,
            None => 0,
        },
    }
}

/// `System.inform(text [, caption [, buttons]])`
///
/// The reference shows a modal message box and returns the clicked button's
/// index (or clears the result when no `buttons` argument is given,
/// `SystemImpl.cpp:570-620`). krkr-rs has no GUI, so the text is logged at
/// `info!` and the left/first button is emulated unless the button set is one
/// the reference dialog cannot render.
fn native_inform(_engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error("System.inform requires 1 argument"));
    };
    let text = variant_string(first);
    let caption = match arguments.get(1) {
        Some(value) if !matches!(value, Variant::Void) => variant_string(value),
        _ => "Information".to_string(),
    };
    log::info!("System.inform [{caption}]: {text}");
    if let Some(buttons) = arguments.get(2)
        && !matches!(buttons, Variant::Void)
    {
        let count = inform_button_count(buttons)
            .map_err(|error| engine_error(format!("System.inform: {error}")))?;
        // The reference's GTK dialog returns 0 for one or two buttons (the
        // first is "OK"/"Yes") and -1 when the button set has no dialog
        // (`environ/linux/Platform.cpp:140-183`).
        Ok(Variant::Integer(if (1..=2).contains(&count) {
            0
        } else {
            -1
        }))
    } else {
        Ok(Variant::Void)
    }
}

/// The button count of `System.inform`'s third argument: an array's `count`,
/// or the literal integer button count. A non-numeric object has no buttons.
fn inform_button_count(value: &Variant) -> Result<i64, String> {
    if let Variant::Object(closure) = value
        && let Some(object) = closure.object()
    {
        return match object.prop_get(
            &TjsString::from("count"),
            tjs::vm::runtime::object::MemberFlags::default(),
            Some(object.as_ref()),
        ) {
            Ok(Variant::Integer(count)) => Ok(count),
            Ok(Variant::Real(count)) => Ok(count as i64),
            Ok(_) => Ok(0),
            Err(error) => Err(error.to_string()),
        };
    }
    value.to_integer().map_err(|error| error.to_string())
}

/// `System.getTickCount()` → the frame clock's tick count in milliseconds.
fn native_get_tick_count(
    engine: *mut c_void,
    _arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.getTickCount: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    let tick = tick_count_ms(services).map_err(engine_error)?;
    Ok(Variant::Integer(tick))
}

/// `System.getArgument(name)`
///
/// Returns the stored value, or void when the name is missing. Extra
/// arguments are ignored; there is no default parameter.
fn native_get_argument(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error("System.getArgument requires 1 argument"));
    };
    let name = variant_string(first);
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.getArgument: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    // The reference `getArgument` takes **one** argument and clears the
    // result on a miss (`SystemImpl.cpp:709-726`) — there is no default
    // parameter; any second argument is ignored.
    match get_command_line(unsafe { ctx.services() }, &name) {
        Some(value) => Ok(string_variant(value)),
        None => Ok(Variant::Void),
    }
}

/// `System.setArgument(name, value)`
fn native_set_argument(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    if arguments.len() < 2 {
        return Err(engine_error("System.setArgument requires 2 arguments"));
    }
    let name = variant_string(&arguments[0]);
    let value = variant_string(&arguments[1]);
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.setArgument: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    set_command_line(unsafe { ctx.services() }, &name, &value);
    Ok(Variant::Void)
}

/// `System.createAppLock(lockname)` → bool
///
/// A single-process emulator always wins the lock; returns true.
fn native_create_app_lock(
    _engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.is_empty() {
        return Err(engine_error("System.createAppLock requires 1 argument"));
    }
    Ok(Variant::Integer(1))
}

/// Record the exit request shared by `System.exit`/`System.terminate`.
fn record_exit(engine: *mut c_void, arguments: &[Variant]) -> Result<(), String> {
    let code = if let Some(first) = arguments.first() {
        // `numparams > 0 ? param[0]->AsInteger() : 0` (`SystemIntf.cpp:111`,
        // `123`) — the strict conversion raises on objects.
        first.to_integer().map_err(|error| error.to_string())?
    } else {
        0
    };
    let Some(resolved) = resolve(engine) else {
        return Err("compat context is not bound".to_string());
    };
    let ctx = resolved.ctx();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    unsafe { ctx.services() }
        .state::<SystemState>()
        .exit_request = Some(code as i32);
    Ok(())
}

/// `System.exit(code)` — record the exit code for the host to consume.
fn native_exit(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    record_exit(engine, arguments).map_err(|e| engine_error(format!("System.exit: {e}")))?;
    log::info!("System.exit: emulator termination requested");
    Ok(Variant::Void)
}

/// `System.terminate([code])` — record the exit code for the host to consume.
fn native_terminate(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    record_exit(engine, arguments).map_err(|e| engine_error(format!("System.terminate: {e}")))?;
    log::info!("System.terminate: emulator termination requested");
    Ok(Variant::Void)
}

/// `System.dumpHeap()` → void (a no-op in the reference too).
fn native_dump_heap(_engine: *mut c_void, _arguments: &[Variant]) -> Result<Variant, ObjectError> {
    Ok(Variant::Void)
}

/// `System.nullpo()` → void
///
/// The reference deliberately crashes; krkr-rs logs an error and continues.
fn native_nullpo(_engine: *mut c_void, _arguments: &[Variant]) -> Result<Variant, ObjectError> {
    log::error!(
        "System.nullpo() called: the reference implementation crashes the process; \
         krkr-rs logs instead and continues"
    );
    Ok(Variant::Void)
}

/// `System.showVersion()` → void
fn native_show_version(
    _engine: *mut c_void,
    _arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    log::info!("KiriKiri (krkr-rs) {}", env!("CARGO_PKG_VERSION"));
    Ok(Variant::Void)
}

/// `System.inputString(caption, prompt, initial)` → string
///
/// The reference shows a modal input box; the headless path logs the prompt
/// and returns the initial value (the "OK" path). Requires three arguments.
fn native_input_string(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    if arguments.len() < 3 {
        return Err(engine_error("System.inputString requires 3 arguments"));
    }
    let caption = variant_string(&arguments[0]);
    let prompt = variant_string(&arguments[1]);
    let initial = variant_string(&arguments[2]);
    let Some(_resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.inputString: compat context is not bound",
        ));
    };
    log::info!("System.inputString [{caption}]: {prompt} (returning initial value)");
    Ok(string_variant(initial))
}

/// `System.toActualColor(color)` → int
fn native_to_actual_color(
    _engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error("System.toActualColor requires 1 argument"));
    };
    let color = variant_i64(first) as u32;
    Ok(Variant::Integer(i64::from(to_actual_color(color))))
}

/// `System.createUUID()` → string (RFC-4122 v4)
fn native_create_uuid(engine: *mut c_void, _arguments: &[Variant]) -> Result<Variant, ObjectError> {
    // The reference `createUUID` body has no `numparams` check
    // (`SystemIntf.cpp:259-286`) — extra arguments are ignored.
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.createUUID: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    let uuid = {
        let mut state = services(&ctx).state::<SystemState>();
        make_uuid(&mut state)
    };
    Ok(string_variant(uuid))
}

/// `System.assignMessage(id, message)` → bool
///
/// Replaces the text of the registered TJS message `id` and returns whether a
/// message by that name exists (reference `SystemIntf.cpp:288-304`,
/// `TJS::TJSAssignMessage`). The VM's message registry is the override map.
fn native_assign_message(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.len() < 2 {
        return Err(engine_error("System.assignMessage requires 2 arguments"));
    }
    let id = variant_string(&arguments[0]);
    let message = variant_string(&arguments[1]);
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.assignMessage: compat context is not bound",
        ));
    };
    let assigned = resolved
        .engine()
        .assign_message(&id, &message)
        .map_err(|error| engine_error(format!("System.assignMessage: {error}")))?;
    Ok(Variant::Integer(i64::from(assigned)))
}

/// `System.touchImages(storages[, limit[, timeout]])` → void
///
/// Pre-loads the named graphics into the graphic cache. The list is walked by
/// index, every name the cache does not hold yet is queued for a load, and
/// the names the cache holds are touched, so that the earlier ones keep their
/// priority in the cache order.
///
/// The graphic cache is the scene's decoded-image cache and the queued loads
/// run on the decode pool. The call does **not** wait for them: the scene
/// holds the decodes, the frame boundary takes their pixels into the cache
/// when they land, and the script continues while the images are still
/// decoding. A later load of an image whose preload is still running shares
/// that decode instead of decoding the same bytes a second time.
///
/// The `limit` is the number of bytes that must stay free in the cache: a
/// negative limit that leaves no room ends the call without loading
/// anything, and every other limit is not consulted. The `timeout` is
/// converted but never consulted: the pre-load never waits.
fn native_touch_images(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error("System.touchImages requires 1 argument"));
    };
    // The list must be an object: the walk reads its members by index, and a
    // non-object raises the conversion error.
    let Variant::Object(closure) = first else {
        return Err(engine_error(
            "System.touchImages: the first argument must be an array",
        ));
    };
    let Some(list) = closure.object() else {
        return Err(engine_error(
            "System.touchImages: the first argument must be an array",
        ));
    };
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.touchImages: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    // The list is walked before the optional arguments are converted.
    let names = collect_storage_names(list)
        .map_err(|error| engine_error(format!("System.touchImages: {error}")))?;
    let mut limit = 0i64;
    for (index, name) in [(1, "limit"), (2, "timeout")] {
        if let Some(value) = arguments.get(index)
            && !matches!(value, Variant::Void)
        {
            // The optional arguments convert with the strict integer
            // conversion, which raises on objects.
            let number = value
                .to_integer()
                .map_err(|error| engine_error(format!("System.touchImages {name}: {error}")))?;
            // Only the limit is consulted: the timeout is converted
            // but never used, because the pre-load never waits for
            // the decodes it queues.
            if index == 1 {
                limit = number;
            }
        }
    }
    touch_images(&ctx, &names, limit)
        .map_err(|error| engine_error(format!("System.touchImages: {error}")))?;
    Ok(Variant::Void)
}

/// The name an object element of the list takes.
///
/// An object element converts to a pointer string, which names no storage:
/// the load of that name fails and the preload carries on.
const OBJECT_ELEMENT_NAME: &str = "(object)";

/// The storage names the list holds.
///
/// The list is walked by index: the walk ends at the first element that is
/// void and at the first member the list does not hold. Every element is
/// converted to a string; an octet element raises the conversion error.
fn collect_storage_names(list: &Rc<dyn Dispatch>) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    let mut index = 0usize;
    loop {
        let member = TjsString::from(index.to_string());
        let element = match list.prop_get(
            &member,
            tjs::vm::runtime::object::MemberFlags::default(),
            Some(list.as_ref()),
        ) {
            Ok(element) => element,
            Err(error) => {
                // A member the list does not hold ends the walk.
                log::debug!("System.touchImages: the list ends at index {index}: {error}");
                break;
            }
        };
        match element {
            Variant::Void => break,
            Variant::String(text) => names.push(text.to_string()),
            Variant::Integer(number) => names.push(number.to_string()),
            Variant::Real(number) => names.push(number.to_string()),
            Variant::Octet(_) => {
                return Err(format!("the storage name at index {index} is an octet"));
            }
            Variant::Object(_) => {
                // An object element becomes a name that names no storage.
                names.push(OBJECT_ELEMENT_NAME.to_string());
            }
        }
        index += 1;
    }
    Ok(names)
}

/// Pre-loads the named graphics into the scene's decoded-image cache.
///
/// The names are resolved and their decodes are queued on the decode pool,
/// and the call returns without waiting for them: the scene holds the
/// decodes and the frame boundary takes their pixels into the cache when
/// they land. A later load of an image whose preload is still running
/// shares that decode instead of decoding the same bytes a second time.
///
/// The `limit` is the number of bytes that must stay free in the cache: a
/// negative limit that leaves no room ends the call without loading
/// anything, and every other limit is not consulted.
fn touch_images(ctx: &CompatCtx, names: &[String], limit: i64) -> Result<(), String> {
    // The graphic cache the preload fills is the scene's decoded-image
    // cache; a disabled cache leaves the call with nothing to do. A host
    // that attached no scene has no cache and no layer to draw on, so the
    // preload has nowhere to put the images and returns without loading
    // anything.
    let cache_limit = {
        let Some(scene_ptr) = scene_ptr(ctx).ok() else {
            return Ok(());
        };
        // SAFETY: the host keeps the attached scene alive for the binding's
        // lifetime and the VM is single-threaded.
        let scene = unsafe { &mut *scene_ptr };
        match scene.decoded_image_cache_limit() {
            CacheLimit::Disabled => return Ok(()),
            CacheLimit::Unlimited => u64::MAX,
            CacheLimit::Bytes(bytes) => bytes.get(),
        }
    };
    // A negative limit is the number of bytes that must stay free: a
    // negative limit that leaves no room ends the call without loading
    // anything. Every other limit is not consulted: the pre-load spends no
    // byte budget of its own.
    if limit < 0 && limit.unsigned_abs() >= cache_limit {
        return Ok(());
    }
    // The names are queued one after the other, and the call returns without
    // waiting for the decodes: the scene holds them until the frame boundary
    // takes their pixels into the cache.
    let mut keys: Vec<DecodedImageKey> = Vec::new();
    let mut queued: Set<DecodedImageKey> = Set::default();
    // The resolution comes first for the whole list, so the storage schedules
    // every read before the first one is waited for: the reads of the burst
    // then run concurrently on the storage's read pool.
    let mut loads: Vec<(String, DecodedImageKey, Option<PendingLoad>)> = Vec::new();
    for name in names {
        let key = DecodedImageKey::new(name, COLOR_KEY_NONE, DecodedImageMode::Full, 0, 0);
        keys.push(key.clone());
        // A name the cache holds is touched, not loaded again.
        let cached = {
            // SAFETY: the host keeps the attached scene alive for the
            // binding's lifetime and the VM is single-threaded.
            let scene = unsafe { &mut *scene_ptr(ctx)? };
            scene.touch_decoded_image(&key)
        };
        if cached {
            continue;
        }
        // A name the burst already holds is loaded once.
        if !queued.insert(key.clone()) {
            continue;
        }
        // The resolution: the entry is looked up and its read is scheduled.
        // A name that resolves to nothing fails the load, and the preload
        // carries on.
        let load = match resolve_pending_load(ctx, name, COLOR_KEY_NONE, DecodedImageMode::Full) {
            Ok(load) => load,
            Err(error) => {
                log::warn!("System.touchImages: {name}: {}", error.message());
                continue;
            }
        };
        loads.push((name.clone(), key, load));
    }
    // The decodes are queued on the pool and the scene holds them: the frame
    // boundary takes their pixels into the decoded-image cache when they
    // land. The call does not wait for them.
    for (name, key, load) in loads {
        let submitted = match load {
            Some(load) => submit_pending_load(ctx, load, COLOR_KEY_NONE, DecodedImageMode::Full),
            // No pool: the image is decoded on this thread.
            None => Ok(None),
        };
        match submitted {
            Ok(Some((width, height, pending))) => {
                // SAFETY: the host keeps the attached scene alive for the
                // binding's lifetime and the VM is single-threaded.
                let scene = unsafe { &mut *scene_ptr(ctx)? };
                scene.add_preload_decode(key, width, height, pending);
            }
            Ok(None) => {
                // No pool, or the pool refused the job: the image is decoded
                // on this thread, and the cache keeps it.
                match load_cached_storage_image(ctx, &name, COLOR_KEY_NONE, DecodedImageMode::Full)
                {
                    Ok(_) => {}
                    Err(error) => log::warn!("System.touchImages: {name}: {}", error.message()),
                }
            }
            Err(error) => {
                // A name that resolves to nothing, or an image the codec does
                // not recognise: the load fails and the preload carries on.
                log::warn!("System.touchImages: {name}: {}", error.message());
            }
        }
    }
    // The cache order: the earlier names keep their priority, so the entries
    // are touched from the last to the first.
    for key in keys.iter().rev() {
        // SAFETY: the host keeps the attached scene alive for the binding's
        // lifetime and the VM is single-threaded.
        let scene = unsafe { &mut *scene_ptr(ctx)? };
        scene.touch_decoded_image(key);
    }
    Ok(())
}

/// The scene the preload fills, or the error that no scene is attached.
fn scene_ptr(ctx: &CompatCtx) -> Result<*mut crate::engine_api::Scene, String> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine, so its
    // service pointer is valid for `scene_ptr`.
    let services = unsafe { ctx.services() };
    services
        .scene()
        .ok_or_else(|| "no scene is attached".to_string())
}

/// `System.doCompact([level])` → void
///
/// The reference defaults `level` to `TVP_COMPACT_LEVEL_MAX` (100) and runs
/// the TJS garbage collector from `clIdle` (5) up; a level at or above
/// `TVP_COMPACT_LEVEL_MINIMIZE` (15) also clears the graphic cache
/// (`reference/cpp/core/visual/GraphicsLoaderIntf.cpp:1463-1470`).
fn native_do_compact(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let level = match arguments.first() {
        // `if(numparams >= 1 && param[0]->Type() != tvtVoid) level =
        // (tjs_int)*param[0]` (`SystemIntf.cpp:306-311`): absent/void keeps
        // `TVP_COMPACT_LEVEL_MAX` (100), the strict conversion raises on
        // objects.
        Some(value) if !matches!(value, Variant::Void) => value
            .to_integer()
            .map_err(|error| engine_error(error.to_string()))?,
        _ => 100,
    };
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.doCompact: compat context is not bound",
        ));
    };
    if level >= 5
        && let Err(e) = resolved.engine().do_gc()
    {
        log::warn!("System.doCompact: TJS garbage collection failed: {e}");
    }
    if level >= 15 {
        // The reference's `tTVPClearGraphicCacheCallback::OnCompact` clears the
        // graphic cache at or above `TVP_COMPACT_LEVEL_MINIMIZE`
        // (`reference/cpp/core/visual/GraphicsLoaderIntf.cpp:1463-1470`).
        let ctx = resolved.ctx();
        // SAFETY: `ctx` borrows the live engine state resolved above; the
        // services handle is valid for `ctx`'s lifetime.
        let services = unsafe { ctx.services() };
        clear_graphic_cache(services);
    }
    Ok(Variant::Void)
}

/// `System.readRegValue(key)` → value
///
/// The reference's active (non-Windows) path loads a `RegisterData.tjs`
/// expression and walks it by the `/`- or `\`-separated key. The port resolves
/// `RegisterData.tjs` through the attached L2 storage and evaluates the walk
/// in-script, so a miss yields void.
fn native_read_reg_value(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error("System.readRegValue requires 1 argument"));
    };
    let key = variant_string(first);
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.readRegValue: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    match read_register_value(&ctx, &key) {
        Ok(Some(value)) => retained_to_variant(resolved.engine(), value),
        Ok(None) => Ok(Variant::Void),
        Err(e) => Err(engine_error(format!("System.readRegValue: {e}"))),
    }
}

/// `System.addContinuousHandler(fn)` — register a per-frame callback.
fn native_add_continuous_handler(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error(
            "System.addContinuousHandler requires 1 argument",
        ));
    };
    // Reference `param[0]->AsObjectClosureNoAddRef()`
    // (`SystemIntf.cpp:167-180`): TJS `null` stores an empty closure that the
    // delivery loop skips (`EventIntf.cpp:816`) — a silent success — while
    // any other non-object raises the conversion error.
    let Variant::Object(closure) = first else {
        return Err(engine_error(
            "System.addContinuousHandler: argument is not an object",
        ));
    };
    let Some(object) = closure.object() else {
        return Ok(Variant::Void);
    };
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.addContinuousHandler: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    let host = resolved.engine();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    let value = match object.engine_id() {
        Some(id) => host.duplicate_retained(id).map_err(|e| {
            engine_error(format!(
                "System.addContinuousHandler: cannot retain the handler: {e}"
            ))
        })?,
        None => retain_host_object(host, object, &services.script_globals()).map_err(|e| {
            engine_error(format!(
                "System.addContinuousHandler: cannot retain the handler: {e}"
            ))
        })?,
    };
    let key = (
        object_identity(object),
        closure.objthis().map(object_identity).unwrap_or(0),
    );
    let mut state = services.state::<SystemState>();
    // The reference ignores a handler that is already registered (identity).
    if state.continuous.iter().flatten().any(|h| h.key == key) {
        return Ok(Variant::Void);
    }
    state
        .continuous
        .push(Some(ContinuousHandler { value, key }));
    Ok(Variant::Void)
}

/// `System.removeContinuousHandler(fn)` — unregister a per-frame callback.
fn native_remove_continuous_handler(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error(
            "System.removeContinuousHandler requires 1 argument",
        ));
    };
    // Same conversion contract as `addContinuousHandler`
    // (`SystemIntf.cpp:183-197`): `null` matches an empty slot and no-ops.
    let Variant::Object(closure) = first else {
        return Err(engine_error(
            "System.removeContinuousHandler: argument is not an object",
        ));
    };
    let Some(object) = closure.object() else {
        return Ok(Variant::Void);
    };
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.removeContinuousHandler: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    let key = (
        object_identity(object),
        closure.objthis().map(object_identity).unwrap_or(0),
    );
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    let mut state = services.state::<SystemState>();
    if state.current_continuous == Some(key) {
        // The running handler's slot is a tombstone; retire it after return.
        state.remove_current_continuous = true;
    } else {
        for slot in state.continuous.iter_mut() {
            if slot.as_ref().is_some_and(|h| h.key == key) {
                *slot = None;
            }
        }
    }
    Ok(Variant::Void)
}

/// Reference `tTVPTouchDevice` capability bits (`SystemImpl.cpp:424-434`).
const TD_MOUSE: u32 = 0x0000_0100;
const TD_MOUSE_WHEEL: u32 = 0x0000_0200;

/// Clear the attached scene's decoded-image cache and release every bitmap
/// it no longer references (the reference `TVPClearGraphicCache`,
/// `reference/cpp/core/visual/GraphicsLoaderIntf.cpp:1456-1459`). Returns the
/// number of unreferenced bitmaps freed; a missing scene has no cache and
/// frees nothing.
fn clear_graphic_cache(services: &CompatServices) -> usize {
    let Some(ptr) = services.scene() else {
        return 0;
    };
    // SAFETY: the host keeps the attached scene alive for the binding's
    // lifetime, and the VM is single-threaded.
    let scene = unsafe { &mut *ptr };
    scene.clear_decoded_image_cache();
    scene.collect_unused_bitmaps()
}

/// `System.getKeyState(code [, getcurrent])` → int
///
/// Reads the attached L2 `engine_api::InputState` through the same
/// virtual-key mapping the `Key` class uses (mouse-button VKs and the
/// `VK_PADANY` pseudo-code included). With `getcurrent` true (the default) it
/// reports whether the key is currently held; with false it reports whether
/// the key went down since the previous query for the same code. Both forms
/// consume the pending edge, mirroring the reference scancode bit handling.
fn native_get_key_state(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error("System.getKeyState requires 1 argument"));
    };
    // `(tjs_int)*param[0]` raises on objects (`SystemImpl.cpp:639-642`).
    let code = first
        .to_integer()
        .map_err(|error| engine_error(error.to_string()))? as u32;
    let getcurrent = match arguments.get(1) {
        Some(second) => {
            // `0 != (tjs_int)*param[1]` (`SystemImpl.cpp:644-646`) — void is 0
            // (false), objects raise.
            second
                .to_integer()
                .map_err(|error| engine_error(error.to_string()))?
                != 0
        }
        None => true,
    };
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.getKeyState: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    let Some(input_ptr) = services.input() else {
        return Err(engine_error(
            "System.getKeyState: input state is not attached",
        ));
    };
    // SAFETY: `attach_input` guarantees the pointer stays valid while the
    // binding is installed, and the VM is single-threaded.
    let input = unsafe { &*input_ptr };
    let held = vk_pressed(input, code);
    let newly = {
        let mut state = services.state::<SystemState>();
        if held {
            state.key_query_seen.insert(code)
        } else {
            state.key_query_seen.remove(&code);
            false
        }
    };
    Ok(Variant::Integer(i64::from(if getcurrent {
        held
    } else {
        newly
    })))
}

/// `System.shellExecute(target [, param])` → bool
///
/// The reference `TVPShellExecute` returns `true` without launching anything
/// (the `ShellExecute` call is disabled, `SystemImpl.cpp:77-88`); the port
/// reproduces that inert value rather than raising.
fn native_shell_execute(
    _engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error("System.shellExecute requires 1 argument"));
    };
    // The reference converts both arguments (`ttstr`), so a conversion error
    // still propagates, but then discards them.
    let _target = variant_string(first);
    if let Some(second) = arguments.get(1) {
        let _param = variant_string(second);
    }
    log::warn!("System.shellExecute: no shell is available; returning true without launching");
    Ok(Variant::Integer(1))
}

/// `System.system(target)` → int
///
/// The reference delivers a maximum-level compact event (which clears the
/// graphic cache) and returns the (commented-out) shell status `0`
/// (`SystemImpl.cpp:674-691`). The port releases the L2 scene's unreferenced
/// bitmaps and returns `0`; it never runs a command, so it logs a warning
/// instead of raising.
fn native_system(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error("System.system requires 1 argument"));
    };
    let _target = variant_string(first);
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error("System.system: compat context is not bound"));
    };
    let ctx = resolved.ctx();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    clear_graphic_cache(services);
    log::warn!("System.system: no command is run; returning 0");
    Ok(Variant::Integer(0))
}

/// `System.clearGraphicCache()` → void
///
/// Clears the attached L2 `engine_api::Scene`'s decoded-image cache and releases
/// every bitmap it no longer references — the L2 counterpart of the
/// reference's `TVPClearGraphicCache`. With no scene attached there is no
/// cache, so the call is a no-op.
fn native_clear_graphic_cache(
    engine: *mut c_void,
    _arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.clearGraphicCache: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    let freed = clear_graphic_cache(services);
    log::debug!("System.clearGraphicCache: released {freed} unused bitmap(s)");
    Ok(Variant::Void)
}

// ---------------------------------------------------------------------------
// System properties
// ---------------------------------------------------------------------------

fn prop_exe_path(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error("System.exePath: compat context is not bound"));
    };
    let ctx = resolved.ctx();
    // `System.exePath` is `TVPGetAppPath()`
    // (`reference/cpp/core/base/impl/SystemImpl.cpp:798-807`), which is
    // `TVPExtractStoragePath(TVPProjectDir)`
    // (`reference/cpp/core/base/impl/StorageImpl.cpp:504-507`).
    match project_dir(&ctx) {
        Some(dir) => Ok(string_variant(normalized_app_path(&dir))),
        None => Err(engine_error("System.exePath: storage is not attached")),
    }
}

fn prop_data_path(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error("System.dataPath: compat context is not bound"));
    };
    let ctx = resolved.ctx();
    // `System.dataPath` is `TVPDataPath`
    // (`reference/cpp/core/base/impl/SystemImpl.cpp:828-836`), the application
    // directory plus `savedata/`
    // (`reference/cpp/core/environ/impl/ApplicationSpecialPath.h:13-19`).
    match project_dir(&ctx) {
        Some(dir) => Ok(string_variant(format!(
            "{}savedata/",
            normalized_app_path(&dir)
        ))),
        None => Err(engine_error("System.dataPath: storage is not attached")),
    }
}

/// `System.personalPath` / `System.savedGamesPath`: the application directory
/// (the game folder), not its `savedata/` subfolder. The reference's
/// `TVPGetPersonalPath()` and `TVPGetSavedGamesPath()` both return
/// `TVPGetAppPath()` (`reference/cpp/core/base/impl/SystemImpl.cpp:341-359`,
/// `:387-397`); only `TVPDataPath` names `savedata/`.
fn app_path_prop(engine: *mut c_void, name: &str) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(format!(
            "System.{name}: compat context is not bound"
        )));
    };
    let ctx = resolved.ctx();
    match project_dir(&ctx) {
        Some(dir) => Ok(string_variant(normalized_app_path(&dir))),
        None => Err(engine_error(format!(
            "System.{name}: storage is not attached"
        ))),
    }
}

fn prop_personal_path(engine: *mut c_void) -> Result<Variant, ObjectError> {
    app_path_prop(engine, "personalPath")
}

fn prop_saved_games_path(engine: *mut c_void) -> Result<Variant, ObjectError> {
    app_path_prop(engine, "savedGamesPath")
}

/// The synthetic app directory reported when no L2 storage is attached.
const FALLBACK_EXE_NAME: &str = "krkr-rs/";

/// `System.exeName` — the emulated `ExePath()` in normalized storage form.
///
/// The reference returns `TVPNormalizeStorageName(ExePath())`
/// (`reference/cpp/core/base/impl/SystemImpl.cpp:838-847`), where `ExePath()`
/// is the application path (`reference/cpp/core/environ/Application.cpp:92`).
/// The application path here is the L2 storage's project directory
/// ([`project_dir`], the folder the project archive lives in). When no
/// storage is attached the app path is unknown, so the getter reports the
/// normalized working directory instead of raising: a Windows application
/// always has an executable path.
fn prop_exe_name(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error("System.exeName: compat context is not bound"));
    };
    let ctx = resolved.ctx();
    let name = match project_dir(&ctx) {
        Some(dir) => normalized_app_path(&dir),
        None => match std::env::current_dir() {
            Ok(dir) => normalized_app_path(&dir),
            Err(_) => FALLBACK_EXE_NAME.to_string(),
        },
    };
    Ok(string_variant(name))
}

fn prop_title_get(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error("System.title: compat context is not bound"));
    };
    let ctx = resolved.ctx();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let title = unsafe { ctx.services() }
        .state::<SystemState>()
        .title
        .clone();
    let title = if title.is_empty() {
        "krkr-rs".to_string()
    } else {
        title
    };
    Ok(string_variant(title))
}

fn prop_title_set(engine: *mut c_void, value: &Variant) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error("System.title: compat context is not bound"));
    };
    let title = variant_string(value);
    let ctx = resolved.ctx();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    unsafe { ctx.services() }.state::<SystemState>().title = title;
    Ok(Variant::Void)
}

fn prop_event_disabled_get(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.eventDisabled: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let flag = unsafe { ctx.services() }
        .state::<SystemState>()
        .event_disabled;
    Ok(Variant::Integer(i64::from(flag)))
}

fn prop_event_disabled_set(engine: *mut c_void, value: &Variant) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.eventDisabled: compat context is not bound",
        ));
    };
    let flag = variant_bool(value);
    let ctx = resolved.ctx();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    unsafe { ctx.services() }
        .state::<SystemState>()
        .event_disabled = flag;
    Ok(Variant::Void)
}

fn prop_screen_width(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.screenWidth: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    let (width, _) = screen_size(&ctx);
    Ok(Variant::Integer(i64::from(width)))
}

fn prop_screen_height(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.screenHeight: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    let (_, height) = screen_size(&ctx);
    Ok(Variant::Integer(i64::from(height)))
}

/// The four components `TVPGetVersion` sets statically: major, minor,
/// release and build (`reference/cpp/core/base/impl/MsgImpl.cpp:20-30`).
const KIRIKIRI_VERSION: (i64, i64, i64, i64) = (2, 32, 2, 426);

/// `TVPGetVersionString`: `"{major}.{minor}.{release}.{build}"`
/// (`reference/cpp/core/base/MsgIntf.cpp:173-177`).
fn kirikiri_version_string() -> String {
    let (major, minor, release, build) = KIRIKIRI_VERSION;
    format!("{major}.{minor}.{release}.{build}")
}

fn prop_version_string(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let Some(_resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.versionString: compat context is not bound",
        ));
    };
    Ok(string_variant(kirikiri_version_string()))
}

fn prop_version_information(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.versionInformation: compat context is not bound",
        ));
    };
    // Reference `TVPGetVersionInformation` (`base/MsgIntf.cpp:158-171`) with
    // the default `TVPVersionInformation` template (`base/MsgIntfInc.h:5-9`):
    // `%1` is the KiriKiri version, `%2` the TJS2 version, and `%DATE%`/
    // `%TIME%` the build macros (`base/MsgIntf.cpp:136-137`, `166-168`).
    // The version text names the VM's own version; the build stamp is a
    // deliberate approximation, fixed by the crate so its output stays
    // reproducible instead of recording a translation unit's build time.
    let (date, time) = resolved.engine().compile_date_time();
    let tjs_version = resolved.engine().tjs_version_string();
    let version = kirikiri_version_string();
    let information = format!(
        "Kirikiri 2 Executable core /{version} (Compiled on {date} {time}) \
         TJS2/{tjs_version} Copyright (C) 1997-2013 W.Dee and contributors All rights reserved."
    );
    Ok(string_variant(information))
}

/// The reference `TVPGetPlatformName` / `TVPGetOSName` value for this host.
fn platform_name() -> &'static str {
    match std::env::consts::OS {
        "windows" => "Win32",
        "macos" => "MacOS",
        "android" => "Android",
        "ios" => "iPhone",
        _ => "Linux",
    }
}

fn prop_platform_name(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let Some(_resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.platformName: compat context is not bound",
        ));
    };
    Ok(string_variant(platform_name()))
}

fn prop_os_name(engine: *mut c_void) -> Result<Variant, ObjectError> {
    // In this fork `TVPGetOSName` returns `TVPGetPlatformName`.
    let Some(_resolved) = resolve(engine) else {
        return Err(engine_error("System.osName: compat context is not bound"));
    };
    Ok(string_variant(platform_name()))
}

fn prop_processor_num(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let Some(_resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.processorNum: compat context is not bound",
        ));
    };
    let n = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    Ok(Variant::Integer(n as i64))
}

/// `System.exeBits` answers the bitness of the engine this surface emulates,
/// and that engine is a 32-bit build: the titles it runs are 32-bit and ship
/// 32-bit plugin modules, and a game reads the bitness to pick the plugin
/// directory it searches. The host process width is `System.osBits`.
fn prop_exe_bits(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let Some(_resolved) = resolve(engine) else {
        return Err(engine_error("System.exeBits: compat context is not bound"));
    };
    Ok(Variant::Integer(32))
}

/// `System.osBits` answers the bitness of the host operating system the
/// engine runs on, not the width of the emulated engine.
fn prop_os_bits(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let Some(_resolved) = resolve(engine) else {
        return Err(engine_error("System.osBits: compat context is not bound"));
    };
    Ok(Variant::Integer((std::mem::size_of::<usize>() * 8) as i64))
}

fn prop_graphic_cache_limit_get(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.graphicCacheLimit: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    let limit = match services.scene() {
        // SAFETY: the host keeps the attached scene alive for the binding's
        // lifetime and the VM is single-threaded.
        // The getter returns `(tjs_int)TVPGetGraphicCacheLimit()`
        // (`reference/cpp/core/base/SystemIntf.cpp:358-361`), so the stored
        // `tjs_uint64` narrows to 32 bits on the way out.
        Some(ptr) => i64::from(unsafe { &*ptr }.graphic_cache_limit() as i32),
        None => 0,
    };
    Ok(Variant::Integer(limit))
}

fn prop_graphic_cache_limit_set(
    engine: *mut c_void,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.graphicCacheLimit: compat context is not bound",
        ));
    };
    // The strict conversion raises on objects, and the write immediately
    // evicts the decoded-image cache down to the new limit
    // (`reference/cpp/core/visual/GraphicsLoaderIntf.cpp:2423-2441`).
    let limit = value
        .to_integer()
        .map_err(|error| engine_error(error.to_string()))?;
    // The reference passes `(tjs_int)*param` to `TVPSetGraphicCacheLimit`
    // (`reference/cpp/core/base/SystemIntf.cpp:365`), i.e. the variant cast
    // `(tjs_int)AsInteger()` (`reference/cpp/core/tjs2/tjsVariant.h:933-935`):
    // a value outside the 32-bit range truncates to its low 32 bits instead
    // of raising.
    let limit = i64::from(limit as i32);
    let ctx = resolved.ctx();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    if let Some(ptr) = services.scene() {
        // SAFETY: the host keeps the attached scene alive for the binding's
        // lifetime and the VM is single-threaded.
        unsafe { &mut *ptr }.set_graphic_cache_limit(limit);
    }
    Ok(Variant::Void)
}

fn prop_exit_on_window_close_get(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.exitOnWindowClose: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let flag = unsafe { ctx.services() }
        .state::<SystemState>()
        .exit_on_window_close;
    Ok(Variant::Integer(i64::from(flag)))
}

fn prop_exit_on_window_close_set(
    engine: *mut c_void,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.exitOnWindowClose: compat context is not bound",
        ));
    };
    // `0 != (tjs_int)*param` (`SystemIntf.cpp:399-402`) — the strict
    // conversion raises on objects.
    let flag = value
        .to_integer()
        .map_err(|error| engine_error(error.to_string()))?
        != 0;
    let ctx = resolved.ctx();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    unsafe { ctx.services() }
        .state::<SystemState>()
        .exit_on_window_close = flag;
    Ok(Variant::Void)
}

fn prop_exit_on_no_window_startup_get(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.exitOnNoWindowStartup: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let flag = unsafe { ctx.services() }
        .state::<SystemState>()
        .exit_on_no_window_startup;
    Ok(Variant::Integer(i64::from(flag)))
}

fn prop_exit_on_no_window_startup_set(
    engine: *mut c_void,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.exitOnNoWindowStartup: compat context is not bound",
        ));
    };
    // `0 != (tjs_int)*param` (`SystemIntf.cpp:457-460`).
    let flag = value
        .to_integer()
        .map_err(|error| engine_error(error.to_string()))?
        != 0;
    let ctx = resolved.ctx();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    unsafe { ctx.services() }
        .state::<SystemState>()
        .exit_on_no_window_startup = flag;
    Ok(Variant::Void)
}

fn prop_draw_thread_num_get(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.drawThreadNum: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let value = unsafe { ctx.services() }
        .state::<SystemState>()
        .draw_thread_num;
    Ok(Variant::Integer(value))
}

fn prop_draw_thread_num_set(engine: *mut c_void, value: &Variant) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.drawThreadNum: compat context is not bound",
        ));
    };
    // `TVPDrawThreadNum = (tjs_int)*param` (`SystemIntf.cpp:413-416`).
    let n = value
        .to_integer()
        .map_err(|error| engine_error(error.to_string()))?;
    let ctx = resolved.ctx();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    unsafe { ctx.services() }
        .state::<SystemState>()
        .draw_thread_num = n;
    Ok(Variant::Void)
}

/// Report one field of the `System.desktop*` host rectangle.
fn host_desktop_property(
    engine: *mut c_void,
    member: &str,
    pick: impl FnOnce((i32, i32, u32, u32)) -> i64,
) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(format!(
            "System.{member}: compat context is not bound"
        )));
    };
    let ctx = resolved.ctx();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    match host_desktop_rect(services) {
        Some(Ok(rect)) => Ok(Variant::Integer(pick(rect))),
        Some(Err(error)) => Err(engine_error(format!("System.{member}: {error}"))),
        None => Err(engine_error(format!(
            "System.{member}: the host fact is not installed"
        ))),
    }
}

fn prop_app_data_path(engine: *mut c_void) -> Result<Variant, ObjectError> {
    // `System.appDataPath` is `TVPGetAppDataPath()`, which returns
    // `TVPGetAppPath()` unconditionally — the OS-specific branch is disabled
    // (`reference/cpp/core/base/impl/SystemImpl.cpp:366-380`, getter at
    // `:819`) — so it equals `System.exePath`.
    app_path_prop(engine, "appDataPath")
}

fn prop_desktop_left(engine: *mut c_void) -> Result<Variant, ObjectError> {
    host_desktop_property(engine, "desktopLeft", |rect| i64::from(rect.0))
}

fn prop_desktop_top(engine: *mut c_void) -> Result<Variant, ObjectError> {
    host_desktop_property(engine, "desktopTop", |rect| i64::from(rect.1))
}

fn prop_desktop_width(engine: *mut c_void) -> Result<Variant, ObjectError> {
    host_desktop_property(engine, "desktopWidth", |rect| i64::from(rect.2))
}

fn prop_desktop_height(engine: *mut c_void) -> Result<Variant, ObjectError> {
    host_desktop_property(engine, "desktopHeight", |rect| i64::from(rect.3))
}

/// `System.touchDevice` → the reference `tTVPTouchDevice` bitfield.
///
/// The reference `TVPGetSupportTouchDevice` returns `tdMouse | tdMouseWheel`
/// unconditionally: the `GetSystemMetrics` probes are disabled, so the field
/// never varies (`SystemImpl.cpp:439-456`, `938-945`).
fn prop_touch_device(_engine: *mut c_void) -> Result<Variant, ObjectError> {
    Ok(Variant::Integer(i64::from(TD_MOUSE | TD_MOUSE_WHEEL)))
}

// ---------------------------------------------------------------------------
// Reference algorithms (colors, UUID, RegisterData traversal)
// ---------------------------------------------------------------------------

/// Convert a TVP system color (high byte set) to its actual `0xRRGGBB` value.
/// Ported from `ColorToRGB` + the byte-order swap in `TVPToActualColor`.
///
/// A color whose high byte is clear is not a system color: it passes through
/// unchanged, so the result is the color's own `0x00RRGGBB`.
pub(crate) fn to_actual_color(color: u32) -> u32 {
    if color & 0xff00_0000 == 0 {
        return color;
    }
    // `ColorToRGB`'s table is in `0xBBGGRR`; the swap below returns `0xRRGGBB`.
    let rgb_bbggrr = match color {
        0x8000_0000 => 0x00c8_c8c8, // clScrollBar
        0x8000_0001 => 0x0000_0000, // clBackground
        0x8000_0002 => 0x00d1_b499, // clActiveCaption
        0x8000_0003 => 0x00db_cdbf, // clInactiveCaption
        0x8000_0004 => 0x00f0_f0f0, // clMenu
        0x8000_0005 => 0x00ff_ffff, // clWindow
        0x8000_0006 => 0x0064_6464, // clWindowFrame
        0x8000_0007 => 0x0000_0000, // clMenuText
        0x8000_0008 => 0x0000_0000, // clWindowText
        0x8000_0009 => 0x0000_0000, // clCaptionText
        0x8000_000a => 0x00b4_b4b4, // clActiveBorder
        0x8000_000b => 0x00fc_f7f4, // clInactiveBorder
        0x8000_000c => 0x00ab_abab, // clAppWorkSpace
        0x8000_000d => 0x00ff_9933, // clHighlight
        0x8000_000e => 0x00ff_ffff, // clHighlightText
        0x8000_000f => 0x00f0_f0f0, // clBtnFace
        0x8000_0010 => 0x00a0_a0a0, // clBtnShadow
        0x8000_0011 => 0x006d_6d6d, // clGrayText
        0x8000_0012 => 0x0000_0000, // clBtnText
        0x8000_0013 => 0x0054_4e43, // clInactiveCaptionText
        0x8000_0014 => 0x00ff_ffff, // clBtnHighlight
        0x8000_0015 => 0x0069_6969, // cl3DDkShadow
        0x8000_0016 => 0x00e3_e3e3, // cl3DLight
        0x8000_0017 => 0x0000_0000, // clInfoText
        0x8000_0018 => 0x00e1_ffff, // clInfoBk
        0x8000_0019 => 0x0000_0000, // clUnknown
        0x8000_001a => 0x00cc_6600, // clHotLight
        0x8000_001b => 0x00ea_d1b9, // clGradientActiveCaption
        0x8000_001c => 0x00f2_e4d7, // clGradientInactiveCaption
        0x8000_001d => 0x00ff_9933, // clMenuLight
        0x8000_001e => 0x00f0_f0f0, // clMenuBar
        other => other & 0x00ff_ffff,
    };
    ((rgb_bbggrr & 0xff) << 16) | (rgb_bbggrr & 0xff00) | ((rgb_bbggrr & 0xff0000) >> 16)
}

/// The red, green and blue bytes a colour names.
///
/// A colour whose high byte is set names a system colour: it is resolved
/// through the system-colour table and its red and blue bytes are swapped.
/// Every other colour passes through unchanged, so `0x00RRGGBB` names the
/// red, green and blue planes as they are and never names an alpha.
pub(crate) fn actual_color_bytes(color: i64) -> [u8; 3] {
    let rgb = to_actual_color(color as u32);
    [(rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8]
}

/// Generate a random RFC-4122 v4 UUID string. The seed mixes the clock, a
/// per-engine counter and the stack address; there is no process global.
fn make_uuid(state: &mut SystemState) -> String {
    let n = state.uuid_counter;
    state.uuid_counter = state.uuid_counter.wrapping_add(1);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let addr = &n as *const u64 as u64;
    let mut state_bits = nanos ^ n.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ addr;
    if state_bits == 0 {
        state_bits = 0x1234_5678_9abc_def0;
    }
    let mut next = || {
        state_bits ^= state_bits >> 12;
        state_bits ^= state_bits << 25;
        state_bits ^= state_bits >> 27;
        state_bits.wrapping_mul(0x2545_f491_4f6c_dd1d)
    };
    let mut bytes = [0u8; 16];
    for chunk in bytes.chunks_mut(8) {
        let v = next().to_le_bytes();
        chunk.copy_from_slice(&v[..chunk.len()]);
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 variant
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

/// Decode a `RegisterData.tjs` byte buffer: UTF-8 BOM and UTF-16 (LE/BE) BOM
/// first, then UTF-8 (lossily).
fn decode_script_bytes(raw: &[u8]) -> String {
    if raw.starts_with(&[0xef, 0xbb, 0xbf]) {
        return String::from_utf8_lossy(&raw[3..]).into_owned();
    }
    if raw.starts_with(&[0xff, 0xfe]) {
        let units: Vec<u16> = raw[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if raw.starts_with(&[0xfe, 0xff]) {
        let units: Vec<u16> = raw[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes(*c))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(raw).into_owned()
}

/// Quote one key segment as a TJS double-quoted string literal.
fn tjs_string_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Evaluate `RegisterData.tjs` through the attached L2 storage and walk `key`.
///
/// Returns `Ok(None)` for an empty key, a missing storage/file or any
/// traversal miss (the reference's `result->Clear()`), and `Err` only when
/// the engine itself could not be driven.
fn read_register_value(ctx: &CompatCtx, key: &str) -> Result<Option<RetainedValue>, String> {
    if key.is_empty() {
        return Ok(None);
    }
    let raw = {
        // SAFETY: a `CompatCtx` is only created for a bound, live engine, and
        // the host keeps the attached storage alive for the binding lifetime.
        let Some(ptr) = (unsafe { ctx.services() }).storage() else {
            return Ok(None);
        };
        match host_ref(ptr).read("RegisterData.tjs") {
            Ok(bytes) => bytes,
            // Missing file / unreadable: the reference clears the result.
            Err(_) => return Ok(None),
        }
    };
    let expression = decode_script_bytes(&raw);
    let segments: Vec<String> = key
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .map(tjs_string_literal)
        .collect();
    if segments.is_empty() {
        return Ok(None);
    }
    let keys = format!("[{}]", segments.join(","));
    // Traverse in-script so missing members yield void instead of an error.
    let script = format!(
        "(function(){{var __rd=({expression});var __o=__rd;var __k={keys};\
         for(var __i=0;__i<__k.count;++__i){{\
         if(__o===void||__o===null)return void;__o=__o[__k[__i]];}}\
         return __o;}})()"
    );
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let engine = unsafe { ctx.engine() };
    match ScriptScope::new(engine, ctx).evaluate(
        &script,
        "System.readRegValue",
        ScriptOptions::default(),
    ) {
        Ok(value) => Ok(Some(value)),
        Err(e) => {
            log::debug!("System.readRegValue({key:?}): {e}");
            Ok(None)
        }
    }
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

fn static_method(
    f: fn(*mut c_void, &[Variant]) -> Result<Variant, ObjectError>,
    engine: *mut c_void,
) -> MemberFn {
    native_seam::static_member(move |_class, arguments, _objthis| f(engine, arguments))
}

fn readonly_class_property(
    f: fn(*mut c_void) -> Result<Variant, ObjectError>,
    engine: *mut c_void,
) -> MemberFn {
    native_seam::class_property(
        move || f(engine),
        None::<fn(&Variant) -> Result<Variant, ObjectError>>,
    )
}

fn writable_class_property(
    get: fn(*mut c_void) -> Result<Variant, ObjectError>,
    set: fn(*mut c_void, &Variant) -> Result<Variant, ObjectError>,
    engine: *mut c_void,
) -> MemberFn {
    native_seam::class_property(
        move || get(engine),
        Some(move |value: &Variant| set(engine, value)),
    )
}

fn mutable_null_slot() -> MemberFn {
    let slot = Rc::new(RefCell::new(Variant::Object(Closure::null())));
    let read_slot = Rc::clone(&slot);
    native_seam::class_property(
        move || Ok(read_slot.borrow().clone()),
        Some(move |value: &Variant| {
            *slot.borrow_mut() = value.clone();
            Ok(Variant::Void)
        }),
    )
}

fn system_class(engine: *mut c_void) -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        ("inform", static_method(native_inform, engine)),
        ("getTickCount", static_method(native_get_tick_count, engine)),
        ("getArgument", static_method(native_get_argument, engine)),
        ("setArgument", static_method(native_set_argument, engine)),
        (
            "createAppLock",
            static_method(native_create_app_lock, engine),
        ),
        ("exit", static_method(native_exit, engine)),
        ("terminate", static_method(native_terminate, engine)),
        ("dumpHeap", static_method(native_dump_heap, engine)),
        ("nullpo", static_method(native_nullpo, engine)),
        ("showVersion", static_method(native_show_version, engine)),
        ("inputString", static_method(native_input_string, engine)),
        (
            "toActualColor",
            static_method(native_to_actual_color, engine),
        ),
        ("createUUID", static_method(native_create_uuid, engine)),
        (
            "assignMessage",
            static_method(native_assign_message, engine),
        ),
        ("doCompact", static_method(native_do_compact, engine)),
        ("readRegValue", static_method(native_read_reg_value, engine)),
        ("touchImages", static_method(native_touch_images, engine)),
        (
            "addContinuousHandler",
            static_method(native_add_continuous_handler, engine),
        ),
        (
            "removeContinuousHandler",
            static_method(native_remove_continuous_handler, engine),
        ),
        ("getKeyState", static_method(native_get_key_state, engine)),
        ("shellExecute", static_method(native_shell_execute, engine)),
        ("system", static_method(native_system, engine)),
        (
            "clearGraphicCache",
            static_method(native_clear_graphic_cache, engine),
        ),
        ("exePath", readonly_class_property(prop_exe_path, engine)),
        ("dataPath", readonly_class_property(prop_data_path, engine)),
        (
            "personalPath",
            readonly_class_property(prop_personal_path, engine),
        ),
        (
            "savedGamesPath",
            readonly_class_property(prop_saved_games_path, engine),
        ),
        ("exeName", readonly_class_property(prop_exe_name, engine)),
        (
            "title",
            writable_class_property(prop_title_get, prop_title_set, engine),
        ),
        (
            "eventDisabled",
            writable_class_property(prop_event_disabled_get, prop_event_disabled_set, engine),
        ),
        (
            "screenWidth",
            readonly_class_property(prop_screen_width, engine),
        ),
        (
            "screenHeight",
            readonly_class_property(prop_screen_height, engine),
        ),
        (
            "versionString",
            readonly_class_property(prop_version_string, engine),
        ),
        (
            "versionInformation",
            readonly_class_property(prop_version_information, engine),
        ),
        (
            "platformName",
            readonly_class_property(prop_platform_name, engine),
        ),
        ("osName", readonly_class_property(prop_os_name, engine)),
        (
            "processorNum",
            readonly_class_property(prop_processor_num, engine),
        ),
        ("exeBits", readonly_class_property(prop_exe_bits, engine)),
        ("osBits", readonly_class_property(prop_os_bits, engine)),
        (
            "graphicCacheLimit",
            writable_class_property(
                prop_graphic_cache_limit_get,
                prop_graphic_cache_limit_set,
                engine,
            ),
        ),
        (
            "exitOnWindowClose",
            writable_class_property(
                prop_exit_on_window_close_get,
                prop_exit_on_window_close_set,
                engine,
            ),
        ),
        (
            "exitOnNoWindowStartup",
            writable_class_property(
                prop_exit_on_no_window_startup_get,
                prop_exit_on_no_window_startup_set,
                engine,
            ),
        ),
        (
            "drawThreadNum",
            writable_class_property(prop_draw_thread_num_get, prop_draw_thread_num_set, engine),
        ),
        (
            "appDataPath",
            readonly_class_property(prop_app_data_path, engine),
        ),
        (
            "desktopLeft",
            readonly_class_property(prop_desktop_left, engine),
        ),
        (
            "desktopTop",
            readonly_class_property(prop_desktop_top, engine),
        ),
        (
            "desktopWidth",
            readonly_class_property(prop_desktop_width, engine),
        ),
        (
            "desktopHeight",
            readonly_class_property(prop_desktop_height, engine),
        ),
        (
            "touchDevice",
            readonly_class_property(prop_touch_device, engine),
        ),
        // Default data members initialized to `null` so `System.onActivate` etc.
        // read as `null` before a script assigns one.
        ("exceptionHandler", mutable_null_slot()),
        ("onActivate", mutable_null_slot()),
        ("onDeactivate", mutable_null_slot()),
    ];
    NativeClass::new("System", Rc::new(()), table, None)
}

/// Register the `System` native class.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let raw = unsafe { ctx.engine() }.raw() as *mut c_void;
    ctx.register_rust_class(system_class(raw))
}

#[cfg(test)]
mod tests {
    use super::{SystemState, rehash_due, tjs_string_to_integer, tjs_string_to_real};

    /// The reference rehashes when `tick > LastRehashedTick + 1500` and
    /// records the tick (`reference/cpp/core/environ/impl/SystemControl.cpp:181-185`),
    /// with `LastRehashedTick` starting at 0 (`:56`).
    #[test]
    fn rehash_due_follows_the_reference_interval() {
        let mut state = SystemState::default();
        assert!(!rehash_due(&mut state, 0));
        assert!(!rehash_due(&mut state, 1500));
        assert!(rehash_due(&mut state, 1501));
        assert!(!rehash_due(&mut state, 3001));
        assert!(rehash_due(&mut state, 3002));
    }

    /// `TJSStringToReal` parses the leading number token
    /// (`reference/cpp/core/tjs2/tjsVariant.cpp:309-313`,
    /// `reference/cpp/core/tjs2/tjsLex.cpp:611-743`), so `"12abc"` is 12,
    /// not the `0` a whole-string parse would produce.
    #[test]
    fn string_to_real_parses_the_leading_number() {
        assert_eq!(tjs_string_to_real("12abc"), 12.0);
        assert_eq!(tjs_string_to_real("12.5abc"), 12.5);
        // The sign is recognised only at the first character, and a space is
        // skipped only *after* a sign (`tjsLex.cpp:700-720`).
        assert_eq!(tjs_string_to_real("  -3.5e2xyz"), 0.0);
        assert_eq!(tjs_string_to_real("- 3.5e2xyz"), -350.0);
        assert_eq!(tjs_string_to_real("0x10"), 16.0);
        assert_eq!(tjs_string_to_real("true"), 1.0);
        assert_eq!(tjs_string_to_real("false"), 0.0);
        assert_eq!(tjs_string_to_real("abc"), 0.0);
    }

    /// `TJSStringToInteger` (`reference/cpp/core/tjs2/tjsVariant.cpp:301-307`)
    /// parses the same leading token and truncates a real towards zero.
    #[test]
    fn string_to_integer_parses_the_leading_number() {
        assert_eq!(tjs_string_to_integer("12abc"), 12);
        assert_eq!(tjs_string_to_integer("12.9abc"), 12);
        assert_eq!(tjs_string_to_integer("0x10"), 16);
        assert_eq!(tjs_string_to_integer("abc"), 0);
    }
}
