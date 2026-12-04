//! `System` static members added by `windowEx.dll`.
//!
//! Reference `WindowEx.cpp` (`struct System`): `getDisplayMonitors`,
//! `getMonitorInfo`, `getCursorPos`, `setCursorPos`, `getSystemMetrics`,
//! `readEnvValue`, `expandEnvString`, `setApplicationIcon`,
//! `setIconicPreview`, `getDoubleClickTime`, `breathe`, `isBreathing`,
//! `getAboutString`, `getCPUType`. (`clearGraphicCache` already exists on the
//! core `System` class and is intentionally not re-registered.)
//!
//! The display-monitor, cursor, system-metric, environment and icon facts are
//! host facts: they go through the [`crate::host`](super::host) closure seam
//! and raise a typed error until the host installs one.
//!
//! Each monitor returned by `getDisplayMonitors`/`getMonitorInfo` is a
//! dictionary carrying `primary`, `monitor` and `work`, where `monitor` and
//! `work` are `{x, y, w, h}` sub-dictionaries. The vendored
//! `reference/cpp/plugins/windowEx.cpp:1424-1435` stubs both bodies, so the
//! shipped `k2compat/k2compat_deskinfo.tjs` and
//! `k2compat/k2compat_scrinfo.tjs` are the shape's oracle.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::rc::Rc;

use tjs::vm::runtime::bridge::{CHandle, retain_host_object};
use tjs::vm::runtime::natives::registry;
use tjs::vm::runtime::object::ObjectError;
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{DetachedValue, RetainedValue, Tjs2Engine, TjsValue};

use crate::natives::construct;
use crate::script::{ScriptOptions, ScriptScope};
use crate::{CompatCtx, CompatError, CompatServices};

use super::host;
use super::util::{as_bool, as_integer, is_object, resolve};
use crate::native_util::{engine_error, variant_string};

/// The monitor rectangle tuple shared with the host seam.
type MonitorRect = (i32, i32, i32, i32, i32, i32, i32, i32, bool);

/// A member body that receives the engine pointer and owned arguments.
type SystemMethod = fn(*mut c_void, &[Variant]) -> Result<Variant, ObjectError>;

/// Build a TJS array of monitor dictionaries from the host tuples.
fn monitors_to_array(
    engine: &Tjs2Engine,
    monitors: &[MonitorRect],
) -> Result<DetachedValue, String> {
    let array = construct::array(engine).map_err(|error| {
        format!("System.getDisplayMonitors: cannot build the result array: {error}")
    })?;
    for (index, monitor) in monitors.iter().enumerate() {
        let dict = super::util::make_dict(engine, "System.getDisplayMonitors")?;
        write_monitor(engine, dict.raw_id(), *monitor)?;
        let dict_id = dict.raw_id();
        // The retention is consumed by `set_member` (see `metrics_lookup`).
        std::mem::forget(dict);
        engine.set_member(
            array.raw_id(),
            &index.to_string(),
            &TjsValue::Retained(dict_id.as_ptr() as u64),
        )?;
    }
    Ok(array)
}

/// The `System.metrics` lookup the reference performs inside
/// `getSystemMetrics`.
///
/// The reference *ensures* the `System.metrics` dictionary exists on every
/// call (`reference/cpp/plugins/windowEx.cpp:1466-1476` — a `TJS_MEMBERENSURE`
/// write that scripts can observe afterwards), then reads the **uppercased**
/// key with `getIntValue(key, -1)` and treats a negative reading as
/// `TJS_E_INVALIDPARAM` (`windowEx.cpp:1478-1481`). A missing key reads as
/// `Ok(None)` so the caller can fall through to the host seam.
fn metrics_lookup(ctx: &CompatCtx, key: &str, what: &str) -> Result<Option<i64>, String> {
    // SAFETY: `ctx` is only created for a bound, live engine.
    let engine = unsafe { ctx.engine() };
    // Distinguish "absent" (create it, like `PropGet(MEMBERMUSTEXIST)`
    // failing at `windowEx.cpp:1468-1476`) from "present but not a
    // dictionary" (the reference leaves it alone and the key misses).
    let scripts = ScriptScope::new(engine, ctx);
    let (present, existing) =
        match scripts.evaluate("System.metrics", what, ScriptOptions::default()) {
            Ok(RetainedValue::Object(object)) => (true, Some(object)),
            Ok(RetainedValue::Value(_)) => (true, None),
            Err(_) => (false, None),
        };
    if !present {
        let system = match scripts
            .evaluate("System", what, ScriptOptions::default())
            .map_err(|error| error.to_string())?
        {
            RetainedValue::Object(object) => object,
            RetainedValue::Value(_) => return Err(format!("{what}: System is not an object")),
        };
        let new_dict = super::util::make_dict(engine, what)?;
        let dict_id = new_dict.raw_id();
        // The retention is consumed by `set_member`; forget it *before* the
        // write so an error path cannot release it twice.
        std::mem::forget(new_dict);
        engine.set_member(
            system.raw_id(),
            "metrics",
            &TjsValue::Retained(dict_id.as_ptr() as u64),
        )?;
        return Ok(None);
    }
    let Some(dict) = existing else {
        return Ok(None);
    };
    let found = match engine.member(dict.raw_id(), key) {
        Ok(TjsValue::Integer(value)) => Some(value),
        Ok(TjsValue::Real(value)) => Some(value as i64),
        _ => None,
    };
    Ok(found.filter(|value| *value >= 0))
}

