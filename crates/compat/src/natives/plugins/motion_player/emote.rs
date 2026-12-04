//! `EmotePlayer` / `D3DEmotePlayer` / `D3DEmoteModule` registration.
//!
//! The `EmotePlayer` shell is the [`super::player`] surface plus its own
//! members, so its registration is the shared one under its own class name.
//! `D3DEmoteModule` is a standalone settings object: every setting is a
//! class-level static, so all instances share one value.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::rc::Rc;

use tjs::native_seam::{self, MemberFn, NativeClass};
use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::Variant;

use super::resource::MotionStore;
use crate::natives::system::resolve;
use crate::{CompatCtx, CompatError};

/// `Motion.EmotePlayer` — the `Player` surface plus the EmotePlayer shell.
pub(crate) fn register_emote_player(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    super::player::register_named(ctx, "EmotePlayer", true)
}

/// `D3DEmotePlayer` — the Windows D3D subclass of `EmotePlayer`.
pub(crate) fn register_d3d_emote_player(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    super::player::register_named(ctx, "D3DEmotePlayer", true)
}

/// The `D3DEmoteModule` settings.
///
/// Every backing field is a class-level static, so all instances of the class
/// share one value; `maskMode` starts at `MaskModeAlpha` (1).
#[derive(Debug, Clone, Copy)]
pub(crate) struct ModuleSettings {
    /// `MaskModeAlpha`.
    pub(crate) mask_mode: i64,
    pub(crate) mask_region_clipping: bool,
    pub(crate) mip_map_enabled: bool,
    /// `getAlphaOp`/`setAlphaOp` are `int` accessors.
    pub(crate) alpha_op: i64,
    pub(crate) protect_translucent: bool,
    pub(crate) pixelate_division: i64,
}

impl Default for ModuleSettings {
    fn default() -> Self {
        Self {
            mask_mode: 1,
            mask_region_clipping: false,
            mip_map_enabled: false,
            alpha_op: 0,
            protect_translucent: false,
            pixelate_division: 1,
        }
    }
}

/// The per-instance payload of `D3DEmoteModule`.
///
/// The class stores nothing per instance — every setting is class-wide — so
/// the payload only marks the instance.
#[derive(Default)]
pub(crate) struct ModuleInst;

/// An engine-facing failure, with the text a script sees.
fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

/// The write a class object answers for an instance property.
fn class_only() -> ObjectError {
    ObjectError::CallNotServed
}

/// Require the named number of arguments.
fn require(arguments: &[Variant], count: usize, method: &str) -> Result<(), ObjectError> {
    if arguments.len() < count {
        return Err(engine_error(format!("{method}: bad parameter count")));
    }
    Ok(())
}

/// One class-wide integer setting.
fn int_setting(
    engine: *mut c_void,
    get: fn(&ModuleSettings) -> i64,
    set: fn(&mut ModuleSettings, i64),
) -> MemberFn {
    native_seam::property::<ModuleInst>(
        move |_payload| {
            let binding =
                resolve(engine).ok_or_else(|| engine_error(super::helpers::NO_BINDING))?;
            let ctx = binding.ctx();
            // SAFETY: the caller resolved the context from the installed binding.
            let services = unsafe { ctx.services() };
            let settings = services.state::<MotionStore>().module;
            Ok(Variant::Integer(get(&settings)))
        },
        Some(move |_payload: &mut ModuleInst, value: &Variant| {
            let number = value
                .to_integer()
                .map_err(|error| engine_error(format!("D3DEmoteModule: {error}")))?;
            let binding =
                resolve(engine).ok_or_else(|| engine_error(super::helpers::NO_BINDING))?;
            let ctx = binding.ctx();
            // SAFETY: the caller resolved the context from the installed binding.
            let services = unsafe { ctx.services() };
            set(&mut services.state::<MotionStore>().module, number);
            Ok(Variant::Void)
        }),
        class_only,
    )
}

