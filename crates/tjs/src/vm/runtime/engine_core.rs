//! The engine as an object: the global scope, the held values and the scripts.
//!
//! The script language reaches everything through one object. A declared `var`
//! and a declared `function` are its members, the class names a script reads are
//! its members too, and a script that runs at the top level runs in its scope.
//! This module is that owner: it holds the global object, the values it is asked
//! to keep ([`RetainedTable`]) and the blocks it has compiled, and it answers the
//! operations a host asks of a script engine.
//!
//! # Ownership, not member semantics
//!
//! Every operation here is one call into the object model. A member read is
//! [`Dispatch::prop_get`], a call is [`Dispatch::func_call`] or a context run by
//! the [`Machine`], a construction is [`Dispatch::create_new`]. The engine adds
//! two things and nothing else: the **id** a value is named by after the call
//! that made it, and the **owner** of the state those calls run against. A rule
//! written here instead of in the object model would be a second member rule,
//! and there is one.
//!
//! # The global object
//!
//! [`GlobalObject`] is a [`CustomObject`] with the class registry in front of it.
//! A name the object holds answers first, so a script that writes a class name
//! shadows it; a name it does not hold is answered by the registry; a name the
//! script deleted stays deleted. That is the whole of the global's rule, and it
//! is why the class names are read through one object rather than through a
//! table the engine also has to consult.
//!
//! # The scripts
//!
//! A script is compiled once and kept, by name and by what it was compiled as
//! (a script or an expression). A block is reusable because it owns its contexts
//! and its code: running it again lays out a fresh frame over the same contexts,
//! which is what a script block is. The source travels with the block, so a
//! second compile under the same name with different text replaces the entry
//! instead of answering the old block.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt;
use std::rc::Rc;

use super::exec::build::{Block, BuildError};
use super::exec::throw::Unwind;
use super::exec::{Machine, Operator};
use super::global::GlobalObject;
use super::object::{Dispatch, MemberFlags, ObjectError};
use super::retained::{RetainError, RetainedId, RetainedTable};

pub use super::retained::RetainedId as HeldValueId;
use super::string::TjsString;
use super::variant::Variant;
use crate::vm::codegen::context::ContextType;
use crate::vm::{ParseError, compile, compile_expression_result};

/// The object an id names, with the receiver its members are called on.
type Object = (Rc<dyn Dispatch>, Option<Rc<dyn Dispatch>>);

/// The reason an engine operation did not answer.
///
/// Every branch carries the failure of the part that raised it: the front end's,
/// the block builder's, the code's, an object entry's, or the table's.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CoreError {
    /// The text does not compile.
    #[error(transparent)]
    Compile(#[from] ParseError),

    /// The compiled image does not describe a block.
    #[error(transparent)]
    Build(#[from] BuildError),

    /// The code raised, or the value it named cannot be run.
    #[error(transparent)]
    Run(#[from] Unwind),

    /// The object surface refused the operation.
    #[error(transparent)]
    Object(#[from] ObjectError),

    /// The table refused the id.
    #[error(transparent)]
    Retained(#[from] RetainError),

    /// A construction answered a value that is not an object.
    #[error("the class produced no object")]
    NoObject,

    /// The host's opaque handle space has no unused name left.
    #[error("the retained-value handle space is exhausted")]
    HandleExhausted,
}

/// The operations an engine applies to a member.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Operation {
    /// A compound assignment: `member op= right`.
    Compound(Operator),

    /// `member++`.
    Increment,

    /// `member--`.
    Decrement,
}

impl Operation {
    /// The name the object model's operation entry knows the operation by.
    fn name(self) -> &'static str {
        match self {
            Self::Compound(operator) => operator.name(),
            Self::Increment => "inc",
            Self::Decrement => "dec",
        }
    }
}

/// How a compiled script was compiled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ScriptKind {
    /// The text is a script: its statements run, and its answer is what its top
    /// code stored.
    Script,

    /// The text is an expression: its value is the answer.
    Expression,
}

/// The cache key a script is filed under.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ScriptKey {
    /// The name the caller labelled the block with.
    name: String,
    /// What the text was compiled as.
    kind: ScriptKind,
}

