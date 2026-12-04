//! The visual draw-device native classes (`BasicDrawDevice`,
//! `PassThroughDrawDevice`).
//!
//! Reference: `reference/cpp/core/visual/impl/BasicDrawDevice.{cpp,h}` and
//! `PassThroughDrawDevice.{cpp,h}`. Both classes are created as script class
//! objects and attached to the `Window` class object
//! (`ScriptMgnIntf.cpp`), so scripts construct them as
//! `new Window.BasicDrawDevice()` / `new Window.PassThroughDrawDevice()` and
//! set `Window.drawDevice` to one of them.
//!
//! The native registration API always puts a class on the VM global object,
//! so this port registers `BasicDrawDevice` / `PassThroughDrawDevice`
//! top-level and then attaches the resulting class object to `Window` under
//! the reference name ([`attach_class`]). That is the same shape the
//! `Motion.*` plugin uses for its subclasses.
//!
//! The reference draw device owns a hardware/software drawer. This port has
//! no draw-device backend, so the device state — the current and preferred
//! drawer type plus the locked source size — lives in the native instance
//! payload and the script-visible members round-trip it. The `interface`
//! property is the raw `iTVPDrawDevice *` reinterpreted as an integer
//! (`BasicDrawDevice.cpp:886-896`, `PassThroughDrawDevice.cpp:532-544`);
//! with no draw-device object on this host, the getter reports the stable
//! native payload address as a non-zero synthetic pointer.
#![allow(unsafe_code)]

use std::rc::Rc;

use tjs::native_seam::{self, MemberFn, NativeClass, NativeInstance, NativeObject};
use tjs::vm::runtime::natives::registry;
use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::variant::{Closure, Variant};

use crate::native_util::{class_only, engine_error, variant_i64};
use crate::{CompatCtx, CompatError};

/// Reference `tTVPDrawDevice::tDrawerType` (`BasicDrawDevice.h`): `dtNone`.
const DT_NONE: i64 = 0;
/// Reference `dtDrawDib`: the plain, double-buffer-free drawer.
const DT_DRAW_DIB: i64 = 1;
/// Reference `dtDBGDI`.
const DT_DB_GDI: i64 = 2;
/// Reference `dtDBDD`.
const DT_DB_DD: i64 = 3;
/// Reference `dtDBD3D`.
const DT_DB_D3D: i64 = 4;

/// The native payload of one draw device.
struct DrawDeviceInst {
    /// Reference `DrawerType`: the drawer currently in use. The reference
    /// constructor initializes `BasicDrawDevice` to `dtDrawDib`
    /// (`BasicDrawDevice.h`) and `PassThroughDrawDevice` to `dtNone` until
    /// `EnsureDrawer` creates the software drawer
    /// (`PassThroughDrawDevice.cpp`).
    drawer: i64,
    /// Reference `PreferredDrawerType`: the drawer the script asked for. The
    /// reference initializes `BasicDrawDevice` to `dtDrawDib` and
    /// `PassThroughDrawDevice` to `TVPPreferredDrawType` (`dtNone`).
    preferred_drawer: i64,
    /// Reference `LockedWidth` / `LockedHeight`: a forced source size used by
    /// `GetSrcSize`. `(0, 0)` is unset (`tTVPDrawDevice`'s member defaults);
    /// `PassThroughDrawDevice` starts at `(-1, -1)`
    /// (`PassThroughDrawDevice.cpp`).
    locked: (i64, i64),
}

impl DrawDeviceInst {
    /// Reference `tTVPDrawDevice::GetSrcSize`: the locked size wins when it is
    /// positive, otherwise the primary layer size. This port has no layer
    /// manager, so an unlocked device reports the reference's zero-initialized
    /// size.
    fn src_size(&self) -> (i64, i64) {
        if self.locked.0 > 0 && self.locked.1 > 0 {
            self.locked
        } else {
            (0, 0)
        }
    }
}

fn basic_default() -> DrawDeviceInst {
    DrawDeviceInst {
        drawer: DT_DRAW_DIB,
        preferred_drawer: DT_DRAW_DIB,
        locked: (0, 0),
    }
}

fn pass_through_default() -> DrawDeviceInst {
    DrawDeviceInst {
        drawer: DT_NONE,
        preferred_drawer: DT_NONE,
        locked: (-1, -1),
    }
}

fn common_members() -> Vec<(&'static str, MemberFn)> {
    vec![
        (
            "interface",
            native_seam::property::<DrawDeviceInst>(
                |inst| Ok(Variant::Integer(std::ptr::from_ref(inst) as usize as i64)),
                None::<fn(&mut DrawDeviceInst, &Variant) -> Result<Variant, ObjectError>>,
                class_only,
            ),
        ),
        (
            "drawer",
            native_seam::property::<DrawDeviceInst>(
                |inst| Ok(Variant::Integer(inst.drawer)),
                None::<fn(&mut DrawDeviceInst, &Variant) -> Result<Variant, ObjectError>>,
                class_only,
            ),
        ),
        (
            "preferredDrawer",
            native_seam::property::<DrawDeviceInst>(
                |inst| Ok(Variant::Integer(inst.preferred_drawer)),
                Some(|inst: &mut DrawDeviceInst, value: &Variant| {
                    // `(tjs_int)` truncates the 64-bit integer to 32 bits.
                    inst.preferred_drawer = variant_i64(value) as i32 as i64;
                    Ok(Variant::Void)
                }),
                class_only,
            ),
        ),
        ("dtNone", native_seam::value(|_| Variant::Integer(DT_NONE))),
        (
            "dtDrawDib",
            native_seam::value(|_| Variant::Integer(DT_DRAW_DIB)),
        ),
        (
            "dtDBGDI",
            native_seam::value(|_| Variant::Integer(DT_DB_GDI)),
        ),
        ("dtDBDD", native_seam::value(|_| Variant::Integer(DT_DB_DD))),
        (
            "dtDBD3D",
            native_seam::value(|_| Variant::Integer(DT_DB_D3D)),
        ),
        ("finalize", native_seam::finalizer()),
    ]
}

