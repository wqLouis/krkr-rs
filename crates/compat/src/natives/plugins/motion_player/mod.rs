//! `motion_player` plugin — full port of the reference `motionplayer.dll`
//! surface (`Motion`, `Player`, `ResourceManager`, `SeparateLayerAdaptor`,
//! `D3DAdaptor`, `SourceCache`, `ObjSource`, `Point`, `Circle`, `Rect`,
//! `Quad`, `LayerGetter`).
//!
//! Behavioural reference: `reference/cpp/plugins/motionplayer/main.cpp`
//! (registration), `Player.*` (player core / timeline / layers / particles),
//! `MotionNode.h`, `NodeTree.cpp`, `ResourceManager.*`, `manual.tjs`.
//!
//! The reference is a large PSB-driven mesh/physics renderer. This port keeps
//! the complete script-visible surface and the playback model (timelines,
//! variables, transitions, wind/outer force, layer queries, particles) and
//! composes the L2 `engine_api::Scene` layer system for drawing instead of
//! re-implementing the D3D rasterizer. PSB data is parsed by the shared
//! `psb_file` container parser, mapped to the runtime model in [`model`], and
//! its pixel chunks are decoded by [`texture`] on the engine's job pool: the
//! chunks of one pose are independent, so they are decoded in parallel and
//! the draw waits for the pixels it needs.
//!
//! # Coordination note
//!
//! The reference splits the classes across two DLLs (`motionplayer.dll` and
//! `emoteplayer.dll`); the compat VM rejects duplicate class names, so
//! [`register`] is idempotent: it skips any class that already exists and
//! attaches its subclasses to the existing `Motion` object. Running alongside
//! a separate `emote_player` port therefore cannot make installation fail.
//!
//! Only `Player`, `Motion`, `D3DEmotePlayer` and `D3DEmoteModule` are
//! top-level classes in the reference (`reference/cpp/plugins/motionplayer/
//! main.cpp:128,427,565,588`). The remaining classes are registered through
//! the global-publishing ABI and their global is deleted right after they are
//! aliased into `Motion`, so they exist only as `Motion.*`.
#![allow(unsafe_code)]

#[macro_use]
mod macros;

pub(crate) mod adaptors;
pub(crate) mod animator;
pub(crate) mod emote;
pub(crate) mod helpers;
pub(crate) mod model;
pub(crate) mod player;
pub(crate) mod resource;
pub(crate) mod texture;

use std::ffi::c_void;

use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::Variant;
use tjs::{DetachedValue, RetainedValue, TjsValue};

use crate::natives::construct;
use crate::script::{ScriptOptions, ScriptScope};
use crate::{CompatCtx, CompatError};

/// Per-engine scratch state shared by the `motion_player` callbacks.
///
/// The C++ trampoline copies a returned string immediately after the callback
/// returns, so the scratch buffer only has to outlive the call; keeping it in
/// the service state preserves the single-process-wide-binding rule.
#[derive(Default)]
pub(crate) struct MotionState {
    /// Scratch bytes for a returned string result.
    pub(crate) string: Vec<u8>,
    /// The class-static `Player.useD3D` probe object, created once at
    /// registration and duplicated on every read
    /// (`reference/cpp/plugins/motionplayer/main.cpp:498-509`).
    pub(crate) use_d3d_probe: Option<DetachedValue>,
}

/// A TJS value stored on a native instance across calls.
#[derive(Default)]
pub(crate) enum StoredValue {
    /// `void`
    #[default]
    Void,
    /// TJS `null`
    Null,
    /// Integer.
    Integer(i64),
    /// Real.
    Real(f64),
    /// String.
    String(String),
    /// Retained object.
    Object(DetachedValue),
}

impl StoredValue {
    /// The TJS object id, if this value is an object.
    pub(crate) fn object_id(&self) -> Option<usize> {
        match self {
            Self::Object(module) => Some(module.raw_id().as_ptr() as usize),
            _ => None,
        }
    }

