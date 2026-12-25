//! `Scripts` native class (L3): storage-backed script execution helpers.
//!
//! Reimplemented over `engine_api::Storage` and the `tjs` engine handle exposed
//! by [`CompatCtx::engine`]. The reference is the `tvp-scripts` crate;
//! this port keeps only the parts the ABI supports and owns no state
//! outside [`CompatServices::state`].
//!
//! Script-visible members:
//!
//! | member | behavior |
//! |---|---|
//! | `execStorage(name[, mode[, context]])` | read `name` through the L2 storage and execute it as a script; an explicit top-level `return` is the result |
//! | `evalStorage(name[, mode[, context]])` | read `name` and evaluate it: an expression-shaped storage yields its value, a script-shaped storage runs as a script |
//! | `exec(script[, name[, lineofs[, context]]])` | execute a raw script string |
//! | `eval(expression[, name[, lineofs[, context]]])` | evaluate a raw expression |
//! | `compileStorage(name, output[, isresult[, outputdebug[, isexpression]]])` | compile a storage script to a bytecode file |
//! | `setCallMissing(obj)` | enable `obj`'s `missing` member handler |
//! | `getClassNames(obj)` | the object's class-name chain as a TJS `Array` |
//! | `getTraceString(limit?)` | the current VM stack trace as a string |
//! | `dump()` | dump every live script block through the engine log |
//! | `textEncoding` | get/set the fallback text decoder (default `"UTF-8"`) |
//!
//! `mode` carries the `oN` byte offset a caller applies. A text storage runs through
//! the Rust executor: its top-level context runs against the engine's global
//! object, or against the `context` argument as its receiver. Script decoding
//! goes through [`crate::text::decode_units`], which handles the `FE FE`
//! cipher / zlib container, a UTF-8/UTF-16 BOM, an explicit `textEncoding`
//! override, then UTF-8 and CP932. An undecodable script raises a typed error
//! instead of producing mojibake. The `context` argument is the script's
//! `this`, and `lineofs` the reported line-number offset, both forwarded to
//! the executor.
//!
//! A storage that starts with the serialized-structure header `KBAD100\0`
//! yields the decoded structure value. A storage that starts with the
//! compiled-script tag `TJS2100` runs through the compiled-bytecode loader.
//! Every other storage is decoded as text; a malformed container raises a
//! typed error instead of being decoded as text.
//!
//! An answer the engine can hold crosses back as a retained value. A Rust-owned
//! object has no engine handle, so it is a typed refusal instead of an empty
//! value; the bridge does not yet give a non-global engine object a store for
//! such members.
#![allow(unsafe_code)]

use std::cell::Cell;
use std::ffi::{CStr, c_void};
use std::path::{Path, PathBuf};
use std::ptr;
use std::rc::Rc;
use std::time::Instant;

use api::fs::FsPath;
use fs::write as write_file;

use crate::engine_api::Storage;
use tjs::native_seam::{self, MemberFn, NativeClass};
use tjs::vm::runtime::bridge::{CHandle, SharedGlobals, retain_host_object};
use tjs::vm::runtime::engine as runtime_engine;
use tjs::vm::runtime::object::ObjectError;
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{Engine, RetainedValue, Tjs2Engine, TjsValue};

use crate::binding;
use crate::native_util::{engine_error, variant_string};
use crate::natives::storages::extract_storage_name;
use crate::storage::strip_file_media;
use crate::{CompatCtx, CompatError, CompatServices};

/// Per-family dispatch state: the `Scripts.textEncoding` override and the
/// current script-execution nesting depth.
#[derive(Default)]
struct ScriptsState {
    /// The explicit read-encoding spelling, when a script set one. The
    /// *default* is the reference's `G_DefaultReadEncoding = "UTF-8"`
    /// (`base/TextStream.cpp:17`), but in the reference that value is only
    /// the last-resort fallback of `checkTextEncoding` — BOM and charset
    /// detection run first (`TextStream.cpp:21-66`, `141`) — so an unset
    /// property maps to `None` (the automatic decoder) rather than a forced
    /// UTF-8 override.
    text_encoding: Option<String>,
    /// Nesting depth of the script executions currently on the stack. The
    /// entry script runs at 0; a `Scripts.exec*`/`eval*` call it makes runs
    /// one deeper, which is what makes the emitted timing lines show nesting.
    depth: Cell<u32>,
}

/// Times one script execution and, at `debug`, logs its name and cost.
///
/// The guard restores the recorded depth on every exit path, including an
/// early storage/decode error. It exists only while `debug` logging is on, so
/// a release build pays nothing.
struct ScriptExecTimer<'a> {
    services: Option<&'a CompatServices>,
    label: &'a str,
    started: Instant,
    depth: u32,
}

impl<'a> ScriptExecTimer<'a> {
    /// Starts timing `label`, or returns `None` when `debug` logging is off.
    fn start(services: Option<&'a CompatServices>, label: &'a str) -> Option<Self> {
        if !log::log_enabled!(log::Level::Debug) {
            return None;
        }
        let depth = match services {
            Some(services) => {
                let state = services.state::<ScriptsState>();
                let depth = state.depth.get();
                state.depth.set(depth.saturating_add(1));
                depth
            }
            None => 0,
        };
        Some(Self {
            services,
            label,
            started: Instant::now(),
            depth,
        })
    }
}

impl Drop for ScriptExecTimer<'_> {
    fn drop(&mut self) {
        if let Some(services) = self.services {
            services.state::<ScriptsState>().depth.set(self.depth);
        }
        let ms = self.started.elapsed().as_secs_f64() * 1000.0;
        let indent = "  ".repeat(self.depth as usize);
        log::debug!("startup: script {indent}{} in {ms:.1} ms", self.label);
    }
}

fn finish_retained(
    engine: &Tjs2Engine,
    result: Result<RetainedValue, String>,
) -> Result<Variant, ObjectError> {
    match result.map_err(engine_error)? {
        RetainedValue::Value(TjsValue::Void) => Ok(Variant::Void),
        RetainedValue::Value(TjsValue::Integer(integer)) => Ok(Variant::Integer(integer)),
        RetainedValue::Value(TjsValue::Real(real)) => Ok(Variant::Real(real)),
        RetainedValue::Value(TjsValue::String(string)) => {
            Ok(Variant::String(TjsString::from(string)))
        }
        RetainedValue::Value(TjsValue::Object) => Ok(Variant::Object(Closure::null())),
        RetainedValue::Value(TjsValue::Retained(_)) => Ok(Variant::Void),
        RetainedValue::Value(TjsValue::Octet(bytes)) => {
            Ok(Variant::Octet(tjs::vm::runtime::octet::Octet::from(bytes)))
        }
        RetainedValue::Object(object) => {
            if engine
                .retained_is_null(object.raw_id())
                .map_err(engine_error)?
            {
                return Ok(Variant::Object(Closure::null()));
            }
            let handle = CHandle::new(Rc::new(engine.share()), object)?;
            Ok(Variant::Object(Closure::bound(Rc::new(handle))))
        }
    }
}

