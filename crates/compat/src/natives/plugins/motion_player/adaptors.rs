//! Geometry hit-test classes and the separate-layer / D3D / source-cache
//! adaptors.
//!
//! Each class is one class object built from a single Rust member table, and
//! every object it makes carries its own state in that class's payload. The
//! three arrays a layer getter reports are built once and kept, so a script
//! that writes into one of them keeps the write until the getter is rebuilt.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::rc::Rc;

use tjs::native_seam::{self, DropHook, MemberFn, NativeClass, NativeInstance, NativeObject};
use tjs::vm::runtime::bridge::{CHandle, retain_host_object};
use tjs::vm::runtime::object::{Dispatch, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{DetachedValue, Tjs2Engine, Tjs2ValueId, TjsValue};

use super::StoredValue;
use super::helpers::array_of;
use super::model::MotionNode;
use super::resource::MotionStore;
use crate::engine_api::Scene;
use crate::engine_api::layer_ops::blit_copy;
use crate::natives::system::resolve;
use crate::{CompatCtx, CompatError, CompatServices};

// ---------------------------------------------------------------------------
// Point / Circle / Rect / Quad
// ---------------------------------------------------------------------------

/// `Motion.Circle` payload.
#[derive(Default)]
pub(crate) struct CircleInst {
    x: f64,
    y: f64,
    r: f64,
}

/// `Motion.Rect` payload.
#[derive(Default)]
pub(crate) struct RectInst {
    l: f64,
    t: f64,
    w: f64,
    h: f64,
}

/// `Motion.Quad` payload.
///
/// The registered `p` getter reports no value and carries no script-readable
/// state, so the payload has none either.
#[derive(Default)]
pub(crate) struct QuadInst;

/// `Motion.LayerGetter` payload.
///
/// The visible flags start true, zoom starts at 1.0 and `opacity` is the
/// integer 255. The three array members hold no value until the player fills
/// them in, which is how an instance the script created on its own reports
/// them.
pub(crate) struct LayerGetterInst {
    kind: i32,
    label: String,
    visible: bool,
    branch_visible: bool,
    layer_visible: bool,
    x: f64,
    y: f64,
    flip_x: bool,
    flip_y: bool,
    zoom_x: f64,
    zoom_y: f64,
    angle_deg: f64,
    angle_rad: f64,
    slant_x: f64,
    slant_y: f64,
    origin_x: f64,
    origin_y: f64,
    opacity: i64,
    /// The matrix, the vertex list and the colour, each built once and kept
    /// so every read hands out the same array.
    mtx: Option<DetachedValue>,
    vtx: Option<DetachedValue>,
    color: Option<DetachedValue>,
}

impl Default for LayerGetterInst {
    fn default() -> Self {
        Self {
            kind: 0,
            label: String::new(),
            visible: true,
            branch_visible: true,
            layer_visible: true,
            x: 0.0,
            y: 0.0,
            flip_x: false,
            flip_y: false,
            zoom_x: 1.0,
            zoom_y: 1.0,
            angle_deg: 0.0,
            angle_rad: 0.0,
            slant_x: 0.0,
            slant_y: 0.0,
            origin_x: 0.0,
            origin_y: 0.0,
            opacity: 255,
            mtx: None,
            vtx: None,
            color: None,
        }
    }
}

/// Fill a layer getter with the state of a motion node.
///
/// The values are the ones the layer getter of a motion node carries: the
/// node's type and label, its inherited visibility, its position, its
/// transform and its colour.
pub(crate) fn populate_layer_getter(
    getter: &mut LayerGetterInst,
    node: &MotionNode,
    ctx: &CompatCtx,
    origin: (f64, f64),
    mtx: [f64; 6],
    vtx: [f64; 8],
    color: [i64; 4],
) -> Result<(), String> {
    getter.kind = node.node_type;
    getter.label = node.label.clone();
    // The visibility is the inherited chain, and the layer's own flag says
    // whether the node is drawn at all.
    getter.visible = node.accumulated.active;
    getter.branch_visible = node.accumulated.active;
    getter.layer_visible = node.draw_flag;
    getter.x = node.accumulated.x;
    getter.y = node.accumulated.y;
    getter.flip_x = node.accumulated.flip_x;
    getter.flip_y = node.accumulated.flip_y;
    getter.zoom_x = node.accumulated.scale_x;
    getter.zoom_y = node.accumulated.scale_y;
    // The radian field carries the accumulated angle, and the degree field
    // carries that value scaled by 180 over pi.
    getter.angle_rad = node.accumulated.angle;
    getter.angle_deg = node.accumulated.angle * 180.0 / std::f64::consts::PI;
    getter.slant_x = node.accumulated.slant_x;
    getter.slant_y = node.accumulated.slant_y;
    getter.origin_x = origin.0;
    getter.origin_y = origin.1;
    getter.opacity = (node.accumulated.opacity * 255.0).round().clamp(0.0, 255.0) as i64;
    // The three arrays are built once and kept, so a script that writes into
    // one of them keeps the write until the getter is rebuilt.
    getter.mtx = Some(array_of(
        ctx,
        &mtx.iter()
            .map(|value| TjsValue::Real(*value))
            .collect::<Vec<_>>(),
    )?);
    getter.vtx = Some(array_of(
        ctx,
        &vtx.iter()
            .map(|value| TjsValue::Real(*value))
            .collect::<Vec<_>>(),
    )?);
    getter.color = Some(array_of(
        ctx,
        &color
            .iter()
            .map(|value| TjsValue::Integer(*value))
            .collect::<Vec<_>>(),
    )?);
    Ok(())
}

// ---------------------------------------------------------------------------
// SeparateLayerAdaptor
// ---------------------------------------------------------------------------

/// `Motion.SeparateLayerAdaptor` payload.
#[derive(Default)]
pub(crate) struct SeparateInst {
    /// The property round-trips integers, not booleans.
    absolute: i64,
    target: StoredValue,
    /// The owner interface, computed once from the construction-time
    /// `targetLayer.window`.
    owner: Option<DetachedValue>,
}

impl SeparateInst {
    /// The object id of the live `targetLayer`, if one is set.
    pub(crate) fn target_object_id(&self) -> Option<usize> {
        self.target.object_id()
    }
}

// ---------------------------------------------------------------------------
// D3DAdaptor
// ---------------------------------------------------------------------------

/// `Motion.D3DAdaptor` payload.
pub(crate) struct D3DInst {
    visible: bool,
    alpha_op_add: bool,
    canvas_capture: bool,
    clear: bool,
    size: (i32, i32),
    clear_color: i32,
    resizable: bool,
    /// The scene layer the adaptor's render target lives in.
    ///
    /// The render target is the surface the pose is painted into and the
    /// capture copies out of.
    render_target: Option<u32>,
}

impl Default for D3DInst {
    fn default() -> Self {
        Self {
            visible: false,
            alpha_op_add: false,
            canvas_capture: false,
            clear: true,
            size: (0, 0),
            clear_color: 0,
            resizable: false,
            render_target: None,
        }
    }
}

impl D3DInst {
    /// The canvas size the render target is sized like, when it is a usable
    /// one.
    fn canvas_size(&self) -> Option<(u32, u32)> {
        let (Ok(width), Ok(height)) = (u32::try_from(self.size.0), u32::try_from(self.size.1))
        else {
            return None;
        };
        (width > 0 && height > 0).then_some((width, height))
    }

    /// Whether the adaptor renders into its render target at all: a capture
    /// that is switched off leaves the target empty.
    pub(crate) fn captures_canvas(&self) -> bool {
        self.canvas_capture
    }

    /// The fill the render target is cleared with before the pose, when the
    /// adaptor clears it.
    pub(crate) fn clear_fill(&self) -> Option<[u8; 4]> {
        self.clear.then(|| argb_fill(self.clear_color))
    }
}

/// The fill the adaptor's render target is cleared with: the colour stored
/// as `0xAARRGGBB`.
fn argb_fill(color: i32) -> [u8; 4] {
    let value = color as u32;
    [
        (value >> 16) as u8,
        (value >> 8) as u8,
        value as u8,
        (value >> 24) as u8,
    ]
}

/// The `Motion.D3DAdaptor`'s render target: the layer the pose is composited
/// into and `captureCanvas` copies out.
///
/// The target is sized like the adaptor and allocated detached, so it is in no
/// window's draw order: it is never rendered on its own, and only the capture
/// reads it.
pub(crate) fn d3d_render_target(adaptor: &mut D3DInst, scene: &mut Scene) -> Result<u32, String> {
    let Some((width, height)) = adaptor.canvas_size() else {
        return Err("Motion.D3DAdaptor: the canvas has no size".to_string());
    };
    if let Some(layer) = adaptor.render_target
        && scene
            .layer(layer)
            .is_some_and(|layer| layer.rect.w == width && layer.rect.h == height)
    {
        return Ok(layer);
    }
    // A target that no longer matches the canvas — the adaptor was resized,
    // or the scene dropped the layer — is released before a new one is
    // allocated.
    if let Some(layer) = adaptor.render_target.take() {
        scene.remove_layer(layer);
    }
    let id = scene.add_detached_layer();
    if let Some(layer) = scene.layer_mut(id) {
        layer.rect.w = width;
        layer.rect.h = height;
        layer.visible = false;
    }
    if !scene.ensure_layer_image(id, width, height) {
        scene.remove_layer(id);
        return Err("Motion.D3DAdaptor: the render target could not be allocated".to_string());
    }
    adaptor.render_target = Some(id);
    Ok(id)
}

/// Copy the adaptor's render target into the destination layer's image.
///
/// The destination's image takes the adaptor's canvas size, and the rows are
/// copied one to one.
fn capture_render_target(
    adaptor: &mut D3DInst,
    scene: &mut Scene,
    destination: u32,
) -> Result<(), String> {
    let Some((width, height)) = adaptor.canvas_size() else {
        return Err("Motion.D3DAdaptor: the canvas has no size".to_string());
    };
    // The destination's image takes the adaptor's canvas size.
    if !scene.internal_set_image_size(destination, width, height) {
        return Err(
            "Motion.D3DAdaptor.captureCanvas: the destination layer has no image".to_string(),
        );
    }
    let source = d3d_render_target(adaptor, scene)?;
    let Some(source_bitmap) = scene.layer(source).and_then(|layer| layer.bitmap) else {
        return Err("Motion.D3DAdaptor.captureCanvas: the render target has no image".to_string());
    };
    let Some(destination_bitmap) = scene.layer(destination).and_then(|layer| layer.bitmap) else {
        return Err(
            "Motion.D3DAdaptor.captureCanvas: the destination layer has no image".to_string(),
        );
    };
    {
        let Some((target, origin)) =
            scene.bitmap_mut_with_source(destination_bitmap, source_bitmap)
        else {
            return Err(
                "Motion.D3DAdaptor.captureCanvas: the destination and the render target are one \
                 image"
                    .to_string(),
            );
        };
        // The rows are copied one to one: the render-target rows land in the
        // layer's pixel buffer.
        blit_copy(
            target,
            0,
            0,
            origin,
            (
                0,
                0,
                origin.width.min(i32::MAX as u32) as i32,
                origin.height.min(i32::MAX as u32) as i32,
            ),
        );
    }
    scene.mark_layer_image_modified(destination);
    Ok(())
}

/// Release the adaptor's render target, so the next draw allocates a fresh
/// one.
///
/// A new canvas size starts from an empty target: the old one is released
/// with the adaptor's canvas.
fn release_render_target(adaptor: &mut D3DInst, ctx: &CompatCtx) {
    let Some(layer) = adaptor.render_target.take() else {
        return;
    };
    // SAFETY: the host keeps the attached scene alive for the binding.
    let Some(scene) = (unsafe { ctx.services() }).scene() else {
        return;
    };
    // SAFETY: the host keeps the attached scene alive for the binding.
    let scene = unsafe { &mut *scene };
    scene.remove_layer(layer);
}

// ---------------------------------------------------------------------------
// SourceCache / ObjSource
// ---------------------------------------------------------------------------

/// `Motion.SourceCache` payload.
#[derive(Default)]
pub(crate) struct SourceCacheInst {
    size: i64,
    cached: bool,
}

/// `Motion.ObjSource` payload: a plain marker.
#[derive(Default)]
pub(crate) struct ObjSourceInst;

// ---------------------------------------------------------------------------
// The Rust member-table seam
// ---------------------------------------------------------------------------

/// An engine-facing failure, with the text a script sees.
pub(crate) fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

/// The write a class object answers for an instance property.
pub(crate) fn class_only() -> ObjectError {
    ObjectError::CallNotServed
}

/// The write of a property the script cannot write.
pub(crate) fn read_only(what: &str) -> ObjectError {
    engine_error(format!("{what} cannot be written"))
}

/// Require the named number of arguments.
pub(crate) fn require(
    arguments: &[Variant],
    count: usize,
    method: &str,
) -> Result<(), ObjectError> {
    if arguments.len() < count {
        return Err(engine_error(format!("{method}: bad parameter count")));
    }
    Ok(())
}

/// One script value as an integer, with the language's conversion rules.
pub(crate) fn integer(value: &Variant, what: &str) -> Result<i64, ObjectError> {
    value
        .to_integer()
        .map_err(|error| engine_error(format!("{what}: {error}")))
}

/// One script value as a real, with the language's conversion rules.
pub(crate) fn real(value: &Variant, what: &str) -> Result<f64, ObjectError> {
    value
        .to_real()
        .map_err(|error| engine_error(format!("{what}: {error}")))
}

/// One script value as a boolean, with the language's conversion rules.
pub(crate) fn boolean(value: &Variant) -> bool {
    match value {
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
    }
}

/// The retained value a member hands back to the script.
pub(crate) fn retained_variant(
    host: &Tjs2Engine,
    value: &DetachedValue,
) -> Result<Variant, ObjectError> {
    let duplicate = host
        .duplicate_retained(value.raw_id())
        .map_err(|error| engine_error(format!("motionplayer: {error}")))?;
    let handle = CHandle::new(Rc::new(host.share()), duplicate)?;
    Ok(Variant::Object(Closure::bound(Rc::new(handle))))
}

/// A script object argument as a retained engine value.
///
/// An object the engine owns keeps its identity; an object the Rust side owns
/// is anchored in the script scope so a member that must store it has an id.
pub(crate) fn retained_argument(
    host: &Tjs2Engine,
    services: &CompatServices,
    value: &Variant,
    what: &str,
) -> Result<DetachedValue, ObjectError> {
    let Variant::Object(closure) = value else {
        return Err(engine_error(format!(
            "{what}: the argument is not an object"
        )));
    };
    let object = closure
        .object()
        .ok_or_else(|| engine_error(format!("{what}: the object is null")))?;
    match object.engine_id() {
        Some(id) => host
            .duplicate_retained(id)
            .map_err(|error| engine_error(format!("{what}: {error}"))),
        None => retain_host_object(host, object, &services.script_globals())
            .map_err(|error| engine_error(format!("{what}: {error}"))),
    }
}

/// A property the script reads and cannot write.
pub(crate) fn read_only_property<P: 'static>(
    what: &'static str,
    get: impl Fn(&P) -> Variant + 'static,
) -> MemberFn {
    native_seam::property::<P>(
        move |payload| Ok(get(payload)),
        Some(move |_payload: &mut P, _value: &Variant| Err(read_only(what))),
        class_only,
    )
}

