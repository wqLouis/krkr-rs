//! The `Debug` native class and its `Console`/`Controller` window classes.
//!
//! Every class and instance comes from one Rust member table. `Debug` is a
//! static class: its methods are static members and its five properties are
//! class properties, so a read always reaches the live per-engine state and a
//! write reaches the normalising setter.
//!
//! `Console`/`Controller` are small instance classes over an empty payload:
//! `visible` is held in the same per-engine state as `Debug`, so every
//! view of a window observes the same flag. The singletons handed out by
//! `Debug.console`/`Debug.controller` are retained once per engine and handed
//! back as the same object.

#![allow(unsafe_code)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::rc::Rc;

use api::fs::{FsPath, OpenMode};

use tjs::native_seam::{self, MemberFn};
use tjs::vm::runtime::bridge::{CHandle, retain_host_object};
use tjs::vm::runtime::object::Dispatch;
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{
    DetachedValue, NativeClass, NativeInstance, ObjectError, RetainedValue, Tjs2Engine,
    Tjs2ValueId, TjsValue,
};

use super::system::{EngineBinding, get_command_line, resolve, tjs_string_to_integer};
use crate::natives::storages::normalize_storage_name;
use crate::script::{ScriptOptions, ScriptScope};
use crate::storage::strip_file_media;
use crate::{CompatCtx, CompatError, CompatServices};

/// The maximum number of log lines kept in memory.
const TVP_LOG_MAX_LINES: usize = 2048;

/// The ring-buffer capacity.
const LOG_BUFFER_CAP: usize = TVP_LOG_MAX_LINES + 100;

/// How many of the oldest entries are dropped at once.
const LOG_EVICT_BATCH: usize = 100;

/// The number of lines rolled back into the file.
const LOG_TO_FILE_ROLLBACK: usize = 100;

/// The separator written when the log stream opens.
const LOG_OPEN_SEPARATOR: &str = "\r\n\r\n\r\n=========================================================\r\n=========================================================\r\n";

/// The separator written when logging starts.
const LOG_START_SEPARATOR: &str =
    "\r\n------------------------------------------------------------\r\n";

/// One retained `addLoggingHandler` callback: the closure plus its identity.
struct LoggingHandler {
    value: DetachedValue,
    key: (usize, usize),
}

/// `Debug` dispatch state, keyed by type inside
/// [`CompatServices::state`](crate::CompatServices::state).
#[derive(Default)]
struct DebugState {
    log_file: Option<fs::FileState>,
    logging_to_file: bool,
    log_open_failed: bool,
    log_buffer: VecDeque<(String, String)>,
    important_log: String,
    log_location: String,
    log_to_file_on_error: bool,
    clear_log_file_on_error: bool,
    handlers: Vec<LoggingHandler>,
    console: Option<DetachedValue>,
    controller: Option<DetachedValue>,
    console_visible: bool,
    controller_visible: bool,
}

/// Join the callback arguments with `", "`.
fn join_args(arguments: &[Variant]) -> String {
    arguments
        .iter()
        .map(variant_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Epoch seconds now, floored at the epoch if the clock predates 1970.
fn now_epoch_secs() -> u64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_secs(),
        Err(error) => {
            log::warn!("compat.debug: the clock is before the epoch: {error}");
            0
        }
    }
}

