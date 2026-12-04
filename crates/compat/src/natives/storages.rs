//! `Storages` native class (L3) over the L2 `engine_api::Storage` namespace.
//!
//! This is a reimplementation on the middle-layer API. The mounted namespace
//! is the one the
//! host attached through [`CompatServices::storage`]; all archive/namespace
//! policy (`arc.xp3>path`, case folding, the auto search paths) lives in
//! `engine_api::Storage` and is never duplicated here.
//!
//! Script-visible members (reference `tTJSNC_Storages`):
//!
//! | member | behavior |
//! |---|---|
//! | `addAutoPath(path)` / `removeAutoPath(path)` | maintain the L2 auto-path list; the path must end with `/`, `\` or `>` |
//! | `getFullPath(path)` | normalized storage name (lowercase, `/` separators, in-archive part additionally collapsed) |
//! | `getPlacedPath(path)` | normalized placed name when `Storage::find` resolves it, `""` otherwise; positive results are cached in per-family dispatch state |
//! | `isExistentStorage(name)` | whether the name resolves to a file or directory in the mounted storage/auto paths |
//! | `extractStorageExt/Name/Path`, `chopStorageExt` | pure string helpers over `/`, `\` and the `>` archive delimiter |
//! | `clearArchiveCache()` | clears the L3 placed-path cache (the L2 mounts are parsed eagerly) |
//! | `getLocalName(name)` | absolute disk path for a disk file; raises for archive-only names; name unchanged otherwise |
//!
//! Per-family state (the placed-path cache and the string/array output
//! scratch buffers) lives in [`CompatServices::state`], so the only
//! process-wide state remains the documented engine → context binding.
//!
//! # Host-facts seam
//!
//! `searchCD` and `selectFile` match the reference's inert values: the
//! reference `TVPSearchCD` returns the empty string and `TVPSelectFile`
//! returns `false` when no file chooser is available (`StorageImpl.cpp:1232-1246`,
//! `FileSelector.cpp:100-420`). Neither composes a host seam.
//!
//! Deferred: `open` (the binary-stream object) and the `copyFile` /
//! `deleteFile` / `selectDirectory` members of the reference. They need
//! host/GUI facilities that do not exist in the L2 API yet; they are simply
//! not registered, so a script calling them gets the ordinary TJS "member does
//! not exist" error rather than a silent fallback.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::rc::Rc;

use crate::engine_api::{Location, Storage, StorageReadError, normalize_in_archive_name};
use tjs::Engine;
use tjs::native_seam::{self, MemberFn, NativeClass};
use tjs::vm::runtime::object::ObjectError;
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::Variant;

use crate::binding;
use crate::collections::Map;
use crate::resource::{await_pending_write, is_font_file_name, resource_state};
use crate::storage::strip_file_media;
use crate::{CompatCtx, CompatError, CompatServices};

/// Validates and normalizes a `Storages.addAutoPath`/`removeAutoPath`
/// argument, enforcing the reference's trailing-delimiter rule.
fn validate_auto_path(method: &str, path: &str) -> Result<String, String> {
    if !path.ends_with(['/', '\\', '>']) {
        return Err(format!(
            "Storages.{method}: path must end with '/', '\\\\' or '>'; got \"{path}\""
        ));
    }
    let entry = normalize_storage_name(path);
    if entry.trim_end_matches(['/', '>']).is_empty() {
        return Err(format!("Storages.{method}: empty path"));
    }
    Ok(entry)
}

/// `TVPNormalizeStorageName`: unify path delimiters and lowercase the
/// disk/domain path (`tTVPFileMedia::NormalizeDomainName` /
/// `NormalizePathName`, `reference/cpp/core/base/impl/StorageImpl.cpp:95-117`,
/// applied by `TVPNormalizeStorageName` at
/// `reference/cpp/core/base/StorageIntf.cpp:362-369`). The in-archive part
/// after `>` is additionally normalized the way
/// `tTVPArchive::NormalizeInArchiveStorageName` does — lowercase, `\` → `/`,
/// collapse runs of `/`, drop leading slashes
/// (`reference/cpp/core/base/StorageIntf.cpp:566-606`). Shared with the
/// `Debug.logLocation` setter, which applies the same normalization
/// (`reference/cpp/core/utils/DebugIntf.cpp:518-520`).
pub(crate) fn normalize_storage_name(name: &str) -> String {
    match name.split_once('>') {
        Some((disk, in_archive)) => format!(
            "{}>{}",
            disk.replace('\\', "/").to_ascii_lowercase(),
            normalize_in_archive_name(in_archive)
        ),
        None => name.replace('\\', "/").to_ascii_lowercase(),
    }
}