/// One compiled script, with the text it was compiled from.
struct Compiled {
    /// The text, so a compile under the same name with other text is not
    /// answered from here.
    source: String,
    /// The block the text became.
    block: Rc<Block>,
}

/// The host's opaque name for a held value.
///
/// The name is an index into one engine's handle table; a release removes it,
/// and a later retention takes a fresh name. A name from another engine has no
/// entry here and is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RetainedHandle(u64);

impl RetainedHandle {
    /// The raw handle, for the host's opaque id.
    pub fn raw(self) -> u64 {
        self.0
    }

    /// A handle from the host's raw id.
    pub fn from_raw(raw: u64) -> Self {
        Self(raw)
    }
}

/// The names one engine has handed out, and the values they name.
#[derive(Default)]
struct HandleTable {
    /// The next name to hand out.
    next: u64,
    /// The held value each live name names.
    by_name: BTreeMap<u64, RetainedId>,
    /// Names the engine keeps for its own script answers.
    ///
    /// An answer a caller has not retained is an internal holder, not an id
    /// handed out to a caller.
    internal: std::collections::BTreeSet<u64>,
    /// Names whose value has been copied into a call argument.
    ///
    /// Passing a retained value into a call consumes it on the VM side; the
    /// handle that carried it may still be dropped afterwards, and that drop
    /// must not release the value a second time.
    consumed: std::collections::BTreeSet<u64>,
}

/// The script engine: one global scope, one set of held values, one cache of
/// compiled scripts.
pub struct EngineCore {
    /// The global object every top-level call runs against.
    global: Rc<GlobalObject>,
    /// The values the engine holds for its callers.
    retained: RefCell<RetainedTable>,
    /// The opaque names callers use for held values.
    handles: RefCell<HandleTable>,
    /// The blocks this engine has compiled.
    scripts: RefCell<BTreeMap<ScriptKey, Compiled>>,
}

impl EngineCore {
    /// An engine with an empty global scope.
    pub fn new() -> Self {
        Self {
            global: GlobalObject::new_rc(),
            retained: RefCell::new(RetainedTable::new()),
            handles: RefCell::new(HandleTable::default()),
            scripts: RefCell::new(BTreeMap::new()),
        }
    }

    /// An engine whose global publishes `registry`'s classes.
    ///
    /// This keeps the retained-value table's own global on the one registry
    /// the host engine shares.
    pub fn with_registry(registry: Rc<RefCell<super::natives::registry::NativeRegistry>>) -> Self {
        Self {
            global: GlobalObject::with_registry_rc(registry, None),
            retained: RefCell::new(RetainedTable::new()),
            handles: RefCell::new(HandleTable::default()),
            scripts: RefCell::new(BTreeMap::new()),
        }
    }

    /// The machine a call runs in, with this engine's global as its scope.
    fn machine(&self) -> Machine {
        let global: Rc<dyn Dispatch> = self.global.clone();
        Machine::with_global(global)
    }

    /// Compiles `source` and runs its top-level context.
    ///
    /// The answer is what the top-level code stored: a script's `return`, or
    /// nothing when its top code falls off the end.
    ///
    /// # Errors
    ///
    /// The compile's failure, the builder's, or the code's; no step substitutes
    /// a value for a failure.
    pub fn run(&self, source: &str, name: &str) -> Result<Variant, CoreError> {
        self.execute(source, name, ScriptKind::Script)
    }

    /// Compiles `expression` and answers the value it produced.
    ///
    /// # Errors
    ///
    /// The compile's failure, the builder's, or the code's; no step substitutes
    /// a value for a failure.
    pub fn eval(&self, expression: &str, name: &str) -> Result<Variant, CoreError> {
        self.execute(expression, name, ScriptKind::Expression)
    }

