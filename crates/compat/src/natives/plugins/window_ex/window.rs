//! `Window` members added by `windowEx.dll` (`struct WindowEx`).
//!
//! The plugin attaches to the existing `Window` class
//! (`NCB_ATTACH_CLASS_WITH_HOOK(WindowEx, Window)`); there is no separate
//! `WindowEx` global class. The `Window` class is built from one Rust member
//! table, so every member this plugin adds goes into that same table through
//! the scope's native registry: the class object, its instances and a member
//! walk all reach the one implementation.
//!
//! The per-window flags live in the window payload the class owns, so a
//! released window's flags, system menu and overlay bitmap are released with
//! it. The `ncht*` non-client constants and the `_Notifications` table are
//! members of the class object.
//!
//! The host actions that are inert on this host (`minimize`, `maximize`,
//! `showRestore`, the window icon, `focusMenuByKey`, `bringTo`, `sendToBack`)
//! are accepted; host facts (the cursor and system metrics) live
//! on `System` and raise a typed error until installed.
//!
//! The `maximized` and `minimized` properties answer the window's zoomed and
//! iconic state. The shipped `windowEx.dll` (sha256[:12] `124d2d426204`) reads
//! that state from the native window handle (`IsZoomed` and `IsIconic` in
//! `USER32.dll`); this host has no zoomed or iconic window, so both properties
//! answer `false` and their setters are inert.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::rc::Rc;

