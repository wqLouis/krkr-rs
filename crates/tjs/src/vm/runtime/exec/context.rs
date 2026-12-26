//! The context objects: a code context as the object a receiver is taken from.
//!
//! A context is not only a code stream. The functions a block declares become
//! members of an object, a declared class is an object whose members are its
//! methods, and a call reaches one through the object surface like any other
//! member. This module is that object: [`ContextObject`] is a dispatch object
//! over a [`Code`] and a member store, and the four instructions here are what
//! build and rebind it.
//!
//! # The chain
//!
//! A class answers the members its own store holds and no others: a name its
//! store does not hold is answered by its base classes, which the front end
//! compiles into the class's super-class proxy. Running that proxy is running
//! code, so the walk lives on the machine ([`super::super_class`]) and this
//! surface answers the store alone. A function context has no chain to begin
//! with: a nested function sees its own registers, its receiver and the global
//! object, and nothing of the context that declared it. Chaining a function's
//! store into its parent's would be a lexical capture, which the language does
//! not have.
//!
//! The links to the parent and to the proxy are set after the objects are made,
//! because a context is built before the proxy and the context that holds it.
//! The parent link is weak: a parent's members hold its children, so a strong
//! link would close a cycle and keep the whole block alive as long as one of
//! its contexts is. The proxy link is strong, and the proxy's own parent link
//! is the weak one, so the pair closes no cycle either.
//!
//! # What the four instructions do
//!
//! | instruction | what it does |
//! |---|---|
//! | `GLOBAL %d` | names the machine's global object in a register |
//! | `CHGTHIS %c %o` | rebinds the closure in `%c` so its receiver is `%o` |
//! | `REGMEMBER` | publishes the context's own members onto the frame's receiver, rebinding each one's receiver to it |
//! | `ADDCI %o %v` | adds `%v` to the object `%o`'s class names |
//!
//! `CHGTHIS` is what makes a declared function a method: a receiver is a
//! property of the closure, so rebinding it is enough to change what the
//! function sees as `this`, including inside a block it calls.
//!
//! # The call
//!
//! A context is code, so a call of one is not a member surface's to answer: the
//! code needs a frame, the receiver as a value, and the machine that runs it.
//! [`Dispatch::context`] is how the caller finds the context it asks about, and
//! the machine runs the body — an unnamed call with the receiver the call hands
//! over, and a named call as the member the name reaches. A construction is the
//! machine's as well: it makes the object, runs the code in it and answers the
//! object, which is what [`ContextObject::construct`] is. This module therefore
//! runs no code itself, and its own surface is the member store, the class names
//! and the accessor pair a property declares.
//!
//! # The property
//!
//! A property declaration compiles to a context of its own kind whose two children
//! are the getter and the setter, and the block's relations name the pair as
//! context indices. The pair is resolved to the contexts it names once every
//! context exists and is held on the property's object ([`PropertyAccessors`]);
//! running an accessor is running code, so the machine runs it, at the null member
//! name the language reads and writes a property object through.
//!
//! # The construction
//!
//! A class is what a construction makes an object of, so [`ContextObject::construct`]
//! is the one entry a `new` takes on a context. The object it makes is the
//! instance: the class's own code runs in it, which is what gives it the class
//! names, the members the class carries and the values of the class's body, and
//! the member the class is named after then runs in it as the constructor. A
//! context that is not a class is not a constructor, and answers the refusal a
//! value that cannot be constructed answers.

use std::cell::RefCell;
use std::rc::{Rc, Weak};

use crate::vm::codegen::context::{ContextType, SourcePos};
use crate::vm::runtime::cache::MemberSite;
use crate::vm::runtime::object::{CustomObject, Dispatch, MemberFlags, ObjectError};
use crate::vm::runtime::string::TjsString;
use crate::vm::runtime::variant::{Closure, Target, Variant};

use super::Fault;
use super::Machine;
use super::frame::{Argv, Code, Frame};
use super::instruction::Slot;
use super::source::{FrameSource, ScriptText};
use super::super_class::{MemberFault, SuperClass};
use super::throw::Unwind;

/// `%d = global`: the machine's global object, as a value.
pub fn global(
    frame: &mut Frame,
    global: Option<&Rc<dyn Dispatch>>,
    dst: Slot,
) -> Result<(), Unwind> {
    let object = match global {
        Some(global) => global.clone(),
        None => return Err(Fault::Broken("the machine has no global object to name").into()),
    };
    let value = Variant::Object(Closure::new(object));
    frame.store(dst, value);
    Ok(())
}

/// `%t`: the object a register holds, with the receiver another register names.
pub fn change_this(frame: &mut Frame, target: Slot, receiver: Slot) -> Result<(), Unwind> {
    let value = frame.slot(receiver);
    // the explicit receiver is converted to an object before the closure is
    // rebound: a value with no object form fails here, before any member runs
    let new = match value {
        Variant::Object(closure) => closure.object().cloned(),
        value => return Err(super::throw::conversion_refused("Object", value)),
    };
    let value = frame.slot(target).clone();
    match &value {
        Variant::Object(closure) => {
            let rebound = Variant::Object(closure.rebind(new));
            frame.store(target, rebound);
            Ok(())
        }
        _ => Err(super::throw::conversion_refused("Object", &value)),
    }
}

