//! The visual `Layer` native class.
#![allow(unsafe_code)]

use std::any::Any;
use std::cell::RefCell;
use std::ffi::c_void;
use std::rc::{Rc, Weak};

use crate::engine_api::InputState;
use crate::engine_api::{LayerState, Rect, Scene};
use api::blend::BlendMode;
use tjs::native_seam::{self, DropHook, MemberFn, NativeClass, NativeInstance, NativeObject};
use tjs::vm::runtime::bridge::CHandle;
use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{DetachedValue, RetainedValue, Tjs2Engine, TjsValue};

use super::common::{
    DEFAULT_FONT_COLOR, DEFAULT_FONT_FACE, DEFAULT_FONT_HEIGHT, ObjectHandle, ObjectKind,
    actual_color_bytes, argb_to_rgba, bound, duplicate_object, input_ref, register_seam_class,
    reparent_layer, scene_mut, scene_ref,
};
use crate::collections::Map;
pub(super) use crate::native_util::engine_error;
use crate::native_util::{class_only, payload_cell};
use crate::natives::construct;
use crate::{CompatCtx, CompatError};

mod blend;
mod events;
mod focus;
mod order;
mod pixels;
mod transitions;
mod util;

pub(crate) use blend::from_native;
pub use focus::take_capture_releases;
pub(crate) use focus::{
    blur_tree, clear_domain_focus, clear_layer_focus, focus_layer, focus_layer_in_input_domain,
};
pub(crate) use transitions::TransitionRuntimeState;
pub use transitions::{
    advance_self_updating_transitions, advance_transitions, advance_transitions_timed,
};

/// The neutral colour of a window's primary layer: opaque white, so the
/// region its image grows into is an opaque backdrop.
const PRIMARY_NEUTRAL_COLOR: i64 = 0xffff_ffff;

/// Per-layer L3 state that has no home in the L2 `engine_api::Scene` yet: the
/// active transition, the modal-layer stack and the pending capture-release
/// requests the frame body drains.
///
/// Keyed by [`std::any::TypeId`] in [`CompatServices::state`](crate::CompatServices::state),
/// never a process global.
#[derive(Default)]
pub(crate) struct LayerExtras {
    /// Active `beginTransition` state per layer id.
    transitions: Map<u32, LayerTransition>,
    /// The scene's structure and content revisions the last
    /// script-cached-layer pass ran at, so an unchanged frame composites
    /// nothing.
    cache_revisions: Option<(u64, u64)>,
    /// Reference `tTVPLayerManager::ModalLayerVector`: modal layer ids.
    modes: Vec<u32>,
    /// `releaseCapture` requests the tree owner drains.
    release_capture: Vec<u32>,
    /// `releaseTouchCapture` requests (`None` = all contacts).
    release_touch_capture: Vec<(u32, Option<u64>)>,
}

/// One active layer transition (`beginTransition`).
struct LayerTransition {
    trans: crate::engine_api::Trans,
    /// The `transwith` layer the destination is being blended into (the
    /// reference's transition source).
    source: u32,
    /// Reference `TransWithChildren` (`LayerIntf.cpp:7872`): the transition
    /// blends the destination's and source's whole subtrees rather than
    /// their MainImages.
    with_children: bool,
}

/// Composite every script-cached layer's subtree into its cache and hand the
/// result to the projection: the per-frame step of `Layer.cached`.
///
/// The pass runs as a frame-body pump after the transition step, so a cache
/// that contains a transition sees the frame just blended, and before the
/// engine uploads and projects. It does nothing while the scene is unchanged:
/// no layer or bitmap edit, no timer-driven composite and no structural or
/// content revision bump means no cache can be stale.
///
/// A layer owned by an active transition keeps its cache slots for the
/// transition step and is left alone. A cached layer whose subtree contains a
/// whole-subtree transition cannot represent that transition's frame, so its
/// published cache is withdrawn and the layer draws live until the transition
/// ends. A layer that is hidden, or has neither its own image nor a visible
/// child, is skipped because the projection does not draw it.
///
/// The compositor reuses its content bitmap and recomposites only when the
/// subtree's recalc flag or its source images' generations changed, so a
/// stable frame calls no pixel work. Cached layers are visited deepest first,
/// so a parent composites through the cache its children publish in the same
/// pass instead of waiting for the next frame to see it.
///
/// # Errors
///
/// Returns the composite failure of one cached layer as a message; the
/// other layers are still composited.
pub fn refresh_cached_layers(ctx: &crate::CompatCtx) -> Result<(), String> {
    let (structure, content) = {
        let scene = scene_ref(ctx)?;
        (scene.structure_revision(), scene.content_revision())
    };
    let (last_revisions, in_transition, whole_subtree_transitions) = {
        // SAFETY: the caller resolved `ctx` from the installed binding.
        let services = unsafe { ctx.services() };
        let extras = services.layer_extras();
        (
            extras.cache_revisions,
            extras.transitions.keys().copied().collect::<Vec<u32>>(),
            extras
                .transitions
                .iter()
                .filter(|(_, entry)| entry.with_children)
                .map(|(&id, _)| id)
                .collect::<Vec<u32>>(),
        )
    };
    if last_revisions == Some((structure, content)) {
        return Ok(());
    }

    let scene = scene_mut(ctx)?;
    // The transition step owns the cache slots of these layers' ancestors too:
    // an ancestor's cache would hold the un-blended image the frame replaces.
    // A frame or an effect draw the projection draws never reaches a bitmap at
    // all, so an ancestor's cache cannot hold it either, and the layer has to
    // draw live for it to appear.
    let mut blocked: Vec<u32> = Vec::new();
    for &id in &in_transition {
        if scene.layer(id).is_some_and(|layer| layer.effect.is_some()) {
            blocked.extend(ancestors(scene, id));
        }
    }
    for id in whole_subtree_transitions {
        blocked.extend(ancestors(scene, id));
    }
    // Deepest first: a cached parent draws its cached descendants through the
    // caches this pass publishes, so one pass gives every level the current
    // child cache instead of the previous frame's.
    let mut cached: Vec<(usize, u32)> = Vec::new();
    for layer in &scene.layers {
        if layer.cached {
            cached.push((ancestors(scene, layer.id).len(), layer.id));
        }
    }
    cached.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    for (_, id) in cached {
        if in_transition.contains(&id) {
            continue;
        }
        if blocked.contains(&id) {
            scene.set_cache_bitmap(id, None);
            continue;
        }
        if !layer_seen(scene, id) {
            continue;
        }
        if !layer_has_content(scene, id) {
            // Nothing drawable is left: withdraw a cache published by an
            // earlier frame so the projection draws the live subtree.
            scene.set_cache_bitmap(id, None);
            continue;
        }
        // The cached layer's subtree is composited on the device when it can
        // draw it; a tree the device refuses is composited on the CPU, which
        // is the exact path.
        let content =
            match util::device_subtree_content(scene, id) {
                Some(content) => content,
                None => crate::engine_api::layer_ops::render_layer_subtree(scene, id).ok_or_else(
                    || format!("Layer.cached: cannot composite the subtree of layer {id}"),
                )?,
            };
        if scene.layer(id).and_then(|layer| layer.bitmap) != Some(content) {
            scene.set_cache_bitmap(id, Some(content));
        }
    }
    let revisions = (scene.structure_revision(), scene.content_revision());
    // SAFETY: see above.
    let services = unsafe { ctx.services() };
    let mut extras = services.layer_extras();
    extras.cache_revisions = Some(revisions);
    Ok(())
}

/// The layer's ancestors, nearest first.
fn ancestors(scene: &Scene, id: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let mut current = scene.layer(id).and_then(|layer| layer.parent);
    while let Some(next) = current {
        let Some(layer) = scene.layer(next) else {
            break;
        };
        out.push(layer.id);
        if out.len() > scene.layers.len() {
            break;
        }
        current = layer.parent;
    }
    out
}

/// Whether the layer and every ancestor is visible: the projection draws a
/// layer only then, and its cache only in that case.
fn layer_seen(scene: &Scene, id: u32) -> bool {
    let mut current = Some(id);
    let mut steps = 0usize;
    while let Some(next) = current {
        let Some(layer) = scene.layer(next) else {
            return false;
        };
        if !layer.visible {
            return false;
        }
        steps += 1;
        if steps > scene.layers.len() {
            return false;
        }
        current = layer.parent;
    }
    true
}

/// Whether the layer has a subtree worth compositing: its own image or a
/// visible, non-transparent direct child, with no transition self image
/// standing in for its own image.
fn layer_has_content(scene: &Scene, id: u32) -> bool {
    let Some(layer) = scene.layer(id) else {
        return false;
    };
    layer.transition_self.is_none()
        && (layer.bitmap.is_some()
            || layer.children.iter().any(|child| {
                scene
                    .layer(*child)
                    .is_some_and(|c| c.visible && c.opacity != 0.0)
            }))
}

#[derive(Default)]
pub(crate) struct LayerInst {
    id: Option<u32>,
    /// Whether the scene record and owned resources were already released.
    released: bool,
    /// Set by the native constructor (`super.Layer(...)`). Before it runs the
    /// layer exists but is detached from its window and parent; `id` is
    /// already allocated so the reference's pre-`Construct` member writes
    /// land.
    attached: bool,
    /// The cached `Font` wrapper. A member read of `font` hands the same
    /// object back, so the cell is filled from behind a shared payload borrow.
    font_object: RefCell<Option<DetachedValue>>,
    /// Reference `tTJSNI_BaseLayer::CursorX_Work` (`LayerIntf.cpp:347`): the
    /// pending X `SetCursorX` stores for the next `SetCursorY`.
    cursor_x_work: i32,
    /// The constructor's first argument retained as the action owner whose
    /// `action` member receives the native event dispatches.
    action_owner: Option<DetachedValue>,
    /// The type number the script wrote into `layer.type`.
    ///
    /// The number is the layer's own: a value that names no type reads back
    /// as it was written, and the layer keeps the blend it had.
    type_value: i64,
}

impl LayerInst {
    /// The scene id the layer holds, once it is constructed.
    ///
    /// The scene record is created with the object and released with it, so
    /// the id is the layer's identity for every L2 operation; a member a
    /// plugin attaches to the class reads it here rather than resolving the
    /// receiver again.
    pub(crate) fn scene_id(&self) -> Option<u32> {
        self.id
    }
}

/// The scene id a `Layer` payload carries — the reader behind the VM's
/// native-instance lookup (`native_instance_payload("Layer")`), replacing
/// the removed `id`/`nativeId` script members for engine call sites.
pub(super) fn layer_payload_id(payload: *mut c_void) -> Option<u32> {
    // SAFETY: `native_instance_payload("Layer")` only hands out Layer payloads.
    unsafe { &*(payload as *const LayerInst) }.id
}

/// The scene id in the payload of a `Layer` instance held by the runtime.
pub(super) fn layer_seam_payload_id(payload: &dyn Any) -> Option<u32> {
    // A member that hands its own object back as an argument is running with
    // this payload borrowed; it has no id to offer from here, and the member
    // reports the argument it cannot use.
    payload
        .downcast_ref::<RefCell<LayerInst>>()?
        .try_borrow()
        .ok()?
        .scene_id()
}

// ---------------------------------------------------------------------------
// The class's own instance index
// ---------------------------------------------------------------------------

/// Scene id → the runtime instance that owns it.
///
/// The object registry hands a scene id back to the script object that wraps
/// it, but only as a dispatch value, which cannot reach a payload. The class
/// keeps its own weak index so a member can release the state of a layer
/// whose scene record is already gone.
#[derive(Default)]
pub(crate) struct LayerIndex {
    /// The payload-bearing object behind each scene id, held weakly.
    instances: crate::collections::Map<u32, Weak<dyn NativeObject>>,
}

impl LayerIndex {
    /// The scene id of a live payload-bearing layer instance.
    pub(crate) fn id_for_instance(&self, instance: &dyn NativeObject) -> Option<u32> {
        let key = instance.dispatch().object_id()?;
        self.instances.iter().find_map(|(&id, weak)| {
            let candidate = weak.upgrade()?;
            (candidate.dispatch().object_id() == Some(key)).then_some(id)
        })
    }
}

/// A retained script object as a member result.
pub(super) fn detached_variant(
    host: &Tjs2Engine,
    value: DetachedValue,
) -> Result<Variant, ObjectError> {
    let handle = CHandle::new(Rc::new(host.share()), value)?;
    Ok(Variant::Object(Closure::bound(Rc::new(handle))))
}

/// A detached duplicate of a retained script object as a member result.
fn duplicated_variant(host: &Tjs2Engine, value: &DetachedValue) -> Result<Variant, ObjectError> {
    let duplicate = host
        .duplicate_retained(value.raw_id())
        .map_err(engine_error)?;
    detached_variant(host, duplicate)
}

/// The script object a value names, with TJS `null` answering `None`.
fn object_of(value: &Variant) -> Option<&Rc<dyn Dispatch>> {
    match value {
        Variant::Object(closure) => closure.object(),
        _ => None,
    }
}

/// A registered script object of `kind` as a member result (`void` when it
/// has none).
pub(super) fn object_variant(
    ctx: &CompatCtx,
    host: &Tjs2Engine,
    kind: ObjectKind,
    id: u32,
) -> Result<Variant, ObjectError> {
    match duplicate_object(ctx, host, kind, id) {
        Some(object) => detached_variant(host, object),
        None => Ok(Variant::Void),
    }
}

