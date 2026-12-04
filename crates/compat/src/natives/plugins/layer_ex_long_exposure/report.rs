//! The members that report the accumulation: `statExposure` and
//! `copyExposure`.
//!
//! The statistics are the accumulated sums, and the copy writes the
//! accumulation back into the layer's own image, stretched by the ranges the
//! argument carries.

use std::ffi::c_void;
use std::rc::Rc;

use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::variant::Variant;
use tjs::{MemberRead, RetainedValue, Tjs2Engine, Tjs2ValueId, TjsValue};

use crate::CompatCtx;
use crate::natives::construct;
use crate::natives::plugins::layer_ex::{engine_error, object_result};
use crate::natives::system::tjs_string_to_integer;

use super::{Ranges, bound, exposure_state, image_size, release_gone, scene_mut, scene_ref};

/// The message the statistics raise when the layer carries no accumulation.
const STAT_NOT_INITIALIZED: &str = "LongExposure.stat: not initialized";
/// The message the copy raises when the layer carries no accumulation.
const COPY_NOT_INITIALIZED: &str = "LongExposure.copy: not initialized";
/// The message the copy raises when the layer has no image to write into.
const COPY_INVALID_IMAGE: &str = "LongExposure.copy: invalid layer image";
/// The message the copy raises when the image size changed.
const COPY_INVALID_SIZE: &str = "LongExposure.copy: invalid layer size";

/// The members the argument may carry: the name, the channel it names, and
/// whether it is the lower or the upper bound of that channel.
const MEMBERS: [(&str, usize, bool); 8] = [
    ("min_r", 0, true),
    ("min_g", 1, true),
    ("min_b", 2, true),
    ("min_a", 3, true),
    ("max_r", 0, false),
    ("max_g", 1, false),
    ("max_b", 2, false),
    ("max_a", 3, false),
];

// ---------------------------------------------------------------------------
// Reading the argument
// ---------------------------------------------------------------------------

/// The engine's conversion error for a value that cannot become an integer.
fn convert_error(readable: &str) -> String {
    format!("Cannot convert the variable type ({readable} to int)")
}

/// A member's value as an integer.
///
/// A member the object does not carry reads as zero, and a member that holds
/// something without an integer conversion raises the engine's conversion
/// error.
fn member_integer(host: &Tjs2Engine, id: Tjs2ValueId, name: &str) -> Result<i64, String> {
    match host.member_read(id, name)? {
        MemberRead::Void => Ok(0),
        MemberRead::Scalar(TjsValue::Integer(value)) => Ok(value),
        // A real is truncated towards zero, the way the engine's own integer
        // conversion truncates it.
        MemberRead::Scalar(TjsValue::Real(value)) => Ok(value as i64),
        MemberRead::Scalar(TjsValue::String(value)) => Ok(tjs_string_to_integer(&value)),
        MemberRead::Object(_) => Err(convert_error("(object)")),
        MemberRead::Octet(_) => Err(convert_error("(octet)")),
        // A member read never produces another shape; one that did cannot
        // become an integer either.
        MemberRead::Scalar(_) => Err(convert_error("(value)")),
    }
}

/// The ranges an object carries.
///
/// Every one of the eight members is read as an integer; a member the object
/// does not carry reads as zero.
fn ranges_from_object(host: &Tjs2Engine, object: &Rc<dyn Dispatch>) -> Result<Ranges, String> {
    let retained = host
        .retain_rust_object(Rc::clone(object))
        .map_err(|error| format!("LongExposure.stat: {error}"))?;
    let RetainedValue::Object(retained) = retained else {
        return Err("LongExposure.stat: the ranges argument is not an object".to_string());
    };
    let mut ranges = Ranges {
        lo: [0; 4],
        hi: [0; 4],
    };
    for (name, channel, is_lower) in MEMBERS {
        let value = member_integer(host, retained.raw_id(), name)?;
        // The value is used as an unsigned 32-bit number: a negative value
        // wraps to its two's complement and a larger one keeps its low 32
        // bits.
        let value = value as u32;
        if is_lower {
            ranges.lo[channel] = value;
        } else {
            ranges.hi[channel] = value;
        }
    }
    Ok(ranges)
}

// ---------------------------------------------------------------------------
// The members
// ---------------------------------------------------------------------------

/// The accumulated extremes of the layer's accumulation.
fn stat_exposure(ctx: &CompatCtx, id: u32) -> Result<Ranges, String> {
    release_gone(ctx, id);
    let state = exposure_state(ctx);
    let Some(accumulation) = state.layers.get(&id) else {
        return Err(STAT_NOT_INITIALIZED.to_string());
    };
    Ok(accumulation.extremes())
}

