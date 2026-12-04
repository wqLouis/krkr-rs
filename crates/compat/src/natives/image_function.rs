//! `ImageFunction` native class.
//!
//! Behavioral reference: the reference `ImageFunction` native
//! (`reference/cpp/core/visual/ImageFunction.cpp`). The reference class is a
//! **stateless service object**: `new ImageFunction()` allocates an empty
//! instance and every member is a *static* method whose first argument is the
//! destination `Bitmap`. This module keeps that shape — an empty instance
//! class plus the twelve `TJS_END_NATIVE_STATIC_METHOD_DECL` members — so the
//! class surface matches the reference one-for-one.
//!
//! Each method is a thin adapter over the L2 image primitives in
//! `engine_api::layer_ops` and `engine_api::raster`. The two regions the L2
//! surface does not expose directly are composed here from existing
//! primitives:
//!
//! * an axis-aligned *region* flip, built on `engine_api::layer_ops::flip_lr` /
//!   `engine_api::layer_ops::flip_ud` for the full-bitmap case and a small
//!   in-place swap otherwise;
//! * a *region* box blur, built by extracting the region into a scratch
//!   `engine_api::BitmapState`, running `engine_api::layer_ops::blur_bitmap_in_place`
//!   on it and blitting it back.
//!
//! The class owns no engine state and keeps nothing in globals: every
//! persistent byte lives in the L2 `engine_api::Scene` the host attached, and
//! the text faces and host image codec come from the shared
//! [`crate::resource::ResourceResolver`].
//!
//! # Rectangle arguments and results
//!
//! [`read_rect`] accepts a `Rect` instance and reads its four edges through
//! the members that class publishes; a non-object or `null` argument is the
//! default `None`, and any other object raises instead of being read by member
//! name. The rectangle convention is half-open
//! `[left, right) x [top, bottom)`.
//!
//! # Text drawing
//!
//! `drawText` reads the face and style from the `Font` argument and
//! rasterizes into the destination bitmap; `drawGlyph` extracts the glyph's
//! text and draws it with the resolver's default face.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::rc::Rc;

use crate::engine_api::layer_ops::{self, GammaAdjust, RectI};
use crate::engine_api::{BitmapState, DestAlpha, Scene, raster};
use api::geometry::PixelRegion;
use tjs::native_seam::{self, MemberFn, NativeClass, NativeInstance, NativeObject};
use tjs::vm::runtime::bridge::scope_global;
use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};

use crate::natives::system::{EngineBinding, actual_color_bytes, resolve, tjs_string_to_integer};
use crate::natives::visual::common::seam_dispatch_id;
use crate::natives::visual::swap_red_blue;
use crate::resource::{TextDrawParams, draw_text_into_bitmap, resource_state};
use crate::{CompatCtx, CompatError};

// ---------------------------------------------------------------------------
// Reference constants (the constants native already publishes these)
// ---------------------------------------------------------------------------

/// `omOpaque` (`tTVPBlendOperationMode`).
const OM_OPAQUE: i64 = 1;
/// `omAlpha`.
const OM_ALPHA: i64 = 2;
/// `omAuto` — normalised to [`OM_ALPHA`], matching the reference.
const OM_AUTO: i64 = 128;
/// `omAddAlpha`.
const OM_ADD_ALPHA: i64 = 12;
/// `dfAlpha` / `dfBoth`.
const DF_ALPHA: i64 = 0;
/// `dfOpaque` / `dfMain`.
const DF_OPAQUE: i64 = 1;
/// `dfMask` (accepted by `colorRect` only).
const DF_MASK: i64 = 2;
/// `dfAddAlpha`.
const DF_ADD_ALPHA: i64 = 4;

// ---------------------------------------------------------------------------
// Dispatch / marshalling
// ---------------------------------------------------------------------------

/// Resolve the bound engine for a callback and return its dispatch context.
fn bound(engine: *mut c_void) -> Result<(EngineBinding, CompatCtx), String> {
    let resolved =
        resolve(engine).ok_or_else(|| "ImageFunction: compat context is not bound".to_string())?;
    let ctx = resolved.ctx();
    Ok((resolved, ctx))
}

/// The attached L2 scene, mutably.
fn scene_mut<'a>(ctx: &CompatCtx) -> Result<&'a mut Scene, String> {
    // SAFETY: the host keeps the attached scene alive for the binding's
    // lifetime and the VM is single-threaded (the documented `attach_scene`
    // contract), so forming this reference is sound within the callback.
    let ptr = unsafe { ctx.services() }
        .scene()
        .ok_or_else(|| "ImageFunction: no scene attached".to_string())?;
    // SAFETY: see above.
    Ok(unsafe { &mut *ptr })
}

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

fn run(
    engine: *mut c_void,
    f: impl FnOnce(&EngineBinding, &CompatCtx) -> Result<Option<RectI>, String>,
) -> Result<Variant, ObjectError> {
    let (resolved, ctx) = bound(engine).map_err(engine_error)?;
    let region = f(&resolved, &ctx).map_err(engine_error)?;
    region_variant(&ctx, region)
}

/// Marshal an updated region into a fresh `Rect`, or TJS `void` when the
/// operation touched nothing (the reference `result->Clear()`).
fn region_variant(ctx: &CompatCtx, region: Option<RectI>) -> Result<Variant, ObjectError> {
    let Some((left, top, right, bottom)) = region else {
        return Ok(Variant::Void);
    };
    // SAFETY: `ctx` is only created for a bound, live engine.
    let globals = unsafe { ctx.services() }.script_globals();
    let scope = scope_global(&globals)
        .ok_or_else(|| engine_error("ImageFunction: script scope is not installed"))?;
    let Variant::Object(rect_class) = scope.prop_get(
        &TjsString::from("Rect"),
        tjs::vm::runtime::object::MemberFlags::default(),
        None,
    )?
    else {
        return Err(engine_error("ImageFunction: Rect is not a class"));
    };
    let Some(rect_obj) = rect_class.object() else {
        return Err(engine_error("ImageFunction: Rect is null"));
    };
    rect_obj.create_new(
        &TjsString::new(),
        Some(&[
            Variant::Integer(i64::from(left)),
            Variant::Integer(i64::from(top)),
            Variant::Integer(i64::from(right)),
            Variant::Integer(i64::from(bottom)),
        ]),
        Some(rect_obj.as_ref()),
    )
}

