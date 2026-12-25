//! `steam`, `steam_api` and `DrawDeviceForSteam` plugin ports.
//!
//! Behavioural reference:
//! `reference/cpp/plugins/steam/steamPlugin.cpp` (class `Steam`),
//! `reference/cpp/plugins/steam/steam_api.cpp` (class `steam_api`) and
//! `reference/cpp/plugins/DrawDeviceForSteam/DrawDeviceForSteam.cpp` (class
//! `DrawDeviceForSteam`).
//!
//! # The mock `Steam` class
//!
//! The reference `Steam` class links no `libsteam_api`: every member returns a
//! hard-coded value or does nothing. This port reproduces those values
//! one-for-one (`getLanguage` returns `"English"`, `getCloudQuota` returns
//! 1 GiB, `isBroadcasting` returns `0`, ...). Every member is class-level, the
//! class declares no constructor, so `new Steam()` raises and the five live
//! properties refuse a write.
//!
//! # `steam_api` and `DrawDeviceForSteam`
//!
//! `steam_api` is the reference's trivial empty class: it registers only a
//! constructor, so this port registers an empty instance class with no
//! script-visible members (neither the reference's plain `vserion` field nor
//! any other state is exposed to TJS).
//!
//! `DrawDeviceForSteam` is a transparent wrapper around the main window's draw
//! device whose `interface` property returns that device as an integer
//! (`DrawDeviceForSteam.cpp:21-24,412-415`). This port has no host
//! draw-device object, so the getter reports the stable payload address as a
//! non-zero synthetic pointer.

use std::rc::Rc;

use tjs::native_seam::{self, MemberFn, NativeClass, NativeInstance, NativeObject};
use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};

use crate::native_util::{class_only, engine_error};
use crate::{CompatCtx, CompatError};

// ---------------------------------------------------------------------------
// Reference mock values
// ---------------------------------------------------------------------------

/// `Steam.getLanguage()`.
const LANGUAGE: &str = "English";
/// `Steam.getAchievement()` (the reference `AchievementInfo::name`).
const ACHIEVEMENT_NAME: &str = "Achievement 1";
/// `Steam.getCloudQuota()` (`1024 * 1024 * 1024`, the reference `total`).
const CLOUD_QUOTA_TOTAL: i64 = 1024 * 1024 * 1024;
/// `Steam.getCloudFileInfo()` (the reference `CloudFileInfo::filename`).
const CLOUD_FILE_NAME: &str = "file1.txt";
/// `Steam.getDLCData()` (the reference mock DLC name).
const DLC_NAME: &str = "DLC1";
/// `Steam.getDLCCount()` (the reference mock count).
const DLC_COUNT: i64 = 2;

// ---------------------------------------------------------------------------
// Member table entries
// ---------------------------------------------------------------------------

/// A class-level member that answers `value` and ignores its arguments.
fn fixed(value: Variant) -> MemberFn {
    native_seam::static_member(move |_class, _arguments, _objthis| Ok(value.clone()))
}

/// A read-only class-level integer property.
fn live_integer(value: i64) -> MemberFn {
    native_seam::class_property(
        move || Ok(Variant::Integer(value)),
        None::<fn(&Variant) -> Result<Variant, ObjectError>>,
    )
}

// ---------------------------------------------------------------------------
// The classes
// ---------------------------------------------------------------------------

/// The one member table the `Steam` class publishes.
///
/// The class registers no constructor, so it makes no instances and every
/// member lives on the class object.
fn steam_class() -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        (
            "getAchievement",
            fixed(Variant::String(TjsString::from(ACHIEVEMENT_NAME))),
        ),
        ("setAchievement", fixed(Variant::Integer(1))),
        ("clearAchievement", fixed(Variant::Integer(1))),
        (
            "getLanguage",
            fixed(Variant::String(TjsString::from(LANGUAGE))),
        ),
        ("requestInitialize", fixed(Variant::Integer(1))),
        ("getCloudQuota", fixed(Variant::Integer(CLOUD_QUOTA_TOTAL))),
        (
            "getCloudFileInfo",
            fixed(Variant::String(TjsString::from(CLOUD_FILE_NAME))),
        ),
        ("deleteCloudFile", fixed(Variant::Integer(1))),
        ("copyCloudFile", fixed(Variant::Integer(1))),
        ("triggerScreenshot", fixed(Variant::Void)),
        ("hookScreenshots", fixed(Variant::Void)),
        ("writeScreenshot", fixed(Variant::Void)),
        ("isBroadcasting", fixed(Variant::Integer(0))),
        ("hookBroadcasting", fixed(Variant::Void)),
        ("isIsSubscribedApp", fixed(Variant::Integer(1))),
        ("ssDlcInstalled", fixed(Variant::Integer(1))),
        ("getDLCCount", fixed(Variant::Integer(DLC_COUNT))),
        (
            "getDLCData",
            fixed(Variant::String(TjsString::from(DLC_NAME))),
        ),
        ("initialized", live_integer(1)),
        ("achievementsCount", live_integer(0)),
        ("cloudEnabled", live_integer(1)),
        ("cloudFileCount", live_integer(0)),
        ("dlcCount", live_integer(0)),
        ("finalize", native_seam::finalizer()),
    ];
    // The class declares no constructor: construction reports `NotImplemented`
    // and leaves the class-level surface untouched.
    NativeClass::new(
        "Steam",
        Rc::new(()),
        table,
        Some(Rc::new(
            |_class: &Rc<NativeClass>, _arguments: &[Variant]| -> Result<Variant, ObjectError> {
                Err(ObjectError::NotImplemented)
            },
        )),
    )
}

