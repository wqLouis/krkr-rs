//! The `Rect` value class.
//!
//! A rectangle owns four signed 32-bit edges. One Rust member table supplies
//! its properties, geometry helpers and class-named constructor, and every
//! object carries its own edges in a payload.
//!
//! A method that names another rectangle resolves both objects through this
//! class's instance index. A null object is the absent argument the binary
//! helpers skip; every other value that is not a live rectangle raises.

use std::cell::RefCell;
use std::rc::Rc;

use tjs::native_seam::{self, MemberFn, NativeClass, NativeInstance, NativeObject};
use tjs::vm::runtime::object::{Dispatch, MemberFlags, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};

use crate::{CompatCtx, CompatError};

/// The number of values in the 32-bit edge range.
const EDGE_WIDTH: i64 = 1_i64 << 32;

/// An engine-facing failure, with the text a script sees.
fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

/// The failure for an argument that is not a rectangle.
fn not_rect() -> ObjectError {
    engine_error("Rect: argument is not a Rect object")
}

/// The write a class object answers for an instance property.
fn class_only() -> ObjectError {
    ObjectError::CallNotServed
}

/// One script value as a 32-bit rectangle field.
fn edge(value: &Variant, what: &str) -> Result<i32, ObjectError> {
    let number = value
        .to_integer()
        .map_err(|error| engine_error(format!("Rect.{what}: {error}")))?;
    let low = number.rem_euclid(EDGE_WIDTH);
    let bits = u32::try_from(low).expect("a remainder below 2^32 fits in a u32");
    Ok(i32::from_ne_bytes(bits.to_ne_bytes()))
}

/// One set of four edges.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RectData {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl RectData {
    /// The right edge minus the left edge.
    fn width(self) -> i32 {
        self.right.wrapping_sub(self.left)
    }

    /// The bottom edge minus the top edge.
    fn height(self) -> i32 {
        self.bottom.wrapping_sub(self.top)
    }

    /// Set the width, keeping the left edge fixed.
    fn set_width(&mut self, width: i32) {
        self.right = self.left.wrapping_add(width);
    }

    /// Set the height, keeping the top edge fixed.
    fn set_height(&mut self, height: i32) {
        self.bottom = self.top.wrapping_add(height);
    }

    /// Move the rectangle to `(x, y)`, preserving its size.
    fn set_offsets(&mut self, x: i32, y: i32) {
        let width = self.width();
        let height = self.height();
        self.left = x;
        self.top = y;
        self.right = x.wrapping_add(width);
        self.bottom = y.wrapping_add(height);
    }

    /// Translate the rectangle by `(x, y)`.
    fn add_offsets(&mut self, x: i32, y: i32) {
        self.left = self.left.wrapping_add(x);
        self.right = self.right.wrapping_add(x);
        self.top = self.top.wrapping_add(y);
        self.bottom = self.bottom.wrapping_add(y);
    }

    /// Set the size, keeping the top-left corner fixed.
    fn set_size(&mut self, width: i32, height: i32) {
        self.set_width(width);
        self.set_height(height);
    }

    /// Set every edge to zero.
    fn clear(&mut self) {
        *self = Self::default();
    }

    /// Whether either dimension is empty.
    fn is_empty(self) -> bool {
        self.left >= self.right || self.top >= self.bottom
    }

    /// Intersect in place, answering whether a non-empty intersection remains.
    ///
    /// An empty intersection leaves the edges unchanged.
    fn clip(&mut self, other: Self) -> bool {
        let left = self.left.max(other.left);
        let top = self.top.max(other.top);
        let right = self.right.min(other.right);
        let bottom = self.bottom.min(other.bottom);
        if right > left && bottom > top {
            self.left = left;
            self.top = top;
            self.right = right;
            self.bottom = bottom;
            true
        } else {
            false
        }
    }

    /// Union in place, answering whether the union is non-empty.
    ///
    /// An empty union leaves the edges unchanged.
    fn union(&mut self, other: Self) -> bool {
        let left = self.left.min(other.left);
        let top = self.top.min(other.top);
        let right = self.right.max(other.right);
        let bottom = self.bottom.max(other.bottom);
        if right > left && bottom > top {
            self.left = left;
            self.top = top;
            self.right = right;
            self.bottom = bottom;
            true
        } else {
            false
        }
    }

    /// Whether the two rectangles overlap.
    fn intersects(self, other: Self) -> bool {
        if other.is_empty() || self.is_empty() {
            return false;
        }
        !(self.left >= other.right
            || self.top >= other.bottom
            || self.right <= other.left
            || self.bottom <= other.top)
    }

    /// Whether this rectangle lies entirely inside `other`.
    fn included(self, other: Self) -> bool {
        if other.is_empty() || self.is_empty() {
            return false;
        }
        other.left <= self.left
            && other.top <= self.top
            && other.right >= self.right
            && other.bottom >= self.bottom
    }

    /// Half-open point containment.
    fn contains_pos(self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }
}

