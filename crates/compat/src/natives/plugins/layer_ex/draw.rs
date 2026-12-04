//! `LayerExDraw`: the `Layer.draw*` / transform / record extension.
//!
//! The extension attaches a native `LayerExDraw` instance to every `Layer`
//! with `NCB_ATTACH_CLASS_WITH_HOOK`, adds the same members to the `Layer`
//! class table (`registry::add_member`), and keeps the per-layer drawing state
//! in [`CompatServices::state`](crate::CompatServices::state) keyed by the
//! layer id.
//!
//! All pixel work goes through the L2 `engine_api::layer_ops` blits and the L1
//! `engine_api::raster` compositor; there is no second GPU path.
#![allow(unsafe_code)]

use std::cell::RefCell;
use std::ffi::c_void;
use std::rc::Rc;

use crate::engine_api::BitmapState;
use crate::engine_api::layer_ops::{self, RectI};
use crate::engine_api::raster::{self, blend_pixel};
use api::fs::FsPath;
use tjs::native_seam::{self, MemberFn, NativeObject};
use tjs::vm::runtime::natives::registry;
use tjs::vm::runtime::object::{Dispatch, MemberFlags, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::Variant;

use super::appearance::{AppearanceData, AppearanceInst, Paint, paint_color_at};
use super::font::{TextBitmap, read_font, render_text, tint_coverage};
use super::image::ImageData;
use super::path::{PathData, PathInst};
use super::{
    argb_to_rgba, argument_id, bound, engine_error, ensure_layer_image, layer_clip, loose_integer,
    loose_real, mark_layer_paint, new_rectf, object_of, object_result, scene_mut, truthy,
    value_text,
};
use crate::collections::Map;
use crate::native_util::services;
use crate::natives::system::EngineBinding;
use crate::natives::visual::LayerInst;
use crate::script::{ScriptOptions, ScriptScope};
use crate::storage::strip_file_media;
use crate::{CompatCtx, CompatError};

use super::record::{RecordOp, decode_record, encode_record, replay_record};

// ---------------------------------------------------------------------------
// Affine matrix
// ---------------------------------------------------------------------------

/// A GDI+ affine matrix in the `(m11, m12, m21, m22, dx, dy)` order, mapping
/// `(x, y)` to `(m11*x + m21*y + dx, m12*x + m22*y + dy)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Mat {
    pub(super) m11: f64,
    pub(super) m12: f64,
    pub(super) m21: f64,
    pub(super) m22: f64,
    pub(super) dx: f64,
    pub(super) dy: f64,
}

impl Default for Mat {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl Mat {
    pub(super) const IDENTITY: Self = Self {
        m11: 1.0,
        m12: 0.0,
        m21: 0.0,
        m22: 1.0,
        dx: 0.0,
        dy: 0.0,
    };

    pub(super) fn apply(self, p: (f64, f64)) -> (f64, f64) {
        (
            self.m11 * p.0 + self.m21 * p.1 + self.dx,
            self.m12 * p.0 + self.m22 * p.1 + self.dy,
        )
    }

    /// `self * other` — apply `self` first, then `other` (GDI+ `Append`).
    pub(super) fn mul(self, other: &Mat) -> Mat {
        Mat {
            m11: self.m11 * other.m11 + self.m21 * other.m12,
            m12: self.m12 * other.m11 + self.m22 * other.m12,
            m21: self.m11 * other.m21 + self.m21 * other.m22,
            m22: self.m12 * other.m21 + self.m22 * other.m22,
            dx: self.m11 * other.dx + self.m21 * other.dy + self.dx,
            dy: self.m12 * other.dx + self.m22 * other.dy + self.dy,
        }
    }

    pub(super) fn translate(dx: f64, dy: f64) -> Self {
        Mat {
            dx,
            dy,
            ..Self::IDENTITY
        }
    }

    pub(super) fn rotate(degrees: f64) -> Self {
        let r = degrees.to_radians();
        let (s, c) = r.sin_cos();
        Mat {
            m11: c,
            m12: s,
            m21: -s,
            m22: c,
            dx: 0.0,
            dy: 0.0,
        }
    }

    pub(super) fn scale(sx: f64, sy: f64) -> Self {
        Mat {
            m11: sx,
            m22: sy,
            ..Self::IDENTITY
        }
    }

    /// Average basis-vector length, used to scale pen widths.
    pub(super) fn scale_factor(self) -> f64 {
        let a = (self.m11 * self.m11 + self.m12 * self.m12).sqrt();
        let b = (self.m21 * self.m21 + self.m22 * self.m22).sqrt();
        ((a + b) / 2.0).max(0.0001)
    }