/// `%t.addClassName(%n)`: the class name a register holds is added to the object
/// another register holds.
pub fn add_class_name(frame: &mut Frame, target: Slot, name: Slot) -> Result<(), Unwind> {
    let value = frame.slot(name).clone();
    let named = frame.slot(target).clone();
    let object = match &named {
        Variant::Object(closure) => closure.object().cloned(),
        _ => None,
    };
    let object = match object {
        Some(object) => object,
        None => {
            return Err(super::throw::conversion_refused("Object", &named));
        }
    };
    // a void names the empty class, which is what the engine's null string
    // becomes; every other value must already be a text, because the name is
    // read without converting an integer, a real, an octet or an object
    let name = match &value {
        Variant::Void => TjsString::new(),
        Variant::String(text) => text.clone(),
        Variant::Integer(_) | Variant::Real(_) | Variant::Octet(_) | Variant::Object(_) => {
            return Err(super::throw::conversion_refused(
                Target::Text.name(),
                &value,
            ));
        }
    };
    object.add_class_name(&name).map_err(Unwind::from)
}

/// Publishes the context's members onto the frame's receiver.
pub fn publish_members(context: Option<&ContextObject>, frame: &mut Frame) -> Result<(), Unwind> {
    match context {
        Some(context) => publish(context, frame),
        None => Err(Fault::Broken("a member registration runs with no context object").into()),
    }
}

/// Publishes a context's members onto the frame's receiver.
///
/// Every member that is not static is written onto the receiver, and a member
/// whose value is an object has its receiver rebound to the destination, so a
/// class's functions become the instance's methods. The walk ignores properties:
/// it publishes the values, not what a property would answer. A receiver with
/// its missing handler enabled sees an absent member's write through that
/// handler before the member is defined.
fn publish(context: &ContextObject, frame: &mut Frame) -> Result<(), Unwind> {
    let destination = match frame.receiver() {
        Some(destination) => destination,
        None => {
            return Err(
                Fault::Broken("a member registration names no object to publish onto").into(),
            );
        }
    };
    let mut failure = None;
    context
        .enum_members(MemberFlags::IGNORE_PROPERTY, &mut |name, flags, value| {
            if flags & MemberFlags::STATIC.bits() != 0 {
                return true;
            }
            let copied = match value {
                Variant::Object(closure) => {
                    Variant::Object(closure.rebind(Some(destination.clone())))
                }
                other => other.clone(),
            };
            match destination.prop_set(
                name,
                MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY,
                &copied,
                Some(destination.as_ref()),
            ) {
                Ok(()) => true,
                Err(error) => {
                    failure = Some(error);
                    false
                }
            }
        })
        .map_err(Unwind::from)?;
    match failure {
        Some(error) => Err(Unwind::from(error)),
        None => Ok(()),
    }
}

/// The accessor pair a property declaration links to its context.
///
/// A property object answers the null member name with this pair: a read runs the
/// getter, a write runs the setter, and an operation the property declares no
/// accessor for is the language's access denial. Either accessor may be absent.
#[derive(Debug)]
pub struct PropertyAccessors {
    /// The context a read of the property runs.
    pub getter: Option<Rc<ContextObject>>,
    /// The context a write of the property runs.
    pub setter: Option<Rc<ContextObject>>,
}

/// The object one code context is.
///
/// It answers the members its store holds and, for a class, its parent's, and it
/// answers its own name and its parents' for a question about classes. It is also
/// code: [`Dispatch::context`] answers the context itself, and the machine runs
/// the code, because a call of it needs a frame this surface cannot be handed.
pub struct ContextObject {
    /// The code the context runs.
    code: Code,
    /// What kind of context it is.
    kind: ContextType,
    /// The name of the context: a class's name is the name an instance answers
    /// to.
    name: TjsString,
    /// The context that holds it.
    ///
    /// The link is weak, because a parent's members hold its children: a strong
    /// link would close a cycle, and every context of a block would then live as
    /// long as one of them. The block owns every context it built, so the link
    /// answers for as long as the block does.
    parent: RefCell<Option<Weak<ContextObject>>>,
    /// The members the context publishes: the functions it declares and, for a
    /// class, the members its body installs.
    members: CustomObject,
    /// The class names added to the context after it was built.
    ///
    /// The chain a class answers to is this, then the context's own name, then
    /// its parent's; a name added here is a name an instance of the class
    /// answers to.
    added: RefCell<Vec<TjsString>>,
    /// The places in the script its code positions came from.
    source_positions: Rc<[SourcePos]>,
    /// The script the context was compiled from.
    ///
    /// It is set when the block is run, and it outlives the block: a declared
    /// function can be called after the script that declared it has finished.
    script: RefCell<Option<Rc<ScriptText>>>,
    /// The proxy that evaluates the class's base classes, and the places in it
    /// they are evaluated at.
    ///
    /// Only a class carries one, and only while it declares a base class.
    super_class: RefCell<Option<Rc<SuperClass>>>,
    /// The accessor pair the property declares.
    ///
    /// Only a property carries one. The block's relations name the getter and
    /// the setter as contexts, and the pair is made once every context exists.
    accessors: RefCell<Option<Rc<PropertyAccessors>>>,
    /// The object's own handle, once the code that made the `Rc` sets it.
    this: RefCell<Option<Weak<ContextObject>>>,
}

