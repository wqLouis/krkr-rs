//! The `GdiPlus.Matrix` value type.
//!
//! Reference: `reference/cpp/plugins/layerex_draw/blend2d/LayerExDraw.cpp`
//! (`MatrixConvertor`, `MatrixFactory`, `NCB_REGISTER_GDIP_SUBCLASS2(
//! GdipMatrix, MatrixConvertor)`) and `blend2d/LayerExDraw.hpp`
//! (`class GdipMatrix`). The wrapper holds a blend2d `BLMatrix2D` plus the
//! cached property values `OffsetX`/`OffsetY` report. The port models the
//! matrix with the shared [`super::draw::Mat`] affine type and replays the
//! reference's operation order and cached-value updates.
use std::cell::RefCell;
use std::rc::{Rc, Weak};

use tjs::native_seam::{self, MemberFn, NativeClass, NativeInstance, NativeObject};
use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};

use super::appearance::{
    array_count, array_element, engine_error, member, object_arg, point_like, strict_integer,
    strict_real,
};
use super::draw::Mat;
use crate::{CompatCtx, CompatError};

/// `MatrixOrderPrepend` (`reference/cpp/plugins/layerex_draw/blend2d/
/// LayerExDraw.hpp:208`).
const MATRIX_ORDER_PREPEND: i64 = 0;

/// The reference `GdipMatrix` payload (`reference/cpp/plugins/layerex_draw/
/// blend2d/LayerExDraw.hpp:418-597`): the affine core plus the cached values
/// `OffsetX`/`OffsetY` return.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct MatrixInst {
    core: Mat,
    offsetx: f64,
    offsety: f64,
    rotation: f64,
    scale: f64,
    shearx: f64,
    sheary: f64,
}

impl Default for MatrixInst {
    fn default() -> Self {
        // `GdipMatrix()` leaves `_core` at its identity default and the
        // tracked members at their in-class initializers.
        MatrixInst {
            core: Mat::IDENTITY,
            offsetx: 0.0,
            offsety: 0.0,
            rotation: 0.0,
            scale: 1.0,
            shearx: 0.0,
            sheary: 0.0,
        }
    }
}

impl MatrixInst {
    /// Reference `GdipMatrix::updateProperties`
    /// (`reference/cpp/plugins/layerex_draw/blend2d/LayerExDraw.hpp:578-593`):
    /// recompute the cached values from the core. The reference narrows the
    /// core to `float` before the scale/rotation math, which the port keeps.
    fn update_properties(&mut self) {
        let m00 = self.core.m11 as f32;
        let m01 = self.core.m12 as f32;
        let m10 = self.core.m21 as f32;
        let m11 = self.core.m22 as f32;
        self.offsetx = self.core.dx;
        self.offsety = self.core.dy;
        self.scale = f64::from(m00 * m00 + m01 * m01).sqrt();
        self.rotation = if f64::from(m00).abs() > 1e-6 {
            f64::from(m01).atan2(f64::from(m00))
        } else {
            f64::from(-m10).atan2(f64::from(m11))
        };
        self.shearx = f64::from(m10) / self.scale;
        self.sheary = f64::from(m01) / self.scale;
    }

    /// Reference `GdipMatrix::updateOffset`.
    fn update_offset(&mut self) {
        self.offsetx = self.core.dx;
        self.offsety = self.core.dy;
    }
}

/// The reference `BLMatrix2D::makeRotation` affine.
fn rotation_matrix(rad: f64) -> Mat {
    let (s, c) = rad.sin_cos();
    Mat {
        m11: c,
        m12: s,
        m21: -s,
        m22: c,
        dx: 0.0,
        dy: 0.0,
    }
}

/// The reference `BLMatrix2D::makeScaling` affine.
fn scaling_matrix(sx: f64, sy: f64) -> Mat {
    Mat {
        m11: sx,
        m22: sy,
        ..Mat::IDENTITY
    }
}

/// The reference `BLMatrix2D::invert` affine, or `None` when the
/// determinant is zero (the reference `BL_ERROR_INVALID_MATRIX`).
fn invert(matrix: &Mat) -> Option<Mat> {
    let det = matrix.m11 * matrix.m22 - matrix.m12 * matrix.m21;
    if det == 0.0 {
        return None;
    }
    let inv = 1.0 / det;
    Some(Mat {
        m11: matrix.m22 * inv,
        m12: -matrix.m12 * inv,
        m21: -matrix.m21 * inv,
        m22: matrix.m11 * inv,
        dx: (matrix.m21 * matrix.dy - matrix.m22 * matrix.dx) * inv,
        dy: (matrix.m12 * matrix.dx - matrix.m11 * matrix.dy) * inv,
    })
}

