//! The geometry value classes exposed by the `layerExDraw` plugin:
//! `PointF` and `RectF`.
//!
//! Each class owns one Rust member table. The class object and the objects it
//! creates read the same table, and each object carries its components in its
//! own payload.

use std::cell::RefCell;
use std::rc::{Rc, Weak};

use tjs::native_seam::{self, MemberFn, NativeClass, NativeInstance, NativeObject};
use tjs::vm::runtime::object::{Dispatch, MemberFlags, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};

use crate::natives::system::tjs_string_to_real;
use crate::{CompatCtx, CompatError};

/// A class handle a table member uses to make another object of that class.
type ClassHandle = Rc<RefCell<Option<Weak<NativeClass>>>>;

/// One member of a table.
type Member = (&'static str, MemberFn);

/// The failure for a script-visible conversion.
fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

/// The write a class object answers for an instance value member.
fn class_only() -> ObjectError {
    ObjectError::CallNotServed
}

/// The class behind a handle filled after the class table was built.
fn class_from(handle: &ClassHandle) -> Result<Rc<NativeClass>, ObjectError> {
    handle
        .borrow()
        .as_ref()
        .and_then(|weak| weak.upgrade())
        .ok_or(ObjectError::InvalidObject)
}

/// The Rust instance behind an argument object, including an engine proxy.
fn instance_for(class: &NativeClass, object: &dyn Dispatch) -> Option<Rc<dyn NativeObject>> {
    if let Some(instance) = class.instance_for_lookup(Some(object)) {
        return Some(instance);
    }
    let member = object.rust_member(&TjsString::from(class.name()))?;
    let Variant::Object(closure) = member else {
        return None;
    };
    let receiver = closure.objthis()?;
    class.instance_for_lookup(Some(receiver.as_ref()))
}

/// Whether `object` is the instance whose payload is `current`.
fn same_payload<P: 'static>(class: &NativeClass, object: &Rc<dyn Dispatch>, current: &P) -> bool {
    let Some(instance) = instance_for(class, object.as_ref()) else {
        return false;
    };
    let Some(cell) = instance.payload().downcast_ref::<RefCell<P>>() else {
        return false;
    };
    std::ptr::eq(cell.as_ptr() as *const P, current)
}

/// One argument converted with the value class's number conversion.
fn real(value: &Variant, what: &str) -> Result<f64, ObjectError> {
    match value {
        Variant::Integer(number) => Ok(*number as f64),
        Variant::Real(number) => Ok(*number),
        Variant::Void => Ok(0.0),
        Variant::String(text) => Ok(tjs_string_to_real(&text.to_string())),
        Variant::Octet(_) | Variant::Object(_) => Err(engine_error(format!(
            "{what}: the argument is not a number"
        ))),
    }
}

/// A named numeric member of an object argument.
fn numeric_component(
    object: &dyn Dispatch,
    name: &'static str,
    objthis: Option<&dyn Dispatch>,
    what: &str,
) -> Result<f64, ObjectError> {
    let value = object
        .prop_get(&TjsString::from(name), MemberFlags::MUST_EXIST, objthis)
        .map_err(|error| engine_error(format!("{what}: cannot read {name}: {error}")))?;
    match value {
        Variant::Integer(number) => Ok(number as f64),
        Variant::Real(number) => Ok(number),
        Variant::String(text) => text
            .to_string()
            .parse::<f64>()
            .map_err(|error| engine_error(format!("{what}: {name} is not numeric: {error}"))),
        Variant::Void | Variant::Octet(_) | Variant::Object(_) => {
            Err(engine_error(format!("{what}: {name} is not numeric")))
        }
    }
}

/// The length of an array argument, when it declares an integer count.
fn array_count(object: &dyn Dispatch, objthis: Option<&dyn Dispatch>) -> Option<i64> {
    match object.prop_get(&TjsString::from("count"), MemberFlags::NONE, objthis) {
        Ok(Variant::Integer(count)) if count >= 0 => Some(count),
        _ => None,
    }
}