/// The attached storage pointer, if the host attached one.
fn attached_storage(services: &CompatServices) -> Option<*mut Storage> {
    services.storage()
}

/// An optional boolean flag argument: absent or `void` is false, present
/// values convert like the reference `(tjs_int)*param[i]`.
fn flag_arg(arguments: &[Variant], index: usize) -> Result<bool, String> {
    match arguments.get(index) {
        Some(value) => value
            .to_integer()
            .map(|n| n != 0)
            .map_err(|error| error.to_string()),
        None => Ok(false),
    }
}

/// The reference `TVPSetDefaultReadEncoding` spelling rules
/// (`base/TextStream.cpp:418-430`): the `sjis` aliases map to `cp932`,
/// `utf8`/`utf-8` to `UTF-8`, and any other spelling — including the empty
/// string — is stored verbatim.
fn reference_read_encoding(encoding: &str) -> String {
    match encoding.to_ascii_lowercase().as_str() {
        "sjis" | "shiftjis" | "shift_jis" | "shift-jis" => "cp932".to_string(),
        "utf8" | "utf-8" => "UTF-8".to_string(),
        _ => encoding.to_string(),
    }
}

/// Parse a text-stream mode string for the `oN` byte offset; other letters
/// are ignored.
fn mode_offset(mode: &str) -> Option<usize> {
    let bytes = mode.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'o' {
            if !bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
                return None;
            }
            let mut value = 0usize;
            for &b in bytes[i + 1..].iter().take(255) {
                if !b.is_ascii_digit() {
                    break;
                }
                value = value
                    .saturating_mul(10)
                    .saturating_add(usize::from(b - b'0'));
            }
            return Some(value);
        }
        i += 1;
    }
    None
}

/// Whether the mode names an `o` that is not followed by a digit.
fn mode_offset_malformed(mode: &str) -> bool {
    let bytes = mode.as_bytes();
    bytes
        .iter()
        .position(|&byte| byte == b'o')
        .is_some_and(|i| !bytes.get(i + 1).is_some_and(u8::is_ascii_digit))
}

/// The configured `Scripts.textEncoding`, if it selects a decoder. An unset
/// property keeps the automatic decoder — the reference's `G_DefaultReadEncoding`
/// is only the fallback after BOM/detection (`base/TextStream.cpp:141`) — and
/// the empty spelling means auto-detection as well.
pub(crate) fn configured_encoding(services: &CompatServices) -> Option<String> {
    services
        .state::<ScriptsState>()
        .text_encoding
        .clone()
        .filter(|encoding| !encoding.is_empty())
}

/// Log one line naming the script that was read.
///
/// The script manager names the script it loads and never logs the script's
/// text; this line carries the storage name, the byte length and the encoding
/// decision, so a device log identifies the payload without copying it.
fn log_script_read(name: &str, bytes: &[u8], encoding: Option<&str>) {
    log::debug!(
        "script read '{name}' bytes={} encoding={}",
        bytes.len(),
        encoding.unwrap_or("decode-error"),
    );
}

/// Read storage `name` as raw bytes.
fn read_storage(storage: &Storage, name: &str) -> Result<Vec<u8>, String> {
    // The media prefix is L3 syntax; the L2 namespace resolves the bare name.
    let lookup = strip_file_media(name);
    storage
        .read(lookup)
        .map_err(|error| format!("Scripts: '{name}': {error}"))
}

/// Slice `bytes` at the mode's `oN` byte offset, refusing an offset past the
/// end.
fn apply_mode_offset<'a>(name: &str, bytes: &'a [u8], mode: &str) -> Result<&'a [u8], String> {
    let Some(offset) = mode_offset(mode) else {
        return Ok(bytes);
    };
    if offset > bytes.len() {
        return Err(format!(
            "Scripts: '{name}': offset {offset} is beyond the storage length {}",
            bytes.len()
        ));
    }
    Ok(&bytes[offset..])
}

/// Read storage `name` and apply the mode's `oN` byte offset.
fn read_storage_bytes(storage: &Storage, name: &str, mode: &str) -> Result<Vec<u8>, String> {
    let bytes = read_storage(storage, name)?;
    Ok(apply_mode_offset(name, &bytes, mode)?.to_vec())
}

/// Decode `bytes` for a script read and log the `script read` diagnostic.
///
/// The decode runs once: the code units it produces are the payload the VM
/// receives, and the diagnostic names the script and its encoding decision
/// without decoding the text a second time.
fn decode_storage_script<'a>(
    name: &str,
    bytes: &[u8],
    encoding: Option<&'a str>,
) -> Result<crate::text::DecodedText<'a>, String> {
    let encoding = encoding.map_or(crate::text::TextEncoding::Detect, |name| {
        crate::text::TextEncoding::Named(name)
    });
    let decoded = match crate::text::decode_units(bytes, encoding) {
        Ok(decoded) => decoded,
        Err(error) => {
            if log::log_enabled!(log::Level::Debug) {
                log_script_read(name, bytes, None);
            }
            return Err(format!("Scripts: '{name}': {error}"));
        }
    };
    if log::log_enabled!(log::Level::Debug) {
        log_script_read(name, bytes, Some(&decoded.encoding_label()));
    }
    Ok(decoded)
}

/// Decode `bytes` as text.
///
/// The decode is the storage text decoder: the `FE FE` container, a byte-order
/// mark, an explicit encoding and charset detection, in that order. `name`
/// names the storage in a failure message, and `encoding` overrides the
/// decoder; `None` selects the automatic decision.
///
/// The text it returns is the text the engine would have run from the same
/// bytes.
pub fn decode_storage_text(
    name: &str,
    bytes: &[u8],
    encoding: Option<&str>,
) -> Result<String, String> {
    decode_storage_script(name, bytes, encoding).map(|decoded| decoded.text())
}

/// Maximum number of source bytes a failure diagnostic prints.
const FAILURE_SOURCE_BYTES: usize = 8 * 1024;
/// Lines printed from the head when an error names no line.
const FAILURE_HEAD_LINES: usize = 40;

/// A script error's reported position, split from the message after it.
///
/// The error text spells the position as `<block>(<line>): <message>`. The
/// parts are the line, the prefix up to and including the colon, and the
/// message with the space after the colon removed. `None` when the text
/// carries no such position.
fn error_position(error: &str) -> Option<(usize, &str, &str)> {
    let bytes = error.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'(' {
            let mut end = i + 1;
            let mut value = 0usize;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                value = value
                    .checked_mul(10)?
                    .checked_add(usize::from(bytes[end] - b'0'))?;
                end += 1;
            }
            if end > i + 1 && bytes.get(end) == Some(&b')') && bytes.get(end + 1) == Some(&b':') {
                let colon = end + 1;
                let rest = if bytes.get(colon + 1) == Some(&b' ') {
                    &error[colon + 2..]
                } else {
                    &error[colon + 1..]
                };
                return Some((value, &error[..=colon], rest));
            }
        }
        i += 1;
    }
    None
}