/// Write an `{x, y, w, h}` rectangle into a dictionary object.
fn write_rect(
    engine: &Tjs2Engine,
    dict: tjs::Tjs2ValueId,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
) -> Result<(), String> {
    for (key, value) in [
        ("x", TjsValue::Integer(i64::from(x))),
        ("y", TjsValue::Integer(i64::from(y))),
        ("w", TjsValue::Integer(i64::from(w))),
        ("h", TjsValue::Integer(i64::from(h))),
    ] {
        engine.set_member(dict, key, &value)?;
    }
    Ok(())
}

/// Write one monitor tuple into a dictionary object as the nested shape the
/// shipped `k2compat/k2compat_deskinfo.tjs:22-25` and `:43-46` read: a
/// `primary` flag plus `monitor` and `work` sub-dictionaries, each
/// `{x, y, w, h}`. The work rectangle is derived from the L1 work bounds and
/// the monitor rectangle from the full bounds.
fn write_monitor(
    engine: &Tjs2Engine,
    dict: tjs::Tjs2ValueId,
    monitor: MonitorRect,
) -> Result<(), String> {
    let (left, top, right, bottom, wl, wt, wr, wb, primary) = monitor;
    let monitor_w = right
        .checked_sub(left)
        .ok_or("windowEx monitor rectangle: width overflows")?;
    let monitor_h = bottom
        .checked_sub(top)
        .ok_or("windowEx monitor rectangle: height overflows")?;
    let work_w = wr
        .checked_sub(wl)
        .ok_or("windowEx work rectangle: width overflows")?;
    let work_h = wb
        .checked_sub(wt)
        .ok_or("windowEx work rectangle: height overflows")?;
    for (key, x, y, w, h) in [
        ("monitor", left, top, monitor_w, monitor_h),
        ("work", wl, wt, work_w, work_h),
    ] {
        let sub = super::util::make_dict(engine, "windowEx monitor rectangle")?;
        write_rect(engine, sub.raw_id(), x, y, w, h)?;
        let id = sub.raw_id();
        // The write consumes the retention; forget the guard first so an
        // error path cannot release it twice.
        std::mem::forget(sub);
        engine.set_member(dict, key, &TjsValue::Retained(id.as_ptr() as u64))?;
    }
    engine.set_member(dict, "primary", &TjsValue::Integer(i64::from(primary)))?;
    Ok(())
}

/// A dictionary holding one monitor.
fn monitor_dict(
    resolved: &crate::binding::Resolved,
    monitor: MonitorRect,
    what: &str,
) -> Result<Variant, ObjectError> {
    let engine = resolved.engine();
    let dict = super::util::make_dict(engine, what).map_err(engine_error)?;
    write_monitor(engine, dict.raw_id(), monitor)
        .map_err(|error| engine_error(format!("{what}: {error}")))?;
    object_variant(engine, dict)
}