/// The extension of a storage name, including the dot, or `None` when the
/// name carries none.
///
/// The scan stops at a path delimiter or the archive delimiter, so
/// `a/b.c/d` has no extension. The one rule every name dissection uses: the
/// `Storages` members and the image path's extension suggestion read the
/// extension through it.
pub(crate) fn extract_storage_ext(name: &str) -> Option<&str> {
    for (i, c) in name.char_indices().rev() {
        match c {
            '\\' | '/' | '>' => return None,
            '.' => return Some(&name[i..]),
            _ => {}
        }
    }
    None
}

/// `TVPExtractStorageName`: the final path component.
pub(crate) fn extract_storage_name(name: &str) -> String {
    match name.rfind(['\\', '/', '>']) {
        Some(i) => name[i + 1..].to_string(),
        None => name.to_string(),
    }
}

/// `TVPExtractStoragePath`: the path part including the last delimiter.
fn extract_storage_path(name: &str) -> String {
    match name.rfind(['\\', '/', '>']) {
        Some(i) => name[..=i].to_string(),
        None => String::new(),
    }
}

/// `TVPChopStorageExt`: the name without its extension (dot removed).
fn chop_storage_ext(name: &str) -> String {
    match extract_storage_ext(name) {
        Some(extension) => name[..name.len() - extension.len()].to_string(),
        None => name.to_string(),
    }
}

/// Positive-result cache for `getPlacedPath` (the reference's
/// `TVPAutoPathCache`), keyed by the requested name.
#[derive(Default)]
struct PlacedCache(Map<String, String>);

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

fn string_variant(text: impl Into<String>) -> Variant {
    Variant::String(TjsString::from(text.into()))
}

/// The attached storage pointer, if the host attached one.
fn attached_storage(services: &CompatServices) -> Option<*mut Storage> {
    services.storage()
}

/// Formats a storage error for a `Storages` member.
///
/// A message that originates in the reference is raised verbatim:
/// `TVPInvalidPathName` is `"Invalid path name %1"`
/// (`reference/cpp/core/base/MsgIntfInc.h:28`) and is thrown from
/// `TVPNormalizeStorageName` when a `..` escapes the mount
/// (`reference/cpp/core/base/StorageIntf.cpp:400`). A message that is ours has
/// no reference counterpart, so it keeps the `Storages.<member>: ` prefix that
/// says which member failed.
fn storage_error_message(member: &str, error: &StorageReadError) -> String {
    match error {
        StorageReadError::InvalidPathName(_) => error.to_string(),
        // A media's own message travels unchanged: the domain raises it as
        // it is, and the script sees those words.
        StorageReadError::Media { .. } => error.to_string(),
        _ => format!("Storages.{member}: {error}"),
    }
}

/// Compute the placed path for `name` through the L2 [`Storage::find`].
///
/// Documented approximation of `TVPGetPlacedPath`
/// (`reference/cpp/core/base/StorageIntf.cpp:1061-1097`): the reference returns
/// the normalized absolute path it resolved (`CurrentPath` plus the request, or
/// the absolute auto-path prefix plus the base name), while this returns the
/// game-directory-relative disk path and `archive-file-name>in-archive-path`.
/// Both still resolve back to the same storage through `find`/`read`.
fn compute_placed_path(storage: &Storage, name: &str) -> Result<String, String> {
    // The media prefix is L3 syntax; the L2 namespace resolves the bare name.
    let name = strip_file_media(name);
    match storage.find(name) {
        Ok(Some(Location::Disk(path))) => {
            let relative = path
                .strip_prefix(storage.app_dir())
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| normalize_storage_name(name));
            Ok(normalize_storage_name(&relative))
        }
        Ok(Some(Location::Archive(archive, in_archive))) => {
            let archive = archive
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_default();
            Ok(format!("{archive}>{in_archive}"))
        }
        Ok(None) => Ok(String::new()),
        Err(error) => Err(storage_error_message("getPlacedPath", &error)),
    }
}

