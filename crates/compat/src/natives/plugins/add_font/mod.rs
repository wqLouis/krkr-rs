//! `add_font` plugin — a port of `reference/cpp/plugins/addFont.cpp`.
//!
//! The reference `NCB_ATTACH_CLASS(FontEx, System)` adds one static member to
//! the core `System` class:
//!
//! * `System.addFont(fontFileName[, extract])` reads a font file through the
//!   TVP storage and registers every face in it for later text rendering,
//!   returning the number of faces. The result is `void` when the storage
//!   name does not resolve and `0` when the file exists but is not a usable
//!   font.
//!
//! `extract` is accepted and ignored, exactly as in the reference.
//!
//! # Registration seam
//!
//! The reference stores the faces in the process-wide `TVPFontNames` map the
//! renderer consults when a `Font.face` is set. The faces live in the L2
//! text service the engine owns, so every text consumer (the visual `Font`
//! native, the `TextRenderBase` plugin, the layer-ex draw plugin) reaches the
//! same registry: a face registered by `System.addFont` resolves by family
//! name and by the storage name it was read from.
//!
//! The font map is keyed by name and a name that is registered again
//! replaces the face behind it, so the newest registration of a name wins.
#![allow(unsafe_code)]

use std::ffi::c_void;

use tjs::native_seam;
use tjs::vm::runtime::natives::registry;
use tjs::vm::runtime::object::ObjectError;
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::Variant;

use crate::engine_api::TextEngine;
use crate::natives::system::resolve;
use crate::resource::resource_state;
use crate::storage::strip_file_media;
use crate::{CompatCtx, CompatError};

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

/// `System.addFont(fontFileName[, extract])`.
fn system_add_font(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let Some(resolved) = resolve(engine) else {
        return Err(engine_error("System.addFont: compat context is not bound"));
    };
    let Some(first) = arguments.first() else {
        return Err(engine_error("System.addFont requires a font file name"));
    };
    let name = variant_string(first);
    if name.is_empty() {
        // The reference's placed-path lookup yields nothing for an empty
        // name, leaving the result void.
        return Ok(Variant::Void);
    }
    let ctx = resolved.ctx();
    // SAFETY: `resolve` only succeeds for the installed, live binding.
    let services = unsafe { ctx.services() };
    let Some(storage) = services.storage() else {
        return Err(engine_error("System.addFont: no storage attached"));
    };
    // SAFETY: the host keeps the attached storage alive for the binding's
    // lifetime (the `attach_storage` contract).
    let storage = unsafe { &*storage };
    // The media prefix is L3 syntax; the L2 namespace resolves the bare name.
    let lookup = strip_file_media(&name);
    match storage.exists(lookup) {
        Ok(true) => {}
        // The reference resolves the path first; a name that does not resolve
        // leaves the result void.
        Ok(false) => return Ok(Variant::Void),
        Err(error) => return Err(engine_error(format!("System.addFont: {error}"))),
    }
    let together = {
        let mut state = resource_state(&ctx);
        state.take_font_files_to_read()
    };
    if !together.is_empty()
        && let Err(error) = storage.read_entries_together(&together)
    {
        log::debug!("System.addFont: the font files could not be read together: {error}");
    }
    let bytes = match storage.read(lookup) {
        Ok(bytes) => bytes,
        // The reference returns 0 when the file exists but cannot be opened.
        Err(error) => {
            log::debug!("System.addFont({name:?}): could not read the font file: {error}");
            return Ok(Variant::Integer(0));
        }
    };
    let service = crate::resource::text_service(&ctx).map_err(engine_error)?;
    Ok(Variant::Integer(register_faces(service, &name, &bytes)))
}

/// Register every usable face in `bytes` under `source`.
///
/// Returns the number of faces (`0` when the data is not a usable font, the
/// the "font registration failed" result). The storage name resolves
/// the file's first face, so a script that asks for the file by name gets a
/// face to draw with.
///
/// Every face of the file is enumerated into the font map.
fn register_faces(service: &mut TextEngine, source: &str, bytes: &[u8]) -> i64 {
    let mut count: u32 = 0;
    let mut first = None;
    loop {
        match service.add_font(bytes, count) {
            Ok(id) => {
                first.get_or_insert(id);
                count += 1;
            }
            Err(error) => {
                if count == 0 {
                    log::debug!("System.addFont({source:?}): not a usable font: {error}");
                }
                break;
            }
        }
    }
    if count == 0 {
        return 0;
    }
    if let Some(id) = first {
        service.alias(source, id);
    }
    i64::from(count)
}

/// Register the `System.addFont` static member added by `addFont.dll`.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let raw = unsafe { ctx.engine() }.raw() as *mut c_void;
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let globals = unsafe { ctx.services() }.script_globals();
    registry::add_member(
        &globals,
        "System",
        "addFont",
        native_seam::static_member(move |_class, arguments, _objthis| {
            system_add_font(raw, arguments)
        }),
    )
    .map_err(|error| {
        CompatError::Register(format!("addFont: could not add System.addFont: {error}"))
    })
}