/// The source line a script error names.
///
/// Returns `None` when no position is present.
fn error_source_line(error: &str) -> Option<usize> {
    error_position(error).map(|(line, _, _)| line)
}

/// The failure text with the statement it names, when the source holds it.
///
/// The reported position stays where it is and the message after it is kept
/// verbatim; the statement is shown between them, so a reader sees which line
/// the failure is about without opening the game's storage:
/// `Initialize.tjs(13): if(...){ — Cannot convert the variable type (() to
/// Object)`.
fn describe_failure(source: &str, error: &str) -> String {
    let Some((line, prefix, rest)) = error_position(error) else {
        return error.to_owned();
    };
    let Some(text) = source
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .nth(line.saturating_sub(1))
    else {
        return error.to_owned();
    };
    let statement = text.trim();
    if statement.is_empty() {
        return error.to_owned();
    }
    format!("{prefix} {statement} — {rest}")
}

/// The longest prefix of `text` that is at most `max_bytes` long and ends on
/// a character boundary.
fn clip_to_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Build the `debug` diagnostic for a script whose execution failed: the
/// error, then a numbered excerpt of the source the reported line belongs to.
/// When the error names a line, the excerpt always contains that line and grows
/// outward on both sides until the byte cap is reached; when it names none, the
/// excerpt is the head of the script. The excerpt is bounded by
/// [`FAILURE_SOURCE_BYTES`] and states what was left out.
fn script_failure_message(name: &str, source: &str, error: &str) -> String {
    let lines: Vec<&str> = source
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let total = lines.len();
    let entry = |number: usize| format!("{number:>6}| {}\n", lines[number - 1]);

    let mut chosen: Vec<usize> = Vec::new();
    let mut capped = false;
    match error_source_line(error).filter(|line| (1..=total).contains(line)) {
        Some(line) => {
            chosen.push(line);
            let mut used = entry(line).len();
            if used > FAILURE_SOURCE_BYTES {
                capped = true;
            } else {
                let mut before = line;
                let mut after = line;
                let mut before_done = line == 1;
                let mut after_done = line == total;
                while !(before_done && after_done) {
                    let mut progressed = false;
                    if !before_done {
                        let candidate = before - 1;
                        let length = entry(candidate).len();
                        if used + length <= FAILURE_SOURCE_BYTES {
                            chosen.push(candidate);
                            used += length;
                            before = candidate;
                            before_done = candidate == 1;
                            progressed = true;
                        } else {
                            before_done = true;
                        }
                    }
                    if !after_done {
                        let candidate = after + 1;
                        let length = entry(candidate).len();
                        if used + length <= FAILURE_SOURCE_BYTES {
                            chosen.push(candidate);
                            used += length;
                            after = candidate;
                            after_done = candidate == total;
                            progressed = true;
                        } else {
                            after_done = true;
                        }
                    }
                    if !progressed {
                        break;
                    }
                }
                capped = before > 1 || after < total;
            }
        }
        None => {
            let head = total.min(FAILURE_HEAD_LINES);
            let mut used = 0usize;
            for number in 1..=head {
                let length = entry(number).len();
                chosen.push(number);
                if used + length > FAILURE_SOURCE_BYTES {
                    capped = true;
                    break;
                }
                used += length;
            }
        }
    }
    chosen.sort_unstable();

    let mut body = String::new();
    for &number in &chosen {
        let text = entry(number);
        let remaining = FAILURE_SOURCE_BYTES.saturating_sub(body.len());
        if text.len() > remaining {
            body.push_str(clip_to_bytes(&text, remaining));
            capped = true;
            break;
        }
        body.push_str(&text);
    }

    let shown = chosen.len();
    let first = chosen.first().copied().unwrap_or(1);
    let last = chosen.last().copied().unwrap_or(1);
    let mut message = format!(
        "script failure '{name}': {error}\nsource lines {first}-{last} of {total}:\n{body}"
    );
    if capped {
        message.push_str(&format!(
            "... excerpt truncated at {FAILURE_SOURCE_BYTES} bytes\n"
        ));
    }
    let omitted = total.saturating_sub(shown);
    if omitted > 0 {
        message.push_str(&format!("... {omitted} more line(s) not shown\n"));
    }
    message
}

/// Log a failed script's decoded source at `debug`, so a device log carries
/// the evidence next to the error. Nothing is logged when debug is off, and a
/// script that succeeds logs no source.
fn log_script_failure(name: &str, source: &str, error: &str) {
    if !log::log_enabled!(log::Level::Debug) {
        return;
    }
    let message = script_failure_message(name, source, error);
    log::debug!("{message}");
}

/// Log that a failed script was precompiled bytecode, which has no text
/// source to excerpt.
fn log_bytecode_failure(name: &str, error: &str) {
    if !log::log_enabled!(log::Level::Debug) {
        return;
    }
    log::debug!("script failure '{name}': precompiled bytecode, no source to show: {error}");
}

/// Read storage `name`, apply the mode's `oN` offset and decode the text.
fn load_storage_text(
    storage: &Storage,
    name: &str,
    mode: &str,
    encoding: Option<&str>,
) -> Result<String, String> {
    let bytes = read_storage_bytes(storage, name, mode)?;
    decode_storage_text(name, &bytes, encoding)
}

/// Whether `bytes` are a compiled script's container.
///
/// The tag is the loader's own: a file that starts with it is a compiled
/// script, whatever its extension says, and every other file is text.
fn is_bytecode(bytes: &[u8]) -> bool {
    tjs::vm::runtime::exec::bytecode::is_bytecode(bytes)
}

/// The globals the script entries share.
///
/// The compatibility surface's services carry the store, so a top-level
/// function one script declares stays callable from the next. A caller
/// outside a bound engine gets a store of its own.
fn script_globals(services: Option<&CompatServices>) -> SharedGlobals {
    match services {
        Some(services) => services.script_globals(),
        None => tjs::vm::runtime::bridge::global_members(),
    }
}

/// The failure a text script entry can raise.
pub(crate) enum TextScriptError {
    /// The executor refused the script.
    Run(runtime_engine::ScriptFailure),
    /// The executor's answer cannot cross back into the engine.
    Answer(runtime_engine::AnswerError),
}

impl std::fmt::Display for TextScriptError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Run(failure) => formatter.write_str(&failure.diagnostic()),
            Self::Answer(error) => error.fmt(formatter),
        }
    }
}