    /// Compiles `source` as `kind` and runs its top-level context.
    fn execute(&self, source: &str, name: &str, kind: ScriptKind) -> Result<Variant, CoreError> {
        let block = self.block(source, name, kind)?;
        let top_level = block
            .top_level()
            .ok_or(BuildError::TopLevel { index: -1 })?
            .object()
            .clone();
        let mut machine = self.machine();
        machine
            .run_context_traced(&top_level, None, &[])
            .map_err(CoreError::Run)
    }

    /// The block `source` compiles to, from the cache when it is there.
    fn block(&self, source: &str, name: &str, kind: ScriptKind) -> Result<Rc<Block>, CoreError> {
        let key = ScriptKey {
            name: name.to_string(),
            kind,
        };
        let cached = self
            .scripts
            .borrow()
            .get(&key)
            .filter(|cached| cached.source == source)
            .map(|cached| Rc::clone(&cached.block));
        if let Some(block) = cached {
            return Ok(block);
        }
        let image = match kind {
            ScriptKind::Script => compile(source, name)?,
            ScriptKind::Expression => compile_expression_result(source, name, true)?,
        };
        let block = Block::build(&image)?;
        block.bind_text(name, source, 0);
        let block = Rc::new(block);
        self.scripts.borrow_mut().insert(
            key,
            Compiled {
                source: source.to_string(),
                block: Rc::clone(&block),
            },
        );
        Ok(block)
    }

    /// Keeps `value` and answers the id that names it.
    pub fn retain(&self, value: Variant) -> RetainedId {
        self.retained.borrow_mut().retain(value)
    }

    /// Keeps `object` as an object value and answers the id that names it.
    pub fn retain_object(&self, object: &Rc<dyn Dispatch>) -> RetainedId {
        self.retained.borrow_mut().retain_object(object)
    }

    /// Makes a second id for a value that is already held.
    ///
    /// # Errors
    ///
    /// [`RetainError::Stale`] when the id names no held value.
    pub fn duplicate(&self, id: RetainedId) -> Result<RetainedId, RetainError> {
        self.retained.borrow_mut().duplicate(id)
    }

    /// Releases the holding `id` names.
    ///
    /// # Errors
    ///
    /// [`RetainError::Stale`] when the id names no held value.
    pub fn release(&self, id: RetainedId) -> Result<(), RetainError> {
        let released = self.retained.borrow_mut().release(id)?;
        drop(released);
        Ok(())
    }

    /// How many values the engine holds right now, including its own
    /// script-answer holders.
    pub fn retained_count(&self) -> usize {
        self.retained.borrow().count()
    }

    /// Keeps `value` and names it with a fresh host handle.
    ///
    /// # Errors
    ///
    /// [`CoreError::HandleExhausted`] when no fresh name is left.
    pub fn retain_handle(&self, value: Variant) -> Result<RetainedHandle, CoreError> {
        let id = self.retained.borrow_mut().retain(value);
        self.name(id)
    }

    /// Keeps `object` as its own receiver and names it with a fresh host
    /// handle.
    ///
    /// # Errors
    ///
    /// [`CoreError::HandleExhausted`] when no fresh name is left.
    pub fn retain_object_handle(
        &self,
        object: &Rc<dyn Dispatch>,
    ) -> Result<RetainedHandle, CoreError> {
        let id = self.retained.borrow_mut().retain_object(object);
        self.name(id)
    }

    /// The value a host handle names.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the handle is stale or from another
    /// engine.
    pub fn value_handle(&self, handle: RetainedHandle) -> Result<Variant, CoreError> {
        let id = self.resolve_handle(handle)?;
        self.value(id)
    }

    /// How many retained names the engine has handed to callers.
    ///
    /// An internal answer holder is not an id a caller can use, so it is not
    /// counted here.
    pub fn caller_count(&self) -> usize {
        let handles = self.handles.borrow();
        handles.by_name.len() - handles.internal.len()
    }