    /// Whether the transform is an (integer) translation with unit scale.
    fn is_integer_translation(self) -> Option<(i32, i32)> {
        let unit = (self.m11 - 1.0).abs() < 1e-9
            && self.m12.abs() < 1e-9
            && self.m21.abs() < 1e-9
            && (self.m22 - 1.0).abs() < 1e-9;
        if !unit {
            return None;
        }
        let dx = self.dx.round();
        let dy = self.dy.round();
        if (self.dx - dx).abs() < 1e-6 && (self.dy - dy).abs() < 1e-6 {
            Some((dx as i32, dy as i32))
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Per-layer draw state
// ---------------------------------------------------------------------------

/// One layer's `LayerExDraw` state (the reference attached instance).
#[derive(Clone)]
pub(super) struct LayerDraw {
    pub(super) transform: Mat,
    pub(super) view_transform: Mat,
    pub(super) smoothing: i32,
    pub(super) text_hint: i32,
    pub(super) update_when_draw: bool,
    pub(super) recording: Option<Vec<RecordOp>>,
}

impl Default for LayerDraw {
    fn default() -> Self {
        Self {
            transform: Mat::IDENTITY,
            view_transform: Mat::IDENTITY,
            smoothing: 4,
            text_hint: 4,
            update_when_draw: true,
            recording: None,
        }
    }
}

impl LayerDraw {
    fn calc_transform(&self) -> Mat {
        self.transform.mul(&self.view_transform)
    }
}

/// Per-layer drawing state, keyed by layer id.
#[derive(Default)]
pub(super) struct DrawState {
    pub(super) layers: Map<u32, LayerDraw>,
}

fn draw_state(ctx: &CompatCtx) -> std::cell::RefMut<'_, DrawState> {
    // SAFETY: `ctx` was resolved from the installed binding.
    unsafe { ctx.services() }.state::<DrawState>()
}

// ---------------------------------------------------------------------------
// Member marshalling
// ---------------------------------------------------------------------------

/// The scene id of the receiving layer.
fn layer_id(payload: &LayerInst) -> Result<u32, ObjectError> {
    payload
        .scene_id()
        .ok_or_else(|| engine_error("this layer is not constructed"))
}

/// The bound engine and its dispatch context, or the failure a member raises.
fn context(engine: *mut c_void, member: &str) -> Result<(EngineBinding, CompatCtx), ObjectError> {
    bound(engine).map_err(|error| engine_error(format!("{member}: {error}")))
}

/// A non-negative index argument.
fn index(value: &Variant) -> Option<usize> {
    match value {
        Variant::Integer(number) if *number >= 0 => usize::try_from(*number).ok(),
        Variant::Real(number) if *number >= 0.0 => usize::try_from(*number as i64).ok(),
        _ => None,
    }
}

/// Read one number off a script object.
fn number_member(object: &dyn Dispatch, name: &str, what: &str) -> Result<f64, ObjectError> {
    match object.prop_get(&TjsString::from(name), MemberFlags::NONE, Some(object)) {
        Ok(Variant::Integer(number)) => Ok(number as f64),
        Ok(Variant::Real(number)) => Ok(number),
        Ok(Variant::String(number)) => number
            .to_string()
            .parse()
            .map_err(|_| engine_error(format!("{what}: the member {name} is not numeric"))),
        Ok(_) => Err(engine_error(format!(
            "{what}: the member {name} is not numeric"
        ))),
        Err(error) => Err(engine_error(format!(
            "{what}: cannot read the member {name}: {error}"
        ))),
    }
}

/// Whether a script object carries an index-ordered list of at least `least`
/// entries (a TJS array).
fn is_array_of(object: &dyn Dispatch, least: i64) -> bool {
    matches!(
        object.prop_get(
            &TjsString::from("count"),
            MemberFlags::NONE,
            Some(object)
        ),
        Ok(Variant::Integer(count)) if count >= least
    )
}

/// Read one point: either an index-ordered pair or an `x`/`y` pair.
fn point_object(object: &dyn Dispatch, what: &str) -> Result<(f64, f64), ObjectError> {
    if is_array_of(object, 2) {
        return Ok((
            number_member(object, "0", what)?,
            number_member(object, "1", what)?,
        ));
    }
    let not_a_point = |_: ObjectError| engine_error(format!("{what}: the object is not a point"));
    Ok((
        number_member(object, "x", what).map_err(not_a_point)?,
        number_member(object, "y", what).map_err(not_a_point)?,
    ))
}

/// Read one rectangle: either an index-ordered list of four edges or an
/// `x`/`y`/`width`/`height` object.
fn rect_object(object: &dyn Dispatch, what: &str) -> Result<(f64, f64, f64, f64), ObjectError> {
    if is_array_of(object, 4) {
        return Ok((
            number_member(object, "0", what)?,
            number_member(object, "1", what)?,
            number_member(object, "2", what)?,
            number_member(object, "3", what)?,
        ));
    }
    let not_a_rectangle =
        |_: ObjectError| engine_error(format!("{what}: the object is not a rectangle"));
    Ok((
        number_member(object, "x", what).map_err(not_a_rectangle)?,
        number_member(object, "y", what).map_err(not_a_rectangle)?,
        number_member(object, "width", what).map_err(not_a_rectangle)?,
        number_member(object, "height", what).map_err(not_a_rectangle)?,
    ))
}

/// The entries of an index-ordered argument.
fn array_entries(value: &Variant, what: &str) -> Result<(Rc<dyn Dispatch>, usize), ObjectError> {
    let object = Rc::clone(object_of(value, what)?);
    let count = match object.prop_get(&TjsString::from("count"), MemberFlags::NONE, Some(&*object))
    {
        Ok(Variant::Integer(count)) if count >= 0 => usize::try_from(count)
            .map_err(|_| engine_error(format!("{what}: the array is too long")))?,
        Ok(Variant::Real(count)) if count >= 0.0 => usize::try_from(count as i64)
            .map_err(|_| engine_error(format!("{what}: the array is too long")))?,
        Ok(_) => {
            return Err(engine_error(format!(
                "{what}: the argument is not an array"
            )));
        }
        Err(error) => {
            return Err(engine_error(format!(
                "{what}: the argument is not an array: {error}"
            )));
        }
    };
    Ok((object, count))
}

/// An array argument as a list of points.
fn read_points(value: &Variant, what: &str) -> Result<Vec<(f64, f64)>, ObjectError> {
    let (object, count) = array_entries(value, what)?;
    let mut points = Vec::with_capacity(count.min(1 << 16));
    for index in 0..count {
        let entry = object
            .prop_get(
                &TjsString::from(index.to_string()),
                MemberFlags::NONE,
                Some(&*object),
            )
            .map_err(|error| {
                engine_error(format!("{what}: cannot read the entry {index}: {error}"))
            })?;
        let entry = object_of(&entry, what)?;
        points.push(point_object(entry.as_ref(), what)?);
    }
    Ok(points)
}

/// An array argument as a list of rectangles.
fn read_rects(value: &Variant, what: &str) -> Result<Vec<(f64, f64, f64, f64)>, ObjectError> {
    let (object, count) = array_entries(value, what)?;
    let mut rects = Vec::with_capacity(count.min(1 << 16));
    for index in 0..count {
        let entry = object
            .prop_get(
                &TjsString::from(index.to_string()),
                MemberFlags::NONE,
                Some(&*object),
            )
            .map_err(|error| {
                engine_error(format!("{what}: cannot read the entry {index}: {error}"))
            })?;
        let entry = object_of(&entry, what)?;
        rects.push(rect_object(entry.as_ref(), what)?);
    }
    Ok(rects)
}

/// Drop the per-layer drawing state of `id`.
///
/// The transform and the recorded operation list belong to the layer and must
/// not outlive it.
pub(crate) fn forget_layer(ctx: &CompatCtx, id: u32) {
    draw_state(ctx).layers.remove(&id);
}

// ---------------------------------------------------------------------------
// Geometry helpers
// ---------------------------------------------------------------------------

/// Axis-aligned rectangle in floating-point coordinates.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct RectF64 {
    pub(super) x: f64,
    pub(super) y: f64,
    pub(super) w: f64,
    pub(super) h: f64,
}

impl RectF64 {
    fn from_points(points: &[(f64, f64)]) -> Option<Self> {
        if points.is_empty() {
            return None;
        }
        let (mut min_x, mut min_y) = (f64::INFINITY, f64::INFINITY);
        let (mut max_x, mut max_y) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
        for &(x, y) in points {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
        Some(Self {
            x: min_x,
            y: min_y,
            w: max_x - min_x,
            h: max_y - min_y,
        })
    }

    fn union(&mut self, other: &Self) {
        let min_x = self.x.min(other.x);
        let min_y = self.y.min(other.y);
        let max_x = (self.x + self.w).max(other.x + other.w);
        let max_y = (self.y + self.h).max(other.y + other.h);
        self.x = min_x;
        self.y = min_y;
        self.w = max_x - min_x;
        self.h = max_y - min_y;
    }

    fn transformed(&self, ctm: Mat) -> Self {
        let corners = [
            ctm.apply((self.x, self.y)),
            ctm.apply((self.x + self.w, self.y)),
            ctm.apply((self.x, self.y + self.h)),
            ctm.apply((self.x + self.w, self.y + self.h)),
        ];
        RectF64::from_points(&corners).unwrap_or_default()
    }
}

fn transform_points(points: &[(f64, f64)], ctm: Mat) -> Vec<(f64, f64)> {
    points.iter().map(|&p| ctm.apply(p)).collect()
}

// ---------------------------------------------------------------------------
// CPU paint rasterization (clipped)
// ---------------------------------------------------------------------------

/// 4×4 supersample grid per axis (matches `engine_api::raster`).
const AA: i32 = 4;

/// Dilate an 8-bit coverage mask by `radius` pixels (a cheap outline for
/// `drawPathString`'s pens).
fn dilate_coverage(coverage: &[u8], width: u32, height: u32, radius: i32) -> Vec<u8> {
    if radius <= 0 {
        return coverage.to_vec();
    }
    let mut out = vec![0u8; coverage.len()];
    let radius_sq = radius * radius;
    for y in 0..height as i32 {
        for x in 0..width as i32 {
            let mut hit = false;
            'search: for dy in -radius..=radius {
                for dx in -radius..=radius {
                    if dx * dx + dy * dy > radius_sq {
                        continue;
                    }
                    let nx = x + dx;
                    let ny = y + dy;
                    if nx < 0 || ny < 0 || nx >= width as i32 || ny >= height as i32 {
                        continue;
                    }
                    if coverage[ny as usize * width as usize + nx as usize] > 0 {
                        hit = true;
                        break 'search;
                    }
                }
            }
            if hit {
                out[y as usize * width as usize + x as usize] = 255;
            }
        }
    }
    out
}

fn point_in_figures(x: f64, y: f64, figures: &[Vec<(f64, f64)>]) -> bool {
    let mut inside = false;
    for pts in figures {
        let n = pts.len();
        if n < 3 {
            continue;
        }
        let mut j = n - 1;
        for i in 0..n {
            let (xi, yi) = pts[i];
            let (xj, yj) = pts[j];
            if (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
                inside = !inside;
            }
            j = i;
        }
    }
    inside
}

/// Fill the transformed figures with `paint`, clipped to `clip`.
pub(super) fn fill_figures(
    bitmap: &mut BitmapState,
    figures: &[Vec<(f64, f64)>],
    paint: &Paint,
    clip: RectI,
) {
    let mut all = Vec::new();
    for figure in figures {
        all.extend_from_slice(figure);
    }
    let Some(bounds) = RectF64::from_points(&all) else {
        return;
    };
    let max_px = bitmap.width.saturating_sub(1).min(i32::MAX as u32) as i32;
    let max_py = bitmap.height.saturating_sub(1).min(i32::MAX as u32) as i32;
    let x0 = (bounds.x.floor() as i32).max(clip.0).max(0);
    let y0 = (bounds.y.floor() as i32).max(clip.1).max(0);
    let x1 = ((bounds.x + bounds.w).ceil() as i32)
        .min(clip.2)
        .min(max_px);
    let y1 = ((bounds.y + bounds.h).ceil() as i32)
        .min(clip.3)
        .min(max_py);
    if x0 > x1 || y0 > y1 {
        return;
    }
    let samples = (AA * AA) as u32;
    for py in y0..=y1 {
        for px in x0..=x1 {
            let mut hits = 0u32;
            for sy in 0..AA {
                for sx in 0..AA {
                    let x = px as f64 + (sx as f64 + 0.5) / AA as f64;
                    let y = py as f64 + (sy as f64 + 0.5) / AA as f64;
                    if point_in_figures(x, y, figures) {
                        hits += 1;
                    }
                }
            }
            if hits == 0 {
                continue;
            }
            let coverage = ((hits * 255) / samples) as u8;
            let color = paint_color_at(paint, px as f64 + 0.5, py as f64 + 0.5);
            blend_pixel(bitmap, px, py, color, coverage, 255);
        }
    }
}

fn dist_point_segment(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let (vx, vy) = (b.0 - a.0, b.1 - a.1);
    let (wx, wy) = (p.0 - a.0, p.1 - a.1);
    let len2 = vx * vx + vy * vy;
    let t = if len2 <= f64::EPSILON {
        0.0
    } else {
        ((wx * vx + wy * vy) / len2).clamp(0.0, 1.0)
    };
    let dx = p.0 - (a.0 + t * vx);
    let dy = p.1 - (a.1 + t * vy);
    (dx * dx + dy * dy).sqrt()
}

/// Stroke a transformed polyline with `paint`, clipped to `clip`.
pub(super) fn stroke_polyline_paint(
    bitmap: &mut BitmapState,
    points: &[(f64, f64)],
    closed: bool,
    paint: &Paint,
    width: f64,
    clip: RectI,
) {
    if points.len() < 2 {
        return;
    }
    let half = width.max(1.0) / 2.0;
    let max_px = bitmap.width.saturating_sub(1).min(i32::MAX as u32) as i32;
    let max_py = bitmap.height.saturating_sub(1).min(i32::MAX as u32) as i32;
    let mut segment = |a: (f64, f64), b: (f64, f64)| {
        let x0 = ((a.0.min(b.0) - half - 1.0).floor() as i32)
            .max(clip.0)
            .max(0);
        let y0 = ((a.1.min(b.1) - half - 1.0).floor() as i32)
            .max(clip.1)
            .max(0);
        let x1 = ((a.0.max(b.0) + half + 1.0).ceil() as i32)
            .min(clip.2)
            .min(max_px);
        let y1 = ((a.1.max(b.1) + half + 1.0).ceil() as i32)
            .min(clip.3)
            .min(max_py);
        if x0 > x1 || y0 > y1 {
            return;
        }
        for py in y0..=y1 {
            for px in x0..=x1 {
                let d = dist_point_segment((px as f64 + 0.5, py as f64 + 0.5), a, b);
                let coverage = ((half + 0.5 - d).clamp(0.0, 1.0) * 255.0) as u8;
                if coverage > 0 {
                    let color = paint_color_at(paint, px as f64 + 0.5, py as f64 + 0.5);
                    blend_pixel(bitmap, px, py, color, coverage, 255);
                }
            }
        }
    };
    for i in 0..points.len() - 1 {
        segment(points[i], points[i + 1]);
    }
    if closed && points.len() >= 3 {
        segment(points[points.len() - 1], points[0]);
    }
}

// ---------------------------------------------------------------------------
// Path rendering
// ---------------------------------------------------------------------------

/// Render `path` with `app`'s ordered draw list under `ctm`, returning the
/// transformed update rectangle.
pub(super) fn render_path(
    bitmap: &mut BitmapState,
    path: &PathData,
    app: &AppearanceData,
    ctm: Mat,
    clip: RectI,
) -> Option<RectF64> {
    if path.figures.is_empty() {
        return None;
    }
    let mut update: Option<RectF64> = None;
    for info in &app.infos {
        let local = Mat::translate(info.ox, info.oy);
        let m = local.mul(&ctm);
        if info.is_pen {
            for figure in &path.figures {
                let points = transform_points(&figure.points, m);
                stroke_polyline_paint(
                    bitmap,
                    &points,
                    figure.closed,
                    &info.paint,
                    info.width * m.scale_factor(),
                    clip,
                );
                if let Some(bounds) = RectF64::from_points(&points) {
                    match &mut update {
                        Some(acc) => acc.union(&bounds),
                        None => update = Some(bounds),
                    }
                }
            }
        } else {
            let figures: Vec<Vec<(f64, f64)>> = path
                .figures
                .iter()
                .map(|figure| transform_points(&figure.points, m))
                .collect();
            fill_figures(bitmap, &figures, &info.paint, clip);
            let all: Vec<(f64, f64)> = figures.into_iter().flatten().collect();
            if let Some(bounds) = RectF64::from_points(&all) {
                match &mut update {
                    Some(acc) => acc.union(&bounds),
                    None => update = Some(bounds),
                }
            }
        }
    }
    update
}

/// Blit `src` so that its top-left lands at `origin`, transformed by `ctm`.
pub(super) fn blit_with_transform(
    bitmap: &mut BitmapState,
    src: &BitmapState,
    src_rect: RectI,
    origin: (f64, f64),
    ctm: Mat,
    clip: RectI,
) {
    let sw = src_rect.2 - src_rect.0;
    let sh = src_rect.3 - src_rect.1;
    if sw <= 0 || sh <= 0 {
        return;
    }
    if let Some((dx, dy)) = ctm.is_integer_translation() {
        layer_ops::blit_over(
            bitmap,
            dx + origin.0.round() as i32,
            dy + origin.1.round() as i32,
            layer_ops::BlitSource {
                bitmap: src,
                rect: src_rect,
            },
            clip,
            layer_ops::BlitOptions {
                opa: 255,
                ..Default::default()
            },
        );
        return;
    }
    let p0 = ctm.apply(origin);
    let p1 = ctm.apply((origin.0 + sw as f64, origin.1));
    let p2 = ctm.apply((origin.0, origin.1 + sh as f64));
    layer_ops::affine_blit_clipped(
        bitmap,
        layer_ops::AffineBlit {
            corners: [p0, p1, p2],
            stretch_type: 0,
            clear: false,
            clear_color: [0, 0, 0, 0],
        },
        layer_ops::BlitSource {
            bitmap: src,
            rect: src_rect,
        },
        layer_ops::BlitOptions {
            opa: 255,
            // The GDI+ drawing path composites the drawn image over the
            // destination with a source-over.
            source_over: true,
            ..Default::default()
        },
        clip,
    );
}

/// A source bitmap and the three destination corners it maps to.
#[derive(Clone, Copy)]
pub(super) struct ImagePlacement<'a> {
    pub(super) source: layer_ops::BlitSource<'a>,
    pub(super) corners: [(f64, f64); 3],
}

/// Blit `source` so its rectangle maps to `corners` (top-left, top-right,
/// bottom-left), transformed by `ctm`.
pub(super) fn blit_parallelogram(
    bitmap: &mut BitmapState,
    placement: ImagePlacement<'_>,
    ctm: Mat,
    clip: RectI,
) {
    let layer_ops::BlitSource {
        bitmap: src,
        rect: src_rect,
    } = placement.source;
    let [p0, p1, p2] = placement.corners;
    let p0 = ctm.apply(p0);
    let p1 = ctm.apply(p1);
    let p2 = ctm.apply(p2);
    let sw = (src_rect.2 - src_rect.0) as f64;
    let sh = (src_rect.3 - src_rect.1) as f64;
    let axis_aligned =
        (p1.1 - p0.1).abs() < 1e-6 && (p2.0 - p0.0).abs() < 1e-6 && p1.0 >= p0.0 && p2.1 >= p0.1;
    if axis_aligned {
        let dw = p1.0 - p0.0;
        let dh = p2.1 - p0.1;
        let dx = p0.0.round() as i32;
        let dy = p0.1.round() as i32;
        if (dw - sw).abs() < 1e-6
            && (dh - sh).abs() < 1e-6
            && (p0.0 - dx as f64).abs() < 1e-6
            && (p0.1 - dy as f64).abs() < 1e-6
        {
            layer_ops::blit_over(
                bitmap,
                dx,
                dy,
                layer_ops::BlitSource {
                    bitmap: src,
                    rect: src_rect,
                },
                clip,
                layer_ops::BlitOptions {
                    opa: 255,
                    ..Default::default()
                },
            );
            return;
        }
    }
    layer_ops::affine_blit_clipped(
        bitmap,
        layer_ops::AffineBlit {
            corners: [p0, p1, p2],
            stretch_type: 0,
            clear: false,
            clear_color: [0, 0, 0, 0],
        },
        layer_ops::BlitSource {
            bitmap: src,
            rect: src_rect,
        },
        layer_ops::BlitOptions {
            opa: 255,
            // The GDI+ drawing path composites the drawn image over the
            // destination with a source-over.
            source_over: true,
            ..Default::default()
        },
        clip,
    );
}

// ---------------------------------------------------------------------------
// Layer dispatch helpers
// ---------------------------------------------------------------------------

/// Check that a bitmap holds the pixels its declared size names.
///
/// A bitmap's pixel buffer is `width * height * 4` bytes long. A bitmap whose
/// buffer disagrees with its size cannot be read or blitted, so every path
/// that touches the pixels of a resolved bitmap checks it first.
///
/// # Errors
///
/// Returns an error naming `operation` and the bitmap when the declared size
/// is not representable or the pixel buffer holds a different number of bytes.
fn check_pixels(bitmap: &BitmapState, operation: &str) -> Result<(), String> {
    let expected = usize::try_from(bitmap.width)
        .ok()
        .zip(usize::try_from(bitmap.height).ok())
        .and_then(|(width, height)| width.checked_mul(height))
        .and_then(|pixels| pixels.checked_mul(4));
    let Some(expected) = expected else {
        let error = format!(
            "{operation}: the bitmap {} size {}x{} is not representable",
            bitmap.id, bitmap.width, bitmap.height
        );
        log::error!("{error}");
        return Err(error);
    };
    if bitmap.rgba.len() != expected {
        let error = format!(
            "{operation}: the bitmap {} holds {} bytes, {expected} expected for {}x{}",
            bitmap.id,
            bitmap.rgba.len(),
            bitmap.width,
            bitmap.height
        );
        log::error!("{error}");
        return Err(error);
    }
    Ok(())
}

/// Resolve the receiving layer's draw state, then run `f` with the layer
/// bitmap, the state, the clip rectangle and the combined transform.
fn with_layer<R>(
    engine: *mut c_void,
    layer_id: u32,
    method: &str,
    min_size: (u32, u32),
    f: impl FnOnce(&mut BitmapState, &mut LayerDraw, RectI, Mat) -> Result<R, String>,
) -> Result<R, ObjectError> {
    let (_resolved, ctx) = context(engine, method)?;
    // SAFETY: `ctx` is only created for a bound, live engine, so its service pointer is valid for `with_layer`.
    let services = unsafe { ctx.services() };
    let mut state = services.state::<DrawState>();
    let layer_draw = state.layers.entry(layer_id).or_default();
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    if scene.layer(layer_id).is_none() {
        return Err(engine_error(format!(
            "{method}: the layer no longer exists"
        )));
    }
    if scene.layer(layer_id).and_then(|l| l.bitmap).is_none() {
        ensure_layer_image(scene, layer_id, min_size.0.max(1), min_size.1.max(1));
    }
    let bitmap_id = scene
        .layer(layer_id)
        .and_then(|l| l.bitmap)
        .ok_or_else(|| engine_error(format!("{method}: the layer has no main image")))?;
    // The image may still be decoding: the pixels are not there yet, and
    // every path that reads or writes them waits for the decode.
    scene.resolve_bitmap(bitmap_id);
    let clip = layer_clip(scene, layer_id);
    let ctm = layer_draw.calc_transform();
    let update = layer_draw.update_when_draw;
    let result = match scene.bitmap_mut(bitmap_id) {
        Some(bitmap) => match check_pixels(bitmap, method) {
            Ok(()) => f(bitmap, layer_draw, clip, ctm),
            Err(error) => Err(error),
        },
        None => Err(format!("{method}: the bitmap no longer exists")),
    };
    if update {
        mark_layer_paint(scene, layer_id);
    }
    result.map_err(engine_error)
}

/// Build the `RectF` a draw answers with.
fn rectf_result(engine: *mut c_void, member: &str, rect: RectF64) -> Result<Variant, ObjectError> {
    let (resolved, _ctx) = context(engine, member)?;
    let host = resolved.engine();
    let object = new_rectf(host, rect.x, rect.y, rect.w, rect.h)
        .map_err(|error| engine_error(format!("{member}: {error}")))?;
    object_result(host, object)
}

/// The layer-ex class an argument must be an instance of.
enum LayerExClass {
    Appearance,
    Image,
    Path,
}

/// The one instance lookup used by every draw path.
///
/// The classes are Rust-owned, so their objects carry their state in a payload
/// cell rather than in a compiled-VM native instance. The class itself resolves
/// the argument's object identity to that payload.
fn seam_instance(
    engine: *mut c_void,
    value: &Variant,
    kind: LayerExClass,
    what: &str,
) -> Result<Rc<dyn NativeObject>, ObjectError> {
    let object = object_of(value, what)?;
    let (_resolved, ctx) = context(engine, what)?;
    let class = {
        let classes = super::appearance::layer_ex_classes(&ctx);
        let weak = match kind {
            LayerExClass::Appearance => &classes.appearance,
            LayerExClass::Image => &classes.image,
            LayerExClass::Path => &classes.path,
        };
        weak.as_ref()
            .and_then(|weak| weak.upgrade())
            .ok_or_else(|| {
                engine_error(format!(
                    "{what}: the {} class is not registered",
                    kind.name()
                ))
            })?
    };
    if let Some(instance) = class.instance_for_lookup(Some(object.as_ref())) {
        return Ok(instance);
    }
    // A compiled-VM proxy keeps the class-named member on the Rust receiver it
    // mirrors; that member carries the receiver the class indexed.
    if let Ok(Variant::Object(constructor)) = object.prop_get(
        &TjsString::from(class.name()),
        MemberFlags::NONE,
        Some(object.as_ref()),
    ) && let Some(receiver) = constructor.objthis()
        && let Some(instance) = class.instance_for_lookup(Some(receiver.as_ref()))
    {
        return Ok(instance);
    }
    Err(engine_error(format!(
        "{what}: the argument is not of the {} type",
        kind.name()
    )))
}

impl LayerExClass {
    /// The script-visible class name.
    fn name(&self) -> &'static str {
        match self {
            Self::Appearance => "Appearance",
            Self::Image => "Image",
            Self::Path => "Path",
        }
    }
}