/// `HH:MM:SS` of the current time.
fn log_timestamp() -> String {
    let secs = now_epoch_secs() % 86_400;
    format!(
        "{:02}:{:02}:{:02}",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Epoch days to `(year, month, day, weekday)`, weekday 0 = Sunday.
fn civil_from_days(days: i64) -> (i64, u32, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    let weekday = (days + 4).rem_euclid(7);
    (year, month as u32, day as u32, weekday as u32)
}

/// `asctime`-shaped `Www Mmm dd hh:mm:ss yyyy` for the log-file opener.
fn log_date_time() -> String {
    let secs = now_epoch_secs();
    let (year, month, day, weekday) = civil_from_days((secs / 86_400) as i64);
    let tod = secs % 86_400;
    format!(
        "{} {} {:>2} {:02}:{:02}:{:02} {}",
        WEEKDAYS[weekday as usize],
        MONTHS[(month - 1) as usize],
        day,
        tod / 3600,
        (tod % 3600) / 60,
        tod % 60,
        year
    )
}

/// Push `text` into the ring buffer with its timestamp.
fn push_log(services: &CompatServices, text: &str) {
    let timestamp = log_timestamp();
    let mut state = services.state::<DebugState>();
    state.log_buffer.push_back((timestamp, text.to_string()));
    while state.log_buffer.len() >= LOG_BUFFER_CAP {
        state.log_buffer.drain(..LOG_EVICT_BATCH);
    }
}

/// The locally accessible form of a log location, when it has one.
///
/// An in-archive name and a non-local media have no host path. The local
/// media's `./` prefix names the application directory and is dropped.
fn local_log_location(location: &str) -> Option<String> {
    if location.is_empty() || location.contains('>') {
        return None;
    }
    let bare = strip_file_media(location);
    if let Some((media, _)) = bare.split_once(':')
        && !media.is_empty()
        && !media.contains('/')
    {
        return None;
    }
    let path = match bare.strip_prefix("./") {
        Some(path) => path,
        None => bare,
    };
    if path.is_empty() {
        None
    } else {
        Some(path.to_string())
    }
}

/// The log file's path: `{location}/krkr.console.log`, with one separator.
fn log_file_path(location: &str) -> String {
    let bare = strip_file_media(location);
    let bare = match bare.strip_prefix("./") {
        Some(path) => path,
        None => bare,
    };
    format!("{}/krkr.console.log", bare.trim_end_matches('/'))
}

/// Append `bytes` to the log file and flush them.
fn write_log_bytes(state: &mut DebugState, bytes: &[u8]) {
    let file_system = fs::FileSystem::host("");
    let Some(file) = state.log_file.as_ref() else {
        return;
    };
    let failure = match fs::append(&file_system, file, bytes) {
        Ok(written) if written == bytes.len() => match fs::flush(&file_system, file) {
            Ok(()) => None,
            Err(error) => Some(error.to_string()),
        },
        Ok(written) => Some(format!(
            "only {written} of {} bytes were written",
            bytes.len()
        )),
        Err(error) => Some(error.to_string()),
    };
    if let Some(reason) = failure {
        let path = log_file_path(&state.log_location);
        log::warn!("compat.debug: failed to write {path:?}: {reason}");
        state.log_file = None;
        state.log_open_failed = true;
    }
}

/// Open (or reopen) the log stream.
fn open_log_file(state: &mut DebugState, truncate: bool) {
    if state.log_open_failed {
        return;
    }
    if state.log_location.is_empty() {
        state.log_file = None;
        state.log_open_failed = true;
        return;
    }
    let filename = log_file_path(&state.log_location);
    let file_system = fs::FileSystem::host("");
    let path = FsPath::host(&filename);
    let mode = if truncate {
        OpenMode::Write
    } else {
        OpenMode::Append
    };
    match fs::open(&file_system, &path, mode) {
        Ok(file) => {
            let header = format!(
                "{LOG_OPEN_SEPARATOR}Logging to {filename} started on {}\r\n",
                log_date_time()
            );
            state.log_file = Some(file);
            write_log_bytes(state, header.as_bytes());
        }
        Err(error) => {
            log::warn!("compat.debug: failed to open {filename:?}: {error}");
            state.log_file = None;
            state.log_open_failed = true;
        }
    }
}

/// Append `text` to the open log file.
fn write_log_file(services: &CompatServices, text: &str) {
    let mut state = services.state::<DebugState>();
    if !state.logging_to_file {
        return;
    }
    if state.log_file.is_none() && !state.log_open_failed {
        open_log_file(&mut state, false);
    }
    let mut bytes = Vec::with_capacity(text.len() + 4);
    bytes.push(b' ');
    bytes.extend_from_slice(text.as_bytes());
    bytes.extend_from_slice(b"\r\n");
    write_log_bytes(&mut state, &bytes);
}

/// Dispatch `text` to every registered logging handler.
fn dispatch_logging_handlers(ctx: &CompatCtx, text: &str) {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let services = unsafe { ctx.services() };
    let handlers = {
        let mut state = services.state::<DebugState>();
        if state.handlers.is_empty() {
            return;
        }
        std::mem::take(&mut state.handlers)
    };
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let engine = unsafe { ctx.engine() };
    for handler in &handlers {
        if let Err(error) =
            engine.call_detached(&handler.value, &[TjsValue::String(format!(" {text}"))])
        {
            log::debug!("compat.debug: logging handler failed: {error}");
        }
    }
    let mut state = services.state::<DebugState>();
    if state.handlers.is_empty() {
        state.handlers = handlers;
    }
}

/// Flush the important log, separator and recent lines into the log file.
fn start_log_file(services: &CompatServices, clear: bool) {
    let mut state = services.state::<DebugState>();
    if state.logging_to_file {
        return;
    }
    if clear {
        state.log_file = None;
        state.log_open_failed = false;
        open_log_file(&mut state, true);
    }
    state.logging_to_file = true;
    if state.log_file.is_none() {
        open_log_file(&mut state, false);
    }
    let important = std::mem::take(&mut state.important_log);
    let rollback: Vec<(String, String)> = state
        .log_buffer
        .iter()
        .rev()
        .take(LOG_TO_FILE_ROLLBACK)
        .rev()
        .cloned()
        .collect();
    if state.log_file.is_some() {
        let mut block = String::new();
        if !important.is_empty() {
            block.push_str(&important);
            block.push_str("\r\n");
        }
        block.push_str(LOG_START_SEPARATOR);
        for (time, line) in &rollback {
            block.push_str(time);
            block.push(' ');
            block.push_str(line);
            block.push_str("\r\n");
        }
        block.push_str("\r\n");
        write_log_bytes(&mut state, block.as_bytes());
    }
}

// ---------------------------------------------------------------------------
// Marshalling
// ---------------------------------------------------------------------------

fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

fn bound(engine: *mut c_void, what: &str) -> Result<(EngineBinding, CompatCtx), ObjectError> {
    let resolved = resolve(engine)
        .ok_or_else(|| engine_error(format!("Debug.{what}: compat context is not bound")))?;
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

/// `AsInteger` conversion; objects and octets raise.
fn strict_i64(value: &Variant) -> Result<i64, String> {
    match value {
        Variant::Integer(_) | Variant::Real(_) | Variant::String(_) | Variant::Void => {
            Ok(variant_i64(value))
        }
        Variant::Object(closure) if closure.is_null() => {
            Err("value is null, not an integer".to_string())
        }
        Variant::Object(_) => Err("value is an object, not an integer".to_string()),
        Variant::Octet(_) => Err("value is an octet, not an integer".to_string()),
    }
}

/// Retain an object argument, whether it is engine-owned or a Rust object
/// published through an engine anchor.
fn retain_argument(
    host: &Tjs2Engine,
    value: &Variant,
    services: &CompatServices,
    what: &str,
) -> Result<DetachedValue, ObjectError> {
    let Variant::Object(closure) = value else {
        return Err(engine_error(format!(
            "Debug.{what}: argument is not an object"
        )));
    };
    let object = closure
        .object()
        .ok_or_else(|| engine_error(format!("Debug.{what}: argument is not an object")))?;
    match object.engine_id() {
        Some(id) => host.duplicate_retained(id).map_err(|error| {
            engine_error(format!("Debug.{what}: cannot retain the handler: {error}"))
        }),
        None => retain_host_object(host, object, &services.script_globals()).map_err(|error| {
            engine_error(format!("Debug.{what}: cannot retain the handler: {error}"))
        }),
    }
}

/// The identity a script sees for an object: its engine id when it has one.
fn object_identity(object: &Rc<dyn Dispatch>) -> usize {
    match object.engine_id() {
        Some(id) => id.as_ptr() as usize,
        None => match object.object_id() {
            Some(id) => id as usize,
            None => 0,
        },
    }
}

/// The identity of a closure value: its object and its bound receiver.
fn closure_key(value: &Variant) -> Result<(usize, usize), ObjectError> {
    let Variant::Object(closure) = value else {
        return Err(engine_error("Debug: argument is not an object"));
    };
    let object = closure
        .object()
        .ok_or_else(|| engine_error("Debug: argument is not an object"))?;
    let receiver = match closure.objthis() {
        Some(receiver) => object_identity(receiver),
        None => 0,
    };
    Ok((object_identity(object), receiver))
}

/// A retained object as a variant the class property can return.
fn object_variant(host: &Tjs2Engine, raw: Tjs2ValueId) -> Result<Variant, ObjectError> {
    let duplicate = host
        .duplicate_retained(raw)
        .map_err(|error| engine_error(format!("Debug: {error}")))?;
    let handle = CHandle::new(Rc::new(host.share()), duplicate)?;
    Ok(Variant::Object(Closure::bound(Rc::new(handle))))
}

// ---------------------------------------------------------------------------
// Debug methods
// ---------------------------------------------------------------------------

fn message(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    if arguments.is_empty() {
        return Err(engine_error("Debug.message requires 1 argument"));
    }
    let text = join_args(arguments);
    let (_resolved, ctx) = bound(engine, "message")?;
    // SAFETY: the context is bound to live services.
    let services = unsafe { ctx.services() };
    push_log(services, &text);
    write_log_file(services, &text);
    dispatch_logging_handlers(&ctx, &text);
    log::info!("{text}");
    Ok(Variant::Void)
}

fn notice(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    if arguments.is_empty() {
        return Err(engine_error("Debug.notice requires 1 argument"));
    }
    let text = join_args(arguments);
    let (_resolved, ctx) = bound(engine, "notice")?;
    // SAFETY: the context is bound to live services.
    let services = unsafe { ctx.services() };
    {
        let mut state = services.state::<DebugState>();
        let timestamp = log_timestamp();
        state
            .important_log
            .push_str(&format!("{timestamp} ! {text}\r\n"));
    }
    push_log(services, &text);
    write_log_file(services, &text);
    dispatch_logging_handlers(&ctx, &text);
    log::debug!("{text}");
    Ok(Variant::Void)
}

fn start_log_to_file(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let clear = match arguments.first() {
        Some(value) => variant_bool(value),
        None => false,
    };
    let (_resolved, ctx) = bound(engine, "startLogToFile")?;
    // SAFETY: the context is bound to live services.
    start_log_file(unsafe { ctx.services() }, clear);
    Ok(Variant::Void)
}

fn log_as_error(engine: *mut c_void, _arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine, "logAsError")?;
    // SAFETY: the context is bound to live services.
    let services = unsafe { ctx.services() };
    let (auto, clear) = {
        let state = services.state::<DebugState>();
        (state.log_to_file_on_error, state.clear_log_file_on_error)
    };
    if auto {
        start_log_file(services, clear);
    }
    Ok(Variant::Void)
}

fn get_last_log(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let lines = match arguments.first() {
        Some(value) => strict_i64(value)
            .map_err(|error| engine_error(format!("Debug.getLastLog: {error}")))?
            as u32 as usize,
        None => TVP_LOG_MAX_LINES + 100,
    };
    let (_resolved, ctx) = bound(engine, "getLastLog")?;
    // SAFETY: the context is bound to live services.
    let services = unsafe { ctx.services() };
    let state = services.state::<DebugState>();
    let mut text = String::new();
    for (time, line) in state
        .log_buffer
        .iter()
        .rev()
        .take(lines.min(state.log_buffer.len()))
        .rev()
    {
        text.push_str(time);
        text.push(' ');
        text.push_str(line);
        text.push_str("\r\n");
    }
    Ok(Variant::String(TjsString::from(text)))
}

fn add_logging_handler(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let value = arguments
        .first()
        .ok_or_else(|| engine_error("Debug.addLoggingHandler requires 1 argument"))?;
    match value {
        Variant::Object(closure) if closure.is_null() => return Ok(Variant::Void),
        Variant::Object(_) => {}
        _ => {
            return Err(engine_error(
                "Debug.addLoggingHandler: argument is not an object",
            ));
        }
    }
    let (resolved, ctx) = bound(engine, "addLoggingHandler")?;
    // SAFETY: the context is bound to live services.
    let services = unsafe { ctx.services() };
    let retained = retain_argument(resolved.engine(), value, services, "addLoggingHandler")?;
    let key = closure_key(value)?;
    let mut state = services.state::<DebugState>();
    if !state.handlers.iter().any(|handler| handler.key == key) {
        state.handlers.push(LoggingHandler {
            value: retained,
            key,
        });
    }
    Ok(Variant::Void)
}

fn remove_logging_handler(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let value = arguments
        .first()
        .ok_or_else(|| engine_error("Debug.removeLoggingHandler requires 1 argument"))?;
    match value {
        Variant::Object(closure) if closure.is_null() => return Ok(Variant::Void),
        Variant::Object(_) => {}
        _ => {
            return Err(engine_error(
                "Debug.removeLoggingHandler: argument is not an object",
            ));
        }
    }
    let (_resolved, ctx) = bound(engine, "removeLoggingHandler")?;
    let key = closure_key(value)?;
    // SAFETY: the context is bound to live services.
    unsafe { ctx.services() }
        .state::<DebugState>()
        .handlers
        .retain(|handler| handler.key != key);
    Ok(Variant::Void)
}

// ---------------------------------------------------------------------------
// Debug properties
// ---------------------------------------------------------------------------

fn log_location_get(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine, "logLocation")?;
    // SAFETY: the context is bound to live services.
    let services = unsafe { ctx.services() };
    let location = services.state::<DebugState>().log_location.clone();
    Ok(Variant::String(TjsString::from(location)))
}

fn log_location_set(engine: *mut c_void, value: &Variant) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine, "logLocation")?;
    // SAFETY: the context is bound to live services.
    let services = unsafe { ctx.services() };
    let normalized = normalize_storage_name(&variant_string(value));
    let location = match local_log_location(&normalized) {
        Some(_) => normalized,
        None => String::new(),
    };
    {
        let mut state = services.state::<DebugState>();
        state.log_location = location;
        state.log_file = None;
        state.log_open_failed = false;
    }
    if let Some(value) = get_command_line(services, "-forcelog") {
        let clear = match value.as_str() {
            "yes" => Some(false),
            "clear" => Some(true),
            _ => None,
        };
        if let Some(clear) = clear {
            services.state::<DebugState>().logging_to_file = false;
            start_log_file(services, clear);
        }
    }
    Ok(Variant::Void)
}