/// Resolve a script argument to another rectangle's edges.
fn rect_arg(
    value: &Variant,
    objthis: Option<&dyn Dispatch>,
    receiver: Option<RectData>,
) -> Result<Option<RectData>, ObjectError> {
    let Variant::Object(closure) = value else {
        return Err(not_rect());
    };
    if closure.is_null() {
        return Ok(None);
    }
    let object = closure.object().ok_or_else(not_rect)?;
    if let (Some(receiver), Some(current)) = (receiver, objthis)
        && std::ptr::eq(object.as_ref(), current)
    {
        return Ok(Some(receiver));
    }
    let class_name = TjsString::from("Rect");
    let rect = object.as_ref();
    let belongs = rect
        .is_instance_of(&class_name, objthis)
        .map_err(|error| engine_error(format!("Rect: argument lookup failed: {error}")))?;
    if !belongs {
        return Err(not_rect());
    }
    let read = |name: &str| {
        let key = TjsString::from(name);
        let value = rect
            .prop_get(&key, MemberFlags::MUST_EXIST, objthis)
            .map_err(|error| engine_error(format!("Rect: argument read failed: {error}")))?;
        edge(&value, name)
    };
    Ok(Some(RectData {
        left: read("left")?,
        top: read("top")?,
        right: read("right")?,
        bottom: read("bottom")?,
    }))
}

/// The payload a construction installs on a new instance.
fn payload(arguments: &[Variant]) -> Result<RectData, ObjectError> {
    match arguments.len() {
        1 => rect_arg(&arguments[0], None, None)?.ok_or_else(not_rect),
        4 => Ok(RectData {
            left: edge(&arguments[0], "edge 0")?,
            top: edge(&arguments[1], "edge 1")?,
            right: edge(&arguments[2], "edge 2")?,
            bottom: edge(&arguments[3], "edge 3")?,
        }),
        _ => Ok(RectData::default()),
    }
}

/// Require the named number of arguments.
fn require(arguments: &[Variant], count: usize, method: &str) -> Result<(), ObjectError> {
    if arguments.len() < count {
        return Err(engine_error(format!(
            "Rect.{method}: {count} arguments required"
        )));
    }
    Ok(())
}

/// The shared body of the binary rectangle methods.
fn binary_op(
    data: &mut RectData,
    arguments: &[Variant],
    objthis: Option<&dyn Dispatch>,
    op: fn(&mut RectData, RectData) -> bool,
) -> Result<Variant, ObjectError> {
    let receiver = *data;
    let value = arguments
        .first()
        .ok_or_else(|| engine_error("Rect: method requires 1 argument"))?;
    match rect_arg(value, objthis, Some(receiver))? {
        Some(other) => Ok(Variant::Integer(i64::from(op(data, other)))),
        None => Ok(Variant::Void),
    }
}

/// A property backed by one edge.
fn edge_property(
    name: &'static str,
    get: fn(&RectData) -> i32,
    set: fn(&mut RectData, i32),
) -> MemberFn {
    native_seam::property(
        move |data: &RectData| Ok(Variant::Integer(i64::from(get(data)))),
        Some(move |data: &mut RectData, value: &Variant| {
            set(data, edge(value, name)?);
            Ok(Variant::Void)
        }),
        class_only,
    )
}

/// The address of the first edge.
fn native_array(data: &RectData) -> Result<Variant, ObjectError> {
    let address = std::ptr::from_ref(data) as usize;
    let address = i64::try_from(address)
        .map_err(|_| engine_error("Rect.nativeArray: address is out of range"))?;
    Ok(Variant::Integer(address))
}

