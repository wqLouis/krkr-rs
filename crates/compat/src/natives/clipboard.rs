//! `Clipboard` native class.
//!
//! `Clipboard` is a stateless surface over the platform clipboard: it has no
//! native instance and registers two class-level members:
//!
//! * `hasFormat(format)` — the static method (`cbfText == 1`);
//! * `asText` — the static text property (get/set).
//!
//! # The host seam
//!
//! L3 owns no window system: the L1/L4 host owns the real clipboard and
//! installs a [`ClipboardBackend`] through
//! [`CompatHost::set_clipboard_backend`](crate::CompatHost::set_clipboard_backend).
//! The backend lives in [`CompatServices::state`], never in a process global.
//! When no backend is installed every member raises a **typed** TJS error; the
//! native never fabricates a `false`/void/empty value. This differs
//! deliberately from the reference's non-platform stub, which returns
//! `false`/no-text — the layered port refuses to guess when the host has not
//! installed a clipboard.
//!
//! The backend expresses exactly the three platform functions
//! `TVPClipboardHasFormat` / `TVPClipboardGetText` / `TVPClipboardSetText`.
//!
//! # Reference semantics preserved
//!
//! * `hasFormat` returns `false` for any format other than `cbfText` (the
//!   reference's `switch` default), without consulting the backend.
//! * `asText` reads as **void** when the backend reports no text, matching the
//!   reference's "returns void if the clipboard does not have text data".
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::rc::Rc;

use tjs::native_seam::{self, MemberFn, NativeClass};
use tjs::vm::runtime::object::ObjectError;
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::Variant;

use crate::natives::system::resolve;
use crate::{CompatCtx, CompatError, CompatServices};

/// The clipboard format selector used by `Clipboard.hasFormat`.
///
/// Mirrors the reference `tTVPClipboardFormat` (`cbfText = 1`). The reference
/// treats every other value as "no such format", so [`Self::from_code`]
/// returns `None` for them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum ClipboardFormat {
    /// `cbfText`: ANSI or Unicode text.
    Text = 1,
}

impl ClipboardFormat {
    /// The numeric code scripts pass to `hasFormat`.
    #[must_use]
    pub fn code(self) -> i64 {
        self as i64
    }

    /// Map a script integer to a known format, or `None` when the code has no
    /// reference counterpart.
    #[must_use]
    pub fn from_code(code: i64) -> Option<Self> {
        match code {
            1 => Some(Self::Text),
            _ => None,
        }
    }
}

/// The L1-owned clipboard operations the `Clipboard` native composes.
///
/// The host implements this over its real clipboard and installs it with
/// [`CompatHost::set_clipboard_backend`](crate::CompatHost::set_clipboard_backend).
/// The methods take `&self` so a platform backend may use interior mutability;
/// L3 only ever borrows the installed value.
pub trait ClipboardBackend {
    /// Whether the clipboard currently holds `format`
    /// (`TVPClipboardHasFormat`).
    fn has_format(&self, format: ClipboardFormat) -> bool;

    /// The clipboard text, or `None` when it holds no text
    /// (`TVPClipboardGetText`). `None` maps to the reference's void `asText`.
    fn text(&self) -> Option<String>;

    /// Replace the clipboard text (`TVPClipboardSetText`).
    fn set_text(&self, text: &str);
}

/// Adapter that lets a host install three plain closures as a backend.
///
/// Every `(has_format, text, set_text)` tuple of closures implements
/// [`ClipboardBackend`], so a host can call
/// [`CompatHost::set_clipboard_backend`](crate::CompatHost::set_clipboard_backend)
/// without naming the trait; a platform host may instead implement the trait
/// directly.
impl<H, G, S> ClipboardBackend for (H, G, S)
where
    H: Fn(i64) -> bool,
    G: Fn() -> Option<String>,
    S: Fn(String),
{
    fn has_format(&self, format: ClipboardFormat) -> bool {
        (self.0)(format.code())
    }

    fn text(&self) -> Option<String> {
        (self.1)()
    }

    fn set_text(&self, text: &str) {
        (self.2)(text.to_string());
    }
}

/// `Clipboard` dispatch state, keyed by type inside
/// [`CompatServices::state`].
#[derive(Default)]
struct ClipboardState {
    /// The host backend, or `None` until one is installed.
    backend: Option<Box<dyn ClipboardBackend>>,
}

/// Install the host clipboard backend.
///
/// Called by
/// [`CompatHost::set_clipboard_backend`](crate::CompatHost::set_clipboard_backend).
pub(crate) fn set_backend(services: &CompatServices, backend: Box<dyn ClipboardBackend>) {
    services.state::<ClipboardState>().backend = Some(backend);
}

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

/// `Clipboard.hasFormat(format)` → bool
fn has_format(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error("Clipboard.hasFormat requires 1 argument"));
    };
    // `(tjs_int)*param[0]` raises on objects (`tjsVariant.h:933-935`).
    let code = first
        .to_integer()
        .map_err(|error| engine_error(error.to_string()))?;
    let Some(format) = ClipboardFormat::from_code(code) else {
        // The reference `switch(format)` `default` returns false without
        // consulting the platform (`utils/impl/ClipboardImpl.cpp:11-13`).
        return Ok(Variant::Integer(0));
    };
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "Clipboard.hasFormat: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    let state = services.state::<ClipboardState>();
    let Some(backend) = state.backend.as_deref() else {
        return Err(engine_error(
            "Clipboard.hasFormat: no clipboard backend is installed",
        ));
    };
    Ok(Variant::Integer(i64::from(backend.has_format(format))))
}

/// `Clipboard.asText` getter → string, or void when the clipboard has no text.
fn as_text_get(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "Clipboard.asText: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    let state = services.state::<ClipboardState>();
    let Some(backend) = state.backend.as_deref() else {
        return Err(engine_error(
            "Clipboard.asText: no clipboard backend is installed",
        ));
    };
    Ok(match backend.text() {
        Some(text) => Variant::String(TjsString::from(text)),
        None => Variant::Void,
    })
}

/// `Clipboard.asText = text` setter.
fn as_text_set(engine: *mut c_void, value: &Variant) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "Clipboard.asText: compat context is not bound",
        ));
    };
    let text = variant_string(value);
    let ctx = resolved.ctx();
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    let state = services.state::<ClipboardState>();
    let Some(backend) = state.backend.as_deref() else {
        return Err(engine_error(
            "Clipboard.asText: no clipboard backend is installed",
        ));
    };
    backend.set_text(&text);
    Ok(Variant::Void)
}

fn clipboard_class(engine: *mut c_void) -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        (
            "hasFormat",
            native_seam::static_member(move |_class, arguments, _objthis| {
                has_format(engine, arguments)
            }),
        ),
        (
            "asText",
            native_seam::class_property(
                move || as_text_get(engine),
                Some(move |value: &Variant| as_text_set(engine, value)),
            ),
        ),
    ];
    NativeClass::new("Clipboard", Rc::new(()), table, None)
}

/// Register the `Clipboard` native class.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let raw = unsafe { ctx.engine() }.raw() as *mut c_void;
    ctx.register_rust_class(clipboard_class(raw))
}