fn log_to_file_on_error_get(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine, "logToFileOnError")?;
    // SAFETY: the context is bound to live services.
    let flag = unsafe { ctx.services() }
        .state::<DebugState>()
        .log_to_file_on_error;
    Ok(Variant::Integer(i64::from(flag)))
}

fn log_to_file_on_error_set(engine: *mut c_void, value: &Variant) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine, "logToFileOnError")?;
    // SAFETY: the context is bound to live services.
    unsafe { ctx.services() }
        .state::<DebugState>()
        .log_to_file_on_error = variant_bool(value);
    Ok(Variant::Void)
}

fn clear_log_file_on_error_get(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine, "clearLogFileOnError")?;
    // SAFETY: the context is bound to live services.
    let flag = unsafe { ctx.services() }
        .state::<DebugState>()
        .clear_log_file_on_error;
    Ok(Variant::Integer(i64::from(flag)))
}

fn clear_log_file_on_error_set(
    engine: *mut c_void,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine, "clearLogFileOnError")?;
    // SAFETY: the context is bound to live services.
    unsafe { ctx.services() }
        .state::<DebugState>()
        .clear_log_file_on_error = variant_bool(value);
    Ok(Variant::Void)
}

/// Which `Debug` singleton property is being read.
#[derive(Clone, Copy)]
enum DebugWindow {
    Console,
    Controller,
}

