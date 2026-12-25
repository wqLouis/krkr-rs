//! `MenuItem` members added by `windowEx.dll` (`struct MenuItemEx`).
//!
//! The plugin attaches ten class constants, four per-item properties and one
//! function to the `MenuItem` class. The class is built from a Rust member
//! table, so every one of those members is added to that same table through
//! the scope's native registry. The item flags live in the item's own payload,
//! so a released item's flags are released with it.
//!
//! `popupEx` accepts its arguments and returns void; the bitmap properties
//! report `-1` for a stored bitmap object and `0` for every other state.

use tjs::ObjectError;
use tjs::native_seam::{self, MemberFn};
use tjs::vm::runtime::natives::registry;
use tjs::vm::runtime::variant::Variant;

use crate::native_util::services;
use crate::native_util::{class_only, engine_error};
use crate::natives::menu_item::MenuItemInst;
use crate::natives::tjsnum::tjs_string_to_integer;
use crate::{CompatCtx, CompatError};

/// `!!value.AsInteger()`: reals truncate, strings parse a leading number,
/// objects and octets raise the variant conversion error.
fn as_bool(value: &Variant) -> Result<bool, ObjectError> {
    let integer = match value {
        Variant::Void => 0,
        Variant::Integer(number) => *number,
        Variant::Real(number) => *number as i64,
        Variant::String(text) => tjs_string_to_integer(&text.to_string()),
        Variant::Object(_) | Variant::Octet(_) => {
            return Err(engine_error("cannot convert this value to an integer"));
        }
    };
    Ok(integer != 0)
}

/// Every object-typed value, including `null`, selects a bitmap; the other
/// value kinds select the system image.
fn as_bitmap(value: &Variant) -> Result<bool, ObjectError> {
    Ok(matches!(value, Variant::Object(_)))
}

/// One instance value member backed by a flag in the item's payload.
fn flag_property(
    read: fn(&MenuItemInst) -> bool,
    write: fn(&mut MenuItemInst, bool),
    convert: fn(&Variant) -> Result<bool, ObjectError>,
    render: fn(bool) -> i64,
) -> MemberFn {
    native_seam::property::<MenuItemInst>(
        move |payload| Ok(Variant::Integer(render(read(payload)))),
        Some(
            move |payload: &mut MenuItemInst, value: &Variant| -> Result<Variant, ObjectError> {
                let value = convert(value)?;
                write(payload, value);
                Ok(Variant::Void)
            },
        ),
        class_only,
    )
}

/// Bitmap-menu constants, read from the class object.
const BITMAP_CONSTANTS: &[(&str, i64)] = &[
    ("biSystem", 1),
    ("biRestore", 2),
    ("biMinimize", 3),
    ("biClose", 5),
    ("biCloseDisabled", 6),
    ("biMinimizeDisabled", 7),
    ("biPopupClose", 8),
    ("biPopupRestore", 9),
    ("biPopupMaximize", 10),
    ("biPopupMinimize", 11),
];

/// Register the `MenuItem` members added by `windowEx.dll`.
pub(super) fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    let globals = services(ctx).script_globals();
    let add_member = |name: &'static str, function: MemberFn| {
        registry::add_member(&globals, "MenuItem", name, function).map_err(|error| {
            CompatError::Register(format!("windowEx: could not add MenuItem.{name}: {error}"))
        })
    };

    add_member(
        "popupEx",
        native_seam::hidden_member(|_class, _arguments, _objthis| Ok(Variant::Void)),
    )?;
    add_member(
        "rightJustify",
        flag_property(
            |payload| payload.ex.right_justify,
            |payload, value| payload.ex.right_justify = value,
            as_bool,
            i64::from,
        ),
    )?;
    for (name, read, write) in [
        (
            "bmpItem",
            (|payload: &MenuItemInst| payload.ex.bmp_item) as fn(&MenuItemInst) -> bool,
            (|payload: &mut MenuItemInst, value| payload.ex.bmp_item = value)
                as fn(&mut MenuItemInst, bool),
        ),
        (
            "bmpChecked",
            |payload: &MenuItemInst| payload.ex.bmp_checked,
            |payload: &mut MenuItemInst, value| payload.ex.bmp_checked = value,
        ),
        (
            "bmpUnchecked",
            |payload: &MenuItemInst| payload.ex.bmp_unchecked,
            |payload: &mut MenuItemInst, value| payload.ex.bmp_unchecked = value,
        ),
    ] {
        add_member(
            name,
            flag_property(read, write, as_bitmap, |value| if value { -1 } else { 0 }),
        )?;
    }
    for &(name, value) in BITMAP_CONSTANTS {
        add_member(
            name,
            native_seam::value(move |_class| Variant::Integer(value)),
        )?;
    }
    Ok(())
}
