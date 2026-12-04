//! `MenuItem` members added by `windowEx.dll` (`struct MenuItemEx`).
//!
//! The plugin attaches ten class constants, four per-item properties and one
//! function to the `MenuItem` class. The class is built from a Rust member
//! table, so every one of those members is added to that same table through
//! the scope's native registry. The item flags live beside the member table
//! and are keyed by the identity of each instance's Rust payload.
//!
//! `popupEx` accepts its arguments and returns void; the bitmap properties
//! report `-1` for a stored bitmap object and `0` for every other state.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

use tjs::ObjectError;
use tjs::native_seam::{self, MemberFn};
use tjs::vm::runtime::natives::registry;
use tjs::vm::runtime::variant::Variant;

use crate::collections::Map;
use crate::native_util::services;
use crate::natives::tjsnum::tjs_string_to_integer;
use crate::{CompatCtx, CompatError};

/// Per-binding `MenuItem` plugin state.
#[derive(Default)]
struct MenuItemExState {
    /// One flags set per live instance payload.
    flags: Map<usize, ItemFlags>,
}

/// The per-item flags `MenuItemEx` caches. `bmp_*` is `true` when a bitmap
/// object was stored, which reads back as `-1`.
#[derive(Default, Clone, Copy)]
struct ItemFlags {
    right_justify: bool,
    bmp_item: bool,
    bmp_checked: bool,
    bmp_unchecked: bool,
}

fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(tjs::vm::runtime::string::TjsString::from(message.into()))
}

/// A write to an instance property on the class object has no payload.
fn class_only() -> ObjectError {
    ObjectError::CallNotServed
}

/// The address of the instance payload: one stable identity per item.
fn key_of(payload: &dyn Any) -> usize {
    payload as *const dyn Any as *const () as usize
}

fn with_flags<T>(
    state: &Rc<RefCell<MenuItemExState>>,
    payload: &dyn Any,
    f: impl FnOnce(&mut ItemFlags) -> T,
) -> T {
    let key = key_of(payload);
    let mut state = state.borrow_mut();
    let flags = state.flags.entry(key).or_default();
    f(flags)
}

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

/// One instance value member backed by a flag in the plugin's state.
fn flag_property(
    state: Rc<RefCell<MenuItemExState>>,
    read: fn(&ItemFlags) -> bool,
    write: fn(&mut ItemFlags, bool),
    convert: fn(&Variant) -> Result<bool, ObjectError>,
    render: fn(bool) -> i64,
) -> MemberFn {
    let get_state = Rc::clone(&state);
    MemberFn::InstanceProperty {
        get: Rc::new(move |payload: &dyn Any| {
            let value = with_flags(&get_state, payload, |flags| read(flags));
            Ok(Variant::Integer(render(value)))
        }),
        set: Some(Rc::new(move |payload: &mut dyn Any, value: &Variant| {
            let value = convert(value)?;
            with_flags(&state, payload, |flags| write(flags, value));
            Ok(Variant::Void)
        })),
        write: class_only,
    }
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
    let state = Rc::new(RefCell::new(MenuItemExState::default()));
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
            Rc::clone(&state),
            |flags| flags.right_justify,
            |flags, value| flags.right_justify = value,
            as_bool,
            i64::from,
        ),
    )?;
    for (name, read, write) in [
        (
            "bmpItem",
            (|flags: &ItemFlags| flags.bmp_item) as fn(&ItemFlags) -> bool,
            (|flags: &mut ItemFlags, value| flags.bmp_item = value) as fn(&mut ItemFlags, bool),
        ),
        (
            "bmpChecked",
            |flags: &ItemFlags| flags.bmp_checked,
            |flags: &mut ItemFlags, value| flags.bmp_checked = value,
        ),
        (
            "bmpUnchecked",
            |flags: &ItemFlags| flags.bmp_unchecked,
            |flags: &mut ItemFlags, value| flags.bmp_unchecked = value,
        ),
    ] {
        add_member(
            name,
            flag_property(Rc::clone(&state), read, write, as_bitmap, |value| {
                if value { -1 } else { 0 }
            }),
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