    /// Mark `handle` as the engine's own answer holder.
    pub fn mark_internal(&self, handle: RetainedHandle) {
        self.handles.borrow_mut().internal.insert(handle.raw());
    }

    /// Adds one holder to a value without making another held value.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the handle is stale, and
    /// [`CoreError::HandleExhausted`] when no fresh name is left.
    pub fn add_ref_handle(&self, handle: RetainedHandle) -> Result<RetainedHandle, CoreError> {
        let id = self.resolve_handle(handle)?;
        self.retained.borrow_mut().add_ref(id)?;
        self.name(id)
    }

    /// Copies the value a host handle names into a call argument, consuming
    /// the handle.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the handle is stale or from another
    /// engine.
    pub fn consume_handle(&self, handle: RetainedHandle) -> Result<(), CoreError> {
        let mut handles = self.handles.borrow_mut();
        let id = handles
            .by_name
            .remove(&handle.raw())
            .ok_or(RetainError::StaleHandle(handle.raw()))?;
        handles.internal.remove(&handle.raw());
        handles.consumed.insert(handle.raw());
        drop(handles);
        let released = self.retained.borrow_mut().release(id)?;
        drop(released);
        Ok(())
    }

    /// Releases one holder of the value a host handle names.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the handle is stale or from another
    /// engine.
    pub fn release_handle(&self, handle: RetainedHandle) -> Result<(), CoreError> {
        let mut handles = self.handles.borrow_mut();
        if handles.consumed.contains(&handle.raw()) {
            return Ok(());
        }
        let id = handles
            .by_name
            .remove(&handle.raw())
            .ok_or(RetainError::StaleHandle(handle.raw()))?;
        handles.internal.remove(&handle.raw());
        drop(handles);
        // the value stays held while another handle names it
        let released = self.retained.borrow_mut().release(id)?;
        drop(released);
        Ok(())
    }

    /// The held value a host handle names.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the handle is stale or from another
    /// engine.
    pub fn resolve_handle(&self, handle: RetainedHandle) -> Result<RetainedId, CoreError> {
        self.handles
            .borrow()
            .by_name
            .get(&handle.raw())
            .copied()
            .ok_or_else(|| CoreError::Retained(RetainError::StaleHandle(handle.raw())))
    }

    /// The names of the object's members, sorted and without repeats.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the handle is stale or names no object.
    pub fn enum_members_handle(&self, handle: RetainedHandle) -> Result<Vec<TjsString>, CoreError> {
        let id = self.resolve_handle(handle)?;
        self.enum_members(id)
    }

    /// The class names the object a host handle names carries.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the handle is stale or names no object.
    pub fn class_names_handle(&self, handle: RetainedHandle) -> Result<Vec<TjsString>, CoreError> {
        let id = self.resolve_handle(handle)?;
        self.class_names(id)
    }

    /// Whether the object a host handle names belongs to `class`.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the handle is stale or names no object.
    pub fn is_instance_of_handle(
        &self,
        handle: RetainedHandle,
        class: &TjsString,
    ) -> Result<bool, CoreError> {
        let id = self.resolve_handle(handle)?;
        self.is_instance_of(id, class)
    }

    /// Whether the object a host handle names is still usable.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the handle is stale or names no object.
    pub fn is_valid_handle(&self, handle: RetainedHandle) -> Result<bool, CoreError> {
        let id = self.resolve_handle(handle)?;
        self.is_valid(id)
    }

    /// The member `name` of the object a host handle names.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the handle is stale or names no object.
    pub fn member_read_handle(
        &self,
        handle: RetainedHandle,
        name: &TjsString,
    ) -> Result<Option<Variant>, CoreError> {
        let id = self.resolve_handle(handle)?;
        self.member_read(id, name)
    }