/// A class handle a table member uses to resolve another object of this class.
type ClassHandle = Rc<RefCell<Option<Weak<NativeClass>>>>;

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

/// The payload cell behind an instance of this class.
fn payload_cell(instance: &dyn NativeObject) -> Result<&RefCell<MatrixInst>, ObjectError> {
    instance
        .payload()
        .downcast_ref::<RefCell<MatrixInst>>()
        .ok_or(ObjectError::InvalidObject)
}

/// A numeric member of a plain matrix dictionary.
fn number(object: &dyn Dispatch, name: &str, what: &str) -> Result<f64, ObjectError> {
    match member(object, name) {
        Some(Variant::Integer(value)) => Ok(value as f64),
        Some(Variant::Real(value)) => Ok(value),
        _ => Err(engine_error(format!(
            "{what}: the matrix member {name} is not numeric"
        ))),
    }
}

/// `MatrixConvertor`: a native `Matrix`, an array of six reals, or an object
/// with the six element members.
fn read_matrix_arg(
    class: &NativeClass,
    value: &Variant,
    what: &str,
) -> Result<Option<Mat>, ObjectError> {
    let Some(object) = object_arg(value) else {
        return Ok(None);
    };
    if let Some(instance) = instance_for(class, object.as_ref()) {
        let cell = payload_cell(instance.as_ref())?;
        return Ok(Some(cell.borrow().core));
    }
    if array_count(object.as_ref()).is_some_and(|count| count >= 6) {
        let mut values = [0.0f64; 6];
        for (index, slot) in values.iter_mut().enumerate() {
            let element = array_element(object.as_ref(), index as i64, what)?;
            *slot = match element {
                Variant::Integer(number) => number as f64,
                Variant::Real(number) => number,
                _ => {
                    return Err(engine_error(format!(
                        "{what}: the matrix member {index} is not numeric"
                    )));
                }
            };
        }
        return Ok(Some(Mat {
            m11: values[0],
            m12: values[1],
            m21: values[2],
            m22: values[3],
            dx: values[4],
            dy: values[5],
        }));
    }
    Ok(Some(Mat {
        m11: number(object.as_ref(), "m11", what)?,
        m12: number(object.as_ref(), "m12", what)?,
        m21: number(object.as_ref(), "m21", what)?,
        m22: number(object.as_ref(), "m22", what)?,
        dx: number(object.as_ref(), "dx", what)?,
        dy: number(object.as_ref(), "dy", what)?,
    }))
}

/// The lenient `PointFConvertor`: a non-object is `PointF(0, 0)`.
fn read_point_arg(value: &Variant, what: &str) -> Result<(f64, f64), ObjectError> {
    point_like(value, what)
}

/// The components a construction installs on a new `Matrix`.
fn make_payload(arguments: &[Variant]) -> Result<MatrixInst, ObjectError> {
    match arguments.len() {
        0 => Ok(MatrixInst::default()),
        6 => {
            let mut values = [0.0f64; 6];
            for (slot, value) in values.iter_mut().zip(arguments) {
                *slot = strict_real(value, "GdiPlus.Matrix")?;
            }
            Ok(MatrixInst {
                core: Mat {
                    m11: values[0],
                    m12: values[1],
                    m21: values[2],
                    m22: values[3],
                    dx: values[4],
                    dy: values[5],
                },
                ..MatrixInst::default()
            })
        }
        _ => Err(engine_error("GdiPlus.Matrix: invalid parameter")),
    }
}

/// `Equals(other)` — exact core comparison.
fn equals(
    handle: &ClassHandle,
    data: &MatrixInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(value) = arguments.first() else {
        return Err(engine_error("GdiPlus.Matrix.Equals requires 1 argument"));
    };
    let class = class_from(handle)?;
    let other = read_matrix_arg(&class, value, "GdiPlus.Matrix.Equals")?
        .ok_or_else(|| engine_error("GdiPlus.Matrix.Equals: the argument is not a matrix"))?;
    Ok(Variant::Integer(i64::from(data.core == other)))
}