/// A `(x, y)` dictionary.
fn point_dict(
    resolved: &crate::binding::Resolved,
    point: (i32, i32),
    what: &str,
) -> Result<Variant, ObjectError> {
    let engine = resolved.engine();
    let dict = super::util::make_dict(engine, what).map_err(engine_error)?;
    for (key, value) in [
        ("x", TjsValue::Integer(i64::from(point.0))),
        ("y", TjsValue::Integer(i64::from(point.1))),
    ] {
        engine
            .set_member(dict.raw_id(), key, &value)
            .map_err(|error| engine_error(format!("{what}: {error}")))?;
    }
    object_variant(engine, dict)
}

// ---------------------------------------------------------------------------
// `getMonitorInfo` argument forms
// ---------------------------------------------------------------------------

/// The monitor lookup `System.getMonitorInfo` performs, mirroring the Win32
/// `MonitorFrom*` calls the shipped Windows `windowEx.dll` makes.
enum MonitorTarget {
    /// No arguments: the primary monitor.
    Primary,
    /// `MonitorFromPoint(flag, x, y)`.
    Point { nearest: bool, x: i32, y: i32 },
    /// `MonitorFromWindow`/`MonitorFromRect`: `rect` is `(left, top, right,
    /// bottom)`.
    Rect {
        nearest: bool,
        rect: (i32, i32, i32, i32),
    },
}

/// Map the `getMonitorInfo` script arguments onto a [`MonitorTarget`].
///
/// The shipped Windows plugin accepts `()`, `(flag, window)`, `(flag, x, y)`
/// and `(flag, x, y, w, h)`, and rejects every other count with
/// `TJS_E_BADPARAMCOUNT`. The first argument is the `MonitorFrom*` fallback
/// flag: truthy selects `MONITOR_DEFAULTTONEAREST`, falsy
/// `MONITOR_DEFAULTTONULL`.
fn monitor_target(
    resolved: &crate::binding::Resolved,
    arguments: &[Variant],
) -> Result<MonitorTarget, String> {
    let engine = resolved.engine();
    let ctx = resolved.ctx();
    let services = crate::native_util::services(&ctx);
    match arguments.len() {
        0 => Ok(MonitorTarget::Primary),
        2 => {
            let nearest = as_bool(&arguments[0])?;
            if !is_object(&arguments[1]) {
                return Err("the window argument must be an object".into());
            }
            let left = window_member(engine, services, &arguments[1], "left")?;
            let top = window_member(engine, services, &arguments[1], "top")?;
            let width = window_member(engine, services, &arguments[1], "width")?;
            let height = window_member(engine, services, &arguments[1], "height")?;
            let right = left
                .checked_add(width)
                .ok_or("window right edge overflows")?;
            let bottom = top
                .checked_add(height)
                .ok_or("window bottom edge overflows")?;
            Ok(MonitorTarget::Rect {
                nearest,
                rect: (left, top, right, bottom),
            })
        }
        3 => Ok(MonitorTarget::Point {
            nearest: as_bool(&arguments[0])?,
            x: as_i32(as_integer(&arguments[1])?, "x")?,
            y: as_i32(as_integer(&arguments[2])?, "y")?,
        }),
        5 => {
            let nearest = as_bool(&arguments[0])?;
            let x = as_i32(as_integer(&arguments[1])?, "x")?;
            let y = as_i32(as_integer(&arguments[2])?, "y")?;
            let width = as_i32(as_integer(&arguments[3])?, "width")?;
            let height = as_i32(as_integer(&arguments[4])?, "height")?;
            let right = x
                .checked_add(width)
                .ok_or("rectangle right edge overflows")?;
            let bottom = y
                .checked_add(height)
                .ok_or("rectangle bottom edge overflows")?;
            Ok(MonitorTarget::Rect {
                nearest,
                rect: (x, y, right, bottom),
            })
        }
        _ => Err("requires 0, 2, 3 or 5 arguments".into()),
    }
}

/// A retained object as the value a member answers.
fn object_variant(engine: &Tjs2Engine, object: DetachedValue) -> Result<Variant, ObjectError> {
    let handle = CHandle::new(Rc::new(engine.share()), object)?;
    Ok(Variant::Object(Closure::bound(Rc::new(handle))))
}

/// Retain the object an argument names.
fn argument_object(
    engine: &Tjs2Engine,
    services: &CompatServices,
    value: &Variant,
    what: &str,
) -> Result<DetachedValue, String> {
    let Variant::Object(closure) = value else {
        return Err(format!("{what}: the argument is not an object"));
    };
    let object = closure
        .object()
        .ok_or_else(|| format!("{what}: the argument is not an object"))?;
    match object.engine_id() {
        Some(id) => engine.duplicate_retained(id),
        // An object the Rust side owns is anchored in the script scope so the
        // engine can name it.
        None => retain_host_object(engine, object, &services.script_globals())
            .map_err(|error| error.to_string()),
    }
}