/// One class-wide boolean setting.
fn bool_setting(
    engine: *mut c_void,
    get: fn(&ModuleSettings) -> bool,
    set: fn(&mut ModuleSettings, bool),
) -> MemberFn {
    native_seam::property::<ModuleInst>(
        move |_payload| {
            let binding =
                resolve(engine).ok_or_else(|| engine_error(super::helpers::NO_BINDING))?;
            let ctx = binding.ctx();
            // SAFETY: the caller resolved the context from the installed binding.
            let services = unsafe { ctx.services() };
            let settings = services.state::<MotionStore>().module;
            Ok(Variant::Integer(i64::from(get(&settings))))
        },
        Some(move |_payload: &mut ModuleInst, value: &Variant| {
            let flag = match value {
                Variant::Void => false,
                Variant::Integer(number) => *number != 0,
                Variant::Real(number) => *number != 0.0,
                Variant::String(text) => {
                    crate::natives::system::tjs_string_to_integer(&String::from_utf16_lossy(
                        text.as_utf16(),
                    )) != 0
                }
                Variant::Octet(_) => true,
                Variant::Object(closure) => !closure.is_null(),
            };
            let binding =
                resolve(engine).ok_or_else(|| engine_error(super::helpers::NO_BINDING))?;
            let ctx = binding.ctx();
            // SAFETY: the caller resolved the context from the installed binding.
            let services = unsafe { ctx.services() };
            set(&mut services.state::<MotionStore>().module, flag);
            Ok(Variant::Void)
        }),
        class_only,
    )
}

/// The `D3DEmoteModule` class.
fn module_class(engine: *mut c_void) -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        (
            "D3DEmoteModule",
            native_seam::instance::<ModuleInst>(|_payload, _arguments, _objthis| Ok(Variant::Void)),
        ),
        (
            "setMaxTextureSize",
            native_seam::static_member(move |_class, arguments, _objthis| {
                // The stub stores nothing.
                require(arguments, 2, "setMaxTextureSize")?;
                Ok(Variant::Void)
            }),
        ),
        (
            "maskMode",
            int_setting(
                engine,
                |settings| settings.mask_mode,
                |settings, value| settings.mask_mode = value,
            ),
        ),
        (
            "maskRegionClipping",
            bool_setting(
                engine,
                |settings| settings.mask_region_clipping,
                |settings, value| settings.mask_region_clipping = value,
            ),
        ),
        (
            "mipMapEnabled",
            bool_setting(
                engine,
                |settings| settings.mip_map_enabled,
                |settings, value| settings.mip_map_enabled = value,
            ),
        ),
        (
            "alphaOp",
            int_setting(
                engine,
                |settings| settings.alpha_op,
                |settings, value| settings.alpha_op = value,
            ),
        ),
        (
            "protectTranslucentTextureColor",
            bool_setting(
                engine,
                |settings| settings.protect_translucent,
                |settings, value| settings.protect_translucent = value,
            ),
        ),
        (
            "pixelateDivision",
            int_setting(
                engine,
                |settings| settings.pixelate_division,
                |settings, value| settings.pixelate_division = value,
            ),
        ),
        (
            "TimelinePlayFlagParallel",
            native_seam::value(|_class| Variant::Integer(1)),
        ),
        (
            "TimelinePlayFlagSequential",
            native_seam::value(|_class| Variant::Integer(2)),
        ),
        ("finalize", native_seam::finalizer()),
    ];
    let class = NativeClass::new(
        "D3DEmoteModule",
        Rc::new(()),
        table,
        Some(Rc::new(|class, _arguments| {
            let instance = tjs::NativeInstance::new(class, "D3DEmoteModule", ModuleInst);
            let receiver: Rc<dyn Dispatch> = instance;
            Ok(Variant::Object(tjs::vm::runtime::variant::Closure::bound(
                receiver,
            )))
        })),
    );
    // The class is subclassable: `super.D3DEmoteModule()` constructs the base
    // on a script subclass's receiver.
    class.set_base_constructor(|class, receiver| {
        let instance = tjs::NativeInstance::new(class, "D3DEmoteModule", ModuleInst);
        let native: Rc<dyn tjs::native_seam::NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        class.install_named_constructor(receiver, |_arguments, _instance| Ok(Variant::Void))?;
        Ok(Some(instance))
    });
    class
}

/// Register the top-level `D3DEmoteModule` class.
pub(crate) fn register_d3d_emote_module(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let engine = unsafe { ctx.engine() }.raw() as *mut c_void;
    ctx.register_rust_class(module_class(engine))
}