/// A property the script reads and writes.
pub(crate) fn writable_property<P: 'static>(
    get: impl Fn(&P) -> Variant + 'static,
    set: impl Fn(&mut P, &Variant) -> Result<(), ObjectError> + 'static,
) -> MemberFn {
    native_seam::property::<P>(
        move |payload| Ok(get(payload)),
        Some(move |payload: &mut P, value: &Variant| {
            set(payload, value)?;
            Ok(Variant::Void)
        }),
        class_only,
    )
}

/// The integer-backed boolean member a getter reports.
fn flag(value: bool) -> Variant {
    Variant::Integer(i64::from(value))
}

/// Install the class-named constructor on `receiver`.
///
/// The construction runs with the receiver's live payload: a class whose
/// constructor reads arguments writes them into the state the instance keeps.
pub(crate) fn install_named_constructor<P: 'static>(
    class: &Rc<NativeClass>,
    receiver: &Rc<dyn Dispatch>,
    ctor: impl Fn(&mut P, &[Variant]) -> Result<Variant, ObjectError> + 'static,
) -> Result<(), ObjectError> {
    class.install_named_constructor(receiver, move |arguments, instance| {
        let cell = instance
            .payload()
            .downcast_ref::<std::cell::RefCell<P>>()
            .ok_or(ObjectError::InvalidObject)?;
        let mut payload = cell
            .try_borrow_mut()
            .map_err(|_| ObjectError::InvalidObject)?;
        ctor(&mut payload, arguments)
    })
}

