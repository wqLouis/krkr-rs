//! `LayerExPerspective`: the `Layer.perspectiveCopy` extension.
//!
//! Reference: `reference/cpp/plugins/layerExPerspective.cpp`. The GL build
//! registers `perspectiveCopy` on the `Layer` class; the (compiled-out)
//! software build used an Anti-Grain projective span renderer. This port
//! implements the same operation with the L2 CPU raster primitives: an
//! inverse homography maps every destination pixel back into the source
//! rectangle, the source is bilinearly sampled, and the result is composited
//! with `engine_api::raster::blend_pixel` (the reference
//! `PerspectiveAlphaBlend_a`, opacity 255).
//!
//! Argument order (reference `PerspectiveCopy_GL`):
//!
//! ```text
//! perspectiveCopy(src, sleft, stop, swidth, sheight,
//!                 x1, y1, x2, y2, x3, y3, x4, y4)
//! ```
//!
//! where `(x1,y1)` is the destination top-left, `(x2,y2)` the top-right,
//! `(x3,y3)` the bottom-left and `(x4,y4)` the bottom-right corner, and the
//! source rectangle is `[sleft, sleft+swidth) x [stop, stop+sheight)`.
#![allow(unsafe_code)]

use std::ffi::c_void;

use crate::engine_api::{BitmapState, layer_ops};
use tjs::Tjs2Engine;
use tjs::native_seam::{self, MemberFn};
use tjs::vm::runtime::natives::registry;
use tjs::vm::runtime::object::ObjectError;
use tjs::vm::runtime::variant::Variant;

use super::{argument_id, bound, engine_error, loose_real, object_of, scene_mut};
use crate::native_util::services;
use crate::natives::visual::LayerInst;
use crate::{CompatCtx, CompatError};

// ---------------------------------------------------------------------------
// Projective sampling
// ---------------------------------------------------------------------------

/// Solve the 8 unknowns of the projective map `dst -> src` from four
/// correspondences. Returns `None` for a degenerate (collinear) quad.
fn solve_homography(dst: [(f64, f64); 4], src: [(f64, f64); 4]) -> Option<[f64; 8]> {
    let mut m = [[0.0f64; 9]; 8];
    for i in 0..4 {
        let (x, y) = dst[i];
        let (u, v) = src[i];
        m[2 * i] = [x, y, 1.0, 0.0, 0.0, 0.0, -u * x, -u * y, u];
        m[2 * i + 1] = [0.0, 0.0, 0.0, x, y, 1.0, -v * x, -v * y, v];
    }
    for col in 0..8 {
        let mut pivot = col;
        for row in (col + 1)..8 {
            if m[row][col].abs() > m[pivot][col].abs() {
                pivot = row;
            }
        }
        if m[pivot][col].abs() < 1e-12 {
            return None;
        }
        m.swap(col, pivot);
        let d = m[col][col];
        for value in &mut m[col][col..] {
            *value /= d;
        }
        let pivot = m[col];
        for (row, values) in m.iter_mut().enumerate() {
            if row == col {
                continue;
            }
            let factor = values[col];
            if factor == 0.0 {
                continue;
            }
            for (value, pivot_value) in values[col..].iter_mut().zip(&pivot[col..]) {
                *value -= factor * *pivot_value;
            }
        }
    }
    let mut h = [0.0f64; 8];
    h.copy_from_slice(&m.each_ref().map(|row| row[8]));
    Some(h)
}

/// Evaluate a projective map at `(x, y)`.
fn project(h: &[f64; 8], x: f64, y: f64) -> Option<(f64, f64)> {
    let w = h[6] * x + h[7] * y + 1.0;
    if w.abs() < 1e-12 {
        return None;
    }
    Some((
        (h[0] * x + h[1] * y + h[2]) / w,
        (h[3] * x + h[4] * y + h[5]) / w,
    ))
}

/// Whether the bitmap's buffer covers every pixel its declared size names.
///
/// A bitmap can carry a size with no pixels behind it: a decode that has not
/// landed keeps the probed size and an empty buffer, and a blank image that
/// could not be allocated leaves the same state. The copy below treats such an
/// image as empty and reports it once.
fn pixels_present(bitmap: &BitmapState) -> bool {
    usize::try_from(bitmap.width)
        .ok()
        .zip(usize::try_from(bitmap.height).ok())
        .and_then(|(width, height)| width.checked_mul(height))
        .and_then(|pixels| pixels.checked_mul(4))
        .is_some_and(|bytes| bytes <= bitmap.rgba.len())
}

/// The pixel at `(x, y)`, or the transparent miss value when the image holds
/// no pixel there.
fn read_pixel(bitmap: &BitmapState, x: i32, y: i32) -> [u8; 4] {
    let (Ok(x), Ok(y)) = (u32::try_from(x), u32::try_from(y)) else {
        return [0, 0, 0, 0];
    };
    let Some(i) = bitmap.pixel_offset(x, y) else {
        return [0, 0, 0, 0];
    };
    match bitmap.rgba.get(i..i + 4) {
        Some(pixel) => [pixel[0], pixel[1], pixel[2], pixel[3]],
        None => [0, 0, 0, 0],
    }
}