/// The payload cell a seam instance carries.
fn seam_payload<'a, P: 'static>(
    instance: &'a dyn NativeObject,
    what: &str,
) -> Result<&'a RefCell<P>, ObjectError> {
    instance
        .payload()
        .downcast_ref::<RefCell<P>>()
        .ok_or_else(|| engine_error(format!("{what}: the argument has the wrong payload type")))
}

/// Read an `Appearance` argument's draw list.
fn appearance_data(
    engine: *mut c_void,
    value: &Variant,
    what: &str,
) -> Result<AppearanceData, ObjectError> {
    let instance = seam_instance(engine, value, LayerExClass::Appearance, what)?;
    let cell = seam_payload::<AppearanceInst>(instance.as_ref(), what)?;
    Ok(cell.borrow().data.clone())
}

/// Read a `Path` argument's figures.
fn path_data(engine: *mut c_void, value: &Variant, what: &str) -> Result<PathData, ObjectError> {
    let instance = seam_instance(engine, value, LayerExClass::Path, what)?;
    let cell = seam_payload::<PathInst>(instance.as_ref(), what)?;
    Ok(cell.borrow().data.clone())
}

fn path_size(path: &PathData) -> (u32, u32) {
    let mut max_x: f64 = 1.0;
    let mut max_y: f64 = 1.0;
    for figure in &path.figures {
        for &(x, y) in &figure.points {
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }
    (max_x.ceil() as u32, max_y.ceil() as u32)
}

/// Finish a `draw*` call: rasterize `path` with `app`, record it, and return
/// the update `RectF`.
fn finish_path(
    engine: *mut c_void,
    layer_id: u32,
    method: &str,
    app: &AppearanceData,
    path: PathData,
) -> Result<Variant, ObjectError> {
    let size = path_size(&path);
    let update = with_layer(
        engine,
        layer_id,
        method,
        size,
        |bitmap, layer_draw, clip, ctm| {
            let update = render_path(bitmap, &path, app, ctm, clip).unwrap_or_default();
            if let Some(record) = layer_draw.recording.as_mut() {
                record.push(RecordOp::Path {
                    path: path.clone(),
                    app: app.clone(),
                });
            }
            Ok(update)
        },
    )?;
    rectf_result(engine, method, update)
}

/// The matrix an argument names: either six numbers in index order or the six
/// named members.
fn read_matrix(value: &Variant, what: &str) -> Result<Mat, ObjectError> {
    let object = object_of(value, what)?;
    let number = |name: &str| -> Result<f64, ObjectError> {
        match object.prop_get(
            &TjsString::from(name),
            MemberFlags::NONE,
            Some(object.as_ref()),
        ) {
            Ok(Variant::Integer(number)) => Ok(number as f64),
            Ok(Variant::Real(number)) => Ok(number),
            Ok(_) => Err(engine_error(format!(
                "{what}: the matrix member {name} is not numeric"
            ))),
            Err(error) => Err(engine_error(format!(
                "{what}: the matrix member {name}: {error}"
            ))),
        }
    };
    if is_array_of(object.as_ref(), 6) {
        let mut values = [0.0f64; 6];
        for (index, slot) in values.iter_mut().enumerate() {
            *slot = number(&index.to_string())?;
        }
        return Ok(Mat {
            m11: values[0],
            m12: values[1],
            m21: values[2],
            m22: values[3],
            dx: values[4],
            dy: values[5],
        });
    }
    Ok(Mat {
        m11: number("m11")?,
        m12: number("m12")?,
        m21: number("m21")?,
        m22: number("m22")?,
        dx: number("dx")?,
        dy: number("dy")?,
    })
}

// ---------------------------------------------------------------------------
// Simple shape draw methods
// ---------------------------------------------------------------------------

macro_rules! path_draw_method {
    ($name:ident, $method:literal, $build:expr) => {
        /// Draw one figure with the argument's appearance.
        fn $name(
            engine: *mut c_void,
            arguments: &[Variant],
            layer_id: u32,
        ) -> Result<Variant, ObjectError> {
            let Some(app_value) = arguments.first() else {
                return Err(engine_error(concat!(
                    $method,
                    ": an Appearance is required"
                )));
            };
            let app = appearance_data(engine, app_value, $method)?;
            let build: fn(*mut c_void, &[Variant]) -> Result<PathData, ObjectError> = $build;
            let path = build(engine, arguments)?;
            finish_path(engine, layer_id, $method, &app, path)
        }
    };
}

fn figure(points: Vec<(f64, f64)>, closed: bool) -> PathData {
    let mut data = PathData::default();
    if points.len() >= 2 {
        data.figures.push(super::path::Figure { points, closed });
    }
    data
}

path_draw_method!(draw_arc, "Layer.drawArc", |_engine, a| {
    if a.len() < 7 {
        return Err(engine_error("Layer.drawArc requires 7 arguments"));
    }
    let points = raster::flatten_arc(
        loose_real(&a[1]),
        loose_real(&a[2]),
        loose_real(&a[3]),
        loose_real(&a[4]),
        loose_real(&a[5]),
        loose_real(&a[6]),
    );
    Ok(figure(points, false))
});

path_draw_method!(draw_pie, "Layer.drawPie", |_engine, a| {
    if a.len() < 7 {
        return Err(engine_error("Layer.drawPie requires 7 arguments"));
    }
    let (x, y, w, h) = (
        loose_real(&a[1]),
        loose_real(&a[2]),
        loose_real(&a[3]),
        loose_real(&a[4]),
    );
    let mut points = raster::flatten_arc(x, y, w, h, loose_real(&a[5]), loose_real(&a[6]));
    let center = (x + w / 2.0, y + h / 2.0);
    points.push(center);
    points.push(center);
    Ok(figure(points, true))
});

path_draw_method!(draw_bezier, "Layer.drawBezier", |_engine, a| {
    if a.len() < 9 {
        return Err(engine_error("Layer.drawBezier requires 9 arguments"));
    }
    let p0 = (loose_real(&a[1]), loose_real(&a[2]));
    let c1 = (loose_real(&a[3]), loose_real(&a[4]));
    let c2 = (loose_real(&a[5]), loose_real(&a[6]));
    let p3 = (loose_real(&a[7]), loose_real(&a[8]));
    Ok(figure(raster::flatten_cubic(p0, c1, c2, p3, 24), false))
});

path_draw_method!(draw_beziers, "Layer.drawBeziers", |_engine, a| {
    let Some(value) = a.get(1) else {
        return Err(engine_error("Layer.drawBeziers requires a point array"));
    };
    let points = read_points(value, "Layer.drawBeziers")?;
    Ok(figure(super::path::beziers(&points), false))
});

path_draw_method!(draw_lines, "Layer.drawLines", |_engine, a| {
    let Some(value) = a.get(1) else {
        return Err(engine_error("Layer.drawLines requires a point array"));
    };
    let points = read_points(value, "Layer.drawLines")?;
    Ok(figure(points, false))
});

path_draw_method!(draw_polygon, "Layer.drawPolygon", |_engine, a| {
    let Some(value) = a.get(1) else {
        return Err(engine_error("Layer.drawPolygon requires a point array"));
    };
    let points = read_points(value, "Layer.drawPolygon")?;
    Ok(figure(points, true))
});

path_draw_method!(draw_ellipse, "Layer.drawEllipse", |_engine, a| {
    if a.len() < 5 {
        return Err(engine_error("Layer.drawEllipse requires 5 arguments"));
    }
    let points = raster::flatten_arc(
        loose_real(&a[1]),
        loose_real(&a[2]),
        loose_real(&a[3]),
        loose_real(&a[4]),
        0.0,
        360.0,
    );
    Ok(figure(points, true))
});

path_draw_method!(draw_line, "Layer.drawLine", |_engine, a| {
    if a.len() < 5 {
        return Err(engine_error("Layer.drawLine requires 5 arguments"));
    }
    Ok(figure(
        vec![
            (loose_real(&a[1]), loose_real(&a[2])),
            (loose_real(&a[3]), loose_real(&a[4])),
        ],
        false,
    ))
});

path_draw_method!(draw_rectangle, "Layer.drawRectangle", |_engine, a| {
    if a.len() < 5 {
        return Err(engine_error("Layer.drawRectangle requires 5 arguments"));
    }
    let (x, y, w, h) = (
        loose_real(&a[1]),
        loose_real(&a[2]),
        loose_real(&a[3]),
        loose_real(&a[4]),
    );
    Ok(figure(
        vec![(x, y), (x + w, y), (x + w, y + h), (x, y + h)],
        true,
    ))
});

path_draw_method!(draw_rectangles, "Layer.drawRectangles", |_engine, a| {
    let Some(value) = a.get(1) else {
        return Err(engine_error(
            "Layer.drawRectangles requires a rectangle array",
        ));
    };
    let rects = read_rects(value, "Layer.drawRectangles")?;
    let mut data = PathData::default();
    for (x, y, w, h) in rects {
        data.figures.push(super::path::Figure {
            points: vec![(x, y), (x + w, y), (x + w, y + h), (x, y + h)],
            closed: true,
        });
    }
    Ok(data)
});

fn curve_data(points: &[(f64, f64)], closed: bool, tension: f64) -> PathData {
    let curve = super::path::cardinal_spline(points, closed, tension, 0, 0);
    figure(curve, closed)
}

path_draw_method!(draw_curve, "Layer.drawCurve", |_engine, a| {
    let points = read_points(
        a.get(1)
            .ok_or_else(|| engine_error("Layer.drawCurve requires points"))?,
        "Layer.drawCurve",
    )?;
    Ok(curve_data(&points, false, 0.5))
});

path_draw_method!(draw_curve2, "Layer.drawCurve2", |_engine, a| {
    let points = read_points(
        a.get(1)
            .ok_or_else(|| engine_error("Layer.drawCurve2 requires points"))?,
        "Layer.drawCurve2",
    )?;
    let tension = a.get(2).map(loose_real).unwrap_or(0.5);
    Ok(curve_data(&points, false, tension))
});

path_draw_method!(draw_curve3, "Layer.drawCurve3", |_engine, a| {
    let points = read_points(
        a.get(1)
            .ok_or_else(|| engine_error("Layer.drawCurve3 requires points"))?,
        "Layer.drawCurve3",
    )?;
    let offset = a.get(2).and_then(index).unwrap_or(0);
    let segments = a.get(3).and_then(index).unwrap_or(0);
    let tension = a.get(4).map(loose_real).unwrap_or(0.5);
    let curve = super::path::cardinal_spline(&points, false, tension, offset, segments);
    Ok(figure(curve, false))
});

path_draw_method!(draw_closed_curve, "Layer.drawClosedCurve", |_engine, a| {
    let points = read_points(
        a.get(1)
            .ok_or_else(|| engine_error("Layer.drawClosedCurve requires points"))?,
        "Layer.drawClosedCurve",
    )?;
    Ok(curve_data(&points, true, 0.5))
});

path_draw_method!(
    draw_closed_curve2,
    "Layer.drawClosedCurve2",
    |_engine, a| {
        let points = read_points(
            a.get(1)
                .ok_or_else(|| engine_error("Layer.drawClosedCurve2 requires points"))?,
            "Layer.drawClosedCurve2",
        )?;
        let tension = a.get(2).map(loose_real).unwrap_or(0.5);
        Ok(curve_data(&points, true, tension))
    }
);

/// `drawPath(app, path)`.
fn draw_path(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    if arguments.len() < 2 {
        return Err(engine_error(
            "Layer.drawPath requires an Appearance and a Path",
        ));
    }
    let app = appearance_data(engine, &arguments[0], "Layer.drawPath")?;
    let path = path_data(engine, &arguments[1], "Layer.drawPath")?;
    finish_path(engine, layer_id, "Layer.drawPath", &app, path)
}

// ---------------------------------------------------------------------------
// clear
// ---------------------------------------------------------------------------

/// `clear(color)`.
fn clear(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    let color = argb_to_rgba(arguments.first().map(loose_integer).unwrap_or(0));
    let update = with_layer(
        engine,
        layer_id,
        "Layer.clear",
        (1, 1),
        |bitmap, layer_draw, _clip, _ctm| {
            raster::fill_rect_replace(bitmap, 0, 0, bitmap.width, bitmap.height, color);
            if let Some(record) = layer_draw.recording.as_mut() {
                record.push(RecordOp::Clear(color));
            }
            Ok(RectF64 {
                x: 0.0,
                y: 0.0,
                w: bitmap.width as f64,
                h: bitmap.height as f64,
            })
        },
    )?;
    rectf_result(engine, "Layer.clear", update)
}

// ---------------------------------------------------------------------------
// Image draw methods
// ---------------------------------------------------------------------------

/// Resolve a `Bitmap`, `Layer` or `Image` argument to the pixels the blit
/// reads. `Ok(None)` is an image with nothing to place.
fn image_snapshot(
    engine: *mut c_void,
    value: &Variant,
    what: &str,
) -> Result<Option<BitmapState>, ObjectError> {
    let object = object_of(value, what)?;
    let (resolved, ctx) = context(engine, what)?;
    let host = resolved.engine();
    // An image value carries its own pixels; `None` is an image with no
    // pixels, which has nothing to place.
    let is_image = object
        .is_instance_of(&TjsString::from("Image"), None)
        .map_err(|error| engine_error(format!("{what}: {error}")))?;
    if is_image {
        let instance = seam_instance(engine, value, LayerExClass::Image, what)?;
        let cell = seam_payload::<ImageData>(instance.as_ref(), what)?;
        return cell
            .borrow()
            .blit_snapshot()
            .map_err(|error| engine_error(format!("{what}: {error}")));
    }
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    // A `Layer` argument contributes its main image, a `Bitmap` argument
    // itself.
    let (id, from_layer) = match argument_id(host, object, &["Layer"], what)? {
        Some(id) => (id, true),
        None => match argument_id(host, object, &["Bitmap"], what)? {
            Some(id) => (id, false),
            None => {
                return Err(engine_error(format!(
                    "{what}: the image argument is not a Layer, Bitmap or Image"
                )));
            }
        },
    };
    let bitmap_id = if from_layer {
        scene
            .layer(id)
            .and_then(|layer| layer.bitmap)
            .ok_or_else(|| engine_error(format!("{what}: the source layer has no image")))?
    } else {
        id
    };
    // The image may still be decoding: the pixels are not there yet, and
    // every path that reads or writes them waits for the decode.
    scene.resolve_bitmap(bitmap_id);
    let bitmap = scene.bitmap(bitmap_id).cloned().ok_or_else(|| {
        engine_error(format!(
            "{what}: the source image {bitmap_id} does not exist"
        ))
    })?;
    check_pixels(&bitmap, what).map_err(engine_error)?;
    Ok(Some(bitmap))
}

fn finish_image(
    engine: *mut c_void,
    layer_id: u32,
    method: &str,
    placement: ImagePlacement<'_>,
) -> Result<Variant, ObjectError> {
    let (p0, p1, p2) = placement.corners.into();
    let src = placement.source.bitmap;
    let src_rect = placement.source.rect;
    let update = with_layer(
        engine,
        layer_id,
        method,
        (src_rect.2.max(1) as u32, src_rect.3.max(1) as u32),
        |bitmap, layer_draw, clip, ctm| {
            blit_parallelogram(bitmap, placement, ctm, clip);
            let fourth = (p1.0 + p2.0 - p0.0, p1.1 + p2.1 - p0.1);
            let corners = [
                ctm.apply(p0),
                ctm.apply(p1),
                ctm.apply(p2),
                ctm.apply(fourth),
            ];
            let rect = RectF64::from_points(&corners).unwrap_or_default();
            if let Some(record) = layer_draw.recording.as_mut() {
                record.push(RecordOp::Blit {
                    src: src.rgba.clone(),
                    sw: src.width,
                    sh: src.height,
                    src_rect,
                    p0,
                    p1,
                    p2,
                });
            }
            Ok(rect)
        },
    )?;
    rectf_result(engine, method, update)
}

fn draw_image(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    if arguments.len() < 3 {
        return Err(engine_error("Layer.drawImage requires x, y and an image"));
    }
    let Some(src) = image_snapshot(engine, &arguments[2], "Layer.drawImage")? else {
        return rectf_result(engine, "Layer.drawImage", RectF64::default());
    };
    let (x, y) = (loose_real(&arguments[0]), loose_real(&arguments[1]));
    let w = src.width as f64;
    let h = src.height as f64;
    finish_image(
        engine,
        layer_id,
        "Layer.drawImage",
        ImagePlacement {
            source: layer_ops::BlitSource {
                bitmap: &src,
                rect: (0, 0, src.width as i32, src.height as i32),
            },
            corners: [(x, y), (x + w, y), (x, y + h)],
        },
    )
}

fn draw_image_rect(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    if arguments.len() < 7 {
        return Err(engine_error(
            "Layer.drawImageRect requires destination, source and rectangle",
        ));
    }
    let Some(src) = image_snapshot(engine, &arguments[2], "Layer.drawImageRect")? else {
        return rectf_result(engine, "Layer.drawImageRect", RectF64::default());
    };
    let (dleft, dtop) = (loose_real(&arguments[0]), loose_real(&arguments[1]));
    let (sleft, stop, swidth, sheight) = (
        loose_real(&arguments[3]),
        loose_real(&arguments[4]),
        loose_real(&arguments[5]),
        loose_real(&arguments[6]),
    );
    let src_rect = (
        sleft.round() as i32,
        stop.round() as i32,
        (sleft + swidth).round() as i32,
        (stop + sheight).round() as i32,
    );
    finish_image(
        engine,
        layer_id,
        "Layer.drawImageRect",
        ImagePlacement {
            source: layer_ops::BlitSource {
                bitmap: &src,
                rect: src_rect,
            },
            corners: [
                (dleft, dtop),
                (dleft + swidth, dtop),
                (dleft, dtop + sheight),
            ],
        },
    )
}

fn draw_image_stretch(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    if arguments.len() < 9 {
        return Err(engine_error(
            "Layer.drawImageStretch requires destination, size, image and source",
        ));
    }
    let Some(src) = image_snapshot(engine, &arguments[4], "Layer.drawImageStretch")? else {
        return rectf_result(engine, "Layer.drawImageStretch", RectF64::default());
    };
    let (dleft, dtop, dwidth, dheight) = (
        loose_real(&arguments[0]),
        loose_real(&arguments[1]),
        loose_real(&arguments[2]),
        loose_real(&arguments[3]),
    );
    let (sleft, stop, swidth, sheight) = (
        loose_real(&arguments[5]),
        loose_real(&arguments[6]),
        loose_real(&arguments[7]),
        loose_real(&arguments[8]),
    );
    let src_rect = (
        sleft.round() as i32,
        stop.round() as i32,
        (sleft + swidth).round() as i32,
        (stop + sheight).round() as i32,
    );
    finish_image(
        engine,
        layer_id,
        "Layer.drawImageStretch",
        ImagePlacement {
            source: layer_ops::BlitSource {
                bitmap: &src,
                rect: src_rect,
            },
            corners: [
                (dleft, dtop),
                (dleft + dwidth, dtop),
                (dleft, dtop + dheight),
            ],
        },
    )
}

fn draw_image_affine(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    if arguments.len() < 12 {
        return Err(engine_error(
            "Layer.drawImageAffine requires source, rectangle, affine flag and six parameters",
        ));
    }
    let Some(src) = image_snapshot(engine, &arguments[0], "Layer.drawImageAffine")? else {
        return rectf_result(engine, "Layer.drawImageAffine", RectF64::default());
    };
    let (sleft, stop, swidth, sheight) = (
        loose_real(&arguments[1]),
        loose_real(&arguments[2]),
        loose_real(&arguments[3]),
        loose_real(&arguments[4]),
    );
    let affine = truthy(&arguments[5]);
    let (a0, b0, c0, d0, e0, f0) = (
        loose_real(&arguments[6]),
        loose_real(&arguments[7]),
        loose_real(&arguments[8]),
        loose_real(&arguments[9]),
        loose_real(&arguments[10]),
        loose_real(&arguments[11]),
    );
    let (p0, p1, p2) = if affine {
        (
            (a0 * 0.0 + c0 * 0.0 + e0, b0 * 0.0 + d0 * 0.0 + f0),
            (a0 * swidth + e0, b0 * swidth + f0),
            (c0 * sheight + e0, d0 * sheight + f0),
        )
    } else {
        let p0 = (a0, b0);
        let p1 = (c0, d0);
        let p2 = (e0, f0);
        (p0, p1, p2)
    };
    let src_rect = (
        sleft.round() as i32,
        stop.round() as i32,
        (sleft + swidth).round() as i32,
        (stop + sheight).round() as i32,
    );
    finish_image(
        engine,
        layer_id,
        "Layer.drawImageAffine",
        ImagePlacement {
            source: layer_ops::BlitSource {
                bitmap: &src,
                rect: src_rect,
            },
            corners: [p0, p1, p2],
        },
    )
}

// ---------------------------------------------------------------------------
// Text
// ---------------------------------------------------------------------------

/// The paint used for the text coverage: the first brush, or white.
fn text_paint(app: &AppearanceData) -> Paint {
    app.infos
        .iter()
        .find(|info| !info.is_pen)
        .map(|info| info.paint.clone())
        .unwrap_or(Paint::Solid([255, 255, 255, 255]))
}

fn render_and_blit_text(
    bitmap: &mut BitmapState,
    text_bitmap: &TextBitmap,
    info: Option<&super::appearance::DrawInfo>,
    origin: (f64, f64),
    ctm: Mat,
    clip: RectI,
) {
    let local = Mat::translate(
        info.map(|i| i.ox).unwrap_or(0.0),
        info.map(|i| i.oy).unwrap_or(0.0),
    );
    let m = local.mul(&ctm);
    blit_with_transform(
        bitmap,
        &text_bitmap.bitmap,
        (
            0,
            0,
            text_bitmap.bitmap.width as i32,
            text_bitmap.bitmap.height as i32,
        ),
        origin,
        m,
        clip,
    );
}

fn draw_string(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    if arguments.len() < 5 {
        return Err(engine_error(
            "Layer.drawString requires a FontInfo, Appearance, x, y and text",
        ));
    }
    let (_resolved, ctx) = context(engine, "Layer.drawString")?;
    let font = read_font(&arguments[0], "Layer.drawString").map_err(engine_error)?;
    let app = appearance_data(engine, &arguments[1], "Layer.drawString")?;
    let (x, y) = (loose_real(&arguments[2]), loose_real(&arguments[3]));
    let text = value_text(arguments.get(4));
    let paint = text_paint(&app);
    let rendered = render_text(&ctx, &font, &text, &paint)
        .map_err(|error| engine_error(format!("Layer.drawString: {error}")))?;
    let update = with_layer(
        engine,
        layer_id,
        "Layer.drawString",
        (rendered.bitmap.width, rendered.bitmap.height),
        |bitmap, layer_draw, clip, ctm| {
            render_and_blit_text(bitmap, &rendered, None, (x, y), ctm, clip);
            let rect = RectF64 {
                x,
                y,
                w: rendered.width,
                h: rendered.height,
            }
            .transformed(ctm);
            if let Some(record) = layer_draw.recording.as_mut() {
                record.push(RecordOp::Blit {
                    src: rendered.bitmap.rgba.clone(),
                    sw: rendered.bitmap.width,
                    sh: rendered.bitmap.height,
                    src_rect: (
                        0,
                        0,
                        rendered.bitmap.width as i32,
                        rendered.bitmap.height as i32,
                    ),
                    p0: (x, y),
                    p1: (x + rendered.bitmap.width as f64, y),
                    p2: (x, y + rendered.bitmap.height as f64),
                });
            }
            Ok(rect)
        },
    )?;
    rectf_result(engine, "Layer.drawString", update)
}

fn draw_path_string(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    if arguments.len() < 5 {
        return Err(engine_error(
            "Layer.drawPathString requires a FontInfo, Appearance, x, y and text",
        ));
    }
    let (_resolved, ctx) = context(engine, "Layer.drawPathString")?;
    let font = read_font(&arguments[0], "Layer.drawPathString").map_err(engine_error)?;
    let app = appearance_data(engine, &arguments[1], "Layer.drawPathString")?;
    let (x, y) = (loose_real(&arguments[2]), loose_real(&arguments[3]));
    let text = value_text(arguments.get(4));
    // Render the text once per draw info: brushes fill the glyph coverage,
    // pens stroke it with the coverage dilated by half the pen width.
    let mut sources: Vec<(super::appearance::DrawInfo, BitmapState)> = Vec::new();
    for info in &app.infos {
        let text_bitmap = render_text(&ctx, &font, &text, &info.paint)
            .map_err(|error| engine_error(format!("Layer.drawPathString: {error}")))?;
        let source = if info.is_pen {
            let radius = (info.width * 0.5).round().max(0.0) as i32;
            let dilated = dilate_coverage(
                &text_bitmap.coverage,
                text_bitmap.bitmap.width,
                text_bitmap.bitmap.height,
                radius,
            );
            tint_coverage(
                &dilated,
                text_bitmap.bitmap.width,
                text_bitmap.bitmap.height,
                &info.paint,
            )
        } else {
            text_bitmap.bitmap
        };
        sources.push((info.clone(), source));
    }
    let size = sources
        .first()
        .map(|(_, bitmap)| (bitmap.width, bitmap.height))
        .unwrap_or((1, 1));
    let update = with_layer(
        engine,
        layer_id,
        "Layer.drawPathString",
        size,
        |bitmap, layer_draw, clip, ctm| {
            for (info, source) in &sources {
                let local = Mat::translate(info.ox, info.oy);
                let m = local.mul(&ctm);
                blit_with_transform(
                    bitmap,
                    source,
                    (0, 0, source.width as i32, source.height as i32),
                    (x, y),
                    m,
                    clip,
                );
            }
            let update = RectF64 {
                x,
                y,
                w: size.0 as f64,
                h: size.1 as f64,
            }
            .transformed(ctm);
            if let Some(record) = layer_draw.recording.as_mut() {
                for (info, source) in &sources {
                    record.push(RecordOp::Blit {
                        src: source.rgba.clone(),
                        sw: source.width,
                        sh: source.height,
                        src_rect: (0, 0, source.width as i32, source.height as i32),
                        p0: (x + info.ox, y + info.oy),
                        p1: (x + info.ox + source.width as f64, y + info.oy),
                        p2: (x + info.ox, y + info.oy + source.height as f64),
                    });
                }
            }
            Ok(update)
        },
    )?;
    rectf_result(engine, "Layer.drawPathString", update)
}

fn measure_string(
    engine: *mut c_void,
    arguments: &[Variant],
    _layer_id: u32,
) -> Result<Variant, ObjectError> {
    if arguments.len() < 2 {
        return Err(engine_error(
            "Layer.measureString requires a FontInfo and text",
        ));
    }
    let (_resolved, ctx) = context(engine, "Layer.measureString")?;
    let font = read_font(&arguments[0], "Layer.measureString").map_err(engine_error)?;
    let text = value_text(arguments.get(1));
    let rendered = render_text(&ctx, &font, &text, &Paint::Solid([0, 0, 0, 0]))
        .map_err(|error| engine_error(format!("Layer.measureString: {error}")))?;
    rectf_result(
        engine,
        "Layer.measureString",
        RectF64 {
            x: 0.0,
            y: 0.0,
            w: rendered.width,
            h: rendered.height,
        },
    )
}

fn measure_string_internal(
    engine: *mut c_void,
    arguments: &[Variant],
    _layer_id: u32,
) -> Result<Variant, ObjectError> {
    if arguments.len() < 2 {
        return Err(engine_error(
            "Layer.measureStringInternal requires a FontInfo and text",
        ));
    }
    let (_resolved, ctx) = context(engine, "Layer.measureStringInternal")?;
    let font = read_font(&arguments[0], "Layer.measureStringInternal").map_err(engine_error)?;
    let text = value_text(arguments.get(1));
    let rendered = render_text(&ctx, &font, &text, &Paint::Solid([0, 0, 0, 0]))
        .map_err(|error| engine_error(format!("Layer.measureStringInternal: {error}")))?;
    let (x, y, w, h) = rendered.ink.unwrap_or((0.0, 0.0, 0.0, 0.0));
    rectf_result(
        engine,
        "Layer.measureStringInternal",
        RectF64 { x, y, w, h },
    )
}

// ---------------------------------------------------------------------------
// Transforms
// ---------------------------------------------------------------------------

fn update_transforms(
    engine: *mut c_void,
    layer_id: u32,
    method: &str,
    apply: impl FnOnce(&mut LayerDraw),
) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = context(engine, method)?;
    {
        let mut state = draw_state(&ctx);
        let layer_draw = state.layers.entry(layer_id).or_default();
        apply(layer_draw);
    }
    // The recording is replayed when the transform changes.
    redraw_recording(engine, layer_id, method)?;
    Ok(Variant::Void)
}