use tjs::native_seam::{self, MemberFn};
use tjs::vm::runtime::bridge::{CHandle, SharedGlobals, retain_host_object};
use tjs::vm::runtime::natives::registry;
use tjs::vm::runtime::object::{Dispatch, MemberFlags, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{DetachedValue, RetainedValue, Tjs2Engine, TjsValue};

use super::notifications;
use crate::native_util::services;
use crate::natives::system::{EngineBinding, resolve};
use crate::natives::visual::WindowInst;
use crate::{CompatCtx, CompatError};

/// The extended event handlers `registerExEvent` probes for.
const EX_EVENT_HANDLERS: [&str; 4] = ["onResizing", "onMoving", "onMove", "onNcMouseMove"];

/// The highest message number `setMessageHook` accepts.
const MESSAGE_HOOK_LIMIT: i64 = 0x400;

// ---------------------------------------------------------------------------
// Marshalling
// ---------------------------------------------------------------------------

/// A member failure carrying a message.
fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

/// The write a class object answers for an instance property.
fn class_only() -> ObjectError {
    ObjectError::CallNotServed
}

/// The bound engine and context a member runs on.
fn bind(engine: *mut c_void, member: &str) -> Result<(EngineBinding, CompatCtx), ObjectError> {
    let resolved = resolve(engine)
        .ok_or_else(|| engine_error(format!("Window.{member}: compat context is not bound")))?;
    let ctx = resolved.ctx();
    Ok((resolved, ctx))
}

/// The attached engine scene.
fn scene<'a>(ctx: &CompatCtx) -> Result<&'a crate::engine_api::Scene, ObjectError> {
    // SAFETY: the host keeps the attached scene alive for the binding's
    // lifetime and the VM is single-threaded.
    let ptr = unsafe { ctx.services() }
        .scene()
        .ok_or_else(|| engine_error("windowEx: no scene attached"))?;
    // SAFETY: see above.
    Ok(unsafe { &*ptr })
}

/// `!!value.AsInteger()`: reals truncate, strings parse a leading number,
/// objects and octets raise the variant conversion error.
fn as_integer(value: &Variant) -> Result<i64, ObjectError> {
    match value {
        Variant::Void => Ok(0),
        Variant::Integer(number) => Ok(*number),
        Variant::Real(number) => Ok(*number as i64),
        Variant::String(text) => Ok(crate::natives::tjsnum::tjs_string_to_integer(
            &text.to_string(),
        )),
        Variant::Object(_) | Variant::Octet(_) => Err(engine_error(
            "cannot convert this value to an integer (variant conversion error)",
        )),
    }
}

/// `!!value.AsInteger()`.
fn as_bool(value: &Variant) -> Result<bool, ObjectError> {
    Ok(as_integer(value)? != 0)
}

/// The text form a name argument takes.
fn value_text(value: &Variant) -> String {
    match value {
        Variant::String(text) => text.to_string(),
        Variant::Integer(number) => number.to_string(),
        Variant::Real(number) => number.to_string(),
        Variant::Void | Variant::Object(_) | Variant::Octet(_) => String::new(),
    }
}

/// A retained script object as a member result.
fn detached_variant(host: &Tjs2Engine, value: DetachedValue) -> Result<Variant, ObjectError> {
    let handle = CHandle::new(Rc::new(host.share()), value)?;
    Ok(Variant::Object(Closure::bound(Rc::new(handle))))
}

/// TJS `null` as a member result.
fn null_object() -> Variant {
    Variant::Object(Closure::null())
}

/// Retain an object argument on the engine, whether the engine or the runtime
/// holds it.
fn retain_object(
    host: &Tjs2Engine,
    globals: &SharedGlobals,
    value: &Variant,
    what: &str,
) -> Result<DetachedValue, ObjectError> {
    let Variant::Object(closure) = value else {
        return Err(engine_error(format!("{what}: the value is not an object")));
    };
    let object = closure
        .object()
        .ok_or_else(|| engine_error(format!("{what}: the value is not an object")))?;
    match object.engine_id() {
        Some(id) => host
            .duplicate_retained(id)
            .map_err(|error| engine_error(format!("{what}: {error}"))),
        None => retain_host_object(host, object, globals)
            .map_err(|error| engine_error(format!("{what}: {error}"))),
    }
}

/// Whether `value` is a `Layer` object.
fn is_layer(host: &Tjs2Engine, value: &Variant, what: &str) -> Result<bool, ObjectError> {
    let Variant::Object(closure) = value else {
        return Ok(false);
    };
    let Some(object) = closure.object() else {
        return Ok(false);
    };
    let retained = host
        .retain_rust_object(Rc::clone(object))
        .map_err(|error| engine_error(format!("{what}: {error}")))?;
    let RetainedValue::Object(retained) = retained else {
        return Ok(false);
    };
    Ok(
        crate::CompatCtx::native_instance_id(host, retained.raw_id(), &["Layer"])
            .map_err(engine_error)?
            .is_some(),
    )
}

// ---------------------------------------------------------------------------
// The window rectangle
// ---------------------------------------------------------------------------

/// The window rectangle as the `{x, y, w, h}` dictionary the plugin returns.
fn window_rect(
    engine: *mut c_void,
    payload: &WindowInst,
    what: &str,
) -> Result<Variant, ObjectError> {
    let (resolved, ctx) = bind(engine, what)?;
    let host = resolved.engine();
    let (width, height) = match payload.scene_id() {
        Some(id) => scene(&ctx)?
            .window(id)
            .map_or((0, 0), |window| (window.inner_size.0, window.inner_size.1)),
        None => (0, 0),
    };
    let dict = crate::natives::construct::dictionary(host)
        .map_err(|error| engine_error(format!("{what}: {error}")))?;
    let entries: [(&str, i64); 4] = [
        ("x", i64::from(payload.left())),
        ("y", i64::from(payload.top())),
        ("w", i64::from(width)),
        ("h", i64::from(height)),
    ];
    for (key, value) in entries {
        host.set_member(dict.raw_id(), key, &TjsValue::Integer(value))
            .map_err(|error| engine_error(format!("{what}: {error}")))?;
    }
    detached_variant(host, dict)
}

// ---------------------------------------------------------------------------
// Per-window flags
// ---------------------------------------------------------------------------

/// A `Window` boolean property backed by the plugin's per-window flags.
fn ex_flag_property(read: fn(&WindowInst) -> bool, write: fn(&mut WindowInst, bool)) -> MemberFn {
    native_seam::property::<WindowInst>(
        move |payload| Ok(Variant::Integer(i64::from(read(payload)))),
        Some(
            move |payload: &mut WindowInst, value: &Variant| -> Result<Variant, ObjectError> {
                write(payload, as_bool(value)?);
                Ok(Variant::Void)
            },
        ),
        class_only,
    )
}

/// `Window.exSystemMenu` — the stored system-menu object, or `null`.
fn ex_system_menu_get(engine: *mut c_void, payload: &WindowInst) -> Result<Variant, ObjectError> {
    let (resolved, _ctx) = bind(engine, "exSystemMenu")?;
    let host = resolved.engine();
    let Some(stored) = payload.ex.sys_menu.as_ref() else {
        return Ok(null_object());
    };
    let duplicate = host
        .duplicate_retained(stored.raw_id())
        .map_err(|error| engine_error(format!("Window.exSystemMenu: {error}")))?;
    detached_variant(host, duplicate)
}

/// `Window.exSystemMenu = value` — store an object, or clear it with `null`.
fn ex_system_menu_set(
    engine: *mut c_void,
    payload: &mut WindowInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let (resolved, ctx) = bind(engine, "exSystemMenu")?;
    let host = resolved.engine();
    let globals = services(&ctx).script_globals();
    let stored = match value {
        // `null` is an object-typed value with no pointer, so it clears the
        // stored menu.
        Variant::Object(closure) if closure.is_null() => None,
        Variant::Object(_) => Some(retain_object(host, &globals, value, "Window.exSystemMenu")?),
        _ => {
            return Err(engine_error(
                "Window.exSystemMenu: the value must be an object or null",
            ));
        }
    };
    payload.ex.sys_menu = stored;
    Ok(Variant::Void)
}

/// `Window.setOverlayBitmap(bitmap)` — store a `Layer` as the overlay.
fn set_overlay_bitmap(
    engine: *mut c_void,
    payload: &mut WindowInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let (resolved, ctx) = bind(engine, "setOverlayBitmap")?;
    let Some(value) = arguments.first() else {
        // With no argument the call returns unchanged.
        return Ok(Variant::Void);
    };
    if !matches!(value, Variant::Object(_)) {
        // The non-object kinds name no overlay.
        return Ok(Variant::Void);
    }
    let host = resolved.engine();
    if !is_layer(host, value, "Window.setOverlayBitmap")? {
        return Err(engine_error(
            "Window.setOverlayBitmap: the argument must be a Layer",
        ));
    }
    let globals = services(&ctx).script_globals();
    payload.ex.overlay = Some(retain_object(
        host,
        &globals,
        value,
        "Window.setOverlayBitmap",
    )?);
    Ok(Variant::Void)
}

// ---------------------------------------------------------------------------
// Message hooks and notifications
// ---------------------------------------------------------------------------

/// `Window.setMessageHook([on[, message]])` — set the all-messages flag and
/// answer the flag the hook reports.
fn set_message_hook(
    engine: *mut c_void,
    payload: &mut WindowInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let (_resolved, _ctx) = bind(engine, "setMessageHook")?;
    let on = match arguments.first() {
        Some(value) => as_bool(value)?,
        None => false,
    };
    let enabled = match arguments.get(1) {
        Some(second) => {
            // A string names a notification; anything else converts like an
            // integer.
            let number = match second {
                Variant::String(text) => notifications::number_for(&text.to_string()).unwrap_or(-1),
                _ => as_integer(second)?,
            };
            if !(0..MESSAGE_HOOK_LIMIT).contains(&number) {
                return Err(engine_error(
                    "Window.setMessageHook: message number out of range",
                ));
            }
            // The one-message form reports the flag without changing it.
            payload.ex.message_hook_all
        }
        None => {
            payload.ex.message_hook_all = on;
            payload.ex.message_hook_all
        }
    };
    Ok(Variant::Integer(i64::from(enabled)))
}

/// `Window.getNotificationNum(name)` — the message number a name denotes
/// (`-1` for an unknown name).
fn get_notification_num(arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let Some(name) = arguments.first() else {
        return Err(engine_error(
            "Window.getNotificationNum requires 1 argument",
        ));
    };
    let number = notifications::number_for(&value_text(name)).unwrap_or(-1);
    Ok(Variant::Integer(number))
}

/// `Window.getNotificationName(number)` — the name a message number denotes
/// (empty for an unknown number).
fn get_notification_name(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let (_resolved, _ctx) = bind(engine, "getNotificationName")?;
    let Some(number) = arguments.first() else {
        return Err(engine_error(
            "Window.getNotificationName requires 1 argument",
        ));
    };
    let number = as_integer(number)?;
    let name = notifications::name_for(number).unwrap_or("");
    Ok(Variant::String(TjsString::from(name)))
}

/// `Window.registerExEvent()` — probe the extended handler names on the
/// script object.
///
/// The results are not kept: this host has no native window message
/// dispatcher to deliver the extended events through.
fn register_ex_event(objthis: Option<&dyn Dispatch>) {
    let Some(object) = objthis else {
        return;
    };
    for name in EX_EVENT_HANDLERS {
        drop(object.prop_get(&TjsString::from(name), MemberFlags::NONE, None));
    }
}

// ---------------------------------------------------------------------------
// The class constants
// ---------------------------------------------------------------------------

/// The non-client hit-test constants `windowEx.dll` publishes on `Window`.
const NON_CLIENT_CONSTANTS: [(&str, i64); 24] = [
    ("nchtError", 65534),
    ("nchtTransparent", 65535),
    ("nchtNoWhere", 0),
    ("nchtClient", 1),
    ("nchtCaption", 2),
    ("nchtSysMenu", 3),
    ("nchtSize", 4),
    ("nchtGrowBox", 4),
    ("nchtMenu", 5),
    ("nchtHScroll", 6),
    ("nchtVScroll", 7),
    ("nchtMinButton", 8),
    ("nchtReduce", 8),
    ("nchtMaxButton", 9),
    ("nchtZoom", 9),
    ("nchtLeft", 10),
    ("nchtRight", 11),
    ("nchtTop", 12),
    ("nchtTopLeft", 13),
    ("nchtTopRight", 14),
    ("nchtBottom", 15),
    ("nchtBottomLeft", 16),
    ("nchtBottomRight", 17),
    ("nchtBorder", 18),
];

/// `Window._Notifications` — the two-way bare-name/value dictionary.
fn notifications_member(engine: &Tjs2Engine) -> Result<MemberFn, CompatError> {
    let dictionary = notifications::build_dictionary(engine)
        .map_err(|error| CompatError::Register(format!("windowEx._Notifications: {error}")))?;
    let RetainedValue::Object(dictionary) = dictionary else {
        return Err(CompatError::Register(
            "windowEx._Notifications: the dictionary is not an object".into(),
        ));
    };
    let value = detached_variant(engine, dictionary)
        .map_err(|error| CompatError::Register(format!("windowEx._Notifications: {error:?}")))?;
    Ok(native_seam::class_property(
        move || Ok(value.clone()),
        None::<fn(&Variant) -> Result<Variant, ObjectError>>,
    ))
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

/// Register the `Window` members and class constants `windowEx.dll` adds.
pub(super) fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let engine = unsafe { ctx.engine() };
    let raw = engine.raw() as *mut c_void;
    let globals = services(ctx).script_globals();
    let add_member = |name: &'static str, function: MemberFn| {
        registry::add_member(&globals, "Window", name, function).map_err(|error| {
            CompatError::Register(format!("windowEx: could not add Window.{name}: {error}"))
        })
    };

    // The window actions that are inert on this host.
    for name in [
        "minimize",
        "maximize",
        "showRestore",
        "resetWindowIcon",
        "setWindowIcon",
        "bringTo",
        "sendToBack",
    ] {
        add_member(name, inert_member(raw, name))?;
    }
    add_member("focusMenuByKey", focus_menu_by_key(raw))?;
    add_member("getWindowRect", rect_member(raw, "getWindowRect"))?;
    add_member("getClientRect", rect_member(raw, "getClientRect"))?;
    add_member("getNormalRect", rect_member(raw, "getNormalRect"))?;
    add_member("setOverlayBitmap", overlay_member(raw))?;
    add_member("ncHitTest", nc_hit_test(raw))?;
    add_member("setMessageHook", message_hook_member(raw))?;
    add_member("registerExEvent", ex_event_member())?;
    add_member("getNotificationNum", notification_num_member())?;
    add_member("getNotificationName", notification_name_member(raw))?;

    add_member(
        "disableResize",
        ex_flag_property(
            |payload| payload.ex.disable_resize,
            |payload, value| payload.ex.disable_resize = value,
        ),
    )?;
    add_member(
        "enableNCMouseEvent",
        ex_flag_property(
            |payload| payload.ex.enable_nc_mouse_event,
            |payload, value| payload.ex.enable_nc_mouse_event = value,
        ),
    )?;
    add_member("exSystemMenu", system_menu_member(raw))?;
    add_member("maximized", zoom_state_member(raw, "maximized"))?;
    add_member("minimized", zoom_state_member(raw, "minimized"))?;

    for &(name, value) in NON_CLIENT_CONSTANTS.iter() {
        add_member(
            name,
            native_seam::value(move |_class| Variant::Integer(value)),
        )?;
    }
    add_member("_Notifications", notifications_member(engine)?)?;
    Ok(())
}