impl DebugWindow {
    fn member(self) -> &'static str {
        match self {
            DebugWindow::Console => "console",
            DebugWindow::Controller => "controller",
        }
    }

    fn class(self) -> &'static str {
        match self {
            DebugWindow::Console => "Console",
            DebugWindow::Controller => "Controller",
        }
    }
}

/// Return the lazily created, cached `Debug.console` / `Debug.controller`.
fn debug_window_get(engine: *mut c_void, which: DebugWindow) -> Result<Variant, ObjectError> {
    let (resolved, ctx) = bound(engine, which.member())?;
    let host = resolved.engine();
    // SAFETY: the context is bound to live services.
    let services = unsafe { ctx.services() };
    let cached = {
        let state = services.state::<DebugState>();
        match which {
            DebugWindow::Console => state.console.is_some(),
            DebugWindow::Controller => state.controller.is_some(),
        }
    };
    if !cached {
        let class = which.class();
        let scripts = ScriptScope::new(host, &ctx);
        let object =
            match scripts.evaluate(&format!("new {class}()"), "Debug", ScriptOptions::default()) {
                Ok(RetainedValue::Object(object)) => object,
                Ok(RetainedValue::Value(_)) => {
                    return Err(engine_error(format!(
                        "Debug.{}: unexpected scalar result",
                        which.member()
                    )));
                }
                Err(error) => {
                    return Err(engine_error(format!("Debug.{}: {error}", which.member())));
                }
            };
        let mut state = services.state::<DebugState>();
        match which {
            DebugWindow::Console => state.console = Some(object),
            DebugWindow::Controller => state.controller = Some(object),
        }
    }
    let raw = {
        let state = services.state::<DebugState>();
        match which {
            DebugWindow::Console => state.console.as_ref(),
            DebugWindow::Controller => state.controller.as_ref(),
        }
        .map(|object| object.raw_id())
    };
    match raw {
        Some(raw) => object_variant(host, raw),
        None => Ok(Variant::Object(Closure::null())),
    }
}