/// The class this module publishes, with its one Rust member table.
fn rect_class() -> Rc<NativeClass> {
    let mut table: Vec<(&'static str, MemberFn)> = Vec::new();

    table.push((
        "width",
        native_seam::property(
            |data: &RectData| Ok(Variant::Integer(i64::from(data.width()))),
            Some(|data: &mut RectData, value: &Variant| {
                data.set_width(edge(value, "width")?);
                Ok(Variant::Void)
            }),
            class_only,
        ),
    ));
    table.push((
        "height",
        native_seam::property(
            |data: &RectData| Ok(Variant::Integer(i64::from(data.height()))),
            Some(|data: &mut RectData, value: &Variant| {
                data.set_height(edge(value, "height")?);
                Ok(Variant::Void)
            }),
            class_only,
        ),
    ));
    table.push((
        "left",
        edge_property("left", |data| data.left, |data, value| data.left = value),
    ));
    table.push((
        "top",
        edge_property("top", |data| data.top, |data, value| data.top = value),
    ));
    table.push((
        "right",
        edge_property("right", |data| data.right, |data, value| data.right = value),
    ));
    table.push((
        "bottom",
        edge_property(
            "bottom",
            |data| data.bottom,
            |data, value| data.bottom = value,
        ),
    ));
    table.push((
        "nativeArray",
        native_seam::property(
            |data: &RectData| native_array(data),
            Some(|_: &mut RectData, _: &Variant| {
                Err(engine_error("Rect.nativeArray: the member is read-only"))
            }),
            class_only,
        ),
    ));
    table.push(("finalize", native_seam::finalizer()));

    table.push((
        "isEmpty",
        native_seam::refused_instance(|data: &mut RectData, _arguments, _objthis| {
            Ok(Variant::Integer(i64::from(data.is_empty())))
        }),
    ));
    table.push((
        "setSize",
        native_seam::refused_instance(|data: &mut RectData, arguments, _objthis| {
            require(arguments, 2, "setSize")?;
            let width = edge(&arguments[0], "setSize")?;
            let height = edge(&arguments[1], "setSize")?;
            data.set_size(width, height);
            Ok(Variant::Void)
        }),
    ));
    table.push((
        "setOffset",
        native_seam::refused_instance(|data: &mut RectData, arguments, _objthis| {
            require(arguments, 2, "setOffset")?;
            let x = edge(&arguments[0], "setOffset")?;
            let y = edge(&arguments[1], "setOffset")?;
            data.set_offsets(x, y);
            Ok(Variant::Void)
        }),
    ));
    table.push((
        "addOffset",
        native_seam::refused_instance(|data: &mut RectData, arguments, _objthis| {
            require(arguments, 2, "addOffset")?;
            let x = edge(&arguments[0], "addOffset")?;
            let y = edge(&arguments[1], "addOffset")?;
            data.add_offsets(x, y);
            Ok(Variant::Void)
        }),
    ));
    table.push((
        "clear",
        native_seam::refused_instance(|data: &mut RectData, _arguments, _objthis| {
            data.clear();
            Ok(Variant::Void)
        }),
    ));
    table.push((
        "set",
        native_seam::refused_instance(|data: &mut RectData, arguments, _objthis| {
            require(arguments, 4, "set")?;
            *data = RectData {
                left: edge(&arguments[0], "set")?,
                top: edge(&arguments[1], "set")?,
                right: edge(&arguments[2], "set")?,
                bottom: edge(&arguments[3], "set")?,
            };
            Ok(Variant::Void)
        }),
    ));

    type BinaryOp = fn(&mut RectData, RectData) -> bool;

    let binary_ops: [(&'static str, BinaryOp); 4] = [
        ("clip", |data, other| data.clip(other)),
        ("union", |data, other| data.union(other)),
        ("intersects", |data, other| data.intersects(other)),
        ("included", |data, other| data.included(other)),
    ];
    for (name, op) in binary_ops {
        table.push((
            name,
            native_seam::refused_instance(move |data, arguments, objthis| {
                binary_op(data, arguments, objthis, op)
            }),
        ));
    }
    table.push((
        "equal",
        native_seam::refused_instance(|data, arguments, objthis| {
            binary_op(data, arguments, objthis, |this, other| *this == other)
        }),
    ));
    table.push((
        "includedPos",
        native_seam::refused_instance(|data: &mut RectData, arguments, _objthis| {
            require(arguments, 2, "includedPos")?;
            let x = edge(&arguments[0], "includedPos")?;
            let y = edge(&arguments[1], "includedPos")?;
            Ok(Variant::Integer(i64::from(data.contains_pos(x, y))))
        }),
    ));

    let class = NativeClass::new(
        "Rect",
        Rc::new(()),
        table,
        Some(Rc::new(|class, arguments| {
            let data = payload(arguments)?;
            let instance: Rc<dyn Dispatch> = NativeInstance::new(class, "Rect", data);
            native_seam::class_named_constructor(class, &instance, payload)?;
            Ok(Variant::Object(Closure::bound(instance)))
        })),
    );
    class.set_base_constructor(|class, receiver| {
        let typed = NativeInstance::new(class, "Rect", RectData::default());
        let native: Rc<dyn NativeObject> = typed.clone();
        class.index_for(receiver.as_ref(), &native);
        class.install_named_constructor(receiver, |arguments, instance| {
            let cell = instance
                .payload()
                .downcast_ref::<RefCell<RectData>>()
                .ok_or(ObjectError::InvalidObject)?;
            *cell.borrow_mut() = payload(arguments)?;
            Ok(Variant::Void)
        })?;
        Ok(Some(typed))
    });
    class
}

/// Publish the `Rect` class through the Rust member-table seam.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    ctx.register_rust_class(rect_class())
}

#[cfg(test)]
mod tests {
    use super::*;

    // reference/krkr2/cpp/core/visual/ComplexRect.h:39-73
    // reference/krkr2/cpp/core/visual/RectItf.cpp:64-100
    #[test]
    fn geometry_matches_the_rect_edges() {
        let mut r = RectData {
            left: 1,
            top: 2,
            right: 11,
            bottom: 22,
        };
        assert_eq!(r.width(), 10);
        assert_eq!(r.height(), 20);
        assert!(!r.is_empty());

        r.set_size(4, 5);
        assert_eq!((r.right, r.bottom), (5, 7));

        r.set_offsets(100, 200);
        assert_eq!((r.left, r.top, r.right, r.bottom), (100, 200, 104, 205));

        r.add_offsets(-100, -200);
        assert_eq!((r.left, r.top, r.right, r.bottom), (0, 0, 4, 5));

        r.set_width(10);
        r.set_height(10);
        assert_eq!((r.right, r.bottom), (10, 10));

        r.clear();
        assert!(r.is_empty());
        assert_eq!(r, RectData::default());
    }

    // reference/krkr2/cpp/core/visual/ComplexRect.cpp:12-78
    // reference/krkr2/cpp/core/visual/RectItf.cpp:112-222
    #[test]
    fn clip_union_and_relations_match_the_rect_helpers() {
        let a = RectData {
            left: 0,
            top: 0,
            right: 10,
            bottom: 10,
        };
        let b = RectData {
            left: 5,
            top: 5,
            right: 15,
            bottom: 15,
        };

        let mut clipped = a;
        assert!(clipped.clip(b));
        assert_eq!(
            clipped,
            RectData {
                left: 5,
                top: 5,
                right: 10,
                bottom: 10,
            }
        );

        let c = RectData {
            left: 20,
            top: 20,
            right: 30,
            bottom: 30,
        };
        let mut disjoint = a;
        assert!(!disjoint.clip(c));
        assert_eq!(disjoint, a);

        let mut united = a;
        assert!(united.union(b));
        assert_eq!(
            united,
            RectData {
                left: 0,
                top: 0,
                right: 15,
                bottom: 15,
            }
        );

        let mut empty = RectData::default();
        assert!(!empty.union(RectData::default()));

        assert!(a.intersects(b));
        assert!(!a.intersects(c));
        assert!(a.included(RectData {
            left: -1,
            top: -1,
            right: 11,
            bottom: 11,
        }));
        assert!(!b.included(a));
        assert!(a.contains_pos(0, 0));
        assert!(!a.contains_pos(10, 10));
        assert_eq!(a, a);
    }
}
