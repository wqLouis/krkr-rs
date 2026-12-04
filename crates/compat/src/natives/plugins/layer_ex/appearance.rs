//! The `Appearance` value type: an ordered list of fills and strokes.
//!
//! Reference: `reference/cpp/plugins/layerex_draw/windows/LayerExDraw.cpp`
//! (`Appearance::addBrush`/`addPen`/`clear`, `createBrush`) and
//! `blend2d/LayerExDraw.hpp` (`class Appearance`). An `Appearance` is *not*
//! a single brush: every entry is drawn in insertion order, brushes fill and
//! pens stroke. The port keeps that model and rasterizes the supported paint
//! kinds (solid, hatch, linear gradient, path gradient); a texture brush
//! raises a typed error instead of silently drawing nothing.
use std::cell::{RefCell, RefMut};
use std::rc::{Rc, Weak};

use crate::engine_api::raster::hatch_foreground;
use tjs::native_seam::{self, MemberFn, NativeClass, NativeInstance, NativeObject};
use tjs::vm::runtime::object::{Dispatch, MemberFlags, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};

use super::argb_to_rgba;
use crate::natives::system::{tjs_string_to_integer, tjs_string_to_real};
use crate::{CompatCtx, CompatError};

/// One paint description.
#[derive(Clone, Debug)]
pub(super) enum Paint {
    /// Solid straight-alpha RGBA.
    Solid([u8; 4]),
    /// A two-color hatch pattern.
    Hatch {
        style: i32,
        fore: [u8; 4],
        back: [u8; 4],
    },
    /// A two-color linear gradient from `p1` to `p2`.
    LinearGradient {
        color1: [u8; 4],
        color2: [u8; 4],
        p1: (f64, f64),
        p2: (f64, f64),
    },
    /// A path gradient: the centre colour at the centre point, fading out to
    /// the surround colours along the path.
    PathGradient {
        /// The brush's centre point.
        center: (f64, f64),
        /// The colour at the centre point.
        center_color: [u8; 4],
        /// The path: every point with the surround colour at that point.
        ring: Vec<((f64, f64), [u8; 4])>,
    },
}

/// One entry of an appearance: a paint plus its display offset.
#[derive(Clone, Debug)]
pub(super) struct DrawInfo {
    pub(super) paint: Paint,
    pub(super) is_pen: bool,
    pub(super) width: f64,
    pub(super) ox: f64,
    pub(super) oy: f64,
}

/// The appearance's ordered draw list.
#[derive(Clone, Debug, Default)]
pub(super) struct AppearanceData {
    pub(super) infos: Vec<DrawInfo>,
}

fn lerp_channel(a: u8, b: u8, t: f64) -> u8 {
    (a as f64 + (b as f64 - a as f64) * t)
        .round()
        .clamp(0.0, 255.0) as u8
}

/// The straight-alpha color of `paint` at the sample point `(x, y)`.
pub(super) fn paint_color_at(paint: &Paint, x: f64, y: f64) -> [u8; 4] {
    match paint {
        Paint::Solid(color) => *color,
        Paint::Hatch { fore, back, style } => {
            if hatch_foreground(*style, x.floor() as i32, y.floor() as i32) {
                *fore
            } else {
                *back
            }
        }
        Paint::LinearGradient {
            color1,
            color2,
            p1,
            p2,
        } => {
            let dx = p2.0 - p1.0;
            let dy = p2.1 - p1.1;
            let len2 = dx * dx + dy * dy;
            let t = if len2 <= f64::EPSILON {
                0.0
            } else {
                (((x - p1.0) * dx + (y - p1.1) * dy) / len2).clamp(0.0, 1.0)
            };
            [
                lerp_channel(color1[0], color2[0], t),
                lerp_channel(color1[1], color2[1], t),
                lerp_channel(color1[2], color2[2], t),
                lerp_channel(color1[3], color2[3], t),
            ]
        }
        Paint::PathGradient {
            center,
            center_color,
            ring,
        } => {
            // The path gradient: the colour of a point is the surround
            // colour of the point of the path closest to it, blended from
            // the centre colour by the ratio of the distance to the centre
            // point over the distance to the path.
            let (distance, color) = nearest_ring_point(ring, x, y);
            let focus = ((x - center.0).powi(2) + (y - center.1).powi(2)).sqrt();
            let t = if distance > f64::EPSILON {
                (focus / distance).clamp(0.0, 1.0)
            } else {
                0.0
            };
            [
                lerp_channel(center_color[0], color[0], t),
                lerp_channel(center_color[1], color[1], t),
                lerp_channel(center_color[2], color[2], t),
                lerp_channel(center_color[3], color[3], t),
            ]
        }
    }
}