/// The options a script entry runs with: its `this`, line offset and result
/// need.
pub(crate) fn script_options(
    context: *mut c_void,
    lineofs: i32,
    result_needed: bool,
) -> runtime_engine::ScriptOptions {
    runtime_engine::ScriptOptions {
        context: (!context.is_null()).then(|| tjs::Tjs2ValueId::from(context)),
        lineofs,
        result_needed,
    }
}

/// Run `source` in the Rust executor, retaining an object answer.
///
/// `expression` selects the expression entry. The options carry the script's
/// `this` and its reported line offset; a non-null context keeps the object
/// alive for the call and hands it to the top-level context as its receiver.
pub(crate) fn run_text(
    engine: &Tjs2Engine,
    source: &str,
    block_name: &str,
    expression: bool,
    options: runtime_engine::ScriptOptions,
    globals: &SharedGlobals,
) -> Result<RetainedValue, TextScriptError> {
    attach_script_globals(engine, globals);
    let shared = std::rc::Rc::new(engine.share());
    let answer = if expression {
        runtime_engine::eval_with_members_options(
            shared,
            source,
            block_name,
            std::rc::Rc::clone(globals),
            options,
        )
    } else {
        runtime_engine::run_with_members_options(
            shared,
            source,
            block_name,
            std::rc::Rc::clone(globals),
            options,
        )
    };
    match answer {
        Ok(answer) => runtime_engine::retained_value_with_members(engine, answer, globals)
            .map_err(TextScriptError::Answer),
        Err(failure) => Err(TextScriptError::Run(failure)),
    }
}

/// Read `name` through storage and run it as a script (`expression == false`)
/// or an expression (`expression == true`), retaining an object result. The
/// script block is labelled with `block_name` (the reference
/// `TVPExtractStorageName` of the placed path) and runs with `context` as its
/// `this` (`nullptr` for the global object).
///
/// A storage that holds the compiled-script container runs as a block: the
/// loader makes the block, and the block runs through the same entry a
/// compiled text runs through. Every other storage is decoded as text and run
/// through the Rust entry.
struct StorageScript<'a> {
    storage: &'a Storage,
    name: &'a str,
    mode: &'a str,
    block_name: &'a str,
    context: *mut c_void,
    expression: bool,
    result_needed: bool,
    encoding: Option<&'a str>,
    services: Option<&'a CompatServices>,
}

/// Runs a storage that holds the compiled-script container.
///
/// The bytes become a block, and the block runs with the global object and
/// the `this` a text script gets, so the two paths reach the engine one way.
/// The `expression` flag is not consulted: the block carries the code the
/// compiler produced, so a storage compiled as an expression answers its
/// value and a storage compiled as a script runs its top level.
fn execute_bytecode(
    engine: &Tjs2Engine,
    bytes: &[u8],
    name: &str,
    block_name: &str,
    context: *mut c_void,
    result_needed: bool,
    services: Option<&CompatServices>,
) -> Result<RetainedValue, String> {
    let block = match tjs::vm::runtime::exec::bytecode::load(bytes) {
        Ok(block) => block,
        Err(error) => {
            let error = format!("Scripts: '{name}': {error}");
            log_bytecode_failure(name, &error);
            return Err(error);
        }
    };
    let globals = script_globals(services);
    let shared = std::rc::Rc::new(engine.share());
    let answer = runtime_engine::run_loaded_with_members_options(
        shared,
        block,
        std::rc::Rc::clone(&globals),
        block_name,
        script_options(context, 0, result_needed),
    );
    match answer {
        Ok(answer) => runtime_engine::retained_value_with_members(engine, answer, &globals)
            .map_err(|error| error.to_string())
            .inspect_err(|error| log_bytecode_failure(name, error)),
        Err(failure) => {
            // A compiled block carries no text, so the log can name the
            // position but has no statement to show; the exception value keeps
            // the failure's own message, without the block and line prefix.
            log_bytecode_failure(name, &failure.diagnostic());
            Err(failure.message())
        }
    }
}

/// Load a storage through the one storage loader: a structured binary value,
/// compiled bytecode, or decoded text selected after the mode's `oN` offset.
fn load_storage_script(
    engine: &Tjs2Engine,
    script: StorageScript<'_>,
) -> Result<RetainedValue, String> {
    let StorageScript {
        storage,
        name,
        mode,
        block_name,
        context,
        expression,
        result_needed,
        encoding,
        services,
    } = script;
    let original = read_storage(storage, name)?;
    let bytes = apply_mode_offset(name, &original, mode)?;
    // A storage that starts with the structured binary signature carries one
    // value: the loader answers it before trying bytecode or text.
    if bytes.len() >= tjs::vm::runtime::dictionary::BINARY_HEADER.len()
        && tjs::vm::runtime::dictionary::is_binary(
            &bytes[..tjs::vm::runtime::dictionary::BINARY_HEADER.len()],
        )
    {
        let body = &bytes[tjs::vm::runtime::dictionary::BINARY_HEADER.len()..];
        let value = tjs::vm::runtime::dictionary::read_structure(body)
            .map_err(|error| format!("Scripts: '{name}': {error}"))?;
        let globals = script_globals(services);
        return runtime_engine::retained_value_with_members(engine, value, &globals)
            .map_err(|error| error.to_string());
    }
    if is_bytecode(bytes) {
        if log::log_enabled!(log::Level::Debug) {
            log_script_read(name, bytes, Some("precompiled bytecode"));
        }
        // The compiled block is read from the start of the storage, so an
        // offset does not shift the container the loader reads.
        return execute_bytecode(
            engine,
            &original,
            name,
            block_name,
            context,
            result_needed,
            services,
        );
    }
    if mode_offset_malformed(mode) {
        return Err(format!(
            "Scripts: '{name}': mode {mode:?} has no digits after 'o'"
        ));
    }
    let decoded = decode_storage_script(name, bytes, encoding)?;
    let source = decoded.text();
    let globals = script_globals(services);
    let options = script_options(context, 0, result_needed);
    let result = if expression {
        evaluate_storage(engine, &source, block_name, options, &globals)
    } else {
        run_text(engine, &source, block_name, false, options, &globals)
    };
    result.map_err(|error| {
        let message = match &error {
            TextScriptError::Run(failure) => failure.message(),
            TextScriptError::Answer(_) => error.to_string(),
        };
        match &error {
            TextScriptError::Run(failure) => {
                // A frame of a function another script declared carries that
                // script's text, so the excerpt and the statement it shows are
                // the ones the reported line belongs to.
                let failure_source = failure.source_text().unwrap_or(&source);
                let described = describe_failure(failure_source, &failure.diagnostic());
                log_script_failure(name, failure_source, &described);
            }
            TextScriptError::Answer(_) => {
                log_script_failure(name, &source, &message);
            }
        }
        message
    })
}