/// The script's `0xAARRGGBB` colour as straight-alpha `[r, g, b, a]`: the
/// high byte is the alpha and the low 24 bits are the colour.
fn argb_to_rgba(color: i64) -> [u8; 4] {
    let value = color as u32;
    [
        (value >> 16) as u8,
        (value >> 8) as u8,
        value as u8,
        (value >> 24) as u8,
    ]
}

fn try_variant_i64(value: &Variant) -> Result<i64, String> {
    value.to_integer().map_err(|error| error.to_string())
}

fn try_variant_f64(value: &Variant) -> Result<f64, String> {
    value.to_real().map_err(|error| error.to_string())
}

/// TJS `AsInteger` coercion with a `tvtVoid` default.
fn opt_i64(a: &[Variant], index: usize, default: i64) -> Result<i64, String> {
    match a.get(index) {
        Some(v) if !matches!(v, Variant::Void) => try_variant_i64(v),
        _ => Ok(default),
    }
}

/// TJS `operator bool` coercion with the reference's `tvtVoid` default.
fn opt_bool(a: &[Variant], index: usize, default: bool) -> bool {
    match a.get(index) {
        Some(v) if !matches!(v, Variant::Void) => variant_bool(v),
        _ => default,
    }
}

/// TJS real coercion with a `tvtVoid` default.
fn opt_f64(a: &[Variant], index: usize, default: f64) -> Result<f64, String> {
    match a.get(index) {
        Some(v) if !matches!(v, Variant::Void) => try_variant_f64(v),
        _ => Ok(default),
    }
}

/// Resolve a required `Bitmap` argument.
fn bitmap_arg(
    ctx: &CompatCtx,
    host: &tjs::Tjs2Engine,
    value: &Variant,
    method: &str,
) -> Result<u32, String> {
    let Variant::Object(closure) = value else {
        return Err(format!(
            "ImageFunction.{method}: the argument is not a Bitmap object"
        ));
    };
    let Some(object) = closure.object() else {
        return Err(format!(
            "ImageFunction.{method}: the argument is not a Bitmap object"
        ));
    };
    seam_dispatch_id(ctx, host, object, &["Bitmap"])?
        .ok_or_else(|| format!("ImageFunction.{method}: the argument is not a Bitmap object"))
}

/// Resolve a required `Font` argument to its scene font id.
fn font_arg(
    ctx: &CompatCtx,
    host: &tjs::Tjs2Engine,
    value: &Variant,
    method: &str,
) -> Result<u32, String> {
    let Variant::Object(closure) = value else {
        return Err(format!(
            "ImageFunction.{method}: the argument is not a Font object"
        ));
    };
    let Some(object) = closure.object() else {
        return Err(format!(
            "ImageFunction.{method}: the argument is not a Font object"
        ));
    };
    seam_dispatch_id(ctx, host, object, &["Font"])?
        .ok_or_else(|| format!("ImageFunction.{method}: the argument is not a Font object"))
}

/// Read an optional `Rect` argument as a half-open `RectI`.
fn read_rect(value: Option<&Variant>) -> Result<Option<RectI>, String> {
    let Some(Variant::Object(closure)) = value else {
        return Ok(None);
    };
    let Some(object) = closure.object() else {
        return Ok(None);
    };
    let rect_name = TjsString::from("Rect");
    if !object.class_names().iter().any(|name| name == &rect_name) {
        return Err("ImageFunction: the Rect argument is not a Rect object".to_string());
    }
    let mut edges = [0_i32; 4];
    for (name, index) in [("left", 0), ("top", 1), ("right", 2), ("bottom", 3)] {
        let edge = object
            .prop_get(
                &TjsString::from(name),
                tjs::vm::runtime::object::MemberFlags::default(),
                Some(object.as_ref()),
            )
            .map_err(|error| format!("ImageFunction: cannot read Rect.{name}: {error}"))?;
        let Variant::Integer(edge) = edge else {
            return Err(format!("ImageFunction: Rect.{name} is not an integer"));
        };
        edges[index] = i32::try_from(edge)
            .map_err(|_| format!("ImageFunction: Rect.{name} is out of range"))?;
    }
    Ok(Some((edges[0], edges[1], edges[2], edges[3])))
}

fn glyph_text_variant(value: &Variant) -> Option<String> {
    match value {
        Variant::String(text) => Some(text.to_string()),
        Variant::Object(closure) => {
            let object = closure.object()?;
            for name in ["text", "char", "character"] {
                if let Ok(Variant::String(text)) = object.prop_get(
                    &TjsString::from(name),
                    tjs::vm::runtime::object::MemberFlags::default(),
                    Some(object.as_ref()),
                ) {
                    return Some(text.to_string());
                }
            }
            None
        }
        _ => None,
    }
}

/// The whole bitmap as a half-open `RectI`.
fn full_rect(bitmap: &BitmapState) -> RectI {
    let w = bitmap.width.min(i32::MAX as u32) as i32;
    let h = bitmap.height.min(i32::MAX as u32) as i32;
    (0, 0, w, h)
}

/// Borrow the destination and source bitmaps of an operation simultaneously
/// (``dst`` and ``src`` may be the same bitmap, in which case the source is
/// snapshotted so the blend reads stable pixels).
fn with_two_bitmaps<R>(
    scene: &mut Scene,
    dst_id: u32,
    src_id: u32,
    f: impl FnOnce(&mut BitmapState, &BitmapState) -> R,
) -> Result<R, String> {
    // Both images may still be decoding: an operation reads their pixels.
    scene.resolve_bitmap(dst_id);
    scene.resolve_bitmap(src_id);
    let Some(dst) = scene.bitmap(dst_id) else {
        return Err(format!(
            "ImageFunction: the destination bitmap {dst_id} does not exist"
        ));
    };
    let Some(src) = scene.bitmap(src_id) else {
        return Err(format!(
            "ImageFunction: the source bitmap {src_id} does not exist"
        ));
    };
    ensure_pixels(dst, "destination")?;
    ensure_pixels(src, "source")?;
    scene
        .with_two_bitmaps(dst_id, src_id, f)
        .ok_or_else(|| format!("ImageFunction: the destination bitmap {dst_id} does not exist"))
}

/// Verify that a resolved bitmap holds the pixels its declared size names.
fn ensure_pixels(bitmap: &BitmapState, role: &str) -> Result<(), String> {
    let expected = (bitmap.width as usize)
        .checked_mul(bitmap.height as usize)
        .and_then(|pixels| pixels.checked_mul(4));
    if expected == Some(bitmap.rgba.len()) {
        return Ok(());
    }
    log::error!(
        "ImageFunction: the {role} bitmap {} declares {}x{} pixels but holds {} bytes",
        bitmap.id,
        bitmap.width,
        bitmap.height,
        bitmap.rgba.len()
    );
    Err(format!(
        "ImageFunction: the {role} image {} does not hold its pixels",
        bitmap.id
    ))
}