impl ContextObject {
    /// A context object of the given kind, holding the given code.
    pub fn new(code: Code, kind: ContextType, name: impl Into<TjsString>) -> Self {
        Self {
            code,
            kind,
            name: name.into(),
            parent: RefCell::new(None),
            members: CustomObject::new(Vec::new()),
            added: RefCell::new(Vec::new()),
            source_positions: Rc::from(Vec::new()),
            script: RefCell::new(None),
            super_class: RefCell::new(None),
            accessors: RefCell::new(None),
            this: RefCell::new(None),
        }
    }

    /// Gives the context the places in the script its code positions came from.
    pub(crate) fn with_source_positions(mut self, positions: Vec<SourcePos>) -> Self {
        self.source_positions = Rc::from(positions);
        self
    }

    /// Binds the script the context was compiled from.
    pub(crate) fn bind_text(&self, text: Rc<ScriptText>) {
        *self.script.borrow_mut() = Some(text);
    }

    /// The places in the script the context's code positions came from.
    pub(crate) fn source_positions(&self) -> &[SourcePos] {
        &self.source_positions
    }

    /// The script and positions a frame of this context can be placed with.
    pub(crate) fn frame_source(&self) -> Option<FrameSource> {
        let script = self.script.borrow().as_ref().cloned()?;
        Some(FrameSource::new(script, Rc::clone(&self.source_positions)))
    }

    /// Gives the context its own handle.
    pub(crate) fn set_self(&self, this: &Rc<ContextObject>) {
        *self.this.borrow_mut() = Some(Rc::downgrade(this));
        let owner: Rc<dyn Dispatch> = this.clone();
        self.members.set_owner_handle(&owner);
    }

    /// Makes `parent` the context that holds this one.
    ///
    /// A context is built before the context that holds it, so the link is made
    /// after both objects exist.
    pub fn set_parent(&self, parent: &Rc<ContextObject>) {
        *self.parent.borrow_mut() = Some(Rc::downgrade(parent));
    }

    /// Makes the class answer its base classes through `super_class`.
    ///
    /// The proxy is a context of its own, so the link is made once both objects
    /// exist.
    pub(crate) fn set_super_class(&self, super_class: SuperClass) {
        *self.super_class.borrow_mut() = Some(Rc::new(super_class));
    }

    /// The base classes of this class, while it declares one.
    pub fn super_class(&self) -> Option<Rc<SuperClass>> {
        self.super_class.borrow().clone()
    }

    /// Gives the property the accessor pair it declares.
    ///
    /// The pair is the block's relation resolved to the contexts it names, so it
    /// is made once every context exists.
    pub(crate) fn set_accessors(&self, accessors: PropertyAccessors) {
        *self.accessors.borrow_mut() = Some(Rc::new(accessors));
    }

    /// The accessor pair of the property, while the context is one.
    ///
    /// The pair is cloned out, so a caller may run an accessor while this object
    /// is borrowed shared.
    pub fn accessors(&self) -> Option<Rc<PropertyAccessors>> {
        self.accessors.borrow().clone()
    }

    /// The context that holds this one, while it is alive.
    pub fn parent(&self) -> Option<Rc<ContextObject>> {
        self.parent.borrow().as_ref().and_then(Weak::upgrade)
    }

    /// The code the context runs.
    pub fn code(&self) -> &Code {
        &self.code
    }

    /// The kind of the context.
    pub fn kind(&self) -> ContextType {
        self.kind
    }

    /// The name of the context.
    pub fn name(&self) -> &TjsString {
        &self.name
    }

    /// Stores a member the context publishes.
    pub fn define(&self, name: &TjsString, value: Variant) -> Result<(), ObjectError> {
        self.members
            .prop_set(name, MemberFlags::ENSURE, &value, None)
    }

    /// The members the context publishes, for the block builder to fill.
    pub fn members(&self) -> &CustomObject {
        &self.members
    }