fn set_transform(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    let value = arguments
        .first()
        .ok_or_else(|| engine_error("Layer.setTransform requires a matrix"))?;
    let matrix = read_matrix(value, "Layer.setTransform")?;
    update_transforms(engine, layer_id, "Layer.setTransform", move |state| {
        state.transform = matrix
    })
}

fn reset_transform(
    engine: *mut c_void,
    _arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    update_transforms(engine, layer_id, "Layer.resetTransform", |state| {
        state.transform = Mat::IDENTITY
    })
}

fn rotate_transform(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    let angle = arguments.first().map(loose_real).unwrap_or(0.0);
    update_transforms(engine, layer_id, "Layer.rotateTransform", move |state| {
        state.transform = state.transform.mul(&Mat::rotate(angle))
    })
}

fn scale_transform(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    let sx = arguments.first().map(loose_real).unwrap_or(1.0);
    let sy = arguments.get(1).map(loose_real).unwrap_or(sx);
    update_transforms(engine, layer_id, "Layer.scaleTransform", move |state| {
        state.transform = state.transform.mul(&Mat::scale(sx, sy))
    })
}

fn translate_transform(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    let dx = arguments.first().map(loose_real).unwrap_or(0.0);
    let dy = arguments.get(1).map(loose_real).unwrap_or(0.0);
    update_transforms(engine, layer_id, "Layer.translateTransform", move |state| {
        state.transform = state.transform.mul(&Mat::translate(dx, dy))
    })
}