/// Read an integer member from a window argument.
fn window_member(
    engine: &Tjs2Engine,
    services: &CompatServices,
    value: &Variant,
    name: &str,
) -> Result<i32, String> {
    let object = argument_object(engine, services, value, "windowEx")?;
    let integer = match engine.member(object.raw_id(), name) {
        Ok(TjsValue::Integer(value)) => value,
        Ok(TjsValue::Real(value)) => value as i64,
        Ok(_) | Err(_) => 0,
    };
    as_i32(integer, name)
}

/// Narrow a script integer to the 32-bit coordinates the reference uses.
fn as_i32(value: i64, what: &str) -> Result<i32, String> {
    i32::try_from(value).map_err(|_| format!("{what} is out of range"))
}

/// Resolve a [`MonitorTarget`] against the host's monitor list the way the
/// Win32 `MonitorFrom*` functions do.
fn resolve_monitor(target: MonitorTarget, monitors: &[MonitorRect]) -> Option<MonitorRect> {
    match target {
        MonitorTarget::Primary => monitors.iter().find(|monitor| monitor.8).copied(),
        MonitorTarget::Point { nearest, x, y } => {
            let found = monitors
                .iter()
                .find(|monitor| contains(monitor, x, y))
                .copied();
            or_nearest(found, nearest, monitors, |monitor| {
                point_distance_sq(monitor, x, y)
            })
        }
        MonitorTarget::Rect { nearest, rect } => {
            let found = monitors
                .iter()
                .filter_map(|monitor| {
                    let area = intersection_area(monitor, rect);
                    (area > 0).then_some((area, monitor))
                })
                .max_by_key(|(area, _)| *area)
                .map(|(_, monitor)| *monitor);
            or_nearest(found, nearest, monitors, |monitor| {
                rect_distance_sq(monitor, rect)
            })
        }
    }
}

/// Keep `found`, or fall back to the nearest candidate when `nearest`.
fn or_nearest(
    found: Option<MonitorRect>,
    nearest: bool,
    monitors: &[MonitorRect],
    distance: impl Fn(&MonitorRect) -> i64,
) -> Option<MonitorRect> {
    found.or_else(|| {
        if nearest {
            monitors
                .iter()
                .min_by_key(|monitor| distance(monitor))
                .copied()
        } else {
            None
        }
    })
}

/// Whether `(x, y)` lies inside a monitor's full bounds.
fn contains(monitor: &MonitorRect, x: i32, y: i32) -> bool {
    x >= monitor.0 && x < monitor.2 && y >= monitor.1 && y < monitor.3
}

/// The squared distance from `(x, y)` to a monitor's full bounds.
fn point_distance_sq(monitor: &MonitorRect, x: i32, y: i32) -> i64 {
    let dx = axis_distance(i64::from(x), i64::from(monitor.0), i64::from(monitor.2));
    let dy = axis_distance(i64::from(y), i64::from(monitor.1), i64::from(monitor.3));
    dx * dx + dy * dy
}

/// The area of the intersection of a monitor's full bounds with `rect`.
fn intersection_area(monitor: &MonitorRect, rect: (i32, i32, i32, i32)) -> i64 {
    let left = i64::from(monitor.0).max(i64::from(rect.0));
    let top = i64::from(monitor.1).max(i64::from(rect.1));
    let right = i64::from(monitor.2).min(i64::from(rect.2));
    let bottom = i64::from(monitor.3).min(i64::from(rect.3));
    let width = (right - left).max(0);
    let height = (bottom - top).max(0);
    width * height
}

/// The squared distance between a monitor's full bounds and `rect`.
fn rect_distance_sq(monitor: &MonitorRect, rect: (i32, i32, i32, i32)) -> i64 {
    let dx = interval_distance(
        i64::from(monitor.0),
        i64::from(monitor.2),
        i64::from(rect.0),
        i64::from(rect.2),
    );
    let dy = interval_distance(
        i64::from(monitor.1),
        i64::from(monitor.3),
        i64::from(rect.1),
        i64::from(rect.3),
    );
    dx * dx + dy * dy
}