/// The retained script object an options argument names, when it is one.
pub(super) fn option_object(
    host: &Tjs2Engine,
    value: Option<&Variant>,
) -> Result<Option<DetachedValue>, String> {
    let Some(object) = value.and_then(object_of) else {
        return Ok(None);
    };
    match host.retain_object(Rc::clone(object)) {
        Ok(RetainedValue::Object(retained)) => Ok(Some(retained)),
        Ok(RetainedValue::Value(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The scene id a script argument names as an instance of one of `classes`.
///
/// A number is the scene id itself, TJS `null` names nothing, and an object
/// resolves through the instance index of its class. Anything else answers
/// `message`, the failure the member reports.
///
/// A Rust-held object carries its own identity, so the class's index answers it
/// directly. Only a value the engine owns is retained and looked up by its
/// retained id; the retained form of a Rust object has no identity of its own,
/// so the anchor cannot answer for it.
pub(super) fn object_argument_id(
    host: &Tjs2Engine,
    value: &Variant,
    classes: &[&str],
    message: &str,
) -> Result<Option<u32>, ObjectError> {
    match value {
        Variant::Void => Ok(None),
        Variant::Integer(id) => Ok(u32::try_from(*id).ok()),
        Variant::Real(id) => Ok(u32::try_from(*id as i64).ok()),
        Variant::Object(_) => {
            let Some(object) = object_of(value) else {
                return Ok(None);
            };
            if let Some(resolved) = crate::binding::resolve(host.raw()) {
                let ctx = resolved.ctx();
                match super::common::seam_dispatch_id(&ctx, host, object, classes) {
                    Ok(Some(id)) => return Ok(Some(id)),
                    // not an instance of these classes: the retained lookup
                    // below answers for a value the engine owns
                    Ok(None) => {}
                    Err(error) => return Err(engine_error(error)),
                }
            }
            let retained = host
                .retain_object(Rc::clone(object))
                .map_err(engine_error)?;
            let RetainedValue::Object(retained) = retained else {
                return Err(engine_error(message));
            };
            super::common::native_instance_id(host, retained.raw_id(), classes)
                .map_err(engine_error)?
                .map(Some)
                .ok_or_else(|| engine_error(message))
        }
        Variant::String(_) | Variant::Octet(_) => Err(engine_error(message)),
    }
}

/// Register the script object that wraps a layer under its scene id.
fn register_layer_object(
    ctx: &CompatCtx,
    id: u32,
    instance: &Rc<dyn NativeObject>,
    receiver: &Rc<dyn Dispatch>,
) {
    let services = crate::native_util::services(ctx);
    services
        .visual_state()
        .objects
        .layers
        .insert(id, ObjectHandle::runtime(receiver));
    services
        .layer_index()
        .instances
        .insert(id, Rc::downgrade(instance));
}

/// Release the script object of a layer from the object registry.
fn unregister_layer_object(ctx: &CompatCtx, id: u32) {
    let services = crate::native_util::services(ctx);
    services.visual_state().objects.layers.remove(&id);
    services.layer_index().instances.remove(&id);
}

/// The window pointer position, preferring an active touch contact.
///
/// L2 updates the pointer only from `PointerMoved`; touch events land in the
/// contact map. To honour the reference's "last pointer/touch position" the
/// lowest active contact id wins when any contact exists, otherwise the
/// pointer is used.
fn pointer_or_touch(input: &InputState) -> (f32, f32) {
    if input.touch_point_count() > 0 {
        let mut ids: Vec<u64> = input.touch_contacts().map(|c| c.point.id).collect();
        ids.sort_unstable();
        if let Some(id) = ids.first().copied()
            && let Some(point) = input.touch_point(id)
        {
            return point.pos;
        }
    }
    input.pointer()
}

/// Build a TJS array of retained Layer objects (used by `Layer.children`).
fn layer_array(host: &Tjs2Engine, ctx: &CompatCtx, ids: &[u32]) -> Result<DetachedValue, String> {
    let array = construct::array(host)?;
    for (index, id) in ids.iter().enumerate() {
        let Some(object) = duplicate_object(ctx, host, ObjectKind::Layer, *id) else {
            continue;
        };
        host.set_member(
            array.raw_id(),
            &index.to_string(),
            &TjsValue::Retained(object.raw_id().as_ptr() as u64),
        )?;
        std::mem::forget(object);
    }
    Ok(array)
}

// ---------------------------------------------------------------------------
// Instance lifecycle
// ---------------------------------------------------------------------------

/// Make a layer instance whose payload owns a detached scene record.
///
/// A layer is created with its default rect and main image; only the
/// window/parent join is deferred to the constructor. A script subclass
/// touches members from its class prelude or before `super.Layer(...)`, so the
/// scene record must exist from creation, detached until the join. A fresh
/// layer carries the alpha type, which is the blend the scene record starts
/// with.
fn make_instance(class: &Rc<NativeClass>, engine: *mut c_void) -> Rc<NativeInstance<LayerInst>> {
    let mut inst = LayerInst {
        type_value: blend::LT_ALPHA,
        ..Default::default()
    };
    if let Ok((_resolved, ctx)) = bound(engine)
        && let Ok(scene) = scene_mut(&ctx)
    {
        let id = scene.add_detached_layer();
        if let Some(layer) = scene.layer_mut(id) {
            layer.rect = Rect::new(0, 0, 32, 32);
        }
        if scene.ensure_layer_image(id, 32, 32) {
            inst.id = Some(id);
        } else {
            scene.remove_layer(id);
        }
    }
    let cleanup: DropHook<LayerInst> = Rc::new(move |payload| release_layer(engine, payload));
    NativeInstance::with_drop(class, "Layer", inst, Some(cleanup))
}

/// Release everything a layer's payload owns.
///
/// The released flag makes the release idempotent; the id stays in the payload
/// so an invalidated layer still resolves as a Layer argument.
fn release_layer(engine: *mut c_void, inst: &mut LayerInst) {
    if inst.released {
        return;
    }
    let Some(id) = inst.id else {
        return;
    };
    inst.released = true;
    inst.action_owner = None;
    // The layer can no longer hand out its cached `Font` object, so release
    // it now rather than when the script object drops.
    drop(inst.font_object.borrow_mut().take());
    let Ok((_resolved, ctx)) = bound(engine) else {
        return;
    };
    unregister_layer_object(&ctx, id);
    // `Shutdown` flips before any detach or blur, so the blur the teardown
    // triggers sees an inert layer: the search origin has lost the layer and
    // can only clear the focus, and an invalidated focus holder fires no
    // `onBlur`.
    if let Ok(scene) = scene_mut(&ctx)
        && let Some(layer) = scene.layer_mut(id)
    {
        layer.shutdown = true;
    }
    blur_tree(&ctx, id);
    if let Ok(scene) = scene_mut(&ctx) {
        // The layer is parted from its parent and every direct child is
        // severed with a plain detach: a child keeps its native layer, its
        // script object and its validity until that child is released on its
        // own. `Scene::invalidate_layer` performs exactly that detach: it
        // removes this layer's record and leaves the children's records alive.
        //
        // The children are therefore **not** invalidated here. Doing so would
        // kill script objects that must stay usable, and a child the script
        // still uses would answer "The object is already invalidated" instead
        // of working.
        scene.invalidate_layer(id);
    }
    // The plugin families keep their per-layer state keyed by layer id; it is
    // freed with the layer object.
    crate::natives::plugins::layer_ex::forget_layer(&ctx, id);
    release_orphaned_layer_state(&ctx);
}

/// Release the cached state of layers whose scene record is already gone.
///
/// Their `LayerInst` font cell would otherwise keep a retained `Font`
/// forever; the script object itself is released by its own lifetime.
fn release_orphaned_layer_state(ctx: &CompatCtx) {
    let Some(scene) = scene_ref(ctx).ok() else {
        return;
    };
    let services = crate::native_util::services(ctx);
    let candidates: Vec<(u32, Rc<dyn NativeObject>)> = services
        .layer_index()
        .instances
        .iter()
        .filter(|(id, _)| scene.layer(**id).is_none())
        .filter_map(|(id, weak)| weak.upgrade().map(|instance| (*id, instance)))
        .collect();
    // The scene record is gone, so drop the entries before touching the
    // payloads; a re-entrant release then sees no stale candidate.
    services
        .layer_index()
        .instances
        .retain(|id, _| scene.layer(*id).is_some());
    services
        .visual_state()
        .objects
        .layers
        .retain(|id, _| scene.layer(*id).is_some());
    for (id, instance) in candidates {
        // A candidate whose payload is missing or not a `LayerInst` has no font
        // object to release, and the scene record above is already gone.
        match payload_cell::<LayerInst>(instance.as_ref()) {
            Ok(cell) => drop(cell.borrow_mut().font_object.borrow_mut().take()),
            // Not a layer payload: there is no font object to release.
            Err(ObjectError::InvalidObject) => continue,
            Err(error) => {
                log::warn!(
                    "compat.layer: release layer {id}: the font payload could not be read: {error}"
                );
            }
        }
        crate::natives::plugins::layer_ex::forget_layer(ctx, id);
        // The script object keeps its remaining members and is released when
        // its own references drop.
    }
}

/// `Layer(window, parent)` — join the layer's scene record to its window and
/// parent.
///
/// `window` may be a `Window` object (or an integer id); `parent` a `Layer`
/// object/id or `void`. A missing window attaches to the scene's first window
/// (the game has one window).
fn construct_layer(
    engine: *mut c_void,
    arguments: &[Variant],
    inst: &mut LayerInst,
) -> Result<(), ObjectError> {
    if inst.attached {
        return Err(engine_error("Layer: this layer is already constructed"));
    }
    let (resolved, ctx) = bound(engine).map_err(engine_error)?;
    let host = resolved.engine();
    // Both arguments are resolved before the scene borrow so a getter cannot
    // re-enter the VM while `&mut Scene` is held.
    let window = match arguments.first() {
        Some(value) if !matches!(value, Variant::Void) => {
            object_argument_id(host, value, &["Window"], "Layer")?
        }
        _ => None,
    };
    let parent = arguments
        .get(1)
        .map(|value| object_argument_id(host, value, &["Layer"], "Layer"))
        .transpose()?
        .flatten();
    let action_owner = match arguments.first() {
        Some(Variant::Object(closure)) if !closure.is_null() => Some(
            host.retain_closure(closure)
                .map_err(|error| engine_error(format!("Layer: {error}")))?,
        ),
        _ => None,
    };
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    let window = match window {
        Some(id) if scene.window(id).is_some() => id,
        _ => match scene.windows.first() {
            Some(window) => window.id,
            None => {
                return Err(engine_error(
                    "Layer: no window in the scene — create a Window first",
                ));
            }
        },
    };
    let id = match inst.id {
        // Creation already allocated the detached scene record; join it to
        // `window`/`parent`.
        Some(id) => {
            scene.attach_layer(id, window, parent);
            id
        }
        // No scene was available at creation time (e.g. before any window);
        // allocate and join now.
        None => {
            let id = scene.add_layer(window, parent);
            if let Some(layer) = scene.layer_mut(id) {
                layer.rect = Rect::new(0, 0, 32, 32);
            }
            if !scene.ensure_layer_image(id, 32, 32) {
                scene.remove_layer(id);
                return Err(engine_error("Layer: could not allocate the default image"));
            }
            inst.id = Some(id);
            id
        }
    };
    // The window's primary layer is the screen root: it carries the opaque
    // type, so its image is copied over the window surface instead of being
    // blended into it, and its neutral colour is opaque white, so the region
    // its image grows into is an opaque backdrop.
    if scene.is_primary_layer(id) {
        if let Some(layer) = scene.layer_mut(id) {
            layer.blend = blend::from_native(blend::LT_OPAQUE).unwrap_or(BlendMode::Replace);
            layer.neutral_color = PRIMARY_NEUTRAL_COLOR;
        }
        inst.type_value = blend::LT_OPAQUE;
    }
    inst.attached = true;
    inst.action_owner = action_owner;
    log::trace!("Layer created: id={id} parent={parent:?}");
    Ok(())
}

/// Join a layer's scene record to the script object that wraps it.
fn bind_layer(
    engine: *mut c_void,
    instance: &Rc<dyn NativeObject>,
    receiver: &Rc<dyn Dispatch>,
    id: u32,
) {
    let Ok((_resolved, ctx)) = bound(engine) else {
        return;
    };
    register_layer_object(&ctx, id, instance, receiver);
}

/// Run the class-named constructor on the receiver and file the layer.
fn construct_and_bind(
    engine: *mut c_void,
    arguments: &[Variant],
    instance: &Rc<dyn NativeObject>,
    receiver: &Rc<dyn Dispatch>,
) -> Result<(), ObjectError> {
    let cell = payload_cell(instance.as_ref())?;
    let mut payload = cell.borrow_mut();
    construct_layer(engine, arguments, &mut payload)?;
    if let Some(id) = payload.id {
        bind_layer(engine, instance, receiver, id);
    }
    Ok(())
}

/// Install the class-named constructor on an instance.
fn install_layer_constructor(
    class: &Rc<NativeClass>,
    receiver: &Rc<dyn Dispatch>,
    engine: *mut c_void,
) -> Result<(), ObjectError> {
    let bound_receiver = Rc::downgrade(receiver);
    class.install_named_constructor(receiver, move |arguments, instance| {
        let receiver = bound_receiver.upgrade().ok_or(ObjectError::InvalidObject)?;
        construct_and_bind(engine, arguments, instance, &receiver)?;
        Ok(Variant::Void)
    })
}

// ---------------------------------------------------------------------------
// The members that cross the object boundary
// ---------------------------------------------------------------------------

/// TJS `AsInteger`: numbers pass through, text is read with the integer
/// grammar, the other kinds are zero.
pub(super) fn variant_integer(value: &Variant) -> i64 {
    match value {
        Variant::Integer(number) => *number,
        Variant::Real(number) => *number as i64,
        Variant::String(text) => crate::natives::tjsnum::tjs_string_to_integer(&text.to_string()),
        Variant::Void | Variant::Octet(_) | Variant::Object(_) => 0,
    }
}

/// The text a string argument carries: text as it is, a number as its
/// printed form, the other kinds empty.
pub(super) fn variant_text(value: &Variant) -> String {
    match value {
        Variant::String(text) => text.to_string(),
        Variant::Integer(number) => number.to_string(),
        Variant::Real(number) => number.to_string(),
        Variant::Void | Variant::Octet(_) | Variant::Object(_) => String::new(),
    }
}

/// TJS `AsReal`: numbers pass through, text is read with the number grammar,
/// the other kinds are zero.
pub(super) fn variant_real(value: &Variant) -> f64 {
    match value {
        Variant::Integer(number) => *number as f64,
        Variant::Real(number) => *number,
        Variant::String(text) => crate::natives::system::tjs_string_to_real(&text.to_string()),
        Variant::Void | Variant::Octet(_) | Variant::Object(_) => 0.0,
    }
}

/// TJS `operator bool`.
pub(super) fn variant_truthy(value: &Variant) -> bool {
    match value {
        Variant::Integer(number) => *number != 0,
        Variant::Real(number) => *number != 0.0,
        Variant::String(text) => {
            crate::natives::tjsnum::tjs_string_to_integer(&text.to_string()) != 0
        }
        Variant::Void => false,
        Variant::Octet(_) => true,
        Variant::Object(closure) => !closure.is_null(),
    }
}

/// The scene id an instance payload holds, or the failure its members report.
pub(super) fn layer_id(inst: &LayerInst, member: &str) -> Result<u32, ObjectError> {
    inst.id
        .ok_or_else(|| engine_error(format!("Layer.{member}: this layer is not constructed")))
}

/// `Layer.assignImages(srcLayer)` — copy the source layer's images into this
/// layer. The argument is resolved only through the Layer instance index, so
/// a non-object, `null`, or a non-Layer object is refused; a missing argument
/// is a parameter-count failure. A released Layer is still a Layer for the
/// lookup — its payload keeps the id until it drops — and contributes no
/// images, so the destination's images are deallocated.
fn assign_images_member(engine: *mut c_void) -> MemberFn {
    native_seam::refused_instance::<LayerInst>(move |payload, arguments, _objthis| {
        let Some(value) = arguments.first() else {
            return Err(engine_error("Layer.assignImages requires 1 argument"));
        };
        if !matches!(value, Variant::Object(closure) if !closure.is_null()) {
            return Err(engine_error("Layer.assignImages: not a Layer object"));
        }
        let (resolved, ctx) = bound(engine).map_err(engine_error)?;
        let source = object_argument_id(
            resolved.engine(),
            value,
            &["Layer"],
            "Layer.assignImages: not a Layer object",
        )?
        .ok_or_else(|| engine_error("Layer.assignImages: not a Layer object"))?;
        let id = layer_id(payload, "assignImages")?;
        let scene = scene_mut(&ctx).map_err(engine_error)?;
        assign_images(scene, id, source).map_err(engine_error)?;
        Ok(Variant::Void)
    })
}

/// `Layer.copyFromBitmapToMainImage(bitmap)` — copy the source pixels into
/// the layer's MainImage (allocating/resizing it to match) and adjust the
/// layer rectangle and image offsets to the assigned image; the clip resets
/// and `ImageModified` is set. A `null` argument skips the copy.
fn copy_from_bitmap_member(engine: *mut c_void) -> MemberFn {
    native_seam::refused_instance::<LayerInst>(move |payload, arguments, _objthis| {
        let Some(value) = arguments.first() else {
            return Err(engine_error(
                "Layer.copyFromBitmapToMainImage requires a Bitmap argument",
            ));
        };
        if matches!(value, Variant::Object(closure) if closure.is_null()) {
            return Ok(Variant::Void);
        }
        if !matches!(value, Variant::Object(_)) {
            return Err(engine_error(
                "Layer.copyFromBitmapToMainImage: not a Bitmap",
            ));
        }
        let (resolved, ctx) = bound(engine).map_err(engine_error)?;
        let Some(bitmap_id) = object_argument_id(
            resolved.engine(),
            value,
            &["Bitmap"],
            "Layer.copyFromBitmapToMainImage: not a Bitmap",
        )?
        else {
            return Ok(Variant::Void);
        };
        let id = layer_id(payload, "copyFromBitmapToMainImage")?;
        let scene = scene_mut(&ctx).map_err(engine_error)?;
        let (width, height, rgba) =
            resolved_bitmap_pixels(scene, bitmap_id, "Layer.copyFromBitmapToMainImage")
                .map_err(engine_error)?;
        if !scene.set_layer_image_size(id, width, height) {
            return Err(engine_error(
                "Layer.copyFromBitmapToMainImage: could not resize the layer image",
            ));
        }
        let Some(layer_bitmap) = scene.layer(id).and_then(|l| l.bitmap) else {
            return Err(engine_error(
                "Layer.copyFromBitmapToMainImage: the layer has no main image",
            ));
        };
        // The copy replaces the layer's image: a decode the layer still
        // carries is cancelled, so the copied pixels are not overwritten by
        // the stale image.
        if !scene.replace_bitmap_image(layer_bitmap, width, height, rgba) {
            return Err(engine_error(
                "Layer.copyFromBitmapToMainImage: the layer image could not be replaced",
            ));
        }
        if !scene.internal_set_image_size(id, width, height) {
            return Err(engine_error(
                "Layer.copyFromBitmapToMainImage: could not size the layer image",
            ));
        }
        Ok(Variant::Void)
    })
}

/// `Layer.getLayerAt(x, y [, excludeSelf [, getDisabled]])` — the frontmost
/// layer at the point, as a Layer object (or `null`).
///
/// The hit test delivers `onHitTest` synchronously, and a handler may call
/// native members on this same layer. The member therefore resolves its scene
/// id without holding the payload borrow across the hit test.
fn get_layer_at_member(engine: *mut c_void) -> MemberFn {
    native_seam::hidden_member(move |class, arguments, objthis| {
        if arguments.len() < 2 {
            return Err(engine_error("Layer.getLayerAt requires 2 arguments"));
        }
        let x = variant_integer(&arguments[0]) as i32;
        let y = variant_integer(&arguments[1]) as i32;
        let exclude_self = arguments.get(2).is_some_and(variant_truthy);
        let get_disabled = arguments.get(3).is_some_and(variant_truthy);
        let (resolved, ctx) = bound(engine).map_err(engine_error)?;
        let instance = objthis
            .and_then(|objthis| class.instance_for_lookup(Some(objthis)))
            .ok_or_else(|| {
                engine_error(
                    "native instance method called on an object that is not an instance of this native class",
                )
            })?;
        let cell = payload_cell::<LayerInst>(instance.as_ref())?;
        let id = match cell.try_borrow() {
            Ok(inst) => layer_id(&inst, "getLayerAt")?,
            Err(_) => {
                let services = crate::native_util::services(&ctx);
                services
                    .layer_index()
                    .id_for_instance(instance.as_ref())
                    .ok_or_else(|| {
                        engine_error("Layer.getLayerAt: this layer is not constructed")
                    })?
            }
        };
        // The hit test reads a layer's main image: an image whose decode has
        // not landed yet is waited for first.
        let window = scene_ref(&ctx)
            .map_err(engine_error)?
            .layer(id)
            .map(|layer| layer.window);
        if let Some(window) = window {
            let scene = scene_mut(&ctx).map_err(engine_error)?;
            crate::event::resolve_layer_images(scene, window);
        }
        let hit = crate::event::hit_test(&ctx, id, x, y, exclude_self, get_disabled);
        let object = hit
            .and_then(|layer| duplicate_object(&ctx, resolved.engine(), ObjectKind::Layer, layer));
        match object {
            Some(object) => detached_variant(resolved.engine(), object),
            None => Ok(Variant::Object(Closure::null())),
        }
    })
}

/// `layer.font` — the layer's `Font` object (created lazily and cached).
fn font_member(engine: *mut c_void) -> MemberFn {
    native_seam::property::<LayerInst>(
        move |payload: &LayerInst| {
            let (resolved, ctx) = bound(engine).map_err(engine_error)?;
            let host = resolved.engine();
            // A layer hands out its `Font` only once the native constructor
            // joined it to the scene.
            if !payload.attached {
                return Err(engine_error("Layer.font: this layer is not constructed"));
            }
            let id = layer_id(payload, "font")?;
            if let Some(cached) = payload.font_object.borrow().as_ref() {
                return duplicated_variant(host, cached);
            }
            let font_id = {
                let scene = scene_mut(&ctx).map_err(engine_error)?;
                if scene.layer(id).is_none() {
                    return Err(engine_error("Layer: layer no longer exists"));
                }
                match scene.layer(id).and_then(|layer| layer.font_id) {
                    Some(font) if scene.font(font).is_some() => font,
                    _ => {
                        let font = scene.add_font(
                            DEFAULT_FONT_FACE.to_string(),
                            DEFAULT_FONT_HEIGHT,
                            argb_to_rgba(DEFAULT_FONT_COLOR),
                        );
                        if let Some(layer) = scene.layer_mut(id) {
                            layer.font_id = Some(font);
                        }
                        font
                    }
                }
            };
            let (answer, wrapper) = super::font::create_bound_font(host, &ctx, font_id)?;
            *payload.font_object.borrow_mut() = Some(wrapper);
            Ok(answer)
        },
        None::<fn(&mut LayerInst, &Variant) -> Result<Variant, ObjectError>>,
        class_only,
    )
}

/// `layer.window` — the owning window object.
fn window_member(engine: *mut c_void) -> MemberFn {
    native_seam::property::<LayerInst>(
        move |payload: &LayerInst| {
            let (resolved, ctx) = bound(engine).map_err(engine_error)?;
            let id = payload
                .id
                .ok_or_else(|| engine_error("Layer: this layer is not constructed"))?;
            let window = scene_ref(&ctx)
                .map_err(engine_error)?
                .layer(id)
                .ok_or_else(|| engine_error("Layer: layer no longer exists"))?
                .window;
            match duplicate_object(&ctx, resolved.engine(), ObjectKind::Window, window) {
                Some(object) => detached_variant(resolved.engine(), object),
                None => Ok(Variant::Void),
            }
        },
        None::<fn(&mut LayerInst, &Variant) -> Result<Variant, ObjectError>>,
        class_only,
    )
}

/// `layer.parent` — the parent layer object, or `null`.
///
/// The write re-parents the layer: a self-parent and a move under another
/// focus domain are refused before any detach or blur; a detach blurs the
/// subtree it takes away.
fn parent_member(engine: *mut c_void) -> MemberFn {
    native_seam::property::<LayerInst>(
        move |payload: &LayerInst| {
            let (resolved, ctx) = bound(engine).map_err(engine_error)?;
            let id = payload
                .id
                .ok_or_else(|| engine_error("Layer: this layer is not constructed"))?;
            let parent = scene_ref(&ctx)
                .map_err(engine_error)?
                .layer(id)
                .ok_or_else(|| engine_error("Layer: layer no longer exists"))?
                .parent;
            let object = parent.and_then(|layer| {
                duplicate_object(&ctx, resolved.engine(), ObjectKind::Layer, layer)
            });
            match object {
                Some(object) => detached_variant(resolved.engine(), object),
                None => Ok(Variant::Object(Closure::null())),
            }
        },
        Some(move |payload: &mut LayerInst, value: &Variant| {
            let (resolved, ctx) = bound(engine).map_err(engine_error)?;
            let parent = match value {
                Variant::Void => None,
                _ => object_argument_id(
                    resolved.engine(),
                    value,
                    &["Layer"],
                    "Layer.parent: expected a native Layer object",
                )?,
            };
            let id = layer_id(payload, "parent")?;
            let old_parent = scene_ref(&ctx)
                .map_err(engine_error)?
                .layer(id)
                .and_then(|layer| layer.parent);
            // A parentless layer owns its own manager, so "different
            // manager" is "different focus domain".
            if parent == Some(id) {
                return Err(engine_error("Layer.parent: Cannot set parent self"));
            }
            if let Some(parent) = parent {
                let scene = scene_ref(&ctx).map_err(engine_error)?;
                let same_domain = scene
                    .layer(id)
                    .zip(scene.layer(parent))
                    .is_some_and(|(layer, target)| layer.domain == target.domain);
                if !same_domain {
                    return Err(engine_error(
                        "Layer.parent: Cannot move to under Other primary layer",
                    ));
                }
            }
            // The layer is parted while it is still attached to its old
            // parent, and only then re-attached; parting blurs the subtree it
            // takes away, so the blur sees the pre-move tree.
            if old_parent.is_some() {
                blur_tree(&ctx, id);
            }
            let scene = scene_mut(&ctx).map_err(engine_error)?;
            reparent_layer(scene, id, parent);
            Ok(Variant::Void)
        }),
        class_only,
    )
}

/// `layer.nextFocusable` / `layer.prevFocusable`.
fn neighbor_member(engine: *mut c_void, pick: fn(&Scene, u32) -> Option<u32>) -> MemberFn {
    native_seam::property::<LayerInst>(
        move |payload: &LayerInst| {
            let (resolved, ctx) = bound(engine).map_err(engine_error)?;
            let id = layer_id(payload, "nextFocusable")?;
            let neighbor = {
                let scene = scene_ref(&ctx).map_err(engine_error)?;
                scene
                    .layer(id)
                    .ok_or_else(|| engine_error("Layer: layer no longer exists"))?;
                pick(scene, id)
            };
            let object = neighbor.and_then(|layer| {
                duplicate_object(&ctx, resolved.engine(), ObjectKind::Layer, layer)
            });
            match object {
                Some(object) => detached_variant(resolved.engine(), object),
                None => Ok(Variant::Void),
            }
        },
        None::<fn(&mut LayerInst, &Variant) -> Result<Variant, ObjectError>>,
        class_only,
    )
}

/// `layer.children` — an array of the direct child Layer objects.
fn children_member(engine: *mut c_void) -> MemberFn {
    native_seam::property::<LayerInst>(
        move |payload: &LayerInst| {
            let (resolved, ctx) = bound(engine).map_err(engine_error)?;
            let id = layer_id(payload, "children")?;
            let children = scene_ref(&ctx).map_err(engine_error)?.ordered_children(id);
            let array = layer_array(resolved.engine(), &ctx, &children).map_err(engine_error)?;
            detached_variant(resolved.engine(), array)
        },
        None::<fn(&mut LayerInst, &Variant) -> Result<Variant, ObjectError>>,
        class_only,
    )
}

/// `Layer.setPos(left, top [, width, height])`.
fn layer_set_pos(
    engine: *mut c_void,
    inst: &mut LayerInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.len() < 2 {
        return Err(engine_error("Layer.setPos requires 2 arguments"));
    }
    let x = crate::native_util::variant_i64(&arguments[0]) as i32;
    let y = crate::native_util::variant_i64(&arguments[1]) as i32;
    let size = if arguments.len() == 4
        && !matches!(arguments[2], Variant::Void)
        && !matches!(arguments[3], Variant::Void)
    {
        Some((
            crate::native_util::variant_i64(&arguments[2]) as i32,
            crate::native_util::variant_i64(&arguments[3]) as i32,
        ))
    } else {
        None
    };
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let Some(id) = inst.id else {
        return Err(engine_error("Layer.setPos: this layer is not constructed"));
    };
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    if let Some((width, height)) = size
        && (width < 0 || height < 0)
    {
        return Err(engine_error("Layer.setPos: Invalid argument"));
    }
    let Some((current_x, current_y)) = scene.layer(id).map(|layer| (layer.rect.x, layer.rect.y))
    else {
        return Err(engine_error("Layer.setPos: this layer is not constructed"));
    };
    if (current_x != x || current_y != y) && scene.is_primary_layer(id) && (x != 0 || y != 0) {
        return Err(engine_error("Layer.setPos: Cannot move primary layer"));
    }
    if scene.set_layer_offset(id, x, y).is_none() {
        return Err(engine_error("Layer.setPos: this layer is not constructed"));
    }
    if let Some((w, h)) = size {
        let (w, h) = (w as u32, h as u32);
        if scene.update_layer(id, |layer| {
            if layer.rect.w == w && layer.rect.h == h {
                return false;
            }
            layer.rect.w = w;
            layer.rect.h = h;
            true
        }) == Some(true)
        {
            scene.layer_size_changed(id);
        }
    }
    Ok(Variant::Void)
}

/// `Layer.setSize(width, height)`.
fn layer_set_size(
    engine: *mut c_void,
    inst: &mut LayerInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.len() < 2 {
        return Err(engine_error("Layer.setSize requires 2 arguments"));
    }
    let width = crate::native_util::variant_i64(&arguments[0]).max(0) as u32;
    let height = crate::native_util::variant_i64(&arguments[1]).max(0) as u32;
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let Some(id) = inst.id else {
        return Err(engine_error("Layer.setSize: this layer is not constructed"));
    };
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    if scene.update_layer(id, |layer| {
        if layer.rect.w == width && layer.rect.h == height {
            return false;
        }
        layer.rect.w = width;
        layer.rect.h = height;
        true
    }) == Some(true)
    {
        scene.layer_size_changed(id);
    }
    Ok(Variant::Void)
}

/// `Layer.setSizeToImageSize()` — size the layer to its MainImage.
fn layer_set_size_to_image_size(
    engine: *mut c_void,
    inst: &mut LayerInst,
    _arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let Some(id) = inst.id else {
        return Err(engine_error(
            "Layer.setSizeToImageSize: this layer is not constructed",
        ));
    };
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    let Some((width, height)) = scene
        .layer(id)
        .and_then(|l| l.bitmap)
        .and_then(|bitmap| scene.bitmap(bitmap))
        .map(|b| (b.width, b.height))
    else {
        return Err(engine_error(
            "Layer.setSizeToImageSize: Not drawable layer type",
        ));
    };
    if scene.update_layer(id, |layer| {
        if layer.rect.w == width && layer.rect.h == height {
            return false;
        }
        layer.rect.w = width;
        layer.rect.h = height;
        true
    }) == Some(true)
    {
        scene.layer_size_changed(id);
    }
    Ok(Variant::Void)
}

/// The image-offset guard the `imageLeft`/`imageTop` setters and
/// `setImagePos` share: an offset is allowed only when it is not positive and
/// the image (`image_extent` wide or tall) still covers the layer rectangle
/// (`rect_extent`) after the shift.
fn image_offset_allowed(offset: i32, image_extent: u32, rect_extent: u32) -> bool {
    offset <= 0 && i64::from(image_extent) + i64::from(offset) >= i64::from(rect_extent)
}

/// `Layer.setImagePos(left, top)`.
fn layer_set_image_pos(
    engine: *mut c_void,
    inst: &mut LayerInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.len() < 2 {
        return Err(engine_error("Layer.setImagePos requires 2 arguments"));
    }
    let left = crate::native_util::variant_i64(&arguments[0]) as i32;
    let top = crate::native_util::variant_i64(&arguments[1]) as i32;
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let Some(id) = inst.id else {
        return Err(engine_error(
            "Layer.setImagePos: this layer is not constructed",
        ));
    };
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    let (has_image, image_width, image_height, rect_w, rect_h, current_left, current_top) =
        match scene.layer(id) {
            Some(layer) => (
                layer.bitmap.is_some(),
                layer.image_width,
                layer.image_height,
                layer.rect.w,
                layer.rect.h,
                layer.image_left,
                layer.image_top,
            ),
            None => {
                return Err(engine_error(
                    "Layer.setImagePos: this layer is not constructed",
                ));
            }
        };
    if !has_image {
        return Err(engine_error(
            "Layer.setImagePos: this layer has no main image",
        ));
    }
    if current_left != left || current_top != top {
        if !image_offset_allowed(left, image_width, rect_w)
            || !image_offset_allowed(top, image_height, rect_h)
        {
            return Err(engine_error("Layer.setImagePos: invalid image position"));
        }
        if let Some(layer) = scene.layer_mut(id) {
            layer.image_left = left;
            layer.image_top = top;
        }
    }
    Ok(Variant::Void)
}

/// `Layer.setImageSize(width, height)`.
fn layer_set_image_size(
    engine: *mut c_void,
    inst: &mut LayerInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.len() < 2 {
        return Err(engine_error("Layer.setImageSize requires 2 arguments"));
    }
    let width = crate::native_util::variant_i64(&arguments[0]).max(0) as u32;
    let height = crate::native_util::variant_i64(&arguments[1]).max(0) as u32;
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let Some(id) = inst.id else {
        return Err(engine_error(
            "Layer.setImageSize: this layer is not constructed",
        ));
    };
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    if width == 0 || height == 0 {
        return Err(engine_error(
            "Layer.setImageSize: cannot create an empty layer image",
        ));
    }
    let (has_image, current_width, current_height) = match scene.layer(id) {
        Some(layer) => (
            layer.bitmap.is_some(),
            layer.image_width,
            layer.image_height,
        ),
        None => {
            return Err(engine_error(
                "Layer.setImageSize: this layer is not constructed",
            ));
        }
    };
    if !has_image {
        return Err(engine_error(
            "Layer.setImageSize: this layer has no main image",
        ));
    }
    if width == current_width && height == current_height {
        return Ok(Variant::Void);
    }
    if !scene.internal_set_image_size(id, width, height) {
        return Err(engine_error(
            "Layer.setImageSize: could not resize the layer image",
        ));
    }
    Ok(Variant::Void)
}

/// The pixels of a scene bitmap, with a still-decoding image resolved first.
///
/// A bitmap whose decode is still running holds no pixels until
/// [`Scene::resolve_bitmap`] installs them. `operation` names the caller and
/// the bitmap id goes into the error a bitmap raises when it still holds no
/// pixel buffer after the wait, so no caller clones or indexes an empty
/// image.
pub(super) fn resolved_bitmap_pixels(
    scene: &mut Scene,
    bitmap: u32,
    operation: &'static str,
) -> Result<(u32, u32, Vec<u8>), String> {
    resolved_bitmap_pixels_with_pose(scene, bitmap, operation, true)
}

/// The pixels of a scene bitmap, with or without the pose the layer shows.
///
/// The pose the layer shows lives on the backend. A caller that reads the
/// picture a script sees asks for the pose: the pixels are read back and the
/// pose is composited over the image. A caller that copies the image alone
/// asks for no pose: the image's own pixels are the answer, and the pose is
/// copied on the device by the caller that owns the copy.
pub(super) fn resolved_bitmap_pixels_with_pose(
    scene: &mut Scene,
    bitmap: u32,
    operation: &'static str,
    with_pose: bool,
) -> Result<(u32, u32, Vec<u8>), String> {
    // The decode has not landed yet: wait for it on the mutable scene borrow
    // the caller already holds.
    scene.resolve_bitmap(bitmap);
    let Some(state) = scene.bitmap(bitmap) else {
        return Err(format!("{operation}: the bitmap {bitmap} does not exist"));
    };
    let expected = usize::try_from(state.width)
        .ok()
        .zip(usize::try_from(state.height).ok())
        .and_then(|(width, height)| width.checked_mul(height))
        .and_then(|pixels| pixels.checked_mul(4));
    if expected != Some(state.rgba.len()) {
        return Err(format!(
            "{operation}: the bitmap {bitmap} holds {} pixel bytes instead of its {}x{} image",
            state.rgba.len(),
            state.width,
            state.height
        ));
    }
    let (width, height) = (state.width, state.height);
    // The pose the layer shows lives on the backend, so the pixels are read
    // back when a script asks for them.
    let pixels = if with_pose {
        match scene.read_pixels(bitmap) {
            Ok(Some(pixels)) => pixels,
            Ok(None) => {
                let Some(state) = scene.bitmap(bitmap) else {
                    return Err(format!("{operation}: the bitmap {bitmap} does not exist"));
                };
                state.rgba.clone()
            }
            Err(error) => return Err(format!("{operation}: {error}")),
        }
    } else {
        let Some(state) = scene.bitmap(bitmap) else {
            return Err(format!("{operation}: the bitmap {bitmap} does not exist"));
        };
        state.rgba.clone()
    };
    Ok((width, height, pixels))
}

/// Copy `source`'s MainImage and ProvinceImage into `dest`, following the
/// reference `tTJSNI_BaseLayer::AssignImages` (`LayerIntf.cpp:2394-2432`):
/// a present source image is assigned into ours, an absent one deallocates
/// ours (`DeallocateImage`/`DeallocateProvinceImage`, `:2349-2378`); only the
/// images are copied, so the destination rectangle adjusts to the assigned
/// image size with the clip reset, leaving the destination's own image offsets
/// in place (`InternalSetImageSize`/`ResetClip`, `:2419-2430`); `ImageModified` is
/// set. The reference's trailing `Update(false)` is a plain repaint, which
/// the projection already performs every frame; `pending_paint` is reserved
/// for the `onPaint` dispatch (`CallOnPaint`, set by `UpdateByScript`), so
/// this member must not re-arm it. An assigned image that cannot take its
/// size is an error rather than stale geometry.
fn assign_images(scene: &mut Scene, dest: u32, source: u32) -> Result<(), String> {
    // An invalidated source still resolves as a Layer — its native instance
    // stays registered until the object is destructed — but invalidation has
    // already released its MainImage and ProvinceImage, so it carries no
    // images and the destination's images are deallocated. A missing scene
    // record therefore means an empty source, not a rejected argument.
    // Snapshot the source before touching the destination: the two may share
    // a bitmap id, and the copy must reflect the pre-write source. The source
    // may still be decoding, so the snapshot waits for its pixels.
    // The source's picture is its image with the pose the layer shows over
    // it. The pose lives on the backend, so the copy of the two parts stays
    // in the two spaces they live in: the image is copied here, and the pose
    // is copied on the device. The pose's pixels never reach the host.
    let (src_main, src_pose) = match scene.layer(source).and_then(|layer| layer.bitmap) {
        Some(bitmap) => {
            let pose = scene.has_pose(bitmap);
            let image =
                resolved_bitmap_pixels_with_pose(scene, bitmap, "Layer.assignImages", false)?;
            (Some(image), pose.then_some(bitmap))
        }
        None => (None, None),
    };
    let src_province = scene.layer(source).map(|layer| {
        (
            layer.province.clone(),
            layer.province_width,
            layer.province_height,
        )
    });

    // MainImage (`LayerIntf.cpp:2399-2408`). Reuse the destination's own
    // bitmap, but never overwrite one owned by a script `Bitmap` object
    // (`script_owned`, e.g. a PSD-placed image): the reference's MainImage is
    // layer-private, so adopt a fresh copy instead of corrupting the script's.
    if let Some((width, height, rgba)) = src_main {
        let reusable = scene
            .layer(dest)
            .and_then(|layer| layer.bitmap)
            .filter(|id| scene.bitmap(*id).is_some_and(|bitmap| !bitmap.script_owned));
        match reusable {
            Some(bitmap_id) => {
                // The assigned image replaces the destination's pixels: a
                // decode the destination still carries is cancelled, so the
                // assigned pixels are not overwritten by the stale image.
                if !scene.replace_bitmap_image(bitmap_id, width, height, rgba) {
                    return Err(
                        "Layer.assignImages: the layer image could not be replaced".to_string()
                    );
                }
            }
            None => {
                let bitmap_id = scene.add_bitmap(width, height, rgba);
                if let Some(layer) = scene.layer_mut(dest) {
                    layer.bitmap = Some(bitmap_id);
                }
            }
        }
        // The pose the source shows travels with the image: it is copied into
        // the destination's own pose on the device, so the destination shows
        // the source's picture and the pose's pixels never reach the host.
        if let Some(source_pose) = src_pose {
            let destination = scene.layer(dest).and_then(|layer| layer.bitmap);
            if let Some(destination) = destination {
                scene.request_pose_copy(source_pose, destination);
            }
        }
    } else {
        // `DeallocateImage` (`LayerIntf.cpp:2349-2356`); release the old
        // bitmap like the `hasImage = false` setter, which keeps a shared or
        // script-owned bitmap alive when another holder remains.
        let removed = scene.layer_mut(dest).and_then(|layer| layer.bitmap.take());
        if let Some(bitmap) = removed {
            scene.release_bitmap(bitmap);
        }
    }

    // ProvinceImage (`LayerIntf.cpp:2410-2417`).
    match src_province {
        Some((plane, width, height)) => {
            if let Some(layer) = scene.layer_mut(dest) {
                layer.province = plane;
                layer.province_width = width;
                layer.province_height = height;
            }
        }
        None => scene.deallocate_province_image(dest),
    }

    // `InternalSetImageSize` + `ImageModified` + `ResetClip`
    // (`LayerIntf.cpp:2419-2430`). The assigned image is the destination's
    // MainImage, which is absent when the source had none; the rectangle
    // adjusts to it and the destination keeps its own image offsets.
    let assigned = scene
        .layer(dest)
        .and_then(|layer| layer.bitmap)
        .and_then(|id| scene.bitmap(id))
        .map(|bitmap| (bitmap.width, bitmap.height));
    match assigned {
        Some((width, height)) => {
            if !scene.internal_set_image_size(dest, width, height) {
                return Err("Layer.assignImages: the layer image could not be sized".to_string());
            }
        }
        None => {
            if let Some(layer) = scene.layer_mut(dest) {
                layer.image_modified = true;
            }
        }
    }
    Ok(())
}

/// `Layer.independMainImage()` — give the layer a private copy of its
/// MainImage.
fn layer_independ_main_image(
    engine: *mut c_void,
    inst: &mut LayerInst,
    _arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let Some(id) = inst.id else {
        return Err(engine_error(
            "Layer.independMainImage: this layer is not constructed",
        ));
    };
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    let Some(bitmap_id) = scene.layer(id).and_then(|l| l.bitmap) else {
        return Ok(Variant::Void);
    };
    let (width, height, rgba) = resolved_bitmap_pixels(scene, bitmap_id, "Layer.independMainImage")
        .map_err(engine_error)?;
    let replaced = scene.layer_mut(id).and_then(|layer| layer.bitmap.take());
    let new_bitmap = scene.add_bitmap(width, height, rgba);
    if let Some(layer) = scene.layer_mut(id) {
        layer.bitmap = Some(new_bitmap);
        layer.image_width = width;
        layer.image_height = height;
        layer.image_modified = true;
    }
    if let Some(replaced) = replaced {
        scene.release_bitmap(replaced);
    }
    Ok(Variant::Void)
}

/// `Layer.bringToFront()`.
fn layer_bring_to_front(
    engine: *mut c_void,
    inst: &mut LayerInst,
    _arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let Some(id) = inst.id else {
        return Err(engine_error(
            "Layer.bringToFront: this layer is not constructed",
        ));
    };
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    scene.layer_move_to_front(id);
    Ok(Variant::Void)
}

/// `Layer.focus([direction])` — give the layer keyboard focus.
///
/// The optional argument is the focus direction: the reference native reads
/// `param[0]->operator bool()`, defaulting to `true`
/// (`reference/cpp/core/visual/LayerIntf.cpp:9726-9742`).
fn layer_focus(
    engine: *mut c_void,
    inst: &mut LayerInst,
    arguments: &[Variant],
    receiver: Option<&dyn Dispatch>,
) -> Result<Variant, ObjectError> {
    let direction = arguments
        .first()
        .is_none_or(crate::native_util::variant_bool);
    let Some(id) = inst.id else {
        return Err(engine_error("Layer.focus: this layer is not constructed"));
    };
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    if let Some(receiver) = receiver {
        receiver.defer(Box::new(move || {
            focus_layer(&ctx, id, direction);
            Ok(Variant::Void)
        }))?;
    } else {
        focus_layer(&ctx, id, direction);
    }
    Ok(Variant::Void)
}

/// `Layer.update()` — request the layer's `onPaint` and a repaint.
fn layer_update(
    engine: *mut c_void,
    inst: &mut LayerInst,
    _arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let Some(id) = inst.id else {
        return Err(engine_error("Layer.update: this layer is not constructed"));
    };
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    scene.set_layer_pending_paint(id, true);
    Ok(Variant::Void)
}

/// Fire `onPaint` for every layer whose `pending_paint` flag is set — the
/// per-draw `tTJSNI_BaseLayer::BeforeCompletion` step
/// (`reference/cpp/core/visual/LayerIntf.cpp:6401-6402`): the flag is cleared
/// and the event is posted to the layer object, so a script override runs.
///
/// This is what makes `AffineLayer` render: its `onPaint` copies the hidden
/// inner `_image` layer onto the visible outer layer and syncs the outer
/// size (`system/affinelayer.tjs:_image`/`super.assignImages(_image)`), and
/// nothing else composites it. The frame body calls this before the draw, so
/// a layer whose `update()` (or `setSize*`/`loadImages`, which call it) armed
/// the flag gets its composed bitmap rendered in the same frame.
///
/// The clear happens **before** the call, like the reference, so a re-entrant
/// `update()` from inside `onPaint` persists to the next frame's dispatch.
///
/// # Errors
///
/// Returns the failure of one `onPaint` handler as a message; the other
/// layers still receive their event.
pub fn paint_poll(ctx: &CompatCtx) -> Result<(), String> {
    let ids: Vec<u32> = scene_ref(ctx)?
        .layers
        .iter()
        .filter(|layer| layer.pending_paint)
        .map(|layer| layer.id)
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    // SAFETY: the caller resolved `ctx` from the installed binding.
    let host = unsafe { ctx.engine() };
    for id in ids {
        scene_mut(ctx)?.set_layer_pending_paint(id, false);
        let Some(target) = duplicate_object(ctx, host, ObjectKind::Layer, id) else {
            continue;
        };
        if let Err(error) = host.call_member(target.raw_id(), "onPaint", &[]) {
            log::warn!("Layer {id}: onPaint handler failed: {error}");
        }
    }
    Ok(())
}

/// `Layer.setClip(left, top, width, height)`.
///
/// A call with no arguments resets the clip rectangle to the whole
/// MainImage; otherwise the four edges are required (reference `setClip`,
/// `reference/cpp/core/visual/LayerIntf.cpp:8635-8658`).
fn layer_set_clip(
    engine: *mut c_void,
    inst: &mut LayerInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if !arguments.is_empty() && arguments.len() < 4 {
        return Err(engine_error("Layer.setClip requires 4 arguments"));
    }
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let Some(id) = inst.id else {
        return Err(engine_error("Layer.setClip: this layer is not constructed"));
    };
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    let result = if arguments.is_empty() {
        reset_clip(scene, id)
    } else {
        let left = crate::native_util::variant_i64(&arguments[0]) as i32;
        let top = crate::native_util::variant_i64(&arguments[1]) as i32;
        let width = crate::native_util::variant_i64(&arguments[2]) as i32;
        let height = crate::native_util::variant_i64(&arguments[3]) as i32;
        set_clip_rect(
            scene,
            id,
            i64::from(left),
            i64::from(top),
            i64::from(width),
            i64::from(height),
        )
    };
    result.map_err(|error| engine_error(format!("Layer.setClip: {error}")))?;
    Ok(Variant::Void)
}

/// `Layer.getProvincePixel(x, y)`.
fn layer_get_province_pixel(
    engine: *mut c_void,
    inst: &mut LayerInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.len() < 2 {
        return Err(engine_error("Layer.getProvincePixel requires 2 arguments"));
    }
    let x = crate::native_util::variant_i64(&arguments[0]) as i32;
    let y = crate::native_util::variant_i64(&arguments[1]) as i32;
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let Some(id) = inst.id else {
        return Err(engine_error(
            "Layer.getProvincePixel: this layer is not constructed",
        ));
    };
    let scene = scene_ref(&ctx).map_err(engine_error)?;
    Ok(Variant::Integer(i64::from(scene.province_pixel(id, x, y))))
}

/// `Layer.setProvincePixel(x, y, n)`.
fn layer_set_province_pixel(
    engine: *mut c_void,
    inst: &mut LayerInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.len() < 3 {
        return Err(engine_error("Layer.setProvincePixel requires 3 arguments"));
    }
    let x = crate::native_util::variant_i64(&arguments[0]) as i32;
    let y = crate::native_util::variant_i64(&arguments[1]) as i32;
    let n = crate::native_util::variant_i64(&arguments[2]) as i32;
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let Some(id) = inst.id else {
        return Err(engine_error(
            "Layer.setProvincePixel: this layer is not constructed",
        ));
    };
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    scene.set_province_pixel(id, x, y, n);
    Ok(Variant::Void)
}

/// `Layer.fillRect(left, top, width, height, color)`.
fn layer_fill_rect(
    engine: *mut c_void,
    inst: &mut LayerInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    if arguments.len() < 5 {
        return Err(engine_error("Layer.fillRect requires 5 arguments"));
    }
    let x = crate::native_util::variant_i64(&arguments[0]) as i32;
    let y = crate::native_util::variant_i64(&arguments[1]) as i32;
    let w = crate::native_util::variant_i64(&arguments[2]) as i32;
    let h = crate::native_util::variant_i64(&arguments[3]) as i32;
    let script_color = crate::native_util::variant_i64(&arguments[4]);
    let color = argb_to_rgba(script_color);
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let Some(id) = inst.id else {
        return Err(engine_error(
            "Layer.fillRect: this layer is not constructed",
        ));
    };
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    let clip = util::layer_clip(scene, id);
    let Some(dest) = crate::engine_api::layer_ops::intersect_rect(
        (x, y, x.saturating_add(w), y.saturating_add(h)),
        clip,
    ) else {
        return Ok(Variant::Void);
    };
    if scene.layer(id).and_then(|layer| layer.bitmap).is_none() {
        return Err(engine_error("Layer.fillRect: this layer has no main image"));
    }
    let face = pixels::draw_face(scene, id);
    if face == pixels::DF_PROVINCE {
        pixels::fill_province_region(scene, id, dest, color[2]);
        return Ok(Variant::Void);
    }
    let hold_alpha = scene.layer(id).is_some_and(|layer| layer.hold_alpha);
    let bitmap_id = util::main_bitmap(scene, id, "fillRect").map_err(engine_error)?;
    let Some(bitmap) = scene.bitmap_mut(bitmap_id) else {
        return Err(engine_error(
            "Layer.fillRect: the layer image no longer exists",
        ));
    };
    let width = (dest.2 - dest.0) as u32;
    let height = (dest.3 - dest.1) as u32;
    let modified = match face {
        pixels::DF_ALPHA | pixels::DF_ADD_ALPHA => {
            crate::engine_api::raster::fill_rect_replace(
                bitmap, dest.0, dest.1, width, height, color,
            );
            true
        }
        pixels::DF_OPAQUE if !hold_alpha => {
            crate::engine_api::raster::fill_rect_replace(
                bitmap, dest.0, dest.1, width, height, color,
            );
            true
        }
        pixels::DF_OPAQUE => {
            let rgb = actual_color_bytes(script_color);
            crate::engine_api::layer_ops::fill_color_hold_alpha(
                bitmap,
                dest,
                [rgb[0], rgb[1], rgb[2], 0],
                255,
            );
            true
        }
        pixels::DF_MASK => {
            crate::engine_api::layer_ops::fill_mask(bitmap, dest, color[2]);
            true
        }
        _ => false,
    };
    if modified {
        pixels::mark_image_modified(scene, id);
    }
    Ok(Variant::Void)
}

// --- Layer property helpers ------------------------------------------------

/// Read a layer through the bound scene.
fn with_layer_read<R>(
    engine: *mut c_void,
    inst: &LayerInst,
    f: impl FnOnce(&LayerState) -> R,
) -> Result<R, ObjectError> {
    let id = inst
        .id
        .ok_or_else(|| engine_error("Layer: this layer is not constructed"))?;
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let scene = scene_ref(&ctx).map_err(engine_error)?;
    scene
        .layer(id)
        .map(f)
        .ok_or_else(|| engine_error("Layer: layer no longer exists"))
}

/// Mutate a layer through the bound scene. `f` returns true when it changed
/// the layer; an unchanged write marks no subtree cache stale and bumps no
/// revision, so a setter that receives the stored value is free.
fn with_layer_write(
    engine: *mut c_void,
    inst: &LayerInst,
    value: &Variant,
    f: impl FnOnce(&mut LayerState, &Variant) -> bool,
) -> Result<(), ObjectError> {
    let id = inst
        .id
        .ok_or_else(|| engine_error("Layer: this layer is not constructed"))?;
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    match scene.update_layer(id, |layer| f(layer, value)) {
        Some(_) => Ok(()),
        None => Err(engine_error("Layer: layer no longer exists")),
    }
}

/// [`with_layer_write`], then [`blur_tree`] on the layer when the write
/// changed it and the flag now reads off — the reference
/// `SetVisible(false)` / `SetEnabled(false)` / `SetFocusable(false)` each
/// blur the focused subtree the change made unusable
/// (`reference/cpp/core/visual/LayerIntf.cpp:1183-1206`, `:3801-3832`,
/// `:3683-3696`).
fn with_layer_write_blur(
    engine: *mut c_void,
    inst: &LayerInst,
    value: &Variant,
    f: impl FnOnce(&mut LayerState, &Variant) -> bool,
    off: impl FnOnce(&LayerState) -> bool,
    receiver: Option<&dyn Dispatch>,
) -> Result<(), ObjectError> {
    let id = inst
        .id
        .ok_or_else(|| engine_error("Layer: this layer is not constructed"))?;
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let changed = {
        let scene = scene_mut(&ctx).map_err(engine_error)?;
        let changed = match scene.update_layer(id, |layer| f(layer, value)) {
            Some(changed) => changed,
            None => return Err(engine_error("Layer: layer no longer exists")),
        };
        changed && scene.layer(id).is_some_and(off)
    };
    if !changed {
        return Ok(());
    }
    if let Some(receiver) = receiver {
        receiver.defer(Box::new(move || {
            let Ok((_resolved, ctx)) = bound(engine) else {
                return Ok(Variant::Void);
            };
            blur_tree(&ctx, id);
            Ok(Variant::Void)
        }))?;
    } else {
        blur_tree(&ctx, id);
    }
    Ok(())
}

/// Mutate the layer through the bound scene with the whole scene handed to
/// the setter: a property write that must refuse before it stores (the
/// position setters) or run scene-level follow-up after it (the size
/// setters) needs the scene the value lives in, not just the layer. The
/// setter owns change detection — it decides whether the write invalidates
/// and whether its follow-up runs.
fn with_layer_scene(
    engine: *mut c_void,
    inst: &LayerInst,
    value: &Variant,
    f: impl FnOnce(&mut Scene, u32, &Variant) -> Result<(), String>,
) -> Result<(), ObjectError> {
    let id = inst
        .id
        .ok_or_else(|| engine_error("Layer: this layer is not constructed"))?;
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    f(scene, id, value).map_err(engine_error)
}

/// The clip rectangle the `clip*` getters report: the stored clip, or the
/// whole image while no clip has been stored.
fn effective_clip(layer: &LayerState) -> Rect {
    layer
        .clip
        .unwrap_or_else(|| Rect::new(0, 0, layer.image_width, layer.image_height))
}

/// The clip a `clip*` property setter writes its own edge into — the same
/// read the getters do, so the stored value the script last read is the
/// value the next write intersects from.
fn current_clip(scene: &Scene, id: u32) -> Result<Rect, String> {
    scene
        .layer(id)
        .map(effective_clip)
        .ok_or_else(|| "Layer: layer no longer exists".to_string())
}

/// Store `left`/`top`/`width`/`height` intersected with the layer's
/// MainImage — the rectangle both the `setClip` method and the `clip*`
/// property setters store. Without an image nothing is stored and
/// `Not drawable layer type` is returned. The near edges clamp at zero, the
/// far edges at the image bounds measured from the unclamped near edge, and
/// a far edge never precedes its near edge. `left`/`top` arrive bounded by
/// `tjs_int`; `width`/`height` only reach the stored rectangle through the
/// image bounds.
fn set_clip_rect(
    scene: &mut Scene,
    id: u32,
    left: i64,
    top: i64,
    width: i64,
    height: i64,
) -> Result<(), String> {
    let Some((image_w, image_h)) = scene
        .layer(id)
        .and_then(|layer| layer.bitmap)
        .and_then(|bitmap| scene.bitmap(bitmap))
        .map(|bitmap| (i64::from(bitmap.width), i64::from(bitmap.height)))
    else {
        return Err("Not drawable layer type".to_string());
    };
    let left_clamped = left.max(0);
    let top_clamped = top.max(0);
    let right = (width + left).min(image_w).max(left_clamped);
    let bottom = (height + top).min(image_h).max(top_clamped);
    let Some(layer) = scene.layer_mut(id) else {
        return Err("layer no longer exists".to_string());
    };
    layer.clip = Some(Rect::new(
        left_clamped as i32,
        top_clamped as i32,
        (right - left_clamped) as u32,
        (bottom - top_clamped) as u32,
    ));
    Ok(())
}

/// Reset the clip rectangle to the whole MainImage — the no-argument
/// `setClip()` (reference `ResetClip`, `LayerIntf.cpp:4032-4039`). Without an
/// image nothing is stored and `Not drawable layer type` is returned.
fn reset_clip(scene: &mut Scene, id: u32) -> Result<(), String> {
    if scene
        .layer(id)
        .and_then(|layer| layer.bitmap)
        .and_then(|bitmap| scene.bitmap(bitmap))
        .is_none()
    {
        return Err("Not drawable layer type".to_string());
    }
    let Some(layer) = scene.layer_mut(id) else {
        return Err("layer no longer exists".to_string());
    };
    layer.clip = None;
    Ok(())
}

/// Define a read-only `Layer` integer property (getter only, no setter).
macro_rules! layer_int_get {
    ($get:ident, $getter:expr) => {
        fn $get(engine: *mut c_void, inst: &LayerInst) -> Result<Variant, ObjectError> {
            with_layer_read(engine, inst, $getter).map(Variant::Integer)
        }
    };
}

/// Define a read/write layer property over an `i64`/bool field.
macro_rules! layer_int_prop {
    ($get:ident, $set:ident, $getter:expr, $setter:expr) => {
        layer_int_get!($get, $getter);
        fn $set(
            engine: *mut c_void,
            inst: &mut LayerInst,
            value: &Variant,
        ) -> Result<Variant, ObjectError> {
            with_layer_write(engine, inst, value, $setter)?;
            Ok(Variant::Void)
        }
    };
}

/// Define a boolean layer property whose setter blurs the focused subtree
/// when the flag turns off; the citations live on
/// [`with_layer_write_blur`].
macro_rules! layer_blur_off_prop {
    ($get:ident, $set:ident, $getter:expr, $setter:expr, $off:expr) => {
        layer_int_get!($get, $getter);
        fn $set(
            engine: *mut c_void,
            inst: &mut LayerInst,
            value: &Variant,
            receiver: Option<&dyn Dispatch>,
        ) -> Result<Variant, ObjectError> {
            with_layer_write_blur(engine, inst, value, $setter, $off, receiver)?;
            Ok(Variant::Void)
        }
    };
}

/// Define a read/write layer property whose setter needs the whole scene:
/// it can raise before it stores and run scene-level follow-up after it.
/// The setter receives the scene, the layer id and the script value, and
/// returns the error to raise, if any.
macro_rules! layer_int_prop_scene {
    ($get:ident, $set:ident, $getter:expr, $setter:expr) => {
        layer_int_get!($get, $getter);
        fn $set(
            engine: *mut c_void,
            inst: &mut LayerInst,
            value: &Variant,
        ) -> Result<Variant, ObjectError> {
            with_layer_scene(engine, inst, value, $setter)?;
            Ok(Variant::Void)
        }
    };
}

/// Define a layer property setter whose writes are validated by the whole
/// scene; the getter is written separately when it must raise. See
/// [`with_layer_scene`].
macro_rules! layer_scene_set {
    ($set:ident, $setter:expr) => {
        fn $set(
            engine: *mut c_void,
            inst: &mut LayerInst,
            value: &Variant,
        ) -> Result<Variant, ObjectError> {
            with_layer_scene(engine, inst, value, $setter)?;
            Ok(Variant::Void)
        }
    };
}

layer_blur_off_prop!(
    layer_visible_get,
    layer_visible_set,
    |l: &LayerState| i64::from(l.visible),
    |l: &mut LayerState, v: &Variant| {
        let visible = crate::native_util::variant_bool(v);
        log::trace!("Layer {} .visible -> {visible}", l.id);
        if l.visible == visible {
            return false;
        }
        l.visible = visible;
        true
    },
    |l: &LayerState| !l.visible
);
/// The `Layer.type` property: the type number the script wrote.
///
/// The number is the layer's own, so a value that names no type reads back as
/// it was written; the layer keeps the blend it had. A named type carries the
/// blend the engine resolves into the draw face and the operation mode.
fn layer_type_get(engine: *mut c_void, inst: &LayerInst) -> Result<Variant, ObjectError> {
    let (_resolved, ctx) =
        bound(engine).map_err(|_| engine_error("Layer: compat context is not bound"))?;
    let scene = scene_ref(&ctx).map_err(|_| engine_error("Layer: compat context is not bound"))?;
    let Some(layer) = inst.id.and_then(|id| scene.layer(id)) else {
        return Err(engine_error("Layer: this layer is not constructed"));
    };
    let stored = inst.type_value;
    let number = match blend::from_native(stored) {
        None => stored,
        Some(blend) if blend == layer.blend => stored,
        Some(_) => blend::to_native(layer.blend),
    };
    Ok(Variant::Integer(number))
}

/// The `Layer.type` setter: the number is stored on the layer, the type
/// gives the layer its blend and its neutral colour, and the container types
/// take the layer's image away while every other type gives it one.
fn layer_type_set(
    engine: *mut c_void,
    inst: &mut LayerInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let number = crate::native_util::variant_i64(value);
    let id = inst
        .id
        .ok_or_else(|| engine_error("Layer: this layer is not constructed"))?;
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    if inst.type_value == number {
        return Ok(Variant::Void);
    }
    let Some(facts) = blend::type_facts(number) else {
        inst.type_value = number;
        return Ok(Variant::Void);
    };
    match scene.update_layer(id, |layer| {
        if layer.blend == facts.blend && layer.neutral_color == facts.neutral_color {
            return false;
        }
        layer.blend = facts.blend;
        layer.neutral_color = facts.neutral_color;
        true
    }) {
        Some(_) => {}
        None => return Err(engine_error("Layer: layer no longer exists")),
    }
    let held = if facts.carries_image {
        scene.allocate_layer_image(id)
    } else {
        scene.deallocate_layer_image(id)
    };
    if !held && facts.carries_image {
        return Err(engine_error("Layer: could not give the layer its image"));
    }
    inst.type_value = number;
    Ok(Variant::Void)
}
layer_int_prop_scene!(
    layer_left_get,
    layer_left_set,
    |l: &LayerState| i64::from(l.rect.x),
    |scene: &mut Scene, id: u32, v: &Variant| {
        let left = crate::native_util::variant_i64(v) as i32;
        let (current_left, current_top) = scene
            .layer(id)
            .map(|layer| (layer.rect.x, layer.rect.y))
            .ok_or_else(|| "Layer: layer no longer exists".to_string())?;
        // A primary layer refuses a real move to a nonzero left; writing
        // the value the layer already holds stores nothing and raises
        // nothing.
        if current_left != left && scene.is_primary_layer(id) && left != 0 {
            return Err("Layer: Cannot move primary layer".to_string());
        }
        match scene.set_layer_offset(id, left, current_top) {
            Some(_) => Ok(()),
            None => Err("Layer: layer no longer exists".to_string()),
        }
    }
);
layer_int_prop_scene!(
    layer_top_get,
    layer_top_set,
    |l: &LayerState| i64::from(l.rect.y),
    |scene: &mut Scene, id: u32, v: &Variant| {
        let top = crate::native_util::variant_i64(v) as i32;
        let (current_left, current_top) = scene
            .layer(id)
            .map(|layer| (layer.rect.x, layer.rect.y))
            .ok_or_else(|| "Layer: layer no longer exists".to_string())?;
        // A primary layer refuses a real move to a nonzero top; writing
        // the value the layer already holds stores nothing and raises
        // nothing.
        if current_top != top && scene.is_primary_layer(id) && top != 0 {
            return Err("Layer: Cannot move primary layer".to_string());
        }
        match scene.set_layer_offset(id, current_left, top) {
            Some(_) => Ok(()),
            None => Err("Layer: layer no longer exists".to_string()),
        }
    }
);
layer_int_prop_scene!(
    layer_width_get,
    layer_width_set,
    |l: &LayerState| i64::from(l.rect.w),
    |scene: &mut Scene, id: u32, v: &Variant| {
        let width = crate::native_util::variant_i64(v).max(0) as u32;
        match scene.update_layer(id, |layer| {
            if layer.rect.w == width {
                return false;
            }
            layer.rect.w = width;
            true
        }) {
            Some(true) => {
                // A changed extent grows the MainImage when it no longer
                // covers the rectangle and shifts the image offset so the
                // image still covers it; an imageless layer runs nothing.
                scene.layer_size_changed(id);
                Ok(())
            }
            Some(false) => Ok(()),
            None => Err("Layer: layer no longer exists".to_string()),
        }
    }
);
layer_int_prop_scene!(
    layer_height_get,
    layer_height_set,
    |l: &LayerState| i64::from(l.rect.h),
    |scene: &mut Scene, id: u32, v: &Variant| {
        let height = crate::native_util::variant_i64(v).max(0) as u32;
        match scene.update_layer(id, |layer| {
            if layer.rect.h == height {
                return false;
            }
            layer.rect.h = height;
            true
        }) {
            Some(true) => {
                // A changed extent grows the MainImage when it no longer
                // covers the rectangle and shifts the image offset so the
                // image still covers it; an imageless layer runs nothing.
                scene.layer_size_changed(id);
                Ok(())
            }
            Some(false) => Ok(()),
            None => Err("Layer: layer no longer exists".to_string()),
        }
    }
);
/// Read a layer property that needs its parent/sibling context.
fn with_layer_scene_read<R>(
    engine: *mut c_void,
    inst: &LayerInst,
    f: impl FnOnce(&Scene, u32) -> R,
) -> Result<R, ObjectError> {
    let id = inst
        .id
        .ok_or_else(|| engine_error("Layer: this layer is not constructed"))?;
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let scene = scene_ref(&ctx).map_err(engine_error)?;
    if scene.layer(id).is_none() {
        return Err(engine_error("Layer: layer no longer exists"));
    }
    Ok(f(scene, id))
}

/// `Layer.absolute` getter: the stored absolute index while the parent is in
/// absolute mode, otherwise the sibling position.
fn layer_absolute_get(engine: *mut c_void, inst: &LayerInst) -> Result<Variant, ObjectError> {
    with_layer_scene_read(engine, inst, |scene, id| {
        i64::from(scene.absolute_order_index(id).unwrap_or(0))
    })
    .map(Variant::Integer)
}

// `Layer.absolute` setter: a parent is required, the parent enters absolute
// order mode, the sibling list is reordered, and the requested index is
// stored.
layer_scene_set!(layer_absolute_set, |scene, id, value| {
    scene.set_absolute_order_index(id, crate::native_util::variant_i64(value) as i32)
});

/// `Layer.order` getter: the sibling position.
fn layer_order_get(engine: *mut c_void, inst: &LayerInst) -> Result<Variant, ObjectError> {
    with_layer_scene_read(engine, inst, |scene, id| {
        i64::from(scene.order_index(id).unwrap_or(0))
    })
    .map(Variant::Integer)
}

// `Layer.order` setter: a parent is required, the parent leaves absolute
// order mode, the index is clamped to the sibling range and the layer is
// moved there.
layer_scene_set!(layer_order_set, |scene, id, value| {
    scene.set_order_index(id, crate::native_util::variant_i64(value) as i32)
});
layer_int_prop!(
    layer_hit_threshold_get,
    layer_hit_threshold_set,
    |l: &LayerState| i64::from(l.hit_threshold),
    |l: &mut LayerState, v: &Variant| {
        l.hit_threshold = crate::native_util::variant_i64(v) as i32;
        true
    }
);
layer_int_prop!(
    layer_hit_type_get,
    layer_hit_type_set,
    |l: &LayerState| i64::from(l.hit_type),
    |l: &mut LayerState, v: &Variant| {
        l.hit_type = crate::native_util::variant_i64(v) as i32;
        true
    }
);
layer_int_prop!(
    layer_cursor_get,
    layer_cursor_set,
    |l: &LayerState| i64::from(l.cursor),
    |l: &mut LayerState, v: &Variant| {
        l.cursor = crate::native_util::variant_i64(v) as i32;
        true
    }
);
layer_int_prop!(
    layer_face_get,
    layer_face_set,
    |l: &LayerState| i64::from(l.face),
    |l: &mut LayerState, v: &Variant| {
        l.face = crate::native_util::variant_i64(v) as i32;
        true
    }
);
layer_int_prop!(
    layer_hold_alpha_get,
    layer_hold_alpha_set,
    |l: &LayerState| i64::from(l.hold_alpha),
    |l: &mut LayerState, v: &Variant| {
        l.hold_alpha = crate::native_util::variant_bool(v);
        true
    }
);

/// `Layer.imageLeft` — the stored image offset. An imageless layer is not
/// drawable and raises instead.
fn layer_image_left_get(engine: *mut c_void, inst: &LayerInst) -> Result<Variant, ObjectError> {
    layer_image_value_get(engine, inst, "Layer.imageLeft", |layer| {
        i64::from(layer.image_left)
    })
}
layer_scene_set!(
    layer_image_left_set,
    |scene: &mut Scene, id: u32, v: &Variant| {
        let left = crate::native_util::variant_i64(v) as i32;
        store_image_offset(
            scene,
            id,
            left,
            "Layer.imageLeft",
            |layer| {
                (
                    layer.bitmap.is_some(),
                    layer.image_left,
                    layer.image_width,
                    layer.rect.w,
                )
            },
            |layer, value| layer.image_left = value,
        )
    }
);

/// `Layer.imageTop`; the vertical counterpart of [`layer_image_left_get`].
fn layer_image_top_get(engine: *mut c_void, inst: &LayerInst) -> Result<Variant, ObjectError> {
    layer_image_value_get(engine, inst, "Layer.imageTop", |layer| {
        i64::from(layer.image_top)
    })
}
layer_scene_set!(
    layer_image_top_set,
    |scene: &mut Scene, id: u32, v: &Variant| {
        let top = crate::native_util::variant_i64(v) as i32;
        store_image_offset(
            scene,
            id,
            top,
            "Layer.imageTop",
            |layer| {
                (
                    layer.bitmap.is_some(),
                    layer.image_top,
                    layer.image_height,
                    layer.rect.h,
                )
            },
            |layer, value| layer.image_top = value,
        )
    }
);

/// Store one image offset under the image-offset guard: an imageless layer is
/// not drawable, a positive offset or one that would leave the image short of
/// the layer rectangle is an invalid image position, and an unchanged offset
/// stores nothing. `read` yields the layer's (has image, current offset, image
/// extent, rectangle extent) for the axis, `write` stores the new offset.
fn store_image_offset(
    scene: &mut Scene,
    id: u32,
    offset: i32,
    member: &str,
    read: impl FnOnce(&LayerState) -> (bool, i32, u32, u32),
    write: impl FnOnce(&mut LayerState, i32),
) -> Result<(), String> {
    let Some((has_image, current, image_extent, rect_extent)) = scene.layer(id).map(read) else {
        return Err("Layer: layer no longer exists".to_string());
    };
    if !has_image {
        return Err(format!("{member}: Not drawable layer type"));
    }
    if current == offset {
        return Ok(());
    }
    if !image_offset_allowed(offset, image_extent, rect_extent) {
        return Err(format!("{member}: invalid image position"));
    }
    if let Some(layer) = scene.layer_mut(id) {
        write(layer, offset);
    }
    Ok(())
}

/// Read one main-image value for a `Layer` getter. An imageless layer is not
/// drawable and raises instead; the width, the height and both image offsets
/// behave that way.
fn layer_image_value_get(
    engine: *mut c_void,
    inst: &LayerInst,
    name: &str,
    value: impl FnOnce(&LayerState) -> i64,
) -> Result<Variant, ObjectError> {
    with_layer_read(engine, inst, |layer| {
        if layer.bitmap.is_none() {
            Err(engine_error(format!("{name}: Not drawable layer type")))
        } else {
            Ok(Variant::Integer(value(layer)))
        }
    })?
}

fn layer_image_width_get(engine: *mut c_void, inst: &LayerInst) -> Result<Variant, ObjectError> {
    layer_image_value_get(engine, inst, "Layer.imageWidth", |layer| {
        i64::from(layer.image_width)
    })
}

fn layer_image_height_get(engine: *mut c_void, inst: &LayerInst) -> Result<Variant, ObjectError> {
    layer_image_value_get(engine, inst, "Layer.imageHeight", |layer| {
        i64::from(layer.image_height)
    })
}

/// `Layer.imageWidth = width` — the reference `SetImageWidth`
/// (`LayerIntf.cpp:2565-2585`): raise on an imageless layer, treat an
/// unchanged width as a no-op, shrink the layer rect and clamp the image
/// offset, then resize the MainImage to the new width keeping its height.
fn layer_image_width_set(
    engine: *mut c_void,
    inst: &mut LayerInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    with_layer_scene(engine, inst, value, |scene, id, v| {
        let width = crate::native_util::variant_i64(v) as u32;
        let Some((has_image, image_width)) = scene
            .layer(id)
            .map(|layer| (layer.bitmap.is_some(), layer.image_width))
        else {
            return Err("Layer: layer no longer exists".to_string());
        };
        if !has_image {
            return Err("Layer.imageWidth: Not drawable layer type".to_string());
        }
        if width == image_width {
            return Ok(());
        }
        let mut rect_changed = false;
        if let Some(layer) = scene.layer_mut(id)
            && (width as i32) < layer.rect.w as i32
        {
            layer.image_left = 0;
            layer.rect.w = width;
            rect_changed = true;
        }
        if rect_changed {
            scene.layer_size_changed(id);
        }
        let Some(rect_w) = scene.layer(id).map(|layer| layer.rect.w) else {
            return Err("Layer: layer no longer exists".to_string());
        };
        if let Some(layer) = scene.layer_mut(id)
            && (width.wrapping_add(layer.image_left as u32) as i32) < rect_w as i32
        {
            layer.image_left = rect_w.wrapping_sub(width) as i32;
        }
        let Some(image_height) = scene.layer(id).map(|layer| layer.image_height) else {
            return Err("Layer: layer no longer exists".to_string());
        };
        if width == 0 {
            return Err("Layer.imageWidth: Cannot create empty layer image".to_string());
        }
        if !scene.set_layer_image_size(id, width, image_height) {
            return Err("Layer.imageWidth: could not resize the layer image".to_string());
        }
        Ok(())
    })?;
    Ok(Variant::Void)
}

/// `Layer.imageHeight = height` — the reference `SetImageHeight`
/// (`LayerIntf.cpp:2594-2614`): raise on an imageless layer, treat an
/// unchanged height as a no-op, shrink the layer rect and clamp the image
/// offset, then resize the MainImage to the new height keeping its width.
fn layer_image_height_set(
    engine: *mut c_void,
    inst: &mut LayerInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    with_layer_scene(engine, inst, value, |scene, id, v| {
        let height = crate::native_util::variant_i64(v) as u32;
        let Some((has_image, image_height)) = scene
            .layer(id)
            .map(|layer| (layer.bitmap.is_some(), layer.image_height))
        else {
            return Err("Layer: layer no longer exists".to_string());
        };
        if !has_image {
            return Err("Layer.imageHeight: Not drawable layer type".to_string());
        }
        if height == image_height {
            return Ok(());
        }
        let mut rect_changed = false;
        if let Some(layer) = scene.layer_mut(id)
            && (height as i32) < layer.rect.h as i32
        {
            layer.image_top = 0;
            layer.rect.h = height;
            rect_changed = true;
        }
        if rect_changed {
            scene.layer_size_changed(id);
        }
        let Some(rect_h) = scene.layer(id).map(|layer| layer.rect.h) else {
            return Err("Layer: layer no longer exists".to_string());
        };
        if let Some(layer) = scene.layer_mut(id)
            && (height.wrapping_add(layer.image_top as u32) as i32) < rect_h as i32
        {
            layer.image_top = rect_h.wrapping_sub(height) as i32;
        }
        let Some(image_width) = scene.layer(id).map(|layer| layer.image_width) else {
            return Err("Layer: layer no longer exists".to_string());
        };
        if height == 0 {
            return Err("Layer.imageHeight: Cannot create empty layer image".to_string());
        }
        if !scene.set_layer_image_size(id, image_width, height) {
            return Err("Layer.imageHeight: could not resize the layer image".to_string());
        }
        Ok(())
    })?;
    Ok(Variant::Void)
}
layer_blur_off_prop!(
    layer_focusable_get,
    layer_focusable_set,
    |l: &LayerState| i64::from(l.focusable),
    |l: &mut LayerState, v: &Variant| {
        let focusable = crate::native_util::variant_bool(v);
        if l.focusable == focusable {
            return false;
        }
        l.focusable = focusable;
        true
    },
    |l: &LayerState| !l.focusable
);
layer_int_prop!(
    layer_join_focus_chain_get,
    layer_join_focus_chain_set,
    |l: &LayerState| i64::from(l.join_focus_chain),
    |l: &mut LayerState, v: &Variant| {
        l.join_focus_chain = crate::native_util::variant_bool(v);
        true
    }
);
layer_blur_off_prop!(
    layer_enabled_get,
    layer_enabled_set,
    |l: &LayerState| i64::from(l.enabled),
    |l: &mut LayerState, v: &Variant| {
        let enabled = crate::native_util::variant_bool(v);
        if l.enabled == enabled {
            return false;
        }
        l.enabled = enabled;
        true
    },
    |l: &LayerState| !l.enabled
);
layer_int_prop_scene!(
    layer_cached_get,
    layer_cached_set,
    |l: &LayerState| i64::from(l.cached),
    |scene: &mut Scene, id: u32, v: &Variant| {
        let cached = crate::native_util::variant_bool(v);
        let current = scene
            .layer(id)
            .map(|layer| layer.cached)
            .ok_or_else(|| "Layer: layer no longer exists".to_string())?;
        if current == cached {
            return Ok(());
        }
        if let Some(layer) = scene.layer_mut(id) {
            layer.cached = cached;
        }
        // A cache consumer is registered while the flag is on and released
        // when it goes off; the last release frees the rendered cache.
        if cached {
            scene.inc_cache_enabled_count(id);
        } else {
            scene.dec_cache_enabled_count(id);
        }
        Ok(())
    }
);
layer_int_prop!(
    layer_image_modified_get,
    layer_image_modified_set,
    |l: &LayerState| i64::from(l.image_modified),
    |l: &mut LayerState, v: &Variant| {
        l.image_modified = crate::native_util::variant_bool(v);
        true
    }
);
layer_int_prop!(
    layer_attention_left_get,
    layer_attention_left_set,
    |l: &LayerState| i64::from(l.attention_left),
    |l: &mut LayerState, v: &Variant| {
        l.attention_left = crate::native_util::variant_i64(v) as i32;
        true
    }
);
layer_int_prop!(
    layer_attention_top_get,
    layer_attention_top_set,
    |l: &LayerState| i64::from(l.attention_top),
    |l: &mut LayerState, v: &Variant| {
        l.attention_top = crate::native_util::variant_i64(v) as i32;
        true
    }
);
layer_int_prop!(
    layer_use_attention_get,
    layer_use_attention_set,
    |l: &LayerState| i64::from(l.use_attention),
    |l: &mut LayerState, v: &Variant| {
        l.use_attention = crate::native_util::variant_bool(v);
        true
    }
);
layer_int_prop!(
    layer_show_parent_hint_get,
    layer_show_parent_hint_set,
    |l: &LayerState| i64::from(l.show_parent_hint),
    |l: &mut LayerState, v: &Variant| {
        l.show_parent_hint = crate::native_util::variant_bool(v);
        true
    }
);
layer_int_prop!(
    layer_ignore_hint_sensing_get,
    layer_ignore_hint_sensing_set,
    |l: &LayerState| i64::from(l.ignore_hint_sensing),
    |l: &mut LayerState, v: &Variant| {
        l.ignore_hint_sensing = crate::native_util::variant_bool(v);
        true
    }
);
layer_int_prop!(
    layer_ime_mode_get,
    layer_ime_mode_set,
    |l: &LayerState| i64::from(l.ime_mode),
    |l: &mut LayerState, v: &Variant| {
        l.ime_mode = crate::native_util::variant_i64(v) as i32;
        true
    }
);
layer_int_prop!(
    layer_neutral_color_get,
    layer_neutral_color_set,
    |l: &LayerState| l.neutral_color,
    |l: &mut LayerState, v: &Variant| {
        l.neutral_color = crate::native_util::variant_i64(v);
        true
    }
);
layer_int_get!(layer_absolute_order_mode_get, |l: &LayerState| i64::from(
    l.absolute_order_mode
));
// `Layer.absoluteOrderMode` setter: enabling the mode seeds each child's
// absolute index from its current sibling position.
layer_scene_set!(layer_absolute_order_mode_set, |scene, id, value| {
    scene.set_absolute_order_mode(id, crate::native_util::variant_bool(value));
    Ok(())
});
layer_int_prop!(
    layer_call_on_paint_get,
    layer_call_on_paint_set,
    |l: &LayerState| i64::from(l.call_on_paint),
    |l: &mut LayerState, v: &Variant| {
        l.call_on_paint = crate::native_util::variant_bool(v);
        true
    }
);
layer_int_prop_scene!(
    layer_clip_left_get,
    layer_clip_left_set,
    |l: &LayerState| i64::from(effective_clip(l).x),
    |scene: &mut Scene, id: u32, v: &Variant| {
        let left = crate::native_util::variant_i64(v) as i32;
        let clip = current_clip(scene, id)?;
        set_clip_rect(
            scene,
            id,
            i64::from(left),
            i64::from(clip.y),
            i64::from(clip.w),
            i64::from(clip.h),
        )
        .map_err(|error| format!("Layer: {error}"))
    }
);
layer_int_prop_scene!(
    layer_clip_top_get,
    layer_clip_top_set,
    |l: &LayerState| i64::from(effective_clip(l).y),
    |scene: &mut Scene, id: u32, v: &Variant| {
        let top = crate::native_util::variant_i64(v) as i32;
        let clip = current_clip(scene, id)?;
        set_clip_rect(
            scene,
            id,
            i64::from(clip.x),
            i64::from(top),
            i64::from(clip.w),
            i64::from(clip.h),
        )
        .map_err(|error| format!("Layer: {error}"))
    }
);
layer_int_prop_scene!(
    layer_clip_width_get,
    layer_clip_width_set,
    |l: &LayerState| i64::from(effective_clip(l).w),
    |scene: &mut Scene, id: u32, v: &Variant| {
        let width = crate::native_util::variant_i64(v) as i32;
        let clip = current_clip(scene, id)?;
        set_clip_rect(
            scene,
            id,
            i64::from(clip.x),
            i64::from(clip.y),
            i64::from(width),
            i64::from(clip.h),
        )
        .map_err(|error| format!("Layer: {error}"))
    }
);
layer_int_prop_scene!(
    layer_clip_height_get,
    layer_clip_height_set,
    |l: &LayerState| i64::from(effective_clip(l).h),
    |scene: &mut Scene, id: u32, v: &Variant| {
        let height = crate::native_util::variant_i64(v) as i32;
        let clip = current_clip(scene, id)?;
        set_clip_rect(
            scene,
            id,
            i64::from(clip.x),
            i64::from(clip.y),
            i64::from(clip.w),
            i64::from(height),
        )
        .map_err(|error| format!("Layer: {error}"))
    }
);

/// The window pointer position in `layer_id`'s coordinate space: subtract
/// each layer's rect offset while walking up the parent chain, matching the
/// reference `GetCursorX`/`GetCursorY`.
fn layer_cursor_axis(
    engine: *mut c_void,
    inst: &LayerInst,
    axis: &str,
    x_axis: bool,
) -> Result<i32, ObjectError> {
    let id = inst
        .id
        .ok_or_else(|| engine_error(format!("Layer.{axis}: this layer is not constructed")))?;
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let scene = scene_ref(&ctx).map_err(engine_error)?;
    let input = input_ref(&ctx).map_err(|error| engine_error(format!("Layer.{axis}: {error}")))?;
    let (px, py) = pointer_or_touch(input);
    let mut value = if x_axis { px } else { py };
    let mut current = scene.layer(id);
    while let Some(layer) = current {
        if layer.parent.is_none() {
            break;
        }
        value -= if x_axis {
            layer.rect.x as f32
        } else {
            layer.rect.y as f32
        };
        current = layer.parent.and_then(|parent| scene.layer(parent));
    }
    Ok(value.round() as i32)
}

/// `Layer.cursorX` — the window pointer X in the layer's coordinate space.
fn layer_cursor_x_get(engine: *mut c_void, inst: &LayerInst) -> Result<Variant, ObjectError> {
    layer_cursor_axis(engine, inst, "cursorX", true).map(|v| Variant::Integer(i64::from(v)))
}

/// `Layer.cursorY` — the window pointer Y in the layer's coordinate space.
fn layer_cursor_y_get(engine: *mut c_void, inst: &LayerInst) -> Result<Variant, ObjectError> {
    layer_cursor_axis(engine, inst, "cursorY", false).map(|v| Variant::Integer(i64::from(v)))
}

/// `layer.cursorX = x` — the reference `SetCursorX` stores `CursorX_Work` for
/// the next `SetCursorY` (`reference/cpp/core/visual/LayerIntf.cpp:3108-3112`).
fn layer_cursor_x_set(
    _engine: *mut c_void,
    inst: &mut LayerInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    inst.cursor_x_work = crate::native_util::variant_i64(value) as i32;
    Ok(Variant::Void)
}

/// `layer.cursorY = y` — the reference `SetCursorY` warps the pointer to the
/// pending `cursorX` and `y`, adding this layer's and every *parented*
/// ancestor's rect offset and stopping before the parentless root
/// (`reference/cpp/core/visual/LayerIntf.cpp:3132-3145`).
fn layer_cursor_y_set(
    engine: *mut c_void,
    inst: &mut LayerInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let y = crate::native_util::variant_i64(value) as i32;
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let Some(id) = inst.id else {
        return Err(engine_error("Layer.cursorY: this layer is not constructed"));
    };
    let x = inst.cursor_x_work;
    let (x, y) = {
        let scene = scene_ref(&ctx).map_err(engine_error)?;
        let mut x = x;
        let mut y = y;
        let mut current = Some(id);
        while let Some(layer_id) = current {
            let Some(layer) = scene.layer(layer_id) else {
                break;
            };
            let Some(parent) = layer.parent else {
                break;
            };
            x = x.wrapping_add(layer.rect.x);
            y = y.wrapping_add(layer.rect.y);
            current = Some(parent);
        }
        (x, y)
    };
    let input =
        util::input_mut(&ctx).map_err(|error| engine_error(format!("Layer.cursorY: {error}")))?;
    input.warp_pointer(x as f32, y as f32);
    Ok(Variant::Void)
}

/// `layer.opacity` (0..255 scale, reference `GetOpacity`/`SetOpacity`).
fn layer_opacity_get(engine: *mut c_void, inst: &LayerInst) -> Result<Variant, ObjectError> {
    with_layer_read(engine, inst, |l| {
        (f64::from(l.opacity) * 255.0).round() as i64
    })
    .map(Variant::Integer)
}

fn layer_opacity_set(
    engine: *mut c_void,
    inst: &mut LayerInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    with_layer_write(engine, inst, value, |l, v| {
        let opacity = (crate::native_util::variant_i64(v) as f64 / 255.0).clamp(0.0, 1.0) as f32;
        if l.opacity == opacity {
            return false;
        }
        l.opacity = opacity;
        true
    })?;
    Ok(Variant::Void)
}

/// `layer.hasImage` — whether the layer has a MainImage.
fn layer_has_image_get(engine: *mut c_void, inst: &LayerInst) -> Result<Variant, ObjectError> {
    with_layer_read(engine, inst, |l| i64::from(l.bitmap.is_some())).map(Variant::Integer)
}

fn layer_has_image_set(
    engine: *mut c_void,
    inst: &mut LayerInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let wanted = crate::native_util::variant_bool(value);
    let Some(id) = inst.id else {
        return Err(engine_error(
            "Layer.hasImage: this layer is not constructed",
        ));
    };
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    if wanted {
        let (w, h) = scene.layer(id).map_or((1, 1), |l| (l.rect.w, l.rect.h));
        if !scene.ensure_layer_image(id, w, h) {
            return Err(engine_error(
                "Layer.hasImage: could not allocate the main image",
            ));
        }
        if let Some(layer) = scene.layer_mut(id) {
            layer.clip = None;
        }
    } else {
        let removed = scene.layer_mut(id).and_then(|layer| layer.bitmap.take());
        if let Some(bitmap) = removed {
            scene.release_bitmap(bitmap);
        }
        scene.deallocate_province_image(id);
        if let Some(layer) = scene.layer_mut(id) {
            layer.image_modified = true;
        }
    }
    Ok(Variant::Void)
}

/// `layer.mainImageBuffer` — the MainImage pixel address (0 when absent).
fn layer_main_image_buffer_get(
    engine: *mut c_void,
    inst: &LayerInst,
) -> Result<Variant, ObjectError> {
    let Some(id) = inst.id else {
        return Ok(Variant::Integer(0));
    };
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    if let Some(bitmap) = scene.layer(id).and_then(|layer| layer.bitmap) {
        scene.resolve_bitmap(bitmap);
    }
    Ok(Variant::Integer(scene.main_image_pixel_buffer(id) as i64))
}

/// `layer.mainImageBufferForWrite` — the MainImage pixel address, marking the
/// image modified.
fn layer_main_image_buffer_for_write_get(
    engine: *mut c_void,
    inst: &LayerInst,
) -> Result<Variant, ObjectError> {
    let Some(id) = inst.id else {
        return Ok(Variant::Integer(0));
    };
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    if let Some(bitmap) = scene.layer(id).and_then(|layer| layer.bitmap) {
        scene.resolve_bitmap(bitmap);
    }
    Ok(Variant::Integer(
        scene.main_image_pixel_buffer_for_write(id) as i64,
    ))
}

/// `layer.mainImageBufferPitch` — the MainImage row pitch in bytes.
fn layer_main_image_buffer_pitch_get(
    engine: *mut c_void,
    inst: &LayerInst,
) -> Result<Variant, ObjectError> {
    let Some(id) = inst.id else {
        return Ok(Variant::Integer(0));
    };
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let scene = scene_ref(&ctx).map_err(engine_error)?;
    Ok(Variant::Integer(i64::from(scene.main_image_pitch(id))))
}

/// `layer.provinceImageBuffer` — the province plane address (0 when absent).
fn layer_province_image_buffer_get(
    engine: *mut c_void,
    inst: &LayerInst,
) -> Result<Variant, ObjectError> {
    let Some(id) = inst.id else {
        return Ok(Variant::Integer(0));
    };
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let scene = scene_ref(&ctx).map_err(engine_error)?;
    Ok(Variant::Integer(
        scene.province_image_pixel_buffer(id) as i64
    ))
}

/// `layer.provinceImageBufferForWrite` — allocate the province plane and
/// return its address.
fn layer_province_image_buffer_for_write_get(
    engine: *mut c_void,
    inst: &LayerInst,
) -> Result<Variant, ObjectError> {
    let Some(id) = inst.id else {
        return Ok(Variant::Integer(0));
    };
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let scene = scene_mut(&ctx).map_err(engine_error)?;
    Ok(Variant::Integer(
        scene.province_image_pixel_buffer_for_write(id) as i64,
    ))
}

/// `layer.provinceImageBufferPitch` — the province plane row pitch.
fn layer_province_image_buffer_pitch_get(
    engine: *mut c_void,
    inst: &LayerInst,
) -> Result<Variant, ObjectError> {
    let Some(id) = inst.id else {
        return Ok(Variant::Integer(0));
    };
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let scene = scene_ref(&ctx).map_err(engine_error)?;
    Ok(Variant::Integer(i64::from(scene.province_image_pitch(id))))
}

/// `layer.nodeVisible` / `nodeEnabled` / `nodeFocusable`.
fn layer_node_visible_get(engine: *mut c_void, inst: &LayerInst) -> Result<Variant, ObjectError> {
    layer_node_flag(engine, inst, Scene::node_visible)
}

fn layer_node_enabled_get(engine: *mut c_void, inst: &LayerInst) -> Result<Variant, ObjectError> {
    layer_node_flag(engine, inst, Scene::node_enabled)
}

fn layer_node_focusable_get(engine: *mut c_void, inst: &LayerInst) -> Result<Variant, ObjectError> {
    layer_node_flag(engine, inst, Scene::node_focusable)
}

fn layer_node_flag(
    engine: *mut c_void,
    inst: &LayerInst,
    f: impl Fn(&Scene, u32) -> bool,
) -> Result<Variant, ObjectError> {
    let Some(id) = inst.id else {
        return Ok(Variant::Integer(0));
    };
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let scene = scene_ref(&ctx).map_err(engine_error)?;
    Ok(Variant::Integer(i64::from(f(scene, id))))
}

/// `layer.focused` — whether the layer holds the focus of its own focus
/// domain.
fn layer_focused_get(engine: *mut c_void, inst: &LayerInst) -> Result<Variant, ObjectError> {
    let Some(id) = inst.id else {
        return Ok(Variant::Integer(0));
    };
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let scene = scene_ref(&ctx).map_err(engine_error)?;
    let focused = scene
        .layer(id)
        .and_then(|layer| scene.focused_in(layer.window, layer.domain))
        == Some(id);
    Ok(Variant::Integer(i64::from(focused)))
}

/// `layer.isPrimary`.
fn layer_is_primary_get(engine: *mut c_void, inst: &LayerInst) -> Result<Variant, ObjectError> {
    let Some(id) = inst.id else {
        return Ok(Variant::Integer(0));
    };
    let (_resolved, ctx) = bound(engine).map_err(engine_error)?;
    let scene = scene_ref(&ctx).map_err(engine_error)?;
    Ok(Variant::Integer(i64::from(scene.is_primary_layer(id))))
}

/// `layer.name`.
fn layer_name_get(engine: *mut c_void, inst: &LayerInst) -> Result<Variant, ObjectError> {
    let name = with_layer_read(engine, inst, |l| l.name.clone())?;
    Ok(Variant::String(tjs::vm::runtime::string::TjsString::from(
        name,
    )))
}

fn layer_name_set(
    engine: *mut c_void,
    inst: &mut LayerInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let text = crate::native_util::variant_string(value);
    with_layer_write(engine, inst, value, |l, _| {
        l.name = text;
        true
    })?;
    Ok(Variant::Void)
}

/// `layer.hint`.
fn layer_hint_get(engine: *mut c_void, inst: &LayerInst) -> Result<Variant, ObjectError> {
    let hint = with_layer_read(engine, inst, |l| l.hint.clone())?;
    Ok(Variant::String(tjs::vm::runtime::string::TjsString::from(
        hint,
    )))
}

fn layer_hint_set(
    engine: *mut c_void,
    inst: &mut LayerInst,
    value: &Variant,
) -> Result<Variant, ObjectError> {
    let text = crate::native_util::variant_string(value);
    with_layer_write(engine, inst, value, |l, _| {
        l.hint = text;
        true
    })?;
    Ok(Variant::Void)
}

fn rust_member(
    engine: *mut c_void,
    body: fn(*mut c_void, &mut LayerInst, &[Variant]) -> Result<Variant, ObjectError>,
) -> MemberFn {
    native_seam::refused_instance::<LayerInst>(
        move |payload: &mut LayerInst, arguments, _objthis| body(engine, payload, arguments),
    )
}

type LayerEventMemberFn = fn(
    *mut c_void,
    &mut LayerInst,
    &[Variant],
    Option<&dyn Dispatch>,
) -> Result<Variant, ObjectError>;

fn event_member(engine: *mut c_void, body: LayerEventMemberFn) -> MemberFn {
    native_seam::refused_instance::<LayerInst>(
        move |payload: &mut LayerInst, arguments, objthis| {
            body(engine, payload, arguments, objthis)
        },
    )
}

/// A read-only `Layer` property entry built from its `native_seam` getter.
macro_rules! layer_read_prop {
    ($engine:expr, $get:expr) => {
        native_seam::property::<LayerInst>(
            move |payload: &LayerInst| $get($engine, payload),
            None::<fn(&mut LayerInst, &Variant) -> Result<Variant, ObjectError>>,
            class_only,
        )
    };
}

/// A writable `Layer` property entry built from its `native_seam` getter and
/// setter.
macro_rules! layer_write_prop {
    ($engine:expr, $get:expr, $set:expr) => {
        native_seam::property::<LayerInst>(
            move |payload: &LayerInst| $get($engine, payload),
            Some(move |payload: &mut LayerInst, value: &Variant| $set($engine, payload, value)),
            class_only,
        )
    };
}

/// A writable property whose setter schedules a focus blur after its payload
/// borrow ends.
macro_rules! layer_write_blur_prop {
    ($engine:expr, $get:expr, $set:expr) => {
        native_seam::property_with_receiver::<LayerInst>(
            move |payload: &LayerInst, _receiver| $get($engine, payload),
            Some(
                move |payload: &mut LayerInst, value: &Variant, receiver: Option<&dyn Dispatch>| {
                    $set($engine, payload, value, receiver)
                },
            ),
            class_only,
        )
    };
}

/// The one class object and member table this class publishes.
fn layer_class(engine: *mut c_void) -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        ("setPos", rust_member(engine, layer_set_pos)),
        ("setSize", rust_member(engine, layer_set_size)),
        (
            "setSizeToImageSize",
            rust_member(engine, layer_set_size_to_image_size),
        ),
        ("setImagePos", rust_member(engine, layer_set_image_pos)),
        ("setImageSize", rust_member(engine, layer_set_image_size)),
        (
            "independMainImage",
            rust_member(engine, layer_independ_main_image),
        ),
        ("bringToFront", rust_member(engine, layer_bring_to_front)),
        (
            "focus",
            native_seam::instance(move |payload: &mut LayerInst, arguments, objthis| {
                layer_focus(engine, payload, arguments, objthis)
            }),
        ),
        ("update", rust_member(engine, layer_update)),
        ("setClip", rust_member(engine, layer_set_clip)),
        (
            "getProvincePixel",
            rust_member(engine, layer_get_province_pixel),
        ),
        (
            "setProvincePixel",
            rust_member(engine, layer_set_province_pixel),
        ),
        ("fillRect", rust_member(engine, layer_fill_rect)),
        (
            "visible",
            layer_write_blur_prop!(engine, layer_visible_get, layer_visible_set),
        ),
        (
            "opacity",
            layer_write_prop!(engine, layer_opacity_get, layer_opacity_set),
        ),
        (
            "width",
            layer_write_prop!(engine, layer_width_get, layer_width_set),
        ),
        (
            "height",
            layer_write_prop!(engine, layer_height_get, layer_height_set),
        ),
        (
            "left",
            layer_write_prop!(engine, layer_left_get, layer_left_set),
        ),
        (
            "top",
            layer_write_prop!(engine, layer_top_get, layer_top_set),
        ),
        (
            "type",
            layer_write_prop!(engine, layer_type_get, layer_type_set),
        ),
        (
            "hasImage",
            layer_write_prop!(engine, layer_has_image_get, layer_has_image_set),
        ),
        (
            "absolute",
            layer_write_prop!(engine, layer_absolute_get, layer_absolute_set),
        ),
        (
            "order",
            layer_write_prop!(engine, layer_order_get, layer_order_set),
        ),
        (
            "hitThreshold",
            layer_write_prop!(engine, layer_hit_threshold_get, layer_hit_threshold_set),
        ),
        (
            "hitType",
            layer_write_prop!(engine, layer_hit_type_get, layer_hit_type_set),
        ),
        (
            "cursor",
            layer_write_prop!(engine, layer_cursor_get, layer_cursor_set),
        ),
        (
            "cursorX",
            layer_write_prop!(engine, layer_cursor_x_get, layer_cursor_x_set),
        ),
        (
            "cursorY",
            layer_write_prop!(engine, layer_cursor_y_get, layer_cursor_y_set),
        ),
        (
            "face",
            layer_write_prop!(engine, layer_face_get, layer_face_set),
        ),
        (
            "holdAlpha",
            layer_write_prop!(engine, layer_hold_alpha_get, layer_hold_alpha_set),
        ),
        (
            "imageLeft",
            layer_write_prop!(engine, layer_image_left_get, layer_image_left_set),
        ),
        (
            "imageTop",
            layer_write_prop!(engine, layer_image_top_get, layer_image_top_set),
        ),
        (
            "imageWidth",
            layer_write_prop!(engine, layer_image_width_get, layer_image_width_set),
        ),
        (
            "imageHeight",
            layer_write_prop!(engine, layer_image_height_get, layer_image_height_set),
        ),
        (
            "focusable",
            layer_write_blur_prop!(engine, layer_focusable_get, layer_focusable_set),
        ),
        (
            "joinFocusChain",
            layer_write_prop!(
                engine,
                layer_join_focus_chain_get,
                layer_join_focus_chain_set
            ),
        ),
        (
            "enabled",
            layer_write_blur_prop!(engine, layer_enabled_get, layer_enabled_set),
        ),
        (
            "cached",
            layer_write_prop!(engine, layer_cached_get, layer_cached_set),
        ),
        (
            "imageModified",
            layer_write_prop!(engine, layer_image_modified_get, layer_image_modified_set),
        ),
        (
            "name",
            layer_write_prop!(engine, layer_name_get, layer_name_set),
        ),
        (
            "attentionLeft",
            layer_write_prop!(engine, layer_attention_left_get, layer_attention_left_set),
        ),
        (
            "attentionTop",
            layer_write_prop!(engine, layer_attention_top_get, layer_attention_top_set),
        ),
        (
            "useAttention",
            layer_write_prop!(engine, layer_use_attention_get, layer_use_attention_set),
        ),
        (
            "clipLeft",
            layer_write_prop!(engine, layer_clip_left_get, layer_clip_left_set),
        ),
        (
            "clipTop",
            layer_write_prop!(engine, layer_clip_top_get, layer_clip_top_set),
        ),
        (
            "clipWidth",
            layer_write_prop!(engine, layer_clip_width_get, layer_clip_width_set),
        ),
        (
            "clipHeight",
            layer_write_prop!(engine, layer_clip_height_get, layer_clip_height_set),
        ),
        (
            "hint",
            layer_write_prop!(engine, layer_hint_get, layer_hint_set),
        ),
        (
            "showParentHint",
            layer_write_prop!(
                engine,
                layer_show_parent_hint_get,
                layer_show_parent_hint_set
            ),
        ),
        (
            "ignoreHintSensing",
            layer_write_prop!(
                engine,
                layer_ignore_hint_sensing_get,
                layer_ignore_hint_sensing_set
            ),
        ),
        (
            "imeMode",
            layer_write_prop!(engine, layer_ime_mode_get, layer_ime_mode_set),
        ),
        (
            "neutralColor",
            layer_write_prop!(engine, layer_neutral_color_get, layer_neutral_color_set),
        ),
        (
            "absoluteOrderMode",
            layer_write_prop!(
                engine,
                layer_absolute_order_mode_get,
                layer_absolute_order_mode_set
            ),
        ),
        (
            "callOnPaint",
            layer_write_prop!(engine, layer_call_on_paint_get, layer_call_on_paint_set),
        ),
        (
            "mainImageBuffer",
            layer_read_prop!(engine, layer_main_image_buffer_get),
        ),
        (
            "mainImageBufferForWrite",
            layer_read_prop!(engine, layer_main_image_buffer_for_write_get),
        ),
        (
            "mainImageBufferPitch",
            layer_read_prop!(engine, layer_main_image_buffer_pitch_get),
        ),
        (
            "provinceImageBuffer",
            layer_read_prop!(engine, layer_province_image_buffer_get),
        ),
        (
            "provinceImageBufferForWrite",
            layer_read_prop!(engine, layer_province_image_buffer_for_write_get),
        ),
        (
            "provinceImageBufferPitch",
            layer_read_prop!(engine, layer_province_image_buffer_pitch_get),
        ),
        ("focused", layer_read_prop!(engine, layer_focused_get)),
        (
            "nodeVisible",
            layer_read_prop!(engine, layer_node_visible_get),
        ),
        (
            "nodeEnabled",
            layer_read_prop!(engine, layer_node_enabled_get),
        ),
        (
            "nodeFocusable",
            layer_read_prop!(engine, layer_node_focusable_get),
        ),
        ("isPrimary", layer_read_prop!(engine, layer_is_primary_get)),
        ("assignImages", assign_images_member(engine)),
        ("copyFromBitmapToMainImage", copy_from_bitmap_member(engine)),
        ("getLayerAt", get_layer_at_member(engine)),
        ("font", font_member(engine)),
        ("window", window_member(engine)),
        ("parent", parent_member(engine)),
        (
            "nextFocusable",
            neighbor_member(engine, Scene::next_focusable),
        ),
        (
            "prevFocusable",
            neighbor_member(engine, Scene::prev_focusable),
        ),
        ("children", children_member(engine)),
        (
            "finalize",
            native_seam::instance(move |payload: &mut LayerInst, _arguments, _objthis| {
                release_layer(engine, payload);
                Ok(Variant::Void)
            }),
        ),
        // The pixel family.
        // A member whose source argument is a script object resolves it and
        // hands the body its scene id; the rest take numbers only.
        (
            "operateAffine",
            native_seam::refused_instance::<LayerInst>(
                move |payload: &mut LayerInst, arguments, _objthis| {
                    pixels::layer_operate_affine(engine, payload, arguments)
                },
            ),
        ),
        (
            "affineCopy",
            native_seam::refused_instance::<LayerInst>(
                move |payload: &mut LayerInst, arguments, _objthis| {
                    pixels::layer_affine_copy(engine, payload, arguments)
                },
            ),
        ),
        (
            "affineBlend",
            native_seam::refused_instance::<LayerInst>(
                move |payload: &mut LayerInst, arguments, _objthis| {
                    pixels::layer_affine_blend(engine, payload, arguments)
                },
            ),
        ),
        (
            "affinePile",
            native_seam::refused_instance::<LayerInst>(
                move |payload: &mut LayerInst, arguments, _objthis| {
                    pixels::layer_affine_pile(engine, payload, arguments)
                },
            ),
        ),
        (
            "stretchCopy",
            native_seam::refused_instance::<LayerInst>(
                move |payload: &mut LayerInst, arguments, _objthis| {
                    pixels::layer_stretch_copy(engine, payload, arguments)
                },
            ),
        ),
        (
            "stretchBlend",
            native_seam::refused_instance::<LayerInst>(
                move |payload: &mut LayerInst, arguments, _objthis| {
                    pixels::layer_stretch_blend(engine, payload, arguments)
                },
            ),
        ),
        (
            "stretchPile",
            native_seam::refused_instance::<LayerInst>(
                move |payload: &mut LayerInst, arguments, _objthis| {
                    pixels::layer_stretch_pile(engine, payload, arguments)
                },
            ),
        ),
        (
            "pileRect",
            native_seam::refused_instance::<LayerInst>(
                move |payload: &mut LayerInst, arguments, _objthis| {
                    pixels::layer_pile_rect(engine, payload, arguments)
                },
            ),
        ),
        (
            "piledCopy",
            native_seam::refused_instance::<LayerInst>(
                move |payload: &mut LayerInst, arguments, _objthis| {
                    pixels::layer_piled_copy(engine, payload, arguments)
                },
            ),
        ),
        (
            "blendRect",
            native_seam::refused_instance::<LayerInst>(
                move |payload: &mut LayerInst, arguments, _objthis| {
                    pixels::layer_blend_rect(engine, payload, arguments)
                },
            ),
        ),
        (
            "copyRect",
            native_seam::refused_instance::<LayerInst>(
                move |payload: &mut LayerInst, arguments, _objthis| {
                    pixels::layer_copy_rect(engine, payload, arguments)
                },
            ),
        ),
        (
            "operateRect",
            native_seam::refused_instance::<LayerInst>(
                move |payload: &mut LayerInst, arguments, _objthis| {
                    pixels::operate_rect(engine, payload, arguments)
                },
            ),
        ),
        (
            "operateStretch",
            native_seam::refused_instance::<LayerInst>(
                move |payload: &mut LayerInst, arguments, _objthis| {
                    pixels::operate_stretch(engine, payload, arguments)
                },
            ),
        ),
        ("colorRect", rust_member(engine, pixels::layer_color_rect)),
        (
            "copy9Patch",
            native_seam::refused_instance::<LayerInst>(
                move |payload: &mut LayerInst, arguments, _objthis| {
                    pixels::copy_9patch(engine, payload, arguments)
                },
            ),
        ),
        (
            "copyToBitmapFromMainImage",
            native_seam::refused_instance::<LayerInst>(
                move |payload: &mut LayerInst, arguments, _objthis| {
                    pixels::copy_to_bitmap_from_main_image(engine, payload, arguments)
                },
            ),
        ),
        (
            "convertType",
            rust_member(engine, pixels::layer_convert_type),
        ),
        ("flipLR", rust_member(engine, pixels::layer_flip_lr)),
        ("flipUD", rust_member(engine, pixels::layer_flip_ud)),
        ("doBoxBlur", rust_member(engine, pixels::layer_do_box_blur)),
        (
            "gaussianBlur",
            rust_member(engine, pixels::layer_gaussian_blur),
        ),
        (
            "adjustGamma",
            rust_member(engine, pixels::layer_adjust_gamma),
        ),
        (
            "doGrayScale",
            rust_member(engine, pixels::layer_do_gray_scale),
        ),
        ("light", rust_member(engine, pixels::layer_light)),
        (
            "independProvinceImage",
            rust_member(engine, pixels::layer_independ_province_image),
        ),
        (
            "loadImages",
            native_seam::refused_instance::<LayerInst>(
                move |payload: &mut LayerInst, arguments, _objthis| {
                    pixels::load_images(engine, payload, arguments)
                },
            ),
        ),
        (
            "loadProvinceImage",
            rust_member(engine, pixels::layer_load_province_image),
        ),
        (
            "saveLayerImage",
            rust_member(engine, pixels::layer_save_layer_image),
        ),
        (
            "getMainPixel",
            rust_member(engine, pixels::layer_get_main_pixel),
        ),
        (
            "setMainPixel",
            rust_member(engine, pixels::layer_set_main_pixel),
        ),
        (
            "getMaskPixel",
            rust_member(engine, pixels::layer_get_mask_pixel),
        ),
        (
            "setMaskPixel",
            rust_member(engine, pixels::layer_set_mask_pixel),
        ),
        ("dump", rust_member(engine, pixels::layer_dump)),
        ("drawText", rust_member(engine, pixels::layer_draw_text)),
        ("drawGlyph", rust_member(engine, pixels::layer_draw_glyph)),
        (
            "getTextWidth",
            rust_member(engine, pixels::layer_get_text_width),
        ),
        (
            "getTextHeight",
            rust_member(engine, pixels::layer_get_text_height),
        ),
        // The event handlers.
        (
            "onBeforeFocus",
            event_member(engine, events::on_before_focus),
        ),
        ("onBlur", event_member(engine, events::on_blur)),
        ("onClick", event_member(engine, events::on_click)),
        (
            "onDoubleClick",
            event_member(engine, events::on_double_click),
        ),
        ("onFocus", event_member(engine, events::on_focus)),
        ("onHitTest", rust_member(engine, events::on_hit_test)),
        ("onKeyDown", event_member(engine, events::on_key_down)),
        ("onKeyPress", event_member(engine, events::on_key_press)),
        ("onKeyUp", event_member(engine, events::on_key_up)),
        ("onMouseDown", event_member(engine, events::on_mouse_down)),
        ("onMouseEnter", event_member(engine, events::on_mouse_enter)),
        ("onMouseLeave", event_member(engine, events::on_mouse_leave)),
        ("onMouseMove", event_member(engine, events::on_mouse_move)),
        ("onMouseUp", event_member(engine, events::on_mouse_up)),
        ("onMouseWheel", event_member(engine, events::on_mouse_wheel)),
        ("onMultiTouch", event_member(engine, events::on_multi_touch)),
        (
            "onNodeDisabled",
            event_member(engine, events::on_node_disabled),
        ),
        (
            "onNodeEnabled",
            event_member(engine, events::on_node_enabled),
        ),
        ("onPaint", event_member(engine, events::on_paint)),
        (
            "onSearchNextFocusable",
            event_member(engine, events::on_search_next_focusable),
        ),
        (
            "onSearchPrevFocusable",
            event_member(engine, events::on_search_prev_focusable),
        ),
        ("onTouchDown", event_member(engine, events::on_touch_down)),
        ("onTouchMove", event_member(engine, events::on_touch_move)),
        (
            "onTouchRotate",
            event_member(engine, events::on_touch_rotate),
        ),
        (
            "onTouchScaling",
            event_member(engine, events::on_touch_scaling),
        ),
        ("onTouchUp", event_member(engine, events::on_touch_up)),
        (
            "onTransitionCompleted",
            event_member(engine, events::on_transition_completed),
        ),
        // The focus family.
        (
            "focusNext",
            native_seam::refused_instance::<LayerInst>(
                move |payload: &mut LayerInst, _arguments, objthis| {
                    focus::focus_neighbor(engine, payload, true, objthis)
                },
            ),
        ),
        (
            "focusPrev",
            native_seam::refused_instance::<LayerInst>(
                move |payload: &mut LayerInst, _arguments, objthis| {
                    focus::focus_neighbor(engine, payload, false, objthis)
                },
            ),
        ),
        (
            "setAttentionPos",
            rust_member(engine, focus::layer_set_attention_pos),
        ),
        (
            "setCursorPos",
            rust_member(engine, focus::layer_set_cursor_pos),
        ),
        (
            "releaseCapture",
            rust_member(engine, focus::layer_release_capture),
        ),
        (
            "releaseTouchCapture",
            rust_member(engine, focus::layer_release_touch_capture),
        ),
        // The sibling-order family.
        (
            "moveBefore",
            native_seam::refused_instance::<LayerInst>(
                move |payload: &mut LayerInst, arguments, _objthis| {
                    order::move_relative_member(engine, payload, arguments, true)
                },
            ),
        ),
        (
            "moveBehind",
            native_seam::refused_instance::<LayerInst>(
                move |payload: &mut LayerInst, arguments, _objthis| {
                    order::move_relative_member(engine, payload, arguments, false)
                },
            ),
        ),
        (
            "bringToBack",
            rust_member(engine, order::layer_bring_to_back),
        ),
        ("setMode", rust_member(engine, order::layer_set_mode)),
        ("removeMode", rust_member(engine, order::layer_remove_mode)),
        // The transition family.
        (
            "beginTransition",
            native_seam::refused_instance::<LayerInst>(
                move |payload: &mut LayerInst, arguments, _objthis| {
                    transitions::begin_transition(engine, payload, arguments)
                },
            ),
        ),
        (
            "stopTransition",
            rust_member(engine, transitions::layer_stop_transition),
        ),
    ];
    let class = NativeClass::new(
        "Layer",
        Rc::new(()),
        table,
        Some(Rc::new(move |class, arguments| {
            let instance = make_instance(class, engine);
            let receiver: Rc<dyn Dispatch> = instance.clone();
            let native: Rc<dyn NativeObject> = instance.clone();
            {
                let cell = payload_cell(native.as_ref())?;
                let mut payload = cell.borrow_mut();
                construct_layer(engine, arguments, &mut payload)?;
                if let Some(id) = payload.id {
                    bind_layer(engine, &native, &receiver, id);
                }
            }
            install_layer_constructor(class, &receiver, engine)?;
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    );
    class.set_default_constructor(move |class, _arguments| {
        let instance = make_instance(class, engine);
        let receiver: Rc<dyn Dispatch> = instance.clone();
        install_layer_constructor(class, &receiver, engine)?;
        Ok(Variant::Object(Closure::bound(receiver)))
    });
    class.set_base_constructor(move |class, receiver| {
        let instance = make_instance(class, engine);
        let native: Rc<dyn NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        install_layer_constructor(class, receiver, engine)?;
        Ok(Some(instance))
    });
    class
}

/// Register the `Layer` class on the VM.
pub(super) fn register_layer_class(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let engine = unsafe { ctx.engine() }.raw() as *mut c_void;
    register_seam_class(ctx, layer_class(engine))
}