/// Write the normalised accumulation into the layer's own image.
fn copy_exposure(
    ctx: &CompatCtx,
    host: &Tjs2Engine,
    id: u32,
    argument: &Variant,
) -> Result<(), String> {
    release_gone(ctx, id);
    {
        let state = exposure_state(ctx);
        if !state.layers.contains_key(&id) {
            return Err(COPY_NOT_INITIALIZED.to_string());
        }
    }
    let size = {
        let scene = scene_ref(ctx)?;
        image_size(scene, id)
    };
    let Some((width, height)) = size else {
        return Err(COPY_INVALID_IMAGE.to_string());
    };
    {
        let state = exposure_state(ctx);
        let Some(accumulation) = state.layers.get(&id) else {
            return Err(COPY_NOT_INITIALIZED.to_string());
        };
        if accumulation.width != width || accumulation.height != height {
            return Err(COPY_INVALID_SIZE.to_string());
        }
    }
    let needed = usize::try_from(width)
        .ok()
        .and_then(|width| {
            usize::try_from(height)
                .ok()
                .and_then(|height| width.checked_mul(height))
        })
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| COPY_INVALID_IMAGE.to_string())?;
    // The writable image is asked for before the argument is read, so a layer
    // without one is refused before the argument is looked at, and the image
    // is marked modified even when the argument turns out to be unusable.
    {
        let scene = scene_mut(ctx)?;
        let Some(bitmap_id) = scene.layer(id).and_then(|layer| layer.bitmap) else {
            return Err(COPY_INVALID_IMAGE.to_string());
        };
        scene.resolve_bitmap(bitmap_id);
        let Some(bitmap) = scene.bitmap(bitmap_id) else {
            return Err(COPY_INVALID_IMAGE.to_string());
        };
        if bitmap.rgba.len() < needed {
            log::error!(
                "compat.layer: Layer.copyExposure: the image of the layer {id} declares \
                 {width}x{height} pixels but does not hold them"
            );
            return Err(COPY_INVALID_IMAGE.to_string());
        }
        scene.mark_layer_image_modified(id);
    }
    // The argument carries the ranges the accumulation is stretched by: a
    // void argument asks for the accumulation's own extremes, an object
    // carries the eight members, and anything else leaves the built-in pair
    // — a lower bound above the upper one, so every channel is written as
    // 255.
    let ranges = match argument {
        Variant::Void => {
            let state = exposure_state(ctx);
            let Some(accumulation) = state.layers.get(&id) else {
                return Err(COPY_NOT_INITIALIZED.to_string());
            };
            accumulation.extremes()
        }
        Variant::Object(closure) => {
            let object = closure
                .object()
                .ok_or_else(|| "LongExposure.copy: the argument is not an object".to_string())?;
            ranges_from_object(host, object)?
        }
        Variant::Integer(_) | Variant::Real(_) | Variant::String(_) | Variant::Octet(_) => {
            Ranges::default()
        }
    };
    // The write itself: every pixel of the main image takes the normalised
    // value of its four counters.
    let scene = scene_mut(ctx)?;
    let state = exposure_state(ctx);
    let Some(accumulation) = state.layers.get(&id) else {
        return Err(COPY_NOT_INITIALIZED.to_string());
    };
    let written = scene.with_main_image_pixels_mut(id, |pixels| {
        if pixels.len() < needed {
            return false;
        }
        accumulation.write(&ranges, pixels);
        true
    });
    match written {
        Some(true) => Ok(()),
        Some(false) => {
            log::error!(
                "compat.layer: Layer.copyExposure: the image of the layer {id} declares \
                 {width}x{height} pixels but does not hold them"
            );
            Err(COPY_INVALID_IMAGE.to_string())
        }
        None => Err(COPY_INVALID_IMAGE.to_string()),
    }
}

// ---------------------------------------------------------------------------
// The `Layer` members
// ---------------------------------------------------------------------------

/// `Layer.statExposure()`.
pub(super) fn stat_exposure_member(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    let _ = arguments;
    let (resolved, ctx) = bound(engine).map_err(engine_error)?;
    let ranges = stat_exposure(&ctx, layer_id).map_err(engine_error)?;
    let dictionary = construct::dictionary_of(
        resolved.engine(),
        &[
            ("min_r", TjsValue::Integer(i64::from(ranges.lo[0]))),
            ("min_g", TjsValue::Integer(i64::from(ranges.lo[1]))),
            ("min_b", TjsValue::Integer(i64::from(ranges.lo[2]))),
            ("min_a", TjsValue::Integer(i64::from(ranges.lo[3]))),
            ("max_r", TjsValue::Integer(i64::from(ranges.hi[0]))),
            ("max_g", TjsValue::Integer(i64::from(ranges.hi[1]))),
            ("max_b", TjsValue::Integer(i64::from(ranges.hi[2]))),
            ("max_a", TjsValue::Integer(i64::from(ranges.hi[3]))),
        ],
    )
    .map_err(|error| engine_error(format!("LongExposure.stat: {error}")))?;
    object_result(resolved.engine(), dictionary)
}

/// `Layer.copyExposure(ranges)`.
pub(super) fn copy_exposure_member(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    // The member takes one argument, and the call is refused before the
    // member runs.
    let Some(argument) = arguments.first() else {
        return Err(engine_error("Invalid argument count"));
    };
    let (resolved, ctx) = bound(engine).map_err(engine_error)?;
    copy_exposure(&ctx, resolved.engine(), layer_id, argument).map_err(engine_error)?;
    Ok(Variant::Void)
}