// ---------------------------------------------------------------------------
// Blend-mode helpers
// ---------------------------------------------------------------------------

/// Clamp `face` to the values `operateRect`/`operateStretch`/`operateAffine`
/// accept (the reference rejects the others back to `dfAlpha`).
fn normalize_draw_face(face: i64) -> i64 {
    match face {
        DF_ALPHA | DF_ADD_ALPHA | DF_OPAQUE => face,
        _ => DF_ALPHA,
    }
}

/// Clamp `face` to the values `colorRect` accepts (`dfMask` included).
fn normalize_color_face(face: i64) -> i64 {
    match face {
        DF_ALPHA | DF_ADD_ALPHA | DF_OPAQUE | DF_MASK => face,
        _ => DF_ALPHA,
    }
}

/// The destination's stored alpha a draw face names.
///
/// The face selects the blend method: the alpha face reads the destination's
/// alpha, the opaque face ignores it, and the additive-alpha face stores a
/// premultiplied one.
fn face_dest_alpha(face: i64) -> DestAlpha {
    match face {
        DF_ADD_ALPHA => DestAlpha::Additive,
        DF_OPAQUE => DestAlpha::Opaque,
        _ => DestAlpha::Straight,
    }
}

/// The blend the operation mode and the draw face select.
///
/// The mode is the one the engine's blend table takes; the face selects the
/// method through the destination's stored alpha, and the copy of an opaque
/// source reads the source as an opaque image.
fn blit_method(mode: i64, face: i64) -> (i64, DestAlpha, bool) {
    // The auto mode is the alpha mode before the face is applied, so the
    // face still selects the method.
    let mode = if mode == OM_AUTO { OM_ALPHA } else { mode };
    let face = normalize_draw_face(face);
    let treat_as_opaque = mode == OM_OPAQUE && face != DF_OPAQUE;
    (mode, face_dest_alpha(face), treat_as_opaque)
}

/// Whether the operation mode and the draw face select a blend that is
/// not implemented.
///
/// The additive-alpha-on-alpha blend is not implemented: the operation leaves
/// the destination untouched. The engine's blend table has no additive-alpha
/// kernel, so the operation does nothing here either.
fn blend_is_unimplemented(mode: i64, face: i64) -> bool {
    mode == OM_ADD_ALPHA && face == DF_ALPHA
}

// ---------------------------------------------------------------------------
// Geometry helpers
// ---------------------------------------------------------------------------

/// Normalise a rectangle so `right >= left` and `bottom >= top`.
fn normalize_rect(rect: RectI) -> RectI {
    let (mut left, mut top, mut right, mut bottom) = rect;
    if right < left {
        std::mem::swap(&mut left, &mut right);
    }
    if bottom < top {
        std::mem::swap(&mut top, &mut bottom);
    }
    (left, top, right, bottom)
}

/// Remap the sub-rectangle `src` from the `from` box into the `to` box,
/// preserving relative coordinates (used to trim a stretched source when the
/// destination is clipped).
fn scale_rect(src: RectI, from: RectI, to: RectI) -> RectI {
    let fw = from.2 - from.0;
    let fh = from.3 - from.1;
    let sw = src.2 - src.0;
    let sh = src.3 - src.1;
    if fw == 0 || fh == 0 {
        return src;
    }
    let map_x = |x: i32| -> i32 {
        src.0
            .saturating_add((((x - from.0) as f64 * sw as f64) / fw as f64) as i32)
    };
    let map_y = |y: i32| -> i32 {
        src.1
            .saturating_add((((y - from.1) as f64 * sh as f64) / fh as f64) as i32)
    };
    (map_x(to.0), map_y(to.1), map_x(to.2), map_y(to.3))
}

/// Port of the reference `ClipDestPointAndSrcRect`: clip the destination
/// point `(dx, dy)` and the source rectangle against a destination clip
/// rectangle. Returns the adjusted `(dx, dy, src_rect)` or `None` when the
/// operation is fully clipped away.
fn clip_dest_src(dx: i32, dy: i32, src: RectI, clip: RectI) -> Option<(i32, i32, RectI)> {
    let mut dx = dx;
    let mut dy = dy;
    let mut left = src.0;
    let mut top = src.1;
    let mut right = src.2;
    let mut bottom = src.3;

    let dest_right = dx.saturating_add(right - left);
    let dest_bottom = dy.saturating_add(bottom - top);

    if dx < clip.0 {
        left += clip.0 - dx;
        dx = clip.0;
    }
    if dest_right > clip.2 {
        right -= dest_right - clip.2;
    }
    if right <= left {
        return None;
    }
    if dy < clip.1 {
        top += clip.1 - dy;
        dy = clip.1;
    }
    if dest_bottom > clip.3 {
        bottom -= dest_bottom - clip.3;
    }
    if bottom <= top {
        return None;
    }
    Some((dx, dy, (left, top, right, bottom)))
}

/// The pixel region a clipped rectangle covers.
///
/// The rectangle comes from [`layer_ops::intersect`], so it lies inside the
/// image's own bounds.
fn region_of(rect: RectI) -> PixelRegion {
    PixelRegion::from_min_max(
        rect.0.max(0) as u32,
        rect.1.max(0) as u32,
        rect.2.max(0) as u32,
        rect.3.max(0) as u32,
    )
}

/// In-place horizontal mirror of `rect`, using the whole-image primitive for
/// the common full-bitmap case.
///
/// Fails when the bitmap does not hold the pixels its declared size names.
fn flip_lr_region(bitmap: &mut BitmapState, rect: RectI) -> Result<(), String> {
    ensure_pixels(bitmap, "flipLR")?;
    let Some(r) = layer_ops::intersect(bitmap, rect) else {
        return Ok(());
    };
    if r == full_rect(bitmap) {
        layer_ops::flip_lr(bitmap);
        return Ok(());
    }
    let width = bitmap.width as usize;
    for y in r.1..r.3 {
        for i in 0..(r.2 - r.0) / 2 {
            let x0 = r.0 + i;
            let x1 = r.2 - 1 - i;
            let a = (y as usize * width + x0 as usize) * 4;
            let b = (y as usize * width + x1 as usize) * 4;
            for k in 0..4 {
                bitmap.rgba.swap(a + k, b + k);
            }
        }
    }
    // The flip wrote inside the rectangle alone, so the upload needs that
    // rectangle and not the whole image.
    bitmap.mark_dirty_rect(region_of(r));
    Ok(())
}

