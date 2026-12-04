//! The GDI+ `Path` value type exposed by the `layerExDraw` plugin.
//!
//! Reference: `reference/cpp/plugins/layerex_draw/blend2d/LayerExDraw.hpp`
//! (`class Path` wrapping a `BLPath`, `:944-977`) and
//! `blend2d/LayerExDraw.cpp` (`Path::*`, `:1133-1451`). The reference keeps
//! one "current figure" flag: primitives after `startFigure()` connect to
//! the current figure with `lineTo` (`:1368-1381`), closed primitives
//! (`drawRectangle`/`drawEllipse`/`drawRectangles`) always add their own
//! figure and reset the flag (`:1433`, `:1357`, `:1449`), and `closeFigure`
//! closes the current one (`:1138`). The port models the same thing as a
//! list of figures where the *open* last figure is the current one: an
//! open-ended primitive extends it, a closed one replaces it. Every figure
//! is flattened to a polyline as it is added, using the L2
//! `engine_api::raster` flattening primitives, so `Layer.drawPath` can fill
//! and stroke it with the existing CPU rasterizer.
use std::cell::RefCell;
use std::rc::Rc;

use crate::engine_api::raster::{flatten_arc, flatten_cubic};
use tjs::native_seam::{self, MemberFn, NativeClass, NativeInstance, NativeObject};
use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::variant::{Closure, Variant};

use super::appearance::{engine_error, points_like, rects_like, strict_integer, strict_real};
use crate::{CompatCtx, CompatError};

/// One closed or open figure of a path, already flattened to a polyline.
#[derive(Clone, Debug, Default)]
pub(super) struct Figure {
    pub(super) points: Vec<(f64, f64)>,
    pub(super) closed: bool,
}

/// The flattened geometry of one `Path` object.
#[derive(Clone, Debug, Default)]
pub(super) struct PathData {
    pub(super) figures: Vec<Figure>,
}

impl PathData {
    /// The current figure: the last one while it is still open (reference
    /// `figureStarted`, `reference/cpp/plugins/layerex_draw/blend2d/
    /// LayerExDraw.cpp:1174-1176`), `None` when the next primitive must
    /// start a new one.
    fn current_mut(&mut self) -> Option<&mut Figure> {
        match self.figures.last_mut() {
            Some(figure) if !figure.closed => Some(figure),
            _ => None,
        }
    }

    /// Append `points` to the current open figure, starting a new one when
    /// there is none — the `lineTo` branch of the reference `drawLine`
    /// (`blend2d/LayerExDraw.cpp:1368-1381`) and friends. An empty
    /// `points` list never changes the path (reference guards such as
    /// `if(ps.empty()) return`, `:1407-1408`).
    fn extend(&mut self, points: Vec<(f64, f64)>) {
        if points.is_empty() {
            return;
        }
        match self.current_mut() {
            Some(figure) => figure.points.extend(points),
            None => self.figures.push(Figure {
                points,
                closed: false,
            }),
        }
    }

    /// Add a *closed* figure of its own (`drawRectangle`/`drawEllipse`/
    /// `drawPolygon`/`drawPie`/`drawRectangles`, which always `addRect`/
    /// `moveTo` + `close` a fresh figure — `blend2d/LayerExDraw.cpp:1433`,
    /// `:1357`, `:1412-1424`), consuming an empty placeholder left by
    /// `startFigure`. Figures with fewer than two points cannot be filled or
    /// stroked and are dropped (`reference … :1407-1408` guards empty point
    /// arrays the same way).
    fn push_closed(&mut self, points: Vec<(f64, f64)>) {
        if points.len() < 2 {
            return;
        }
        if matches!(
            self.figures.last(),
            Some(figure) if figure.points.is_empty() && !figure.closed
        ) {
            self.figures.pop();
        }
        self.figures.push(Figure {
            points,
            closed: true,
        });
    }
}