    /// The member `name` of the object a host handle names, with explicit
    /// `PropGet` flags.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the handle is stale or names no object.
    pub fn member_read_handle_with_flags(
        &self,
        handle: RetainedHandle,
        name: &TjsString,
        flags: u32,
    ) -> Result<Option<Variant>, CoreError> {
        let id = self.resolve_handle(handle)?;
        self.member_read_with_flags(id, name, flags)
    }

    /// Writes `value` to the member `name` of the object a host handle names.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the handle is stale or names no object.
    pub fn member_write_handle(
        &self,
        handle: RetainedHandle,
        name: &TjsString,
        value: &Variant,
    ) -> Result<(), CoreError> {
        let id = self.resolve_handle(handle)?;
        self.member_write(id, name, value)
    }

    /// Removes the member `name` from the object a host handle names.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the handle is stale or names no object,
    /// and [`CoreError::Object`] when the member is not there or the delete is
    /// refused.
    pub fn delete_member_handle(
        &self,
        handle: RetainedHandle,
        name: &TjsString,
    ) -> Result<(), CoreError> {
        let id = self.resolve_handle(handle)?;
        self.delete_member(id, name)
    }

    /// Invokes the named member of the object a host handle names.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the handle is stale or names no object,
    /// and [`CoreError::Object`] when the member refuses the call.
    pub fn call_member_handle(
        &self,
        handle: RetainedHandle,
        name: &TjsString,
        args: &[Variant],
    ) -> Result<Variant, CoreError> {
        let id = self.resolve_handle(handle)?;
        let (object, objthis) = self.object(id)?;
        Ok(object.func_call(name, Some(args), objthis.as_deref())?)
    }

    /// Invokes the value a host handle names with `args`.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the handle is stale, and
    /// [`CoreError::Run`] when the call raises.
    pub fn call_value_handle(
        &self,
        handle: RetainedHandle,
        args: &[Variant],
    ) -> Result<Variant, CoreError> {
        let id = self.resolve_handle(handle)?;
        self.call_value(id, args)
    }

    /// Invalidates the object a host handle names.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the handle is stale or names no object.
    pub fn invalidate_handle(&self, handle: RetainedHandle) -> Result<bool, CoreError> {
        let id = self.resolve_handle(handle)?;
        let (object, _) = self.object(id)?;
        let machine = self.machine();
        super::exec::call::invalidate_object(&machine, &object).map_err(CoreError::Run)
    }

    /// A host name for a value the engine has just made.
    ///
    /// # Errors
    ///
    /// [`CoreError::HandleExhausted`] when no fresh name is left.
    pub fn handle_for_id(&self, id: RetainedId) -> Result<RetainedHandle, CoreError> {
        self.name(id)
    }

    fn name(&self, id: RetainedId) -> Result<RetainedHandle, CoreError> {
        let mut handles = self.handles.borrow_mut();
        let next = handles
            .next
            .checked_add(1)
            .ok_or(CoreError::HandleExhausted)?;
        handles.by_name.insert(next, id);
        handles.next = next;
        Ok(RetainedHandle(next))
    }

    /// A fresh retention of the global object — the object a script's `global`
    /// names.
    pub fn global_object(&self) -> RetainedId {
        let global: Rc<dyn Dispatch> = self.global.clone();
        self.retain_object(&global)
    }

    /// The value `id` names.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] with [`RetainError::Stale`] when the id names no
    /// held value.
    pub fn value(&self, id: RetainedId) -> Result<Variant, CoreError> {
        let value = self.retained.borrow().value(id)?.clone();
        Ok(value)
    }

    /// The object `id` names, with the receiver its members are called on.
    ///
    /// # Errors
    ///
    /// [`RetainError::Stale`] when the id names no held value,
    /// [`RetainError::NotAnObject`] when it names a non-object value and
    /// [`RetainError::NullObject`] when it names the null object.
    fn object(&self, id: RetainedId) -> Result<Object, CoreError> {
        match self.value(id)? {
            Variant::Object(closure) => {
                let Some(object) = closure.object() else {
                    return Err(CoreError::Retained(RetainError::NullObject(id)));
                };
                Ok((Rc::clone(object), closure.objthis().cloned()))
            }
            _ => Err(CoreError::Retained(RetainError::NotAnObject(id))),
        }
    }

