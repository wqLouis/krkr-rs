//! The disc-format sound classes `CDDASoundBuffer` and `MIDISoundBuffer`.
//!
//! Both classes publish the same playback surface. The playback methods check
//! their argument counts and otherwise do nothing; the properties report the
//! unloaded buffer's values. The two classes differ in `volume` (the CD-DA
//! getter leaves its result void, the MIDI getter answers zero), in their
//! class-named constructor and in `MIDISoundBuffer.midiOut`.
//!
//! The event members forward their dictionary to the action owner handed to
//! the constructor. No object owns a mixer channel, decoder or playback
//! device: the classes are constructed, queried and destroyed.

use std::cell::RefCell;
use std::rc::{Rc, Weak};

use tjs::native_seam::{self, MemberFn, NativeClass, NativeInstance, NativeObject};
use tjs::vm::runtime::object::{CustomObject, Dispatch, MemberFlags, ObjectError};
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};

use crate::{CompatCtx, CompatError};

/// The one member table this family publishes.
type MemberTable = Vec<(&'static str, MemberFn)>;

/// The two classes share every member except the constructor name and
/// `midiOut`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Cdda,
    Midi,
}

impl Kind {
    /// The script-visible class name.
    fn name(self) -> &'static str {
        match self {
            Self::Cdda => "CDDASoundBuffer",
            Self::Midi => "MIDISoundBuffer",
        }
    }
}

/// One disc-sound object: its class, action owner and a weak self handle.
struct DiscSoundInst {
    kind: Kind,
    owner: Option<Variant>,
    self_object: Option<Weak<dyn Dispatch>>,
}

impl DiscSoundInst {
    fn new(kind: Kind) -> Self {
        Self {
            kind,
            owner: None,
            self_object: None,
        }
    }
}

/// A native failure with the text a script sees.
fn engine_error(message: impl Into<String>) -> ObjectError {
    ObjectError::Engine(TjsString::from(message.into()))
}

/// The write a class object answers for an instance property.
fn class_only() -> ObjectError {
    ObjectError::CallNotServed
}

/// The payload cell an instance member works on.
fn payload_cell(instance: &dyn NativeObject) -> Result<&RefCell<DiscSoundInst>, ObjectError> {
    instance
        .payload()
        .downcast_ref::<RefCell<DiscSoundInst>>()
        .ok_or(ObjectError::InvalidObject)
}

/// Retain the constructor's action owner. A missing, null or scalar argument
/// leaves the empty owner the event members never call.
fn initialize(
    payload: &mut DiscSoundInst,
    arguments: &[Variant],
    self_object: Option<Rc<dyn Dispatch>>,
    name: &'static str,
) -> Result<(), ObjectError> {
    let self_object =
        self_object.ok_or_else(|| engine_error(format!("{name}: no object to bind")))?;
    payload.owner = match arguments.first() {
        Some(Variant::Object(closure)) if !closure.is_null() => {
            Some(Variant::Object(closure.clone()))
        }
        _ => None,
    };
    payload.self_object = Some(Rc::downgrade(&self_object));
    Ok(())
}

/// The event dictionary handed to an action: a dictionary carrying `type`,
/// `target` and, when the action takes one, its own member.
fn action_event(
    event_type: &str,
    target: Option<&Rc<dyn Dispatch>>,
    member: Option<(&str, &Variant)>,
) -> Result<Variant, ObjectError> {
    let event: Rc<dyn Dispatch> = Rc::new(CustomObject::new([TjsString::from("Dictionary")]));
    event.prop_set(
        &TjsString::from("type"),
        MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY,
        &Variant::String(TjsString::from(event_type)),
        Some(event.as_ref()),
    )?;
    if let Some(target) = target {
        event.prop_set(
            &TjsString::from("target"),
            MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY,
            &Variant::Object(Closure::bound(Rc::clone(target))),
            Some(event.as_ref()),
        )?;
    }
    if let Some((name, value)) = member {
        event.prop_set(
            &TjsString::from(name),
            MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY,
            value,
            Some(event.as_ref()),
        )?;
    }
    Ok(Variant::Object(Closure::bound(event)))
}

