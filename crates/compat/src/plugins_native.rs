//! The `Plugins` native class: script-facing plugin linking.
//!
//! `link(name)` activates a built-in plugin emulation and answers `1`, or
//! warns and answers `0` for a name with no emulation: nothing is registered
//! or loaded for it, and the name is not among the linked modules.
//! `unlink(name)` changes nothing; `getList()` returns the linked modules,
//! lower-cased and sorted by name. This mirrors the engine's own `Plugins` class
//! (static members only).
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::rc::Rc;

use tjs::native_seam::{self, MemberFn, NativeClass};
use tjs::vm::runtime::bridge::CHandle;
use tjs::vm::runtime::object::ObjectError;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{DetachedValue, Engine, Tjs2Engine, TjsValue};

use crate::binding;
use crate::native_util::{engine_error, variant_string};
use crate::natives::construct;
use crate::{CompatCtx, CompatError, PluginOutcome};

/// A retained engine object as a variant the member call can return.
fn object_variant(host: &Tjs2Engine, object: DetachedValue) -> Result<Variant, ObjectError> {
    let handle = CHandle::new(Rc::new(host.share()), object)?;
    Ok(Variant::Object(Closure::bound(Rc::new(handle))))
}

/// `Plugins.link(name)` → int (`1` when the plugin is linked, `0` when the
/// name has no emulation).
fn native_link(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error("Plugins.link requires 1 argument"));
    };
    let name = variant_string(first);
    let Some(resolved) = binding::resolve(engine as *mut Engine) else {
        return Err(engine_error("Plugins.link: compat context is not bound"));
    };
    let mut ctx = resolved.ctx();
    match resolved.registry().activate(&name, &mut ctx) {
        Ok(PluginOutcome::Builtin) => {
            log::info!("Plugins.link({name:?}): built-in emulation activated");
            Ok(Variant::Integer(1))
        }
        // The registry logged the outcome: one warning names the plugin, and
        // nothing is registered for it.
        Ok(PluginOutcome::Unported) => Ok(Variant::Integer(0)),
        Err(err) => Err(engine_error(err.to_string())),
    }
}

/// `Plugins.unlink(name)` → bool (whether the name had been linked).
fn native_unlink(engine: *mut c_void, arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let Some(first) = arguments.first() else {
        return Err(engine_error("Plugins.unlink requires 1 argument"));
    };
    let name = variant_string(first);
    let Some(resolved) = binding::resolve(engine as *mut Engine) else {
        return Err(engine_error("Plugins.unlink: compat context is not bound"));
    };
    let removed = resolved.registry().unlink(&name);
    log::info!("Plugins.unlink({name:?}) -> {removed}");
    Ok(Variant::Integer(i64::from(removed)))
}

/// `Plugins.getList()` → array of linked plugin names (insertion order, the
/// script's original casing).
///
/// The member takes no parameter count: any arguments are ignored.
fn native_get_list(engine: *mut c_void, _arguments: &[Variant]) -> Result<Variant, ObjectError> {
    let Some(resolved) = binding::resolve(engine as *mut Engine) else {
        return Err(engine_error("Plugins.getList: compat context is not bound"));
    };
    let host = resolved.engine();
    let names = resolved.registry().linked();
    let array = construct::array(host)
        .map_err(|error| engine_error(format!("Plugins.getList: {error}")))?;
    for (index, name) in names.iter().enumerate() {
        host.set_member(
            array.raw_id(),
            &index.to_string(),
            &TjsValue::String(name.clone()),
        )
        .map_err(|error| engine_error(format!("Plugins.getList: {error}")))?;
    }
    object_variant(host, array)
}

fn static_method(
    f: fn(*mut c_void, &[Variant]) -> Result<Variant, ObjectError>,
    engine: *mut c_void,
) -> MemberFn {
    native_seam::static_member(move |_class, arguments, _objthis| f(engine, arguments))
}

fn plugins_class(engine: *mut c_void) -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        ("link", static_method(native_link, engine)),
        ("unlink", static_method(native_unlink, engine)),
        ("getList", static_method(native_get_list, engine)),
    ];
    NativeClass::new("Plugins", Rc::new(()), table, None)
}

/// Register the `Plugins` native class.
pub(crate) fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let raw = unsafe { ctx.engine() }.raw() as *mut c_void;
    ctx.register_rust_class(plugins_class(raw))
}