/// Build a class whose instances carry `P`.
///
/// `make` starts the payload, `ctor` is the body of the class-named member,
/// and every instance is both constructible with `new` and subclassable, so
/// `super.<ClassName>()` runs the same body on the subclass receiver. A class
/// that owns a resource outside its payload attaches `cleanup`, which runs
/// when the instance is released.
pub(crate) fn instance_class<P: 'static>(
    name: &'static str,
    table: Vec<(&'static str, MemberFn)>,
    make: fn() -> P,
    ctor: impl Fn(&mut P, &[Variant]) -> Result<Variant, ObjectError> + 'static,
    cleanup: Option<DropHook<P>>,
) -> Rc<NativeClass> {
    let ctor = Rc::new(ctor);
    let construct: Option<Rc<native_seam::ConstructorFn>> = {
        let ctor = Rc::clone(&ctor);
        let cleanup = cleanup.clone();
        Some(Rc::new(
            move |class: &Rc<NativeClass>, arguments: &[Variant]| {
                let instance = NativeInstance::with_drop(class, name, make(), cleanup.clone());
                let receiver: Rc<dyn Dispatch> = instance.clone();
                install_named_constructor(class, &receiver, {
                    let ctor = Rc::clone(&ctor);
                    move |payload, arguments| ctor(payload, arguments)
                })?;
                run_constructor(&instance, name, arguments, ctor.as_ref())?;
                Ok(Variant::Object(Closure::bound(receiver)))
            },
        ))
    };
    let class = NativeClass::new(name, Rc::new(()), table, construct);
    class.set_base_constructor(move |class, receiver| {
        let instance = NativeInstance::with_drop(class, name, make(), cleanup.clone());
        let native: Rc<dyn NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        install_named_constructor(class, receiver, {
            let ctor = Rc::clone(&ctor);
            move |payload, arguments| ctor(payload, arguments)
        })?;
        Ok(Some(instance))
    });
    class
}