/// The distance to the closest point of a segment and the parameter of that
/// point on the segment.
fn closest_on_segment(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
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
    ((dx * dx + dy * dy).sqrt(), t)
}

/// The distance to the closest point of the path and the surround colour
/// there.
fn nearest_ring_point(ring: &[((f64, f64), [u8; 4])], x: f64, y: f64) -> (f64, [u8; 4]) {
    let count = ring.len();
    let mut best = (f64::MAX, [0u8; 4]);
    if count == 0 {
        return best;
    }
    for index in 0..count {
        let (a, a_color) = ring[index];
        let (b, b_color) = ring[(index + 1) % count];
        let (distance, t) = closest_on_segment((x, y), a, b);
        if distance < best.0 {
            best = (
                distance,
                [
                    lerp_channel(a_color[0], b_color[0], t),
                    lerp_channel(a_color[1], b_color[1], t),
                    lerp_channel(a_color[2], b_color[2], t),
                    lerp_channel(a_color[3], b_color[3], t),
                ],
            );
        }
    }
    best
}

/// The centre of the path's bounding box: the centre point the brush uses
/// when its dictionary carries none.
fn path_center(ring: &[((f64, f64), [u8; 4])]) -> (f64, f64) {
    let mut min_x = f64::MAX;
    let mut min_y = f64::MAX;
    let mut max_x = f64::MIN;
    let mut max_y = f64::MIN;
    for (point, _) in ring {
        min_x = min_x.min(point.0);
        min_y = min_y.min(point.1);
        max_x = max_x.max(point.0);
        max_y = max_y.max(point.1);
    }
    ((min_x + max_x) / 2.0, (min_y + max_y) / 2.0)
}

/// The gradient line of a linear-gradient brush's rectangle and angle.
fn gradient_line(rect: (f64, f64, f64, f64), angle_deg: f64) -> ((f64, f64), (f64, f64)) {
    let (rx, ry, rw, rh) = rect;
    let rad = angle_deg.to_radians();
    let (dx, dy) = (rad.cos(), rad.sin());
    let (cx, cy) = (rx + rw / 2.0, ry + rh / 2.0);
    let half = rw / 2.0 * dx.abs() + rh / 2.0 * dy.abs();
    (
        (cx - dx * half, cy - dy * half),
        (cx + dx * half, cy + dy * half),
    )
}

/// A native failure with the text a script sees.
pub(super) fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

/// A class-level write to an instance member has no payload.
pub(super) fn class_only() -> ObjectError {
    ObjectError::CallNotServed
}

/// The `AsReal` conversion: scalar values coerce, objects and octets
/// raise.
pub(super) fn strict_real(value: &Variant, what: &str) -> Result<f64, ObjectError> {
    match value {
        Variant::Integer(number) => Ok(*number as f64),
        Variant::Real(number) => Ok(*number),
        Variant::String(text) => Ok(tjs_string_to_real(&text.to_string())),
        Variant::Void => Ok(0.0),
        Variant::Octet(_) | Variant::Object(_) => Err(engine_error(format!(
            "{what}: the argument is not a number"
        ))),
    }
}

/// The `AsInteger` conversion: scalar values coerce, objects and octets
/// raise.
pub(super) fn strict_integer(value: &Variant, what: &str) -> Result<i64, ObjectError> {
    match value {
        Variant::Integer(number) => Ok(*number),
        Variant::Real(number) => Ok(*number as i64),
        Variant::String(text) => Ok(tjs_string_to_integer(&text.to_string())),
        Variant::Void => Ok(0),
        Variant::Octet(_) | Variant::Object(_) => Err(engine_error(format!(
            "{what}: the argument is not an integer"
        ))),
    }
}