fn set_view_transform(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    let value = arguments
        .first()
        .ok_or_else(|| engine_error("Layer.setViewTransform requires a matrix"))?;
    let matrix = read_matrix(value, "Layer.setViewTransform")?;
    update_transforms(engine, layer_id, "Layer.setViewTransform", move |state| {
        state.view_transform = matrix
    })
}

fn reset_view_transform(
    engine: *mut c_void,
    _arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    update_transforms(engine, layer_id, "Layer.resetViewTransform", |state| {
        state.view_transform = Mat::IDENTITY
    })
}

fn rotate_view_transform(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    let angle = arguments.first().map(loose_real).unwrap_or(0.0);
    update_transforms(
        engine,
        layer_id,
        "Layer.rotateViewTransform",
        move |state| state.view_transform = state.view_transform.mul(&Mat::rotate(angle)),
    )
}

fn scale_view_transform(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    let sx = arguments.first().map(loose_real).unwrap_or(1.0);
    let sy = arguments.get(1).map(loose_real).unwrap_or(sx);
    update_transforms(engine, layer_id, "Layer.scaleViewTransform", move |state| {
        state.view_transform = state.view_transform.mul(&Mat::scale(sx, sy))
    })
}

fn translate_view_transform(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    let dx = arguments.first().map(loose_real).unwrap_or(0.0);
    let dy = arguments.get(1).map(loose_real).unwrap_or(0.0);
    update_transforms(
        engine,
        layer_id,
        "Layer.translateViewTransform",
        move |state| state.view_transform = state.view_transform.mul(&Mat::translate(dx, dy)),
    )
}