    /// Constructs an instance of this class.
    ///
    /// A class constructs in three steps: it makes an object, runs its own code
    /// in it, and calls the member it is named after in that object. The code is
    /// what gives the object the class names it answers to, publishes the members
    /// the class carries and runs the statements of the class's body; the member
    /// the class is named after is the constructor, and it runs with the new
    /// object as its `this`. The answer is the object the class made, whatever
    /// the constructor answered.
    ///
    /// # Errors
    ///
    /// The refusal for a value that is not a class, and any raise the class's own
    /// code or its constructor made.
    pub fn construct(&self, machine: &Machine, argv: &[Variant]) -> Result<Variant, Unwind> {
        self.construct_from(machine, Argv::values(argv))
    }

    /// Constructs an instance of this class from the arguments a call hands over.
    ///
    /// A call instruction hands a listed argument list as a view of the caller's
    /// registers, so the class's own code and its constructor read the values
    /// where they lie instead of from a list gathered for them.
    pub(crate) fn construct_from(
        &self,
        machine: &Machine,
        argv: Argv<'_>,
    ) -> Result<Variant, Unwind> {
        if self.kind != ContextType::Class {
            return Err(super::Raise::NotCallable.into());
        }
        let made = Rc::new(CustomObject::new(Vec::new()));
        made.set_self(&made);
        let instance: Rc<dyn Dispatch> = made;
        // the class's own code, in the object it made: the class names, the
        // members the class carries, and the statements of its body
        machine.call_context(self, Some(instance.clone()), Argv::values(&[]))?;
        // the constructor is the member the class is named after, and it runs in
        // the object the class made; a class that declares none takes the one a
        // base class declares
        match machine.member_get(
            self,
            self.name(),
            MemberFlags::IGNORE_PROPERTY,
            Some(&instance),
            None,
        ) {
            Ok(constructor) => call_constructor(machine, &constructor.value, &instance, argv)?,
            // a class that declares no constructor is constructible: the object
            // is made, and there is no code left to run
            Err(MemberFault::Surface(
                ObjectError::MemberNotFound | ObjectError::MemberMustExist,
            )) => {}
            Err(MemberFault::Surface(error)) => return Err(error.into()),
            Err(MemberFault::Raised(unwind)) => return Err(unwind),
        }
        Ok(Variant::Object(Closure::bound(instance)))
    }

    /// The context a class-name lookup continues into.
    ///
    /// Only a class and the proxy that holds a class's super class continue into
    /// their parent. A function does not, because a function that could read its
    /// declarer's members would be a capture, and the language has none.
    fn continuation(&self) -> Option<Rc<ContextObject>> {
        match self.kind {
            ContextType::Class | ContextType::SuperClassGetter => self.parent(),
            _ => None,
        }
    }

    /// The class names the context answers to, its own first and then its
    /// parents'.
    fn chain(&self) -> Vec<TjsString> {
        let mut names = Vec::new();
        if self.kind == ContextType::Class && !self.name.is_empty() {
            names.push(self.name.clone());
        }
        names.extend(self.added.borrow().iter().cloned());
        if let Some(parent) = self.continuation() {
            names.extend(parent.chain());
        }
        names
    }
}

impl Dispatch for ContextObject {
    fn owned_handle(&self) -> Option<Rc<dyn Dispatch>> {
        let this = self.this.borrow().as_ref()?.upgrade()?;
        Some(this as Rc<dyn Dispatch>)
    }

    fn object_id(&self) -> Option<u64> {
        self.members.object_id()
    }

    fn mirror_generation(&self) -> Option<u64> {
        self.members.mirror_generation()
    }

    fn mirror_changes(
        &self,
        generation: u64,
    ) -> Result<Option<(u64, Vec<(TjsString, Variant)>)>, ObjectError> {
        self.members.mirror_changes(generation)
    }

    /// Reads a member from the context's own store.
    ///
    /// A class's base classes are not read here: their proxies are code, and
    /// the machine that runs code reads them ([`super::super_class`]).
    fn prop_get(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.members.prop_get(name, flags, objthis)
    }

    fn prop_set(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.members.prop_set(name, flags, value, objthis)
    }