/// The text form used where a string parameter is taken.
pub(super) fn loose_string(value: &Variant) -> String {
    match value {
        Variant::String(text) => text.to_string(),
        Variant::Integer(number) => number.to_string(),
        Variant::Real(number) => number.to_string(),
        Variant::Void | Variant::Octet(_) | Variant::Object(_) => String::new(),
    }
}

/// The object behind an argument, when it is not null.
pub(super) fn object_arg(value: &Variant) -> Option<Rc<dyn Dispatch>> {
    let Variant::Object(closure) = value else {
        return None;
    };
    closure.object().cloned()
}

/// Read one member of an object argument; a member the dictionary has no
/// value for is absent, as it is for the `get*Value` helpers.
pub(super) fn member(object: &dyn Dispatch, name: &str) -> Option<Variant> {
    object
        .prop_get(&TjsString::from(name), MemberFlags::NONE, None)
        .ok()
}

/// Read an integer-valued member, using `default` when it is absent or of
/// another kind.
pub(super) fn member_integer(object: &dyn Dispatch, name: &str, default: i64) -> i64 {
    match member(object, name) {
        Some(Variant::Integer(number)) => number,
        Some(Variant::Real(number)) => number as i64,
        Some(Variant::String(text)) => tjs_string_to_integer(&text.to_string()),
        _ => default,
    }
}

/// Read a real-valued member, using `default` when it is absent or of another
/// kind.
fn member_real(object: &dyn Dispatch, name: &str, default: f64) -> f64 {
    match member(object, name) {
        Some(Variant::Integer(number)) => number as f64,
        Some(Variant::Real(number)) => number,
        _ => default,
    }
}

/// A member's numeric conversion for point and rectangle components.
fn component(value: &Variant, what: &str) -> Result<f64, ObjectError> {
    match value {
        Variant::Integer(number) => Ok(*number as f64),
        Variant::Real(number) => Ok(*number),
        Variant::String(text) => Ok(tjs_string_to_real(&text.to_string())),
        _ => Err(engine_error(format!("{what}: a component is not numeric"))),
    }
}

/// The declared length of an array argument.
pub(super) fn array_count(object: &dyn Dispatch) -> Option<i64> {
    match member(object, "count") {
        Some(Variant::Integer(count)) if count >= 0 => Some(count),
        Some(Variant::Real(count)) if count >= 0.0 => Some(count as i64),
        _ => None,
    }
}

/// Read one indexed element of an array argument.
pub(super) fn array_element(
    object: &dyn Dispatch,
    index: i64,
    what: &str,
) -> Result<Variant, ObjectError> {
    match member(object, &index.to_string()) {
        Some(value) => Ok(value),
        None => Err(engine_error(format!("{what}: element {index} is missing"))),
    }
}

/// A point-shaped argument: an array, an object with `x`/`y`, or the default.
pub(super) fn point_like(value: &Variant, what: &str) -> Result<(f64, f64), ObjectError> {
    let Some(object) = object_arg(value) else {
        return Ok((0.0, 0.0));
    };
    if array_count(object.as_ref()).is_some_and(|count| count >= 2) {
        Ok((
            component(&array_element(object.as_ref(), 0, what)?, what)?,
            component(&array_element(object.as_ref(), 1, what)?, what)?,
        ))
    } else {
        let x = member(object.as_ref(), "x")
            .ok_or_else(|| engine_error(format!("{what}: the object is not a point")))?;
        let y = member(object.as_ref(), "y")
            .ok_or_else(|| engine_error(format!("{what}: the object is not a point")))?;
        Ok((component(&x, what)?, component(&y, what)?))
    }
}

/// A rectangle-shaped argument: an array, an object with `x`/`y`/`width`/
/// `height`, or the default.
pub(super) fn rect_like(value: &Variant, what: &str) -> Result<(f64, f64, f64, f64), ObjectError> {
    let Some(object) = object_arg(value) else {
        return Ok((0.0, 0.0, 0.0, 0.0));
    };
    if array_count(object.as_ref()).is_some_and(|count| count >= 4) {
        let mut values = [0.0f64; 4];
        for (index, slot) in values.iter_mut().enumerate() {
            *slot = component(&array_element(object.as_ref(), index as i64, what)?, what)?;
        }
        Ok((values[0], values[1], values[2], values[3]))
    } else {
        let mut values = [0.0f64; 4];
        for (index, name) in ["x", "y", "width", "height"].into_iter().enumerate() {
            let value = member(object.as_ref(), name)
                .ok_or_else(|| engine_error(format!("{what}: the object is not a rectangle")))?;
            values[index] = component(&value, what)?;
        }
        Ok((values[0], values[1], values[2], values[3]))
    }
}