// ---------------------------------------------------------------------------
// Record
// ---------------------------------------------------------------------------

fn redraw_recording(
    engine: *mut c_void,
    layer_id: u32,
    operation: &str,
) -> Result<(), ObjectError> {
    let (_resolved, ctx) = context(engine, operation)?;
    let ops = {
        let state = draw_state(&ctx);
        match state
            .layers
            .get(&layer_id)
            .and_then(|layer| layer.recording.clone())
        {
            Some(ops) if !ops.is_empty() => ops,
            _ => return Ok(()),
        }
    };
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    let Some(bitmap_id) = scene.layer(layer_id).and_then(|layer| layer.bitmap) else {
        return Ok(());
    };
    // The image may still be decoding: the pixels are not there yet, and
    // the replay writes into them.
    scene.resolve_bitmap(bitmap_id);
    let clip = layer_clip(scene, layer_id);
    let ctm = {
        let state = draw_state(&ctx);
        state
            .layers
            .get(&layer_id)
            .map(LayerDraw::calc_transform)
            .unwrap_or_default()
    };
    let bitmap = scene.bitmap_mut(bitmap_id).ok_or_else(|| {
        engine_error(format!(
            "{operation}: the bitmap {bitmap_id} no longer exists"
        ))
    })?;
    check_pixels(bitmap, operation).map_err(engine_error)?;
    raster::fill_rect_replace(bitmap, 0, 0, bitmap.width, bitmap.height, [0, 0, 0, 0]);
    replay_record(bitmap, &ops, ctm, clip);
    mark_layer_paint(scene, layer_id);
    Ok(())
}