/// Run a class-named constructor body on an instance's payload.
type ConstructorBody<P> = dyn Fn(&mut P, &[Variant]) -> Result<Variant, ObjectError>;

fn run_constructor<P: 'static>(
    instance: &Rc<NativeInstance<P>>,
    name: &str,
    arguments: &[Variant],
    ctor: &ConstructorBody<P>,
) -> Result<Variant, ObjectError> {
    let cell = instance
        .payload()
        .downcast_ref::<std::cell::RefCell<P>>()
        .ok_or(ObjectError::InvalidObject)?;
    let mut payload = cell
        .try_borrow_mut()
        .map_err(|_| engine_error(format!("{name}: the instance is in use")))?;
    ctor(&mut payload, arguments)
}

/// The class-named member of a class whose construction only sets void.
fn ignores_arguments<P: 'static>(
    _payload: &mut P,
    _arguments: &[Variant],
    _objthis: Option<&dyn Dispatch>,
) -> Result<Variant, ObjectError> {
    Ok(Variant::Void)
}

/// The construction of a class that reads no argument.
fn no_arguments<P: 'static>(
    _payload: &mut P,
    _arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    Ok(Variant::Void)
}

/// The `Circle` class.
fn circle_class() -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        (
            "Circle",
            native_seam::instance::<CircleInst>(ignores_arguments),
        ),
        (
            "contains",
            native_seam::refused_instance::<CircleInst>(|payload, arguments, _objthis| {
                require(arguments, 2, "Circle.contains")?;
                let x = real(&arguments[0], "Circle.contains")?;
                let y = real(&arguments[1], "Circle.contains")?;
                Ok(flag(
                    (x - payload.x).powi(2) + (y - payload.y).powi(2) <= payload.r * payload.r,
                ))
            }),
        ),
        (
            "type",
            read_only_property::<CircleInst>("Circle.type", |_| Variant::Integer(1)),
        ),
        (
            "x",
            read_only_property::<CircleInst>("Circle.x", |payload| Variant::Real(payload.x)),
        ),
        (
            "y",
            read_only_property::<CircleInst>("Circle.y", |payload| Variant::Real(payload.y)),
        ),
        (
            "r",
            read_only_property::<CircleInst>("Circle.r", |payload| Variant::Real(payload.r)),
        ),
        ("finalize", native_seam::finalizer()),
    ];
    instance_class("Circle", table, CircleInst::default, no_arguments, None)
}

/// The `Rect` class, registered as `MotionRect`.
fn rect_class() -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        (
            "MotionRect",
            native_seam::instance::<RectInst>(ignores_arguments),
        ),
        (
            "contains",
            native_seam::refused_instance::<RectInst>(|payload, arguments, _objthis| {
                // Half-open edges.
                require(arguments, 2, "Rect.contains")?;
                let x = real(&arguments[0], "Rect.contains")?;
                let y = real(&arguments[1], "Rect.contains")?;
                Ok(flag(
                    x >= payload.l
                        && x < payload.l + payload.w
                        && y >= payload.t
                        && y < payload.t + payload.h,
                ))
            }),
        ),
        (
            "type",
            read_only_property::<RectInst>("Rect.type", |_| Variant::Integer(2)),
        ),
        (
            "l",
            read_only_property::<RectInst>("Rect.l", |payload| Variant::Real(payload.l)),
        ),
        (
            "t",
            read_only_property::<RectInst>("Rect.t", |payload| Variant::Real(payload.t)),
        ),
        (
            "w",
            read_only_property::<RectInst>("Rect.w", |payload| Variant::Real(payload.w)),
        ),
        (
            "h",
            read_only_property::<RectInst>("Rect.h", |payload| Variant::Real(payload.h)),
        ),
        ("finalize", native_seam::finalizer()),
    ];
    instance_class("MotionRect", table, RectInst::default, no_arguments, None)
}

/// The `Quad` class.
fn quad_class() -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        ("Quad", native_seam::instance::<QuadInst>(ignores_arguments)),
        (
            "contains",
            native_seam::refused_instance::<QuadInst>(|_payload, arguments, _objthis| {
                // The geometry test always misses.
                require(arguments, 2, "Quad.contains")?;
                Ok(flag(false))
            }),
        ),
        (
            "type",
            read_only_property::<QuadInst>("Quad.type", |_| Variant::Integer(3)),
        ),
        (
            "p",
            read_only_property::<QuadInst>("Quad.p", |_| Variant::Void),
        ),
        ("finalize", native_seam::finalizer()),
    ];
    instance_class("Quad", table, QuadInst::default, no_arguments, None)
}