fn attach_draw_device_hooks(
    class: &Rc<NativeClass>,
    name: &'static str,
    make_default: fn() -> DrawDeviceInst,
) {
    class.set_base_constructor(move |class, receiver| {
        let instance = NativeInstance::new(class, name, make_default());
        let native: Rc<dyn NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        class.install_named_constructor(receiver, |_arguments, _instance| Ok(Variant::Void))?;
        Ok(Some(instance))
    });
}

fn draw_device_ctor(
    name: &'static str,
    make_default: fn() -> DrawDeviceInst,
) -> Option<Rc<tjs::native_seam::ConstructorFn>> {
    Some(Rc::new(move |class, _arguments| {
        let instance = NativeInstance::new(class, name, make_default());
        let receiver: Rc<dyn Dispatch> = instance.clone();
        native_seam::class_named_constructor(class, &receiver, |_arguments| Ok(()))?;
        Ok(Variant::Object(Closure::bound(receiver)))
    }))
}

/// Register the two draw-device classes and attach them to `Window`.
pub(super) fn register_draw_devices(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    let mut basic_table = common_members();
    basic_table.push((
        "BasicDrawDevice",
        native_seam::instance::<DrawDeviceInst>(|_inst, _arguments, _objthis| Ok(Variant::Void)),
    ));
    basic_table.push((
        "recreate",
        native_seam::instance::<DrawDeviceInst>(|_inst, _arguments, _objthis| {
            // `recreate` is a no-op stub (`#if 0` in `BasicDrawDevice`).
            Ok(Variant::Void)
        }),
    ));
    let basic = NativeClass::new(
        "BasicDrawDevice",
        Rc::new(()),
        basic_table,
        draw_device_ctor("BasicDrawDevice", basic_default),
    );
    attach_draw_device_hooks(&basic, "BasicDrawDevice", basic_default);
    let basic_obj = registry::rust_class_object(Rc::clone(&basic));
    ctx.register_rust_class(basic)?;

    let mut pass_table = common_members();
    pass_table.push((
        "PassThroughDrawDevice",
        native_seam::instance::<DrawDeviceInst>(|_inst, _arguments, _objthis| Ok(Variant::Void)),
    ));
    pass_table.push((
        "recreate",
        native_seam::instance::<DrawDeviceInst>(|inst, _arguments, _objthis| {
            let (src_w, src_h) = inst.src_size();
            log::debug!("PassThroughDrawDevice.recreate: source size {src_w}x{src_h}");
            inst.drawer = DT_DRAW_DIB;
            Ok(Variant::Void)
        }),
    ));
    pass_table.push((
        "lockTouchSize",
        native_seam::instance::<DrawDeviceInst>(|inst, arguments, _objthis| {
            if arguments.len() < 2 {
                return Err(engine_error(
                    "PassThroughDrawDevice.lockTouchSize requires 2 arguments",
                ));
            }
            inst.locked = (variant_i64(&arguments[0]), variant_i64(&arguments[1]));
            Ok(Variant::Void)
        }),
    ));
    let pass_through = NativeClass::new(
        "PassThroughDrawDevice",
        Rc::new(()),
        pass_table,
        draw_device_ctor("PassThroughDrawDevice", pass_through_default),
    );
    attach_draw_device_hooks(&pass_through, "PassThroughDrawDevice", pass_through_default);
    let pass_obj = registry::rust_class_object(Rc::clone(&pass_through));
    ctx.register_rust_class(pass_through)?;

    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let engine = unsafe { ctx.engine() };
    engine
        .add_native_member(
            "Window",
            "BasicDrawDevice",
            native_seam::value(move |_| basic_obj.clone()),
        )
        .map_err(|error| {
            CompatError::Engine(format!(
                "draw_device: cannot attach BasicDrawDevice to Window: {error}"
            ))
        })?;
    engine
        .add_native_member(
            "Window",
            "PassThroughDrawDevice",
            native_seam::value(move |_| pass_obj.clone()),
        )
        .map_err(|error| {
            CompatError::Engine(format!(
                "draw_device: cannot attach PassThroughDrawDevice to Window: {error}"
            ))
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{DT_DB_D3D, DT_DB_DD, DT_DB_GDI, DT_DRAW_DIB, DT_NONE, DrawDeviceInst};

    #[test]
    fn reference_defaults_match_the_headers() {
        let basic = DrawDeviceInst {
            drawer: DT_DRAW_DIB,
            preferred_drawer: DT_DRAW_DIB,
            locked: (0, 0),
        };
        assert_eq!(basic.drawer, 1);
        assert_eq!(basic.preferred_drawer, 1);
        assert_eq!(basic.src_size(), (0, 0));

        let pass_through = DrawDeviceInst {
            drawer: DT_NONE,
            preferred_drawer: DT_NONE,
            locked: (-1, -1),
        };
        assert_eq!(pass_through.drawer, 0);
        assert_eq!(pass_through.preferred_drawer, 0);
        assert_eq!(pass_through.src_size(), (0, 0));
        assert_eq!((DT_DB_GDI, DT_DB_DD, DT_DB_D3D), (2, 3, 4));
    }
}