/// One action member's event shape.
struct ActionSpec {
    what: &'static str,
    arg_member: Option<&'static str>,
    required_args: usize,
}

/// Forward one event to the construction owner's `action` member.
///
/// Without an owner the argument count is not checked: the check sits inside
/// the owner branch. A failed dispatch is logged; the call still answers void.
fn forward_action(
    payload: &DiscSoundInst,
    arguments: &[Variant],
    spec: ActionSpec,
) -> Result<Variant, ObjectError> {
    let Some(Variant::Object(owner)) = payload.owner.as_ref() else {
        return Ok(Variant::Void);
    };
    if arguments.len() < spec.required_args {
        return Err(engine_error(format!(
            "disc sound.{}: needs {} argument(s)",
            spec.what, spec.required_args
        )));
    }
    let target = payload.self_object.as_ref().and_then(|weak| weak.upgrade());
    let member = spec
        .arg_member
        .and_then(|name| arguments.first().map(|value| (name, value)));
    let event = action_event(spec.what, target.as_ref(), member)?;
    let Some(object) = owner.object().cloned() else {
        return Ok(Variant::Void);
    };
    if !object.is_valid() {
        return Ok(Variant::Void);
    }
    if let Err(error) = object.func_call(
        &TjsString::from("action"),
        Some(&[event]),
        Some(object.as_ref()),
    ) {
        log::warn!("disc sound.{}: action dispatch failed: {error}", spec.what);
    }
    Ok(Variant::Void)
}

/// An inert property write: the value is accepted and nothing changes.
fn inert_set(_payload: &mut DiscSoundInst, _value: &Variant) -> Result<Variant, ObjectError> {
    Ok(Variant::Void)
}

/// `status` has no setter in either class.
fn read_only(_payload: &mut DiscSoundInst, _value: &Variant) -> Result<Variant, ObjectError> {
    Err(engine_error("disc sound.status cannot be written"))
}

/// Install the class-named constructor on an object. A subclass receiver gets
/// an instance indexed under its own identity, so its base call reaches it.
fn install_constructor(
    class: &Rc<NativeClass>,
    receiver: &Rc<dyn Dispatch>,
    name: &'static str,
) -> Result<(), ObjectError> {
    let weak = Rc::downgrade(receiver);
    class.install_named_constructor(receiver, move |arguments, instance| {
        let cell = payload_cell(instance.as_ref())?;
        let mut payload = cell.borrow_mut();
        initialize(&mut payload, arguments, weak.upgrade(), name)?;
        Ok(Variant::Void)
    })
}