fn execute_storage(
    engine: &Tjs2Engine,
    script: StorageScript<'_>,
) -> Result<RetainedValue, String> {
    let _timer = ScriptExecTimer::start(script.services, script.block_name);
    load_storage_script(engine, script)
}

/// Evaluate storage `name` as an expression through the shared storage loader
/// and retain its value. A structured binary value, compiled bytecode or
/// decoded text is chosen by the same loader `Scripts.execStorage` and
/// `Scripts.evalStorage` use.
pub(crate) fn load_storage_expression(
    engine: &Tjs2Engine,
    storage: &Storage,
    name: &str,
    services: &CompatServices,
) -> Result<RetainedValue, String> {
    let block_name = extract_storage_name(name);
    let encoding = configured_encoding(services);
    load_storage_script(
        engine,
        StorageScript {
            storage,
            name,
            mode: "",
            block_name: &block_name,
            context: std::ptr::null_mut(),
            expression: true,
            result_needed: true,
            encoding: encoding.as_deref(),
            services: Some(services),
        },
    )
}

/// Evaluate a storage's text for `Scripts.evalStorage`.
///
/// The member evaluates the storage, so a storage that is an expression
/// yields its value — the KAG reads its save data back through it, and that
/// data is a `(const) %[...]` literal — and a storage that is a script runs:
/// a game loads its own class definitions that way.
///
/// The VM's expression mode compiles the text as `return <text>;`, so a
/// script-shaped storage — a class or a function definition — is a grammar
/// error there. Only that compile failure selects the script mode, which
/// compiles the same text as statements and runs it. An expression that
/// compiles and then raises has already run once, so its error is the
/// storage's error and the text is not run a second time.
///
/// # Errors
///
/// Returns the storage's own error: the script mode's when it fails, and for
/// a storage that is neither an expression nor a script that is the same
/// grammar error the evaluation reports.
fn evaluate_storage(
    engine: &Tjs2Engine,
    source: &str,
    block_name: &str,
    options: runtime_engine::ScriptOptions,
    globals: &SharedGlobals,
) -> Result<RetainedValue, TextScriptError> {
    match run_text(engine, source, block_name, true, options, globals) {
        Ok(value) => Ok(value),
        Err(TextScriptError::Run(failure))
            if matches!(&*failure.error, runtime_engine::EngineError::Compile(_)) =>
        {
            // The storage is not an expression: run it as a script. The
            // script mode's error is the storage's own error, and for a
            // storage that is neither an expression nor a script it is the
            // same grammar error the evaluation reports.
            log::debug!(
                "compat.scripts: the storage is not an expression: {}",
                failure.diagnostic()
            );
            run_text(engine, source, block_name, false, options, globals)
        }
        Err(error) => Err(error),
    }
}

/// Execute storage `name` as a script through `engine`: the core of
/// `Scripts.execStorage` without the native wrapper. The composition root
/// uses this to run the startup sequence.
///
/// # Errors
///
/// Returns the storage read, text decode, or script error as a string.
pub fn exec_storage(engine: &Tjs2Engine, storage: &Storage, name: &str) -> Result<(), String> {
    // The composition root calls this directly (the entry script), outside a
    // native callback, so resolve the dispatch state here to keep the
    // per-script nesting depth continuous across the boundary.
    let resolved = binding::resolve(engine.raw());
    let ctx = resolved.as_ref().map(|resolved| resolved.ctx());
    let services = ctx.as_ref().map(|ctx| unsafe { ctx.services() });
    execute_storage(
        engine,
        StorageScript {
            storage,
            name,
            mode: "",
            block_name: &extract_storage_name(name),
            context: std::ptr::null_mut(),
            expression: false,
            result_needed: false,
            encoding: None,
            services,
        },
    )
    .map(|_| ())
}

pub(crate) fn context_variant_argument(
    engine: &Tjs2Engine,
    services: &CompatServices,
    arguments: &[Variant],
    index: usize,
) -> Result<(*mut c_void, Option<tjs::DetachedValue>), String> {
    match arguments.get(index) {
        None | Some(Variant::Void) => Ok((ptr::null_mut(), None)),
        Some(Variant::Object(closure)) => match closure.object() {
            None => Ok((ptr::null_mut(), None)),
            Some(object) => match object.engine_id() {
                Some(id) => Ok((id.as_ptr(), None)),
                None => {
                    let retained = retain_host_object(engine, object, &services.script_globals())
                        .map_err(|error| error.to_string())?;
                    let ptr = retained.raw_id().as_ptr();
                    Ok((ptr, Some(retained)))
                }
            },
        },
        Some(_) => Err("the execution context is not an object".to_string()),
    }
}

pub(crate) fn lineofs_variant_argument(arguments: &[Variant], index: usize) -> Result<i32, String> {
    match arguments.get(index) {
        Some(value) if !matches!(value, Variant::Void) => value
            .to_integer()
            .map(|value| value as i32)
            .map_err(|error| error.to_string()),
        _ => Ok(0),
    }
}

fn bound(engine: *mut c_void, method: &str) -> Result<binding::Resolved, ObjectError> {
    binding::resolve(engine as *mut Engine)
        .ok_or_else(|| engine_error(format!("Scripts.{method}: compat context is not bound")))
}

// ---------------------------------------------------------------------------
// storage-backed execution
// ---------------------------------------------------------------------------

fn native_exec_storage(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "execStorage")?;
    let ctx = resolved.ctx();
    // SAFETY: `bound` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let _native = crate::natives::NativeTimer::start(services, "Scripts.execStorage");
    let Some(name) = arguments.first() else {
        return Err(engine_error(
            "Scripts.execStorage requires at least 1 argument",
        ));
    };
    let name = variant_string(name);
    let mode = arguments.get(1).map(variant_string).unwrap_or_default();
    let (context, _context_guard) =
        context_variant_argument(resolved.engine(), services, arguments, 2)
            .map_err(|error| engine_error(format!("Scripts.execStorage: {error}")))?;
    let block_name = extract_storage_name(&name);
    log::debug!("Scripts.execStorage: {name:?} mode={mode:?}");
    let encoding = configured_encoding(services);
    let result_needed = resolved.engine().result_needed();
    let Some(storage) = attached_storage(services) else {
        return Err(engine_error("Scripts.execStorage: no storage attached"));
    };
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let result = execute_storage(
        resolved.engine(),
        StorageScript {
            storage: unsafe { &*storage },
            name: &name,
            mode: &mode,
            block_name: &block_name,
            context,
            expression: false,
            result_needed,
            encoding: encoding.as_deref(),
            services: Some(services),
        },
    );
    finish_retained(resolved.engine(), result)
}