fn record_get(engine: *mut c_void, layer_id: u32) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = context(engine, "Layer.record")?;
    let state = draw_state(&ctx);
    let recording = state
        .layers
        .get(&layer_id)
        .and_then(|layer| layer.recording.as_ref())
        .is_some();
    Ok(Variant::Integer(i64::from(recording)))
}

fn record_set(engine: *mut c_void, layer_id: u32, value: &Variant) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = context(engine, "Layer.record")?;
    let enabled = truthy(value);
    let mut state = draw_state(&ctx);
    let layer_draw = state.layers.entry(layer_id).or_default();
    if enabled {
        if layer_draw.recording.is_none() {
            layer_draw.recording = Some(Vec::new());
        }
    } else {
        layer_draw.recording = None;
    }
    Ok(Variant::Void)
}

fn get_record_image(
    engine: *mut c_void,
    _arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    let (resolved, ctx) = context(engine, "Layer.getRecordImage")?;
    let host = resolved.engine();
    let (ops, ctm, size) = {
        let state = draw_state(&ctx);
        let Some(layer_draw) = state.layers.get(&layer_id) else {
            return Ok(Variant::Void);
        };
        let Some(ops) = layer_draw.recording.clone() else {
            return Ok(Variant::Void);
        };
        (ops, layer_draw.calc_transform(), (1u32, 1u32))
    };
    let (width, height) = {
        let scene = super::scene_ref(&ctx).map_err(engine_error)?;
        scene
            .layer(layer_id)
            .map(|layer| (layer.image_width.max(1), layer.image_height.max(1)))
            .unwrap_or(size)
    };
    let expression = format!("new Bitmap({width}, {height})");
    let object = match ScriptScope::new(host, &ctx).evaluate(
        &expression,
        "Layer.getRecordImage",
        ScriptOptions::default(),
    ) {
        Ok(tjs::RetainedValue::Object(object)) => object,
        Ok(tjs::RetainedValue::Value(_)) => {
            return Err(engine_error(
                "Layer.getRecordImage: `new Bitmap` returned a scalar",
            ));
        }
        Err(error) => {
            return Err(engine_error(format!("Layer.getRecordImage: {error}")));
        }
    };
    let bitmap_id = crate::CompatCtx::native_instance_id(host, object.raw_id(), &["Bitmap"])
        .map_err(|error| engine_error(format!("Layer.getRecordImage: {error}")))?
        .ok_or_else(|| engine_error("Layer.getRecordImage: the bitmap is not a Bitmap"))?;
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    let Some(bitmap) = scene.bitmap_mut(bitmap_id) else {
        return Err(engine_error(
            "Layer.getRecordImage: the bitmap does not exist",
        ));
    };
    check_pixels(bitmap, "Layer.getRecordImage").map_err(engine_error)?;
    let clip = (0, 0, width as i32, height as i32);
    replay_record(bitmap, &ops, ctm, clip);
    object_result(host, object)
}

