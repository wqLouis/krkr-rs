//! The `shrinkCopy` plugin: `Layer.shrinkCopy` and `Layer.shrinkCopyFast`.
//!
//! `shrinkCopy` copies a rectangle of a source layer into a smaller
//! rectangle of the destination layer, averaging the area every destination
//! pixel covers. The average is taken at a 1/256-pixel resolution, so the
//! result is an approximation of the exact area average.
//!
//! `shrinkCopyFast` averages whole boxes of an integer size and resizes the
//! destination layer to the size of the result. Its alpha is not read: every
//! destination pixel comes out opaque.
//!
//! Both members write the destination layer's MainImage directly: the draw
//! face and the hold-alpha flag are not consulted, and neither member
//! blends.
//!
//! The arithmetic follows the plugin's own sources. The licence notice of
//! those sources is kept beside this module in `LICENSE.krkr2`, and the
//! provenance — which sources, what was taken from them and what was not —
//! is recorded in the module's page under
//! `docs/code/compat/plugins/shrink_copy.md`.
#![allow(unsafe_code)]

mod area;
mod fast;

use std::ffi::c_void;

use tjs::Tjs2Engine;
use tjs::native_seam::{self, MemberFn};
use tjs::vm::runtime::natives::registry;
use tjs::vm::runtime::object::ObjectError;
use tjs::vm::runtime::variant::Variant;

use super::layer_ex::{argument_id, bound, engine_error, loose_integer, object_of, scene_mut};
use crate::native_util::services;
use crate::natives::visual::LayerInst;
use crate::{CompatCtx, CompatError};

/// Register the `Layer` members.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let engine = unsafe { ctx.engine() }.raw() as *mut c_void;
    let globals = services(ctx).script_globals();
    let add_member = |name: &'static str, function: MemberFn| {
        registry::add_member(&globals, "Layer", name, function).map_err(|error| {
            CompatError::Register(format!("layerEx: could not add Layer.{name}: {error}"))
        })
    };
    add_member(
        "shrinkCopy",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                let layer_id = payload
                    .scene_id()
                    .ok_or_else(|| engine_error("this layer is not constructed"))?;
                shrink_copy_member(engine, arguments, layer_id)
            },
        ),
    )?;
    add_member(
        "shrinkCopyFast",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                let layer_id = payload
                    .scene_id()
                    .ok_or_else(|| engine_error("this layer is not constructed"))?;
                shrink_copy_fast_member(engine, arguments, layer_id)
            },
        ),
    )?;
    Ok(())
}

/// The scene id of the `Layer` an argument names.
fn layer_source_id(host: &Tjs2Engine, value: &Variant) -> Result<u32, ObjectError> {
    let object = object_of(value, "shrinkCopy")
        .map_err(|_| engine_error("shrinkCopy: the source is not a Layer"))?;
    argument_id(host, object, &["Layer"], "shrinkCopy")?
        .ok_or_else(|| engine_error("shrinkCopy: the source is not a Layer"))
}

/// The bitmap of a layer's main image.
pub(super) fn layer_bitmap(
    scene: &crate::engine_api::Scene,
    layer_id: u32,
    role: &str,
) -> Result<u32, String> {
    let layer = scene
        .layer(layer_id)
        .ok_or_else(|| format!("shrinkCopy: the {role} layer no longer exists"))?;
    layer
        .bitmap
        .ok_or_else(|| format!("shrinkCopy: the {role} layer has no main image"))
}

/// The size of a bitmap, in pixels.
pub(super) fn bitmap_size(
    scene: &crate::engine_api::Scene,
    bitmap: u32,
) -> Result<(i64, i64), String> {
    let state = scene
        .bitmap(bitmap)
        .ok_or_else(|| "shrinkCopy: the image does not exist".to_string())?;
    Ok((i64::from(state.width), i64::from(state.height)))
}

/// `Layer.shrinkCopy(dleft, dtop, dwidth, dheight, src, sleft, stop, swidth,
/// sheight)`.
fn shrink_copy_member(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    let (resolved, ctx) = bound(engine).map_err(engine_error)?;
    if arguments.len() < 9 {
        return Err(engine_error("Layer.shrinkCopy requires 9 arguments"));
    }
    let source = layer_source_id(resolved.engine(), &arguments[4])?;
    area::shrink_copy(&ctx, layer_id, source, arguments).map_err(engine_error)?;
    Ok(Variant::Void)
}

/// `Layer.shrinkCopyFast(src, shrink_x, shrink_y)`.
fn shrink_copy_fast_member(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    let (resolved, ctx) = bound(engine).map_err(engine_error)?;
    if arguments.len() < 2 {
        return Err(engine_error("Layer.shrinkCopyFast requires 2 arguments"));
    }
    let source = layer_source_id(resolved.engine(), &arguments[0])?;
    let step_x = loose_integer(&arguments[1]);
    // The vertical step is optional: a missing or zero value repeats the
    // horizontal one.
    let step_y = if arguments.len() > 2 {
        loose_integer(&arguments[2])
    } else {
        0
    };
    fast::shrink_copy_fast(&ctx, layer_id, source, step_x, step_y).map_err(engine_error)?;
    Ok(Variant::Void)
}