/// The one member table `steam_api` publishes: the class registers its
/// constructor and nothing else.
fn steam_api_class() -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        (
            "steam_api",
            native_seam::instance(|_payload: &mut (), _arguments, _objthis| Ok(Variant::Void)),
        ),
        ("finalize", native_seam::finalizer()),
    ];
    let class = NativeClass::new(
        "steam_api",
        Rc::new(()),
        table,
        Some(Rc::new(|class, _arguments| {
            let instance = NativeInstance::new(class, "steam_api", ());
            let receiver: Rc<dyn Dispatch> = instance.clone();
            native_seam::class_named_constructor(class, &receiver, |_arguments| Ok(()))?;
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    );
    class.set_base_constructor(|class, receiver| {
        let instance = NativeInstance::new(class, "steam_api", ());
        let native: Rc<dyn NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        class.install_named_constructor(receiver, |_arguments, _instance| Ok(Variant::Void))?;
        Ok(Some(instance))
    });
    class
}

/// `DrawDeviceForSteam.interface` — the reference returns
/// `reinterpret_cast<tjs_int64>(TVPMainWindow->GetDrawDevice())`
/// (`DrawDeviceForSteam.cpp:21-24`, registered at
/// `DrawDeviceForSteam.cpp:412-415`). This host has no draw-device object, so
/// the getter reports the stable payload address as a non-zero synthetic
/// pointer.
fn interface_address(payload: &()) -> Result<Variant, ObjectError> {
    let address = std::ptr::from_ref(payload) as usize;
    let address = i64::try_from(address)
        .map_err(|_| engine_error("DrawDeviceForSteam.interface: the address is out of range"))?;
    Ok(Variant::Integer(address))
}

/// The one member table the `DrawDeviceForSteam` class publishes.
fn draw_device_class() -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        (
            "DrawDeviceForSteam",
            native_seam::instance(|_payload: &mut (), _arguments, _objthis| Ok(Variant::Void)),
        ),
        (
            "interface",
            native_seam::property(
                interface_address,
                Some(|_: &mut (), _value: &Variant| {
                    Err(engine_error(
                        "DrawDeviceForSteam.interface: the member is read-only",
                    ))
                }),
                class_only,
            ),
        ),
        ("finalize", native_seam::finalizer()),
    ];
    let class = NativeClass::new(
        "DrawDeviceForSteam",
        Rc::new(()),
        table,
        Some(Rc::new(|class, _arguments| {
            let instance = NativeInstance::new(class, "DrawDeviceForSteam", ());
            let receiver: Rc<dyn Dispatch> = instance.clone();
            native_seam::class_named_constructor(class, &receiver, |_arguments| Ok(()))?;
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    );
    class.set_base_constructor(|class, receiver| {
        let instance = NativeInstance::new(class, "DrawDeviceForSteam", ());
        let native: Rc<dyn NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        class.install_named_constructor(receiver, |_arguments, _instance| Ok(Variant::Void))?;
        Ok(Some(instance))
    });
    class
}

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

/// Register the `Steam`, `steam_api` and `DrawDeviceForSteam` native classes.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // `Steam` — the class-level mock surface.
    ctx.register_rust_class(steam_class())?;
    // `steam_api` — the reference empty class (constructor only).
    ctx.register_rust_class(steam_api_class())?;
    // `DrawDeviceForSteam` — the transparent draw-device proxy.
    ctx.register_rust_class(draw_device_class())
}