    /// Reads the member `name` of the object `id` names.
    ///
    /// `None` is a member that is not there, and `Some` is the value it holds —
    /// the empty value included, because a member that holds nothing is still a
    /// member. The read asks for the member it names, so an object that answers
    /// an absent name with an empty value still reports the absence instead of
    /// hiding it.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the id names no object, and
    /// [`CoreError::Object`] when the read is refused.
    pub fn member_read(
        &self,
        id: RetainedId,
        name: &TjsString,
    ) -> Result<Option<Variant>, CoreError> {
        self.member_read_with_flags(id, name, MemberFlags::MUST_EXIST.bits())
    }

    /// Reads the member `name` of the object `id` names with explicit
    /// `PropGet` flags.
    ///
    /// The flags decide whether a missing member is an error or a created
    /// empty member, and whether a property's own value is returned. `None`
    /// is the absent member result when the object reports it.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the id names no object, and
    /// [`CoreError::Object`] when the read is refused.
    pub fn member_read_with_flags(
        &self,
        id: RetainedId,
        name: &TjsString,
        flags: u32,
    ) -> Result<Option<Variant>, CoreError> {
        // A read that runs a property's accessor runs it in the scope of the
        // script that is executing; outside a script it runs in this engine's
        // own global scope.
        if let Some(answer) = super::exec::call::with_active_machine(|machine| {
            self.member_read_with_flags_in(machine, id, name, flags)
        }) {
            return answer;
        }
        let machine = self.machine();
        self.member_read_with_flags_in(&machine, id, name, flags)
    }

    /// Reads the member `name` of the object `id` names in `machine`.
    fn member_read_with_flags_in(
        &self,
        machine: &Machine,
        id: RetainedId,
        name: &TjsString,
        flags: u32,
    ) -> Result<Option<Variant>, CoreError> {
        let (object, objthis) = self.object(id)?;
        let receiver = Some(objthis.unwrap_or_else(|| Rc::clone(&object)));
        match machine.member_get(
            object.as_ref(),
            name,
            MemberFlags::from_bits(flags),
            receiver.as_ref(),
            None,
        ) {
            Ok(answer) => {
                // A native callable read from an object carries the object that
                // holds it as its receiver, the receiver a native class member
                // copied onto its instance keeps. A script callable read from a
                // classless host object is that object's mirrored method and
                // carries it too. Any other script value keeps the receiver it
                // was stored with, including none.
                let value = match answer.value {
                    Variant::Object(closure)
                        if closure.objthis().is_none()
                            && closure.object().is_some_and(|held| {
                                held.binds_member_receiver()
                                    || (object.class_names().is_empty()
                                        && held.context().is_some_and(|context| {
                                            context.kind() != ContextType::Property
                                        }))
                            }) =>
                    {
                        let reached = answer.objthis.unwrap_or_else(|| Rc::clone(&object));
                        Variant::Object(closure.rebind(Some(reached)))
                    }
                    other => other,
                };
                Ok(Some(value))
            }
            // the member is not there, which is the read's answer and not a
            // failure of the object
            Err(super::exec::MemberFault::Surface(
                ObjectError::MemberMustExist | ObjectError::MemberNotFound,
            )) => Ok(None),
            Err(super::exec::MemberFault::Surface(error)) => Err(CoreError::Object(error)),
            Err(super::exec::MemberFault::Raised(unwind)) => Err(CoreError::Object(
                ObjectError::Engine(TjsString::from(member_failure_message(&unwind))),
            )),
        }
    }