/// A cardinal spline through `points`, flattened to a polyline.
///
/// `tension` is the GDI+ cardinal tension (`0.5` when omitted). `closed`
/// wraps the endpoints; `offset`/`segments` select a sub-range of an open
/// curve (reference `GraphicsPath::AddCurve` / blend2d `Path::drawCurve3`,
/// `blend2d/LayerExDraw.cpp:1273-1310`). `segments == 0` means "every
/// segment of the open curve" (`numberOfSegments` defaults to
/// `ps.size() - 1`, `:1279-1280`); callers must range-check explicit
/// values the way the reference does (`:1284-1286`).
///
/// `start` is the current point of an open figure: the first segment then
/// starts there instead of at `points[offset]`, exactly like the reference
/// `cubicTo` that follows the `if(!figureStarted) moveTo(…)` guard
/// (`:1285-1307`).
pub(super) fn cardinal_spline(
    points: &[(f64, f64)],
    closed: bool,
    tension: f64,
    offset: usize,
    segments: usize,
) -> Vec<(f64, f64)> {
    cardinal_spline_from(points, closed, tension, offset, segments, None)
}

fn cardinal_spline_from(
    points: &[(f64, f64)],
    closed: bool,
    tension: f64,
    offset: usize,
    segments: usize,
    start: Option<(f64, f64)>,
) -> Vec<(f64, f64)> {
    let n = points.len();
    if n < 2 {
        return points.to_vec();
    }
    let at = |i: isize| -> (f64, f64) {
        if closed {
            let wrapped = i.rem_euclid(n as isize) as usize;
            points[wrapped]
        } else {
            let clamped = i.clamp(0, n as isize - 1) as usize;
            points[clamped]
        }
    };
    let (first, last) = if closed {
        (0, n)
    } else {
        let start_index = offset.min(n.saturating_sub(1));
        let end = if segments == 0 {
            // "All segments": `numberOfSegments` defaults to `size - 1`,
            // i.e. the loop runs `i in 0..size - 1` (`blend2d/LayerExDraw.cpp:
            // 1279-1280, 1301-1307`).
            start_index + (n - 1 - start_index)
        } else {
            (start_index + segments).min(n.saturating_sub(1))
        };
        (start_index, end)
    };
    let mut out = Vec::new();
    if first > last {
        return out;
    }
    match start {
        // Appending to an open figure: the figure already holds the current
        // point, so the first segment starts there (reference `cubicTo`
        // without a preceding `moveTo`).
        Some(current) if !closed => {
            let mut current = current;
            for i in first..last {
                let p0 = at(i as isize - 1);
                let p1 = at(i as isize);
                let p2 = at(i as isize + 1);
                let p3 = at(i as isize + 2);
                let t = tension / 3.0;
                let c1 = (p1.0 + (p2.0 - p0.0) * t, p1.1 + (p2.1 - p0.1) * t);
                let c2 = (p2.0 - (p3.0 - p1.0) * t, p2.1 - (p3.1 - p1.1) * t);
                let flat = flatten_cubic(current, c1, c2, p2, 12);
                out.extend(flat.into_iter().skip(1));
                current = p2;
            }
            out
        }
        _ => {
            out.push(points[first]);
            for i in first..last {
                let p0 = at(i as isize - 1);
                let p1 = at(i as isize);
                let p2 = at(i as isize + 1);
                let p3 = at(i as isize + 2);
                let t = tension / 3.0;
                let c1 = (p1.0 + (p2.0 - p0.0) * t, p1.1 + (p2.1 - p0.1) * t);
                let c2 = (p2.0 - (p3.0 - p1.0) * t, p2.1 - (p3.1 - p1.1) * t);
                let flat = flatten_cubic(p1, c1, c2, p2, 12);
                out.extend(flat.into_iter().skip(1));
            }
            out
        }
    }
}