/// In-place vertical mirror of `rect`.
///
/// Fails when the bitmap does not hold the pixels its declared size names.
fn flip_ud_region(bitmap: &mut BitmapState, rect: RectI) -> Result<(), String> {
    ensure_pixels(bitmap, "flipUD")?;
    let Some(r) = layer_ops::intersect(bitmap, rect) else {
        return Ok(());
    };
    if r == full_rect(bitmap) {
        layer_ops::flip_ud(bitmap);
        return Ok(());
    }
    let width = bitmap.width as usize;
    for x in r.0..r.2 {
        for i in 0..(r.3 - r.1) / 2 {
            let y0 = r.1 + i;
            let y1 = r.3 - 1 - i;
            let a = (y0 as usize * width + x as usize) * 4;
            let b = (y1 as usize * width + x as usize) * 4;
            for k in 0..4 {
                bitmap.rgba.swap(a + k, b + k);
            }
        }
    }
    // The flip wrote inside the rectangle alone, so the upload needs that
    // rectangle and not the whole image.
    bitmap.mark_dirty_rect(region_of(r));
    Ok(())
}

/// Copy `rect` out of `src` into a new standalone bitmap (the scratch the
/// rect-limited box blur runs on).
fn extract_region(src: &BitmapState, rect: RectI) -> BitmapState {
    let width = (rect.2 - rect.0) as u32;
    let height = (rect.3 - rect.1) as u32;
    let mut out = BitmapState::new(
        width,
        height,
        vec![0u8; width as usize * height as usize * 4],
    );
    let src_width = src.width as usize;
    let dst_width = width as usize;
    for y in rect.1..rect.3 {
        for x in rect.0..rect.2 {
            let si = (y as usize * src_width + x as usize) * 4;
            let di = ((y - rect.1) as usize * dst_width + (x - rect.0) as usize) * 4;
            out.rgba[di..di + 4].copy_from_slice(&src.rgba[si..si + 4]);
        }
    }
    out
}

/// Restore the alpha plane of `dst` (an extracted region) from `src`.
fn restore_region_alpha(src: &BitmapState, dst: &mut BitmapState, rect: RectI) {
    let src_width = src.width as usize;
    let dst_width = dst.width as usize;
    for y in rect.1..rect.3 {
        for x in rect.0..rect.2 {
            let si = (y as usize * src_width + x as usize) * 4 + 3;
            let di = ((y - rect.1) as usize * dst_width + (x - rect.0) as usize) * 4 + 3;
            dst.rgba[di] = src.rgba[si];
        }
    }
}

// ---------------------------------------------------------------------------
// Static methods
// ---------------------------------------------------------------------------

/// Correct a clip rectangle to the destination bitmap's own dimensions (the
/// reference clamps `clipRect` to the bitmap inside `Blt`/`StretchBlt`).
fn clamp_to_bitmap(bitmap: &BitmapState, rect: RectI) -> Option<RectI> {
    layer_ops::intersect(bitmap, rect)
}

/// `ImageFunction.operateRect(dst, dleft, dtop, src, srect, cliprect, mode,
/// face, opa, hda)`.
fn image_operate_rect(engine: *mut c_void, a: &[Variant]) -> Result<Variant, ObjectError> {
    run(engine, |resolved, ctx| {
        if a.len() < 6 {
            return Err("ImageFunction.operateRect requires 6 arguments".into());
        }
        let host = resolved.engine();
        let dst_id = bitmap_arg(ctx, host, &a[0], "operateRect")?;
        let dx = try_variant_i64(&a[1])? as i32;
        let dy = try_variant_i64(&a[2])? as i32;
        let src_id = bitmap_arg(ctx, host, &a[3], "operateRect")?;
        let src_rect = read_rect(a.get(4))?;
        let clip = read_rect(a.get(5))?;
        let mode = opt_i64(a, 6, OM_ALPHA)?;
        let face = opt_i64(a, 7, DF_ALPHA)?;
        let opa = opt_i64(a, 8, 255)?.clamp(0, 255) as u8;
        let hda = opt_bool(a, 9, false);

        let scene = scene_mut(ctx)?;
        let (dst_full, src_full) = {
            let dst = scene
                .bitmap(dst_id)
                .ok_or_else(|| format!("ImageFunction.operateRect: no bitmap {dst_id}"))?;
            let src = scene
                .bitmap(src_id)
                .ok_or_else(|| format!("ImageFunction.operateRect: no bitmap {src_id}"))?;
            (full_rect(dst), full_rect(src))
        };
        let src_rect = src_rect.unwrap_or(src_full);
        let clip = clip.unwrap_or(dst_full);
        let Some((dx, dy, src_rect)) = clip_dest_src(dx, dy, src_rect, clip) else {
            return Ok(None);
        };
        if blend_is_unimplemented(mode, face) {
            return Ok(None);
        }
        let (mode, dst_alpha, treat_as_opaque) = blit_method(mode, face);
        with_two_bitmaps(scene, dst_id, src_id, |dst, src| {
            layer_ops::operate_rect_on(
                dst_alpha,
                dst,
                dx,
                dy,
                layer_ops::BlitSource {
                    bitmap: src,
                    rect: src_rect,
                },
                layer_ops::BlitOptions {
                    mode,
                    opa,
                    hold_alpha: hda,
                    treat_as_opaque,
                    source_over: false,
                },
            );
        })?;
        let result = (
            dx,
            dy,
            dx.saturating_add(src_rect.2 - src_rect.0),
            dy.saturating_add(src_rect.3 - src_rect.1),
        );
        let Some(result) = layer_ops::intersect_rect(dst_full, result) else {
            return Ok(None);
        };
        Ok(Some(result))
    })
}