    /// Writes `value` to the member `name` of the object `id` names, creating
    /// the member when it is not there.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the id names no object, and
    /// [`CoreError::Object`] when the write is refused.
    pub fn member_write(
        &self,
        id: RetainedId,
        name: &TjsString,
        value: &Variant,
    ) -> Result<(), CoreError> {
        self.member_write_flags(id, name, value, MemberFlags::ENSURE.bits())
    }

    /// Writes `value` to the member `name` with the given flags.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the id names no object, and
    /// [`CoreError::Object`] when the write is refused.
    pub fn member_write_flags(
        &self,
        id: RetainedId,
        name: &TjsString,
        value: &Variant,
        flags: u32,
    ) -> Result<(), CoreError> {
        let (object, objthis) = self.object(id)?;
        Ok(object.prop_set(
            name,
            MemberFlags::from_bits(flags),
            value,
            objthis.as_deref(),
        )?)
    }

    /// Removes the member `name` from the object `id` names.
    ///
    /// An absent member is the read's failure and not this one's: a delete names
    /// a member it expects to find.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the id names no object, and
    /// [`CoreError::Object`] when the member is not there or the delete is
    /// refused.
    pub fn delete_member(&self, id: RetainedId, name: &TjsString) -> Result<(), CoreError> {
        let (object, objthis) = self.object(id)?;
        Ok(object.delete_member(name, MemberFlags::NONE, objthis.as_deref())?)
    }

    /// The names of the object's members, sorted and without repeats, leaving
    /// the hidden ones out.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the id names no object, and
    /// [`CoreError::Object`] when the walk is refused.
    pub fn enum_members(&self, id: RetainedId) -> Result<Vec<TjsString>, CoreError> {
        let (object, _) = self.object(id)?;
        let mut names = Vec::new();
        object.enum_members(
            MemberFlags::IGNORE_PROPERTY | MemberFlags::ENUM_NO_VALUE,
            &mut |name, flags, _| {
                if flags & MemberFlags::HIDDEN.bits() == 0 {
                    names.push(name.clone());
                }
                true
            },
        )?;
        names.sort_by(|left, right| left.as_utf16().cmp(right.as_utf16()));
        names.dedup();
        Ok(names)
    }

    /// The class names the object `id` names carries.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the id names no object.
    pub fn class_names(&self, id: RetainedId) -> Result<Vec<TjsString>, CoreError> {
        let (object, _) = self.object(id)?;
        Ok(object.class_names())
    }

    /// Whether the object `id` names belongs to `class`.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the id names no object, and
    /// [`CoreError::Object`] when the question is refused.
    pub fn is_instance_of(&self, id: RetainedId, class: &TjsString) -> Result<bool, CoreError> {
        let (object, objthis) = self.object(id)?;
        Ok(object.is_instance_of(class, objthis.as_deref())?)
    }

    /// Whether the object `id` names is still usable.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the id names no object. A failure is never
    /// reported as either answer.
    pub fn is_valid(&self, id: RetainedId) -> Result<bool, CoreError> {
        let (object, _) = self.object(id)?;
        Ok(object.is_valid())
    }

    /// Invokes the value `id` names with `args`.
    ///
    /// A value whose call is code runs it in this engine's scope, with the
    /// receiver the value carries; any other value is invoked through the object
    /// model. A value that carries no receiver is called with itself as one,
    /// which is the rule a call handed no receiver follows. A value that is not
    /// an object, and the null object, are not callable.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the id names no held value, and
    /// [`CoreError::Run`] when the call raises or the value cannot be invoked.
    pub fn call_value(&self, id: RetainedId, args: &[Variant]) -> Result<Variant, CoreError> {
        let closure = match self.value(id)? {
            Variant::Object(closure) => closure,
            _ => return Err(not_callable()),
        };
        let Some(object) = closure.object().cloned() else {
            return Err(not_callable());
        };
        let receiver = closure
            .objthis()
            .cloned()
            .or_else(|| Some(Rc::clone(&object)));
        if let Some(context) = object.context() {
            // a property's context is not callable: its call is the member the
            // property stands for, and the object model serves that
            if context.kind() == ContextType::Property {
                return Err(not_callable());
            }
            return self
                .machine()
                .run_context(context, receiver, args)
                .map_err(CoreError::Run);
        }
        Ok(object.func_call(&TjsString::new(), Some(args), receiver.as_deref())?)
    }