/// Read an array argument as a list of points.
pub(super) fn points_like(value: &Variant, what: &str) -> Result<Vec<(f64, f64)>, ObjectError> {
    let Some(object) = object_arg(value) else {
        return Err(engine_error(format!("{what}: expected a point array")));
    };
    let count = array_count(object.as_ref())
        .ok_or_else(|| engine_error(format!("{what}: the argument is not an array")))?;
    let mut out = Vec::new();
    for index in 0..count {
        let element = array_element(object.as_ref(), index, what)?;
        out.push(point_like(&element, what)?);
    }
    Ok(out)
}

/// Read an array argument as a list of rectangles.
pub(super) fn rects_like(
    value: &Variant,
    what: &str,
) -> Result<Vec<(f64, f64, f64, f64)>, ObjectError> {
    let Some(object) = object_arg(value) else {
        return Err(engine_error(format!("{what}: expected a rectangle array")));
    };
    let count = array_count(object.as_ref())
        .ok_or_else(|| engine_error(format!("{what}: the argument is not an array")))?;
    let mut out = Vec::new();
    for index in 0..count {
        let element = array_element(object.as_ref(), index, what)?;
        out.push(rect_like(&element, what)?);
    }
    Ok(out)
}

/// Read an object member as a list of points; an absent member is empty.
fn points_member(object: &dyn Dispatch, name: &str) -> Result<Vec<(f64, f64)>, ObjectError> {
    let Some(value) = member(object, name) else {
        return Ok(Vec::new());
    };
    let Some(array) = object_arg(&value) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let Some(count) = array_count(array.as_ref()) else {
        return Ok(out);
    };
    for index in 0..count {
        let element = array_element(array.as_ref(), index, name)?;
        if object_arg(&element).is_none() {
            return Err(engine_error(format!(
                "{name} element {index} is not a point"
            )));
        }
        out.push(point_like(&element, name)?);
    }
    Ok(out)
}

/// Read an array member as a list of integers; an absent member is empty.
fn integers_member(object: &dyn Dispatch, name: &str) -> Result<Vec<i64>, ObjectError> {
    let Some(value) = member(object, name) else {
        return Ok(Vec::new());
    };
    let Some(array) = object_arg(&value) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let Some(count) = array_count(array.as_ref()) else {
        return Ok(out);
    };
    for index in 0..count {
        let element = array_element(array.as_ref(), index, name)?;
        out.push(match element {
            Variant::Integer(number) => number,
            Variant::Real(number) => number as i64,
            Variant::String(text) => tjs_string_to_integer(&text.to_string()),
            _ => 0,
        });
    }
    Ok(out)
}

/// A brush member's number conversion: a present non-numeric member reads as
/// zero.
fn loose_member_real(object: &dyn Dispatch, name: &str) -> Option<f64> {
    match member(object, name) {
        Some(Variant::Integer(number)) => Some(number as f64),
        Some(Variant::Real(number)) => Some(number),
        Some(Variant::String(text)) => Some(tjs_string_to_real(&text.to_string())),
        Some(_) => Some(0.0),
        None => None,
    }
}