/// The gap between `point` and the interval `[min, max]` (zero when inside).
fn axis_distance(point: i64, min: i64, max: i64) -> i64 {
    if point < min {
        min - point
    } else if point > max {
        point - max
    } else {
        0
    }
}

/// The gap between the intervals `[a_min, a_max]` and `[b_min, b_max]`.
fn interval_distance(a_min: i64, a_max: i64, b_min: i64, b_max: i64) -> i64 {
    if a_max < b_min {
        b_min - a_max
    } else if b_max < a_min {
        a_min - b_max
    } else {
        0
    }
}

// ---------------------------------------------------------------------------
// Callbacks (static native signature)
// ---------------------------------------------------------------------------

fn sys_get_display_monitors(
    engine: *mut c_void,
    _arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.getDisplayMonitors: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    // SAFETY: `resolve` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let Some(result) = host::display_monitors(services) else {
        return Err(engine_error(
            "System.getDisplayMonitors: no host display-monitor provider is installed",
        ));
    };
    let monitors =
        result.map_err(|error| engine_error(format!("System.getDisplayMonitors: {error}")))?;
    let array = monitors_to_array(resolved.engine(), &monitors).map_err(engine_error)?;
    object_variant(resolved.engine(), array)
}

fn sys_get_monitor_info(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.getMonitorInfo: compat context is not bound",
        ));
    };
    let target = monitor_target(&resolved, arguments)
        .map_err(|error| engine_error(format!("System.getMonitorInfo: {error}")))?;
    let ctx = resolved.ctx();
    // SAFETY: `resolve` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let Some(result) = host::display_monitors(services) else {
        return Err(engine_error(
            "System.getMonitorInfo: no host display-monitor provider is installed",
        ));
    };
    let monitors =
        result.map_err(|error| engine_error(format!("System.getMonitorInfo: {error}")))?;
    match resolve_monitor(target, &monitors) {
        Some(monitor) => monitor_dict(&resolved, monitor, "System.getMonitorInfo"),
        None => Ok(Variant::Void),
    }
}

fn sys_get_cursor_pos(engine: *mut c_void, _arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.getCursorPos: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    // SAFETY: `resolve` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let Some(result) = host::cursor_pos(services) else {
        return Err(engine_error(
            "System.getCursorPos: no host cursor provider is installed",
        ));
    };
    match result {
        Ok(point) => point_dict(&resolved, point, "System.getCursorPos"),
        Err(error) => Err(engine_error(format!("System.getCursorPos: {error}"))),
    }
}

fn sys_set_cursor_pos(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    if arguments.len() < 2 {
        return Err(engine_error("System.setCursorPos requires 2 arguments"));
    }
    let x = as_i32(as_integer(&arguments[0]).map_err(engine_error)?, "x").map_err(engine_error)?;
    let y = as_i32(as_integer(&arguments[1]).map_err(engine_error)?, "y").map_err(engine_error)?;
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.setCursorPos: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    // SAFETY: `resolve` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    if let Some(Err(error)) = host::set_cursor_pos(services, x, y) {
        return Err(engine_error(format!("System.setCursorPos: {error}")));
    }
    Ok(Variant::Void)
}

fn sys_get_system_metrics(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.is_empty() {
        // `if(n < 1) return TJS_E_BADPARAMCOUNT;`
        // (`reference/cpp/plugins/windowEx.cpp:1450-1451`).
        return Err(engine_error("System.getSystemMetrics requires 1 argument"));
    }
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.getSystemMetrics: compat context is not bound",
        ));
    };
    if !matches!(arguments[0], Variant::String(_)) {
        // `if(p[0]->Type() != tvtString) return TJS_E_INVALIDPARAM;`
        // (`windowEx.cpp:1454-1455`).
        return Err(engine_error(
            "System.getSystemMetrics: the metric name must be a string",
        ));
    }
    let name = variant_string(&arguments[0]);
    if name.is_empty() {
        // (`windowEx.cpp:1456-1457`).
        return Err(engine_error("System.getSystemMetrics: empty metric name"));
    }
    // `key.ToUpperCase();` (`windowEx.cpp:1458`).
    let name = name.to_ascii_uppercase();
    let ctx = resolved.ctx();
    // SAFETY: `resolve` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    // The reference path: ensure `System.metrics` and read the uppercased
    // key (`windowEx.cpp:1466-1481`).
    let found = metrics_lookup(&ctx, &name, "System.getSystemMetrics")
        .map_err(|error| engine_error(format!("System.getSystemMetrics: {error}")))?;
    if let Some(value) = found {
        return Ok(Variant::Integer(value));
    }
    // Port extension: the reference would raise `TJS_E_INVALIDPARAM` for a
    // missing key; ask the host seam first (errors when nothing is installed).
    let Some(result) = host::system_metrics(services, &name) else {
        return Err(engine_error(format!(
            "System.getSystemMetrics: {name} is not in System.metrics \
             and no host system-metrics provider is installed"
        )));
    };
    result
        .map(Variant::Integer)
        .map_err(|error| engine_error(format!("System.getSystemMetrics: {error}")))
}