/// One inert window action: accepted with any argument count.
fn inert_member(engine: *mut c_void, name: &'static str) -> MemberFn {
    native_seam::instance(move |_payload: &mut WindowInst, _arguments, _objthis| {
        let (_resolved, _ctx) = bind(engine, name)?;
        Ok(Variant::Void)
    })
}

/// `Window.focusMenuByKey(key)` — accepted; the first parameter is required.
fn focus_menu_by_key(engine: *mut c_void) -> MemberFn {
    native_seam::instance(move |_payload: &mut WindowInst, arguments, _objthis| {
        if arguments.is_empty() {
            return Err(engine_error("Window.focusMenuByKey requires 1 argument"));
        }
        let (_resolved, _ctx) = bind(engine, "focusMenuByKey")?;
        Ok(Variant::Void)
    })
}

/// `Window.getWindowRect()` / `getClientRect()` / `getNormalRect()`.
fn rect_member(engine: *mut c_void, name: &'static str) -> MemberFn {
    native_seam::instance(move |payload: &mut WindowInst, _arguments, _objthis| {
        window_rect(engine, payload, name)
    })
}

/// `Window.setOverlayBitmap(bitmap)`.
fn overlay_member(engine: *mut c_void) -> MemberFn {
    native_seam::instance(move |payload: &mut WindowInst, arguments, _objthis| {
        set_overlay_bitmap(engine, payload, arguments)
    })
}