fn native_eval_storage(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "evalStorage")?;
    let ctx = resolved.ctx();
    // SAFETY: `bound` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let _native = crate::natives::NativeTimer::start(services, "Scripts.evalStorage");
    let Some(name) = arguments.first() else {
        return Err(engine_error(
            "Scripts.evalStorage requires at least 1 argument",
        ));
    };
    let name = variant_string(name);
    let mode = arguments.get(1).map(variant_string).unwrap_or_default();
    let (context, _context_guard) =
        context_variant_argument(resolved.engine(), services, arguments, 2)
            .map_err(|error| engine_error(format!("Scripts.evalStorage: {error}")))?;
    let block_name = extract_storage_name(&name);
    let encoding = configured_encoding(services);
    let result_needed = resolved.engine().result_needed();
    let Some(storage) = attached_storage(services) else {
        return Err(engine_error("Scripts.evalStorage: no storage attached"));
    };
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let result = execute_storage(
        resolved.engine(),
        StorageScript {
            storage: unsafe { &*storage },
            name: &name,
            mode: &mode,
            block_name: &block_name,
            context,
            expression: true,
            result_needed,
            encoding: encoding.as_deref(),
            services: Some(services),
        },
    );
    finish_retained(resolved.engine(), result)
}

// ---------------------------------------------------------------------------
// raw execution
// ---------------------------------------------------------------------------

fn native_exec(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "exec")?;
    let ctx = resolved.ctx();
    // SAFETY: `bound` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let _native = crate::natives::NativeTimer::start(services, "Scripts.exec");
    let Some(script) = arguments.first() else {
        return Err(engine_error("Scripts.exec requires at least 1 argument"));
    };
    let script = variant_string(script);
    let name = arguments.get(1).map(variant_string).unwrap_or_default();
    let label = if name.is_empty() {
        "Scripts.exec"
    } else {
        name.as_str()
    };
    let _script = ScriptExecTimer::start(Some(services), label);
    let lineofs = lineofs_variant_argument(arguments, 2)
        .map_err(|error| engine_error(format!("Scripts.exec: {error}")))?;
    let (context, _context_guard) =
        context_variant_argument(resolved.engine(), services, arguments, 3)
            .map_err(|error| engine_error(format!("Scripts.exec: {error}")))?;
    let globals = services.script_globals();
    let result = run_text(
        resolved.engine(),
        &script,
        &name,
        false,
        script_options(context, lineofs, true),
        &globals,
    )
    .map_err(|error| error.to_string());
    finish_retained(resolved.engine(), result)
}

fn native_eval(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "eval")?;
    let ctx = resolved.ctx();
    // SAFETY: `bound` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let _native = crate::natives::NativeTimer::start(services, "Scripts.eval");
    let Some(expression) = arguments.first() else {
        return Err(engine_error("Scripts.eval requires at least 1 argument"));
    };
    let expression = variant_string(expression);
    let name = arguments.get(1).map(variant_string).unwrap_or_default();
    let label = if name.is_empty() {
        "Scripts.eval"
    } else {
        name.as_str()
    };
    let _script = ScriptExecTimer::start(Some(services), label);
    let lineofs = lineofs_variant_argument(arguments, 2)
        .map_err(|error| engine_error(format!("Scripts.eval: {error}")))?;
    let (context, _context_guard) =
        context_variant_argument(resolved.engine(), services, arguments, 3)
            .map_err(|error| engine_error(format!("Scripts.eval: {error}")))?;
    let need_result = resolved.engine().result_needed();
    let globals = services.script_globals();
    let result = run_text(
        resolved.engine(),
        &expression,
        &name,
        true,
        script_options(context, lineofs, need_result),
        &globals,
    )
    .map_err(|error| error.to_string());
    finish_retained(resolved.engine(), result)
}

fn native_compile_storage(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "compileStorage")?;
    let ctx = resolved.ctx();
    // SAFETY: `bound` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let _native = crate::natives::NativeTimer::start(services, "Scripts.compileStorage");
    if arguments.len() < 2 {
        return Err(engine_error(
            "Scripts.compileStorage requires at least 2 arguments",
        ));
    }
    let name = variant_string(&arguments[0]);
    let output = variant_string(&arguments[1]);
    let isresult = flag_arg(arguments, 2)
        .map_err(|error| engine_error(format!("Scripts.compileStorage: {error}")))?;
    let outputdebug = flag_arg(arguments, 3)
        .map_err(|error| engine_error(format!("Scripts.compileStorage: {error}")))?;
    let isexpression = flag_arg(arguments, 4)
        .map_err(|error| engine_error(format!("Scripts.compileStorage: {error}")))?;
    let encoding = configured_encoding(services);
    let Some(storage) = attached_storage(services) else {
        return Err(engine_error("Scripts.compileStorage: no storage attached"));
    };
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    let text = load_storage_text(storage, &name, "", encoding.as_deref()).map_err(engine_error)?;
    let destination = compile_output_path(storage, &output)
        .map_err(|error| engine_error(format!("Scripts.compileStorage: {error}")))?;
    compile_with_writer(
        storage,
        &destination,
        &output,
        &text,
        &name,
        CompileMode {
            output_debug: outputdebug,
            is_result: isresult,
            is_expression: isexpression,
        },
    )
    .map_err(|error| engine_error(format!("Scripts.compileStorage: {error}")))?;
    Ok(Variant::Void)
}

/// Resolves a compiled-script destination as a storage name.
///
/// A bare name lands below the project directory, an absolute name is used as
/// named, and an archive or another storage media cannot be written.
fn compile_output_path(storage: &Storage, name: &str) -> Result<PathBuf, String> {
    // The `file://.` form names the application directory, so the leading
    // separator is a domain separator and not a path root.
    let application_relative = name.starts_with("file://.");
    let bare = strip_file_media(name);
    let bare = if application_relative {
        match bare.strip_prefix('/') {
            Some(rest) => rest,
            None => bare,
        }
    } else {
        bare
    };
    if bare.is_empty() {
        return Err(format!("Cannot open storage \"{name}\""));
    }
    if bare.contains('>') {
        return Err("Cannot write to archive".to_string());
    }
    if is_drive_path(bare) {
        return Ok(PathBuf::from(bare));
    }
    let prefix = bare
        .as_bytes()
        .iter()
        .take_while(|byte| byte.is_ascii_alphabetic())
        .count();
    if prefix > 0 && bare.as_bytes().get(prefix) == Some(&b':') {
        return Err(format!("Cannot open storage {name}"));
    }
    match storage.local_name(bare) {
        Ok(Some(path)) => Ok(path),
        Ok(None) => {
            let path = Path::new(bare);
            if path.is_absolute() {
                Ok(path.to_path_buf())
            } else {
                Ok(storage.app_dir().join(path))
            }
        }
        Err(error) => Err(format!("Invalid path name {name}: {error}")),
    }
}