fn sys_read_env_value(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    if arguments.is_empty() {
        // `if(n < 1) return TJS_E_BADPARAMCOUNT;`
        // (`reference/cpp/plugins/windowEx.cpp:1487-1488`).
        return Err(engine_error("System.readEnvValue requires 1 argument"));
    }
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.readEnvValue: compat context is not bound",
        ));
    };
    if !matches!(arguments[0], Variant::String(_)) {
        // `if(p[0]->Type() != tvtString) return TJS_E_INVALIDPARAM;`
        // (`windowEx.cpp:1490-1491`).
        return Err(engine_error(
            "System.readEnvValue: the variable name must be a string",
        ));
    }
    let name = variant_string(&arguments[0]);
    if name.is_empty() {
        // (`windowEx.cpp:1492-1493`).
        return Err(engine_error("System.readEnvValue: empty variable name"));
    }
    let ctx = resolved.ctx();
    // SAFETY: `resolve` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let Some(result) = host::read_env(services, &name) else {
        return Err(engine_error(
            "System.readEnvValue: no host environment provider is installed",
        ));
    };
    match result {
        Ok(Some(value)) => Ok(Variant::String(TjsString::from(value))),
        Ok(None) => Ok(Variant::Void),
        Err(error) => Err(engine_error(format!("System.readEnvValue: {error}"))),
    }
}

fn sys_expand_env_string(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.is_empty() {
        return Err(engine_error("System.expandEnvString requires 1 argument"));
    }
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.expandEnvString: compat context is not bound",
        ));
    };
    let value = variant_string(&arguments[0]);
    let ctx = resolved.ctx();
    // SAFETY: `resolve` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let Some(result) = host::expand_env(services, &value) else {
        return Err(engine_error(
            "System.expandEnvString: no host environment provider is installed",
        ));
    };
    match result {
        Ok(expanded) => Ok(Variant::String(TjsString::from(expanded))),
        Err(error) => Err(engine_error(format!("System.expandEnvString: {error}"))),
    }
}

fn sys_set_application_icon(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    // The reference body performs no argument validation at all
    // (`reference/cpp/plugins/windowEx.cpp:1504-1507`), so any argument
    // count is accepted; without a path there is nothing to hand the host.
    if arguments.is_empty() {
        return Ok(Variant::Void);
    }
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.setApplicationIcon: compat context is not bound",
        ));
    };
    let path = variant_string(&arguments[0]);
    let ctx = resolved.ctx();
    // SAFETY: `resolve` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    if let Some(Err(error)) = host::set_application_icon(services, &path) {
        return Err(engine_error(format!("System.setApplicationIcon: {error}")));
    }
    Ok(Variant::Void)
}

fn sys_set_iconic_preview(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.is_empty() {
        // The reference signature is `setIconicPreview(bool en)`
        // (`windowEx.cpp:1509`), which ncbind enforces as a one-parameter
        // call (`reference/cpp/core/plugin/ncbind.hpp:1178`).
        return Err(engine_error("System.setIconicPreview requires 1 argument"));
    }
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.setIconicPreview: compat context is not bound",
        ));
    };
    let enabled = as_bool(&arguments[0])
        .map_err(|error| engine_error(format!("System.setIconicPreview: {error}")))?;
    let ctx = resolved.ctx();
    // SAFETY: `resolve` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let enabled = match host::set_iconic_preview(services, enabled) {
        Some(Ok(enabled)) => enabled,
        Some(Err(error)) => {
            return Err(engine_error(format!("System.setIconicPreview: {error}")));
        }
        // `static bool setIconicPreview(bool en) { return true; }`
        // (`windowEx.cpp:1509`) — true regardless of the flag.
        None => true,
    };
    Ok(Variant::Integer(i64::from(enabled)))
}

