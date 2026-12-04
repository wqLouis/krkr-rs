//! `Pad` member added by `windowEx.dll` (`struct PadEx`).
//!
//! The plugin attaches `registerExEvent` to the `Pad` class, which is built
//! from a Rust member table. The member is added to that table through the
//! scope's native registry. Its body is empty, so the call takes any
//! arguments and returns void.

use tjs::native_seam;
use tjs::vm::runtime::natives::registry;
use tjs::vm::runtime::variant::Variant;

use crate::native_util::services;
use crate::{CompatCtx, CompatError};

/// Register the `Pad` member added by `windowEx.dll`.
pub(super) fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    let globals = services(ctx).script_globals();
    registry::add_member(
        &globals,
        "Pad",
        "registerExEvent",
        native_seam::hidden_member(|_class, _arguments, _objthis| Ok(Variant::Void)),
    )
    .map_err(|error| {
        CompatError::Register(format!(
            "windowEx: could not add Pad.registerExEvent: {error}"
        ))
    })
}