/// One layer getter array member.
fn layer_getter_array(
    engine: *mut c_void,
    what: &'static str,
    field: fn(&LayerGetterInst) -> Option<&DetachedValue>,
) -> MemberFn {
    native_seam::property::<LayerGetterInst>(
        move |payload| {
            let binding =
                resolve(engine).ok_or_else(|| engine_error(super::helpers::NO_BINDING))?;
            let Some(value) = field(payload) else {
                return Ok(Variant::Void);
            };
            retained_variant(binding.engine(), value)
        },
        Some(move |_payload: &mut LayerGetterInst, _value: &Variant| Err(read_only(what))),
        class_only,
    )
}

/// The `LayerGetter` class.
fn layer_getter_class(engine: *mut c_void) -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        (
            "LayerGetter",
            native_seam::instance::<LayerGetterInst>(ignores_arguments),
        ),
        (
            "type",
            read_only_property::<LayerGetterInst>("LayerGetter.type", |payload| {
                Variant::Integer(i64::from(payload.kind))
            }),
        ),
        (
            "label",
            read_only_property::<LayerGetterInst>("LayerGetter.label", |payload| {
                Variant::String(TjsString::from(payload.label.clone()))
            }),
        ),
        (
            "visible",
            read_only_property::<LayerGetterInst>("LayerGetter.visible", |payload| {
                flag(payload.visible)
            }),
        ),
        (
            "branchVisible",
            read_only_property::<LayerGetterInst>("LayerGetter.branchVisible", |payload| {
                flag(payload.branch_visible)
            }),
        ),
        (
            "layerVisible",
            read_only_property::<LayerGetterInst>("LayerGetter.layerVisible", |payload| {
                flag(payload.layer_visible)
            }),
        ),
        (
            "x",
            read_only_property::<LayerGetterInst>("LayerGetter.x", |payload| {
                Variant::Real(payload.x)
            }),
        ),
        (
            "y",
            read_only_property::<LayerGetterInst>("LayerGetter.y", |payload| {
                Variant::Real(payload.y)
            }),
        ),
        (
            "left",
            read_only_property::<LayerGetterInst>("LayerGetter.left", |payload| {
                Variant::Real(payload.x)
            }),
        ),
        (
            "top",
            read_only_property::<LayerGetterInst>("LayerGetter.top", |payload| {
                Variant::Real(payload.y)
            }),
        ),
        (
            "flipX",
            read_only_property::<LayerGetterInst>("LayerGetter.flipX", |payload| {
                flag(payload.flip_x)
            }),
        ),
        (
            "flipY",
            read_only_property::<LayerGetterInst>("LayerGetter.flipY", |payload| {
                flag(payload.flip_y)
            }),
        ),
        (
            "zoomX",
            read_only_property::<LayerGetterInst>("LayerGetter.zoomX", |payload| {
                Variant::Real(payload.zoom_x)
            }),
        ),
        (
            "zoomY",
            read_only_property::<LayerGetterInst>("LayerGetter.zoomY", |payload| {
                Variant::Real(payload.zoom_y)
            }),
        ),
        (
            "angleDeg",
            read_only_property::<LayerGetterInst>("LayerGetter.angleDeg", |payload| {
                Variant::Real(payload.angle_deg)
            }),
        ),
        (
            "angleRad",
            read_only_property::<LayerGetterInst>("LayerGetter.angleRad", |payload| {
                Variant::Real(payload.angle_rad)
            }),
        ),
        (
            "slantX",
            read_only_property::<LayerGetterInst>("LayerGetter.slantX", |payload| {
                Variant::Real(payload.slant_x)
            }),
        ),
        (
            "slantY",
            read_only_property::<LayerGetterInst>("LayerGetter.slantY", |payload| {
                Variant::Real(payload.slant_y)
            }),
        ),
        (
            "originX",
            read_only_property::<LayerGetterInst>("LayerGetter.originX", |payload| {
                Variant::Real(payload.origin_x)
            }),
        ),
        (
            "originY",
            read_only_property::<LayerGetterInst>("LayerGetter.originY", |payload| {
                Variant::Real(payload.origin_y)
            }),
        ),
        (
            "opacity",
            read_only_property::<LayerGetterInst>("LayerGetter.opacity", |payload| {
                Variant::Integer(payload.opacity)
            }),
        ),
        (
            "mtx",
            layer_getter_array(engine, "LayerGetter.mtx", |payload| payload.mtx.as_ref()),
        ),
        (
            "vtx",
            layer_getter_array(engine, "LayerGetter.vtx", |payload| payload.vtx.as_ref()),
        ),
        (
            "color",
            layer_getter_array(engine, "LayerGetter.color", |payload| {
                payload.color.as_ref()
            }),
        ),
        // The player fills the matrix, the vertex list and the colour; nothing
        // fills the remaining variant-valued members.
        (
            "bezierPatch",
            read_only_property::<LayerGetterInst>("LayerGetter.bezierPatch", |_| Variant::Void),
        ),
        (
            "shape",
            read_only_property::<LayerGetterInst>("LayerGetter.shape", |_| Variant::Void),
        ),
        (
            "motion",
            read_only_property::<LayerGetterInst>("LayerGetter.motion", |_| Variant::Void),
        ),
        (
            "particle",
            read_only_property::<LayerGetterInst>("LayerGetter.particle", |_| Variant::Void),
        ),
        ("finalize", native_seam::finalizer()),
    ];
    instance_class(
        "LayerGetter",
        table,
        LayerGetterInst::default,
        no_arguments,
        None,
    )
}