    /// Writes a member of the context's own store, and answers the property
    /// object it holds when the write belongs to it.
    ///
    /// A class's base classes take no write here either: the write a base class
    /// takes is the machine's ([`super::super_class`]).
    fn prop_set_through(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Option<Closure>, ObjectError> {
        self.members.prop_set_through(name, flags, value, objthis)
    }

    fn prop_set_through_with(
        &self,
        site: Option<&MemberSite>,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Option<Closure>, ObjectError> {
        self.members
            .prop_set_through_with(site, name, flags, value, objthis)
    }

    fn delete_member(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.members.delete_member(name, flags, objthis)
    }

    fn enum_members(
        &self,
        flags: MemberFlags,
        callback: &mut dyn FnMut(&TjsString, u32, &Variant) -> bool,
    ) -> Result<(), ObjectError> {
        self.members.enum_members(flags, callback)
    }

    fn is_instance_of(
        &self,
        class: &TjsString,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<bool, ObjectError> {
        if class.eq_str("Object") {
            return Ok(true);
        }
        let intrinsic = match self.kind {
            ContextType::Function | ContextType::ExprFunction => Some("Function"),
            ContextType::Property => Some("Property"),
            ContextType::Class => Some("Class"),
            ContextType::TopLevel
            | ContextType::PropertySetter
            | ContextType::PropertyGetter
            | ContextType::SuperClassGetter => None,
        };
        if intrinsic.is_some_and(|name| class.eq_str(name)) {
            return Ok(true);
        }
        // A class object names its class but is not an instance of it, nor of
        // the classes it extends. Only a name explicitly added to it joins
        // this question.
        if self.kind == ContextType::Class {
            return Ok(self.added.borrow().contains(class));
        }
        Ok(self.chain().iter().any(|name| name == class))
    }

    fn class_names(&self) -> Vec<TjsString> {
        self.chain()
    }

    /// A name added to the context joins its chain, which is the list both
    /// readers of class names walk.
    fn add_class_name(&self, name: &TjsString) -> Result<(), ObjectError> {
        self.added.borrow_mut().push(name.clone());
        Ok(())
    }

    fn text_type(&self) -> Option<TjsString> {
        self.members.text_type()
    }

    fn set_object_type(&self, text: Option<TjsString>) -> Result<(), ObjectError> {
        self.members.set_object_type(text)
    }

    fn set_class_display(&self, name: &TjsString) -> Result<(), ObjectError> {
        self.members.set_class_display(name)
    }

    fn set_call_missing(&self) -> Result<(), ObjectError> {
        self.members.set_call_missing()
    }

    fn func_member(
        &self,
        name: &TjsString,
        objthis: Option<&dyn Dispatch>,
    ) -> Option<Result<Variant, ObjectError>> {
        self.members.func_member(name, objthis)
    }

    /// Calls the context through the machine whose call is dispatching.
    ///
    /// A call that names a member reaches the member the name finds, with the
    /// class's base classes and the missing handler answering as they do for a
    /// read; a call that names none runs the context's own code with the
    /// receiver the call hands it.
    fn func_call(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        if !self.members.is_valid() {
            return Err(ObjectError::InvalidObject);
        }
        if name.is_empty() {
            match self.kind {
                ContextType::Property => return Err(ObjectError::InvalidType),
                ContextType::SuperClassGetter => return Ok(Variant::Void),
                ContextType::TopLevel
                | ContextType::Function
                | ContextType::ExprFunction
                | ContextType::PropertySetter
                | ContextType::PropertyGetter
                | ContextType::Class => {}
            }
        }
        let arguments = argv.unwrap_or(&[]);
        let owned_receiver = objthis.and_then(Dispatch::owned_handle);
        let can_call_on_machine = objthis.is_none() || owned_receiver.is_some();
        if can_call_on_machine && let Some(handle) = self.owned_handle() {
            let value = Variant::Object(Closure::new(handle));
            if let Some(answer) = super::call::with_active_machine(|machine| {
                super::call::call_named_error(
                    machine,
                    &value,
                    name,
                    arguments,
                    owned_receiver.as_ref(),
                    true,
                )
            }) {
                return answer;
            }
        }
        if !name.is_empty() {
            return self.members.func_call(name, argv, objthis);
        }
        Err(ObjectError::CallNotServed)
    }

    fn is_valid(&self) -> bool {
        self.members.is_valid()
    }

    fn invalidate(&self) -> bool {
        self.members.invalidate()
    }

    /// A context is code: the caller that has a machine runs its body, and this
    /// surface has neither the frame nor the raise for it.
    fn context(&self) -> Option<&ContextObject> {
        Some(self)
    }
}

impl std::fmt::Debug for ContextObject {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ContextObject")
            .field("kind", &self.kind.name())
            .field("name", &self.name)
            .finish()
    }
}

/// Calls the constructor of a construction with the receiver its closure
/// carries, or the construction's object when the closure carries none.
///
/// The answer is dropped, because a construction answers the object it made and
/// not what its constructor answered. A value that cannot be called is not a
/// failure of the construction, and a call that fails before it runs carries its
/// error back only as the engine's own returned status; a raise out of the
/// constructor's own code does travel, because it is the code's failure and not
/// the reach's.
fn call_constructor(
    machine: &Machine,
    constructor: &Variant,
    instance: &Rc<dyn Dispatch>,
    argv: Argv<'_>,
) -> Result<(), Unwind> {
    let Variant::Object(closure) = constructor else {
        return Ok(());
    };
    let Some(object) = closure.object() else {
        return Ok(());
    };
    if let Some(context) = object.context() {
        // a property is not code a call runs: a read of it is the value it stands for
        if context.kind() == ContextType::Property {
            return Ok(());
        }
        let receiver = closure
            .objthis()
            .cloned()
            .unwrap_or_else(|| Rc::clone(instance));
        return machine
            .call_context(context, Some(receiver), argv)
            .map(|_answer| ());
    }
    let mut arguments = Vec::with_capacity(argv.len());
    argv.gathered(&mut arguments).map_err(Unwind::from)?;
    let empty = TjsString::new();
    // The constructor's value takes the call itself: a native function or another
    // callable object runs with the closure's receiver, or the construction's
    // object when it carries none. The call's returned status is not the
    // construction's, as the engine drops the constructor's result.
    let _ = super::call::call_named(
        machine,
        constructor,
        &empty,
        &arguments,
        Some(instance),
        false,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::codegen::opcode::vm;

    fn text(value: &str) -> TjsString {
        TjsString::from(value)
    }

    fn same(left: &Variant, right: &Variant) -> bool {
        crate::vm::runtime::exec::op::discern_equals(left, right)
    }

    fn context(kind: ContextType, name: &str) -> Rc<ContextObject> {
        Rc::new(ContextObject::new(Code::default(), kind, name))
    }

    fn register(number: i32) -> i32 {
        crate::vm::codegen::opcode::vm_reg_addr(number)
    }

    fn code_of(words: Vec<i32>, data: Vec<Variant>) -> Code {
        Code {
            code: words,
            data,
            variable_reserve_count: 2,
            max_frame_count: 4,
            ..Code::default()
        }
        .decoded()
        .expect("the stream decodes")
    }

    /// A context answers the members it publishes
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.cpp:886-949`,
    /// `RegisterFunction`).
    #[test]
    fn a_context_answers_its_own_members() {
        let object = context(ContextType::Class, "C");
        object
            .define(&text("v"), Variant::Integer(7))
            .expect("the member is stored");
        let read = object
            .prop_get(&text("v"), MemberFlags::NONE, None)
            .expect("the member is there");
        assert!(same(&read, &Variant::Integer(7)));
        assert!(matches!(
            object.prop_get(&text("nope"), MemberFlags::NONE, None),
            Err(ObjectError::MemberNotFound)
        ));
    }

    /// A context's own surface answers its own store only: the context that
    /// declares it is not a member chain, and a nested function does not read
    /// its declarer's members either — the language has no capture. A class's
    /// base classes are read by running their proxy, which this surface has no
    /// machine for (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1276-1312`,
    /// `reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2843-2851`).
    #[test]
    fn a_context_answers_its_own_store_and_no_declarers() {
        let declarer = context(ContextType::Class, "Base");
        declarer
            .define(&text("v"), Variant::Integer(1))
            .expect("the member is stored");
        let child = Rc::new(ContextObject::new(
            Code::default(),
            ContextType::Class,
            "Child",
        ));
        child.set_parent(&declarer);
        assert!(
            matches!(
                child.prop_get(&text("v"), MemberFlags::NONE, None),
                Err(ObjectError::MemberNotFound)
            ),
            "the context that declares a class is not a member chain"
        );

        let declarer = context(ContextType::Function, "outer");
        declarer
            .define(&text("v"), Variant::Integer(1))
            .expect("the member is stored");
        let nested = Rc::new(ContextObject::new(
            Code::default(),
            ContextType::Function,
            "inner",
        ));
        nested.set_parent(&declarer);
        assert!(
            matches!(
                nested.prop_get(&text("v"), MemberFlags::NONE, None),
                Err(ObjectError::MemberNotFound)
            ),
            "a nested function does not read its declarer's members"
        );
    }

    /// The parent link does not keep the parent alive. A parent's members hold
    /// its children, so a strong link back would close a cycle and neither
    /// object would ever be freed; the reference keeps a plain pointer and takes a
    /// reference on it only in its debug build
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.cpp:176`, `:210-212`).
    #[test]
    fn the_parent_link_does_not_close_a_cycle() {
        let parent = context(ContextType::Class, "Base");
        let child = Rc::new(ContextObject::new(
            Code::default(),
            ContextType::Class,
            "Child",
        ));
        parent
            .define(&text("m"), Variant::Object(Closure::new(child.clone())))
            .expect("the member is stored");
        child.set_parent(&parent);
        let parent_link = Rc::downgrade(&parent);
        let child_link = Rc::downgrade(&child);
        drop(parent);
        drop(child);
        assert!(
            parent_link.upgrade().is_none(),
            "the parent is freed with its last handle"
        );
        assert!(
            child_link.upgrade().is_none(),
            "the child is freed with its last handle"
        );
    }

    /// The parent link answers only while the parent is alive, because it holds
    /// no reference to it
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeGen.cpp:176`, `:210-212`).
    #[test]
    fn the_parent_link_answers_only_while_the_parent_is_alive() {
        let parent = context(ContextType::Class, "Base");
        let child = Rc::new(ContextObject::new(
            Code::default(),
            ContextType::Class,
            "Child",
        ));
        child.set_parent(&parent);
        assert_eq!(
            child.parent().map(|parent| parent.name().clone()),
            Some(text("Base"))
        );
        drop(parent);
        assert!(child.parent().is_none(), "the link holds no reference");
    }

    // reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2949-2980
    #[test]
    fn a_context_answers_its_intrinsic_class() {
        for (kind, name) in [
            (ContextType::Function, "Function"),
            (ContextType::ExprFunction, "Function"),
            (ContextType::Property, "Property"),
            (ContextType::Class, "Class"),
        ] {
            let object = context(kind, "Probe");
            assert!(
                object
                    .is_instance_of(&text(name), None)
                    .expect("class question")
            );
            assert!(
                !object
                    .is_instance_of(&text("Missing"), None)
                    .expect("class question")
            );
        }
    }

    /// The class names of a chain answer the class question, the child's name
    /// first (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:2233-2247`).
    #[test]
    fn a_chain_answers_the_class_names() {
        let parent = context(ContextType::Class, "Base");
        let child = Rc::new(ContextObject::new(
            Code::default(),
            ContextType::Class,
            "Child",
        ));
        child.set_parent(&parent);
        let names: Vec<String> = child.class_names().iter().map(|n| n.to_string()).collect();
        assert_eq!(names, vec!["Child".to_string(), "Base".to_string()]);
        // a class object names its class and its bases but is an instance of
        // neither (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:2233-2247`)
        assert_eq!(child.is_instance_of(&text("Child"), None), Ok(false));
        assert_eq!(child.is_instance_of(&text("Base"), None), Ok(false));
        assert_eq!(child.is_instance_of(&text("Other"), None), Ok(false));
        assert_eq!(child.is_instance_of(&text("Object"), None), Ok(true));
    }

    /// A function context carries no class name, so it answers only the class
    /// every object belongs to.
    #[test]
    fn a_function_context_is_no_class() {
        let object = context(ContextType::Function, "f");
        assert!(object.class_names().is_empty());
        assert_eq!(object.is_instance_of(&text("f"), None), Ok(false));
        assert_eq!(object.is_instance_of(&text("Object"), None), Ok(true));
    }

    /// `GLOBAL` names the machine's global object with no receiver
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1279-1283` — the
    /// instruction assigns the global object pointer to the register).
    #[test]
    fn global_names_the_machines_global_object() {
        let global: Rc<dyn Dispatch> = Rc::new(CustomObject::new([text("global")]));
        let code = code_of(
            vec![vm::GLOBAL, register(1), vm::SRV, register(1), vm::RET],
            vec![],
        );
        let mut machine = super::super::Machine::with_global(global.clone());
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        let Variant::Object(closure) = answer else {
            panic!("the answer is not an object");
        };
        let object = closure.object().cloned().expect("an object");
        assert!(Rc::ptr_eq(&object, &global));
        assert!(closure.objthis().is_none(), "the value carries no receiver");
    }

    /// A machine with no global object refuses `GLOBAL` rather than naming
    /// nothing.
    #[test]
    fn global_without_a_global_object_is_refused() {
        let code = code_of(vec![vm::GLOBAL, register(1), vm::RET], vec![]);
        let mut machine = super::super::Machine::new();
        assert!(matches!(
            machine.run(&code, None, &[]),
            Err(unwind) if unwind.fault() == Fault::Broken("the machine has no global object to name")
        ));
    }

    /// `CHGTHIS` rebinds the closure's receiver, and a receiver of the null
    /// object clears it
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1276-1281`).
    #[test]
    fn chgthis_rebinds_the_receiver() {
        let callee: Rc<dyn Dispatch> = Rc::new(CustomObject::new(Vec::new()));
        let receiver: Rc<dyn Dispatch> = Rc::new(CustomObject::new([text("receiver")]));
        let code = code_of(
            vec![
                vm::CONST,
                register(1),
                register(0),
                vm::CONST,
                register(2),
                register(1),
                vm::CHGTHIS,
                register(1),
                register(2),
                vm::SRV,
                register(1),
                vm::RET,
            ],
            vec![
                Variant::Object(Closure::new(callee)),
                Variant::Object(Closure::bound(receiver.clone())),
            ],
        );
        let mut machine = super::super::Machine::new();
        let answer = machine.run(&code, None, &[]).expect("the stream runs");
        let Variant::Object(closure) = answer else {
            panic!("the answer is not an object");
        };
        let rebound = closure.objthis().cloned().expect("a receiver");
        assert!(Rc::ptr_eq(&rebound, &receiver));
    }

    /// `REGMEMBER` publishes the context's members onto the frame's receiver and
    /// rebinds each one's receiver to it
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2708-2740`).
    #[test]
    fn regmember_publishes_the_contexts_members() {
        let function: Rc<dyn Dispatch> = Rc::new(CustomObject::new(Vec::new()));
        let context = Rc::new(ContextObject::new(
            Code {
                code: vec![vm::REGMEMBER, vm::RET],
                variable_reserve_count: 2,
                ..Code::default()
            }
            .decoded()
            .expect("the stream decodes"),
            ContextType::Class,
            "C",
        ));
        context
            .define(&text("m"), Variant::Object(Closure::new(function)))
            .expect("the function is stored");
        let instance: Rc<dyn Dispatch> = Rc::new(CustomObject::new(Vec::new()));
        let mut machine = super::super::Machine::new();
        machine
            .run_context(&context, Some(instance.clone()), &[])
            .expect("the context runs");
        let member = instance
            .prop_get(&text("m"), MemberFlags::NONE, None)
            .expect("the member was published");
        let Variant::Object(closure) = member else {
            panic!("the published member is not an object");
        };
        let rebound = closure.objthis().cloned().expect("a receiver");
        assert!(
            Rc::ptr_eq(&rebound, &instance),
            "the published function's receiver is the instance"
        );
    }

    /// A static member is not published
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2717-2719`).
    #[test]
    fn regmember_skips_a_static_member() {
        let context = Rc::new(ContextObject::new(
            Code {
                code: vec![vm::REGMEMBER, vm::RET],
                variable_reserve_count: 2,
                ..Code::default()
            }
            .decoded()
            .expect("the stream decodes"),
            ContextType::Class,
            "C",
        ));
        context
            .members()
            .prop_set(
                &text("s"),
                MemberFlags::ENSURE | MemberFlags::STATIC,
                &Variant::Integer(1),
                None,
            )
            .expect("the static member is stored");
        let instance: Rc<dyn Dispatch> = Rc::new(CustomObject::new(Vec::new()));
        let mut machine = super::super::Machine::new();
        machine
            .run_context(&context, Some(instance.clone()), &[])
            .expect("the context runs");
        assert!(matches!(
            instance.prop_get(&text("s"), MemberFlags::NONE, None),
            Err(ObjectError::MemberNotFound)
        ));
    }