/// Whether a name is a drive-letter path, which is absolute even where the
/// host's path rules do not treat it as one.
fn is_drive_path(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// The flags a compile answers with: whether the image carries debug
/// information, and which of the two expression modes it was compiled in.
struct CompileMode {
    /// Whether the image carries debug information.
    output_debug: bool,
    /// Whether the text is compiled as an expression whose value is wanted.
    is_result: bool,
    /// Whether the text is compiled as a bare expression.
    is_expression: bool,
}

/// Compiles `text` and writes its container to `destination`.
fn compile_with_writer(
    storage: &Storage,
    destination: &Path,
    output: &str,
    text: &str,
    name: &str,
    mode: CompileMode,
) -> Result<(), String> {
    let image = tjs::vm::compile_with_mode(text, name, mode.is_expression, mode.is_result)
        .map_err(|error| error.to_string())?;
    let options = if mode.output_debug {
        tjs::vm::codegen::ffi::WriteOptions::with_debug(text)
    } else {
        tjs::vm::codegen::ffi::WriteOptions::new(text)
    };
    let bytes =
        tjs::vm::codegen::ffi::write_image(&image, options).map_err(|error| error.to_string())?;
    write_file(storage.file_system(), &FsPath::host(destination), &bytes)
        .map_err(|error| format!("Cannot open storage {output}: {error}"))
}

// ---------------------------------------------------------------------------
// introspection / missing-handler
// ---------------------------------------------------------------------------

fn native_set_call_missing(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "setCallMissing")?;
    let Some(first) = arguments.first() else {
        return Err(engine_error("Scripts.setCallMissing requires 1 argument"));
    };
    // Reference `setCallMissing`: `AsObjectNoAddRef` yields a null pointer for
    // TJS `null` and `if(dsp)` skips it silently (`ScriptMgnIntf.cpp:1478-1492`);
    // a non-object raises the conversion error.
    let Variant::Object(closure) = first else {
        return Err(engine_error(
            "Scripts.setCallMissing: argument is not an object",
        ));
    };
    let Some(object) = closure.object() else {
        return Ok(Variant::Void);
    };
    let engine = resolved.engine();
    let ctx = resolved.ctx();
    // SAFETY: `bound` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let retained;
    let id = match object.engine_id() {
        Some(id) => id,
        None => {
            retained = retain_host_object(engine, object, &services.script_globals())
                .map_err(|error| engine_error(format!("Scripts.setCallMissing: {error}")))?;
            retained.raw_id()
        }
    };
    engine
        .set_call_missing(id)
        .map_err(|error| engine_error(format!("Scripts.setCallMissing: {error}")))?;
    Ok(Variant::Void)
}

fn native_get_class_names(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "getClassNames")?;
    let Some(first) = arguments.first() else {
        return Err(engine_error("Scripts.getClassNames requires 1 argument"));
    };
    let Variant::Object(closure) = first else {
        return Err(engine_error(
            "Scripts.getClassNames: argument is not an object",
        ));
    };
    let Some(object) = closure.object() else {
        return Err(engine_error(
            "Scripts.getClassNames: argument is not an object",
        ));
    };
    let engine = resolved.engine();
    let names = match object.engine_id() {
        Some(id) => engine
            .class_names(id)
            .map_err(|error| engine_error(format!("Scripts.getClassNames: {error}")))?,
        None => {
            let list: Vec<TjsValue> = object
                .class_names()
                .into_iter()
                .map(|name| TjsValue::String(name.to_string()))
                .collect();
            crate::natives::construct::array_of(engine, &list)
                .map_err(|error| engine_error(format!("Scripts.getClassNames: {error}")))?
        }
    };
    let handle = CHandle::new(Rc::new(engine.share()), names)?;
    Ok(Variant::Object(Closure::bound(Rc::new(handle))))
}

fn native_get_trace_string(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "getTraceString")?;
    // Reference `limit = *param[0]` when present and non-void: the
    // `operator tjs_int` conversion truncates reals, parses strings and
    // raises on objects (`KAGParser`-style `AsInteger`,
    // `tjsVariant.h:933-935`; `ScriptMgnIntf.cpp:1453-1456`).
    let limit = match arguments.first() {
        Some(value) if !matches!(value, Variant::Void) => value
            .to_integer()
            .map(|limit| limit as i32)
            .map_err(|error| engine_error(format!("Scripts.getTraceString: {error}")))?,
        _ => 0,
    };
    // SAFETY: the engine is live and the returned string is malloc'd.
    let pointer = unsafe { tjs::tjs2_get_stack_trace_string(resolved.engine().raw(), limit) };
    if pointer.is_null() {
        // A VM with no installed stack tracer reports an empty trace string.
        return Ok(Variant::String(TjsString::new()));
    }
    // SAFETY: the pointer is NUL-terminated and owned by this caller.
    let trace = unsafe { CStr::from_ptr(pointer) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: the pointer was allocated by `tjs2_get_stack_trace_string`.
    unsafe { tjs::tjs2_free_string(pointer) };
    Ok(Variant::String(TjsString::from(trace)))
}

fn native_dump(engine: *mut c_void, _arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "dump")?;
    resolved
        .engine()
        .dump()
        .map_err(|error| engine_error(format!("Scripts.dump: {error}")))?;
    Ok(Variant::Void)
}

// ---------------------------------------------------------------------------
// textEncoding property
// ---------------------------------------------------------------------------

fn native_text_encoding_get(engine: *mut c_void) -> Result<Variant, ObjectError> {
    let Some(resolved) = binding::resolve(engine as *mut Engine) else {
        return Ok(Variant::Void);
    };
    let ctx = resolved.ctx();
    // SAFETY: `resolve` succeeded for the installed, live binding.
    let services = unsafe { ctx.services() };
    // The unset default reports the reference's `G_DefaultReadEncoding`
    // (`TextStream.cpp:17`); a script-set spelling is reported verbatim
    // (through the `sjis`/`utf8` alias normalization).
    let value = services
        .state::<ScriptsState>()
        .text_encoding
        .clone()
        .unwrap_or_else(|| "UTF-8".to_string());
    Ok(Variant::String(TjsString::from(value)))
}

fn native_text_encoding_set(engine: *mut c_void, value: &Variant) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "textEncoding")?;
    let ctx = resolved.ctx();
    // SAFETY: `bound` succeeded for the installed, live binding.
    let services = unsafe { ctx.services() };
    let name = variant_string(value);
    services.state::<ScriptsState>().text_encoding = Some(reference_read_encoding(&name));
    Ok(Variant::Void)
}

/// Attach `globals` to the engine a Rust-executed script runs on.
///
/// The compiled VM keeps its globals on the engine's global object; the Rust
/// executor keeps them in the store, so a later Rust script entry must use the
/// same store as the one this entry ran with.
pub(crate) fn attach_script_globals(engine: &Tjs2Engine, globals: &SharedGlobals) {
    engine.attach_script_globals(std::rc::Rc::clone(globals));
}