/// Resolve a colour or brush description to one paint.
pub(super) fn parse_paint(value: &Variant, what: &str) -> Result<Paint, ObjectError> {
    match value {
        Variant::Integer(_) | Variant::Real(_) | Variant::String(_) | Variant::Void => {
            Ok(Paint::Solid(argb_to_rgba(strict_integer(value, what)?)))
        }
        Variant::Object(closure) if closure.is_null() => Ok(Paint::Solid([255, 255, 255, 255])),
        Variant::Object(closure) => {
            let object = closure
                .object()
                .ok_or_else(|| engine_error(format!("{what}: the brush is not an object")))?;
            match member_integer(object.as_ref(), "type", 0) {
                0 => Ok(Paint::Solid(argb_to_rgba(member_integer(
                    object.as_ref(),
                    "color",
                    0xffff_ffff,
                )))),
                1 => Ok(Paint::Hatch {
                    style: member_integer(object.as_ref(), "hatchStyle", 0) as i32,
                    fore: argb_to_rgba(member_integer(object.as_ref(), "foreColor", 0xffff_ffff)),
                    back: argb_to_rgba(member_integer(object.as_ref(), "backColor", 0xff00_0000)),
                }),
                4 => {
                    let color1 = member_integer(object.as_ref(), "color1", 0);
                    let color2 = member_integer(object.as_ref(), "color2", 0);
                    let p1 = member(object.as_ref(), "point1")
                        .map(|value| point_like(&value, what))
                        .transpose()?;
                    let p2 = member(object.as_ref(), "point2")
                        .map(|value| point_like(&value, what))
                        .transpose()?;
                    let (p1, p2) = match (p1, p2) {
                        (Some(p1), Some(p2)) => (p1, p2),
                        _ => {
                            let rect = member(object.as_ref(), "rect")
                                .map(|value| rect_like(&value, what))
                                .transpose()?
                                .ok_or_else(|| {
                                    engine_error(format!(
                                        "{what}: a linear gradient needs point1/point2 or rect"
                                    ))
                                })?;
                            if let Some(angle) = loose_member_real(object.as_ref(), "angle") {
                                gradient_line(rect, angle)
                            } else {
                                let (rx, ry, rw, rh) = rect;
                                match member_integer(object.as_ref(), "mode", 0) {
                                    0 => ((rx, ry), (rx + rw, ry)),
                                    1 => ((rx, ry), (rx, ry + rh)),
                                    2 => ((rx, ry), (rx + rw, ry + rh)),
                                    _ => ((rx + rw, ry), (rx, ry + rh)),
                                }
                            }
                        }
                    };
                    Ok(Paint::LinearGradient {
                        color1: argb_to_rgba(color1),
                        color2: argb_to_rgba(color2),
                        p1,
                        p2,
                    })
                }
                2 => Err(engine_error(format!(
                    "{what}: texture brushes are not supported by the CPU layer rasterizer"
                ))),
                3 => {
                    let points = points_member(object.as_ref(), "points")?;
                    if points.is_empty() {
                        return Err(engine_error(format!("{what}: must set poins")));
                    }
                    let colors = integers_member(object.as_ref(), "surroundColors")?;
                    if colors.len() != points.len() {
                        return Err(engine_error(format!(
                            "{what}: the surround colour count must match the path point count"
                        )));
                    }
                    let ring: Vec<((f64, f64), [u8; 4])> = points
                        .into_iter()
                        .zip(colors)
                        .map(|((x, y), color)| ((x, y), argb_to_rgba(color)))
                        .collect();
                    let center = match member(object.as_ref(), "centerPoint") {
                        Some(value) => point_like(&value, what)?,
                        None => path_center(&ring),
                    };
                    let center_color =
                        argb_to_rgba(member_integer(object.as_ref(), "centerColor", 0));
                    Ok(Paint::PathGradient {
                        center,
                        center_color,
                        ring,
                    })
                }
                other => Err(engine_error(format!("{what}: unknown brush type {other}"))),
            }
        }
        Variant::Octet(_) => Err(engine_error(format!(
            "{what}: an octet is not a colour or brush"
        ))),
    }
}

/// `Appearance` payload.
pub(super) struct AppearanceInst {
    pub(super) data: AppearanceData,
}

/// The components a construction installs on a new `Appearance`.
fn make_payload(_arguments: &[Variant]) -> Result<AppearanceInst, ObjectError> {
    Ok(AppearanceInst {
        data: AppearanceData::default(),
    })
}

/// The payload cell behind an instance of this class.
fn payload_cell(instance: &dyn NativeObject) -> Result<&RefCell<AppearanceInst>, ObjectError> {
    instance
        .payload()
        .downcast_ref::<RefCell<AppearanceInst>>()
        .ok_or(ObjectError::InvalidObject)
}