/// The one class object and member table this class publishes.
fn disc_class(kind: Kind) -> Rc<NativeClass> {
    let name = kind.name();
    let mut table: MemberTable = vec![
        (
            name,
            native_seam::instance(move |payload: &mut DiscSoundInst, arguments, _objthis| {
                let self_object = payload.self_object.as_ref().and_then(|weak| weak.upgrade());
                initialize(payload, arguments, self_object, name)?;
                Ok(Variant::Void)
            }),
        ),
        (
            "open",
            native_seam::instance(|_payload: &mut DiscSoundInst, arguments, _objthis| {
                if arguments.is_empty() {
                    return Err(engine_error("open: a storage name or CD track is required"));
                }
                Ok(Variant::Void)
            }),
        ),
        (
            "play",
            native_seam::instance(|_: &mut DiscSoundInst, _arguments, _objthis| Ok(Variant::Void)),
        ),
        (
            "stop",
            native_seam::instance(|_: &mut DiscSoundInst, _arguments, _objthis| Ok(Variant::Void)),
        ),
        (
            "fade",
            native_seam::instance(|_payload: &mut DiscSoundInst, arguments, _objthis| {
                if arguments.len() < 2 {
                    return Err(engine_error("fade(to, timeMs[, delayMs])"));
                }
                Ok(Variant::Void)
            }),
        ),
        (
            "stopFade",
            native_seam::instance(|_: &mut DiscSoundInst, _arguments, _objthis| Ok(Variant::Void)),
        ),
        (
            "onStatusChanged",
            native_seam::instance(|payload: &mut DiscSoundInst, arguments, _objthis| {
                forward_action(
                    payload,
                    arguments,
                    ActionSpec {
                        what: "onStatusChanged",
                        arg_member: Some("status"),
                        required_args: 1,
                    },
                )
            }),
        ),
        (
            "onFadeCompleted",
            native_seam::instance(|payload: &mut DiscSoundInst, arguments, _objthis| {
                forward_action(
                    payload,
                    arguments,
                    ActionSpec {
                        what: "onFadeCompleted",
                        arg_member: None,
                        required_args: 0,
                    },
                )
            }),
        ),
        (
            "position",
            native_seam::property::<DiscSoundInst>(
                |_payload| Ok(Variant::Void),
                Some(inert_set),
                class_only,
            ),
        ),
        (
            "paused",
            native_seam::property::<DiscSoundInst>(
                |_payload| Ok(Variant::Void),
                Some(inert_set),
                class_only,
            ),
        ),
        (
            "totalTime",
            native_seam::property::<DiscSoundInst>(
                |_payload| Ok(Variant::Void),
                Some(inert_set),
                class_only,
            ),
        ),
        (
            "looping",
            native_seam::property::<DiscSoundInst>(
                |_payload| Ok(Variant::Void),
                Some(inert_set),
                class_only,
            ),
        ),
        (
            "volume",
            native_seam::property::<DiscSoundInst>(
                move |payload| {
                    if payload.kind == Kind::Midi {
                        Ok(Variant::Integer(0))
                    } else {
                        Ok(Variant::Void)
                    }
                },
                Some(inert_set),
                class_only,
            ),
        ),
        (
            "volume2",
            native_seam::property::<DiscSoundInst>(
                |_payload| Ok(Variant::Integer(0)),
                Some(inert_set),
                class_only,
            ),
        ),
        (
            "status",
            native_seam::property::<DiscSoundInst>(
                |_payload| Ok(Variant::String(TjsString::from("unload"))),
                Some(read_only),
                class_only,
            ),
        ),
        ("finalize", native_seam::finalizer()),
    ];
    if kind == Kind::Midi {
        table.push((
            "midiOut",
            native_seam::instance(|_payload: &mut DiscSoundInst, arguments, _objthis| {
                if arguments.is_empty() {
                    return Err(engine_error("MIDISoundBuffer.midiOut(data)"));
                }
                Ok(Variant::Void)
            }),
        ));
    }
    let class = NativeClass::new(
        name,
        Rc::new(()),
        table,
        Some(Rc::new(move |class, arguments| {
            let instance = NativeInstance::new(class, name, DiscSoundInst::new(kind));
            let receiver: Rc<dyn Dispatch> = instance.clone();
            install_constructor(class, &receiver, name)?;
            {
                let cell = payload_cell(instance.as_ref())?;
                let mut payload = cell.borrow_mut();
                initialize(&mut payload, arguments, Some(Rc::clone(&receiver)), name)?;
            }
            Ok(Variant::Object(Closure::bound(receiver)))
        })),
    );
    class.set_base_constructor(move |class, receiver| {
        let instance = NativeInstance::new(class, name, DiscSoundInst::new(kind));
        let native: Rc<dyn NativeObject> = instance.clone();
        class.index_for(receiver.as_ref(), &native);
        install_constructor(class, receiver, name)?;
        Ok(Some(instance))
    });
    class
}

/// Publish the two disc-sound classes through the Rust member tables.
pub fn register(ctx: &mut CompatCtx) -> Result<(), CompatError> {
    ctx.register_rust_class(disc_class(Kind::Cdda))?;
    ctx.register_rust_class(disc_class(Kind::Midi))
}