/// `ImageFunction.operateStretch(dst, src, dstrect, srcrect, cliprect, mode,
/// face, opa, type, hda, typeopt)`.
fn image_operate_stretch(engine: *mut c_void, a: &[Variant]) -> Result<Variant, ObjectError> {
    run(engine, |resolved, ctx| {
        if a.len() < 2 {
            return Err("ImageFunction.operateStretch requires 2 arguments".into());
        }
        let host = resolved.engine();
        let dst_id = bitmap_arg(ctx, host, &a[0], "operateStretch")?;
        let src_id = bitmap_arg(ctx, host, &a[1], "operateStretch")?;
        let dst_rect = read_rect(a.get(2))?;
        let src_rect = read_rect(a.get(3))?;
        let clip = read_rect(a.get(4))?;
        let mode = opt_i64(a, 5, OM_ALPHA)?;
        let face = opt_i64(a, 6, DF_ALPHA)?;
        let opa = opt_i64(a, 7, 255)?.clamp(0, 255) as u8;
        let stretch_type = opt_i64(a, 8, 0)?;
        let hda = opt_bool(a, 9, false);

        let scene = scene_mut(ctx)?;
        let (dst_full, src_full) = {
            let dst = scene
                .bitmap(dst_id)
                .ok_or_else(|| format!("ImageFunction.operateStretch: no bitmap {dst_id}"))?;
            let src = scene
                .bitmap(src_id)
                .ok_or_else(|| format!("ImageFunction.operateStretch: no bitmap {src_id}"))?;
            (full_rect(dst), full_rect(src))
        };
        let dst_rect = normalize_rect(dst_rect.unwrap_or(dst_full));
        let src_rect = src_rect.unwrap_or(src_full);
        let clip = clip.unwrap_or(dst_full);
        let Some(dest) = layer_ops::intersect_rect(dst_rect, clip) else {
            return Ok(None);
        };
        let Some(dest) = layer_ops::intersect_rect(dst_full, dest) else {
            return Ok(None);
        };
        let src_trimmed = scale_rect(src_rect, dst_rect, dest);
        if blend_is_unimplemented(mode, face) {
            return Ok(None);
        }
        let (mode, dst_alpha, treat_as_opaque) = blit_method(mode, face);
        with_two_bitmaps(scene, dst_id, src_id, |dst, src| {
            layer_ops::stretch_blit_on(
                dst_alpha,
                dst,
                dest,
                layer_ops::BlitSource {
                    bitmap: src,
                    rect: src_trimmed,
                },
                stretch_type,
                layer_ops::BlitOptions {
                    mode,
                    opa,
                    hold_alpha: hda,
                    treat_as_opaque,
                    source_over: false,
                },
            );
        })?;
        Ok(Some(dest))
    })
}

/// `ImageFunction.operateAffine(dst, src, a, b, c, d, tx, ty, srcrect,
/// cliprect, affine, mode, face, opa, type, hda)`.
fn image_operate_affine(engine: *mut c_void, a: &[Variant]) -> Result<Variant, ObjectError> {
    run(engine, |resolved, ctx| {
        if a.len() < 11 {
            return Err("ImageFunction.operateAffine requires 11 arguments".into());
        }
        let host = resolved.engine();
        let dst_id = bitmap_arg(ctx, host, &a[0], "operateAffine")?;
        let src_id = bitmap_arg(ctx, host, &a[1], "operateAffine")?;
        let coords = [
            try_variant_f64(&a[2])?,
            try_variant_f64(&a[3])?,
            try_variant_f64(&a[4])?,
            try_variant_f64(&a[5])?,
            try_variant_f64(&a[6])?,
            try_variant_f64(&a[7])?,
        ];
        let src_rect = read_rect(a.get(8))?;
        let clip = read_rect(a.get(9))?;
        let affine = opt_bool(a, 10, true);
        let mode = opt_i64(a, 11, OM_ALPHA)?;
        let face = opt_i64(a, 12, DF_ALPHA)?;
        let opa = opt_i64(a, 13, 255)?.clamp(0, 255) as u8;
        let stretch_type = opt_i64(a, 14, 0)?;
        let hda = opt_bool(a, 15, false);

        let scene = scene_mut(ctx)?;
        let (dst_full, src_full) = {
            let dst = scene
                .bitmap(dst_id)
                .ok_or_else(|| format!("ImageFunction.operateAffine: no bitmap {dst_id}"))?;
            let src = scene
                .bitmap(src_id)
                .ok_or_else(|| format!("ImageFunction.operateAffine: no bitmap {src_id}"))?;
            (full_rect(dst), full_rect(src))
        };
        let src_rect = src_rect.unwrap_or(src_full);
        let clip = clip.unwrap_or(dst_full);
        let Some(result) = layer_ops::intersect_rect(dst_full, clip) else {
            return Ok(None);
        };

        let (p0, p1, p2) = if affine {
            let [a_m, b_m, c_m, d_m, tx, ty] = coords;
            let width = f64::from(src_rect.2 - src_rect.0);
            let height = f64::from(src_rect.3 - src_rect.1);
            let map = |x: f64, y: f64| (a_m * x + c_m * y + tx, b_m * x + d_m * y + ty);
            (
                map(-0.5, -0.5),
                map(width - 0.5, -0.5),
                map(-0.5, height - 0.5),
            )
        } else {
            (
                (coords[0], coords[1]),
                (coords[2], coords[3]),
                (coords[4], coords[5]),
            )
        };
        if blend_is_unimplemented(mode, face) {
            return Ok(None);
        }
        let (mode, dst_alpha, treat_as_opaque) = blit_method(mode, face);
        with_two_bitmaps(scene, dst_id, src_id, |dst, src| {
            layer_ops::affine_blit_clipped_on(
                dst_alpha,
                dst,
                layer_ops::AffineBlit {
                    corners: [p0, p1, p2],
                    stretch_type,
                    clear: false,
                    clear_color: [0, 0, 0, 0],
                },
                layer_ops::BlitSource {
                    bitmap: src,
                    rect: src_rect,
                },
                layer_ops::BlitOptions {
                    mode,
                    opa,
                    hold_alpha: hda,
                    treat_as_opaque,
                    source_over: false,
                },
                clip,
            );
        })?;
        Ok(Some(result))
    })
}

/// `ImageFunction.flipLR(dst, rect)`.
fn image_flip_lr(engine: *mut c_void, a: &[Variant]) -> Result<Variant, ObjectError> {
    run(engine, |resolved, ctx| {
        if a.is_empty() {
            return Err("ImageFunction.flipLR requires 1 argument".into());
        }
        let host = resolved.engine();
        let dst_id = bitmap_arg(ctx, host, &a[0], "flipLR")?;
        let rect = read_rect(a.get(1))?;
        let scene = scene_mut(ctx)?;
        scene.resolve_bitmap(dst_id);
        let dst = scene
            .bitmap_mut(dst_id)
            .ok_or_else(|| format!("ImageFunction.flipLR: no bitmap {dst_id}"))?;
        ensure_pixels(dst, "destination")?;
        let rect = rect.unwrap_or_else(|| full_rect(dst));
        if !rect_in_bounds(dst, rect) {
            return Err("ImageFunction.flipLR: the rectangle is outside the bitmap".into());
        }
        flip_lr_region(dst, rect)?;
        Ok(Some(rect))
    })
}