fn sys_get_double_click_time(
    engine: *mut c_void,
    _arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.getDoubleClickTime: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    // SAFETY: `resolve` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    match host::double_click_time(services) {
        Some(Ok(value)) => Ok(Variant::Integer(value)),
        Some(Err(error)) => Err(engine_error(format!("System.getDoubleClickTime: {error}"))),
        // `static tjs_int getDoubleClickTime() { return -1; }`
        // (`reference/cpp/plugins/windowEx.cpp:1422`) — the reference never
        // consults a host, so -1 is the default reading.
        None => Ok(Variant::Integer(-1)),
    }
}

fn sys_breathe(engine: *mut c_void, _arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error("System.breathe: compat context is not bound"));
    };
    let ctx = resolved.ctx();
    // SAFETY: `resolve` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    if let Some(Err(error)) = host::breathe(services) {
        return Err(engine_error(format!("System.breathe: {error}")));
    }
    Ok(Variant::Void)
}

fn sys_is_breathing(engine: *mut c_void, _arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.isBreathing: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    // SAFETY: `resolve` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let breathing = match host::is_breathing(services) {
        Some(Ok(breathing)) => breathing,
        Some(Err(error)) => {
            return Err(engine_error(format!("System.isBreathing: {error}")));
        }
        // No host breathing loop: the process is never "breathing".
        None => false,
    };
    Ok(Variant::Integer(i64::from(breathing)))
}

fn sys_get_about_string(
    engine: *mut c_void,
    _arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if resolve(engine).is_none() {
        return Err(engine_error(
            "System.getAboutString: compat context is not bound",
        ));
    }
    Ok(Variant::String(TjsString::from(concat!(
        "krkr-rs windowEx compat ",
        env!("CARGO_PKG_VERSION")
    ))))
}

fn sys_get_cpu_type(engine: *mut c_void, _arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error(
            "System.getCPUType: compat context is not bound",
        ));
    };
    let ctx = resolved.ctx();
    // SAFETY: `resolve` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    match host::cpu_type(services) {
        Some(Ok(flags)) => Ok(Variant::Integer(flags)),
        Some(Err(error)) => Err(engine_error(format!("System.getCPUType: {error}"))),
        // The reference attaches `TVPGetCPUType`, a `tjs_uint32`
        // CPU-feature bitmask (`reference/cpp/plugins/windowEx.cpp:1527`,
        // `reference/cpp/core/environ/DetectCPU.cpp:170-175`), so the result
        // is an *integer*; L3 owns no platform code, so the port reads 0
        // ("no features detected") until the host installs the real flags.
        None => Ok(Variant::Integer(0)),
    }
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

/// Register the `System` static members added by `windowEx.dll`.
pub(super) fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let raw = unsafe { ctx.engine() }.raw() as *mut c_void;
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let globals = unsafe { ctx.services() }.script_globals();
    let methods: [(&'static str, SystemMethod); 14] = [
        ("getDisplayMonitors", sys_get_display_monitors),
        ("getMonitorInfo", sys_get_monitor_info),
        ("getCursorPos", sys_get_cursor_pos),
        ("setCursorPos", sys_set_cursor_pos),
        ("getSystemMetrics", sys_get_system_metrics),
        ("readEnvValue", sys_read_env_value),
        ("expandEnvString", sys_expand_env_string),
        ("setApplicationIcon", sys_set_application_icon),
        ("setIconicPreview", sys_set_iconic_preview),
        ("getDoubleClickTime", sys_get_double_click_time),
        ("breathe", sys_breathe),
        ("isBreathing", sys_is_breathing),
        ("getAboutString", sys_get_about_string),
        ("getCPUType", sys_get_cpu_type),
    ];
    for (name, f) in methods {
        registry::add_member(
            &globals,
            "System",
            name,
            tjs::native_seam::static_member(move |_class, arguments, _objthis| f(raw, arguments)),
        )
        .map_err(|error| CompatError::Register(format!("windowEx: System.{name}: {error}")))?;
    }
    Ok(())
}