/// `Window.ncHitTest(x, y)` — accepted; two parameters are required.
fn nc_hit_test(engine: *mut c_void) -> MemberFn {
    native_seam::instance(move |_payload: &mut WindowInst, arguments, _objthis| {
        if arguments.len() < 2 {
            return Err(engine_error("Window.ncHitTest requires 2 arguments"));
        }
        let (_resolved, _ctx) = bind(engine, "ncHitTest")?;
        Ok(Variant::Void)
    })
}

/// `Window.setMessageHook([on[, message]])`.
fn message_hook_member(engine: *mut c_void) -> MemberFn {
    native_seam::instance(move |payload: &mut WindowInst, arguments, _objthis| {
        set_message_hook(engine, payload, arguments)
    })
}

/// `Window.registerExEvent()`.
fn ex_event_member() -> MemberFn {
    native_seam::instance(|_payload: &mut WindowInst, _arguments, objthis| {
        register_ex_event(objthis);
        Ok(Variant::Void)
    })
}

/// `Window.getNotificationNum(name)`.
fn notification_num_member() -> MemberFn {
    native_seam::instance(|_payload: &mut WindowInst, arguments, _objthis| {
        get_notification_num(arguments)
    })
}

/// `Window.getNotificationName(number)`.
fn notification_name_member(engine: *mut c_void) -> MemberFn {
    native_seam::instance(move |_payload: &mut WindowInst, arguments, _objthis| {
        get_notification_name(engine, arguments)
    })
}

/// `Window.exSystemMenu`.
fn system_menu_member(engine: *mut c_void) -> MemberFn {
    native_seam::property::<WindowInst>(
        move |payload| ex_system_menu_get(engine, payload),
        Some(
            move |payload: &mut WindowInst, value: &Variant| -> Result<Variant, ObjectError> {
                ex_system_menu_set(engine, payload, value)
            },
        ),
        class_only,
    )
}

/// `Window.maximized` / `Window.minimized` — this host has no zoomed or iconic
/// window state, so both read `false` and their setters are inert.
fn zoom_state_member(engine: *mut c_void, name: &'static str) -> MemberFn {
    native_seam::property::<WindowInst>(
        |_payload| Ok(Variant::Integer(0)),
        Some(
            move |_payload: &mut WindowInst, _value: &Variant| -> Result<Variant, ObjectError> {
                let (_resolved, _ctx) = bind(engine, name)?;
                Ok(Variant::Void)
            },
        ),
        class_only,
    )
}