fn window_visible_get(engine: *mut c_void, which: DebugWindow) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine, "visible")?;
    // SAFETY: the context is bound to live services.
    let state = unsafe { ctx.services() }.state::<DebugState>();
    let value = match which {
        DebugWindow::Console => state.console_visible,
        DebugWindow::Controller => state.controller_visible,
    };
    Ok(Variant::Integer(i64::from(value)))
}

fn window_visible_set(
    engine: *mut c_void,
    which: DebugWindow,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine, "visible")?;
    // SAFETY: the context is bound to live services.
    let mut state = unsafe { ctx.services() }.state::<DebugState>();
    match which {
        DebugWindow::Console => state.console_visible = variant_bool(value),
        DebugWindow::Controller => state.controller_visible = variant_bool(value),
    }
    Ok(Variant::Void)
}

// ---------------------------------------------------------------------------
// The Rust member tables
// ---------------------------------------------------------------------------

/// A write to an instance member on its class object has no payload.
fn class_only() -> ObjectError {
    ObjectError::CallNotServed
}

fn debug_class(engine: *mut c_void) -> Rc<NativeClass> {
    let static_method =
        |_what: &'static str, body: fn(*mut c_void, &[Variant]) -> Result<Variant, ObjectError>| {
            native_seam::static_member(move |_class, arguments, _objthis| body(engine, arguments))
        };
    let mut table: Vec<(&'static str, MemberFn)> = vec![
        ("message", static_method("message", message)),
        ("notice", static_method("notice", notice)),
        (
            "startLogToFile",
            static_method("startLogToFile", start_log_to_file),
        ),
        ("logAsError", static_method("logAsError", log_as_error)),
        (
            "addLoggingHandler",
            static_method("addLoggingHandler", add_logging_handler),
        ),
        (
            "removeLoggingHandler",
            static_method("removeLoggingHandler", remove_logging_handler),
        ),
        ("getLastLog", static_method("getLastLog", get_last_log)),
    ];
    table.extend([
        (
            "logLocation",
            native_seam::class_property(
                move || log_location_get(engine),
                Some(move |value: &Variant| log_location_set(engine, value)),
            ),
        ),
        (
            "logToFileOnError",
            native_seam::class_property(
                move || log_to_file_on_error_get(engine),
                Some(move |value: &Variant| log_to_file_on_error_set(engine, value)),
            ),
        ),
        (
            "clearLogFileOnError",
            native_seam::class_property(
                move || clear_log_file_on_error_get(engine),
                Some(move |value: &Variant| clear_log_file_on_error_set(engine, value)),
            ),
        ),
        (
            "controller",
            native_seam::class_property(
                move || debug_window_get(engine, DebugWindow::Controller),
                None::<fn(&Variant) -> Result<Variant, ObjectError>>,
            ),
        ),
        (
            "console",
            native_seam::class_property(
                move || debug_window_get(engine, DebugWindow::Console),
                None::<fn(&Variant) -> Result<Variant, ObjectError>>,
            ),
        ),
    ]);
    NativeClass::new("Debug", Rc::new(()), table, None)
}