/// Bilinear sample with edge clamping (`agg::image_accessor_clip`).
fn sample_bilinear(src: &BitmapState, fx: f32, fy: f32) -> [u8; 4] {
    if src.width == 0 || src.height == 0 {
        return [0, 0, 0, 0];
    }
    let max_x = src.width as f32 - 1.0;
    let max_y = src.height as f32 - 1.0;
    let x = fx.clamp(0.0, max_x);
    let y = fy.clamp(0.0, max_y);
    let x0 = x.floor() as i32;
    let y0 = y.floor() as i32;
    let x1 = (x0 + 1).min(src.width as i32 - 1);
    let y1 = (y0 + 1).min(src.height as i32 - 1);
    let tx = x - x0 as f32;
    let ty = y - y0 as f32;
    let c00 = read_pixel(src, x0, y0);
    let c10 = read_pixel(src, x1, y0);
    let c01 = read_pixel(src, x0, y1);
    let c11 = read_pixel(src, x1, y1);
    let mut out = [0u8; 4];
    for c in 0..4 {
        let top = c00[c] as f32 * (1.0 - tx) + c10[c] as f32 * tx;
        let bottom = c01[c] as f32 * (1.0 - tx) + c11[c] as f32 * tx;
        out[c] = (top * (1.0 - ty) + bottom * ty).round().clamp(0.0, 255.0) as u8;
    }
    out
}