/// The construction of a `SeparateLayerAdaptor`.
///
/// The owner is read once from the construction-time `targetLayer.window`;
/// a non-object, a missing member or a failed read leaves it unset.
fn separate_ctor(
    engine: *mut c_void,
    payload: &mut SeparateInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let Some(value) = arguments.first() else {
        return Ok(Variant::Void);
    };
    let binding = resolve(engine).ok_or_else(|| engine_error(super::helpers::NO_BINDING))?;
    let ctx = binding.ctx();
    payload.target = StoredValue::from_variant(value, &ctx).map_err(engine_error)?;
    let Some(target_id) = payload.target.object_id() else {
        return Ok(Variant::Void);
    };
    let host = binding.engine();
    let target = Tjs2ValueId::from_raw(target_id as *mut c_void);
    if matches!(host.member(target, "window"), Ok(TjsValue::Object))
        && let Ok(owner) = host.retain_value_detached(&TjsValue::Object)
    {
        payload.owner = Some(owner);
    }
    Ok(Variant::Void)
}

/// The `SeparateLayerAdaptor` class.
fn separate_class(engine: *mut c_void) -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        (
            "SeparateLayerAdaptor",
            native_seam::instance::<SeparateInst>(move |payload, arguments, _objthis| {
                separate_ctor(engine, payload, arguments)
            }),
        ),
        (
            "clear",
            native_seam::refused_instance::<SeparateInst>(|_payload, _arguments, _objthis| {
                // `clear` releases the adaptor's private render state;
                // `targetLayer` and `absolute` are untouched.
                Ok(Variant::Void)
            }),
        ),
        (
            "assign",
            native_seam::refused_instance::<SeparateInst>(|_payload, _arguments, _objthis| {
                // `assign` copies another adaptor's managed render lists, none
                // of which is script-visible, and never overwrites
                // `targetLayer`.
                Ok(Variant::Void)
            }),
        ),
        (
            "layerTreeOwnerInterface",
            native_seam::refused_instance::<SeparateInst>(move |payload, _arguments, _objthis| {
                let binding =
                    resolve(engine).ok_or_else(|| engine_error(super::helpers::NO_BINDING))?;
                // An unset owner answers void; otherwise the result is the
                // owner's `layerTreeOwnerInterface` property.
                let Some(owner) = payload.owner.as_ref() else {
                    return Ok(Variant::Void);
                };
                let host = binding.engine();
                match host.member(owner.raw_id(), "layerTreeOwnerInterface") {
                    Ok(TjsValue::Object) => {
                        let interface =
                            host.retain_value_detached(&TjsValue::Object)
                                .map_err(|error| {
                                    engine_error(format!(
                                        "SeparateLayerAdaptor.layerTreeOwnerInterface: {error}"
                                    ))
                                })?;
                        retained_variant(host, &interface)
                    }
                    Ok(_) => Ok(Variant::Void),
                    Err(error) => Err(engine_error(format!(
                        "SeparateLayerAdaptor.layerTreeOwnerInterface: {error}"
                    ))),
                }
            }),
        ),
        (
            "absolute",
            writable_property::<SeparateInst>(
                |payload| Variant::Integer(payload.absolute),
                |payload, value| {
                    payload.absolute = integer(value, "SeparateLayerAdaptor.absolute")?;
                    Ok(())
                },
            ),
        ),
        (
            "targetLayer",
            native_seam::property::<SeparateInst>(
                move |payload| {
                    let binding =
                        resolve(engine).ok_or_else(|| engine_error(super::helpers::NO_BINDING))?;
                    payload
                        .target
                        .to_variant(&binding.ctx())
                        .map_err(engine_error)
                },
                Some(move |payload: &mut SeparateInst, value: &Variant| {
                    let binding =
                        resolve(engine).ok_or_else(|| engine_error(super::helpers::NO_BINDING))?;
                    payload.target =
                        StoredValue::from_variant(value, &binding.ctx()).map_err(engine_error)?;
                    Ok(Variant::Void)
                }),
                class_only,
            ),
        ),
        ("finalize", native_seam::finalizer()),
    ];
    instance_class(
        "SeparateLayerAdaptor",
        table,
        SeparateInst::default,
        move |payload: &mut SeparateInst, arguments| separate_ctor(engine, payload, arguments),
        None,
    )
}

/// The construction of a `D3DAdaptor`.
///
/// It requires a `Window`, a width, a height, a centre X and a centre Y; a
/// missing argument or a first argument that is not a `Window` raises.
fn d3d_ctor(
    engine: *mut c_void,
    payload: &mut D3DInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    let binding = resolve(engine).ok_or_else(|| engine_error(super::helpers::NO_BINDING))?;
    if arguments.len() < 5 {
        return Err(engine_error(
            "D3DAdaptor requires a Window, width, height, centerX and centerY",
        ));
    }
    let ctx = binding.ctx();
    let host = binding.engine();
    // SAFETY: the caller resolved the context from the installed binding.
    let services = unsafe { ctx.services() };
    if !matches!(arguments[0], Variant::Object(_)) {
        return Err(engine_error("must set Window object"));
    }
    let window = retained_argument(host, services, &arguments[0], "D3DAdaptor")?;
    match crate::CompatCtx::native_instance_id(host, window.raw_id(), &["Window"]) {
        Ok(Some(_)) => {}
        Ok(None) => return Err(engine_error("must set Window object")),
        Err(error) => return Err(engine_error(format!("D3DAdaptor: window lookup: {error}"))),
    }
    let mut size = [0i32; 4];
    for (slot, value) in size.iter_mut().zip(&arguments[1..5]) {
        *slot = integer(value, "D3DAdaptor")? as i32;
    }
    payload.size = (size[0], size[1]);
    Ok(Variant::Void)
}

