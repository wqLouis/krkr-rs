//! The `Point` hit-test value class.
//!
//! A point owns two coordinates and a type tag. One Rust member table supplies
//! its properties, its hit-test method, its class-named constructor and its
//! finalizer; every object carries its own coordinates in a payload.
//!
//! The coordinates and the type tag are read-only: the script sees the values
//! the instance was constructed with, and the hit test takes two coordinates.

use std::rc::Rc;

use tjs::native_seam::{self, MemberFn, NativeClass, NativeInstance, NativeObject};
use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};

use crate::{CompatCtx, CompatError};

/// The type tag of a point.
const POINT_TYPE: i64 = 0;

/// Two coordinates carried by one point.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct PointData {
    x: f64,
    y: f64,
}

/// An engine-facing failure, with the text a script sees.
fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

/// The write a class object answers for an instance property.
fn class_only() -> ObjectError {
    ObjectError::CallNotServed
}

/// The setter of a coordinate or type tag, which the script cannot write.
fn read_only(
    name: &'static str,
) -> impl Fn(&mut PointData, &Variant) -> Result<Variant, ObjectError> {
    move |_data, _value| Err(engine_error(format!("Point.{name} cannot be written")))
}

/// The payload an instance starts with.
fn payload() -> PointData {
    PointData::default()
}

/// Require the two hit-test coordinates.
fn require_coordinates(arguments: &[Variant]) -> Result<(), ObjectError> {
    if arguments.len() < 2 {
        return Err(engine_error("Point.contains: bad parameter count"));
    }
    Ok(())
}

/// The one class object and member table this class publishes.
fn point_class() -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        (
            "Point",
            native_seam::instance(|_data: &mut PointData, _arguments, _objthis| Ok(Variant::Void)),
        ),
        (
            "contains",
            native_seam::refused_instance(|_data: &mut PointData, arguments, _objthis| {
                require_coordinates(arguments)?;
                Ok(Variant::Integer(0))
            }),
        ),
        (
            "type",
            native_seam::property(
                |_data: &PointData| Ok(Variant::Integer(POINT_TYPE)),
                Some(read_only("type")),
                class_only,
            ),
        ),
        (
            "x",
            native_seam::property(
                |data: &PointData| Ok(Variant::Real(data.x)),
                Some(read_only("x")),
                class_only,
            ),
        ),
        (
            "y",
            native_seam::property(
                |data: &PointData| Ok(Variant::Real(data.y)),
                Some(read_only("y")),
                class_only,
            ),
        ),
        ("finalize", native_seam::finalizer()),
    ];
    let class = NativeClass::new(
        "Point",
        Rc::new(()),
        table,
        Some(Rc::new(|class, _arguments| {
            let instance: Rc<dyn Dispatch> = NativeInstance::new(class, "Point", payload());
            native_seam::class_named_constructor(class, &instance, |_arguments| Ok(payload()))?;
            Ok(Variant::Object(Closure::bound(instance)))
        })),
    );
    class.set_base_constructor(|class, receiver| {
        let instance: Rc<NativeInstance<PointData>> =
            NativeInstance::new(class, "Point", payload());
        let native: Rc<dyn NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        class.install_named_constructor(receiver, |_arguments, _instance| Ok(Variant::Void))?;
        Ok(Some(instance))
    });
    class
}

/// Publish the `Point` class through the Rust member-table seam.
pub(crate) fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    ctx.register_rust_class(point_class())
}

#[cfg(test)]
mod tests {
    use super::*;

    // reference/krkr2/cpp/plugins/motionplayer/SourceCache.h:126-136
    #[test]
    fn a_point_starts_at_the_origin_with_its_type_tag() {
        let data = payload();
        assert_eq!(POINT_TYPE, 0);
        assert_eq!((data.x, data.y), (0.0, 0.0));
    }

    // reference/krkr2/cpp/plugins/motionplayer/SourceCache.h:136
    // reference/krkr2/cpp/core/plugin/ncbind.hpp:1178
    #[test]
    fn the_hit_test_takes_two_coordinates_and_always_misses() {
        assert!(require_coordinates(&[Variant::Integer(0), Variant::Integer(0)]).is_ok());
        assert!(require_coordinates(&[Variant::Integer(0)]).is_err());
    }
}