/// `ImageFunction.flipUD(dst, rect)`.
fn image_flip_ud(engine: *mut c_void, a: &[Variant]) -> Result<Variant, ObjectError> {
    run(engine, |resolved, ctx| {
        if a.is_empty() {
            return Err("ImageFunction.flipUD requires 1 argument".into());
        }
        let host = resolved.engine();
        let dst_id = bitmap_arg(ctx, host, &a[0], "flipUD")?;
        let rect = read_rect(a.get(1))?;
        let scene = scene_mut(ctx)?;
        scene.resolve_bitmap(dst_id);
        let dst = scene
            .bitmap_mut(dst_id)
            .ok_or_else(|| format!("ImageFunction.flipUD: no bitmap {dst_id}"))?;
        ensure_pixels(dst, "destination")?;
        let rect = rect.unwrap_or_else(|| full_rect(dst));
        if !rect_in_bounds(dst, rect) {
            return Err("ImageFunction.flipUD: the rectangle is outside the bitmap".into());
        }
        flip_ud_region(dst, rect)?;
        Ok(Some(rect))
    })
}

/// Whether `rect` is fully inside `bitmap` (the reference flip methods reject
/// an out-of-bounds rectangle with `TVPSrcRectOutOfBitmap`).
fn rect_in_bounds(bitmap: &BitmapState, rect: RectI) -> bool {
    rect.0 >= 0
        && rect.1 >= 0
        && rect.2 <= bitmap.width as i32
        && rect.3 <= bitmap.height as i32
        && rect.2 >= rect.0
        && rect.3 >= rect.1
}

/// `ImageFunction.adjustGamma(bmp, rgamma, rfloor, rceil, ggamma, gfloor,
/// gceil, bgamma, bfloor, bceil, cliprect, isaddalpha)`.
fn image_adjust_gamma(engine: *mut c_void, a: &[Variant]) -> Result<Variant, ObjectError> {
    run(engine, |resolved, ctx| {
        if a.is_empty() {
            return Err("ImageFunction.adjustGamma requires 1 argument".into());
        }
        let host = resolved.engine();
        let dst_id = bitmap_arg(ctx, host, &a[0], "adjustGamma")?;
        if a.len() == 1 {
            return Ok(None);
        }
        let data = GammaAdjust {
            r_gamma: opt_f64(a, 1, 1.0)?,
            r_floor: opt_i64(a, 2, 0)? as i32,
            r_ceil: opt_i64(a, 3, 255)? as i32,
            g_gamma: opt_f64(a, 4, 1.0)?,
            g_floor: opt_i64(a, 5, 0)? as i32,
            g_ceil: opt_i64(a, 6, 255)? as i32,
            b_gamma: opt_f64(a, 7, 1.0)?,
            b_floor: opt_i64(a, 8, 0)? as i32,
            b_ceil: opt_i64(a, 9, 255)? as i32,
        };
        let clip = read_rect(a.get(10))?;
        let isaddalpha = opt_bool(a, 11, false);

        let scene = scene_mut(ctx)?;
        scene.resolve_bitmap(dst_id);
        let dst = scene
            .bitmap_mut(dst_id)
            .ok_or_else(|| format!("ImageFunction.adjustGamma: no bitmap {dst_id}"))?;
        ensure_pixels(dst, "destination")?;
        let clip = clip.unwrap_or_else(|| full_rect(dst));
        if isaddalpha {
            layer_ops::convert_add_alpha_to_alpha(dst, clip);
            layer_ops::adjust_gamma(dst, clip, data);
            layer_ops::convert_alpha_to_add_alpha(dst, clip);
        } else {
            layer_ops::adjust_gamma(dst, clip, data);
        }
        Ok(Some(clip))
    })
}

/// `ImageFunction.doBoxBlur(bmp, xblur, yblur, clipRect, isalpha)`.
fn image_do_box_blur(engine: *mut c_void, a: &[Variant]) -> Result<Variant, ObjectError> {
    run(engine, |resolved, ctx| {
        if a.is_empty() {
            return Err("ImageFunction.doBoxBlur requires 1 argument".into());
        }
        let host = resolved.engine();
        let dst_id = bitmap_arg(ctx, host, &a[0], "doBoxBlur")?;
        let xblur = opt_i64(a, 1, 1)? as i32;
        let yblur = opt_i64(a, 2, 1)? as i32;
        let clip = read_rect(a.get(3))?;
        let isalpha = opt_bool(a, 4, true);

        let scene = scene_mut(ctx)?;
        scene.resolve_bitmap(dst_id);
        let dst = scene
            .bitmap_mut(dst_id)
            .ok_or_else(|| format!("ImageFunction.doBoxBlur: no bitmap {dst_id}"))?;
        ensure_pixels(dst, "destination")?;
        let clip = clip.unwrap_or_else(|| full_rect(dst));
        if xblur == 0 && yblur == 0 {
            return Ok(None);
        }
        let Some(region) = clamp_to_bitmap(dst, clip) else {
            return Ok(None);
        };
        let mut scratch = extract_region(dst, region);
        if !isalpha {
            restore_region_alpha(dst, &mut scratch, region);
        }
        layer_ops::blur_bitmap_in_place(&mut scratch, xblur.unsigned_abs(), yblur.unsigned_abs());
        let width = (region.2 - region.0) as u32;
        let height = (region.3 - region.1) as u32;
        layer_ops::blit_copy(
            dst,
            region.0,
            region.1,
            &scratch,
            (0, 0, width as i32, height as i32),
        );
        Ok(Some(clip))
    })
}

/// `ImageFunction.doGrayScale(bmp, clipRect)`.
fn image_do_gray_scale(engine: *mut c_void, a: &[Variant]) -> Result<Variant, ObjectError> {
    run(engine, |resolved, ctx| {
        if a.is_empty() {
            return Err("ImageFunction.doGrayScale requires 1 argument".into());
        }
        let host = resolved.engine();
        let dst_id = bitmap_arg(ctx, host, &a[0], "doGrayScale")?;
        let clip = read_rect(a.get(1))?;
        let scene = scene_mut(ctx)?;
        scene.resolve_bitmap(dst_id);
        let dst = scene
            .bitmap_mut(dst_id)
            .ok_or_else(|| format!("ImageFunction.doGrayScale: no bitmap {dst_id}"))?;
        ensure_pixels(dst, "destination")?;
        let clip = clip.unwrap_or_else(|| full_rect(dst));
        layer_ops::do_gray_scale(dst, clip);
        Ok(Some(clip))
    })
}