/// `Multiply(matrix, order)`.
fn multiply(
    handle: &ClassHandle,
    data: &mut MatrixInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.len() < 2 {
        return Err(engine_error("GdiPlus.Matrix.Multiply requires 2 arguments"));
    }
    let class = class_from(handle)?;
    let Some(other) = read_matrix_arg(&class, &arguments[0], "GdiPlus.Matrix.Multiply")? else {
        return Ok(Variant::Integer(2));
    };
    let order = strict_integer(&arguments[1], "GdiPlus.Matrix.Multiply")?;
    data.core = if order == MATRIX_ORDER_PREPEND {
        data.core.mul(&other)
    } else {
        other.mul(&data.core)
    };
    data.update_properties();
    Ok(Variant::Integer(0))
}

/// `RotateAt(angle, center, order)`.
fn rotate_at(data: &mut MatrixInst, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    if arguments.len() < 3 {
        return Err(engine_error("GdiPlus.Matrix.RotateAt requires 3 arguments"));
    }
    let angle = strict_real(&arguments[0], "GdiPlus.Matrix.RotateAt")?;
    let (cx, cy) = read_point_arg(&arguments[1], "GdiPlus.Matrix.RotateAt")?;
    let order = strict_integer(&arguments[2], "GdiPlus.Matrix.RotateAt")?;
    let rad = (angle * std::f64::consts::PI / 180.0) as f32;
    if order == MATRIX_ORDER_PREPEND {
        data.core = data.core.mul(&Mat::translate(-cx, -cy));
        data.core = data.core.mul(&rotation_matrix(f64::from(rad)));
        data.core = data.core.mul(&Mat::translate(cx, cy));
    } else {
        let mat = Mat::IDENTITY
            .mul(&Mat::translate(-cx, -cy))
            .mul(&rotation_matrix(f64::from(rad)))
            .mul(&Mat::translate(cx, cy));
        data.core = mat.mul(&data.core);
    }
    data.rotation += f64::from(rad);
    data.update_properties();
    Ok(Variant::Void)
}