    /// Constructs a new object through the value `id` names, and keeps it for
    /// the caller.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the id names no object,
    /// [`CoreError::Run`] when a context is named instead of a class, and
    /// [`CoreError::Object`], [`CoreError::NoObject`] when the construction is
    /// refused or answers no object.
    pub fn create_new(&self, id: RetainedId, args: &[Variant]) -> Result<RetainedId, CoreError> {
        let (object, objthis) = self.object(id)?;
        // a class constructs by running its own code in a new object, which is a
        // different entry from a call of its code
        if let Some(context) = object.context() {
            let answer = context
                .construct(&self.machine(), args)
                .map_err(CoreError::Run)?;
            return Ok(self.retain(answer));
        }
        let answer = object.create_new(&TjsString::new(), Some(args), objthis.as_deref())?;
        let is_object = matches!(&answer, Variant::Object(closure) if closure.object().is_some());
        if !is_object {
            return Err(CoreError::NoObject);
        }
        Ok(self.retain(answer))
    }

    /// Applies `operation` to the member `name` of the object `id` names, and
    /// answers the member's value afterwards.
    ///
    /// The object gets the operation first, because an object that serves it
    /// observes the read and the write as the one operation they are. An object
    /// that does not serve it is read, applied and written back, which is the
    /// base object's own rule.
    ///
    /// `name` is `None` for the value's default member.
    ///
    /// # Errors
    ///
    /// [`CoreError::Retained`] when the id names no object,
    /// [`CoreError::Object`] when the member is refused, and
    /// [`CoreError::Run`] when the operator raises.
    pub fn operation(
        &self,
        id: RetainedId,
        name: Option<&TjsString>,
        operation: Operation,
        right: &Variant,
    ) -> Result<Variant, CoreError> {
        let (object, objthis) = self.object(id)?;
        let objthis = objthis.as_deref();
        let name = match name {
            Some(name) => name.clone(),
            None => TjsString::new(),
        };
        let served = object.operation(&TjsString::from(operation.name()), right, objthis)?;
        if served {
            return Ok(object.prop_get(&name, MemberFlags::IGNORE_PROPERTY, objthis)?);
        }
        let current = object.prop_get(&name, MemberFlags::NONE, objthis)?;
        let answer = match operation {
            Operation::Compound(operator) => super::exec::op::apply(operator, &current, right)?,
            Operation::Increment => super::exec::op::step_up(&current)?,
            Operation::Decrement => super::exec::op::step_down(&current)?,
        };
        object.prop_set(&name, MemberFlags::NONE, &answer, objthis)?;
        Ok(answer)
    }
}

impl Default for EngineCore {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for EngineCore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EngineCore")
            .field("global", &self.global)
            .field("retained", &self.retained.borrow().count())
            .field("handles", &self.handles.borrow().by_name.len())
            .field("caller_handles", &self.caller_count())
            .field("scripts", &self.scripts.borrow().len())
            .finish()
    }
}

/// The message a member read's raised failure reports.
fn member_failure_message(unwind: &Unwind) -> String {
    match unwind.fault() {
        super::exec::Fault::Thrown => super::engine::thrown_message(unwind),
        _ => super::exec::throw::message_of(unwind),
    }
}

/// The failure a value that is not callable raises.
///
/// The language reports it as the call's own failure rather than as a refusal of
/// the object surface, so it is the failure a script sees.
fn not_callable() -> CoreError {
    CoreError::Run(super::exec::throw::Unwind::raised(
        super::exec::Raise::NotCallable,
    ))
}