/// `ImageFunction.fillRect(bmp, value, rect, isalpha, cliprect)`.
fn image_fill_rect(engine: *mut c_void, a: &[Variant]) -> Result<Variant, ObjectError> {
    run(engine, |resolved, ctx| {
        if a.len() < 2 {
            return Err("ImageFunction.fillRect requires 2 arguments".into());
        }
        let host = resolved.engine();
        let dst_id = bitmap_arg(ctx, host, &a[0], "fillRect")?;
        let script_color = try_variant_i64(&a[1])?;
        let color = argb_to_rgba(script_color);
        let rect = read_rect(a.get(2))?;
        let isalpha = opt_bool(a, 3, true);
        let clip = read_rect(a.get(4))?;

        let scene = scene_mut(ctx)?;
        scene.resolve_bitmap(dst_id);
        let dst = scene
            .bitmap_mut(dst_id)
            .ok_or_else(|| format!("ImageFunction.fillRect: no bitmap {dst_id}"))?;
        ensure_pixels(dst, "destination")?;
        let rect = rect.unwrap_or_else(|| full_rect(dst));
        let clip = clip.unwrap_or_else(|| full_rect(dst));
        let Some(dest) = layer_ops::intersect_rect(rect, clip) else {
            return Ok(None);
        };
        let Some(dest) = clamp_to_bitmap(dst, dest) else {
            return Ok(None);
        };
        if isalpha {
            raster::fill_rect_replace(
                dst,
                dest.0,
                dest.1,
                (dest.2 - dest.0) as u32,
                (dest.3 - dest.1) as u32,
                color,
            );
        } else {
            let rgb = actual_color_bytes(script_color);
            layer_ops::fill_color_hold_alpha(dst, dest, [rgb[0], rgb[1], rgb[2], 0], 255);
        }
        Ok(Some(dest))
    })
}

/// `ImageFunction.colorRect(bmp, value, opa, rect, face, cliprect)`.
fn image_color_rect(engine: *mut c_void, a: &[Variant]) -> Result<Variant, ObjectError> {
    run(engine, |resolved, ctx| {
        if a.len() < 2 {
            return Err("ImageFunction.colorRect requires 2 arguments".into());
        }
        let host = resolved.engine();
        let dst_id = bitmap_arg(ctx, host, &a[0], "colorRect")?;
        let script_color = try_variant_i64(&a[1])?;
        let color = argb_to_rgba(script_color);
        let rgb = actual_color_bytes(script_color);
        let resolved_color = [rgb[0], rgb[1], rgb[2], 0];
        let opa = opt_i64(a, 2, 255)? as i32;
        let rect = read_rect(a.get(3))?;
        let face = normalize_color_face(opt_i64(a, 4, DF_ALPHA)?);
        let clip = read_rect(a.get(5))?;

        let scene = scene_mut(ctx)?;
        scene.resolve_bitmap(dst_id);
        let dst = scene
            .bitmap_mut(dst_id)
            .ok_or_else(|| format!("ImageFunction.colorRect: no bitmap {dst_id}"))?;
        ensure_pixels(dst, "destination")?;
        let rect = rect.unwrap_or_else(|| full_rect(dst));
        let clip = clip.unwrap_or_else(|| full_rect(dst));
        let Some(dest) = layer_ops::intersect_rect(rect, clip) else {
            return Ok(None);
        };
        let Some(dest) = clamp_to_bitmap(dst, dest) else {
            return Ok(None);
        };
        let updated = match face {
            DF_ALPHA => {
                if opa > 0 {
                    layer_ops::fill_color_on_alpha(dst, dest, resolved_color, opa);
                    true
                } else {
                    layer_ops::remove_const_opacity(dst, dest, -opa);
                    true
                }
            }
            DF_ADD_ALPHA => {
                if opa >= 0 {
                    layer_ops::fill_color_on_add_alpha(dst, dest, resolved_color, opa);
                    true
                } else {
                    false
                }
            }
            DF_OPAQUE => {
                layer_ops::fill_color_hold_alpha(dst, dest, resolved_color, opa);
                true
            }
            DF_MASK => {
                layer_ops::fill_mask(dst, dest, color[2]);
                true
            }
            _ => false,
        };
        if updated { Ok(Some(dest)) } else { Ok(None) }
    })
}

/// `ImageFunction.drawText(bmp, font, x, y, text, color, ...)`.
fn image_draw_text(engine: *mut c_void, a: &[Variant]) -> Result<Variant, ObjectError> {
    run(engine, |resolved, ctx| {
        if a.len() < 6 {
            return Err("ImageFunction.drawText requires 6 arguments".into());
        }
        let host = resolved.engine();
        let dst_id = bitmap_arg(ctx, host, &a[0], "drawText")?;
        let font_id = font_arg(ctx, host, &a[1], "drawText")?;
        let x = try_variant_i64(&a[2])? as i32;
        let y = try_variant_i64(&a[3])? as i32;
        let text = variant_string(&a[4]);
        let rgb = actual_color_bytes(try_variant_i64(&a[5])?);
        let draw_face = opt_i64(a, 8, DF_ALPHA)?;
        let opacity = opt_i64(a, 6, 255)? as i32;
        if draw_face == DF_ADD_ALPHA && opacity < 0 {
            return Err(
                "ImageFunction.drawText: negative opacity is not supported on the add-alpha face"
                    .into(),
            );
        }
        let opacity = opacity.clamp(0, 255);
        let antialias = opt_bool(a, 7, true);
        let shadow_level = opt_i64(a, 9, 0)? as i32;
        let mut shadow_rgba = argb_to_rgba(opt_i64(a, 10, 0)?);
        shadow_rgba[3] = 255;
        let color = swap_red_blue([rgb[0], rgb[1], rgb[2], 255]);
        let shadow_color = swap_red_blue(shadow_rgba);
        let shadow_width = opt_i64(a, 11, 0)? as i32;
        let shadow_offset = (opt_i64(a, 12, 0)? as i32, opt_i64(a, 13, 0)? as i32);
        let clip = read_rect(a.get(15))?;

        let (face, size_px, bold, italic, angle) = {
            let scene = scene_mut(ctx)?;
            let font = scene
                .font(font_id)
                .ok_or_else(|| format!("ImageFunction.drawText: no font {font_id}"))?;
            (
                font.face.clone(),
                font.height.unsigned_abs() as f32,
                font.bold,
                font.italic,
                font.angle,
            )
        };
        let params = TextDrawParams {
            text: &text,
            x,
            y,
            color,
            opacity,
            antialias,
            shadow_level,
            shadow_color,
            shadow_width,
            shadow_offset,
        };
        let mut resolver = resource_state(ctx);
        let scene = scene_mut(ctx)?;
        scene.resolve_bitmap(dst_id);
        let Some(bitmap) = scene.bitmap_mut(dst_id) else {
            return Err(format!("ImageFunction.drawText: no bitmap {dst_id}"));
        };
        ensure_pixels(bitmap, "destination")?;
        let clip = clip.unwrap_or_else(|| {
            (
                0,
                0,
                bitmap.width.min(i32::MAX as u32) as i32,
                bitmap.height.min(i32::MAX as u32) as i32,
            )
        });
        draw_text_into_bitmap(
            &mut resolver,
            ctx,
            bitmap,
            crate::resource::FaceSpec {
                face: &face,
                size_px,
                bold,
                italic,
                angle_tenths: angle,
            },
            clip,
            &params,
        )
    })
}

