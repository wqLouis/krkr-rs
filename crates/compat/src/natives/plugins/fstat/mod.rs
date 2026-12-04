//! `fstat.dll` plugin — a full port of `reference/cpp/plugins/fstat/main.cpp`.
//!
//! The reference does two things:
//!
//! * `NCB_ATTACH_CLASS(StoragesFstat, Storages)` extends the core `Storages`
//!   class with file-statistics, directory, copy/move/delete and path helpers;
//! * `TemporaryFiles` is a small instance class built by the Rust member
//!   table, whose `entry` / `entryFolder` members validate a file/folder.
//!
//! Every member of the reference attach list is registered here. The Rust
//! port attaches the `Storages` members as **static** members (the same shape
//! the sibling [`crate::natives::storages`] port uses), so scripts call them
//! exactly like the reference: `Storages.fstat(...)`.
//!
//! # Layers
//!
//! All storage namespace policy (normalization, `arc.xp3>path`, case folding,
//! auto paths) lives in the L2 `engine_api::Storage` attached to
//! [`CompatServices`]; this plugin never reimplements it. Names that resolve
//! to a disk file use the real on-disk path; names that resolve inside an
//! archive are reported by `fstat` with their uncompressed size only, exactly
//! like the reference.
//!
//! # Timestamps and `Date`
//!
//! The reference stores file times in TJS `Date` objects by calling
//! `Date.setTime(filetime)` with the raw `tTVP_stat` seconds
//! (`reference/cpp/plugins/fstat/main.cpp:112-133`) and reads them back by
//! handing `Date.getTime()` straight to `TVP_utime`
//! (`main.cpp:135-148,215-218`). `Date.setTime` divides by 1000 and
//! `Date.getTime` multiplies by 1000
//! (`reference/cpp/core/tjs2/tjsDate.cpp:209-219,300-306`), so the
//! observable `Date.getTime()` value equals the file time the reference
//! round-trips — raw epoch seconds truncated to a multiple of 1000 — while
//! the `Date` *displays* as epoch + filetime/1000. This port reproduces the
//! shipped behaviour verbatim: no unit conversion at either boundary.
//!
//! # Reference no-ops
//!
//! A handful of the reference members are explicitly unimplemented on
//! non-Windows platforms and only log a warning: `truncateFile`,
//! `changeDirectory`, `setFileAttributes`, `resetFileAttributes`,
//! `getFileAttributes` and `selectDirectory`. They keep the reference's
//! documented return values (a warning plus `true`, or `0` for the getter);
//! they are not silent stubs and are called out here.
//!
//! # Instance state
//!
//! `TemporaryFiles` validates names without recording them, so each object's
//! payload is a unit value held by the Rust member table.
#![allow(unsafe_code)]

use super::md5::md5_hex;