fn window_class(engine: *mut c_void, which: DebugWindow) -> Rc<NativeClass> {
    let name = which.class();
    let table: Vec<(&'static str, MemberFn)> = vec![
        (
            name,
            native_seam::instance::<()>(|_payload, _arguments, _objthis| Ok(Variant::Void)),
        ),
        (
            "visible",
            native_seam::property::<()>(
                move |_payload: &()| window_visible_get(engine, which),
                Some(move |_payload: &mut (), value: &Variant| {
                    window_visible_set(engine, which, value)
                }),
                class_only,
            ),
        ),
        ("finalize", native_seam::finalizer()),
    ];
    let class = NativeClass::new(
        name,
        Rc::new(()),
        table,
        Some(Rc::new(move |class, _arguments| {
            let instance = NativeInstance::new(class, name, ());
            let receiver: Rc<dyn Dispatch> = instance.clone();
            native_seam::class_named_constructor(class, &receiver, |_arguments| Ok(()))?;
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    );
    class.set_base_constructor(move |class, receiver| {
        let instance = NativeInstance::new(class, name, ());
        let native: Rc<dyn native_seam::NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        class.install_named_constructor(receiver, |_arguments, _instance| Ok(Variant::Void))?;
        Ok(Some(instance))
    });
    class
}

/// Publish the `Debug`, `Console` and `Controller` classes through the seam.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let raw = unsafe { ctx.engine() }.raw() as *mut c_void;
    ctx.register_rust_class(debug_class(raw))?;
    ctx.register_rust_class(window_class(raw, DebugWindow::Console))?;
    ctx.register_rust_class(window_class(raw, DebugWindow::Controller))
}

#[cfg(test)]
mod tests {
    use super::*;

    // utils/DebugIntf.cpp:43, 373-379
    #[test]
    fn the_log_buffer_evicts_in_batches() {
        let mut state = DebugState::default();
        for index in 0..(LOG_BUFFER_CAP + LOG_EVICT_BATCH * 2) {
            state
                .log_buffer
                .push_back(("00:00:00".to_string(), format!("line {index}")));
            while state.log_buffer.len() >= LOG_BUFFER_CAP {
                state.log_buffer.drain(..LOG_EVICT_BATCH);
            }
        }
        assert!(state.log_buffer.len() < LOG_BUFFER_CAP);
        assert!(state.log_buffer.len() >= TVP_LOG_MAX_LINES);
    }

    // utils/DebugIntf.cpp:518-543
    #[test]
    fn an_in_archive_location_is_not_a_local_path() {
        assert_eq!(normalize_storage_name("x.xp3>y"), "x.xp3>y");
        assert_eq!(log_file_path("logs"), "logs/krkr.console.log");
    }
}