/// Projective-copy `src` (the sub-rectangle `src_pts`) onto the destination
/// quad `dst_pts`.
///
/// # Errors
///
/// Returns an error when the source or the destination image does not hold
/// the pixels its size names. The copy then draws nothing.
fn perspective_blit(
    dst: &mut BitmapState,
    src: &BitmapState,
    src_pts: [(f64, f64); 4],
    dst_pts: [(f64, f64); 4],
) -> Result<(), String> {
    if !pixels_present(src) {
        log::error!(
            "Layer.perspectiveCopy: the source image {} declares {}x{} pixels but holds {} bytes",
            src.id,
            src.width,
            src.height,
            src.rgba.len()
        );
        return Err(format!(
            "Layer.perspectiveCopy: the source image {} does not hold its {}x{} pixels",
            src.id, src.width, src.height
        ));
    }
    if !pixels_present(dst) {
        log::error!(
            "Layer.perspectiveCopy: the destination image {} declares {}x{} pixels but holds {} \
             bytes",
            dst.id,
            dst.width,
            dst.height,
            dst.rgba.len()
        );
        return Err(format!(
            "Layer.perspectiveCopy: the destination image {} does not hold its {}x{} pixels",
            dst.id, dst.width, dst.height
        ));
    }
    let Some(h) = solve_homography(dst_pts, src_pts) else {
        return Ok(());
    };
    // The source rectangle bounds (the quad may be given with a negative
    // width/height, so normalize).
    let sx0 = src_pts.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
    let sx1 = src_pts
        .iter()
        .map(|p| p.0)
        .fold(f64::NEG_INFINITY, f64::max);
    let sy0 = src_pts.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
    let sy1 = src_pts
        .iter()
        .map(|p| p.1)
        .fold(f64::NEG_INFINITY, f64::max);

    // Destination bounding box, clipped to the destination image.
    let min_x = dst_pts
        .iter()
        .map(|p| p.0)
        .fold(f64::INFINITY, f64::min)
        .floor() as i32;
    let max_x = dst_pts
        .iter()
        .map(|p| p.0)
        .fold(f64::NEG_INFINITY, f64::max)
        .ceil() as i32;
    let min_y = dst_pts
        .iter()
        .map(|p| p.1)
        .fold(f64::INFINITY, f64::min)
        .floor() as i32;
    let max_y = dst_pts
        .iter()
        .map(|p| p.1)
        .fold(f64::NEG_INFINITY, f64::max)
        .ceil() as i32;
    let Some((x0, y0, x1, y1)) = layer_ops::intersect(
        dst,
        (
            min_x,
            min_y,
            max_x.saturating_add(1),
            max_y.saturating_add(1),
        ),
    ) else {
        return Ok(());
    };
    let eps = 1e-6;
    for y in y0..y1 {
        for x in x0..x1 {
            let Some((u, v)) = project(&h, x as f64 + 0.5, y as f64 + 0.5) else {
                continue;
            };
            if u < sx0 - eps || u > sx1 + eps || v < sy0 - eps || v > sy1 + eps {
                continue;
            }
            let color = sample_bilinear(src, u as f32 - 0.5, v as f32 - 0.5);
            crate::engine_api::raster::blend_pixel(dst, x, y, color, 255, 255);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Shared implementation
// ---------------------------------------------------------------------------

/// The `AsReal` conversion for the twelve scalar coordinates: `void` and
/// strings coerce, objects and octets raise a conversion error instead of
/// silently coercing to 0.
fn strict_real(value: &Variant) -> Result<f64, ObjectError> {
    match value {
        Variant::Integer(_) | Variant::Real(_) | Variant::String(_) | Variant::Void => {
            Ok(loose_real(value))
        }
        Variant::Octet(_) | Variant::Object(_) => Err(engine_error("the argument is not a number")),
    }
}

/// Resolve the `src` argument: only a `Layer` object is accepted, and any
/// other value is a typed error naming the source.
fn layer_source_id(host: &Tjs2Engine, value: &Variant) -> Result<u32, ObjectError> {
    let what = "Layer.perspectiveCopy";
    let object = object_of(value, what)?;
    argument_id(host, object, &["Layer"], what)?
        .ok_or_else(|| engine_error("Layer.perspectiveCopy: the source is not a Layer"))
}

/// Run `perspectiveCopy` with the destination layer already resolved.
///
/// # Errors
///
/// Returns an error when the source is not a layer with a main image, when
/// the destination has no main image, or when an image does not hold the
/// pixels its size names.
pub(super) fn perspective_copy(
    ctx: &CompatCtx,
    host: &Tjs2Engine,
    dst_id: u32,
    arguments: &[Variant],
) -> Result<(), ObjectError> {
    if arguments.len() < 13 {
        return Err(engine_error("Layer.perspectiveCopy requires 13 arguments"));
    }
    let src_id = layer_source_id(host, &arguments[0])?;

    let mut coords = [0.0f64; 12];
    for (slot, value) in coords.iter_mut().zip(arguments[1..].iter()) {
        *slot = strict_real(value)
            .map_err(|error| engine_error(format!("Layer.perspectiveCopy: {error}")))?;
    }
    let g_x1 = coords[0];
    let g_y1 = coords[1];
    let g_x2 = g_x1 + coords[2];
    let g_y2 = g_y1 + coords[3];
    let src_pts = [(g_x1, g_y1), (g_x2, g_y1), (g_x1, g_y2), (g_x2, g_y2)];
    let dst_pts = [
        (coords[4], coords[5]),
        (coords[6], coords[7]),
        (coords[8], coords[9]),
        (coords[10], coords[11]),
    ];

    let scene = scene_mut(ctx).map_err(engine_error)?;
    let src_bitmap_id = match scene.layer(src_id) {
        Some(layer) => layer.bitmap.ok_or_else(|| {
            engine_error("Layer.perspectiveCopy: the source layer has no main image")
        })?,
        None => {
            // The resolved id must name a live scene layer: the instance
            // lookup only ever yields one.
            return Err(engine_error(
                "Layer.perspectiveCopy: the source is not a Layer",
            ));
        }
    };
    let dst_bitmap_id = scene
        .layer(dst_id)
        .and_then(|layer| layer.bitmap)
        .ok_or_else(|| engine_error("Layer.perspectiveCopy: this layer has no main image"))?;
    // The images may still be decoding: the pixels are not there yet, and
    // every path that reads or writes them waits for the decode.
    scene.resolve_bitmap(src_bitmap_id);
    scene.resolve_bitmap(dst_bitmap_id);
    let source = scene
        .bitmap(src_bitmap_id)
        .cloned()
        .ok_or_else(|| engine_error("Layer.perspectiveCopy: the source bitmap does not exist"))?;
    {
        let dest = scene.bitmap_mut(dst_bitmap_id).ok_or_else(|| {
            engine_error("Layer.perspectiveCopy: the destination bitmap does not exist")
        })?;
        perspective_blit(dest, &source, src_pts, dst_pts).map_err(engine_error)?;
    }
    if let Some(layer) = scene.layer_mut(dst_id) {
        layer.pending_paint = true;
    }
    Ok(())
}

/// `Layer.perspectiveCopy(src, sleft, stop, swidth, sheight, x1..y4)`.
fn perspective_copy_member(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    let (resolved, ctx) = bound(engine).map_err(engine_error)?;
    perspective_copy(&ctx, resolved.engine(), layer_id, arguments)?;
    Ok(Variant::Void)
}

/// Attach `perspectiveCopy` to the `Layer` class.
pub(super) fn attach(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let engine = unsafe { ctx.engine() }.raw() as *mut c_void;
    let globals = services(ctx).script_globals();
    let add_member = |name: &'static str, function: MemberFn| {
        registry::add_member(&globals, "Layer", name, function).map_err(|error| {
            CompatError::Register(format!("layerEx: could not add Layer.{name}: {error}"))
        })
    };
    add_member(
        "perspectiveCopy",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                let layer_id = payload
                    .scene_id()
                    .ok_or_else(|| engine_error("this layer is not constructed"))?;
                perspective_copy_member(engine, arguments, layer_id)
            },
        ),
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// `Layer` member
// ---------------------------------------------------------------------------