/// The one member table `Matrix` publishes.
fn matrix_class() -> Rc<NativeClass> {
    let handle: ClassHandle = Rc::new(RefCell::new(None));
    let mut table: Vec<(&'static str, MemberFn)> = Vec::new();

    for (name, field) in [("OffsetX", 0), ("OffsetY", 1)] {
        table.push((
            name,
            native_seam::refused_instance(move |data: &mut MatrixInst, _arguments, _objthis| {
                Ok(Variant::Real(if field == 0 {
                    data.offsetx
                } else {
                    data.offsety
                }))
            }),
        ));
    }

    let equals_handle = Rc::clone(&handle);
    table.push((
        "Equals",
        native_seam::refused_instance(move |data: &mut MatrixInst, arguments, _objthis| {
            equals(&equals_handle, data, arguments)
        }),
    ));

    table.push((
        "SetElements",
        native_seam::refused_instance(|data: &mut MatrixInst, arguments, _objthis| {
            if arguments.len() < 6 {
                return Err(engine_error(
                    "GdiPlus.Matrix.SetElements requires 6 arguments",
                ));
            }
            let mut values = [0.0f64; 6];
            for (slot, value) in values.iter_mut().zip(arguments.iter().take(6)) {
                *slot = strict_real(value, "GdiPlus.Matrix.SetElements")?;
            }
            data.core = Mat {
                m11: values[0],
                m12: values[1],
                m21: values[2],
                m22: values[3],
                dx: values[4],
                dy: values[5],
            };
            data.update_properties();
            Ok(Variant::Integer(0))
        }),
    ));

    table.push((
        "GetLastStatus",
        native_seam::refused_instance(|_data: &mut MatrixInst, _arguments, _objthis| {
            Ok(Variant::Integer(0))
        }),
    ));
    table.push((
        "Invert",
        native_seam::refused_instance(|data: &mut MatrixInst, _arguments, _objthis| {
            match invert(&data.core) {
                Some(inverse) => {
                    data.core = inverse;
                    data.update_properties();
                    Ok(Variant::Integer(0))
                }
                None => Ok(Variant::Integer(2)),
            }
        }),
    ));
    table.push((
        "IsIdentity",
        native_seam::refused_instance(|data: &mut MatrixInst, _arguments, _objthis| {
            Ok(Variant::Integer(i64::from(data.core == Mat::IDENTITY)))
        }),
    ));
    table.push((
        "IsInvertible",
        native_seam::refused_instance(|data: &mut MatrixInst, _arguments, _objthis| {
            Ok(Variant::Integer(i64::from(invert(&data.core).is_some())))
        }),
    ));

    let multiply_handle = Rc::clone(&handle);
    table.push((
        "Multiply",
        native_seam::refused_instance(move |data: &mut MatrixInst, arguments, _objthis| {
            multiply(&multiply_handle, data, arguments)
        }),
    ));

    table.push((
        "Reset",
        native_seam::refused_instance(|data: &mut MatrixInst, _arguments, _objthis| {
            *data = MatrixInst::default();
            Ok(Variant::Void)
        }),
    ));

    table.push((
        "Rotate",
        native_seam::refused_instance(|data: &mut MatrixInst, arguments, _objthis| {
            if arguments.len() < 2 {
                return Err(engine_error("GdiPlus.Matrix.Rotate requires 2 arguments"));
            }
            let angle = strict_real(&arguments[0], "GdiPlus.Matrix.Rotate")?;
            let order = strict_integer(&arguments[1], "GdiPlus.Matrix.Rotate")?;
            let rad = (angle * std::f64::consts::PI / 180.0) as f32;
            data.rotation += f64::from(rad);
            if order == MATRIX_ORDER_PREPEND {
                data.core = data.core.mul(&rotation_matrix(f64::from(rad)));
            } else {
                let rotation = rotation_matrix(f64::from(rad));
                data.core = rotation.mul(&data.core);
            }
            data.update_offset();
            Ok(Variant::Void)
        }),
    ));
    table.push((
        "RotateAt",
        native_seam::refused_instance(|data: &mut MatrixInst, arguments, _objthis| {
            rotate_at(data, arguments)
        }),
    ));

    for name in ["Scale", "Shear", "Translate"] {
        table.push((
            name,
            native_seam::refused_instance(move |data: &mut MatrixInst, arguments, _objthis| {
                if arguments.len() < 3 {
                    return Err(engine_error(format!(
                        "GdiPlus.Matrix.{name} requires 3 arguments"
                    )));
                }
                let first = strict_real(&arguments[0], &format!("GdiPlus.Matrix.{name}"))?;
                let second = strict_real(&arguments[1], &format!("GdiPlus.Matrix.{name}"))?;
                let order = strict_integer(&arguments[2], &format!("GdiPlus.Matrix.{name}"))?;
                match name {
                    "Scale" => {
                        data.scale *= first.abs().max(second.abs());
                        if order == MATRIX_ORDER_PREPEND {
                            data.core = data.core.mul(&scaling_matrix(first, second));
                        } else {
                            let scaling = scaling_matrix(first, second);
                            data.core = scaling.mul(&data.core);
                        }
                    }
                    "Shear" => {
                        let shear = Mat {
                            m11: 1.0,
                            m12: second,
                            m21: first,
                            m22: 1.0,
                            dx: 0.0,
                            dy: 0.0,
                        };
                        data.shearx += first;
                        data.sheary += second;
                        if order == MATRIX_ORDER_PREPEND {
                            data.core = data.core.mul(&shear);
                        } else {
                            data.core = shear.mul(&data.core);
                        }
                    }
                    _ => {
                        data.offsetx += first;
                        data.offsety += second;
                        if order == MATRIX_ORDER_PREPEND {
                            data.core = data.core.mul(&Mat::translate(first, second));
                        } else {
                            let translation = Mat::translate(first, second);
                            data.core = translation.mul(&data.core);
                        }
                    }
                }
                data.update_offset();
                Ok(Variant::Void)
            }),
        ));
    }
    table.push(("finalize", native_seam::finalizer()));

    let class = NativeClass::new(
        "Matrix",
        Rc::new(()),
        table,
        Some(Rc::new(|class, arguments| {
            let receiver: Rc<dyn Dispatch> =
                NativeInstance::new(class, "Matrix", make_payload(arguments)?);
            native_seam::class_named_constructor(class, &receiver, make_payload)?;
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    );
    *handle.borrow_mut() = Some(Rc::downgrade(&class));

    class.set_base_constructor(|class, receiver| {
        let instance = NativeInstance::new(class, "Matrix", MatrixInst::default());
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

/// Register the `Matrix` class.
pub(super) fn register_class(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    ctx.register_rust_class(matrix_class())
}