    /// Capture a script value the Rust member table hands to a member.
    ///
    /// An object keeps the identity the script sees: one the engine owns is
    /// retained as it is, and one the Rust side owns is anchored in the
    /// script scope so it has an id here too.
    pub(crate) fn from_variant(value: &Variant, ctx: &CompatCtx) -> Result<Self, String> {
        match value {
            Variant::Void => Ok(Self::Void),
            Variant::Integer(number) => Ok(Self::Integer(*number)),
            Variant::Real(number) => Ok(Self::Real(*number)),
            Variant::String(text) => Ok(Self::String(String::from_utf16_lossy(text.as_utf16()))),
            Variant::Octet(_) => Ok(Self::Void),
            Variant::Object(closure) => {
                let Some(object) = closure.object() else {
                    return Ok(Self::Null);
                };
                // SAFETY: the caller resolved `ctx` from the installed binding.
                let engine = unsafe { ctx.engine() };
                let retained = match object.engine_id() {
                    Some(id) => engine.duplicate_retained(id),
                    None => tjs::vm::runtime::bridge::retain_host_object(
                        engine,
                        object,
                        &crate::native_util::services(ctx).script_globals(),
                    )
                    .map_err(|error| error.to_string()),
                }?;
                Ok(Self::Object(retained))
            }
        }
    }

    /// This value as the script value a member hands back.
    pub(crate) fn to_variant(&self, ctx: &CompatCtx) -> Result<Variant, String> {
        match self {
            Self::Void | Self::Null => Ok(Variant::Void),
            Self::Integer(value) => Ok(Variant::Integer(*value)),
            Self::Real(value) => Ok(Variant::Real(*value)),
            Self::String(value) => Ok(Variant::String(TjsString::from(value.clone()))),
            Self::Object(module) => {
                // SAFETY: the caller resolved `ctx` from the installed binding.
                let engine = unsafe { ctx.engine() };
                let duplicate = engine.duplicate_retained(module.raw_id())?;
                let handle = tjs::vm::runtime::bridge::CHandle::new(
                    std::rc::Rc::new(engine.share()),
                    duplicate,
                )
                .map_err(|error| error.to_string())?;
                Ok(Variant::Object(tjs::vm::runtime::variant::Closure::bound(
                    std::rc::Rc::new(handle),
                )))
            }
        }
    }