/// The `D3DAdaptor` class.
fn d3d_class(engine: *mut c_void) -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        (
            "D3DAdaptor",
            native_seam::instance::<D3DInst>(move |payload, arguments, _objthis| {
                d3d_ctor(engine, payload, arguments)
            }),
        ),
        (
            "setPos",
            native_seam::refused_instance::<D3DInst>(|_payload, arguments, _objthis| {
                require(arguments, 2, "D3DAdaptor.setPos")?;
                Ok(Variant::Void)
            }),
        ),
        (
            "setSize",
            native_seam::refused_instance::<D3DInst>(move |payload, arguments, _objthis| {
                require(arguments, 2, "D3DAdaptor.setSize")?;
                payload.size = (
                    integer(&arguments[0], "D3DAdaptor.setSize")? as i32,
                    integer(&arguments[1], "D3DAdaptor.setSize")? as i32,
                );
                // The old render target goes with the old canvas size, so the
                // next draw starts from an empty target.
                let binding =
                    resolve(engine).ok_or_else(|| engine_error(super::helpers::NO_BINDING))?;
                release_render_target(payload, &binding.ctx());
                Ok(Variant::Void)
            }),
        ),
        (
            "setClearColor",
            native_seam::refused_instance::<D3DInst>(|payload, arguments, _objthis| {
                require(arguments, 1, "D3DAdaptor.setClearColor")?;
                payload.clear_color = integer(&arguments[0], "D3DAdaptor.setClearColor")? as i32;
                Ok(Variant::Void)
            }),
        ),
        (
            "setResizable",
            native_seam::refused_instance::<D3DInst>(|payload, arguments, _objthis| {
                require(arguments, 1, "D3DAdaptor.setResizable")?;
                payload.resizable = boolean(&arguments[0]);
                Ok(Variant::Void)
            }),
        ),
        (
            "removeAllTextures",
            native_seam::refused_instance::<D3DInst>(|_payload, _arguments, _objthis| {
                Ok(Variant::Void)
            }),
        ),
        (
            "removeAllBg",
            native_seam::refused_instance::<D3DInst>(|_payload, _arguments, _objthis| {
                Ok(Variant::Void)
            }),
        ),
        (
            "removeAllCaption",
            native_seam::refused_instance::<D3DInst>(|_payload, _arguments, _objthis| {
                Ok(Variant::Void)
            }),
        ),
        (
            "registerBg",
            native_seam::refused_instance::<D3DInst>(|_payload, _arguments, _objthis| {
                Ok(Variant::Void)
            }),
        ),
        (
            "registerCaption",
            native_seam::refused_instance::<D3DInst>(|_payload, _arguments, _objthis| {
                Ok(Variant::Void)
            }),
        ),
        (
            "unloadUnusedTextures",
            native_seam::refused_instance::<D3DInst>(|_payload, _arguments, _objthis| {
                Ok(Variant::Void)
            }),
        ),
        (
            "captureCanvas",
            native_seam::refused_instance::<D3DInst>(move |payload, arguments, _objthis| {
                let binding =
                    resolve(engine).ok_or_else(|| engine_error(super::helpers::NO_BINDING))?;
                let Some(layer) = arguments.first() else {
                    return Err(engine_error("D3DAdaptor.captureCanvas expects a Layer"));
                };
                if !matches!(layer, Variant::Object(_)) {
                    return Err(engine_error("D3DAdaptor.captureCanvas expects a Layer"));
                }
                let ctx = binding.ctx();
                let host = binding.engine();
                // SAFETY: the caller resolved the context from the installed binding.
                let services = unsafe { ctx.services() };
                let retained =
                    retained_argument(host, services, layer, "D3DAdaptor.captureCanvas")?;
                let destination =
                    match crate::CompatCtx::native_instance_id(host, retained.raw_id(), &["Layer"])
                    {
                        Ok(Some(id)) => id,
                        Ok(None) => {
                            return Err(engine_error(
                                "D3DAdaptor.captureCanvas expects a native Layer object",
                            ));
                        }
                        Err(error) => {
                            return Err(engine_error(format!("D3DAdaptor.captureCanvas: {error}")));
                        }
                    };
                // A canvas with no size leaves the result void.
                if payload.size.0 <= 0 || payload.size.1 <= 0 {
                    return Ok(Variant::Void);
                }
                // SAFETY: the host keeps the attached scene alive for the binding.
                let Some(scene) = (unsafe { ctx.services() }).scene() else {
                    return Err(engine_error(
                        "D3DAdaptor.captureCanvas: no scene is attached to the compat host",
                    ));
                };
                // SAFETY: the host keeps the attached scene alive for the binding.
                let scene = unsafe { &mut *scene };
                capture_render_target(payload, scene, destination).map_err(engine_error)?;
                // The capture hands the layer back to the script.
                Ok(layer.clone())
            }),
        ),
        (
            "visible",
            writable_property::<D3DInst>(
                |payload| flag(payload.visible),
                |payload, value| {
                    payload.visible = boolean(value);
                    Ok(())
                },
            ),
        ),
        (
            "alphaOpAdd",
            writable_property::<D3DInst>(
                |payload| flag(payload.alpha_op_add),
                |payload, value| {
                    payload.alpha_op_add = boolean(value);
                    Ok(())
                },
            ),
        ),
        (
            "canvasCaptureEnabled",
            writable_property::<D3DInst>(
                |payload| flag(payload.canvas_capture),
                |payload, value| {
                    payload.canvas_capture = boolean(value);
                    Ok(())
                },
            ),
        ),
        (
            "clearEnabled",
            writable_property::<D3DInst>(
                |payload| flag(payload.clear),
                |payload, value| {
                    payload.clear = boolean(value);
                    Ok(())
                },
            ),
        ),
        ("finalize", native_seam::finalizer()),
    ];
    instance_class(
        "D3DAdaptor",
        table,
        D3DInst::default,
        move |payload: &mut D3DInst, arguments| d3d_ctor(engine, payload, arguments),
        Some(Rc::new(move |payload: &mut D3DInst| {
            if let Some(binding) = resolve(engine) {
                release_render_target(payload, &binding.ctx());
            }
        })),
    )
}

