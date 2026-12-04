//! `Console` members added by `windowEx.dll` (`struct ConsoleEx`).
//!
//! The seven members attach to the `Debug.console` singleton, which is a
//! `Console` instance. The class is built from a Rust member table, so every
//! member is added to that table through the scope's native registry.
//!
//! The bodies accept their arguments and return void. `setPos` checks for two
//! arguments and `setPlacement` checks for one object-typed value; `null`
//! passes that check. Nothing is stored, so this module keeps no state.

use tjs::ObjectError;
use tjs::native_seam::{self, MemberFn};
use tjs::vm::runtime::natives::registry;
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::Variant;

use crate::native_util::services;
use crate::{CompatCtx, CompatError};

fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

fn inert_member() -> MemberFn {
    native_seam::hidden_member(|_class, _arguments, _objthis| Ok(Variant::Void))
}

fn set_pos_member() -> MemberFn {
    native_seam::hidden_member(|_class, arguments, _objthis| {
        if arguments.len() < 2 {
            return Err(engine_error("Debug.console.setPos requires 2 arguments"));
        }
        Ok(Variant::Void)
    })
}

fn set_placement_member() -> MemberFn {
    native_seam::hidden_member(|_class, arguments, _objthis| match arguments.first() {
        Some(Variant::Object(_)) => Ok(Variant::Void),
        Some(_) => Err(engine_error(
            "Debug.console.setPlacement: the argument must be an object",
        )),
        None => Err(engine_error(
            "Debug.console.setPlacement requires 1 argument",
        )),
    })
}

/// Register the `Console` members added by `windowEx.dll`.
pub(super) fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    let globals = services(ctx).script_globals();
    let add_member = |name: &'static str, function: MemberFn| {
        registry::add_member(&globals, "Console", name, function).map_err(|error| {
            CompatError::Register(format!("windowEx: could not add Console.{name}: {error}"))
        })
    };
    for (name, make_member) in [
        ("restoreMaximize", inert_member as fn() -> MemberFn),
        ("maximize", inert_member),
        ("getRect", inert_member),
        ("setPos", set_pos_member),
        ("getPlacement", inert_member),
        ("setPlacement", set_placement_member),
        ("bringAfter", inert_member),
    ] {
        add_member(name, make_member())?;
    }
    Ok(())
}