    /// `ADDCI` appends the name the instruction names to the object in its
    /// register (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:2236-2246`,
    /// `ClassInstanceInfo(TJS_CII_ADD, ...)`).
    #[test]
    fn addci_appends_the_class_name() {
        let instance = Rc::new(CustomObject::new(Vec::new()));
        let handle: Rc<dyn Dispatch> = instance.clone();
        let code = code_of(
            vec![
                vm::CONST,
                register(1),
                register(0),
                vm::CONST,
                register(2),
                register(1),
                vm::ADDCI,
                register(1),
                register(2),
                vm::SRV,
                register(1),
                vm::RET,
            ],
            vec![
                Variant::Object(Closure::new(handle)),
                Variant::String(text("C")),
            ],
        );
        let mut machine = super::super::Machine::new();
        let _ = machine.run(&code, None, &[]).expect("the stream runs");
        assert_eq!(instance.class_names(), vec![text("C")]);
        assert_eq!(instance.is_instance_of(&text("C"), None), Ok(true));
        assert_eq!(instance.is_instance_of(&text("Other"), None), Ok(false));
    }

    /// `ADDCI` reads the class name as a text: a byte string has no text and
    /// raises the conversion rather than naming the empty class
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2245-2254`,
    /// `reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1970-1984`,
    /// `reference/krkr2/cpp/core/tjs2/tjsVariant.h:777-789`).
    #[test]
    fn addci_refuses_a_class_name_with_no_text() {
        let instance = Rc::new(CustomObject::new(Vec::new()));
        let handle: Rc<dyn Dispatch> = instance.clone();
        let octet = Variant::Octet(crate::vm::runtime::octet::Octet::from_slice(&[0x01]));
        let code = code_of(
            vec![
                vm::CONST,
                register(1),
                register(0),
                vm::CONST,
                register(2),
                register(1),
                vm::ADDCI,
                register(1),
                register(2),
                vm::RET,
            ],
            vec![Variant::Object(Closure::new(handle)), octet.clone()],
        );
        let mut machine = super::super::Machine::new();
        let unwind = machine
            .run(&code, None, &[])
            .expect_err("the class name has no text");
        assert_eq!(
            unwind.fault(),
            Fault::Raised(super::super::Raise::Convert {
                to: Target::Text.name()
            })
        );
        assert_eq!(
            unwind.text().map(ToString::to_string).as_deref(),
            Some("(octet)<% 01 %>"),
            "the raise names the operand it was asked of"
        );
        assert!(instance.class_names().is_empty());
    }

    /// A name added to a class joins the chain both of its readers walk, so an
    /// instance of it answers the question the name asks
    /// (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:2236-2246`).
    #[test]
    fn a_name_added_to_a_class_joins_its_chain() {
        let base = context(ContextType::Class, "Base");
        let child = Rc::new(ContextObject::new(
            Code::default(),
            ContextType::Class,
            "Child",
        ));
        child.set_parent(&base);
        child
            .add_class_name(&text("Alias"))
            .expect("the name is added");
        let names: Vec<String> = child.class_names().iter().map(|n| n.to_string()).collect();
        assert_eq!(
            names,
            vec!["Child".to_string(), "Alias".to_string(), "Base".to_string()]
        );
        assert_eq!(child.is_instance_of(&text("Alias"), None), Ok(true));
    }
}