fn bound(engine: *mut c_void, method: &str) -> Result<binding::Resolved, ObjectError> {
    binding::resolve(engine as *mut Engine)
        .ok_or_else(|| engine_error(format!("Storages.{method}: compat context is not bound")))
}

// ---------------------------------------------------------------------------
// Member implementations
// ---------------------------------------------------------------------------

fn add_auto_path(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "addAutoPath")?;
    let ctx = resolved.ctx();
    // SAFETY: `bound` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let Some(path) = arguments.first() else {
        return Err(engine_error("Storages.addAutoPath requires 1 argument"));
    };
    let path = variant_string(path);
    let entry = validate_auto_path("addAutoPath", &path).map_err(engine_error)?;
    // L2 stores the bare VFS auto path, never the `file://` media syntax.
    let entry = strip_file_media(&entry);
    let Some(storage) = attached_storage(services) else {
        return Err(engine_error("Storages.addAutoPath: no storage attached"));
    };
    // SAFETY: the host keeps the attached storage alive for the VM lifetime,
    // and the VM is single-threaded, so no other reference is live here.
    unsafe { &mut *storage }.add_auto_path(entry);
    // A new search path invalidates the positive placed-path cache.
    services.state::<PlacedCache>().0.clear();
    Ok(Variant::Void)
}

fn remove_auto_path(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "removeAutoPath")?;
    let ctx = resolved.ctx();
    // SAFETY: `bound` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let Some(path) = arguments.first() else {
        return Err(engine_error("Storages.removeAutoPath requires 1 argument"));
    };
    let path = variant_string(path);
    let entry = validate_auto_path("removeAutoPath", &path).map_err(engine_error)?;
    // L2 stores the bare VFS auto path, never the `file://` media syntax.
    let entry = strip_file_media(&entry);
    let Some(storage) = attached_storage(services) else {
        return Err(engine_error("Storages.removeAutoPath: no storage attached"));
    };
    // SAFETY: see `add_auto_path`.
    unsafe { &mut *storage }.remove_auto_path(entry);
    services.state::<PlacedCache>().0.clear();
    Ok(Variant::Void)
}

fn get_full_path(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let _resolved = bound(engine, "getFullPath")?;
    let Some(name) = arguments.first() else {
        return Err(engine_error("Storages.getFullPath requires 1 argument"));
    };
    Ok(string_variant(normalize_storage_name(&variant_string(
        name,
    ))))
}

fn get_placed_path(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "getPlacedPath")?;
    let ctx = resolved.ctx();
    // SAFETY: `bound` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let Some(name) = arguments.first() else {
        return Err(engine_error("Storages.getPlacedPath requires 1 argument"));
    };
    let name = variant_string(name);
    if name.is_empty() {
        return Ok(string_variant(""));
    }
    let cached = services.state::<PlacedCache>().0.get(&name).cloned();
    if let Some(hit) = cached {
        return Ok(string_variant(hit));
    }
    let Some(storage) = attached_storage(services) else {
        return Err(engine_error("Storages.getPlacedPath: no storage attached"));
    };
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let placed = compute_placed_path(unsafe { &*storage }, &name).map_err(engine_error)?;
    if !placed.is_empty() {
        services
            .state::<PlacedCache>()
            .0
            .insert(name, placed.clone());
    }
    Ok(string_variant(placed))
}

