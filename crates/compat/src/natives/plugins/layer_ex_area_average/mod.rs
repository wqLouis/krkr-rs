//! The `layerExAreaAverage` plugin: `Layer.stretchCopyAA`.
//!
//! `stretchCopyAA` copies a rectangle of a source layer into a rectangle of
//! the destination layer that is no larger than the source rectangle, and
//! averages the area every destination pixel covers. The average is taken in
//! a fixed-point form with twelve fractional bits, and the colour of a
//! source pixel is weighted by the area it covers times its alpha.
//!
//! Two quirks of the plugin's own arithmetic are kept, because a copy that
//! repairs them no longer matches it:
//!
//! * the source image's last column and last row are never sampled, so a
//!   copy of the same size leaves the destination's last column and last row
//!   untouched;
//! * the covered region of a destination pixel is anchored at the source
//!   rectangle's origin, so a source rectangle that does not start at the
//!   origin is still drawn where it was asked for.
//!
//! The copy writes the destination layer's main image directly: the draw
//! face, the hold-alpha flag and the province are not consulted, and the
//! member does not blend. A destination pixel that covers no source pixel
//! keeps the content it had.
//!
//! The arithmetic and its two quirks are worked out in the `area` module.
#![allow(unsafe_code)]

mod area;

use std::ffi::c_void;

use tjs::Tjs2Engine;
use tjs::native_seam::{self, MemberFn};
use tjs::vm::runtime::natives::registry;
use tjs::vm::runtime::object::ObjectError;
use tjs::vm::runtime::variant::Variant;

use super::layer_ex::{argument_id, bound, engine_error, object_of, scene_mut};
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
        "stretchCopyAA",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                let layer_id = payload
                    .scene_id()
                    .ok_or_else(|| engine_error("this layer is not constructed"))?;
                stretch_copy_aa_member(engine, arguments, layer_id)
            },
        ),
    )?;
    Ok(())
}

/// The scene id of the layer the source argument names.
///
/// The plugin reads the source's image through the layer the argument names;
/// an argument that is not an object, or an object that is not a layer, has
/// no image to read.
fn source_id(host: &Tjs2Engine, value: &Variant) -> Result<u32, ObjectError> {
    let what = "Layer.stretchCopyAA";
    let object = object_of(value, "Layer.stretchCopyAA: the source").map_err(|_| {
        engine_error("Layer.stretchCopyAA: the source cannot be converted to an object")
    })?;
    argument_id(host, object, &["Layer"], what)?
        .ok_or_else(|| engine_error("Layer.stretchCopyAA: the source is not a Layer"))
}

/// The integer value of an argument.
///
/// The numbers are read with the VM's integer conversion: a real is
/// truncated toward zero, a string is parsed, a void is zero, and an
/// object, a null or an octet raise the conversion error.
fn number(value: &Variant, name: &str) -> Result<i64, ObjectError> {
    match value {
        Variant::Integer(_) | Variant::Real(_) | Variant::String(_) | Variant::Void => {
            Ok(super::layer_ex::loose_integer(value))
        }
        Variant::Object(closure) if closure.is_null() => Err(engine_error(format!(
            "Layer.stretchCopyAA: the {name} argument value is null, not an integer"
        ))),
        Variant::Object(_) => Err(engine_error(format!(
            "Layer.stretchCopyAA: the {name} argument value is an object, not an integer"
        ))),
        Variant::Octet(_) => Err(engine_error(format!(
            "Layer.stretchCopyAA: the {name} argument value is an octet, not an integer"
        ))),
    }
}

/// The bitmap of a layer's main image.
fn layer_bitmap(
    scene: &crate::engine_api::Scene,
    layer_id: u32,
    role: &str,
) -> Result<u32, String> {
    let layer = scene
        .layer(layer_id)
        .ok_or_else(|| format!("Layer.stretchCopyAA: the {role} layer no longer exists"))?;
    layer
        .bitmap
        .ok_or_else(|| format!("Layer.stretchCopyAA: the {role} layer has no main image"))
}