/// The construction of a `SourceCache`.
fn source_ctor(
    payload: &mut SourceCacheInst,
    arguments: &[Variant],
) -> Result<Variant, ObjectError> {
    require(arguments, 2, "SourceCache")?;
    payload.size = integer(&arguments[1], "SourceCache")?;
    Ok(Variant::Void)
}

/// The `SourceCache` class.
fn source_cache_class() -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        (
            "SourceCache",
            native_seam::instance::<SourceCacheInst>(|payload, arguments, _objthis| {
                source_ctor(payload, arguments)
            }),
        ),
        (
            "loadSource",
            native_seam::refused_instance::<SourceCacheInst>(|payload, arguments, _objthis| {
                require(arguments, 2, "SourceCache.loadSource")?;
                payload.cached = true;
                Ok(Variant::Void)
            }),
        ),
        (
            "clearCache",
            native_seam::refused_instance::<SourceCacheInst>(|payload, _arguments, _objthis| {
                payload.cached = false;
                Ok(Variant::Void)
            }),
        ),
        (
            "bufLayer",
            read_only_property::<SourceCacheInst>("SourceCache.bufLayer", |_| Variant::Void),
        ),
        ("finalize", native_seam::finalizer()),
    ];
    instance_class(
        "SourceCache",
        table,
        SourceCacheInst::default,
        source_ctor,
        None,
    )
}

/// The `ObjSource` class.
fn obj_source_class() -> Rc<NativeClass> {
    let table: Vec<(&'static str, MemberFn)> = vec![
        (
            "ObjSource",
            native_seam::instance::<ObjSourceInst>(ignores_arguments),
        ),
        ("finalize", native_seam::finalizer()),
    ];
    instance_class(
        "ObjSource",
        table,
        ObjSourceInst::default,
        no_arguments,
        None,
    )
}

/// The class this plugin published under `name`.
pub(crate) fn seam_class(ctx: &CompatCtx, name: &str) -> Result<Rc<NativeClass>, ObjectError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let services = unsafe { ctx.services() };
    services
        .state::<MotionStore>()
        .class(name)
        .ok_or(ObjectError::InvalidObject)
}

/// A script object retained by its engine id, as a dispatch value.
pub(crate) fn object_dispatch(
    host: &Tjs2Engine,
    id: Tjs2ValueId,
) -> Result<Rc<dyn Dispatch>, ObjectError> {
    let duplicate = host
        .duplicate_retained(id)
        .map_err(|error| engine_error(format!("motionplayer: {error}")))?;
    let handle = CHandle::new(Rc::new(host.share()), duplicate)?;
    Ok(Rc::new(handle))
}

/// The instance `class` made for the script object `object`.
///
/// A compiled-VM proxy keeps the class-named member on the Rust receiver it
/// mirrors; that member carries the receiver the class indexed.
pub(crate) fn class_instance(
    class: &NativeClass,
    object: &Rc<dyn Dispatch>,
) -> Option<Rc<dyn NativeObject>> {
    if let Some(instance) = class.instance_for_lookup(Some(object.as_ref())) {
        return Some(instance);
    }
    if let Some(Variant::Object(closure)) = object.rust_member(&TjsString::from(class.name()))
        && let Some(receiver) = closure.objthis()
        && let Some(instance) = class.instance_for_lookup(Some(receiver.as_ref()))
    {
        return Some(instance);
    }
    None
}

/// Run `use` on the payload of the instance `class` made for a retained
/// object id.
pub(crate) fn with_instance_payload<T: 'static, R>(
    ctx: &CompatCtx,
    class_name: &str,
    raw: usize,
    use_payload: impl FnOnce(&mut T) -> R,
) -> Result<R, ObjectError> {
    let class = seam_class(ctx, class_name)?;
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let host = unsafe { ctx.engine() };
    let object = object_dispatch(host, Tjs2ValueId::from_raw(raw as *mut c_void))?;
    let instance = class_instance(&class, &object).ok_or(ObjectError::InvalidObject)?;
    let cell = instance
        .payload()
        .downcast_ref::<std::cell::RefCell<T>>()
        .ok_or(ObjectError::InvalidObject)?;
    let mut payload = cell
        .try_borrow_mut()
        .map_err(|_| engine_error(format!("motionplayer: the {class_name} instance is in use")))?;
    Ok(use_payload(&mut payload))
}

/// Publish a class built here and record it for the object-to-instance
/// resolver.
fn publish(ctx: &CompatCtx, class: Rc<NativeClass>) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let services = unsafe { ctx.services() };
    services.state::<MotionStore>().publish_class(&class);
    ctx.register_rust_class(class)
}

/// Register `Point`, `Circle`, `Rect`, `Quad` and `LayerGetter`.
pub(crate) fn register_geometry(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    crate::natives::point::register(ctx)?;
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let engine = unsafe { ctx.engine() }.raw() as *mut c_void;
    publish(ctx, circle_class())?;
    publish(ctx, rect_class())?;
    publish(ctx, quad_class())?;
    publish(ctx, layer_getter_class(engine))?;
    Ok(())
}

/// Register `SeparateLayerAdaptor`, `D3DAdaptor`, `SourceCache` and
/// `ObjSource`.
pub(crate) fn register_adaptors(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    // SAFETY: a `CompatCtx` exists only for a bound, live engine.
    let engine = unsafe { ctx.engine() }.raw() as *mut c_void;
    publish(ctx, separate_class(engine))?;
    publish(ctx, d3d_class(engine))?;
    publish(ctx, source_cache_class())?;
    publish(ctx, obj_source_class())?;
    Ok(())
}