fn static_method(
    f: fn(*mut c_void, &[Variant]) -> Result<Variant, ObjectError>,
    engine: *mut c_void,
) -> MemberFn {
    native_seam::static_member(move |_class, arguments, _objthis| f(engine, arguments))
}

fn scripts_class(engine: *mut c_void) -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        ("execStorage", static_method(native_exec_storage, engine)),
        ("evalStorage", static_method(native_eval_storage, engine)),
        ("exec", static_method(native_exec, engine)),
        ("eval", static_method(native_eval, engine)),
        (
            "compileStorage",
            static_method(native_compile_storage, engine),
        ),
        (
            "setCallMissing",
            static_method(native_set_call_missing, engine),
        ),
        (
            "getClassNames",
            static_method(native_get_class_names, engine),
        ),
        (
            "getTraceString",
            static_method(native_get_trace_string, engine),
        ),
        ("dump", static_method(native_dump, engine)),
        (
            "textEncoding",
            native_seam::class_property(
                move || native_text_encoding_get(engine),
                Some(move |value: &Variant| native_text_encoding_set(engine, value)),
            ),
        ),
    ];
    NativeClass::new("Scripts", Rc::new(()), table, None)
}

/// Register the `Scripts` native class (static members plus the
/// `textEncoding` property).
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let raw = unsafe { ctx.engine() }.raw() as *mut c_void;
    ctx.register_rust_class(scripts_class(raw))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use fs::FileSystem;
    use tjs::Tjs2Engine;

    use super::{compile_output_path, describe_failure, error_source_line, script_failure_message};

    use crate::CompatHost;
    use crate::engine_api::Storage;
    use crate::native_util::test_vm_lock;
    use crate::natives::NativeTiming;

    /// A compiled output name resolves below the project directory, which is
    /// the current storage directory of a script that calls `compileStorage`
    /// (`reference/krkr2/cpp/core/base/StorageIntf.cpp:165-166`, `:347-367`,
    /// `:1130-1154`).
    #[test]
    fn compiled_output_resolves_below_the_project_directory() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock before the epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("krkr-compile-output-{nanos}"));
        std::fs::create_dir_all(&root).expect("create project directory");
        let storage =
            Storage::mount_archives(FileSystem::host(&root), &root, std::iter::empty::<&str>())
                .expect("mount storage");
        assert_eq!(
            compile_output_path(&storage, "out.tjsb").expect("bare output"),
            root.join("out.tjsb")
        );
        assert_eq!(
            compile_output_path(&storage, "file://./app.tjsb").expect("application output"),
            root.join("app.tjsb")
        );
        let error = compile_output_path(&storage, "data.xp3>out.tjsb")
            .expect_err("an archive cannot receive a compiled output");
        assert!(error.contains("Cannot write to archive"), "{error}");
        std::fs::remove_dir_all(&root).expect("remove project directory");
    }

    /// A bound VM with the compat surface installed, for the timing tests.
    struct Env {
        host: CompatHost,
        engine: Box<Tjs2Engine>,
    }

    impl Env {
        fn new() -> Env {
            let engine = Box::new(Tjs2Engine::new().expect("create engine"));
            let mut host = CompatHost::new();
            host.install(&engine).expect("install compat surface");
            Env { host, engine }
        }
    }

    /// A script dominated by one native is attributed to that native's name.
    #[test]
    fn native_timing_attributes_a_dominated_script() {
        let _lock = test_vm_lock();
        let env = Env::new();
        env.host.begin_native_timing();
        env.engine
            .exec_script(
                "Scripts.exec('var total = 0; for(var i = 0; i < 400000; i++) total += i;', 'slow');",
                "timing-attribution",
            )
            .expect("run the busy script");
        env.host.end_native_timing();

        let timing = env.host.services().state::<NativeTiming>();
        let recorded = timing.recorded();
        assert_eq!(recorded.len(), 1);
        let entry = recorded
            .iter()
            .find(|entry| entry.0 == "Scripts.exec")
            .expect("Scripts.exec is recorded");
        assert_eq!(entry.1, 1);
        assert!(entry.2 > 0);
    }

    /// A fast native reports below the threshold; one that reaches it reports
    /// above.
    #[test]
    fn native_timing_report_level_tracks_the_threshold() {
        let timing = NativeTiming::default();
        timing.begin();
        timing.record("Scripts.exec", Duration::from_micros(1));
        let (slow, line) = timing.format_report().expect("a report");
        assert!(!slow);
        assert!(line.contains("Scripts.exec"));

        timing.begin();
        timing.record("Scripts.exec", Duration::from_millis(120));
        let (slow, _) = timing.format_report().expect("a report");
        assert!(slow);
    }

    /// The failure diagnostic reads the `<block>(<line>):` prefix the VM's
    /// error conversion produces and ignores a message without one.
    #[test]
    fn error_source_line_reads_the_reported_line() {
        assert_eq!(
            error_source_line("TJS error: Initialize.tjs(579): script exception"),
            Some(579)
        );
        assert_eq!(error_source_line("TJS error: (12): boom"), Some(12));
        assert_eq!(error_source_line("TJS error: boom"), None);
        assert_eq!(error_source_line("TJS error: blocked"), None);
    }

    /// The reported failure carries the statement it names, keeps the
    /// position, and keeps the message after it verbatim.
    #[test]
    fn a_failure_shows_the_statement_it_names() {
        let source = "// header\r\nif(!System.createAppLock(\"x\")){\r\n}\r\n";
        assert_eq!(
            describe_failure(
                source,
                "Initialize.tjs(2): Cannot convert the variable type (() to Object)"
            ),
            "Initialize.tjs(2): if(!System.createAppLock(\"x\")){ — Cannot convert the variable type (() to Object)"
        );
        // no position, a line past the text, and a text that holds no statement
        // are reported as the failure already words itself
        assert_eq!(
            describe_failure(source, "script exception"),
            "script exception"
        );
        assert_eq!(
            describe_failure(source, "Initialize.tjs(9): boom"),
            "Initialize.tjs(9): boom"
        );
        assert_eq!(
            describe_failure("a\n\n", "Initialize.tjs(2): boom"),
            "Initialize.tjs(2): boom"
        );
    }

    /// An error with no reported line falls back to a bounded head of the
    /// script and states how many lines it left out.
    #[test]
    fn failure_message_uses_the_head_without_a_reported_line() {
        let source = (1..=100)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let message = script_failure_message("foo.tjs", &source, "TJS error: boom");
        assert!(message.contains("source lines 1-40 of 100:"), "{message}");
        assert!(message.contains("    40| line 40"), "{message}");
        assert!(!message.contains("line 41"), "{message}");
        assert!(message.contains("more line(s) not shown"), "{message}");
    }
}