fn is_existent_storage(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "isExistentStorage")?;
    let ctx = resolved.ctx();
    // SAFETY: `bound` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let Some(name) = arguments.first() else {
        return Err(engine_error(
            "Storages.isExistentStorage requires 1 argument",
        ));
    };
    let name = variant_string(name);
    // The media prefix is L3 syntax; the L2 namespace resolves the bare name.
    let name = strip_file_media(&name);
    let Some(storage) = attached_storage(services) else {
        return Err(engine_error(
            "Storages.isExistentStorage: no storage attached",
        ));
    };
    // A write of this name may still be in flight: the file is written
    // before the save returns, so the check waits for it.
    if let Err(error) = await_pending_write(&ctx, name) {
        return Err(engine_error(format!("Storages.isExistentStorage: {error}")));
    }
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    match unsafe { &*storage }.exists(name) {
        Ok(exists) => {
            if exists && is_font_file_name(name) {
                // A font file the script looks for is read together with the
                // other font files it looks for: they sit next to each other
                // in the archive's data area, so one read of the range they
                // occupy brings them in, and one decode per file, on a
                // worker of its own, brings them back.
                resource_state(&ctx).note_font_file(name);
            }
            Ok(Variant::Integer(i64::from(exists)))
        }
        Err(error) => Err(engine_error(storage_error_message(
            "isExistentStorage",
            &error,
        ))),
    }
}

fn extract_storage_ext_member(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let _resolved = bound(engine, "extractStorageExt")?;
    let Some(name) = arguments.first() else {
        return Err(engine_error(
            "Storages.extractStorageExt requires 1 argument",
        ));
    };
    let name = variant_string(name);
    Ok(string_variant(
        extract_storage_ext(&name).unwrap_or_default(),
    ))
}

fn extract_storage_name_member(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let _resolved = bound(engine, "extractStorageName")?;
    let Some(name) = arguments.first() else {
        return Err(engine_error(
            "Storages.extractStorageName requires 1 argument",
        ));
    };
    Ok(string_variant(extract_storage_name(&variant_string(name))))
}

fn extract_storage_path_member(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let _resolved = bound(engine, "extractStoragePath")?;
    let Some(name) = arguments.first() else {
        return Err(engine_error(
            "Storages.extractStoragePath requires 1 argument",
        ));
    };
    Ok(string_variant(extract_storage_path(&variant_string(name))))
}

fn chop_storage_ext_member(
    engine: *mut c_void,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let _resolved = bound(engine, "chopStorageExt")?;
    let Some(name) = arguments.first() else {
        return Err(engine_error("Storages.chopStorageExt requires 1 argument"));
    };
    Ok(string_variant(chop_storage_ext(&variant_string(name))))
}

fn clear_archive_cache(
    engine: *mut c_void,
    _arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "clearArchiveCache")?;
    let ctx = resolved.ctx();
    // SAFETY: `bound` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    // The reference clears both the archive cache and the auto-path cache in
    // `TVPClearStorageCaches`; drop the L2 resolver tables as well as the L3
    // placed-path cache (the reference's `TVPAutoPathCache`).
    services.state::<PlacedCache>().0.clear();
    if let Some(storage) = attached_storage(services) {
        // SAFETY: the host keeps the attached storage alive for the VM lifetime.
        unsafe { &mut *storage }.clear_resolution_cache();
    }
    log::debug!("Storages.clearArchiveCache: cleared the placed-path cache");
    Ok(Variant::Void)
}

fn get_local_name(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let resolved = bound(engine, "getLocalName")?;
    let ctx = resolved.ctx();
    // SAFETY: `bound` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let Some(name) = arguments.first() else {
        return Err(engine_error("Storages.getLocalName requires 1 argument"));
    };
    let name = variant_string(name);
    // The media prefix is L3 syntax; the L2 namespace resolves the bare name.
    let lookup = strip_file_media(&name);
    let Some(storage) = attached_storage(services) else {
        return Err(engine_error("Storages.getLocalName: no storage attached"));
    };
    // SAFETY: the host keeps the attached storage alive for the VM lifetime.
    let storage = unsafe { &*storage };
    // `TVPGetLocalName(TVPNormalizeStorageName(name))`: the case-corrected
    // native path for a disk name, and a raise for an in-archive name
    // (`reference/cpp/core/base/impl/StorageImpl.cpp:1283-1297`,
    // `reference/cpp/core/base/StorageIntf.cpp:546-550`). A miss outside the
    // mount returns the input unchanged.
    match storage.find(lookup) {
        Ok(Some(Location::Archive(..))) => Err(engine_error(format!(
            "Storages.getLocalName: \"{name}\" is inside an archive and has no local name"
        ))),
        Ok(Some(Location::Disk(..))) | Ok(None) => match storage.local_name(lookup) {
            Ok(Some(path)) => Ok(string_variant(path.to_string_lossy().into_owned())),
            Ok(None) => Ok(string_variant(name)),
            Err(error) => Err(engine_error(storage_error_message("getLocalName", &error))),
        },
        Err(error) => Err(engine_error(storage_error_message("getLocalName", &error))),
    }
}