/// The size of a bitmap, in pixels.
fn bitmap_size(scene: &crate::engine_api::Scene, bitmap: u32) -> Result<(i64, i64), String> {
    let state = scene
        .bitmap(bitmap)
        .ok_or_else(|| "Layer.stretchCopyAA: the image does not exist".to_string())?;
    Ok((i64::from(state.width), i64::from(state.height)))
}

/// `Layer.stretchCopyAA(dleft, dtop, dwidth, dheight, src, sleft, stop,
/// swidth, sheight)`.
fn stretch_copy_aa_member(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    if arguments.len() < 9 {
        return Err(engine_error("Layer.stretchCopyAA requires 9 arguments"));
    }
    stretch_copy_aa(&ctx, _resolved.engine(), arguments, layer_id)?;
    Ok(Variant::Void)
}

/// The copy itself.
fn stretch_copy_aa(
    ctx: &CompatCtx,
    host: &Tjs2Engine,
    arguments: &[Variant],
    dest_id: u32,
) -> Result<(), ObjectError> {
    let dest_left = number(&arguments[0], "dleft")?;
    let dest_top = number(&arguments[1], "dtop")?;
    let dest_width = number(&arguments[2], "dwidth")?;
    let dest_height = number(&arguments[3], "dheight")?;
    let src_id = source_id(host, &arguments[4])?;
    let src_left = number(&arguments[5], "sleft")?;
    let src_top = number(&arguments[6], "stop")?;
    let src_width = number(&arguments[7], "swidth")?;
    let src_height = number(&arguments[8], "sheight")?;

    // The copy only shrinks: a destination rectangle wider or taller than
    // the source rectangle is refused, and the check runs before the
    // clipping, so a destination that the clipping alone would shrink to
    // the source's size is refused as well.
    if dest_width > src_width || dest_height > src_height {
        return Err(engine_error(
            "Layer.stretchCopyAA: cannot magnify; the destination rectangle must not be wider \
             or taller than the source rectangle",
        ));
    }
    // A negative origin addresses memory outside the image, which the
    // plugin's own arithmetic leaves undefined. The copy refuses it instead
    // of writing outside the buffer.
    if dest_left < 0 || dest_top < 0 {
        return Err(engine_error(
            "Layer.stretchCopyAA: the destination origin is negative",
        ));
    }
    if src_left < 0 || src_top < 0 {
        return Err(engine_error(
            "Layer.stretchCopyAA: the source origin is negative",
        ));
    }

    let request = area::Request {
        dest_left,
        dest_top,
        dest_width,
        dest_height,
        src_left,
        src_top,
        src_width,
        src_height,
    };

    let scene = scene_mut(ctx).map_err(engine_error)?;
    let dest_bitmap = layer_bitmap(scene, dest_id, "destination").map_err(engine_error)?;
    let src_bitmap = layer_bitmap(scene, src_id, "source").map_err(engine_error)?;
    // The images may still be decoding: the copy reads and writes their
    // pixels.
    scene.resolve_bitmap(dest_bitmap);
    scene.resolve_bitmap(src_bitmap);
    let dest_size = bitmap_size(scene, dest_bitmap).map_err(engine_error)?;
    let src_size = bitmap_size(scene, src_bitmap).map_err(engine_error)?;

    let clipped = area::clip(&request, dest_size, src_size);
    let copied = scene.with_two_bitmaps(dest_bitmap, src_bitmap, |dest, source| {
        area::copy_into(dest, source, &request, &clipped, src_size)
    });
    match copied {
        Some(Ok(())) => {}
        Some(Err(error)) => return Err(engine_error(error)),
        None => {
            return Err(engine_error(
                "Layer.stretchCopyAA: the destination image does not exist",
            ));
        }
    }
    // The write goes through the destination's write address, which marks
    // the image modified, and the copy asks the destination for a repaint of
    // the rectangle it wrote.
    scene.mark_layer_image_modified(dest_id);
    scene.set_layer_pending_paint(dest_id, true);
    Ok(())
}