/// A cubic Bézier chain (reference `Path::drawBeziers`,
/// `blend2d/LayerExDraw.cpp:1186-1207`): the first point is the start,
/// then every group of three points is control, control, end. The reference
/// silently ignores a point count that is below 4 or not `3n + 1`
/// (`:1190-1191`) — an invalid chain adds *nothing*.
///
/// `start` is the current point of an open figure: the first curve then
/// starts there and `points[0]` is ignored, exactly like the reference
/// `cubicTo` guard that skips the `moveTo` (`:1193-1195`).
pub(super) fn beziers(points: &[(f64, f64)]) -> Vec<(f64, f64)> {
    beziers_from(points, None)
}

fn beziers_from(points: &[(f64, f64)], start: Option<(f64, f64)>) -> Vec<(f64, f64)> {
    if points.len() < 4 || !(points.len() - 1).is_multiple_of(3) {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut current = match start {
        Some(current) => current,
        None => {
            out.push(points[0]);
            points[0]
        }
    };
    let mut i = 1;
    while i + 2 < points.len() {
        let flat = flatten_cubic(current, points[i], points[i + 1], points[i + 2], 12);
        out.extend(flat.into_iter().skip(1));
        current = points[i + 2];
        i += 3;
    }
    out
}

/// The current figure's last point — the `moveTo`/`lineTo` cursor the
/// reference connects from.
fn cursor(inst: &PathInst) -> Option<(f64, f64)> {
    inst.data
        .figures
        .last()
        .filter(|figure| !figure.closed)
        .and_then(|figure| figure.points.last().copied())
}

/// `Path` payload: the flattened path geometry.
pub(super) struct PathInst {
    pub(super) data: PathData,
}

/// The components a construction installs on a new `Path`.
fn make_payload(_arguments: &[Variant]) -> Result<PathInst, ObjectError> {
    Ok(PathInst {
        data: PathData::default(),
    })
}

/// The payload cell behind an instance of this class.
fn payload_cell(instance: &dyn NativeObject) -> Result<&RefCell<PathInst>, ObjectError> {
    instance
        .payload()
        .downcast_ref::<RefCell<PathInst>>()
        .ok_or(ObjectError::InvalidObject)
}

/// `startFigure()` installs an empty placeholder for the next primitive to
/// connect to.
fn start_figure(inst: &mut PathInst) -> Result<Variant, ObjectError> {
    if !matches!(inst.data.figures.last(), Some(figure) if !figure.closed) {
        inst.data.figures.push(Figure::default());
    }
    Ok(Variant::Void)
}

/// `closeFigure()` closes the current figure.
fn close_figure(inst: &mut PathInst) -> Result<Variant, ObjectError> {
    if let Some(last) = inst.data.figures.last_mut()
        && !last.closed
    {
        last.closed = true;
    }
    Ok(Variant::Void)
}

/// One scalar-parameter primitive: NCB requires the reference parameter count
/// and every coordinate converts with `AsReal`.
macro_rules! path_scalar_method {
    ($name:ident, $arity:expr, $closed:expr, $expr:expr) => {
        fn $name(inst: &mut PathInst, arguments: &[Variant]) -> Result<Variant, ObjectError> {
            if arguments.len() < $arity {
                return Err(engine_error(concat!(
                    "Path.",
                    stringify!($name),
                    " requires ",
                    stringify!($arity),
                    " arguments"
                )));
            }
            let build: fn(&[Variant]) -> Result<Vec<(f64, f64)>, ObjectError> = $expr;
            let points = build(arguments)
                .map_err(|error| engine_error(format!("Path.{}: {error}", stringify!($name))))?;
            if $closed {
                inst.data.push_closed(points);
            } else {
                inst.data.extend(points);
            }
            Ok(Variant::Void)
        }
    };
}

/// The real parameters of a scalar primitive.
fn reals<const N: usize>(a: &[Variant]) -> Result<[f64; N], String> {
    let mut out = [0.0f64; N];
    for (slot, value) in out.iter_mut().zip(a.iter()) {
        *slot = match value {
            Variant::Integer(number) => *number as f64,
            Variant::Real(number) => *number,
            Variant::String(text) => crate::natives::system::tjs_string_to_real(&text.to_string()),
            Variant::Void => 0.0,
            Variant::Octet(_) | Variant::Object(_) => {
                return Err("the argument is not a number".to_string());
            }
        };
    }
    Ok(out)
}

path_scalar_method!(draw_line, 4, false, |a| {
    let p = reals::<4>(a).map_err(engine_error)?;
    Ok(vec![(p[0], p[1]), (p[2], p[3])])
});

path_scalar_method!(draw_rectangle, 4, true, |a| {
    let p = reals::<4>(a).map_err(engine_error)?;
    let (x, y, w, h) = (p[0], p[1], p[2], p[3]);
    Ok(vec![(x, y), (x + w, y), (x + w, y + h), (x, y + h)])
});

path_scalar_method!(draw_ellipse, 4, true, |a| {
    let p = reals::<4>(a).map_err(engine_error)?;
    Ok(flatten_arc(p[0], p[1], p[2], p[3], 0.0, 360.0))
});

/// `drawArc` appends the arc to the current figure.
fn draw_arc(inst: &mut PathInst, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    if arguments.len() < 6 {
        return Err(engine_error("Path.drawArc requires 6 arguments"));
    }
    let p =
        reals::<6>(arguments).map_err(|error| engine_error(format!("Path.drawArc: {error}")))?;
    inst.data
        .extend(flatten_arc(p[0], p[1], p[2], p[3], p[4], p[5]));
    Ok(Variant::Void)
}

/// `drawPie` appends the arc and the centre as a closed figure.
fn draw_pie(inst: &mut PathInst, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    if arguments.len() < 6 {
        return Err(engine_error("Path.drawPie requires 6 arguments"));
    }
    let p =
        reals::<6>(arguments).map_err(|error| engine_error(format!("Path.drawPie: {error}")))?;
    let (x, y, w, h) = (p[0], p[1], p[2], p[3]);
    let mut points = flatten_arc(x, y, w, h, p[4], p[5]);
    points.push((x + w / 2.0, y + h / 2.0));
    inst.data.push_closed(points);
    Ok(Variant::Void)
}

/// `drawBezier` starts a new figure only when none is open.
fn draw_bezier(inst: &mut PathInst, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    if arguments.len() < 8 {
        return Err(engine_error("Path.drawBezier requires 8 arguments"));
    }
    let p =
        reals::<8>(arguments).map_err(|error| engine_error(format!("Path.drawBezier: {error}")))?;
    let (p0, c1, c2, p3) = ((p[0], p[1]), (p[2], p[3]), (p[4], p[5]), (p[6], p[7]));
    match cursor(inst) {
        Some(current) => {
            let flat = flatten_cubic(current, c1, c2, p3, 24);
            inst.data.extend(flat.into_iter().skip(1).collect());
        }
        None => inst.data.extend(flatten_cubic(p0, c1, c2, p3, 24)),
    }
    Ok(Variant::Void)
}

/// `drawBeziers(points)` requires a chain of `3n + 1` points.
fn draw_beziers(inst: &mut PathInst, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let Some(value) = arguments.first() else {
        return Err(engine_error("Path.drawBeziers requires 1 argument"));
    };
    let points = points_like(value, "Path.drawBeziers")
        .map_err(|_| engine_error("Path.drawBeziers: invalid points"))?;
    let points = beziers_from(&points, cursor(inst));
    inst.data.extend(points);
    Ok(Variant::Void)
}

/// `drawLines(points)` extends the current figure.
fn draw_lines(inst: &mut PathInst, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let Some(value) = arguments.first() else {
        return Err(engine_error("Path.drawLines requires 1 argument"));
    };
    let points = points_like(value, "Path.drawLines")
        .map_err(|_| engine_error("Path.drawLines: invalid points"))?;
    inst.data.extend(points);
    Ok(Variant::Void)
}

/// `drawPolygon(points)` always stands alone as a closed figure.
fn draw_polygon(inst: &mut PathInst, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let Some(value) = arguments.first() else {
        return Err(engine_error("Path.drawPolygon requires 1 argument"));
    };
    let points = points_like(value, "Path.drawPolygon")
        .map_err(|_| engine_error("Path.drawPolygon: invalid points"))?;
    inst.data.push_closed(points);
    Ok(Variant::Void)
}

/// `drawRectangles(rects)` adds one closed figure per rectangle.
fn draw_rectangles(inst: &mut PathInst, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let Some(value) = arguments.first() else {
        return Err(engine_error("Path.drawRectangles requires 1 argument"));
    };
    let rects = rects_like(value, "Path.drawRectangles")
        .map_err(|_| engine_error("Path.drawRectangles: invalid rectangles"))?;
    for (x, y, w, h) in rects {
        inst.data
            .push_closed(vec![(x, y), (x + w, y), (x + w, y + h), (x, y + h)]);
    }
    Ok(Variant::Void)
}

/// One cardinal-spline primitive, with the range guard.
macro_rules! path_curve_method {
    ($name:ident, $arity:expr, $closed:expr, $extract:expr) => {
        fn $name(inst: &mut PathInst, arguments: &[Variant]) -> Result<Variant, ObjectError> {
            if arguments.len() < $arity {
                return Err(engine_error(concat!(
                    "Path.",
                    stringify!($name),
                    " requires ",
                    stringify!($arity),
                    " arguments"
                )));
            }
            let points = points_like(&arguments[0], "Path curve")
                .map_err(|_| engine_error("Path curve: invalid points"))?;
            let extract: fn(&[Variant]) -> Result<(i64, i64, f64), String> = $extract;
            let (offset, segments, tension) = extract(arguments)
                .map_err(|error| engine_error(format!("Path.{}: {error}", stringify!($name))))?;
            if $closed {
                let curve = cardinal_spline_from(&points, true, tension, 0, 0, None);
                inst.data.push_closed(curve);
            } else {
                let size = points.len() as i64;
                if size >= 2 {
                    let segments = if segments < 0 { size - 1 } else { segments };
                    if offset >= 0 && offset + segments < size {
                        let start = cursor(inst);
                        if segments > 0 {
                            let curve = cardinal_spline_from(
                                &points,
                                false,
                                tension,
                                usize::try_from(offset)
                                    .map_err(|_| engine_error("Path curve: invalid offset"))?,
                                usize::try_from(segments).map_err(|_| {
                                    engine_error("Path curve: invalid segment count")
                                })?,
                                start,
                            );
                            inst.data.extend(curve);
                        }
                    }
                }
            }
            Ok(Variant::Void)
        }
    };
}

path_curve_method!(draw_curve, 1, false, |_a: &[Variant]| Ok((0, -1, 0.5)));
path_curve_method!(draw_curve2, 2, false, |a: &[Variant]| {
    Ok((
        0,
        -1,
        strict_real(&a[1], "Path.drawCurve2").map_err(|error| error.to_string())?,
    ))
});
path_curve_method!(draw_curve3, 4, false, |a: &[Variant]| {
    let offset = strict_integer(&a[1], "Path.drawCurve3").map_err(|error| error.to_string())?;
    let segments = strict_integer(&a[2], "Path.drawCurve3").map_err(|error| error.to_string())?;
    let tension = strict_real(&a[3], "Path.drawCurve3").map_err(|error| error.to_string())?;
    Ok((offset, segments, tension))
});
path_curve_method!(draw_closed_curve, 1, true, |_a: &[Variant]| Ok((
    0, -1, 0.5
)));
path_curve_method!(draw_closed_curve2, 2, true, |a: &[Variant]| {
    Ok((
        0,
        -1,
        strict_real(&a[1], "Path.drawClosedCurve2").map_err(|error| error.to_string())?,
    ))
});

/// The one member table `Path` publishes.
fn path_class() -> Rc<NativeClass> {
    let mut table: Vec<(&'static str, MemberFn)> = Vec::new();

    table.push((
        "startFigure",
        native_seam::refused_instance(|data: &mut PathInst, _arguments, _objthis| {
            start_figure(data)
        }),
    ));
    table.push((
        "closeFigure",
        native_seam::refused_instance(|data: &mut PathInst, _arguments, _objthis| {
            close_figure(data)
        }),
    ));
    table.push((
        "drawArc",
        native_seam::refused_instance(|data: &mut PathInst, arguments, _objthis| {
            draw_arc(data, arguments)
        }),
    ));
    table.push((
        "drawPie",
        native_seam::refused_instance(|data: &mut PathInst, arguments, _objthis| {
            draw_pie(data, arguments)
        }),
    ));
    table.push((
        "drawBezier",
        native_seam::refused_instance(|data: &mut PathInst, arguments, _objthis| {
            draw_bezier(data, arguments)
        }),
    ));
    table.push((
        "drawBeziers",
        native_seam::refused_instance(|data: &mut PathInst, arguments, _objthis| {
            draw_beziers(data, arguments)
        }),
    ));
    table.push((
        "drawClosedCurve",
        native_seam::refused_instance(|data: &mut PathInst, arguments, _objthis| {
            draw_closed_curve(data, arguments)
        }),
    ));
    table.push((
        "drawClosedCurve2",
        native_seam::refused_instance(|data: &mut PathInst, arguments, _objthis| {
            draw_closed_curve2(data, arguments)
        }),
    ));
    table.push((
        "drawCurve",
        native_seam::refused_instance(|data: &mut PathInst, arguments, _objthis| {
            draw_curve(data, arguments)
        }),
    ));
    table.push((
        "drawCurve2",
        native_seam::refused_instance(|data: &mut PathInst, arguments, _objthis| {
            draw_curve2(data, arguments)
        }),
    ));
    table.push((
        "drawCurve3",
        native_seam::refused_instance(|data: &mut PathInst, arguments, _objthis| {
            draw_curve3(data, arguments)
        }),
    ));
    table.push((
        "drawEllipse",
        native_seam::refused_instance(|data: &mut PathInst, arguments, _objthis| {
            draw_ellipse(data, arguments)
        }),
    ));
    table.push((
        "drawLine",
        native_seam::refused_instance(|data: &mut PathInst, arguments, _objthis| {
            draw_line(data, arguments)
        }),
    ));
    table.push((
        "drawLines",
        native_seam::refused_instance(|data: &mut PathInst, arguments, _objthis| {
            draw_lines(data, arguments)
        }),
    ));
    table.push((
        "drawPolygon",
        native_seam::refused_instance(|data: &mut PathInst, arguments, _objthis| {
            draw_polygon(data, arguments)
        }),
    ));
    table.push((
        "drawRectangle",
        native_seam::refused_instance(|data: &mut PathInst, arguments, _objthis| {
            draw_rectangle(data, arguments)
        }),
    ));
    table.push((
        "drawRectangles",
        native_seam::refused_instance(|data: &mut PathInst, arguments, _objthis| {
            draw_rectangles(data, arguments)
        }),
    ));
    table.push(("finalize", native_seam::finalizer()));

    let class = NativeClass::new(
        "Path",
        Rc::new(()),
        table,
        Some(Rc::new(|class, arguments| {
            let receiver: Rc<dyn Dispatch> =
                NativeInstance::new(class, "Path", make_payload(arguments)?);
            native_seam::class_named_constructor(class, &receiver, make_payload)?;
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    );
    class.set_base_constructor(|class, receiver| {
        let instance = NativeInstance::new(class, "Path", make_payload(&[])?);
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

/// Register the `Path` class.
pub(super) fn register_class(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    let class = path_class();
    super::appearance::layer_ex_classes(ctx).path = Some(Rc::downgrade(&class));
    ctx.register_rust_class(class)
}