fn redraw_record(
    engine: *mut c_void,
    _arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    redraw_recording(engine, layer_id, "Layer.redrawRecord")?;
    Ok(Variant::Integer(1))
}

fn save_record(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    let filename = value_text(arguments.first());
    // The host filesystem takes the bare name: the media prefix is script
    // syntax, not a path.
    let lookup = strip_file_media(&filename);
    let (_resolved, ctx) = context(engine, "Layer.saveRecord")?;
    let ops = {
        let state = draw_state(&ctx);
        state
            .layers
            .get(&layer_id)
            .and_then(|layer| layer.recording.clone())
    };
    let Some(ops) = ops else {
        return Ok(Variant::Integer(0));
    };
    let file_system = fs::FileSystem::host("");
    match fs::write(&file_system, &FsPath::host(lookup), &encode_record(&ops)) {
        Ok(()) => Ok(Variant::Integer(1)),
        Err(error) => {
            // The recording could not be written: the engine names the reason
            // in the log and answers `false`, so the script sees no
            // exception and the game keeps running.
            log::warn!("compat.layer: Layer.saveRecord: {error}");
            Ok(Variant::Integer(0))
        }
    }
}

fn load_record(
    engine: *mut c_void,
    arguments: &[Variant],
    layer_id: u32,
) -> Result<Variant, ObjectError> {
    let filename = value_text(arguments.first());
    // The host filesystem takes the bare name: the media prefix is script
    // syntax, not a path.
    let lookup = strip_file_media(&filename);
    let (_resolved, ctx) = context(engine, "Layer.loadRecord")?;
    let file_system = fs::FileSystem::host("");
    let bytes = match fs::read(&file_system, &FsPath::host(lookup)) {
        Ok(bytes) => bytes,
        Err(error) => {
            // The recording could not be read: the engine names the reason in
            // the log and answers `false`, so the script sees no exception
            // and the game keeps running.
            log::warn!("compat.layer: Layer.loadRecord: {error}");
            return Ok(Variant::Integer(0));
        }
    };
    let ops = match decode_record(&bytes) {
        Ok(ops) => ops,
        Err(error) => {
            // The file holds no recording this engine can read: the engine
            // names the reason in the log and answers `false`.
            log::warn!("compat.layer: Layer.loadRecord: {error}");
            return Ok(Variant::Integer(0));
        }
    };
    {
        let mut state = draw_state(&ctx);
        state.layers.entry(layer_id).or_default().recording = Some(ops);
    }
    redraw_recording(engine, layer_id, "Layer.loadRecord")?;
    Ok(Variant::Integer(1))
}

// ---------------------------------------------------------------------------
// Transforms unchanged helper (view/update)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Properties
// ---------------------------------------------------------------------------

macro_rules! draw_property {
    ($get:ident, $set:ident, $field:ident, $ty:ty, $default:expr) => {
        /// The member's stored value, or its default when the layer has none.
        fn $get(engine: *mut c_void, layer_id: u32) -> Result<Variant, ObjectError> {
            let (_resolved, ctx) = context(engine, "Layer")?;
            let state = draw_state(&ctx);
            let value = state
                .layers
                .get(&layer_id)
                .map(|layer| layer.$field)
                .unwrap_or($default);
            Ok(Variant::Real(value as f64))
        }

        /// Store the written value.
        fn $set(
            engine: *mut c_void,
            layer_id: u32,
            value: &Variant,
        ) -> Result<Variant, ObjectError> {
            let (_resolved, ctx) = context(engine, "Layer")?;
            let new_value = loose_real(value);
            let mut state = draw_state(&ctx);
            let layer_draw = state.layers.entry(layer_id).or_default();
            layer_draw.$field = new_value as $ty;
            Ok(Variant::Void)
        }
    };
}

draw_property!(smoothing_get, smoothing_set, smoothing, i32, 4);
draw_property!(text_hint_get, text_hint_set, text_hint, i32, 4);

/// The layer's `updateWhenDraw` flag.
fn update_when_draw_get(engine: *mut c_void, layer_id: u32) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = context(engine, "Layer.updateWhenDraw")?;
    let state = draw_state(&ctx);
    let value = state
        .layers
        .get(&layer_id)
        .map(|layer| layer.update_when_draw)
        .unwrap_or(true);
    Ok(Variant::Integer(i64::from(value)))
}

/// Store the written `updateWhenDraw` flag.
fn update_when_draw_set(
    engine: *mut c_void,
    layer_id: u32,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = context(engine, "Layer.updateWhenDraw")?;
    let enabled = truthy(value);
    let mut state = draw_state(&ctx);
    state.layers.entry(layer_id).or_default().update_when_draw = enabled;
    Ok(Variant::Void)
}

// ---------------------------------------------------------------------------
// Registration surface
// ---------------------------------------------------------------------------

/// Attach this extension's members to the `Layer` class.
///
/// One table: a member is added by name with the implementation it runs, so
/// a read, a call and a member walk on the class object and its instances
/// all reach the same function.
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
        "setViewTransform",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                set_view_transform(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "resetViewTransform",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                reset_view_transform(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "rotateViewTransform",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                rotate_view_transform(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "scaleViewTransform",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                scale_view_transform(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "translateViewTransform",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                translate_view_transform(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "setTransform",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                set_transform(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "resetTransform",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                reset_transform(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "rotateTransform",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                rotate_transform(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "scaleTransform",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                scale_transform(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "translateTransform",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                translate_transform(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "clear",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                clear(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "drawPath",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                draw_path(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "drawArc",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                draw_arc(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "drawPie",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                draw_pie(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "drawBezier",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                draw_bezier(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "drawBeziers",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                draw_beziers(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "drawClosedCurve",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                draw_closed_curve(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "drawClosedCurve2",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                draw_closed_curve2(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "drawCurve",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                draw_curve(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "drawCurve2",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                draw_curve2(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "drawCurve3",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                draw_curve3(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "drawEllipse",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                draw_ellipse(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "drawLine",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                draw_line(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "drawLines",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                draw_lines(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "drawPolygon",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                draw_polygon(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "drawRectangle",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                draw_rectangle(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "drawRectangles",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                draw_rectangles(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "drawPathString",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                draw_path_string(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "drawString",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                draw_string(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "measureString",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                measure_string(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "measureStringInternal",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                measure_string_internal(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "drawImage",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                draw_image(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "drawImageRect",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                draw_image_rect(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "drawImageStretch",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                draw_image_stretch(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "drawImageAffine",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                draw_image_affine(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "getRecordImage",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                get_record_image(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "redrawRecord",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                redraw_record(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "saveRecord",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                save_record(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "loadRecord",
        native_seam::refused_instance::<LayerInst>(
            move |payload: &mut LayerInst, arguments, _objthis| {
                load_record(engine, arguments, layer_id(payload)?)
            },
        ),
    )?;
    add_member(
        "updateWhenDraw",
        native_seam::property::<LayerInst>(
            move |payload: &LayerInst| update_when_draw_get(engine, layer_id(payload)?),
            Some(move |payload: &mut LayerInst, value: &Variant| {
                update_when_draw_set(engine, layer_id(payload)?, value)
            }),
            || ObjectError::CallNotServed,
        ),
    )?;
    add_member(
        "smoothingMode",
        native_seam::property::<LayerInst>(
            move |payload: &LayerInst| smoothing_get(engine, layer_id(payload)?),
            Some(move |payload: &mut LayerInst, value: &Variant| {
                smoothing_set(engine, layer_id(payload)?, value)
            }),
            || ObjectError::CallNotServed,
        ),
    )?;
    add_member(
        "textRenderingHint",
        native_seam::property::<LayerInst>(
            move |payload: &LayerInst| text_hint_get(engine, layer_id(payload)?),
            Some(move |payload: &mut LayerInst, value: &Variant| {
                text_hint_set(engine, layer_id(payload)?, value)
            }),
            || ObjectError::CallNotServed,
        ),
    )?;
    add_member(
        "record",
        native_seam::property::<LayerInst>(
            move |payload: &LayerInst| record_get(engine, layer_id(payload)?),
            Some(move |payload: &mut LayerInst, value: &Variant| {
                record_set(engine, layer_id(payload)?, value)
            }),
            || ObjectError::CallNotServed,
        ),
    )?;
    Ok(())
}