/// `Storages.searchCD(label)` → string
///
/// The reference `TVPSearchCD` always returns the empty string because the
/// drive scan is disabled (`StorageImpl.cpp:1232-1246`). The port reproduces
/// that inert value rather than raising.
fn search_cd(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    if arguments.is_empty() {
        return Err(engine_error("Storages.searchCD requires 1 argument"));
    }
    let _resolved = bound(engine, "searchCD")?;
    log::warn!("Storages.searchCD: no disc search is available; returning an empty string");
    Ok(string_variant(""))
}

/// `Storages.selectFile(params)` → bool
///
/// The reference `TVPSelectFile` returns `false` when no file chooser can be
/// shown (`FileSelector.cpp:100-420`); the port has no picker, so it returns
/// that value rather than raising. The parameter object is still required
/// (`StorageImpl.cpp:1299-1309`).
fn select_file(_engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error("Storages.selectFile requires 1 argument"));
    };
    if !matches!(first, Variant::Object(closure) if !closure.is_null()) {
        return Err(engine_error(
            "Storages.selectFile: the parameter object is required",
        ));
    }
    log::warn!("Storages.selectFile: no file picker is available; returning false");
    Ok(Variant::Integer(0))
}

fn static_method(
    f: fn(*mut c_void, &[Variant]) -> Result<Variant, ObjectError>,
    engine: *mut c_void,
) -> MemberFn {
    native_seam::static_member(move |_class, arguments, _objthis| f(engine, arguments))
}

fn storages_class(engine: *mut c_void) -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        ("addAutoPath", static_method(add_auto_path, engine)),
        ("removeAutoPath", static_method(remove_auto_path, engine)),
        ("getFullPath", static_method(get_full_path, engine)),
        ("getPlacedPath", static_method(get_placed_path, engine)),
        (
            "isExistentStorage",
            static_method(is_existent_storage, engine),
        ),
        (
            "extractStorageExt",
            static_method(extract_storage_ext_member, engine),
        ),
        (
            "extractStorageName",
            static_method(extract_storage_name_member, engine),
        ),
        (
            "extractStoragePath",
            static_method(extract_storage_path_member, engine),
        ),
        (
            "chopStorageExt",
            static_method(chop_storage_ext_member, engine),
        ),
        (
            "clearArchiveCache",
            static_method(clear_archive_cache, engine),
        ),
        ("getLocalName", static_method(get_local_name, engine)),
        ("searchCD", static_method(search_cd, engine)),
        ("selectFile", static_method(select_file, engine)),
    ];
    NativeClass::new("Storages", Rc::new(()), table, None)
}

/// Register the `Storages` native class (static members only).
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let raw = unsafe { ctx.engine() }.raw() as *mut c_void;
    ctx.register_rust_class(storages_class(raw))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reference-originated error is raised verbatim; our own diagnostics
    /// keep the member prefix.
    ///
    /// Reference: `TVPInvalidPathName` is `"Invalid path name %1"`
    /// (`reference/cpp/core/base/MsgIntfInc.h:28`), thrown from
    /// `TVPNormalizeStorageName` when a `..` escapes the mount
    /// (`reference/cpp/core/base/StorageIntf.cpp:400`).
    #[test]
    fn invalid_path_name_raises_the_reference_string_verbatim() {
        let error = StorageReadError::InvalidPathName("../../x".to_string());
        assert_eq!(
            storage_error_message("isExistentStorage", &error),
            "Invalid path name ../../x"
        );

        let error = StorageReadError::NotFound("x".to_string());
        assert_eq!(
            storage_error_message("isExistentStorage", &error),
            "Storages.isExistentStorage: storage not found: x"
        );
    }
}