/// `clear()` drops every entry.
fn clear(
    data: &mut AppearanceInst,
    _arguments: &[Variant],
    _objthis: Option<&dyn Dispatch>,
) -> Result<Variant, ObjectError> {
    data.data.infos.clear();
    Ok(Variant::Void)
}

/// `addBrush(colorOrBrush, ox, oy)`.
fn add_brush(
    data: &mut AppearanceInst,
    arguments: &[Variant],
    _objthis: Option<&dyn Dispatch>,
) -> Result<Variant, ObjectError> {
    if arguments.len() < 3 {
        return Err(engine_error("Appearance.addBrush requires 3 arguments"));
    }
    let paint = parse_paint(&arguments[0], "Appearance.addBrush")?;
    let ox = strict_real(&arguments[1], "Appearance.addBrush")?;
    let oy = strict_real(&arguments[2], "Appearance.addBrush")?;
    data.data.infos.push(DrawInfo {
        paint,
        is_pen: false,
        width: 0.0,
        ox,
        oy,
    });
    Ok(Variant::Void)
}

/// `addPen(colorOrBrush, widthOrOption, ox, oy)`.
fn add_pen(
    data: &mut AppearanceInst,
    arguments: &[Variant],
    _objthis: Option<&dyn Dispatch>,
) -> Result<Variant, ObjectError> {
    if arguments.len() < 4 {
        return Err(engine_error("Appearance.addPen requires 4 arguments"));
    }
    let paint = parse_paint(&arguments[0], "Appearance.addPen")?;
    let width = match &arguments[1] {
        Variant::Object(closure) if closure.is_null() => 1.0,
        Variant::Object(closure) => {
            let object = closure
                .object()
                .ok_or_else(|| engine_error("Appearance.addPen: the pen is not an object"))?;
            member_real(object.as_ref(), "width", 1.0)
        }
        value => strict_real(value, "Appearance.addPen")?,
    };
    let ox = strict_real(&arguments[2], "Appearance.addPen")?;
    let oy = strict_real(&arguments[3], "Appearance.addPen")?;
    data.data.infos.push(DrawInfo {
        paint,
        is_pen: true,
        width: width.max(0.0),
        ox,
        oy,
    });
    Ok(Variant::Void)
}

/// The layer-ex classes whose instances the draw paths read.
#[derive(Default)]
pub(super) struct LayerExClasses {
    /// The registered `Appearance` class.
    pub(super) appearance: Option<Weak<NativeClass>>,
    /// The registered `Image` class.
    pub(super) image: Option<Weak<NativeClass>>,
    /// The registered `Path` class.
    pub(super) path: Option<Weak<NativeClass>>,
}

/// The per-engine class handles.
pub(super) fn layer_ex_classes(ctx: &crate::CompatCtx) -> RefMut<'_, LayerExClasses> {
    // SAFETY: `ctx` is resolved from the installed, live binding.
    unsafe { ctx.services() }.state::<LayerExClasses>()
}

/// The one member table `Appearance` publishes.
fn appearance_class() -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        ("clear", native_seam::refused_instance(clear)),
        ("addBrush", native_seam::refused_instance(add_brush)),
        ("addPen", native_seam::refused_instance(add_pen)),
        ("finalize", native_seam::finalizer()),
    ];
    let class = NativeClass::new(
        "Appearance",
        Rc::new(()),
        table,
        Some(Rc::new(|class, arguments| {
            let receiver: Rc<dyn Dispatch> =
                NativeInstance::new(class, "Appearance", make_payload(arguments)?);
            native_seam::class_named_constructor(class, &receiver, make_payload)?;
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    );
    class.set_base_constructor(|class, receiver| {
        let instance = NativeInstance::new(class, "Appearance", make_payload(&[])?);
        let native: Rc<dyn NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        class.install_named_constructor(receiver, |arguments, instance| {
            let cell = payload_cell(instance.as_ref())?;
            *cell.borrow_mut() = make_payload(arguments)?;
            Ok(Variant::Void)
        })?;
        Ok(Some(instance))
    });
    class
}

/// Register the `Appearance` class.
pub(super) fn register_class(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    let class = appearance_class();
    layer_ex_classes(ctx).appearance = Some(Rc::downgrade(&class));
    ctx.register_rust_class(class)
}