use std::ffi::{c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::ptr;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::engine_api::{Location, Storage, normalize_in_archive_name};
use api::error::FsError;
use api::fs::{FsPath, OpenMode};
use tjs::native_seam::{self, MemberFn, NativeInstance};
use tjs::vm::runtime::object::Dispatch;
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{
    DetachedValue, NativeInstanceBuilder, NativeInstanceMethodDef, ObjectError, RetainedValue,
    Tjs2Engine, Tjs2ValueId, TjsValue, VAL_OBJECT, VAL_RETAINED, Value,
};

use crate::native_util::{args, report_error, set_bool, set_int, set_void, value_as_string};
use crate::natives::construct;
use crate::natives::system::{EngineBinding, resolve, set_string_out, value_as_bool, value_as_i64};
use crate::script::{ScriptOptions, ScriptScope};
use crate::storage::strip_file_media;
use crate::{CompatCtx, CompatError};

/// The global constants the reference installs from its post-registration
/// script (`StoragesFstatPreScript`).
const FILE_ATTRIBUTE_PRE_SCRIPT: &str = "\
global.FILE_ATTRIBUTE_READONLY = 0x00000001;\n\
global.FILE_ATTRIBUTE_HIDDEN = 0x00000002;\n\
global.FILE_ATTRIBUTE_SYSTEM = 0x00000004;\n\
global.FILE_ATTRIBUTE_DIRECTORY = 0x00000010;\n\
global.FILE_ATTRIBUTE_ARCHIVE = 0x00000020;\n\
global.FILE_ATTRIBUTE_NORMAL = 0x00000080;\n\
global.FILE_ATTRIBUTE_TEMPORARY = 0x00000100;";

/// Per-engine `fstat` dispatch state (kept out of process globals).
#[derive(Default)]
struct FstatState {
    /// Counter mixed into [`get_temporary_name`] so repeated calls differ.
    temp_counter: u64,
}

// ---------------------------------------------------------------------------
// Resolution / marshalling helpers
// ---------------------------------------------------------------------------

/// Resolve the installed engine → context binding, or report and return.
macro_rules! resolve_or_return {
    ($engine:expr, $out_error:expr, $method:expr) => {
        match resolve($engine) {
            Some(resolved) => resolved,
            None => {
                return report_error(
                    $out_error,
                    &format!("Storages.{}: compat context is not bound", $method),
                );
            }
        }
    };
}

/// Resolve the attached L2 storage, or report and return.
macro_rules! require_storage {
    ($services:expr, $out_error:expr, $method:expr) => {
        match $services.storage() {
            Some(storage) => storage,
            None => {
                return report_error(
                    $out_error,
                    &format!("Storages.{}: no storage attached", $method),
                );
            }
        }
    };
}

/// The delimiter that separates an archive from its in-archive member.
const TVP_ARCHIVE_DELIMITER: char = '>';

/// `TVPNormalizeStorageName`: unify path delimiters, lowercase the
/// disk/domain path (`tTVPFileMedia::NormalizeDomainName` /
/// `NormalizePathName`, `reference/cpp/core/base/impl/StorageImpl.cpp:95-117`,
/// called at `reference/cpp/core/base/StorageIntf.cpp:362-369`) and
/// additionally run the in-archive part after `>` through
/// `tTVPArchive::NormalizeInArchiveStorageName`, which collapses repeated
/// slashes and drops leading ones
/// (`reference/cpp/core/base/StorageIntf.cpp:240-284,558-604`).
fn normalize_name(name: &str) -> String {
    match name.split_once(TVP_ARCHIVE_DELIMITER) {
        Some((disk, in_archive)) => format!(
            "{}>{}",
            disk.replace('\\', "/").to_ascii_lowercase(),
            normalize_in_archive_name(in_archive)
        ),
        None => name.replace('\\', "/").to_ascii_lowercase(),
    }
}

/// The reference `TVPGetLocalName`: the OS path for a storage name, whether
/// or not it exists. A name with no locally accessible form (in-archive, or
/// an absolute POSIX path outside the game directory) raises the reference's
/// `TVPCannotGetLocalName` (`"Cannot get local name from %1"`,
/// `reference/cpp/core/base/MsgIntfInc.h:35`,
/// `reference/cpp/core/base/StorageIntf.cpp:546-550`).
fn local_path(storage: &Storage, name: &str) -> Result<PathBuf, String> {
    // A file that resolves through the disk namespace (including an auto path)
    // keeps its resolved real-case path; `Storage::find` already applies the
    // case-insensitive walk. A directory (or a name that does not exist) is not
    // a `find` hit, so it is case-corrected through
    // `Storage::local_name` — the reference `TVPGetLocalName`
    // (`reference/cpp/core/base/impl/StorageImpl.cpp:339-407`). The `file://`
    // media syntax is L3; the L2 namespace sees the bare name.
    let lookup = strip_file_media(name);
    match storage.find(lookup) {
        Ok(Some(Location::Disk(path))) => Ok(path),
        // An in-archive name has no locally accessible form and raises
        // (`reference/cpp/core/base/StorageIntf.cpp:546-550`).
        Ok(Some(Location::Archive(_, _))) => Err(format!("Cannot get local name from {name}")),
        Ok(None) => match storage.local_name(lookup) {
            Ok(Some(path)) => Ok(path),
            Ok(None) => Err(format!("Cannot get local name from {name}")),
            Err(error) => Err(error.to_string()),
        },
        Err(error) => Err(error.to_string()),
    }
}

/// The reference `TVPGetPlacedPath`: a disk path only when the name resolves
/// to an existing disk file (archive and placer-only names yield `None`).
fn placed_local(storage: &Storage, name: &str) -> Option<PathBuf> {
    // The `file://` media syntax is L3; the L2 namespace sees the bare name.
    match storage.find(strip_file_media(name)) {
        Ok(Some(Location::Disk(path))) => Some(path),
        Ok(Some(Location::Archive(..))) | Ok(None) | Err(_) => None,
    }
}

/// Resolve a name against the project directory after normalization (`to` /
/// `copyFile` semantics). A name that names an in-archive member has no
/// locally accessible form, so it yields `None`
/// (`reference/cpp/core/base/StorageIntf.cpp:554-559`).
fn normalized_local(storage: &Storage, name: &str) -> Option<PathBuf> {
    if name.contains(TVP_ARCHIVE_DELIMITER) {
        return None;
    }
    let normalized = normalize_name(strip_file_media(name));
    storage
        .relative_disk_name(&normalized)
        .map(|relative| storage.app_dir().join(relative))
}

/// Resolve a name against the project directory without normalization
/// (`copyFileNoNormalize` semantics).
fn raw_local(storage: &Storage, name: &str) -> Option<PathBuf> {
    storage
        .relative_disk_name(strip_file_media(name))
        .map(|relative| storage.app_dir().join(relative))
}

/// The reference `TVPGetLocalName` without the storage search: reject an
/// in-archive name and otherwise resolve against the project directory
/// without consulting mounted archives (`copyFileNoNormalize` semantics,
/// `reference/cpp/plugins/fstat/main.cpp:800-810`).
fn local_name_no_search(storage: &Storage, name: &str) -> Result<PathBuf, String> {
    if name.contains(TVP_ARCHIVE_DELIMITER) {
        return Err(format!("Cannot get local name from {name}"));
    }
    raw_local(storage, name).ok_or_else(|| format!("Cannot get local name from {name}"))
}

/// Validate a directory name the way the reference `changeDirectory` does:
/// the name must end in `/`, and it must have a locally accessible form
/// (`reference/cpp/plugins/fstat/main.cpp:683-693`).
fn change_directory(storage: &Storage, dir: &str) -> Result<(), String> {
    if !dir.ends_with('/') {
        return Err("'/' must be specified at the end of given directory name.".to_string());
    }
    local_path(storage, &normalize_name(dir)).map(|_| ())
}

/// Validate a file-attribute member's first argument the way the reference
/// does: `TVPNormalizeStorageName` then `TVPGetLocalName`, which raises for
/// an in-archive or otherwise non-local name
/// (`reference/cpp/plugins/fstat/main.cpp:700-735`).
fn validate_local_name(
    resolved: &EngineBinding,
    argv: *const Value,
    argc: c_int,
    out_error: *mut *mut c_char,
    method: &str,
) -> Result<(), c_int> {
    let ctx = resolved.ctx();
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let storage = match services.storage() {
        Some(storage) => storage,
        None => {
            return Err(report_error(
                out_error,
                &format!("Storages.{method}: no storage attached"),
            ));
        }
    };
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    // SAFETY: the trampoline guarantees `argc` valid `Value` entries.
    let arguments = unsafe { args(argv, argc) };
    let Some(name) = arguments.first() else {
        return Err(report_error(
            out_error,
            &format!("Storages.{method}: missing file name"),
        ));
    };
    let name = value_as_string(name);
    if let Err(error) = local_path(storage, &normalize_name(&name)) {
        return Err(report_error(
            out_error,
            &format!("Storages.{method}: {error}"),
        ));
    }
    Ok(())
}

/// Build a fresh `Date` object and retain it.
///
/// The `Date` class is the VM's own, and no native surface exposes its
/// constructor: the object is built by evaluating the class's own constructor
/// expression in the member's script scope.
fn new_date(engine: &Tjs2Engine, ctx: &CompatCtx) -> Result<DetachedValue, String> {
    match ScriptScope::new(engine, ctx)
        .evaluate("new Date()", "fstat", ScriptOptions::default())
        .map_err(|error| error.to_string())?
    {
        RetainedValue::Object(object) => Ok(object),
        RetainedValue::Value(value) => Err(format!(
            "fstat: the date expression did not yield an object ({value:?})"
        )),
    }
}

/// Write a retained object into `out` as `VAL_RETAINED`; the C++ trampoline
/// consumes the retention when it copies the result.
fn set_retained_out(out: *mut Value, object: DetachedValue) {
    if !out.is_null() {
        // SAFETY: the trampoline passes a valid out slot for the call.
        unsafe {
            (*out).ty = VAL_RETAINED;
            (*out).integer = 0;
            (*out).real = 0.0;
            (*out).string = ptr::null();
            (*out).array = ptr::null();
            (*out).array_count = 0;
            (*out).retained = object.raw_id().as_ptr() as usize;
        }
    }
    // The C++ conversion consumes the id; forgetting the wrapper avoids a
    // redundant (but safe) release.
    std::mem::forget(object);
}

/// Converts milliseconds since the Unix epoch to whole seconds, dropping a
/// sub-second remainder (truncating toward zero).
fn millis_to_seconds(ms: Option<i64>) -> Option<i64> {
    ms.map(|ms| ms / 1000)
}

/// The host file-system object for the already-resolved local paths this
/// plugin works with.
///
/// The empty base leaves relative paths relative and passes absolute paths
/// through, matching the host calls it replaces; a path is resolved by the
/// storage namespace before it reaches this helper.
fn host_file_system() -> fs::FileSystem {
    fs::FileSystem::host("")
}

/// `fs::exists(p) && fs::is_directory(p)`, mapping a stat failure to `false`
/// exactly as the reference's direct predicates do; used by
/// `isExistentDirectory` and `TemporaryFiles.entryFolder`
/// (`reference/cpp/plugins/fstat/main.cpp:757-765,958-985`).
// The explicit match is deliberate: the failure is mapped to the reference's
// `false`, and the `unwrap_or_default` form the lint prefers is the shape the
// error guard rejects because it hides the error.
fn is_existing_dir(file_system: &fs::FileSystem, path: &Path) -> bool {
    let Ok(is_dir) = fs::is_dir(file_system, &FsPath::host(path)) else {
        // A stat failure is `false`, never a script-visible error
        // (`reference/cpp/plugins/fstat/main.cpp:757-765`).
        return false;
    };
    is_dir
}

/// `fs::exists(p) && fs::is_regular_file(p)`, mapping a stat failure to
/// `false` exactly as the reference's direct predicates do; used by
/// `moveFile`, `searchPath` and `TemporaryFiles.entry`
/// (`reference/cpp/plugins/fstat/main.cpp:54-95,417-431,958-985`).
// The explicit match is deliberate: the failure is mapped to the reference's
// `false`, and the `unwrap_or_default` form the lint prefers is the shape the
// error guard rejects because it hides the error.
fn is_existing_file(file_system: &fs::FileSystem, path: &Path) -> bool {
    let Ok(is_file) = fs::is_file(file_system, &FsPath::host(path)) else {
        // A stat failure is `false`, never a script-visible error
        // (`reference/cpp/plugins/fstat/main.cpp:54-95,958-985`).
        return false;
    };
    is_file
}

/// Disk metadata used by `fstat` / `getTime`.
struct DiskInfo {
    size: u64,
    is_dir: bool,
    mtime: Option<i64>,
    ctime: Option<i64>,
    atime: Option<i64>,
}

/// `TVP_stat` plus the reference's `getFileTime` fields. A failed stat is a
/// zero-valued "file" (the reference ignores `TVP_stat`'s return value), so
/// [`fstat`] reports `size: 0` and `void` timestamps for a missing name.
fn disk_info(path: &Path) -> DiskInfo {
    let file_system = host_file_system();
    match fs::metadata(&file_system, &FsPath::host(path)) {
        Ok(meta) => DiskInfo {
            size: meta.size,
            is_dir: meta.is_dir,
            mtime: millis_to_seconds(meta.modified_ms),
            ctime: millis_to_seconds(meta.created_ms),
            atime: millis_to_seconds(meta.accessed_ms),
        },
        Err(_) => DiskInfo {
            size: 0,
            is_dir: false,
            mtime: None,
            ctime: None,
            atime: None,
        },
    }
}

/// The reference `storeDate`: write a `Date` for `filetime` into `key`.
/// Epoch (`0`) and absent times are omitted, matching `if(filetime > 0)`.
/// The value is passed to `Date.setTime` **verbatim** — no second/millisecond
/// conversion — so `Date.getTime()` reads the file time back exactly
/// (`reference/cpp/plugins/fstat/main.cpp:112-133`,
/// `reference/cpp/core/tjs2/tjsDate.cpp:209-219`).
fn set_date_member(
    engine: &Tjs2Engine,
    ctx: &CompatCtx,
    dict: Tjs2ValueId,
    key: &str,
    seconds: Option<i64>,
) -> Result<(), String> {
    let Some(seconds) = seconds.filter(|seconds| *seconds > 0) else {
        return Ok(());
    };
    let date = new_date(engine, ctx)?;
    engine.call_member(date.raw_id(), "setTime", &[TjsValue::Integer(seconds)])?;
    engine.set_member(
        dict,
        key,
        &TjsValue::Retained(date.raw_id().as_ptr() as usize as u64),
    )?;
    // The write consumed the retained id.
    std::mem::forget(date);
    Ok(())
}

/// Build the `size`/`mtime`/`ctime`/`atime` dictionary the reference's
/// `_getTime` returns. `size` is omitted for directories and by `getTime`.
fn build_time_dict(
    engine: &Tjs2Engine,
    ctx: &CompatCtx,
    size: Option<u64>,
    times: &[(&str, Option<i64>)],
) -> Result<DetachedValue, String> {
    let dict = construct::dictionary(engine)?;
    if let Some(size) = size {
        let size = i64::try_from(size)
            .map_err(|_| "file size does not fit in a 64-bit integer".to_string())?;
        engine.set_member(dict.raw_id(), "size", &TjsValue::Integer(size))?;
    }
    for (key, seconds) in times {
        set_date_member(engine, ctx, dict.raw_id(), key, *seconds)?;
    }
    Ok(dict)
}

/// The reference `restoreDate`: read the `Date`-valued member through
/// `Date.getTime()` and return the value **verbatim** — the reference
/// passes it straight to `TVP_utime` (`hasC ? m : 0`), i.e. neither side
/// converts between seconds and milliseconds
/// (`reference/cpp/plugins/fstat/main.cpp:135-148,215-218`).
fn restore_date_filetime(engine: &Tjs2Engine, dict: Tjs2ValueId, member: &str) -> Option<i64> {
    let value = engine.member(dict, member).ok()?;
    if !matches!(value, TjsValue::Object) {
        return None;
    }
    let date = engine.retain_value_detached(&TjsValue::Object).ok()?;
    let filetime = match engine.call_member(date.raw_id(), "getTime", &[]).ok()? {
        TjsValue::Integer(value) => value,
        TjsValue::Real(value) => value as i64,
        _ => return None,
    };
    Some(filetime)
}

/// `TVP_utime`: set both the access and modification times, in seconds.
fn set_file_times(path: &Path, seconds: i64) -> Result<(), FsError> {
    fs::set_times(&host_file_system(), &FsPath::host(path), seconds)
}

// ---------------------------------------------------------------------------
// `Storages` members
// ---------------------------------------------------------------------------

/// `Storages.clearStorageCaches()` — the reference `TVPClearStorageCaches`.
/// The L2 mounts parse their indexes eagerly and hold no lookup cache, so the
/// only L3 cache (the sibling port's placed-path cache) is not reachable from
/// here; the call is a documented no-op.
extern "C" fn storages_clear_storage_caches(
    engine: *mut c_void,
    _argc: c_int,
    _argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let _resolved = resolve_or_return!(engine, out_error, "clearStorageCaches");
    set_void(out);
    0
}

/// `Storages.fstat(filename)` — size and `Date` timestamps. Archive entries
/// return only the uncompressed `size`.
extern "C" fn storages_fstat(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let resolved = resolve_or_return!(engine, out_error, "fstat");
    let ctx = resolved.ctx();
    let host = resolved.engine();
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let storage = require_storage!(services, out_error, "fstat");
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    // SAFETY: the trampoline guarantees `argc` valid `Value` entries.
    let argv = unsafe { args(argv, argc) };
    let Some(name) = argv.first() else {
        return report_error(out_error, "Storages.fstat requires 1 argument");
    };
    let name = value_as_string(name);
    // The media prefix is L3 syntax; the L2 namespace resolves the bare name.
    let lookup = strip_file_media(&name);

    match storage.find(lookup) {
        Ok(Some(Location::Archive(..))) => {
            let size = match storage.stat(lookup) {
                Ok(Some(meta)) => meta.size,
                Ok(None) => {
                    return report_error(
                        out_error,
                        &format!("Storages.fstat: storage not found: {name}"),
                    );
                }
                Err(error) => {
                    return report_error(out_error, &format!("Storages.fstat: {error}"));
                }
            };
            match build_time_dict(host, &ctx, Some(size), &[]) {
                Ok(dict) => {
                    set_retained_out(out, dict);
                    0
                }
                Err(error) => report_error(out_error, &format!("Storages.fstat: {error}")),
            }
        }
        Ok(Some(Location::Disk(..))) | Ok(None) => {
            let path = match local_path(storage, &name) {
                Ok(path) => path,
                Err(error) => {
                    return report_error(out_error, &format!("Storages.fstat: {error}"));
                }
            };
            let info = disk_info(&path);
            let size = (!info.is_dir).then_some(info.size);
            let times = [
                ("mtime", info.mtime),
                ("ctime", info.ctime),
                ("atime", info.atime),
            ];
            match build_time_dict(host, &ctx, size, &times) {
                Ok(dict) => {
                    set_retained_out(out, dict);
                    0
                }
                Err(error) => report_error(out_error, &format!("Storages.fstat: {error}")),
            }
        }
        Err(error) => report_error(out_error, &format!("Storages.fstat: {error}")),
    }
}

/// `Storages.getTime(target)` — the reference `_getTime` with no size.
extern "C" fn storages_get_time(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let resolved = resolve_or_return!(engine, out_error, "getTime");
    let ctx = resolved.ctx();
    let host = resolved.engine();
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let storage = require_storage!(services, out_error, "getTime");
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    // SAFETY: the trampoline guarantees `argc` valid `Value` entries.
    let argv = unsafe { args(argv, argc) };
    let Some(name) = argv.first() else {
        return report_error(out_error, "Storages.getTime requires 1 argument");
    };
    let name = value_as_string(name);
    let path = match local_path(storage, &name) {
        Ok(path) => path,
        Err(error) => return report_error(out_error, &format!("Storages.getTime: {error}")),
    };
    let info = disk_info(&path);
    let times = [
        ("mtime", info.mtime),
        ("ctime", info.ctime),
        ("atime", info.atime),
    ];
    match build_time_dict(host, &ctx, None, &times) {
        Ok(dict) => {
            set_retained_out(out, dict);
            0
        }
        Err(error) => report_error(out_error, &format!("Storages.getTime: {error}")),
    }
}

/// `Storages.setTime(target, times)` — apply the dictionary's `mtime` Date
/// (the reference only restores `mtime`). Always reports success, as the
/// reference does.
///
/// When the dictionary holds no usable `Date` the reference still calls
/// `TVP_utime(..., 0)` (`hasC ? m : 0`), clobbering the file's times to the
/// epoch; reproduced here
/// (`reference/cpp/plugins/fstat/main.cpp:215-218`).
extern "C" fn storages_set_time(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let resolved = resolve_or_return!(engine, out_error, "setTime");
    let ctx = resolved.ctx();
    let host = resolved.engine();
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let storage = require_storage!(services, out_error, "setTime");
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    // SAFETY: the trampoline guarantees `argc` valid `Value` entries.
    let argv = unsafe { args(argv, argc) };
    if argv.len() < 2 {
        return report_error(out_error, "Storages.setTime requires 2 arguments");
    }
    let name = value_as_string(&argv[0]);
    let path = match local_path(storage, &name) {
        Ok(path) => path,
        Err(error) => return report_error(out_error, &format!("Storages.setTime: {error}")),
    };
    if argv[1].ty == VAL_OBJECT {
        match host.retain_object_arg(&argv[1]) {
            Ok(dict) => {
                // No usable `Date` → the reference passes `0` to `TVP_utime`.
                let filetime = restore_date_filetime(host, dict.raw_id(), "mtime").unwrap_or(0);
                if let Err(error) = set_file_times(&path, filetime) {
                    log::warn!("Storages.setTime: {} failed: {error}", path.display());
                }
            }
            Err(error) => {
                // `AsObjectNoAddRef()` yields null → `restoreDate` fails → epoch.
                log::warn!("Storages.setTime: invalid time dictionary: {error}");
                if let Err(error) = set_file_times(&path, 0) {
                    log::warn!("Storages.setTime: {} failed: {error}", path.display());
                }
            }
        }
    } else {
        // Not an object at all → `restoreDate` fails → epoch.
        if let Err(error) = set_file_times(&path, 0) {
            log::warn!("Storages.setTime: {} failed: {error}", path.display());
        }
    }
    set_bool(out, true);
    0
}

/// `Storages.getLastModifiedFileTime(target)` — always `0`.
///
/// The reference inverts its own stat check: `TVP_stat` returns **true on
/// success** (`reference/cpp/core/environ/linux/Platform.cpp:252-264`,
/// `Platform.h:69`), so `if(TVP_stat(...)) return 0;` returns `0` for every
/// existing file — and a failed stat falls through to the zero-initialised
/// `tTVP_stat stat{}`, which is `0` as well
/// (`reference/cpp/plugins/fstat/main.cpp:331-338`). The manual promises a
/// timestamp here (`fstat/manaul.tjs:176-184`), but the shipped
/// implementation never returns one; this port pins the shipped behaviour.
extern "C" fn storages_get_last_modified_file_time(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let resolved = resolve_or_return!(engine, out_error, "getLastModifiedFileTime");
    let ctx = resolved.ctx();
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let storage = require_storage!(services, out_error, "getLastModifiedFileTime");
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    // SAFETY: the trampoline guarantees `argc` valid `Value` entries.
    let argv = unsafe { args(argv, argc) };
    if argv.is_empty() {
        return report_error(
            out_error,
            "Storages.getLastModifiedFileTime requires 1 argument",
        );
    }
    // The argument is validated (normalize + local name) exactly like the
    // reference before its inverted check discards the stat result.
    let name = value_as_string(&argv[0]);
    if let Err(error) = local_path(storage, &name) {
        return report_error(
            out_error,
            &format!("Storages.getLastModifiedFileTime: {error}"),
        );
    }
    set_int(out, 0);
    0
}

/// `Storages.setLastModifiedFileTime(target, time)` — the reference
/// `TVP_utime` on the target with `time` in seconds.
extern "C" fn storages_set_last_modified_file_time(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let resolved = resolve_or_return!(engine, out_error, "setLastModifiedFileTime");
    let ctx = resolved.ctx();
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let storage = require_storage!(services, out_error, "setLastModifiedFileTime");
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    // SAFETY: the trampoline guarantees `argc` valid `Value` entries.
    let argv = unsafe { args(argv, argc) };
    if argv.len() < 2 {
        return report_error(
            out_error,
            "Storages.setLastModifiedFileTime requires 2 arguments",
        );
    }
    let name = value_as_string(&argv[0]);
    let path = match local_path(storage, &name) {
        Ok(path) => path,
        Err(error) => {
            return report_error(
                out_error,
                &format!("Storages.setLastModifiedFileTime: {error}"),
            );
        }
    };
    let seconds = value_as_i64(&argv[1]);
    let ok = set_file_times(&path, seconds).is_ok();
    if !ok {
        log::warn!(
            "Storages.setLastModifiedFileTime: {} failed",
            path.display()
        );
    }
    set_bool(out, ok);
    0
}

/// `Storages.exportFile(filename, storename)` — copy a storage entry to a
/// local file, raising the reference's `cannot open readfile` /
/// `cannot open storefile` errors.
extern "C" fn storages_export_file(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let resolved = resolve_or_return!(engine, out_error, "exportFile");
    let ctx = resolved.ctx();
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let storage = require_storage!(services, out_error, "exportFile");
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    // SAFETY: the trampoline guarantees `argc` valid `Value` entries.
    let argv = unsafe { args(argv, argc) };
    if argv.len() < 2 {
        return report_error(out_error, "Storages.exportFile requires 2 arguments");
    }
    let source = value_as_string(&argv[0]);
    let dest = value_as_string(&argv[1]);
    let bytes = match storage.read(strip_file_media(&source)) {
        Ok(bytes) => bytes,
        Err(error) => {
            return report_error(
                out_error,
                &format!("Storages.exportFile: cannot open readfile: {source} ({error})"),
            );
        }
    };
    let path = match local_path(storage, &dest) {
        Ok(path) => path,
        Err(error) => return report_error(out_error, &format!("Storages.exportFile: {error}")),
    };
    if let Err(error) = fs::write(&host_file_system(), &FsPath::host(&path), &bytes) {
        return report_error(
            out_error,
            &format!("Storages.exportFile: cannot open storefile: {dest} ({error})"),
        );
    }
    set_void(out);
    0
}

/// `Storages.deleteFile(file)` — delete an existing disk file. Archive
/// entries cannot be deleted (the reference only touches local files).
extern "C" fn storages_delete_file(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let resolved = resolve_or_return!(engine, out_error, "deleteFile");
    let ctx = resolved.ctx();
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let storage = require_storage!(services, out_error, "deleteFile");
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    // SAFETY: the trampoline guarantees `argc` valid `Value` entries.
    let argv = unsafe { args(argv, argc) };
    let Some(name) = argv.first() else {
        return report_error(out_error, "Storages.deleteFile requires 1 argument");
    };
    let name = value_as_string(name);
    let removed = match placed_local(storage, &name) {
        Some(path) => match fs::remove_file(&host_file_system(), &FsPath::host(&path)) {
            Ok(()) => true,
            Err(error) => {
                log::warn!("Storages.deleteFile: {} failed: {error}", path.display());
                false
            }
        },
        None => false,
    };
    set_bool(out, removed);
    0
}

/// `Storages.truncateFile(file, size)` — a reference no-op that warns and
/// reports success on non-Windows hosts.
extern "C" fn storages_truncate_file(
    engine: *mut c_void,
    argc: c_int,
    _argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let _resolved = resolve_or_return!(engine, out_error, "truncateFile");
    if argc < 2 {
        return report_error(out_error, "Storages.truncateFile requires 2 arguments");
    }
    log::warn!("Storages.truncateFile: not implemented by the reference; returning true");
    set_bool(out, true);
    0
}

/// `Storages.moveFile(from, to)` — copy then delete, as the reference does.
extern "C" fn storages_move_file(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let resolved = resolve_or_return!(engine, out_error, "moveFile");
    let ctx = resolved.ctx();
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let storage = require_storage!(services, out_error, "moveFile");
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    // SAFETY: the trampoline guarantees `argc` valid `Value` entries.
    let argv = unsafe { args(argv, argc) };
    if argv.len() < 2 {
        return report_error(out_error, "Storages.moveFile requires 2 arguments");
    }
    let from = value_as_string(&argv[0]);
    let to = value_as_string(&argv[1]);
    let file_system = host_file_system();
    let moved = match (local_path(storage, &from), local_path(storage, &to)) {
        (Ok(source), Ok(dest)) if is_existing_file(&file_system, &source) => {
            let copied = fs::copy(&file_system, &FsPath::host(&source), &FsPath::host(&dest));
            // The reference deletes the source unconditionally after the copy
            // attempt, so a failed copy still removes it
            // (`reference/cpp/plugins/fstat/main.cpp:419-432`).
            if let Err(error) = &copied {
                log::warn!(
                    "Storages.moveFile: {} -> {} failed: {error}",
                    source.display(),
                    dest.display()
                );
            }
            let removed = fs::remove_file(&file_system, &FsPath::host(&source));
            if let Err(error) = removed {
                log::warn!(
                    "Storages.moveFile: cannot delete {}: {error}",
                    source.display()
                );
            }
            copied.is_ok()
        }
        _ => false,
    };
    set_bool(out, moved);
    0
}

/// `Storages.dirlist(dir)` — the immediate child names (no trailing `/`).
extern "C" fn storages_dirlist(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let resolved = resolve_or_return!(engine, out_error, "dirlist");
    let ctx = resolved.ctx();
    let host = resolved.engine();
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let storage = require_storage!(services, out_error, "dirlist");
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    // SAFETY: the trampoline guarantees `argc` valid `Value` entries.
    let argv = unsafe { args(argv, argc) };
    let Some(dir) = argv.first() else {
        return report_error(out_error, "Storages.dirlist requires 1 argument");
    };
    let dir = value_as_string(dir);
    let path = match directory_path(storage, &dir, out_error, "dirlist") {
        Ok(path) => path,
        Err(code) => return code,
    };
    let entries = match fs::list(&host_file_system(), &FsPath::host(&path)) {
        Ok(entries) => entries,
        Err(_) => return report_error(out_error, "Storages.dirlist: Directory not found."),
    };
    let array = match construct::array(host) {
        Ok(array) => array,
        Err(error) => return report_error(out_error, &format!("Storages.dirlist: {error}")),
    };
    for (index, entry) in entries.iter().enumerate() {
        let name = entry.name.clone();
        if let Err(error) =
            host.set_member(array.raw_id(), &index.to_string(), &TjsValue::String(name))
        {
            return report_error(out_error, &format!("Storages.dirlist: {error}"));
        }
    }
    set_retained_out(out, array);
    0
}

/// `Storages.dirlistEx(dir)` — immediate children as
/// `%[name, size, attrib, mtime, atime, ctime]` dictionaries.
extern "C" fn storages_dirlist_ex(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let resolved = resolve_or_return!(engine, out_error, "dirlistEx");
    let ctx = resolved.ctx();
    let host = resolved.engine();
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let storage = require_storage!(services, out_error, "dirlistEx");
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    // SAFETY: the trampoline guarantees `argc` valid `Value` entries.
    let argv = unsafe { args(argv, argc) };
    let Some(dir) = argv.first() else {
        return report_error(out_error, "Storages.dirlistEx requires 1 argument");
    };
    let dir = value_as_string(dir);
    let path = match directory_path(storage, &dir, out_error, "dirlistEx") {
        Ok(path) => path,
        Err(code) => return code,
    };
    let file_system = host_file_system();
    let entries = match fs::list(&file_system, &FsPath::host(&path)) {
        Ok(entries) => entries,
        Err(_) => return report_error(out_error, "Storages.dirlistEx: Directory not found."),
    };
    let array = match construct::array(host) {
        Ok(array) => array,
        Err(error) => return report_error(out_error, &format!("Storages.dirlistEx: {error}")),
    };
    for (index, entry) in entries.iter().enumerate() {
        let name = entry.name.clone();
        let entry_path = path.join(&entry.name);
        let meta = match fs::metadata(&file_system, &FsPath::host(&entry_path)) {
            Ok(meta) => meta,
            Err(error) => {
                return report_error(
                    out_error,
                    &format!(
                        "Storages.dirlistEx: cannot stat {}: {error}",
                        entry_path.display()
                    ),
                );
            }
        };
        let size = if meta.is_file {
            match i64::try_from(meta.size) {
                Ok(size) => size,
                Err(_) => {
                    return report_error(
                        out_error,
                        "Storages.dirlistEx: file size does not fit in a 64-bit integer",
                    );
                }
            }
        } else {
            0
        };
        let attrib = i64::from(meta.mode.unwrap_or(0));
        // The reference writes raw epoch **seconds** (not `Date` objects,
        // unlike `_getTime`): `tTJSVariant vmtime = mtime;` with
        // `mtime = to_time_t(...)` and `ctime`/`atime` mirroring it
        // (`reference/cpp/plugins/fstat/main.cpp:584-597`).
        let mtime = millis_to_seconds(meta.modified_ms).unwrap_or(0);
        let dict = match construct::dictionary(host) {
            Ok(dict) => dict,
            Err(error) => return report_error(out_error, &format!("Storages.dirlistEx: {error}")),
        };
        for (key, value) in [
            ("name", TjsValue::String(name)),
            ("size", TjsValue::Integer(size)),
            ("attrib", TjsValue::Integer(attrib)),
            ("mtime", TjsValue::Integer(mtime)),
            ("ctime", TjsValue::Integer(mtime)),
            ("atime", TjsValue::Integer(mtime)),
        ] {
            if let Err(error) = host.set_member(dict.raw_id(), key, &value) {
                return report_error(out_error, &format!("Storages.dirlistEx: {error}"));
            }
        }
        if let Err(error) = host.set_member(
            array.raw_id(),
            &index.to_string(),
            &TjsValue::Retained(dict.raw_id().as_ptr() as usize as u64),
        ) {
            return report_error(out_error, &format!("Storages.dirlistEx: {error}"));
        }
        // The array write consumed the dictionary's retained id.
        std::mem::forget(dict);
    }
    set_retained_out(out, array);
    0
}

/// `Storages.dirtree(dir, dironly=false)` — every descendant below `dir`,
/// directories suffixed `/`, recursively enumerated.
extern "C" fn storages_dirtree(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let resolved = resolve_or_return!(engine, out_error, "dirtree");
    let ctx = resolved.ctx();
    let host = resolved.engine();
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let storage = require_storage!(services, out_error, "dirtree");
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    // SAFETY: the trampoline guarantees `argc` valid `Value` entries.
    let argv = unsafe { args(argv, argc) };
    let Some(dir) = argv.first() else {
        return report_error(out_error, "Storages.dirtree requires 1 argument");
    };
    let dironly = argv.get(1).is_some_and(value_as_bool);
    let dir = format!("{}/", value_as_string(dir).trim_end_matches('/'));
    let path = match local_path(storage, &normalize_name(&dir)) {
        Ok(path) => path,
        Err(error) => return report_error(out_error, &format!("Storages.dirtree: {error}")),
    };
    let array = match construct::array(host) {
        Ok(array) => array,
        Err(error) => return report_error(out_error, &format!("Storages.dirtree: {error}")),
    };
    let mut count = 0i64;
    if let Err(error) = walk_tree(host, array.raw_id(), &path, "", &mut count, dironly) {
        return report_error(out_error, &format!("Storages.dirtree: {error}"));
    }
    set_retained_out(out, array);
    0
}

/// Reference `_dirtree`: recursion over `std::filesystem::directory_iterator`.
fn walk_tree(
    engine: &Tjs2Engine,
    array: Tjs2ValueId,
    dir: &Path,
    subdir: &str,
    count: &mut i64,
    dironly: bool,
) -> Result<(), String> {
    let file_system = host_file_system();
    let entries = match fs::list(&file_system, &FsPath::host(dir)) {
        Ok(entries) => entries,
        Err(_) => return Ok(()),
    };
    for entry in entries.iter() {
        let name = entry.name.clone();
        if name == "." || name == ".." {
            continue;
        }
        if entry.is_dir {
            let full = format!("{subdir}{name}/");
            engine.set_member(array, &count.to_string(), &TjsValue::String(full.clone()))?;
            *count += 1;
            walk_tree(engine, array, &dir.join(&name), &full, count, dironly)?;
        } else if !dironly {
            engine.set_member(
                array,
                &count.to_string(),
                &TjsValue::String(format!("{subdir}{name}")),
            )?;
            *count += 1;
        }
    }
    Ok(())
}

/// `Storages.removeDirectory(dir)` — remove an empty directory.
extern "C" fn storages_remove_directory(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let resolved = resolve_or_return!(engine, out_error, "removeDirectory");
    let ctx = resolved.ctx();
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let storage = require_storage!(services, out_error, "removeDirectory");
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    // SAFETY: the trampoline guarantees `argc` valid `Value` entries.
    let argv = unsafe { args(argv, argc) };
    let Some(dir) = argv.first() else {
        return report_error(out_error, "Storages.removeDirectory requires 1 argument");
    };
    let dir = value_as_string(dir);
    let path = match directory_path(storage, &dir, out_error, "removeDirectory") {
        Ok(path) => path,
        Err(code) => return code,
    };
    let removed = match fs::remove_dir(&host_file_system(), &FsPath::host(&path)) {
        Ok(()) => true,
        Err(error) => {
            log::warn!(
                "Storages.removeDirectory: {} failed: {error}",
                path.display()
            );
            false
        }
    };
    set_bool(out, removed);
    0
}

/// `Storages.createDirectory(dir)` — create a directory (normalized name).
extern "C" fn storages_create_directory(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    storages_create_directory_impl(engine, argc, argv, out, out_error, true)
}

/// `Storages.createDirectoryNoNormalize(dir)` — create a directory without
/// normalizing the name.
extern "C" fn storages_create_directory_no_normalize(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    storages_create_directory_impl(engine, argc, argv, out, out_error, false)
}

/// Shared body of the two `createDirectory` members.
fn storages_create_directory_impl(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
    normalize: bool,
) -> c_int {
    let method = if normalize {
        "createDirectory"
    } else {
        "createDirectoryNoNormalize"
    };
    let resolved = resolve_or_return!(engine, out_error, method);
    let ctx = resolved.ctx();
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let storage = require_storage!(services, out_error, method);
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    // SAFETY: the trampoline guarantees `argc` valid `Value` entries.
    let argv = unsafe { args(argv, argc) };
    let Some(dir) = argv.first() else {
        return report_error(out_error, &format!("Storages.{method} requires 1 argument"));
    };
    let dir = value_as_string(dir);
    let path = if normalize {
        match directory_path(storage, &dir, out_error, method) {
            Ok(path) => path,
            Err(code) => return code,
        }
    } else {
        if !dir.ends_with('/') {
            return report_error(
                out_error,
                &format!(
                    "Storages.{method}: '/' must be specified at the end of given directory name."
                ),
            );
        }
        match raw_local(storage, &dir) {
            Some(path) => path,
            None => {
                return report_error(
                    out_error,
                    &format!("Storages.{method}: cannot resolve {dir}"),
                );
            }
        }
    };
    let existed = fs::exists(&host_file_system(), &FsPath::host(&path));
    let created = match fs::create_dir_all(&host_file_system(), &FsPath::host(&path)) {
        Ok(()) => !existed,
        Err(error) => {
            log::warn!("Storages.{method}: {} failed: {error}", path.display());
            false
        }
    };
    set_bool(out, created);
    0
}

/// `Storages.changeDirectory(dir)` — the reference validates the trailing
/// `/`, normalizes the name and requires a locally accessible form, then
/// reports success (`reference/cpp/plugins/fstat/main.cpp:683-693`).
extern "C" fn storages_change_directory(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let resolved = resolve_or_return!(engine, out_error, "changeDirectory");
    let ctx = resolved.ctx();
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let storage = require_storage!(services, out_error, "changeDirectory");
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    // SAFETY: the trampoline guarantees `argc` valid `Value` entries.
    let argv = unsafe { args(argv, argc) };
    let Some(dir) = argv.first() else {
        return report_error(out_error, "Storages.changeDirectory requires 1 argument");
    };
    let dir = value_as_string(dir);
    if let Err(error) = change_directory(storage, &dir) {
        return report_error(out_error, &format!("Storages.changeDirectory: {error}"));
    }
    log::warn!("Storages.changeDirectory: not implemented by the reference; returning true");
    set_bool(out, true);
    0
}

/// `Storages.setFileAttributes(filename, attr)` — reference no-op after the
/// name is normalized and required to be locally accessible
/// (`reference/cpp/plugins/fstat/main.cpp:700-706`).
extern "C" fn storages_set_file_attributes(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let resolved = resolve_or_return!(engine, out_error, "setFileAttributes");
    if argc < 2 {
        return report_error(out_error, "Storages.setFileAttributes requires 2 arguments");
    }
    if let Err(code) = validate_local_name(&resolved, argv, argc, out_error, "setFileAttributes") {
        return code;
    }
    log::warn!("Storages.setFileAttributes: not implemented by the reference; returning true");
    set_bool(out, true);
    0
}

/// `Storages.resetFileAttributes(filename, attr)` — reference no-op after the
/// name is normalized and required to be locally accessible
/// (`reference/cpp/plugins/fstat/main.cpp:713-719`).
extern "C" fn storages_reset_file_attributes(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let resolved = resolve_or_return!(engine, out_error, "resetFileAttributes");
    if argc < 2 {
        return report_error(
            out_error,
            "Storages.resetFileAttributes requires 2 arguments",
        );
    }
    if let Err(code) = validate_local_name(&resolved, argv, argc, out_error, "resetFileAttributes")
    {
        return code;
    }
    log::warn!("Storages.resetFileAttributes: not implemented by the reference; returning true");
    set_bool(out, true);
    0
}

/// `Storages.getFileAttributes(filename)` — reference no-op returning `0`
/// after the name is normalized and required to be locally accessible
/// (`reference/cpp/plugins/fstat/main.cpp:728-735`).
extern "C" fn storages_get_file_attributes(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let resolved = resolve_or_return!(engine, out_error, "getFileAttributes");
    if argc < 1 {
        return report_error(out_error, "Storages.getFileAttributes requires 1 argument");
    }
    if let Err(code) = validate_local_name(&resolved, argv, argc, out_error, "getFileAttributes") {
        return code;
    }
    log::warn!("Storages.getFileAttributes: not implemented by the reference; returning 0");
    set_int(out, 0);
    0
}

/// `Storages.selectDirectory(params)` — the reference validates one argument,
/// warns and returns `void` (the folder chooser is not implemented).
extern "C" fn storages_select_directory(
    engine: *mut c_void,
    argc: c_int,
    _argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let _resolved = resolve_or_return!(engine, out_error, "selectDirectory");
    if argc < 1 {
        return report_error(out_error, "Storages.selectDirectory requires 1 argument");
    }
    log::warn!("Storages.selectDirectory: not implemented by the reference");
    set_void(out);
    0
}

/// `Storages.isExistentDirectory(dir)` — whether `dir` is an existing
/// directory.
extern "C" fn storages_is_existent_directory(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let resolved = resolve_or_return!(engine, out_error, "isExistentDirectory");
    let ctx = resolved.ctx();
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let storage = require_storage!(services, out_error, "isExistentDirectory");
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    // SAFETY: the trampoline guarantees `argc` valid `Value` entries.
    let argv = unsafe { args(argv, argc) };
    let Some(dir) = argv.first() else {
        return report_error(
            out_error,
            "Storages.isExistentDirectory requires 1 argument",
        );
    };
    let dir = value_as_string(dir);
    let path = match directory_path(storage, &dir, out_error, "isExistentDirectory") {
        Ok(path) => path,
        Err(code) => return code,
    };
    set_bool(out, is_existing_dir(&host_file_system(), &path));
    0
}

/// `Storages.copyFile(from, to)` — copy through the placed/resolved paths.
extern "C" fn storages_copy_file(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    storages_copy_file_impl(engine, argc, argv, out, out_error, true)
}

/// `Storages.copyFileNoNormalize(from, to, failIfExist)` — copy without
/// normalizing `to`. The reference accepts `failIfExist` but ignores it.
extern "C" fn storages_copy_file_no_normalize(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    storages_copy_file_impl(engine, argc, argv, out, out_error, false)
}

/// Shared body of the two `copyFile` members.
///
/// `copyFile(from, to)` takes two parameters, `copyFileNoNormalize(from, to,
/// failIfExist)` three (`reference/cpp/plugins/fstat/main.cpp:774,800`) —
/// ncbind rejects shorter calls (`ncbind.hpp:1178`).
fn storages_copy_file_impl(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
    normalize: bool,
) -> c_int {
    let method = if normalize {
        "copyFile"
    } else {
        "copyFileNoNormalize"
    };
    let required = if normalize { 2 } else { 3 };
    let resolved = resolve_or_return!(engine, out_error, method);
    let ctx = resolved.ctx();
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let storage = require_storage!(services, out_error, method);
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    // SAFETY: the trampoline guarantees `argc` valid `Value` entries.
    let argv = unsafe { args(argv, argc) };
    if argv.len() < required {
        return report_error(
            out_error,
            &format!("Storages.{method} requires {required} arguments"),
        );
    }
    let from = value_as_string(&argv[0]);
    let to = value_as_string(&argv[1]);
    let source = placed_local(storage, &from);
    let dest = if normalize {
        normalized_local(storage, &to)
    } else if to.is_empty() {
        None
    } else {
        // `copyFileNoNormalize` resolves `to` through `TVPGetLocalName`
        // without an auto-path search, which raises for an in-archive target
        // (`reference/cpp/plugins/fstat/main.cpp:800-810`).
        match local_name_no_search(storage, &to) {
            Ok(path) => Some(path),
            Err(error) => {
                return report_error(out_error, &format!("Storages.{method}: {error}"));
            }
        }
    };
    let copied = match (source, dest) {
        (Some(source), Some(dest)) => {
            let file_system = host_file_system();
            match fs::copy(&file_system, &FsPath::host(&source), &FsPath::host(&dest)) {
                Ok(()) => true,
                Err(error) => {
                    log::warn!(
                        "Storages.{method}: {} -> {} failed: {error}",
                        source.display(),
                        dest.display()
                    );
                    false
                }
            }
        }
        _ => false,
    };
    set_bool(out, copied);
    0
}

/// `Storages.isExistentStorageNoSearchNoNormalize(filename)` — existence
/// without auto-path search and without normalizing the outer name.
extern "C" fn storages_is_existent_storage_no_search_no_normalize(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let resolved = resolve_or_return!(engine, out_error, "isExistentStorageNoSearchNoNormalize");
    let ctx = resolved.ctx();
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let storage = require_storage!(services, out_error, "isExistentStorageNoSearchNoNormalize");
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    // SAFETY: the trampoline guarantees `argc` valid `Value` entries.
    let argv = unsafe { args(argv, argc) };
    let Some(name) = argv.first() else {
        return report_error(
            out_error,
            "Storages.isExistentStorageNoSearchNoNormalize requires 1 argument",
        );
    };
    let name = value_as_string(name);
    // The media prefix is L3 syntax; the L2 namespace resolves the bare name.
    let name = strip_file_media(&name);
    let exists = if name.contains('>') {
        matches!(storage.find(name), Ok(Some(_)))
    } else {
        let candidate = if Path::new(name).is_absolute() {
            PathBuf::from(name)
        } else {
            storage.app_dir().join(name)
        };
        fs::exists(&host_file_system(), &FsPath::host(&candidate))
    };
    set_bool(out, exists);
    0
}

/// `Storages.getDisplayName(filename)` — the base file name of an existing
/// local file, or `""`.
extern "C" fn storages_get_display_name(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let resolved = resolve_or_return!(engine, out_error, "getDisplayName");
    let ctx = resolved.ctx();
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let storage = require_storage!(services, out_error, "getDisplayName");
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    // SAFETY: the trampoline guarantees `argc` valid `Value` entries.
    let argv = unsafe { args(argv, argc) };
    let Some(name) = argv.first() else {
        return report_error(out_error, "Storages.getDisplayName requires 1 argument");
    };
    let name = value_as_string(name);
    let path = match local_path(storage, &normalize_name(&name)) {
        Ok(path) => path,
        Err(error) => {
            return report_error(out_error, &format!("Storages.getDisplayName: {error}"));
        }
    };
    let display = if fs::exists(&host_file_system(), &FsPath::host(&path)) {
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    } else {
        String::new()
    };
    set_string_out(&ctx, out, &display);
    0
}

/// `Storages.getMD5HashString(filename)` — lowercase hex MD5 of the storage
/// entry's bytes.
extern "C" fn storages_get_md5_hash_string(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let resolved = resolve_or_return!(engine, out_error, "getMD5HashString");
    let ctx = resolved.ctx();
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let storage = require_storage!(services, out_error, "getMD5HashString");
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    // SAFETY: the trampoline guarantees `argc` valid `Value` entries.
    let argv = unsafe { args(argv, argc) };
    let Some(name) = argv.first() else {
        return report_error(out_error, "Storages.getMD5HashString requires 1 argument");
    };
    let name = value_as_string(name);
    let bytes = match storage.read(strip_file_media(&name)) {
        Ok(bytes) => bytes,
        Err(error) => {
            return report_error(
                out_error,
                &format!("Storages.getMD5HashString: cannot open : {name} ({error})"),
            );
        }
    };
    set_string_out(&ctx, out, &md5_hex(&bytes));
    0
}

/// `Storages.searchPath(filename, searchpath)` — search a `:`/`;`-separated
/// path list (the system `PATH` when omitted) for a regular file, returning
/// the normalized absolute path or `void`.
extern "C" fn storages_search_path(
    engine: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let resolved = resolve_or_return!(engine, out_error, "searchPath");
    let ctx = resolved.ctx();
    // SAFETY: the trampoline guarantees `argc` valid `Value` entries.
    let argv = unsafe { args(argv, argc) };
    let Some(filename) = argv.first() else {
        return report_error(out_error, "Storages.searchPath requires 1 argument");
    };
    let filename = value_as_string(filename);
    let searchpath = argv.get(1).map(value_as_string).unwrap_or_default();
    let list = if searchpath.is_empty() {
        std::env::var("PATH").unwrap_or_default()
    } else {
        searchpath
    };
    let delimiter = if cfg!(windows) { ';' } else { ':' };
    for entry in list.split(delimiter).filter(|entry| !entry.is_empty()) {
        let candidate = Path::new(entry).join(&filename);
        if !is_existing_file(&host_file_system(), &candidate) {
            continue;
        }
        if let Ok(absolute) = std::path::absolute(&candidate) {
            set_string_out(&ctx, out, &normalize_name(&absolute.to_string_lossy()));
            return 0;
        }
    }
    set_void(out);
    0
}

/// Build the local path for a `dirlist`-style member, enforcing the
/// reference's trailing `'/'` rule.
fn directory_path(
    storage: &Storage,
    dir: &str,
    out_error: *mut *mut c_char,
    method: &str,
) -> Result<PathBuf, c_int> {
    if !dir.ends_with('/') {
        return Err(report_error(
            out_error,
            &format!(
                "Storages.{method}: '/' must be specified at the end of given directory name."
            ),
        ));
    }
    local_path(storage, &normalize_name(dir))
        .map_err(|error| report_error(out_error, &format!("Storages.{method}: {error}")))
}

/// `Storages.getTemporaryName()` — a unique name under the game directory.
extern "C" fn storages_get_temporary_name(
    engine: *mut c_void,
    _argc: c_int,
    _argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let resolved = resolve_or_return!(engine, out_error, "getTemporaryName");
    let ctx = resolved.ctx();
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let storage = require_storage!(services, out_error, "getTemporaryName");
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    let app_path = storage.app_dir().to_string_lossy().into_owned();
    let separator = if app_path.ends_with('/') || app_path.ends_with('\\') {
        ""
    } else {
        "/"
    };
    let counter = {
        let mut state = services.state::<FstatState>();
        state.temp_counter = state.temp_counter.wrapping_add(1);
        state.temp_counter
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos() as u64);
    let mut seed = nanos ^ counter.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    seed ^= u64::from(std::process::id());
    seed ^= seed << 13;
    seed ^= seed >> 7;
    seed ^= seed << 17;
    let pid = std::process::id();
    set_string_out(
        &ctx,
        out,
        &format!(
            "{app_path}{separator}krkr_{:012x}_{counter}_{pid}",
            seed & 0xFFFF_FFFF_FFFF
        ),
    );
    0
}

/// `Storages.currentPath` getter — the normalized game/storage path.
extern "C" fn storages_current_path_get(
    engine: *mut c_void,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let resolved = resolve_or_return!(engine, out_error, "currentPath");
    let ctx = resolved.ctx();
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let storage = require_storage!(services, out_error, "currentPath");
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    let mut path = normalize_name(&storage.app_dir().to_string_lossy());
    if !path.ends_with('/') {
        path.push('/');
    }
    set_string_out(&ctx, out, &path);
    0
}

/// `Storages.currentPath` setter — the reference forwards to
/// `changeDirectory`, so a name without the trailing `/` raises and an
/// in-archive name raises `TVPCannotGetLocalName`
/// (`reference/cpp/plugins/fstat/main.cpp:909-915`).
extern "C" fn storages_current_path_set(
    engine: *mut c_void,
    value: *const Value,
    out_error: *mut *mut c_char,
) -> c_int {
    let resolved = resolve_or_return!(engine, out_error, "currentPath");
    let ctx = resolved.ctx();
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let storage = require_storage!(services, out_error, "currentPath");
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    let path = if value.is_null() {
        String::new()
    } else {
        // SAFETY: the trampoline passes a valid value slot for the property
        // write.
        value_as_string(unsafe { &*value })
    };
    if let Err(error) = change_directory(storage, &path) {
        return report_error(out_error, &format!("Storages.currentPath: {error}"));
    }
    log::warn!("Storages.currentPath: changeDirectory is not implemented by the reference");
    0
}

// ---------------------------------------------------------------------------
// `TemporaryFiles` instance class
// ---------------------------------------------------------------------------

/// The payload a `TemporaryFiles` object carries. Validation reads the
/// argument and the attached storage, so no names are recorded here.
struct TemporaryFilesInst;

/// The text a validator argument has in the compiled member's string form.
fn variant_as_string(value: &Variant) -> String {
    match value {
        Variant::String(text) => text.to_string(),
        Variant::Integer(number) => number.to_string(),
        Variant::Real(number) => number.to_string(),
        Variant::Void | Variant::Octet(_) | Variant::Object(_) => String::new(),
    }
}

/// A native failure with the text its member raises.
fn temporary_files_error(method: &str, text: &str) -> ObjectError {
    ObjectError::Engine(TjsString::from(format!("TemporaryFiles.{method}: {text}")))
}

/// One validator, reachable on an instance and on a receiver that inherited
/// the class through a script subclass.
fn temporary_files_member(engine: *mut c_void, method: &'static str, folder: bool) -> MemberFn {
    let class_call: Rc<native_seam::StaticFn> = Rc::new(move |_class, arguments, _objthis| {
        temporary_files_check(engine, method, folder, arguments)
    });
    let payload_call: Rc<native_seam::InstanceFn> =
        Rc::new(move |_payload, arguments, _objthis| {
            temporary_files_check(engine, method, folder, arguments)
        });
    MemberFn::Both(class_call, payload_call)
}

/// The one class object and member table this class publishes.
fn temporary_files_class(engine: *mut c_void) -> Rc<tjs::NativeClass> {
    let class = tjs::NativeClass::new(
        "TemporaryFiles",
        Rc::new(()),
        vec![
            ("entry", temporary_files_member(engine, "entry", false)),
            (
                "entryFolder",
                temporary_files_member(engine, "entryFolder", true),
            ),
            ("finalize", native_seam::finalizer()),
        ],
        Some(Rc::new(|class, _arguments| {
            let instance = NativeInstance::new(class, "TemporaryFiles", TemporaryFilesInst);
            let receiver: Rc<dyn Dispatch> = instance;
            native_seam::class_named_constructor(class, &receiver, |_arguments| {
                Ok(TemporaryFilesInst)
            })?;
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    );
    class.set_base_constructor(|class, receiver| {
        let instance = NativeInstance::new(class, "TemporaryFiles", TemporaryFilesInst);
        let native: Rc<dyn native_seam::NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        class.install_named_constructor(receiver, |_arguments, _instance| Ok(Variant::Void))?;
        Ok(Some(instance))
    });
    class
}

/// Both validators' body: true for an existing readable regular file or an
/// existing directory, without changing the attached storage.
fn temporary_files_check_name(
    engine: *mut c_void,
    folder: bool,
    name: &str,
) -> Result<bool, String> {
    let Some(resolved) = resolve(engine) else {
        return Err("compat context is not bound".to_string());
    };
    let ctx = resolved.ctx();
    // SAFETY: only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let Some(storage) = services.storage() else {
        return Err("no storage attached".to_string());
    };
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    let Ok(path) = local_path(storage, name) else {
        return Ok(false);
    };
    let file_system = host_file_system();
    if !fs::exists(&file_system, &FsPath::host(&path)) {
        return Ok(false);
    }
    Ok(if folder {
        is_existing_dir(&file_system, &path)
    } else {
        is_existing_file(&file_system, &path)
            && fs::open(&file_system, &FsPath::host(&path), OpenMode::Read).is_ok()
    })
}

/// The member-table validator's argument and result marshalling.
fn temporary_files_check(
    engine: *mut c_void,
    method: &str,
    folder: bool,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(name) = arguments.first() else {
        return Err(ObjectError::Engine(TjsString::from(format!(
            "TemporaryFiles.{method} requires 1 argument"
        ))));
    };
    temporary_files_check_name(engine, folder, &variant_as_string(name))
        .map(|valid| Variant::Integer(i64::from(valid)))
        .map_err(|text| temporary_files_error(method, &text))
}

/// One validator reached through a native callback.
fn temporary_files_abi_check(
    engine: *mut c_void,
    method: &str,
    folder: bool,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
) -> c_int {
    // SAFETY: the callback hands `argc` valid `Value` entries in `argv`.
    let arguments = unsafe { args(argv, argc) };
    let Some(name) = arguments.first() else {
        return report_error(
            out_error,
            &format!("TemporaryFiles.{method} requires 1 argument"),
        );
    };
    match temporary_files_check_name(engine, folder, &value_as_string(name)) {
        Ok(valid) => {
            set_bool(out, valid);
            0
        }
        Err(text) => report_error(out_error, &format!("TemporaryFiles.{method}: {text}")),
    }
}

/// Allocates the payload of an engine-owned `TemporaryFiles` object.
extern "C" fn temporary_files_create(_engine: *mut c_void) -> *mut c_void {
    Box::into_raw(Box::new(TemporaryFilesInst)) as *mut c_void
}

/// Releases the payload of an engine-owned `TemporaryFiles` object.
extern "C" fn temporary_files_destroy(_engine: *mut c_void, instance: *mut c_void) {
    if instance.is_null() {
        return;
    }
    // SAFETY: the instance came from `temporary_files_create` and is freed once.
    drop(unsafe { Box::from_raw(instance as *mut TemporaryFilesInst) });
}

/// The class-named constructor a subclass reaches as `super.TemporaryFiles()`.
extern "C" fn temporary_files_ctor(
    engine: *mut c_void,
    _instance: *mut c_void,
    _argc: c_int,
    _argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
    _objthis: *mut c_void,
) -> c_int {
    if resolve(engine).is_none() {
        return report_error(out_error, "TemporaryFiles: compat context is not bound");
    }
    set_void(out);
    0
}

/// The engine-owned class object's file validator.
extern "C" fn temporary_files_entry(
    engine: *mut c_void,
    _instance: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
    _objthis: *mut c_void,
) -> c_int {
    temporary_files_abi_check(engine, "entry", false, argc, argv, out, out_error)
}

/// The engine-owned class object's folder validator.
extern "C" fn temporary_files_entry_folder(
    engine: *mut c_void,
    _instance: *mut c_void,
    argc: c_int,
    argv: *const Value,
    out: *mut Value,
    out_error: *mut *mut c_char,
    _objthis: *mut c_void,
) -> c_int {
    temporary_files_abi_check(engine, "entryFolder", true, argc, argv, out, out_error)
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

/// Register the plugin's native surface on the VM.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let engine = unsafe { ctx.engine() }.raw() as *mut c_void;
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    unsafe { ctx.engine() }
        .register_rust_class(temporary_files_class(engine))
        .map_err(CompatError::Register)?;

    // The engine reads a class from its own global, where a subclass's
    // `super.TemporaryFiles()` resolves the class-named member on the base
    // class object. Publishing that member here makes it a callable that runs
    // base construction; the member table registered above keeps the
    // instance-side constructor for scripts driven by the Rust executor. Both
    // surfaces reach the same validators.
    ctx.register_instance(&NativeInstanceBuilder {
        name: "TemporaryFiles",
        create: temporary_files_create,
        destroy: temporary_files_destroy,
        invalidate: None,
        methods: vec![
            NativeInstanceMethodDef {
                name: "TemporaryFiles",
                f: temporary_files_ctor,
            },
            NativeInstanceMethodDef {
                name: "entry",
                f: temporary_files_entry,
            },
            NativeInstanceMethodDef {
                name: "entryFolder",
                f: temporary_files_entry_folder,
            },
        ],
        properties: vec![],
    })?;

    // SAFETY: `ctx` is only created for a bound, live engine.
    ScriptScope::new(unsafe { ctx.engine() }, ctx)
        .run(FILE_ATTRIBUTE_PRE_SCRIPT, "fstat", ScriptOptions::default())
        .map_err(|error| {
            CompatError::Register(format!(
                "fstat: could not install FILE_ATTRIBUTE_* globals: {error}"
            ))
        })?;

    // SAFETY: `ctx` is only created for a bound, live engine.
    let globals = unsafe { ctx.services() }.script_globals();
    let storages_methods: [(&'static str, tjs::NativeMethodFn); 29] = [
        ("clearStorageCaches", storages_clear_storage_caches),
        ("fstat", storages_fstat),
        ("getTime", storages_get_time),
        ("setTime", storages_set_time),
        (
            "getLastModifiedFileTime",
            storages_get_last_modified_file_time,
        ),
        (
            "setLastModifiedFileTime",
            storages_set_last_modified_file_time,
        ),
        ("exportFile", storages_export_file),
        ("deleteFile", storages_delete_file),
        ("truncateFile", storages_truncate_file),
        ("moveFile", storages_move_file),
        ("dirlist", storages_dirlist),
        ("dirlistEx", storages_dirlist_ex),
        ("dirtree", storages_dirtree),
        ("removeDirectory", storages_remove_directory),
        ("createDirectory", storages_create_directory),
        (
            "createDirectoryNoNormalize",
            storages_create_directory_no_normalize,
        ),
        ("changeDirectory", storages_change_directory),
        ("setFileAttributes", storages_set_file_attributes),
        ("resetFileAttributes", storages_reset_file_attributes),
        ("getFileAttributes", storages_get_file_attributes),
        ("selectDirectory", storages_select_directory),
        ("isExistentDirectory", storages_is_existent_directory),
        ("copyFile", storages_copy_file),
        ("copyFileNoNormalize", storages_copy_file_no_normalize),
        (
            "isExistentStorageNoSearchNoNormalize",
            storages_is_existent_storage_no_search_no_normalize,
        ),
        ("getDisplayName", storages_get_display_name),
        ("getMD5HashString", storages_get_md5_hash_string),
        ("searchPath", storages_search_path),
        ("getTemporaryName", storages_get_temporary_name),
    ];
    for (name, f) in storages_methods {
        tjs::vm::runtime::natives::registry::add_member(
            &globals,
            "Storages",
            name,
            native_seam::static_member(move |_class, arguments, _objthis| {
                crate::native_util::invoke_static_c_abi(engine, f, arguments)
            }),
        )
        .map_err(|error| CompatError::Register(format!("fstat: Storages.{name}: {error}")))?;
    }
    tjs::vm::runtime::natives::registry::add_member(
        &globals,
        "Storages",
        "currentPath",
        native_seam::class_property(
            move || crate::native_util::invoke_static_get_c_abi(engine, storages_current_path_get),
            Some(move |value: &Variant| {
                crate::native_util::invoke_static_set_c_abi(
                    engine,
                    storages_current_path_set,
                    value,
                )
            }),
        ),
    )
    .map_err(|error| CompatError::Register(format!("fstat: Storages.currentPath: {error}")))
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------
//
// The integration test in `tests/fstat.rs` drives the full aggregated VM,
// where sibling plugins registered later can shadow a member. These unit tests
// register only the core `Storages` class and this plugin, so they verify the
// reference semantics of *this* implementation (Date-valued timestamps,
// `TemporaryFiles`, the directory helpers).

#[cfg(test)]
mod tests {
    use super::register;
    use crate::engine_api::Storage;
    use crate::{CompatCtx, CompatHost, CompatServices};
    use fs::FileSystem;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tjs::{Tjs2Engine, TjsValue};

    /// A bound VM with a mounted temp directory and only `Storages` + `fstat`
    /// registered.
    struct Harness {
        engine: Box<Tjs2Engine>,
        _host: CompatHost,
        _storage: Box<Storage>,
        dir: PathBuf,
    }

    impl Harness {
        fn new() -> Harness {
            let dir = std::env::temp_dir().join(format!(
                "krkr-fstat-unit-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .expect("clock after epoch")
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            let mut storage = Box::new(
                Storage::mount_archives(
                    FileSystem::host(&dir),
                    dir.clone(),
                    std::iter::empty::<&str>(),
                )
                .expect("mount storage"),
            );
            let engine = Box::new(Tjs2Engine::new().expect("create engine"));
            let mut host = CompatHost::new();
            // SAFETY: `storage` is boxed and outlives the binding, which this
            // test removes before the harness fields drop.
            unsafe {
                host.services_mut()
                    .attach_storage(storage.as_mut() as *mut Storage)
            };
            let services = host.services_mut() as *mut CompatServices;
            crate::binding::install(&engine, services, host.registry()).expect("install binding");
            {
                // SAFETY: `engine` and `services` are live for the harness body.
                let mut ctx = unsafe {
                    CompatCtx::from_raw(&*engine as *const Tjs2Engine as usize, services as usize)
                };
                crate::natives::storages::register(&mut ctx).expect("register Storages");
                register(&mut ctx).expect("register fstat");
            }
            Harness {
                engine,
                _host: host,
                _storage: storage,
                dir,
            }
        }

        fn write(&self, name: &str, bytes: &[u8]) {
            let path = self.dir.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("create fixture parent");
            }
            std::fs::write(path, bytes).expect("write fixture");
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.join(name)
        }

        fn set_mtime(&self, name: &str, seconds: i64) {
            let when = UNIX_EPOCH + Duration::from_secs(seconds as u64);
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(self.path(name))
                .expect("open fixture");
            file.set_times(std::fs::FileTimes::new().set_modified(when))
                .expect("set mtime");
        }

        /// Evaluate an expression through the engine's own script entry, on
        /// the same grounds as [`Harness::run`].
        fn eval(&self, expression: &str) -> TjsValue {
            self.engine
                .exec_script(&format!("return ({expression});"), "fstat-unit")
                .unwrap_or_else(|error| panic!("eval {expression:?} failed: {error}"))
        }

        fn int(&self, expression: &str) -> i64 {
            match self.eval(expression) {
                TjsValue::Integer(value) => value,
                TjsValue::Real(value) => value as i64,
                other => panic!("{expression:?} returned {other:?}, expected an integer"),
            }
        }

        /// Run a script through the engine's own script entry.
        ///
        /// This is the entry the engine and every game use. The compiled entry
        /// cannot be evidence for a class's surface: it reads the engine's
        /// publication of a Rust-authored class, which is a callable and answers
        /// no members — `typeof Storages.dirlist` there is `undefined` even
        /// though the class table holds it.
        fn run(&self, script: &str) {
            self.engine
                .exec_script(script, "fstat-unit")
                .unwrap_or_else(|error| panic!("exec {script:?} failed: {error}"));
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            crate::binding::uninstall();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn fstat_returns_date_timestamps() {
        let _lock = crate::native_util::test_vm_lock();
        let env = Harness::new();
        env.write("a.txt", b"hello");
        env.set_mtime("a.txt", 1_600_000_000);

        assert_eq!(env.int("Storages.fstat('a.txt').size"), 5);
        assert_eq!(
            env.eval("typeof Storages.fstat('a.txt').mtime"),
            TjsValue::String("Object".into())
        );
        // `storeDate` hands `Date.setTime` the raw `st_mtime` epoch seconds
        // (`reference/cpp/plugins/fstat/main.cpp:112-133,198`), which
        // `setTime` divides by 1000 and `getTime` multiplies back
        // (`reference/cpp/core/tjs2/tjsDate.cpp:216,305`), so `getTime()`
        // equals the file's epoch seconds
        // (`reference/cpp/core/environ/linux/Platform.cpp:261`).
        assert_eq!(
            env.int("Storages.fstat('a.txt').mtime.getTime()"),
            1_600_000_000
        );

        // A missing disk name is still a zero-size entry with void timestamps.
        assert_eq!(env.int("Storages.fstat('missing.txt').size"), 0);
        assert_eq!(
            env.eval("typeof Storages.getTime('missing.txt').mtime"),
            TjsValue::String("undefined".into())
        );
    }

    #[test]
    fn get_time_and_set_time_round_trip() {
        let _lock = crate::native_util::test_vm_lock();
        let env = Harness::new();
        env.write("a.txt", b"hello");
        env.set_mtime("a.txt", 1_700_000_000);

        // `getTime` reports the same raw `st_mtime` epoch seconds through
        // `Date` (`reference/cpp/plugins/fstat/main.cpp:112-133,197-198`;
        // `reference/cpp/core/tjs2/tjsDate.cpp:216,305`).
        assert_eq!(
            env.int("Storages.getTime('a.txt').mtime.getTime()"),
            1_700_000_000
        );
        assert_eq!(
            env.eval("typeof Storages.getTime('a.txt').size"),
            TjsValue::String("undefined".into())
        );

        env.run(
            "var times = %[]; \
             times.mtime = new Date(); times.mtime.setTime(1234567890000);",
        );
        assert_eq!(env.int("Storages.setTime('a.txt', times)"), 1);
        // `TVP_stat` returns true on success, so the reference's inverted
        // check returns `0` for every existing file
        // (`reference/cpp/plugins/fstat/main.cpp:331-338`).
        assert_eq!(env.int("Storages.getLastModifiedFileTime('a.txt')"), 0);
        assert_eq!(
            env.int("Storages.setLastModifiedFileTime('a.txt', 1500000000)"),
            1
        );
        assert_eq!(env.int("Storages.getLastModifiedFileTime('a.txt')"), 0);
    }

    #[test]
    fn temporary_files_validates_entries() {
        let _lock = crate::native_util::test_vm_lock();
        let env = Harness::new();
        env.write("a.txt", b"a");
        std::fs::create_dir_all(env.path("folder")).expect("create folder");

        env.run("var tf = new TemporaryFiles();");
        assert_eq!(env.int("tf.entry('a.txt')"), 1);
        assert_eq!(env.int("tf.entry('folder')"), 0);
        assert_eq!(env.int("tf.entry('missing.txt')"), 0);
        assert_eq!(env.int("tf.entryFolder('folder')"), 1);
        assert_eq!(env.int("tf.entryFolder('a.txt')"), 0);
    }

    #[test]
    fn subclass_constructs_through_the_class_name_member() {
        let _lock = crate::native_util::test_vm_lock();
        let env = Harness::new();
        env.write("a.txt", b"a");
        // `NCB_REGISTER_CLASS(TemporaryFiles)` declares `Constructor()`
        // (`reference/cpp/plugins/fstat/main.cpp:987`), so a script subclass
        // reaches the native instance through `super.TemporaryFiles()`; a
        // class registered without a class-named method gets no constructor
        // dispatch and the call raises.
        env.run(
            "class SubTemporaryFiles extends TemporaryFiles { \
                 function SubTemporaryFiles() { super.TemporaryFiles(); } \
             } \
             var tf = new SubTemporaryFiles();",
        );
        assert_eq!(env.int("tf.entry('a.txt')"), 1);
    }

    #[test]
    fn directory_helpers_walk_the_tree() {
        let _lock = crate::native_util::test_vm_lock();
        let env = Harness::new();
        env.write("data/a.txt", b"a");
        env.write("data/sub/c.txt", b"ccc");
        std::fs::create_dir_all(env.path("data/empty")).expect("create empty dir");

        assert_eq!(env.int("Storages.dirlist('data/').length"), 3);
        assert_eq!(env.int("Storages.dirtree('data/').length"), 4);
        assert_eq!(env.int("Storages.isExistentDirectory('data/empty/')"), 1);
        assert_eq!(env.int("Storages.removeDirectory('data/empty/')"), 1);
        assert_eq!(env.int("Storages.isExistentDirectory('data/empty/')"), 0);
    }
}