    /// Convert into a [`RetainedValue`] for a getter result.
    pub(crate) fn to_retained(&self, ctx: &CompatCtx) -> Result<RetainedValue, String> {
        match self {
            Self::Void | Self::Null => Ok(RetainedValue::Value(TjsValue::Void)),
            Self::Integer(value) => Ok(RetainedValue::Value(TjsValue::Integer(*value))),
            Self::Real(value) => Ok(RetainedValue::Value(TjsValue::Real(*value))),
            Self::String(value) => Ok(RetainedValue::Value(TjsValue::String(value.clone()))),
            Self::Object(module) => {
                // SAFETY: the caller resolved `ctx` from the installed binding.
                unsafe { ctx.engine() }
                    .duplicate_retained(module.raw_id())
                    .map(RetainedValue::Object)
                    .map_err(|error| error.to_string())
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Motion namespace constants
// ---------------------------------------------------------------------------

/// The `Motion` namespace class.
///
/// Every member is a constant; the class is the object the plugin attaches its
/// subclasses to, so a script reads `Motion.LayerTypeMotion` and
/// `Motion.Player` from the same class object.
fn motion_class() -> std::rc::Rc<tjs::NativeClass> {
    let table: Vec<(&'static str, tjs::native_seam::MemberFn)> = vec![
        (
            "LayerTypeObj",
            tjs::native_seam::value(|_class| Variant::Integer(0)),
        ),
        (
            "LayerTypeShape",
            tjs::native_seam::value(|_class| Variant::Integer(1)),
        ),
        (
            "LayerTypeLayout",
            tjs::native_seam::value(|_class| Variant::Integer(2)),
        ),
        (
            "LayerTypeMotion",
            tjs::native_seam::value(|_class| Variant::Integer(3)),
        ),
        (
            "LayerTypeParticle",
            tjs::native_seam::value(|_class| Variant::Integer(4)),
        ),
        (
            "LayerTypeCamera",
            tjs::native_seam::value(|_class| Variant::Integer(5)),
        ),
        (
            "ShapeTypePoint",
            tjs::native_seam::value(|_class| Variant::Integer(0)),
        ),
        (
            "ShapeTypeCircle",
            tjs::native_seam::value(|_class| Variant::Integer(1)),
        ),
        (
            "ShapeTypeRect",
            tjs::native_seam::value(|_class| Variant::Integer(2)),
        ),
        (
            "ShapeTypeQuad",
            tjs::native_seam::value(|_class| Variant::Integer(3)),
        ),
        (
            "PlayFlagForce",
            tjs::native_seam::value(|_class| Variant::Integer(1)),
        ),
        (
            "PlayFlagChain",
            tjs::native_seam::value(|_class| Variant::Integer(2)),
        ),
        (
            "PlayFlagAsCan",
            tjs::native_seam::value(|_class| Variant::Integer(4)),
        ),
        (
            "PlayFlagJoin",
            tjs::native_seam::value(|_class| Variant::Integer(8)),
        ),
        (
            "PlayFlagStealth",
            tjs::native_seam::value(|_class| Variant::Integer(16)),
        ),
        (
            "TransformOrderFlip",
            tjs::native_seam::value(|_class| Variant::Integer(0)),
        ),
        (
            "TransformOrderAngle",
            tjs::native_seam::value(|_class| Variant::Integer(1)),
        ),
        (
            "TransformOrderZoom",
            tjs::native_seam::value(|_class| Variant::Integer(2)),
        ),
        (
            "TransformOrderSlant",
            tjs::native_seam::value(|_class| Variant::Integer(3)),
        ),
        (
            "CoordinateRecutangularXY",
            tjs::native_seam::value(|_class| Variant::Integer(0)),
        ),
        (
            "CoordinateRecutangularXZ",
            tjs::native_seam::value(|_class| Variant::Integer(1)),
        ),
        (
            "MaskModeStencil",
            tjs::native_seam::value(|_class| Variant::Integer(0)),
        ),
        (
            "MaskModeAlpha",
            tjs::native_seam::value(|_class| Variant::Integer(1)),
        ),
    ];
    let construct: Option<std::rc::Rc<tjs::native_seam::ConstructorFn>> =
        Some(std::rc::Rc::new(|class, _arguments| {
            let instance: std::rc::Rc<dyn tjs::vm::runtime::object::Dispatch> =
                tjs::native_seam::NativeInstance::new(class, "Motion", ());
            Ok(Variant::Object(tjs::vm::runtime::variant::Closure::bound(
                instance,
            )))
        }));
    let class = tjs::NativeClass::new("Motion", std::rc::Rc::new(()), table, construct);
    class.set_base_constructor(|class, receiver| {
        let instance = tjs::native_seam::NativeInstance::new(class, "Motion", ());
        let native: std::rc::Rc<dyn tjs::native_seam::NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        class.install_named_constructor(receiver, |_arguments, _instance| Ok(Variant::Void))?;
        Ok(Some(instance))
    });
    class
}

// ---------------------------------------------------------------------------
// Idempotent registration helpers
// ---------------------------------------------------------------------------

/// Whether the global `name` is already defined.
fn global_exists(ctx: &CompatCtx, name: &str) -> bool {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let engine = unsafe { ctx.engine() };
    // `typeof global.<name>` reports an absent member as `"undefined"`; the
    // bare `typeof <name>` spelling reads the name as an ordinary variable,
    // and an unknown global raises instead of answering.
    let expression = format!("typeof global.{name}");
    match ScriptScope::new(engine, ctx).evaluate(
        &expression,
        "motion_player",
        ScriptOptions::default(),
    ) {
        Ok(RetainedValue::Value(TjsValue::String(kind))) => kind != "undefined",
        Ok(_) => true,
        Err(_) => false,
    }
}

/// Whether the global `object`'s `member` is already defined.
fn member_exists(ctx: &CompatCtx, object: &str, member: &str) -> bool {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let engine = unsafe { ctx.engine() };
    // The last member of the chain is read with the must-exist semantics,
    // so an absent member answers `"undefined"` instead of raising.
    let expression = format!("typeof global.{object}.{member}");
    match ScriptScope::new(engine, ctx).evaluate(
        &expression,
        "motion_player",
        ScriptOptions::default(),
    ) {
        Ok(RetainedValue::Value(TjsValue::String(kind))) => kind != "undefined",
        _ => false,
    }
}

/// Attach `Motion.<public>` = the global class `internal`.
///
/// Returns whether the class object was found and attached; a missing
/// `internal` global is an ordinary `false` so the caller can decide whether
/// to delete its registration global.
fn attach_named(
    ctx: &CompatCtx,
    public: &str,
    internal: &str,
    motion_id: tjs::Tjs2ValueId,
) -> Result<bool, String> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let engine = unsafe { ctx.engine() };
    let Ok(RetainedValue::Object(class)) =
        ScriptScope::new(engine, ctx).evaluate(internal, "motion_player", ScriptOptions::default())
    else {
        return Ok(false);
    };
    let id = class.raw_id().as_ptr() as usize as u64;
    engine
        .set_member(motion_id, public, &TjsValue::Retained(id))
        .map_err(|error| error.to_string())?;
    drop(class);
    Ok(true)
}

/// Register the plugin's native surface on the VM.
///
/// Idempotent: classes that another `Motion` implementation already registered
/// are left untouched, so installing the plugin family cannot fail with a
/// duplicate-class error.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // Motion namespace. If it already exists, only fill in missing members.
    if !global_exists(ctx, "Motion") {
        ctx.register_rust_class(motion_class())?;
    }

    // `Player` is a top-level class in the reference and is aliased into
    // `Motion` by the PostRegist callback.
    if !global_exists(ctx, "Player") {
        player::register(ctx)?;
        register_use_d3d_probe(ctx)?;
    }
    // The namespace-only classes are `Motion.*` subclasses in the reference:
    // `NCB_REGISTER_SUBCLASS_DELAY` only defines their members and
    // `NCB_SUBCLASS` attaches them under `Motion` as a `TJS_STATICMEMBER`
    // (`reference/cpp/core/plugin/ncbind.hpp:1963-1970`, `:1982-1987`,
    // `reference/cpp/plugins/motionplayer/main.cpp:427-441`). The ABI always
    // publishes a global for a registration, so the port registers each here
    // and deletes that global after aliasing it into `Motion`; idempotency
    // therefore keys on the `Motion` member, not the deleted global.
    if !member_exists(ctx, "Motion", "ResourceManager") {
        resource::register(ctx)?;
    }
    if !member_exists(ctx, "Motion", "SeparateLayerAdaptor") {
        adaptors::register_adaptors(ctx)?;
    }
    if !member_exists(ctx, "Motion", "Point") {
        adaptors::register_geometry(ctx)?;
    }
    if !member_exists(ctx, "Motion", "EmotePlayer") {
        emote::register_emote_player(ctx)?;
    }
    // `D3DEmotePlayer` and `D3DEmoteModule` are genuine top-level classes in
    // the reference (`reference/cpp/plugins/motionplayer/main.cpp:565,588`).
    if !global_exists(ctx, "D3DEmotePlayer") {
        emote::register_d3d_emote_player(ctx)?;
    }
    if !global_exists(ctx, "D3DEmoteModule") {
        emote::register_d3d_emote_module(ctx)?;
    }

    // The post-registration callback defines two empty dictionaries on the
    // global object when they are unset, because an encrypted
    // `keybinder.tjs` dereferences them unconditionally
    // (`reference/cpp/plugins/motionplayer/main.cpp:534-544`).
    install_shortcut_globals(ctx);

    // Keep the `Motion` and global objects alive while aliasing the
    // subclasses and deleting their registration globals.
    let (motion_handle, global_handle) = {
        // SAFETY: a `CompatCtx` is only created for a bound, live engine.
        let engine = unsafe { ctx.engine() };
        let motion = match ScriptScope::new(engine, ctx).evaluate(
            "Motion",
            "motion_player",
            ScriptOptions::default(),
        ) {
            Ok(RetainedValue::Object(object)) => Some(object),
            _ => None,
        };
        let global = match engine.global_object() {
            Ok(object) => Some(object),
            Err(error) => {
                log::warn!("motion_player: the global object could not be reached: {error}");
                None
            }
        };
        (motion, global)
    };
    let motion_id = motion_handle
        .as_ref()
        .map(DetachedValue::raw_id)
        .unwrap_or(tjs::Tjs2ValueId::null());
    let global_id = global_handle
        .as_ref()
        .map(DetachedValue::raw_id)
        .unwrap_or(tjs::Tjs2ValueId::null());

    if !motion_id.is_null() {
        // (public `Motion.*` name, registration class name, keeps a global).
        // `Rect` is registered as `MotionRect` because the core VM already
        // owns the `Rect` class; `Player` is the only class aliased into
        // `Motion` that keeps its global. `D3DEmotePlayer` and
        // `D3DEmoteModule` are genuine top-level classes and are not
        // namespace members (`reference/cpp/plugins/motionplayer/
        // main.cpp:128,565,588`).
        for (public, internal, top_level) in [
            ("Player", "Player", true),
            ("ResourceManager", "ResourceManager", false),
            ("SeparateLayerAdaptor", "SeparateLayerAdaptor", false),
            ("D3DAdaptor", "D3DAdaptor", false),
            ("SourceCache", "SourceCache", false),
            ("ObjSource", "ObjSource", false),
            ("Point", "Point", false),
            ("Circle", "Circle", false),
            ("Rect", "MotionRect", false),
            ("Quad", "Quad", false),
            ("LayerGetter", "LayerGetter", false),
            ("EmotePlayer", "EmotePlayer", false),
        ] {
            if !member_exists(ctx, "Motion", public) {
                let attached = attach_named(ctx, public, internal, motion_id).unwrap_or(false);
                // The global exists only because the registration ABI always
                // publishes one; the reference exposes these classes solely
                // under `Motion`. `delete_member`'s absent-member error
                // (`TJS_E_MEMBERNOTFOUND`, `tjsObject.cpp:1546`) can only
                // occur when an earlier install already removed the global,
                // so report it without failing the install.
                if attached
                    && !top_level
                    && !global_id.is_null()
                    && let Err(error) = ctx.delete_member(global_id, internal)
                {
                    log::warn!("motion_player: global `{internal}` already absent: {error}");
                }
            }
        }
    }
    Ok(())
}

/// Define `global.ShortCutInitialPadKeyMap` and
/// `global.ShortCutInitialGamePadKeyMap` as empty dictionaries when unset.
///
/// The reference runs `global.X === void ? (global.X = %[]) : void` for each
/// name and swallows any exception
/// (`reference/cpp/plugins/motionplayer/main.cpp:536-543`).
fn install_shortcut_globals(ctx: &CompatCtx) {
    if !global_exists(ctx, "ShortCutInitialPadKeyMap") {
        // SAFETY: a `CompatCtx` is only created for a bound, live engine.
        if let Err(error) = unsafe { ctx.engine() }
            .exec_script("global.ShortCutInitialPadKeyMap = %[];", "motion_player")
        {
            log::warn!("motion_player: cannot define ShortCutInitialPadKeyMap: {error}");
        }
    }
    if !global_exists(ctx, "ShortCutInitialGamePadKeyMap") {
        // SAFETY: a `CompatCtx` is only created for a bound, live engine.
        if let Err(error) = unsafe { ctx.engine() }.exec_script(
            "global.ShortCutInitialGamePadKeyMap = %[];",
            "motion_player",
        ) {
            log::warn!("motion_player: cannot define ShortCutInitialGamePadKeyMap: {error}");
        }
    }
}

/// Install the class-static `Player.useD3D` probe object.
///
/// The post-registration callback attaches an empty dictionary to the `Player`
/// class with `TJS_STATICMEMBER`, so `Motion.Player.useD3D` reads as an
/// object. The marker is created once and duplicated on every read so its
/// identity is stable across reads.
fn register_use_d3d_probe(ctx: &CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` is only created for a bound, live engine.
    let engine = unsafe { ctx.engine() };
    let marker = match construct::dictionary(engine) {
        Ok(marker) => marker,
        Err(error) => {
            return Err(CompatError::Register(format!(
                "motion_player: could not create the Player.useD3D probe: {error}"
            )));
        }
    };
    // SAFETY: the caller holds the live services.
    unsafe { ctx.services() }
        .state::<MotionState>()
        .use_d3d_probe = Some(marker);
    let globals = crate::native_util::services(ctx).script_globals();
    let raw = engine.raw() as *mut c_void;
    tjs::vm::runtime::natives::registry::add_member(
        &globals,
        "Player",
        "useD3D",
        use_d3d_probe_member(raw),
    )
    .map_err(|error| {
        CompatError::Register(format!(
            "motion_player: could not add Player.useD3D: {error}"
        ))
    })
}

/// The `Player.useD3D` class property: the probe marker, duplicated per read.
fn use_d3d_probe_member(engine: *mut c_void) -> tjs::native_seam::MemberFn {
    tjs::native_seam::class_property(
        move || {
            let resolved = crate::natives::system::resolve(engine)
                .ok_or_else(|| engine_error("Player.useD3D: compat context is not bound"))?;
            let ctx = resolved.ctx();
            // SAFETY: the caller resolved the live binding; `ctx` outlives `services`.
            let services = unsafe { ctx.services() };
            let id = services
                .state::<MotionState>()
                .use_d3d_probe
                .as_ref()
                .map(DetachedValue::raw_id)
                .ok_or_else(|| {
                    engine_error("Player.useD3D: the probe marker is not initialized")
                })?;
            let duplicate = resolved
                .engine()
                .duplicate_retained(id)
                .map_err(|error| engine_error(format!("Player.useD3D: {error}")))?;
            let handle = tjs::vm::runtime::bridge::CHandle::new(
                std::rc::Rc::new(resolved.engine().share()),
                duplicate,
            )?;
            Ok(Variant::Object(tjs::vm::runtime::variant::Closure::bound(
                std::rc::Rc::new(handle),
            )))
        },
        None::<fn(&Variant) -> Result<Variant, tjs::ObjectError>>,
    )
}

/// An engine-facing failure, with the text a script sees.
fn engine_error(message: impl Into<String>) -> tjs::ObjectError {
    tjs::ObjectError::Engine(TjsString::from(message.into()))
}