/// The object behind an argument, when the argument is an object.
fn object_arg(value: &Variant) -> Option<Rc<dyn Dispatch>> {
    match value {
        Variant::Object(closure) => closure.object().cloned(),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// PointF
// ---------------------------------------------------------------------------

/// The two components one `PointF` owns.
#[derive(Clone, Copy, Default)]
struct PointInst {
    x: f64,
    y: f64,
}

/// The components a construction installs on a new `PointF`.
fn point_payload(arguments: &[Variant]) -> Result<PointInst, ObjectError> {
    if arguments.len() < 2 {
        return Err(engine_error("PointF requires 2 arguments"));
    }
    Ok(PointInst {
        x: real(&arguments[0], "PointF")?,
        y: real(&arguments[1], "PointF")?,
    })
}

/// A point-shaped argument: an array, a point-like object, or the default.
fn point_like(
    value: &Variant,
    class: &NativeClass,
    current: Option<&PointInst>,
    what: &str,
    objthis: Option<&dyn Dispatch>,
) -> Result<PointInst, ObjectError> {
    let Some(object) = object_arg(value) else {
        return Ok(PointInst::default());
    };
    if let Some(current) = current
        && same_payload(class, &object, current)
    {
        return Ok(*current);
    }
    if array_count(object.as_ref(), objthis).is_some_and(|count| count >= 2) {
        Ok(PointInst {
            x: numeric_component(object.as_ref(), "0", objthis, what)?,
            y: numeric_component(object.as_ref(), "1", objthis, what)?,
        })
    } else {
        Ok(PointInst {
            x: numeric_component(object.as_ref(), "x", objthis, what)?,
            y: numeric_component(object.as_ref(), "y", objthis, what)?,
        })
    }
}

/// The one class object and member table `PointF` publishes.
fn pointf_class() -> (Rc<NativeClass>, ClassHandle) {
    let handle: ClassHandle = Rc::new(RefCell::new(None));
    let mut table: Vec<Member> = vec![
        (
            "x",
            native_seam::property::<PointInst>(
                |data| Ok(Variant::Real(data.x)),
                Some(|data: &mut PointInst, value: &Variant| {
                    data.x = real(value, "PointF.x")?;
                    Ok(Variant::Void)
                }),
                class_only,
            ),
        ),
        (
            "y",
            native_seam::property::<PointInst>(
                |data| Ok(Variant::Real(data.y)),
                Some(|data: &mut PointInst, value: &Variant| {
                    data.y = real(value, "PointF.y")?;
                    Ok(Variant::Void)
                }),
                class_only,
            ),
        ),
        ("finalize", native_seam::finalizer()),
    ];

    let class_handle = Rc::clone(&handle);
    table.push((
        "Equals",
        native_seam::refused_instance(move |data: &mut PointInst, arguments, objthis| {
            let value = arguments
                .first()
                .ok_or_else(|| engine_error("PointF.Equals requires 1 argument"))?;
            let class = class_from(&class_handle)?;
            let other = point_like(value, &class, Some(&*data), "PointF.Equals", objthis)?;
            Ok(Variant::Integer(i64::from(
                data.x == other.x && data.y == other.y,
            )))
        }),
    ));

    let class = NativeClass::new(
        "PointF",
        Rc::new(()),
        table,
        Some(Rc::new(|class, arguments| {
            let receiver: Rc<dyn Dispatch> =
                NativeInstance::new(class, "PointF", point_payload(arguments)?);
            native_seam::class_named_constructor(class, &receiver, point_payload)?;
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    );
    *handle.borrow_mut() = Some(Rc::downgrade(&class));

    class.set_base_constructor(|class, receiver| {
        let instance = NativeInstance::new(class, "PointF", PointInst::default());
        let native: Rc<dyn NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        class.install_named_constructor(receiver, |arguments, instance| {
            let cell = instance
                .payload()
                .downcast_ref::<RefCell<PointInst>>()
                .ok_or(ObjectError::InvalidObject)?;
            *cell.borrow_mut() = point_payload(arguments)?;
            Ok(Variant::Void)
        })?;
        Ok(Some(instance))
    });
    (class, handle)
}

// ---------------------------------------------------------------------------
// RectF
// ---------------------------------------------------------------------------

/// The four components one `RectF` owns.
#[derive(Clone, Copy, Default)]
struct RectInst {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl RectInst {
    /// The bounding rectangle of two rectangles.
    fn union(self, other: Self) -> Self {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let right = (self.x + self.w).max(other.x + other.w);
        let bottom = (self.y + self.h).max(other.y + other.h);
        Self {
            x,
            y,
            w: right - x,
            h: bottom - y,
        }
    }

    /// Whether either extent is non-positive.
    fn is_empty(self) -> bool {
        self.w <= 0.0 || self.h <= 0.0
    }

    /// Whether the two rectangles overlap.
    fn intersects(self, other: Self) -> bool {
        !(other.x > self.x + self.w
            || other.x + other.w < self.x
            || other.y > self.y + self.h
            || other.y + other.h < self.y)
    }

    /// Grow the rectangle on every side.
    fn inflate(&mut self, dw: f64, dh: f64) {
        self.x -= dw;
        self.y -= dh;
        self.w += dw * 2.0;
        self.h += dh * 2.0;
    }

    /// Move the origin and keep the extents.
    fn offset(&mut self, dx: f64, dy: f64) {
        self.x += dx;
        self.y += dy;
    }
}

/// The components a construction installs on a new `RectF`.
fn rect_payload(arguments: &[Variant]) -> Result<RectInst, ObjectError> {
    if arguments.len() < 4 {
        return Err(engine_error("RectF requires 4 arguments"));
    }
    Ok(RectInst {
        x: real(&arguments[0], "RectF")?,
        y: real(&arguments[1], "RectF")?,
        w: real(&arguments[2], "RectF")?,
        h: real(&arguments[3], "RectF")?,
    })
}

/// A rectangle-shaped argument: an array, a rectangle-like object, or the
/// default. A receiver passed alongside its payload answers directly, so a
/// method never borrows the payload it already holds.
fn rect_like(
    value: &Variant,
    class: &NativeClass,
    current: Option<&RectInst>,
    what: &str,
    objthis: Option<&dyn Dispatch>,
) -> Result<RectInst, ObjectError> {
    let Some(object) = object_arg(value) else {
        return Ok(RectInst::default());
    };
    if let Some(current) = current
        && same_payload(class, &object, current)
    {
        return Ok(*current);
    }
    if array_count(object.as_ref(), objthis).is_some_and(|count| count >= 4) {
        Ok(RectInst {
            x: numeric_component(object.as_ref(), "0", objthis, what)?,
            y: numeric_component(object.as_ref(), "1", objthis, what)?,
            w: numeric_component(object.as_ref(), "2", objthis, what)?,
            h: numeric_component(object.as_ref(), "3", objthis, what)?,
        })
    } else {
        Ok(RectInst {
            x: numeric_component(object.as_ref(), "x", objthis, what)?,
            y: numeric_component(object.as_ref(), "y", objthis, what)?,
            w: numeric_component(object.as_ref(), "width", objthis, what)?,
            h: numeric_component(object.as_ref(), "height", objthis, what)?,
        })
    }
}

/// The payload of a resolved `RectF` instance.
fn rect_cell(instance: &dyn NativeObject) -> Result<&RefCell<RectInst>, ObjectError> {
    instance
        .payload()
        .downcast_ref::<RefCell<RectInst>>()
        .ok_or(ObjectError::InvalidObject)
}

/// The object a method hands back.
fn rect_object(class: &Rc<NativeClass>, data: RectInst) -> Variant {
    let receiver: Rc<dyn Dispatch> = NativeInstance::new(class, "RectF", data);
    Variant::Object(Closure::bound(receiver))
}

/// The object a `location` read hands back.
fn point_object(class: &Rc<NativeClass>, data: PointInst) -> Variant {
    let receiver: Rc<dyn Dispatch> = NativeInstance::new(class, "PointF", data);
    Variant::Object(Closure::bound(receiver))
}

/// Require at least `count` arguments.
fn require(arguments: &[Variant], count: usize, member: &str) -> Result<(), ObjectError> {
    if arguments.len() < count {
        return Err(engine_error(format!(
            "RectF.{member}: {count} arguments required"
        )));
    }
    Ok(())
}

/// The one class object and member table `RectF` publishes.
fn rectf_class(pointf: &ClassHandle) -> Rc<NativeClass> {
    let handle: ClassHandle = Rc::new(RefCell::new(None));
    let mut table: Vec<Member> = Vec::new();

    type RectGet = fn(&RectInst) -> f64;
    type RectSet = fn(&mut RectInst, f64);
    let components: [(&'static str, RectGet, RectSet); 4] = [
        ("x", |data| data.x, |data, value| data.x = value),
        ("y", |data| data.y, |data, value| data.y = value),
        ("width", |data| data.w, |data, value| data.w = value),
        ("height", |data| data.h, |data, value| data.h = value),
    ];
    for (name, get, set) in components {
        table.push((
            name,
            native_seam::property::<RectInst>(
                move |data| Ok(Variant::Real(get(data))),
                Some(move |data: &mut RectInst, value: &Variant| {
                    set(data, real(value, &format!("RectF.{name}"))?);
                    Ok(Variant::Void)
                }),
                class_only,
            ),
        ));
    }

    type EdgeGet = fn(&RectInst) -> f64;
    let edges: [(&'static str, EdgeGet); 4] = [
        ("left", |data| data.x),
        ("top", |data| data.y),
        ("right", |data| data.x + data.w),
        ("bottom", |data| data.y + data.h),
    ];
    for (name, get) in edges {
        table.push((
            name,
            native_seam::property::<RectInst>(
                move |data| Ok(Variant::Real(get(data))),
                None::<fn(&mut RectInst, &Variant) -> Result<Variant, ObjectError>>,
                class_only,
            ),
        ));
    }

    let point_handle = Rc::clone(pointf);
    table.push((
        "location",
        native_seam::property::<RectInst>(
            move |data| {
                Ok(point_object(
                    &class_from(&point_handle)?,
                    PointInst {
                        x: data.x,
                        y: data.y,
                    },
                ))
            },
            None::<fn(&mut RectInst, &Variant) -> Result<Variant, ObjectError>>,
            class_only,
        ),
    ));

    let bounds_handle = Rc::clone(&handle);
    table.push((
        "bounds",
        native_seam::property::<RectInst>(
            move |data| Ok(rect_object(&class_from(&bounds_handle)?, *data)),
            None::<fn(&mut RectInst, &Variant) -> Result<Variant, ObjectError>>,
            class_only,
        ),
    ));

    table.push(("finalize", native_seam::finalizer()));

    let clone_handle = Rc::clone(&handle);
    table.push((
        "Clone",
        native_seam::refused_instance(move |data: &mut RectInst, _arguments, _objthis| {
            Ok(rect_object(&class_from(&clone_handle)?, *data))
        }),
    ));

    let equals_handle = Rc::clone(&handle);
    table.push((
        "Equals",
        native_seam::refused_instance(move |data: &mut RectInst, arguments, objthis| {
            let value = arguments
                .first()
                .ok_or_else(|| engine_error("RectF.Equals requires 1 argument"))?;
            let class = class_from(&equals_handle)?;
            let other = rect_like(value, &class, Some(&*data), "RectF.Equals", objthis)?;
            Ok(Variant::Integer(i64::from(
                data.x == other.x && data.y == other.y && data.w == other.w && data.h == other.h,
            )))
        }),
    ));

    table.push((
        "Inflate",
        native_seam::refused_instance(|data: &mut RectInst, arguments, _objthis| {
            require(arguments, 2, "Inflate")?;
            let dw = real(&arguments[0], "RectF.Inflate")?;
            let dh = real(&arguments[1], "RectF.Inflate")?;
            data.inflate(dw, dh);
            Ok(Variant::Void)
        }),
    ));

    let inflate_point_handle = Rc::clone(pointf);
    table.push((
        "InflatePoint",
        native_seam::refused_instance(move |data: &mut RectInst, arguments, objthis| {
            let value = arguments
                .first()
                .ok_or_else(|| engine_error("RectF.InflatePoint requires 1 argument"))?;
            let class = class_from(&inflate_point_handle)?;
            let point = point_like(value, &class, None, "RectF.InflatePoint", objthis)?;
            data.inflate(point.x, point.y);
            Ok(Variant::Void)
        }),
    ));

    let intersects_handle = Rc::clone(&handle);
    table.push((
        "IntersectsWith",
        native_seam::refused_instance(move |data: &mut RectInst, arguments, objthis| {
            let value = arguments
                .first()
                .ok_or_else(|| engine_error("RectF.IntersectsWith requires 1 argument"))?;
            let class = class_from(&intersects_handle)?;
            let other = rect_like(value, &class, Some(&*data), "RectF.IntersectsWith", objthis)?;
            Ok(Variant::Integer(i64::from(data.intersects(other))))
        }),
    ));

    table.push((
        "IsEmptyArea",
        native_seam::refused_instance(|data: &mut RectInst, _arguments, _objthis| {
            Ok(Variant::Integer(i64::from(data.is_empty())))
        }),
    ));

    table.push((
        "Offset",
        native_seam::refused_instance(|data: &mut RectInst, arguments, _objthis| {
            require(arguments, 2, "Offset")?;
            let dx = real(&arguments[0], "RectF.Offset")?;
            let dy = real(&arguments[1], "RectF.Offset")?;
            data.offset(dx, dy);
            Ok(Variant::Void)
        }),
    ));

    let union_handle = Rc::clone(&handle);
    table.push((
        "Union",
        native_seam::static_member(move |class, arguments, objthis| {
            if let Some(receiver) = objthis.and_then(|object| instance_for(class, object)) {
                let cell = rect_cell(receiver.as_ref())?;
                let this = *cell.borrow();
                let result = match arguments.len() {
                    0 => this,
                    1 => this.union(rect_like(
                        &arguments[0],
                        class,
                        Some(&this),
                        "RectF.Union",
                        objthis,
                    )?),
                    2 => rect_like(&arguments[0], class, None, "RectF.Union", objthis)?.union(
                        rect_like(&arguments[1], class, None, "RectF.Union", objthis)?,
                    ),
                    _ => return Err(engine_error("RectF.Union accepts at most two rectangles")),
                };
                return Ok(rect_object(&class_from(&union_handle)?, result));
            }

            if arguments.len() < 3 {
                return Err(engine_error("RectF.Union requires 3 arguments"));
            }
            let target = match &arguments[0] {
                Variant::Object(closure) => closure
                    .object()
                    .ok_or_else(|| engine_error("RectF.Union: the target is not an object"))?,
                _ => {
                    return Err(engine_error(
                        "RectF.Union: the first argument must be a RectF",
                    ));
                }
            };
            let a = rect_like(&arguments[1], class, None, "RectF.Union", objthis)?;
            let b = rect_like(&arguments[2], class, None, "RectF.Union", objthis)?;
            let result = a.union(b);
            for (name, value) in [
                ("x", result.x),
                ("y", result.y),
                ("width", result.w),
                ("height", result.h),
            ] {
                target
                    .prop_set(
                        &TjsString::from(name),
                        MemberFlags::NONE,
                        &Variant::Real(value),
                        objthis,
                    )
                    .map_err(|error| {
                        engine_error(format!("RectF.Union: cannot write {name}: {error}"))
                    })?;
            }
            Ok(Variant::Integer(1))
        }),
    ));

    let class = NativeClass::new(
        "RectF",
        Rc::new(()),
        table,
        Some(Rc::new(|class, arguments| {
            let receiver: Rc<dyn Dispatch> =
                NativeInstance::new(class, "RectF", rect_payload(arguments)?);
            native_seam::class_named_constructor(class, &receiver, rect_payload)?;
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    );
    *handle.borrow_mut() = Some(Rc::downgrade(&class));

    class.set_base_constructor(|class, receiver| {
        let instance = NativeInstance::new(class, "RectF", RectInst::default());
        let native: Rc<dyn NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        class.install_named_constructor(receiver, |arguments, instance| {
            let cell = rect_cell(instance.as_ref())?;
            *cell.borrow_mut() = rect_payload(arguments)?;
            Ok(Variant::Void)
        })?;
        Ok(Some(instance))
    });

    class
}

/// Publish both geometry classes through the Rust member-table seam.
pub(super) fn register_classes(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    let (pointf, pointf_handle) = pointf_class();
    ctx.register_rust_class(pointf)?;
    ctx.register_rust_class(rectf_class(&pointf_handle))
}