/// `ImageFunction.drawGlyph(bmp, x, y, glyph, color, ...)`.
fn image_draw_glyph(engine: *mut c_void, a: &[Variant]) -> Result<Variant, ObjectError> {
    run(engine, |resolved, ctx| {
        if a.len() < 5 {
            return Err("ImageFunction.drawGlyph requires 5 arguments".into());
        }
        let host = resolved.engine();
        let dst_id = bitmap_arg(ctx, host, &a[0], "drawGlyph")?;
        let Some(text) = glyph_text_variant(&a[3]) else {
            return Err("ImageFunction.drawGlyph: unsupported glyph argument".into());
        };
        if text.is_empty() {
            return Ok(None);
        }
        let x = try_variant_i64(&a[1])? as i32;
        let y = try_variant_i64(&a[2])? as i32;
        let rgb = actual_color_bytes(try_variant_i64(&a[4])?);
        let draw_face = opt_i64(a, 7, DF_ALPHA)?;
        let opacity = opt_i64(a, 5, 255)? as i32;
        if draw_face == DF_ADD_ALPHA && opacity < 0 {
            return Err(
                "ImageFunction.drawGlyph: negative opacity is not supported on the add-alpha face"
                    .into(),
            );
        }
        let opacity = opacity.clamp(0, 255);
        let antialias = opt_bool(a, 6, true);
        let shadow_level = opt_i64(a, 8, 0)? as i32;
        let mut shadow_rgba = argb_to_rgba(opt_i64(a, 9, 0)?);
        shadow_rgba[3] = 255;
        let color = swap_red_blue([rgb[0], rgb[1], rgb[2], 255]);
        let shadow_color = swap_red_blue(shadow_rgba);
        let shadow_width = opt_i64(a, 10, 0)? as i32;
        let shadow_offset = (opt_i64(a, 11, 0)? as i32, opt_i64(a, 12, 0)? as i32);
        let clip = read_rect(a.get(14))?;

        let mut resolver = resource_state(ctx);
        let face = resolver.default_face_name(ctx);
        if face.is_empty() {
            return Err("ImageFunction.drawGlyph: no font is registered".into());
        }
        let params = TextDrawParams {
            text: &text,
            x,
            y,
            color,
            opacity,
            antialias,
            shadow_level,
            shadow_color,
            shadow_width,
            shadow_offset,
        };
        let scene = scene_mut(ctx)?;
        scene.resolve_bitmap(dst_id);
        let Some(bitmap) = scene.bitmap_mut(dst_id) else {
            return Err(format!("ImageFunction.drawGlyph: no bitmap {dst_id}"));
        };
        ensure_pixels(bitmap, "destination")?;
        let clip = clip.unwrap_or_else(|| {
            (
                0,
                0,
                bitmap.width.min(i32::MAX as u32) as i32,
                bitmap.height.min(i32::MAX as u32) as i32,
            )
        });
        draw_text_into_bitmap(
            &mut resolver,
            ctx,
            bitmap,
            crate::resource::FaceSpec {
                face: &face,
                size_px: 16.0,
                bold: false,
                italic: false,
                angle_tenths: 0.0,
            },
            clip,
            &params,
        )
    })
}

fn static_method(
    f: fn(*mut c_void, &[Variant]) -> Result<Variant, ObjectError>,
    engine: *mut c_void,
) -> MemberFn {
    native_seam::static_member(move |_class, arguments, _objthis| f(engine, arguments))
}

fn image_function_class(engine: *mut c_void) -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        (
            "ImageFunction",
            native_seam::instance::<()>(|_payload, _arguments, _objthis| Ok(Variant::Void)),
        ),
        ("operateAffine", static_method(image_operate_affine, engine)),
        ("operateRect", static_method(image_operate_rect, engine)),
        (
            "operateStretch",
            static_method(image_operate_stretch, engine),
        ),
        ("flipLR", static_method(image_flip_lr, engine)),
        ("flipUD", static_method(image_flip_ud, engine)),
        ("adjustGamma", static_method(image_adjust_gamma, engine)),
        ("doBoxBlur", static_method(image_do_box_blur, engine)),
        ("doGrayScale", static_method(image_do_gray_scale, engine)),
        ("fillRect", static_method(image_fill_rect, engine)),
        ("colorRect", static_method(image_color_rect, engine)),
        ("drawText", static_method(image_draw_text, engine)),
        ("drawGlyph", static_method(image_draw_glyph, engine)),
        ("finalize", native_seam::finalizer()),
    ];
    let class = NativeClass::new(
        "ImageFunction",
        Rc::new(()),
        table,
        Some(Rc::new(move |class, _arguments| {
            let instance = NativeInstance::new(class, "ImageFunction", ());
            let receiver: Rc<dyn Dispatch> = instance.clone();
            native_seam::class_named_constructor(class, &receiver, |_arguments| Ok(()))?;
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    );
    class.set_base_constructor(move |class, receiver| {
        let instance = NativeInstance::new(class, "ImageFunction", ());
        let native: Rc<dyn NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        class.install_named_constructor(receiver, |_arguments, _instance| Ok(Variant::Void))?;
        Ok(Some(instance))
    });
    class
}

/// Register the `ImageFunction` class and its static members.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let engine = unsafe { ctx.engine() }.raw() as *mut c_void;
    ctx.register_rust_class(image_function_class(engine))
}
