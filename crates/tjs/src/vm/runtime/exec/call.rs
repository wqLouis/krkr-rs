//! Calls: the four instructions that hand a value an argument list.
//!
//! A call names the value to invoke, the register the answer goes to, and — for
//! the two member forms — the member to name. What it invokes is a **dispatch
//! object**: a script function is one, a class is one, and a native method is
//! one, so the instruction is a marshalling step and not an interpreter of its
//! own. [`Dispatch::func_call`] answers a call and [`Dispatch::create_new`]
//! answers a construction.
//!
//! # The receiver
//!
//! Every form hands the callee a receiver, and the rule is one line: the value's
//! own receiver when it carries one, and the calling frame's `this` when it does
//! not. That is what makes a member read out of an object a method of it, and
//! what makes a plain function value inherit its caller's receiver.
//!
//! # The two values that are not objects
//!
//! A text and a byte string answer a member call from their own surface, so the
//! two member forms divert to it before any object lookup: the name is looked up
//! in the value's table, the call hands the table the value and the arguments,
//! and a name the table does not hold is a missing member. The two forms that do
//! not name a member do not divert — a text is not a function and is not a
//! class — and neither does a name the table does not hold.
//!
//! # The argument list
//!
//! The list is a count followed by its operands, in one of three shapes:
//!
//! | count | what follows | where the arguments come from |
//! |---|---|---|
//! | `n ≥ 0` | `n` register operands | the registers, in order |
//! | `-1` | nothing | the caller's own argument list, unchanged |
//! | `-2` | a pair count, then `(flag, register)` pairs | the pairs, in written order, each spliced as its flag says |
//!
//! The three flags are the engine's `fatNormal`, `fatExpand` and
//! `fatUnnamedExpand`: the first passes the register's value, the second splices
//! the elements of the array the register holds, and the third splices the
//! caller's surplus arguments from the signature's spread base onward. The
//! splice happens where the pair is, so the list the callee sees is the pairs in
//! the order they were written and not a list of groups.
//!
//! **There is no `arguments` object.** The spread form reads the *caller's* live
//! argument list — the same list the caller was given — so a function that
//! spreads sees what it received and nothing else. It is not a capture and no
//! environment is built.
//!
//! # The answer
//!
//! The result register receives what the call answered, and an operand address
//! of `0` is the discard register: the call still happens and its answer is
//! dropped. A call that fails raises; it does not answer a false.
//!
//! # The one value whose call is code
//!
//! A script context is code as well as a member surface, so its call is the one
//! an object surface cannot answer: the surface has no frame for it, no receiver
//! held as a value, and no channel for the raise its code makes.
//! [`Dispatch::context`] is how the instruction finds one, and the call is run
//! here: a call that names no member runs the context's own body with the
//! receiver the call hands over, and a call that names one looks the name up
//! through the value the call was made on and calls what it reaches. Every other
//! value answers through its own surface.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};

use crate::vm::codegen::context::ContextType;
use crate::vm::runtime::array::{ComparatorSort, SortFailure};
use crate::vm::runtime::message::{self, TJS_NOT_IMPLEMENTED};
use crate::vm::runtime::natives::registry::check_object_arguments;
use crate::vm::runtime::natives::seam::{NativeClass, StaticFn};
use crate::vm::runtime::natives::string::{OctetError, OctetMember, StringError, StringMember};
use crate::vm::runtime::object::{
    CallerFrame, CustomObject, Dispatch, MemberFlags, ObjectError, invalid_object_context,
};
use crate::vm::runtime::octet::Octet;
use crate::vm::runtime::octet_pack::PackError;
use crate::vm::runtime::string::TjsString;
use crate::vm::runtime::variant::{Closure, Variant};

use super::frame::{Argv, Code, Frame};
use super::instruction::{Argument, Arguments, Call, Name, Slot};
use super::member::{member_not_found, text_of};
use super::super_class::MemberFault;
use super::throw::Unwind;
use super::{ContextObject, Fault, Machine, Raise, op, throw};

/// One caller frame currently dispatching a call on this thread.
///
/// A native member reads its caller's result flag and writes the caller's
/// argument slots through this entry; the call sites push it around the
/// callee's dispatch and append the recorded writes when the call returns.
struct ActiveCall {
    result_needed: bool,
    slots: Vec<Option<Slot>>,
    writes: Vec<(Slot, Variant)>,
}

thread_local! {
    static ACTIVE_CALLS: RefCell<Vec<ActiveCall>> = const { RefCell::new(Vec::new()) };
    static ACTIVE_MACHINE: Cell<*const Machine> = const { Cell::new(std::ptr::null()) };
    /// The value a script threw across a native boundary for the call whose
    /// lookup is running, cleared when a call value enters.
    static CALL_PENDING_THROWN: RefCell<Option<Variant>> = const { RefCell::new(None) };
}

/// Makes one machine current for the duration of a call on this thread.
pub(super) struct ActiveMachine {
    previous: *const Machine,
}

impl ActiveMachine {
    fn enter(machine: &Machine) -> Self {
        let previous = ACTIVE_MACHINE.with(|cell| cell.replace(machine as *const Machine));
        Self { previous }
    }
}

/// Makes the machine current for the lifetime of the returned guard.
pub(super) fn enter_active_machine(machine: &Machine) -> ActiveMachine {
    ActiveMachine::enter(machine)
}

impl Drop for ActiveMachine {
    fn drop(&mut self) {
        ACTIVE_MACHINE.with(|cell| cell.set(self.previous));
    }
}

/// Runs `answer` with the machine whose call is dispatching on this thread.
pub(crate) fn with_active_machine<T>(answer: impl FnOnce(&Machine) -> T) -> Option<T> {
    let pointer = ACTIVE_MACHINE.with(|cell| cell.get());
    if pointer.is_null() {
        return None;
    }
    // SAFETY: the pointer was taken from a live `&Machine` whose guard stays
    // on this thread's stack until its call returns, and the cell is restored
    // when that guard drops.
    Some(answer(unsafe { &*pointer }))
}

/// Pushes one caller frame around a call on this thread, and answers the writes
/// it recorded when the guard drops.
struct ActiveGuard;

impl ActiveGuard {
    fn enter(caller: &Caller<'_, '_, '_>) -> Self {
        let slots: Vec<Option<Slot>> = (0..caller.argv.len())
            .map(|index| caller.argv.origin(index))
            .collect();
        ACTIVE_CALLS.with(|stack| {
            stack.borrow_mut().push(ActiveCall {
                result_needed: caller.result_needed,
                slots,
                writes: Vec::new(),
            });
        });
        Self
    }

    fn finish(self, caller: &mut Caller<'_, '_, '_>) {
        let recorded = ACTIVE_CALLS.with(|stack| stack.borrow_mut().pop());
        if let Some(active) = recorded {
            caller.writes.extend(active.writes);
        }
    }
}

/// Runs one call with its caller frame visible to native members.
fn with_caller<R>(
    machine: &Machine,
    caller: &mut Caller<'_, '_, '_>,
    call: impl FnOnce(&mut Caller<'_, '_, '_>) -> R,
) -> R {
    let machine_guard = ActiveMachine::enter(machine);
    let guard = ActiveGuard::enter(caller);
    let answer = call(caller);
    guard.finish(caller);
    drop(machine_guard);
    answer
}

/// The result flag of the call currently dispatching on this thread.
pub(crate) fn active_result_needed() -> Option<bool> {
    ACTIVE_CALLS.with(|stack| stack.borrow().last().map(|active| active.result_needed))
}

/// Makes a call's result flag visible while a cached direct call runs.
fn with_result_needed<R>(result_needed: bool, run: impl FnOnce() -> R) -> R {
    ACTIVE_CALLS.with(|stack| {
        stack.borrow_mut().push(ActiveCall {
            result_needed,
            slots: Vec::new(),
            writes: Vec::new(),
        });
    });
    let answer = run();
    ACTIVE_CALLS.with(|stack| {
        stack.borrow_mut().pop();
    });
    answer
}

/// Writes a value into the active caller's argument slot at index.
pub(crate) fn active_set_arg(index: usize, value: &Variant) -> Result<(), ObjectError> {
    ACTIVE_CALLS.with(|stack| {
        let mut stack = stack.borrow_mut();
        let active = stack.last_mut().ok_or(ObjectError::ArgumentOutOfRange)?;
        let slot = active
            .slots
            .get(index)
            .copied()
            .flatten()
            .ok_or(ObjectError::ArgumentOutOfRange)?;
        active.writes.push((slot, value.clone()));
        Ok(())
    })
}

/// The member an array answers its length with.
const ARRAY_COUNT: &str = "count";

/// The text a declared member without a call implementation raises.
const NOT_IMPLEMENTED: &str = "Called method is not implemented";

/// The class name an array carries.
const ARRAY_CLASS: &str = "Array";

/// The member a call of a bound array method runs with a comparator.
const SORT_MEMBER: &str = "sort";

/// The argument lists a call builds its argument list in.
///
/// A call takes a list and gives it back when it returns, so a call that repeats
/// reuses one allocation. The stack is here for the same reason the frame's page
/// stack is: a nested call needs a list of its own while the caller's is still in
/// use, and the spread form of the call builds its list where it stands.
#[derive(Debug, Default)]
pub struct ArgumentStack {
    /// The lists that are free to be handed out.
    lists: Vec<Vec<Variant>>,
}

impl ArgumentStack {
    /// A stack with no list.
    pub fn new() -> Self {
        Self::default()
    }

    /// A list to build a call's arguments in.
    pub(super) fn take(&mut self) -> Vec<Variant> {
        self.lists.pop().unwrap_or_default()
    }

    /// Takes a list back, emptied for the next call.
    pub(super) fn give(&mut self, mut list: Vec<Variant>) {
        list.clear();
        self.lists.push(list);
    }
}

/// Inline call-site cache for one decoded call instruction.
///
/// Stores a weak handle to the resolved callable target so the stream never
/// forms a handle cycle with the objects it invokes. Cloning a stream starts
/// with an empty cache.
#[derive(Default)]
pub(super) struct CallSite {
    entry: RefCell<CallCache>,
}

impl Clone for CallSite {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl fmt::Debug for CallSite {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("CallSite")
    }
}

/// How the bound receiver of a cached script member maps onto a call site.
enum BoundThis {
    /// The member carries no bound receiver and inherits the call's receiver.
    Inherit,
    /// The member is bound to the owner object itself.
    Owner,
    /// The member is bound to another object held weakly.
    Other(Weak<dyn Dispatch>),
}

/// Cached resolution stored inside a [`CallSite`].
#[derive(Default)]
enum CallCache {
    /// No entry recorded yet.
    #[default]
    Empty,
    /// Named call resolved to a script context on an object with a stable
    /// call generation.
    Script {
        owner: u64,
        generation: u64,
        callee: Weak<dyn Dispatch>,
        bound: BoundThis,
    },
    /// Named call resolved to a static native class method.
    NativeStatic {
        owner: u64,
        generation: u64,
        class: Weak<NativeClass>,
        func: Rc<StaticFn>,
    },
    /// Named call on a string value resolved to a non-delegating string member.
    StringMethod(StringMember),
}

/// Upgraded receiver extracted from a [`CallSite`] before the borrow drops.
enum ResolvedReceiver {
    Inherit,
    Owner,
    Other(Rc<dyn Dispatch>),
}

/// Upgraded call target extracted from a [`CallSite`] so no `RefCell` borrow
/// is held across script or native execution.
enum ResolvedCall {
    Script {
        callee: Rc<dyn Dispatch>,
        bound: ResolvedReceiver,
    },
    NativeStatic {
        class: Rc<NativeClass>,
        func: Rc<StaticFn>,
    },
}

impl CallSite {
    #[inline(always)]
    fn lookup_object(&self, owner_id: u64, gen_now: u64) -> Option<ResolvedCall> {
        let entry = self.entry.borrow();
        match &*entry {
            CallCache::Script {
                owner,
                generation,
                callee,
                bound,
            } if *owner == owner_id && *generation == gen_now => {
                let callee = callee.upgrade()?;
                let bound = match bound {
                    BoundThis::Inherit => ResolvedReceiver::Inherit,
                    BoundThis::Owner => ResolvedReceiver::Owner,
                    BoundThis::Other(weak) => ResolvedReceiver::Other(weak.upgrade()?),
                };
                Some(ResolvedCall::Script { callee, bound })
            }
            CallCache::NativeStatic {
                owner,
                generation,
                class,
                func,
            } if *owner == owner_id && *generation == gen_now => {
                let class = class.upgrade()?;
                Some(ResolvedCall::NativeStatic {
                    class,
                    func: Rc::clone(func),
                })
            }
            _ => None,
        }
    }

    #[inline(always)]
    fn lookup_string(&self) -> Option<StringMember> {
        match &*self.entry.borrow() {
            CallCache::StringMethod(member) => Some(*member),
            _ => None,
        }
    }

    #[cold]
    #[inline(never)]
    fn record(&self, cache: CallCache) {
        *self.entry.borrow_mut() = cache;
    }
}

/// Writes a call's answer into `slot`, avoiding drop glue for scalar results.
#[inline(always)]
fn store_answer(frame: &mut Frame, slot: Slot, answer: Variant) {
    if slot == Slot::DISCARD {
        answer.clear();
        return;
    }
    match answer {
        Variant::Integer(value) => frame.registers().slot_mut(slot).store_integer(value),
        Variant::Real(value) => frame.registers().slot_mut(slot).store_real(value),
        other => frame.registers().slot_mut(slot).replace(other),
    }
}

/// Executes a call instruction with its inline call-site cache.
#[inline(always)]
pub(super) fn execute_at(
    machine: &Machine,
    code: &Code,
    frame: &mut Frame,
    argv: Argv<'_>,
    call: &Call,
    site: &CallSite,
) -> Result<(), Unwind> {
    if !call.construct
        && let Name::Constant(name_idx) = call.named
        && let Arguments::Listed { start, count } = call.arguments
    {
        let entries = code.stream.entries(start, count)?;
        let listed = Argv::listed(frame, entries);
        match frame.slot(call.callee) {
            Variant::Object(closure) => {
                if let Some(owner_obj) = closure.object()
                    && let (Some(owner_id), Some(generation)) =
                        (owner_obj.object_id(), owner_obj.call_generation())
                {
                    if let Some(resolved) = site.lookup_object(owner_id, generation) {
                        match resolved {
                            ResolvedCall::Script { callee, bound } => {
                                if let Some(context) = callee.context() {
                                    let receiver = match &bound {
                                        ResolvedReceiver::Inherit => {
                                            closure.objthis().or_else(|| frame.receiver_ref())
                                        }
                                        ResolvedReceiver::Owner => Some(owner_obj),
                                        ResolvedReceiver::Other(other) => Some(other),
                                    };
                                    let answer = machine.run_frame_borrowed(
                                        context.code(),
                                        Some(context),
                                        receiver,
                                        listed,
                                        0,
                                    )?;
                                    store_answer(frame, call.result, answer);
                                    return Ok(());
                                }
                            }
                            ResolvedCall::NativeStatic { class, func } => {
                                let objthis = closure
                                    .objthis()
                                    .or_else(|| frame.receiver_ref())
                                    .map(|handle| &**handle);
                                let result_needed = call.result != Slot::DISCARD;
                                let answer = with_result_needed(result_needed, || {
                                    gather_with(machine, listed, |arguments| {
                                        func(&class, arguments, objthis).map_err(|error| {
                                            let named = match code.value(name_idx) {
                                                Variant::String(text) => text,
                                                _ => machine.empty_name(),
                                            };
                                            named_call_fault(
                                                owner_obj.as_ref(),
                                                named,
                                                objthis,
                                                error,
                                            )
                                        })
                                    })
                                })?;
                                store_answer(frame, call.result, answer);
                                return Ok(());
                            }
                        }
                    }
                    if let Variant::String(named) = code.value(name_idx)
                        && !named.is_empty()
                    {
                        if let Some(Variant::Object(member_closure)) = owner_obj.rust_member(named)
                            && let Some(callee_obj) = member_closure.object()
                            && let Some(context) = callee_obj.context()
                            && context.kind() != ContextType::Property
                        {
                            let bound = match member_closure.objthis() {
                                None => BoundThis::Inherit,
                                Some(bound) if Rc::ptr_eq(bound, owner_obj) => BoundThis::Owner,
                                Some(bound) => BoundThis::Other(Rc::downgrade(bound)),
                            };
                            site.record(CallCache::Script {
                                owner: owner_id,
                                generation,
                                callee: Rc::downgrade(callee_obj),
                                bound,
                            });
                            let receiver = member_closure
                                .objthis()
                                .or_else(|| closure.objthis())
                                .or_else(|| frame.receiver_ref());
                            let answer = machine.run_frame_borrowed(
                                context.code(),
                                Some(context),
                                receiver,
                                listed,
                                0,
                            )?;
                            store_answer(frame, call.result, answer);
                            return Ok(());
                        }
                        if !named.eq_str(SORT_MEMBER)
                            && let Some((class, func)) = owner_obj.static_native_call(named)
                        {
                            site.record(CallCache::NativeStatic {
                                owner: owner_id,
                                generation,
                                class: Rc::downgrade(&class),
                                func: Rc::clone(&func),
                            });
                            let objthis = closure
                                .objthis()
                                .or_else(|| frame.receiver_ref())
                                .map(|handle| &**handle);
                            let result_needed = call.result != Slot::DISCARD;
                            let answer = with_result_needed(result_needed, || {
                                gather_with(machine, listed, |arguments| {
                                    func(&class, arguments, objthis).map_err(|error| {
                                        named_call_fault(owner_obj.as_ref(), named, objthis, error)
                                    })
                                })
                            })?;
                            store_answer(frame, call.result, answer);
                            return Ok(());
                        }
                    }
                }
            }
            Variant::String(text) => {
                if let Some(member) = site.lookup_string() {
                    let answer = gather_with(machine, listed, |arguments| {
                        member.call(text, arguments).map_err(string_fault)
                    })?;
                    store_answer(frame, call.result, answer);
                    return Ok(());
                }
                if let Variant::String(named) = code.value(name_idx)
                    && let Some(member) = StringMember::lookup(named)
                    && member != StringMember::Replace
                {
                    site.record(CallCache::StringMethod(member));
                    let answer = gather_with(machine, listed, |arguments| {
                        member.call(text, arguments).map_err(string_fault)
                    })?;
                    store_answer(frame, call.result, answer);
                    return Ok(());
                }
            }
            _ => {}
        }
    }
    execute(machine, code, frame, argv, call)
}

/// Executes a call instruction.
///
/// `argv` is the list the calling frame was given, which is what the spread
/// form reads, and `machine` is what runs the code a context callee is.
pub fn execute(
    machine: &Machine,
    code: &Code,
    frame: &mut Frame,
    argv: Argv<'_>,
    call: &Call,
) -> Result<(), Unwind> {
    // The writes a native member made to its caller's arguments, in the order it
    // made them. The frame they belong to is the instruction's own to change, so
    // the member is handed the call's arguments instead of the frame and the
    // writes land when the call returns; a list holds no allocation until one of
    // them does.
    let mut writes = Vec::new();
    // the caller's registers are read here and written after the call: the
    // instruction holds the frame, and the callee is handed the arguments
    let caller_frame: &Frame = frame;
    let answer = match call.arguments {
        // the caller's own list, unchanged; the call this frame is running was
        // handed values, not its caller's registers, so none is addressable here
        Arguments::Caller => dispatch(machine, code, caller_frame, argv, call, &mut writes),
        // a written list of registers, read where they lie in the caller's frame:
        // the callee's window takes each value from there, so nothing is gathered
        Arguments::Listed { start, count } => {
            let entries = code.stream.entries(start, count)?;
            let argv = Argv::listed(caller_frame, entries);
            dispatch(machine, code, caller_frame, argv, call, &mut writes)
        }
        // a list that splices: its values are gathered, because an array's
        // elements and this frame's surplus arguments do not lie in one place
        Arguments::Expanded { start, count } => {
            let mut values = machine.take_argument_list();
            let mut origins = Vec::new();
            let spliced = splice(
                code,
                caller_frame,
                argv,
                start,
                count,
                &mut values,
                &mut origins,
            );
            let answer = match spliced {
                Ok(()) => {
                    let argv = Argv::spliced(&values, &origins);
                    dispatch(machine, code, caller_frame, argv, call, &mut writes)
                }
                Err(unwind) => Err(unwind),
            };
            machine.give_argument_list(values);
            answer
        }
    };
    // the writes land before the answer is stored, so a write to the register the
    // answer goes to loses to the answer
    for (slot, value) in writes {
        frame.store(slot, value);
    }
    frame.store(call.result, answer?);
    Ok(())
}

/// Executes one call, with `writes` collecting what a native member wrote to the
/// caller's arguments.
fn dispatch(
    machine: &Machine,
    code: &Code,
    frame: &Frame,
    argv: Argv<'_>,
    call: &Call,
    writes: &mut Vec<(Slot, Variant)>,
) -> Result<Variant, Unwind> {
    // the member's name comes before the argument list, and a name that does not
    // read as text is the conversion's failure rather than the callee's
    let name = match call.named {
        Name::None => None,
        Name::Constant(index) => Some(text_of(code.value(index))?),
        Name::Register(slot) => Some(text_of(frame.slot(slot))?),
    };
    // the callee stays where the caller laid it: the call reads it and hands it
    // to a surface that keeps its own copy when it needs one, so an owned copy
    // here would be one handle gained and released per call for nothing
    let value = frame.slot(call.callee);
    // a form that names no member passes the empty name
    let named = match &name {
        Some(name) => name.as_ref(),
        None => machine.empty_name(),
    };
    // the two member forms divert a text and a byte string to their own surface
    let diverted = match (&name, value) {
        (Some(_), Variant::String(text)) => Some(string_call(machine, text, named, argv)?),
        (Some(_), Variant::Octet(octet)) => Some(octet_call(machine, octet, named, argv)?),
        _ => None,
    };
    // the receiver is the caller's own register, read and not copied: only a
    // call that lays out a frame keeps it, and that frame takes its copy there
    let receiver = frame.receiver_ref();
    let mut caller = Caller {
        argv,
        result_needed: call.result != Slot::DISCARD,
        receiver,
        global: machine.global.as_ref(),
        writes,
    };
    match diverted {
        Some(answer) => Ok(answer),
        None => with_caller(machine, &mut caller, |caller| {
            call_value(
                machine,
                value,
                named,
                argv,
                receiver,
                call.construct,
                caller,
            )
        }),
    }
}

/// Calls the value a named lookup reached.
///
/// An object that carries no call of its own is called through its default
/// member: a property answers a call of its name with its getter, and the
/// value the getter answered takes the call. The property's own receiver wins
/// over the receiver the lookup was handed.
fn call_member_value(
    machine: &Machine,
    member: &Variant,
    named: &TjsString,
    argv: Argv<'_>,
    receiver: Option<&Rc<dyn Dispatch>>,
    construct: bool,
    caller: &mut Caller<'_, '_, '_>,
) -> Result<Variant, Unwind> {
    let none = machine.empty_name();
    if !construct && let Variant::Object(closure) = member {
        // the member was found, but a null value is not a callable: that is a
        // different failure from reaching a null object through its receiver
        if closure.is_null() {
            return Err(not_callable());
        }
        let reached = closure.objthis().or(receiver);
        if let Some(object) = closure.object()
            && object
                .context()
                .is_some_and(|context| context.kind() == ContextType::Property)
        {
            let answer = machine
                .member_get(object.as_ref(), none, MemberFlags::NONE, reached, None)
                .map_err(|fault| member_lookup_fault(fault, named))?;
            let reached = answer.objthis.as_ref().or(reached);
            return call_value(machine, &answer.value, none, argv, reached, false, caller);
        }
    }
    call_value(machine, member, none, argv, receiver, construct, caller)
}

/// The caller's side of a call: the arguments the callee was handed, whether the
/// caller keeps the answer, and the writes the callee made to those arguments.
///
/// A native member writes an argument back through [`CallerFrame`], and what it
/// writes is a register of the frame the call instruction runs in — a frame the
/// instruction itself is changing, and not one the member is handed. So the
/// writes are gathered here and laid down when the call returns; a member cannot
/// read back its own write, which is what makes the two orderings the same.
struct Caller<'a, 'w, 'g> {
    /// The arguments the call handed over, which is also where each one's
    /// register is.
    argv: Argv<'a>,
    /// Whether the caller keeps the call's answer.
    result_needed: bool,
    /// The receiver the call handed over, when it handed one.
    receiver: Option<&'a Rc<dyn Dispatch>>,
    /// The global object of the machine that made the call.
    global: Option<&'g Rc<dyn Dispatch>>,
    /// The writes the callee made, in the order it made them.
    writes: &'w mut Vec<(Slot, Variant)>,
}

impl CallerFrame for Caller<'_, '_, '_> {
    fn result_needed(&self) -> bool {
        self.result_needed
    }

    fn receiver(&self) -> Option<&Rc<dyn Dispatch>> {
        self.receiver
    }

    fn global(&self) -> Option<&Rc<dyn Dispatch>> {
        self.global
    }

    fn set_arg(&mut self, index: usize, value: &Variant) -> Result<(), ObjectError> {
        let slot = self
            .argv
            .origin(index)
            .ok_or(ObjectError::ArgumentOutOfRange)?;
        self.writes.push((slot, value.clone()));
        Ok(())
    }
}

/// The answer a value gives a call, with `receiver` borrowed for the call when
/// the value carries none of its own.
fn call_value<'a>(
    machine: &Machine,
    value: &'a Variant,
    named: &TjsString,
    argv: Argv<'_>,
    receiver: Option<&'a Rc<dyn Dispatch>>,
    construct: bool,
    caller: &mut Caller<'_, '_, '_>,
) -> Result<Variant, Unwind> {
    CALL_PENDING_THROWN.with(|slot| {
        slot.borrow_mut().take();
    });
    let callee = as_callee(value)?;
    // the receiver the callee is handed: the value's own, else the one the call
    // hands over. Both are borrowed: a value stored in a register keeps its own
    // handles, and the only frame that needs one of its own takes it there.
    let receiver = match callee.objthis {
        Some(objthis) => Some(objthis),
        None => receiver,
    };
    let holder = callee.object;
    let surface: &dyn Dispatch = &**holder;
    // a member the engine cannot hold lives on the handle itself, and a named
    // call reaches it before the engine's own member surface
    if !named.is_empty()
        && let Some(member) = surface.rust_member(named)
    {
        return call_member_value(machine, &member, named, argv, receiver, construct, caller);
    }
    // a value whose call is code is run by the machine, which is the only part
    // that has a frame to run it in
    if let Some(context) = surface.context() {
        if construct {
            // a construction makes an object and runs the class's code in it,
            // which is not a call of the code
            return context.construct_from(machine, argv);
        }
        return script_call(machine, context, holder, named, argv, receiver, caller);
    }
    // an object that answers a named call from its members hands the member
    // value over here, because a call that reaches code needs this machine
    if !construct
        && !named.is_empty()
        && let Some(member) = surface.func_member(named, borrowed(receiver))
    {
        let member = member.map_err(|error| lookup_fault(error, named))?;
        if !matches!(&member, Variant::Object(_)) {
            return Err(not_callable());
        }
        return call_member_value(machine, &member, named, argv, receiver, construct, caller);
    }
    // from here the member surface takes the values themselves and not a view of
    // a frame, so a register list is gathered into the list the machine keeps
    gather_with(machine, argv, |arguments| {
        // an instance member reads an object argument before its rule runs; a
        // class object has no instance, so its receiver is resolved first and
        // the member's call applies the same rule once the receiver is known
        if !construct && !named.is_empty() {
            check_object_arguments(surface, named, arguments)
                .map_err(|error| call_fault(error, Some(named)))?;
        }
        // a member whose rule runs code is served before the surface is asked,
        // because the surface has no frame and no machine to run one in
        if !construct
            && !named.is_empty()
            && let Some(answer) =
                comparator_sort(machine, surface, named, borrowed(receiver), arguments)
        {
            return answer;
        }
        let called = if construct {
            surface.create_new_with_caller(named, Some(arguments), borrowed(receiver), caller)
        } else {
            let answer =
                surface.func_call_with_caller(named, Some(arguments), borrowed(receiver), caller);
            match answer {
                Some(answer) => answer,
                None => surface.func_call(named, Some(arguments), borrowed(receiver)),
            }
        };
        match called {
            Ok(answer) => Ok(answer),
            Err(error @ ObjectError::CallNotServed) if !construct && named.is_empty() => {
                // A bound class member carries the name it was read as. The
                // call named nothing, so the name is asked of the callable
                // itself before its refusal is described.
                let carried = match surface.func_member(machine.empty_name(), borrowed(receiver)) {
                    Some(Ok(Variant::String(text))) => Some(text),
                    Some(Err(failure)) => return Err(call_fault(failure, None)),
                    None | Some(Ok(_)) => None,
                };
                if let Some(carried) = carried
                    && carried.eq_str(SORT_MEMBER)
                    && let Some(array) = receiver
                    && let Some(answer) = comparator_sort(
                        machine,
                        array.as_ref(),
                        &carried,
                        Some(array.as_ref()),
                        arguments,
                    )
                {
                    return answer;
                }
                // a native method with no usable native instance refuses before
                // it reads an argument, whether the receiver is absent or an
                // object the class did not make
                match is_native_function(surface) {
                    Ok(true) => Err(call_fault(invalid_object_context(), None)),
                    Ok(false) => Err(call_fault(error, Some(named))),
                    Err(unwind) => Err(unwind),
                }
            }
            Err(error @ ObjectError::CallNotServed) if !construct && !named.is_empty() => {
                // A call reached a surface that cannot serve the name, but the
                // value the name holds may still be a callable. Invoke it with
                // the arguments this call already has before describing a
                // failure; the fault path has no arguments to do so.
                match callable_member(machine, surface, named, receiver, arguments, caller) {
                    Some(answer) => answer,
                    None => Err(named_call_fault(surface, named, borrowed(receiver), error)),
                }
            }
            Err(error) if !construct && !named.is_empty() => {
                Err(named_call_fault(surface, named, borrowed(receiver), error))
            }
            Err(error) => Err(call_fault(error, Some(named))),
        }
    })
}

/// Runs the object's `finalize` member when it has a callable one.
///
/// An absent or non-callable finalizer is ignored, as the base object's
/// `FuncCall` does; a raise the finalizer makes travels to the caller.
pub(crate) fn call_finalizer(machine: &Machine, receiver: &Rc<dyn Dispatch>) -> Result<(), Unwind> {
    let name = TjsString::from("finalize");
    let member = match receiver.func_member(&name, Some(&**receiver)) {
        Some(Ok(member)) => member,
        _ => return Ok(()),
    };
    let Variant::Object(closure) = &member else {
        return Ok(());
    };
    if closure.is_null() {
        return Ok(());
    }
    let argv = Argv::values(&[]);
    let mut writes = Vec::new();
    let mut caller = Caller {
        argv,
        result_needed: false,
        receiver: Some(receiver),
        global: machine.global.as_ref(),
        writes: &mut writes,
    };
    with_caller(machine, &mut caller, |caller| {
        call_value(
            machine,
            &member,
            &TjsString::new(),
            argv,
            Some(receiver),
            false,
            caller,
        )
    })?;
    Ok(())
}

/// Invalidates `receiver`, running its finalizer first unless it is already
/// invalidating. A nested invalidation of the same object reports success and
/// leaves the object's state to the outer call.
pub(crate) fn invalidate_object(
    machine: &Machine,
    receiver: &Rc<dyn Dispatch>,
) -> Result<bool, Unwind> {
    if !receiver.is_valid() {
        return Ok(receiver.invalidate());
    }
    if !receiver.calls_finalizer() {
        return Ok(receiver.invalidate());
    }
    if !receiver.begin_invalidation() {
        return Ok(true);
    }
    struct InvalidationGuard<'a>(&'a dyn Dispatch);
    impl Drop for InvalidationGuard<'_> {
        fn drop(&mut self) {
            self.0.finish_invalidation();
        }
    }
    let guard = InvalidationGuard(receiver.as_ref());
    call_finalizer(machine, receiver)?;
    let answer = receiver.invalidate();
    drop(guard);
    Ok(answer)
}

/// Calls a named member of `value` with `arguments`.
///
/// This is the call a member instruction makes when its callee and arguments
/// are already values: the member is reached through the value's own surface,
/// and a native member reads `result_needed` from the caller it is handed.
pub(crate) fn call_named(
    machine: &Machine,
    value: &Variant,
    name: &TjsString,
    arguments: &[Variant],
    receiver: Option<&Rc<dyn Dispatch>>,
    result_needed: bool,
) -> Result<Variant, String> {
    let argv = Argv::values(arguments);
    let mut writes = Vec::new();
    let mut caller = Caller {
        argv,
        result_needed,
        receiver,
        global: machine.global.as_ref(),
        writes: &mut writes,
    };
    with_caller(machine, &mut caller, |caller| {
        call_value(machine, value, name, argv, receiver, false, caller)
    })
    .map_err(|unwind| super::throw::boundary_message(&unwind))
}

/// Calls a named member of `value`, reporting a script failure as the object
/// error a native member returns to its caller.
pub(crate) fn call_named_error(
    machine: &Machine,
    value: &Variant,
    name: &TjsString,
    arguments: &[Variant],
    receiver: Option<&Rc<dyn Dispatch>>,
    result_needed: bool,
) -> Result<Variant, ObjectError> {
    let argv = Argv::values(arguments);
    let mut writes = Vec::new();
    let mut caller = Caller {
        argv,
        result_needed,
        receiver,
        global: machine.global.as_ref(),
        writes: &mut writes,
    };
    with_caller(machine, &mut caller, |caller| {
        call_value(machine, value, name, argv, receiver, false, caller)
    })
    .map_err(script_failure)
}

/// Turns a script failure into the object error a native member reports,
/// keeping a thrown exception object reachable when a script catches it.
fn script_failure(unwind: Unwind) -> ObjectError {
    let message = super::throw::boundary_message(&unwind);
    if let Some(thrown) = unwind.thrown_value() {
        crate::vm::runtime::natives::exception::set_pending_thrown(&message, thrown.clone());
        CALL_PENDING_THROWN.with(|slot| {
            *slot.borrow_mut() = Some(thrown.clone());
        });
    }
    ObjectError::Engine(TjsString::from(message))
}

/// Calls the missing handler of an object with the arguments a member
/// lookup passes: the operation flag, the member name and the property
/// wrapper. None means the object has no callable missing member; an error
/// from running the handler travels as the call's failure.
pub(crate) fn call_missing_handler(
    machine: &Machine,
    object: &Rc<dyn Dispatch>,
    arguments: &[Variant],
) -> Result<Option<Variant>, ObjectError> {
    let missing = TjsString::from("missing");
    let member = match object.func_member(&missing, Some(object.as_ref())) {
        Some(Ok(member)) => member,
        Some(Err(_)) | None => return Ok(None),
    };
    let Variant::Object(closure) = &member else {
        return Ok(None);
    };
    if closure.is_null() {
        return Ok(None);
    }
    let argv = Argv::values(arguments);
    let mut writes = Vec::new();
    let mut caller = Caller {
        argv,
        result_needed: true,
        receiver: Some(object),
        global: machine.global.as_ref(),
        writes: &mut writes,
    };
    let answer = with_caller(machine, &mut caller, |caller| {
        call_member_value(
            machine,
            &member,
            &missing,
            argv,
            Some(object),
            false,
            caller,
        )
    });
    match answer {
        Ok(value) => Ok(Some(value)),
        Err(unwind) => Err(script_failure(unwind)),
    }
}

/// The answer a `sort` whose order is a comparator gives, when the call is
/// one.
///
/// The comparator is a value whose call is code, so the array publishes the
/// call and the machine here runs it: the two elements go to [`call_scripted`],
/// which is the route every call with no name takes. `None` means the call is
/// not a comparator sort, and the member surface answers it as it answers any
/// other member.
fn comparator_sort(
    machine: &Machine,
    holder: &dyn Dispatch,
    named: &TjsString,
    receiver: Option<&dyn Dispatch>,
    arguments: &[Variant],
) -> Option<Result<Variant, Unwind>> {
    let sort = ComparatorSort::parse(named, holder, arguments)?;
    let mut script = |value: &Variant, arguments: &[Variant]| {
        call_scripted(machine, value, arguments).map_err(SortFailure::Raised)
    };
    let answer = sort
        .sort(holder, &mut script)
        .map_err(|failure| match failure {
            SortFailure::Refused(error) => named_call_fault(holder, named, receiver, error),
            SortFailure::Raised(unwind) => unwind,
        });
    Some(answer)
}

/// Calls `value` with `arguments` the way a call that names no member does.
///
/// The call hands over no receiver, so a callee with none of its own sees the
/// empty receiver, and it is the machine's call and not a second one: a raise
/// the code leaves crosses the caller that asked for it.
fn call_scripted(
    machine: &Machine,
    value: &Variant,
    arguments: &[Variant],
) -> Result<Variant, Unwind> {
    let none = machine.empty_name();
    // the arguments are values this call owns and not registers of a frame, so
    // a callee that writes one back finds no slot to write and is refused
    let mut writes = Vec::new();
    let mut caller = Caller {
        argv: Argv::values(arguments),
        result_needed: true,
        receiver: None,
        global: machine.global.as_ref(),
        writes: &mut writes,
    };
    with_caller(machine, &mut caller, |caller| {
        call_value(
            machine,
            value,
            none,
            Argv::values(arguments),
            None,
            false,
            caller,
        )
    })
}

/// The answer a value whose call is code gives.
///
/// A context is code: a call that names no member runs the context's own body,
/// and a call that names one is the member the name reaches — the context's own
/// store, then its parent's, and, through the frame's own `this` view, the
/// object behind the context — called with no name of its own.
fn script_call<'a>(
    machine: &Machine,
    context: &ContextObject,
    holder: &'a Rc<dyn Dispatch>,
    named: &TjsString,
    argv: Argv<'_>,
    receiver: Option<&'a Rc<dyn Dispatch>>,
    caller: &mut Caller<'_, '_, '_>,
) -> Result<Variant, Unwind> {
    // a property's context is not callable: the engine answers the invalid type
    if context.kind() == ContextType::Property {
        return Err(not_callable());
    }
    if named.is_empty() {
        return machine.run_frame_borrowed(context.code(), Some(context), receiver, argv, 0);
    }
    // the receiver a named call works on: the one the call hands over, and the
    // object the call was made on when it hands over none
    let receiver = match receiver {
        Some(receiver) => Some(receiver),
        None => Some(holder),
    };
    // the lookup reads a class object's base classes too, and a base that
    // answers may carry a receiver of its own
    let member = machine
        .member_get(holder.as_ref(), named, MemberFlags::NONE, receiver, None)
        .map_err(|fault| member_lookup_fault(fault, named))?;
    let receiver = member.objthis.as_ref().or(receiver);
    let Variant::Object(closure) = &member.value else {
        return Err(not_callable());
    };
    if closure.is_null() {
        return Err(not_callable());
    }
    // the member is called with no name of its own, which is what the engine's
    // base object does once the lookup has answered
    let none = machine.empty_name();
    call_value(machine, &member.value, none, argv, receiver, false, caller)
}

/// The answer a text gives a member call.
///
/// A name the text's table does not hold is a missing member, which is the same
/// failure a member read of that name raises. A member whose rule calls a
/// member of the value it is given reaches that member through the machine, so
/// a script there runs with its own receiver and a raise it makes travels.
fn string_call(
    machine: &Machine,
    text: &TjsString,
    name: &TjsString,
    argv: Argv<'_>,
) -> Result<Variant, Unwind> {
    let member = StringMember::lookup(name).ok_or_else(|| member_not_found(name))?;
    gather_with(machine, argv, |arguments| {
        if member == StringMember::Replace
            && member.arity().accepts(arguments.len())
            && let Some(pattern) = arguments.first()
            && matches!(pattern, Variant::Object(_))
        {
            // the member the call was handed to receives the text as its first
            // argument, in the place the object it was handed to occupied
            let mut handed = arguments.to_vec();
            handed[0] = Variant::String(text.clone());
            return delegated_call(machine, pattern, name, &handed, || {
                member.call(text, arguments).map_err(string_fault)
            });
        }
        member.call(text, arguments).map_err(string_fault)
    })
}

/// A call a built-in member hands to a member of the value it was given.
///
/// The engine calls the named member on that value: a member holding code runs,
/// and a raise out of it travels. It does not test the call's own failure, so a
/// value with no callable member leaves the built-in member to answer; only
/// those refusals fall back, never a failure from the member's own code.
fn delegated_call(
    machine: &Machine,
    value: &Variant,
    name: &TjsString,
    arguments: &[Variant],
    fallback: impl FnOnce() -> Result<Variant, Unwind>,
) -> Result<Variant, Unwind> {
    let mut writes = Vec::new();
    let mut caller = Caller {
        argv: Argv::values(arguments),
        result_needed: true,
        receiver: None,
        global: machine.global.as_ref(),
        writes: &mut writes,
    };
    match with_caller(machine, &mut caller, |caller| {
        call_value(
            machine,
            value,
            name,
            Argv::values(arguments),
            None,
            false,
            caller,
        )
    }) {
        Ok(answer) => Ok(answer),
        Err(fault) if member_refused(&fault) => fallback(),
        Err(fault) => Err(fault),
    }
}

/// The failures a delegated call's caller does not test.
///
/// A native method that returns a failure rather than throwing is one of them:
/// the engine discards its return code and leaves the destination as it was.
/// The native-instance refusal reaches here as the engine's own message, so it
/// is matched by its text rather than by a generic script-error arm.
fn member_refused(unwind: &Unwind) -> bool {
    let native_refusal = match invalid_object_context() {
        ObjectError::Engine(text) => unwind.text() == Some(&text),
        _ => false,
    };
    native_refusal
        || matches!(
            unwind.fault(),
            Fault::Raised(
                Raise::MemberNotFound
                    | Raise::NotCallable
                    | Raise::InvalidObject
                    | Raise::Convert { to: "Object" }
            )
        )
}

/// The raise a text member's failure becomes.
///
/// The failures of a member's own rule are the engine's own messages: a count it
/// does not accept, a format string it cannot read, and a value it cannot
/// convert.
fn string_fault(error: StringError) -> Unwind {
    match error {
        StringError::ParameterCount { .. } => Raise::ParameterCount.into(),
        StringError::FormatString => Raise::FormatString.into(),
        StringError::Convert { error } => super::op::refused_conversion(error),
        StringError::LengthOutOfRange => Raise::RangeError.into(),
        StringError::Delegated(error) => call_fault(error, None),
    }
}

/// The answer a byte string gives a member call.
fn octet_call(
    machine: &Machine,
    octet: &Octet,
    name: &TjsString,
    argv: Argv<'_>,
) -> Result<Variant, Unwind> {
    let member = OctetMember::lookup(name).ok_or_else(|| member_not_found(name))?;
    gather_with(machine, argv, |arguments| {
        member
            .call(octet, arguments)
            .map_err(|error| octet_fault(error, arguments))
    })
}

/// The raise a byte-string member's failure becomes.
///
/// A parameter the member does not accept is the engine's invalid argument, and
/// a template the pack rule cannot read names its own message: the engine has
/// one message per kind of character it did not read or cannot serve.
fn octet_fault(error: OctetError, arguments: &[Variant]) -> Unwind {
    match error {
        OctetError::InvalidParameter { .. } => Raise::InvalidParameter.into(),
        OctetError::ParameterCount { .. } => Raise::ParameterCount.into(),
        OctetError::Pack(PackError::UnknownTemplate) => Raise::UnknownPackTemplate.into(),
        OctetError::Pack(PackError::BitString) => Raise::UnknownBitString.into(),
        OctetError::Pack(PackError::HexString) => Raise::UnknownHexString.into(),
        OctetError::Pack(PackError::Unsupported) => unsupported_pack_template(arguments),
        OctetError::Pack(_) | OctetError::Array(_) => Raise::NotCallable.into(),
    }
}

/// The refusal the engine answers for a template field it does not serve.
///
/// The first unsupported field decides the message, which is why the template
/// is read in the order it was written.
fn unsupported_pack_template(arguments: &[Variant]) -> Unwind {
    let Some(value) = arguments.first() else {
        return Raise::ParameterCount.into();
    };
    let text = match text_of(value) {
        Ok(text) => text,
        Err(fault) => return fault,
    };
    for unit in text.as_utf16() {
        let message = match char::from_u32(u32::from(*unit)) {
            Some('u') => "Not supported uuencode",
            Some('w') => "Not supported BER",
            Some('p') => "Not supported unpack 'lp'",
            Some('P') => "Not supported unpack 'p'",
            _ => continue,
        };
        return Unwind::raised(Raise::ScriptError).with_text(TjsString::from(message));
    }
    Raise::NotCallable.into()
}

/// The arguments a list that splices hands over, in the order the instruction
/// writes them, with the caller register each of them was read from.
///
/// A list that splices is the one form whose values do not lie in one place: an
/// array's elements are read from the array, and the caller's surplus arguments
/// from the list this frame was handed. The values are gathered in `values`,
/// which the call gives back when it returns, and `origins` records, per
/// argument, the caller register it came from — a value a splice expanded came
/// from none.
fn splice(
    code: &Code,
    frame: &Frame,
    argv: Argv<'_>,
    start: u32,
    count: u32,
    values: &mut Vec<Variant>,
    origins: &mut Vec<Option<Slot>>,
) -> Result<(), Unwind> {
    let entries = code.stream.entries(start, count)?;
    values.reserve(entries.len());
    origins.clear();
    for entry in entries {
        match *entry {
            Argument::Value(slot) => {
                values.push(frame.slot(slot).clone());
                origins.push(Some(slot));
            }
            Argument::Expand(slot) => splice_array(values, frame, slot)?,
            Argument::ExpandCaller => splice_caller(values, argv, code)?,
        }
        origins.resize(values.len(), None);
    }
    Ok(())
}

/// Calls `surface` with the argument values as a slice, avoiding buffer
/// allocation and copying for zero- and one-argument register lists.
///
/// The object surfaces take the values themselves and not a view of a frame, so
/// a multi-argument register list is gathered into the list the machine keeps
/// between calls; the list a splice built, the caller's own list, and a
/// zero- or single-argument register list are handed over where they lie.
#[inline(always)]
fn gather_with<T>(
    machine: &Machine,
    argv: Argv<'_>,
    surface: impl FnOnce(&[Variant]) -> Result<T, Unwind>,
) -> Result<T, Unwind> {
    match argv {
        Argv::Values(values) | Argv::Spliced { values, .. } => surface(values),
        Argv::Listed { frame, entries } => match entries {
            [] => surface(&[]),
            [Argument::Value(slot)] => surface(std::slice::from_ref(frame.slot(*slot))),
            [Argument::Value(first), Argument::Value(second)] => {
                let pair = [frame.slot(*first).clone(), frame.slot(*second).clone()];
                surface(&pair)
            }
            _ => gather_listed(machine, argv, surface),
        },
    }
}

/// Gathers a multi-argument register list into the machine's reusable buffer.
#[cold]
#[inline(never)]
fn gather_listed<T>(
    machine: &Machine,
    argv: Argv<'_>,
    surface: impl FnOnce(&[Variant]) -> Result<T, Unwind>,
) -> Result<T, Unwind> {
    let mut gathered = machine.take_argument_list();
    let answer = match argv.gathered(&mut gathered) {
        Ok(values) => surface(values),
        Err(fault) => Err(fault.into()),
    };
    machine.give_argument_list(gathered);
    answer
}

/// Splices the elements of the array a register holds.
///
/// A value that is not an array is refused, because the expansion names the
/// array it expands rather than answering an empty list.
fn splice_array(arguments: &mut Vec<Variant>, frame: &Frame, slot: Slot) -> Result<(), Unwind> {
    let value = frame.slot(slot);
    let callee = as_callee(value)?;
    let object = callee.object;
    let names = object.class_names();
    if !names
        .iter()
        .any(|name| name == &TjsString::from(ARRAY_CLASS))
    {
        return Err(not_an_array(value));
    }
    let objthis = callee.objthis.map(|handle| &**handle);
    let count = object.prop_get(&TjsString::from(ARRAY_COUNT), MemberFlags::NONE, objthis)?;
    let count = count.to_integer().map_err(op::refused_conversion)?;
    let count =
        usize::try_from(count).map_err(|_| Fault::Broken("an array's count is out of range"))?;
    for index in 0..count {
        let index = i64::try_from(index).map_err(|_| Fault::Broken("an array is too long"))?;
        let element = object.prop_get_by_num(index, MemberFlags::NONE, objthis)?;
        arguments.push(element);
    }
    Ok(())
}

/// Splices the caller's surplus arguments.
///
/// The surplus starts at the signature's spread base and runs to the end of the
/// list the caller was given. This is the form that proves there is no capture:
/// what is spliced is the caller's own list, read now.
fn splice_caller(arguments: &mut Vec<Variant>, argv: Argv<'_>, code: &Code) -> Result<(), Unwind> {
    let base = code.func_decl_unnamed_arg_array_base;
    if base < 0 {
        return Ok(());
    }
    let base =
        usize::try_from(base).map_err(|_| Fault::Broken("a spread base is outside the list"))?;
    for index in base..argv.len() {
        arguments.push(argv.at(index)?.clone());
    }
    Ok(())
}

/// The object a call reaches and the receiver it carries.
struct Callee<'a> {
    /// The object the call is made on.
    object: &'a Rc<dyn Dispatch>,
    /// The receiver the value carries, when it carries one.
    objthis: Option<&'a Rc<dyn Dispatch>>,
}

/// The object and receiver a call reads from its value.
///
/// The engine reads the object part of a closure before it asks whether
/// anything can be called, so a null closure raises the null access here and a
/// non-null value that cannot be called keeps its own failure.
fn as_callee(value: &Variant) -> Result<Callee<'_>, Unwind> {
    let Variant::Object(closure) = value else {
        return Err(throw::conversion_refused("Object", value));
    };
    let Some(object) = closure.object() else {
        return Err(Raise::NullAccess.into());
    };
    Ok(Callee {
        object,
        objthis: closure.objthis(),
    })
}

/// The receiver a member surface reads.
///
/// A receiver travels as the handle a frame keeps it in, and a surface reads the
/// object behind it; borrowing the object here is what lets a call that only
/// hands the receiver over keep the one handle it already has.
fn borrowed(receiver: Option<&Rc<dyn Dispatch>>) -> Option<&dyn Dispatch> {
    receiver.map(|receiver| &**receiver)
}

/// The engine's own not-implemented object for a call of a native instance
/// whose default method has no implementation.
fn native_instance_not_callable() -> Unwind {
    let text = message::format(TJS_NOT_IMPLEMENTED, &[])
        .unwrap_or_else(|| String::from("Called method is not implemented"));
    let object = CustomObject::new(Vec::new());
    object
        .prop_set(
            &TjsString::from("message"),
            MemberFlags::ENSURE,
            &Variant::String(TjsString::from(text)),
            None,
        )
        .expect("a new object holds the message member");
    Unwind::thrown(Variant::Object(Closure::bound(Rc::new(object))))
}

/// The callable value a named member holds, invoked with this call's
/// arguments.
///
/// `None` means the member is absent or not callable, which leaves the failure
/// to the fault describer.
fn callable_member(
    machine: &Machine,
    holder: &dyn Dispatch,
    named: &TjsString,
    receiver: Option<&Rc<dyn Dispatch>>,
    arguments: &[Variant],
    caller: &mut Caller<'_, '_, '_>,
) -> Option<Result<Variant, Unwind>> {
    if let Ok(value) = holder.prop_get(
        named,
        MemberFlags::MUST_EXIST | MemberFlags::IGNORE_PROPERTY,
        borrowed(receiver),
    ) && let Variant::Object(closure) = &value
        && let Some(object) = closure.object()
    {
        let none = machine.empty_name();
        if object.context().is_some() {
            return Some(call_member_value(
                machine,
                &value,
                none,
                Argv::values(arguments),
                receiver,
                false,
                caller,
            ));
        }
        match is_native_function(object.as_ref()) {
            Ok(true) => {
                // The value the member holds is called on its own, as the
                // surface's own member rule does: the name reached it, but
                // it does not name the call of the value.
                return Some(call_member_value(
                    machine,
                    &value,
                    none,
                    Argv::values(arguments),
                    receiver,
                    false,
                    caller,
                ));
            }
            Ok(false) => {
                // A class static can hold an instance of the class rather
                // than a callable. Calling that value reaches the class's own
                // default member on the instance it holds.
                let held = object.class_names();
                let owner = holder.class_names();
                if owner.first().is_some_and(|name| held.contains(name)) {
                    // The engine refuses a call of a native instance that has
                    // no default method with its own invalid-type object, not
                    // with the script's exception class.
                    return Some(Err(native_instance_not_callable()));
                }
                return Some(call_member_value(
                    machine,
                    &value,
                    none,
                    Argv::values(arguments),
                    receiver,
                    false,
                    caller,
                ));
            }
            Err(unwind) => return Some(Err(unwind)),
        }
    }
    None
}

/// The raise a named call's failure becomes.
///
/// A call surface that refuses a name answers one of three failures. A name
/// the object does not hold is the member failure. A name the object holds as
/// a value that is not a method is the not-implemented failure. A method whose
/// object has no native instance refuses the call before it reads an argument,
/// which is the invalid-context failure.
fn named_call_fault(
    holder: &dyn Dispatch,
    name: &TjsString,
    receiver: Option<&dyn Dispatch>,
    error: ObjectError,
) -> Unwind {
    if !matches!(error, ObjectError::CallNotServed) {
        return call_fault(error, Some(name));
    }
    let reread = holder.prop_get(
        name,
        MemberFlags::MUST_EXIST | MemberFlags::IGNORE_PROPERTY,
        receiver,
    );
    match reread {
        Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist) => {
            match declares(holder, name) {
                Ok(true) => not_implemented(),
                Ok(false) => member_not_found(name),
                Err(error) => call_fault(error, Some(name)),
            }
        }
        Ok(Variant::Object(member)) => match (is_class_object(holder), is_native_method(&member)) {
            (Ok(true), Ok(true)) => call_fault(invalid_object_context(), Some(name)),
            (Ok(_), Ok(true)) => call_fault(ObjectError::CallNotServed, Some(name)),
            (Ok(_), Ok(false)) => not_implemented(),
            (Err(unwind), _) | (_, Err(unwind)) => unwind,
        },
        Ok(_) => not_implemented(),
        // a class object's value member has no instance to read it from, and
        // the call still answers the failure of calling that value
        Err(error) if error == invalid_object_context() => not_implemented(),
        Err(error) => call_fault(error, Some(name)),
    }
}

/// Whether the surface declares a name whose read answers nothing.
///
/// A native instance's value member is declared in the surface's own member
/// walk even when no value has been written to it. The walk answers names, not
/// values, so nothing runs to ask it.
fn declares(holder: &dyn Dispatch, name: &TjsString) -> Result<bool, ObjectError> {
    let mut found = false;
    holder.enum_members(MemberFlags::ENUM_NO_VALUE, &mut |candidate, _, _| {
        found = candidate == name;
        !found
    })?;
    Ok(found)
}

/// Whether the surface is a class object whose native methods need an instance.
fn is_class_object(holder: &dyn Dispatch) -> Result<bool, Unwind> {
    holder
        .is_instance_of(&TjsString::from("Class"), None)
        .map_err(Unwind::from)
}

/// Whether the value a class object published is a native method rather than
/// an instance the class static holds. A static that answers a live instance is
/// still a value member of that instance, which the engine calls as such.
fn is_native_method(member: &crate::vm::runtime::variant::Closure) -> Result<bool, Unwind> {
    let Some(object) = member.object() else {
        return Ok(false);
    };
    is_native_function(object.as_ref())
}

/// Whether an object is a native function rather than a script context.
fn is_native_function(object: &dyn Dispatch) -> Result<bool, Unwind> {
    object
        .is_instance_of(&TjsString::from("Function"), None)
        .map_err(Unwind::from)
}

/// The raise a failed call becomes.
///
/// A value that cannot serve a call is not a failure of the object surface but
/// the language's own "this is not callable", so it travels as a raise a script
/// can catch rather than as a refusal the caller cannot see.
fn call_fault(error: ObjectError, name: Option<&TjsString>) -> Unwind {
    match error {
        ObjectError::CallNotServed => Raise::NotCallable.into(),
        ObjectError::ParameterCount => Raise::ParameterCount.into(),
        ObjectError::NotImplemented => not_implemented(),
        ObjectError::MemberNotFound | ObjectError::MemberMustExist => match name {
            Some(name) => member_not_found(name),
            None => Unwind::from(error),
        },
        ObjectError::InvalidObject => Raise::InvalidObject.into(),
        // a call names a member, and a value that has no default member is the
        // same language failure as a value that cannot be called
        ObjectError::InvalidType => Raise::NotCallable.into(),
        ObjectError::ArgumentOutOfRange => Unwind::raised(Raise::ScriptError)
            .with_text(TjsString::from(ObjectError::ArgumentOutOfRange.to_string())),
        // The engine ran the call and reported its own failure; a throw the
        // missing handler made is restored from the pending slot, otherwise
        // the message is the raise's text.
        ObjectError::Engine(text) => engine_failure_unwind(text),
        ObjectError::NoIdentity => Unwind::raised(Raise::ScriptError)
            .with_text(TjsString::from(ObjectError::NoIdentity.to_string())),
        ObjectError::NoCanonicalId => Unwind::raised(Raise::ScriptError)
            .with_text(TjsString::from(ObjectError::NoCanonicalId.to_string())),
    }
}

/// The unwind an engine failure becomes: a value a script threw across a native
/// boundary is restored from the pending slot under the message, and any other
/// engine failure keeps its message as the raise's text.
fn engine_failure_unwind(text: TjsString) -> Unwind {
    let call_thrown = CALL_PENDING_THROWN.with(|slot| slot.borrow_mut().take());
    let exception_pending = crate::vm::runtime::natives::exception::take_pending_thrown(&text);
    if let Some(thrown) = exception_pending {
        return Unwind::thrown(thrown);
    }
    if let Some(thrown) = call_thrown {
        return Unwind::thrown(thrown);
    }
    Unwind::raised(Raise::ScriptError).with_text(text)
}

/// The raise for a value that names no object to call.
fn not_callable() -> Unwind {
    Raise::NotCallable.into()
}

/// The raise for a member whose value cannot be called.
fn not_implemented() -> Unwind {
    Unwind::raised(Raise::ScriptError).with_text(TjsString::from(NOT_IMPLEMENTED))
}

/// The raise a name a call reaches answers when a member surface's probe fails.
///
/// A surface that refused the name is the call's own failure, and a raise out
/// of the code that reaches a base class is the code's.
fn member_lookup_fault(fault: MemberFault, name: &TjsString) -> Unwind {
    match fault {
        MemberFault::Surface(error) => lookup_fault(error, name),
        MemberFault::Raised(unwind) => unwind,
    }
}

/// The raise a name a call reaches answers when the lookup fails.
///
/// A name the callee does not hold is the language's own failure, which a script
/// can catch, and the message names the member; any other failure of the object
/// is the object's own.
fn lookup_fault(error: ObjectError, name: &TjsString) -> Unwind {
    match error {
        ObjectError::MemberNotFound | ObjectError::MemberMustExist => member_not_found(name),
        // a name the object declares as a property has no call implementation,
        // which the engine raises rather than failing the machine
        ObjectError::NotImplemented => not_implemented(),
        // A throw the missing handler makes crosses the lookup as its message;
        // the pending slot holds the value the script threw, so the failure
        // carries that value itself into the caller's catch.
        ObjectError::Engine(text) => engine_failure_unwind(text),
        other => Unwind::from(other),
    }
}

/// The raise for an expansion whose value is not an array.
fn not_an_array(value: &Variant) -> Unwind {
    throw::conversion_refused("Array", value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::codegen::opcode::vm;
    use crate::vm::runtime::array::ArrayObject;
    use crate::vm::runtime::object::{CustomObject, Dispatch};
    use std::cell::RefCell;
    use std::rc::Rc;

    /// What one call was handed.
    #[derive(Default)]
    struct Seen {
        /// 1 for a call, 2 for a construction, 0 for neither.
        called: u32,
        /// The member the instruction named.
        name: String,
        /// The class name of the receiver the callee was handed.
        receiver: Option<String>,
        /// The arguments the callee was handed.
        arguments: Vec<Variant>,
    }

    /// A value that answers a call and records what it was given.
    struct Callee {
        answer: Variant,
        serves: bool,
        seen: RefCell<Seen>,
    }

    impl Callee {
        fn new(answer: Variant) -> Rc<Self> {
            Rc::new(Self {
                answer,
                serves: true,
                seen: RefCell::new(Seen::default()),
            })
        }

        fn silent() -> Rc<Self> {
            Rc::new(Self {
                answer: Variant::Void,
                serves: false,
                seen: RefCell::new(Seen::default()),
            })
        }

        fn record(
            &self,
            called: u32,
            name: &TjsString,
            argv: Option<&[Variant]>,
            objthis: Option<&dyn Dispatch>,
        ) -> Result<Variant, ObjectError> {
            let mut seen = self.seen.borrow_mut();
            seen.called = called;
            seen.name = name.to_string();
            seen.receiver = objthis.and_then(|o| o.class_names().first().map(|c| c.to_string()));
            seen.arguments = argv.map(|values| values.to_vec()).unwrap_or_default();
            if !self.serves {
                return Err(ObjectError::CallNotServed);
            }
            Ok(self.answer.clone())
        }

        fn seen(&self) -> (u32, String, Option<String>, Vec<Variant>) {
            let seen = self.seen.borrow();
            (
                seen.called,
                seen.name.clone(),
                seen.receiver.clone(),
                seen.arguments.clone(),
            )
        }
    }

    /// A native member with an out-parameter: it writes one of the caller's
    /// argument slots and answers a value, which is the shape the frame bridge's
    /// natives have.
    struct Out {
        /// The index it writes, and the value it writes there.
        write: (usize, Variant),
        /// The answer it gives.
        answer: Variant,
        /// The arguments the call handed it.
        seen: RefCell<Vec<Variant>>,
    }

    impl Out {
        fn new(write: (usize, Variant), answer: Variant) -> Rc<Self> {
            Rc::new(Self {
                write,
                answer,
                seen: RefCell::new(Vec::new()),
            })
        }

        fn handed(&self) -> Vec<Variant> {
            self.seen.borrow().clone()
        }
    }

    impl Dispatch for Out {
        fn prop_get(
            &self,
            _name: &TjsString,
            _flags: MemberFlags,
            _objthis: Option<&dyn Dispatch>,
        ) -> Result<Variant, ObjectError> {
            Err(ObjectError::MemberNotFound)
        }

        fn prop_set(
            &self,
            _name: &TjsString,
            _flags: MemberFlags,
            _value: &Variant,
            _objthis: Option<&dyn Dispatch>,
        ) -> Result<(), ObjectError> {
            Err(ObjectError::MemberNotFound)
        }

        fn delete_member(
            &self,
            _name: &TjsString,
            _flags: MemberFlags,
            _objthis: Option<&dyn Dispatch>,
        ) -> Result<(), ObjectError> {
            Err(ObjectError::MemberNotFound)
        }

        fn enum_members(
            &self,
            _flags: MemberFlags,
            _callback: &mut dyn FnMut(&TjsString, u32, &Variant) -> bool,
        ) -> Result<(), ObjectError> {
            Err(ObjectError::CallNotServed)
        }

        fn is_instance_of(
            &self,
            _class: &TjsString,
            _objthis: Option<&dyn Dispatch>,
        ) -> Result<bool, ObjectError> {
            Ok(false)
        }

        fn class_names(&self) -> Vec<TjsString> {
            vec![TjsString::from("out")]
        }

        fn is_valid(&self) -> bool {
            true
        }

        fn invalidate(&self) -> bool {
            false
        }

        fn add_class_name(&self, _name: &TjsString) -> Result<(), ObjectError> {
            Ok(())
        }

        fn func_call_with_caller(
            &self,
            _name: &TjsString,
            argv: Option<&[Variant]>,
            _objthis: Option<&dyn Dispatch>,
            caller: &mut dyn CallerFrame,
        ) -> Option<Result<Variant, ObjectError>> {
            *self.seen.borrow_mut() = argv.unwrap_or(&[]).to_vec();
            let (index, value) = &self.write;
            Some(caller.set_arg(*index, value).map(|()| self.answer.clone()))
        }
    }

    /// The value a call reaches for a native member with an out-parameter.
    fn out_value(callee: &Rc<Out>) -> Variant {
        let object: Rc<dyn Dispatch> = callee.clone();
        Variant::Object(Closure::with(Some(object), None))
    }

    impl Dispatch for Callee {
        fn prop_get(
            &self,
            _name: &TjsString,
            _flags: MemberFlags,
            _objthis: Option<&dyn Dispatch>,
        ) -> Result<Variant, ObjectError> {
            Err(ObjectError::MemberNotFound)
        }

        fn prop_set(
            &self,
            _name: &TjsString,
            _flags: MemberFlags,
            _value: &Variant,
            _objthis: Option<&dyn Dispatch>,
        ) -> Result<(), ObjectError> {
            Err(ObjectError::MemberNotFound)
        }

        fn delete_member(
            &self,
            _name: &TjsString,
            _flags: MemberFlags,
            _objthis: Option<&dyn Dispatch>,
        ) -> Result<(), ObjectError> {
            Err(ObjectError::MemberNotFound)
        }

        fn enum_members(
            &self,
            _flags: MemberFlags,
            _callback: &mut dyn FnMut(&TjsString, u32, &Variant) -> bool,
        ) -> Result<(), ObjectError> {
            Err(ObjectError::CallNotServed)
        }

        fn is_instance_of(
            &self,
            _class: &TjsString,
            _objthis: Option<&dyn Dispatch>,
        ) -> Result<bool, ObjectError> {
            Ok(false)
        }

        fn class_names(&self) -> Vec<TjsString> {
            vec![TjsString::from("callee")]
        }

        fn is_valid(&self) -> bool {
            true
        }

        fn invalidate(&self) -> bool {
            false
        }

        fn add_class_name(&self, _name: &TjsString) -> Result<(), ObjectError> {
            Ok(())
        }

        fn func_call(
            &self,
            name: &TjsString,
            argv: Option<&[Variant]>,
            objthis: Option<&dyn Dispatch>,
        ) -> Result<Variant, ObjectError> {
            self.record(1, name, argv, objthis)
        }

        fn create_new(
            &self,
            name: &TjsString,
            argv: Option<&[Variant]>,
            objthis: Option<&dyn Dispatch>,
        ) -> Result<Variant, ObjectError> {
            self.record(2, name, argv, objthis)
        }
    }

    /// An object whose class name says which receiver it is.
    fn receiver(name: &str) -> Rc<dyn Dispatch> {
        Rc::new(CustomObject::new([TjsString::from(name)]))
    }

    /// The value a call reaches: the callee, and the receiver it carries.
    fn value(callee: &Rc<Callee>, objthis: Option<Rc<dyn Dispatch>>) -> Variant {
        let object: Rc<dyn Dispatch> = callee.clone();
        Variant::Object(Closure::with(Some(object), objthis))
    }

    fn register(number: i32) -> i32 {
        crate::vm::codegen::opcode::vm_reg_addr(number)
    }

    fn code_of(words: Vec<i32>, data: Vec<Variant>) -> Code {
        Code {
            code: words,
            data,
            variable_reserve_count: 2,
            max_frame_count: 8,
            ..Code::default()
        }
        .decoded()
        .expect("the stream decodes")
    }

    /// A stream that stores the value at `%1` and answers what `op` stores in
    /// `%2`.
    fn one_call(op: &[i32], data: Vec<Variant>) -> Code {
        let mut words = vec![vm::CONST, register(1), 0];
        // the call's own words start at operand slot 1, so the register it
        // stores its answer in is named by the caller's stream
        words.extend_from_slice(op);
        words.extend_from_slice(&[vm::SRV, register(2), vm::RET]);
        code_of(words, data)
    }

    fn run(
        code: &Code,
        this: Option<Rc<dyn Dispatch>>,
        argv: &[Variant],
    ) -> Result<Variant, Unwind> {
        super::super::Machine::new().run(code, this, argv)
    }

    /// A value with no receiver of its own hands the callee the calling frame's
    /// receiver (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2114-2117`).
    #[test]
    fn a_call_hands_the_frame_receiver_when_the_value_has_none() {
        let callee = Callee::new(Variant::Integer(4));
        let code = one_call(
            &[vm::CALL, register(2), register(1), 0],
            vec![value(&callee, None)],
        );
        let answer = run(&code, Some(receiver("frame-this")), &[]).expect("the call runs");
        assert!(super::super::op::discern_equals(
            &answer,
            &Variant::Integer(4)
        ));
        let (called, name, seen_receiver, arguments) = callee.seen();
        assert_eq!(called, 1);
        assert_eq!(
            name, "",
            "a call that names no member passes the empty name"
        );
        assert_eq!(seen_receiver.as_deref(), Some("frame-this"));
        assert!(arguments.is_empty());
    }

    /// A value that carries a receiver hands that one, not the frame's
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2116`).
    #[test]
    fn a_call_hands_the_values_own_receiver_when_it_has_one() {
        let callee = Callee::new(Variant::Integer(4));
        let code = one_call(
            &[vm::CALL, register(2), register(1), 0],
            vec![value(&callee, Some(receiver("callee-this")))],
        );
        let _ = run(&code, Some(receiver("frame-this")), &[]).expect("the call runs");
        let (_, _, seen_receiver, _) = callee.seen();
        assert_eq!(seen_receiver.as_deref(), Some("callee-this"));
    }

    /// The two member forms name the member, one from the constant area and one
    /// from a register (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2148-2200`,
    /// `:2197-2250`).
    #[test]
    fn the_member_forms_name_the_member() {
        let direct = Callee::new(Variant::Integer(1));
        let code = one_call(
            &[vm::CALLD, register(2), register(1), register(1), 0],
            vec![value(&direct, None), Variant::String(TjsString::from("m"))],
        );
        let _ = run(&code, None, &[]).expect("the call runs");
        assert_eq!(direct.seen().1, "m");

        let indirect = Callee::new(Variant::Integer(1));
        let code = code_of(
            vec![
                vm::CONST,
                register(1),
                register(0),
                vm::CONST,
                register(3),
                register(1),
                vm::CALLI,
                register(2),
                register(1),
                register(3),
                0,
                vm::SRV,
                register(2),
                vm::RET,
            ],
            vec![
                value(&indirect, None),
                Variant::String(TjsString::from("k")),
            ],
        );
        let _ = run(&code, None, &[]).expect("the call runs");
        assert_eq!(indirect.seen().1, "k");
    }

    /// A construction asks the value to construct, not to call
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2128-2145`).
    #[test]
    fn a_construction_asks_the_value_to_construct() {
        let callee = Callee::new(Variant::Integer(9));
        let code = one_call(
            &[vm::NEW, register(2), register(1), 0],
            vec![value(&callee, None)],
        );
        let answer = run(&code, None, &[]).expect("the construction runs");
        assert!(super::super::op::discern_equals(
            &answer,
            &Variant::Integer(9)
        ));
        assert_eq!(callee.seen().0, 2);
    }

    /// A result register of zero is the discard register: the call happens and
    /// its answer is dropped (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2114`).
    #[test]
    fn a_call_without_a_result_slot_discards_the_answer() {
        let callee = Callee::new(Variant::Integer(7));
        let code = code_of(
            vec![
                vm::CONST,
                register(1),
                register(0),
                vm::CALL,
                0,
                register(1),
                0,
                vm::RET,
            ],
            vec![value(&callee, None)],
        );
        let answer = run(&code, None, &[]).expect("the call runs");
        assert_eq!(callee.seen().0, 1, "the call still happened");
        assert!(
            matches!(answer, Variant::Void),
            "nothing was stored, so the stream answers the empty value"
        );
    }

    /// A listed count passes that many registers, in order
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2078-2098`).
    #[test]
    fn a_listed_count_passes_that_many_registers() {
        let callee = Callee::new(Variant::Void);
        let code = code_of(
            vec![
                vm::CONST,
                register(1),
                register(0),
                vm::CONST,
                register(3),
                register(1),
                vm::CONST,
                register(4),
                register(2),
                vm::CALL,
                register(2),
                register(1),
                2,
                register(3),
                register(4),
                vm::RET,
            ],
            vec![
                value(&callee, None),
                Variant::Integer(7),
                Variant::Integer(8),
            ],
        );
        let _ = run(&code, None, &[]).expect("the call runs");
        let (_, _, _, arguments) = callee.seen();
        assert_eq!(arguments.len(), 2);
        assert!(super::super::op::discern_equals(
            &arguments[0],
            &Variant::Integer(7)
        ));
        assert!(super::super::op::discern_equals(
            &arguments[1],
            &Variant::Integer(8)
        ));
    }

    /// The pass-through count hands the callee the caller's own list, so the
    /// values are the ones the caller was given
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1994-2000`).
    #[test]
    fn the_pass_through_count_hands_the_caller_its_own_arguments() {
        let callee = Callee::new(Variant::Void);
        let code = one_call(
            &[vm::CALL, register(2), register(1), -1],
            vec![value(&callee, None)],
        );
        let argv = [Variant::Integer(11), Variant::String(TjsString::from("x"))];
        let _ = run(&code, None, &argv).expect("the call runs");
        let (_, _, _, arguments) = callee.seen();
        assert_eq!(arguments.len(), 2);
        assert!(super::super::op::discern_equals(&arguments[0], &argv[0]));
        assert!(super::super::op::discern_equals(&arguments[1], &argv[1]));
    }

    /// The three flags splice in written order: one register, an array's
    /// elements, then the caller's surplus from the spread base on
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2004-2077`).
    #[test]
    fn an_expanded_list_splices_each_flag_in_written_order() {
        let callee = Callee::new(Variant::Void);
        let array = Rc::new(ArrayObject::new());
        array.append(Variant::Integer(9)).expect("an element");
        array.append(Variant::Integer(10)).expect("an element");
        let expanded: Rc<dyn Dispatch> = array;
        let code = Code {
            code: vec![
                vm::CONST,
                register(1),
                register(0),
                vm::CONST,
                register(3),
                register(1),
                vm::CONST,
                register(4),
                register(2),
                vm::CALL,
                register(2),
                register(1),
                -2,
                3,
                0,
                register(3),
                1,
                register(4),
                2,
                0,
                vm::RET,
            ],
            data: vec![
                value(&callee, None),
                Variant::Integer(5),
                Variant::Object(Closure::bound(expanded)),
            ],
            variable_reserve_count: 2,
            max_frame_count: 8,
            func_decl_unnamed_arg_array_base: 1,
            ..Code::default()
        }
        .decoded()
        .expect("the stream decodes");
        let argv = [
            Variant::Integer(11),
            Variant::Integer(12),
            Variant::Integer(13),
        ];
        let _ = run(&code, None, &argv).expect("the call runs");
        let (_, _, _, arguments) = callee.seen();
        let expected = [5i64, 9, 10, 12, 13];
        assert_eq!(arguments.len(), expected.len(), "{arguments:?}");
        for (value, wanted) in arguments.iter().zip(expected) {
            assert!(super::super::op::discern_equals(
                value,
                &Variant::Integer(wanted)
            ));
        }
    }

    /// An expansion of a value that is not an array is refused rather than
    /// answering an empty list
    /// (`reference/krkr2/cpp/core/tjs2/tjsArray.cpp:1856-1863`).
    #[test]
    fn an_expansion_of_something_that_is_not_an_array_is_refused() {
        let callee = Callee::new(Variant::Void);
        let plain: Rc<dyn Dispatch> = Rc::new(CustomObject::new(Vec::new()));
        let code = Code {
            code: vec![
                vm::CONST,
                register(1),
                register(0),
                vm::CONST,
                register(4),
                register(1),
                vm::CALL,
                register(2),
                register(1),
                -2,
                1,
                1,
                register(4),
                vm::RET,
            ],
            data: vec![value(&callee, None), Variant::Object(Closure::bound(plain))],
            variable_reserve_count: 2,
            max_frame_count: 8,
            ..Code::default()
        }
        .decoded()
        .expect("the stream decodes");
        let answer = run(&code, None, &[]);
        assert!(matches!(
            answer,
            Err(unwind) if unwind.fault() == Fault::Raised(Raise::Convert { to: "Array" })
        ));
    }

    /// A value that cannot serve a call raises, and a script can see it
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2136-2138`).
    #[test]
    fn a_value_that_is_not_callable_raises() {
        let callee = Callee::silent();
        let code = one_call(
            &[vm::CALL, register(2), register(1), 0],
            vec![value(&callee, None)],
        );
        let answer = run(&code, None, &[]);
        assert!(matches!(
            answer,
            Err(unwind) if unwind.fault() == Fault::Raised(Raise::NotCallable)
        ));
    }

    /// A named call of a name the object does not hold is the member failure,
    /// not the call's not-callable failure
    /// (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1214-1229`,
    /// `reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2189-2191`).
    #[test]
    fn a_named_call_of_an_absent_member_raises_the_member_failure() {
        let object: Rc<dyn Dispatch> = Rc::new(CustomObject::new(Vec::new()));
        let code = one_call(
            &[vm::CALLD, register(2), register(1), register(1), 0],
            vec![
                Variant::Object(Closure::new(Rc::clone(&object))),
                Variant::String(TjsString::from("absent")),
            ],
        );
        let Err(unwind) = run(&code, None, &[]) else {
            panic!("a named call of an absent member answered");
        };
        assert_eq!(unwind.fault(), Fault::Raised(Raise::MemberNotFound));
        assert!(
            crate::vm::runtime::exec::throw::message_of(&unwind).contains("absent"),
            "the member failure names the member"
        );
    }

    /// A named call of a member whose value cannot be invoked is the call's
    /// own failure (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1170-1197`).
    #[test]
    fn a_named_call_of_a_present_noncallable_member_raises_not_callable() {
        let object = Rc::new(CustomObject::new(Vec::new()));
        object
            .prop_set(
                &TjsString::from("value"),
                MemberFlags::ENSURE,
                &Variant::from(1i64),
                None,
            )
            .expect("the member is stored");
        let object: Rc<dyn Dispatch> = object;
        let code = one_call(
            &[vm::CALLD, register(2), register(1), register(1), 0],
            vec![
                Variant::Object(Closure::new(object)),
                Variant::String(TjsString::from("value")),
            ],
        );
        let answer = run(&code, None, &[]);
        assert!(matches!(
            answer,
            Err(unwind) if unwind.fault() == Fault::Raised(Raise::NotCallable)
        ));
    }

    /// A stream that calls `name` on `callee` with `arguments` and answers what
    /// the call answered.
    fn member_call(callee: Variant, name: &str, arguments: &[Variant]) -> Code {
        let mut data = vec![callee, Variant::String(TjsString::from(name))];
        let mut words = vec![vm::CONST, register(1), 0];
        let mut slots = Vec::with_capacity(arguments.len());
        for (index, argument) in arguments.iter().enumerate() {
            // the argument registers follow the callee's, and each argument's
            // constant sits at its own slot
            let position = i32::try_from(index).expect("an argument fits a register") + 4;
            let slot = i32::try_from(index).expect("an argument fits a slot") + 2;
            data.push(argument.clone());
            words.extend_from_slice(&[vm::CONST, register(position), register(slot)]);
            slots.push(register(position));
        }
        words.extend_from_slice(&[vm::CALLD, register(2), register(1), register(1)]);
        words.push(i32::try_from(slots.len()).expect("a count fits"));
        words.extend_from_slice(&slots);
        words.extend_from_slice(&[vm::SRV, register(2), vm::RET]);
        code_of(words, data)
    }

    /// A text answers a member call from its own surface, and the call never
    /// reaches an object (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2148-2175`).
    #[test]
    fn a_text_answers_its_own_member_call() {
        let code = member_call(
            Variant::String(TjsString::from("abc")),
            "charAt",
            &[Variant::Integer(1)],
        );
        let answer = run(&code, None, &[]).expect("the call runs");
        assert!(super::super::op::discern_equals(
            &answer,
            &Variant::String(TjsString::from("b"))
        ));
    }

    /// A name the text's table does not hold is a missing member, even when the
    /// same name is a property the read diversion answers
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2583-2585`).
    #[test]
    fn a_text_has_no_member_its_table_does_not_hold() {
        let code = member_call(Variant::String(TjsString::from("abc")), "length", &[]);
        assert!(matches!(
            run(&code, None, &[]),
            Err(unwind) if unwind.fault() == Fault::Raised(Raise::MemberNotFound)
        ));
    }

    /// A text member's own count decides whether the call is served, and a count
    /// it does not accept is the engine's argument-count message
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2304-2312`,
    /// `reference/krkr2/cpp/core/tjs2/tjsError.cpp:272-273`).
    #[test]
    fn a_text_member_with_a_count_it_does_not_accept_raises() {
        let code = member_call(Variant::String(TjsString::from("abc")), "charAt", &[]);
        assert!(matches!(
            run(&code, None, &[]),
            Err(unwind) if unwind.fault() == Fault::Raised(Raise::ParameterCount)
        ));
    }

    /// A byte string answers its one member, and the answer is an array
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2586-2604`).
    #[test]
    fn a_byte_string_answers_unpack() {
        let code = member_call(
            Variant::from(Octet::from_slice(&[1, 2, 3])),
            "unpack",
            &[Variant::from("c3")],
        );
        let answer = run(&code, None, &[]).expect("the call runs");
        let Variant::Object(closure) = answer else {
            panic!("the answer is not an object");
        };
        let object = closure.object().cloned().expect("the answer is an array");
        let count = object
            .prop_get(&TjsString::from("count"), MemberFlags::NONE, None)
            .expect("the array has a count");
        assert!(super::super::op::discern_equals(
            &count,
            &Variant::Integer(3)
        ));
    }

    /// A byte string has no member its table does not hold
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2602-2604`).
    #[test]
    fn a_byte_string_has_no_member_its_table_does_not_hold() {
        let code = member_call(
            Variant::from(Octet::from_slice(&[1])),
            "pack",
            &[Variant::from("c")],
        );
        assert!(matches!(
            run(&code, None, &[]),
            Err(unwind) if unwind.fault() == Fault::Raised(Raise::MemberNotFound)
        ));
    }

    /// The two forms that do not name a member do not divert: a text is not a
    /// function and not a class
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2078-2112`,
    /// `:2128-2145`).
    #[test]
    fn the_forms_without_a_member_name_do_not_divert() {
        for opcode in [vm::CALL, vm::NEW] {
            let code = one_call(
                &[opcode, register(2), register(1), 0],
                vec![Variant::String(TjsString::from("abc"))],
            );
            assert!(
                matches!(
                    run(&code, None, &[]),
                    Err(unwind) if unwind.fault() == Fault::Raised(Raise::Convert { to: "Object" })
                ),
                "the instruction {opcode} diverted"
            );
        }
    }

    /// The body a context runs: `%2 = %-1.base + %-3`, which is the receiver's
    /// member and the first declared argument.
    fn receiver_and_argument_code() -> Code {
        Code {
            code: vec![
                vm::GPD,
                register(2),
                register(-1),
                register(0),
                vm::ADD,
                register(2),
                register(-3),
                vm::SRV,
                register(2),
                vm::RET,
            ],
            data: vec![Variant::String(TjsString::from("base"))],
            max_variable_count: 1,
            variable_reserve_count: 2,
            max_frame_count: 2,
            func_decl_arg_count: 1,
            ..Code::default()
        }
        .decoded()
        .expect("the stream decodes")
    }

    /// A script context is code: an unnamed call runs its body with the receiver
    /// the call hands it and the arguments the caller passed
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2788-2797`,
    /// `:704-731` for the argument layout).
    #[test]
    fn an_unnamed_call_of_a_context_runs_its_code() {
        let context = Rc::new(ContextObject::new(
            receiver_and_argument_code(),
            ContextType::Function,
            "f",
        ));
        let this = Rc::new(CustomObject::new(Vec::new()));
        this.prop_set(
            &TjsString::from("base"),
            MemberFlags::ENSURE,
            &Variant::Integer(100),
            None,
        )
        .expect("the receiver holds the member");
        let this: Rc<dyn Dispatch> = this;
        let callee: Rc<dyn Dispatch> = context;
        let code = code_of(
            vec![
                vm::CONST,
                register(1),
                register(0),
                vm::CONST,
                register(3),
                register(1),
                vm::CALL,
                register(2),
                register(1),
                1,
                register(3),
                vm::SRV,
                register(2),
                vm::RET,
            ],
            vec![Variant::Object(Closure::new(callee)), Variant::Integer(41)],
        );
        let answer = run(&code, Some(this), &[]).expect("the call runs");
        assert!(
            super::super::op::discern_equals(&answer, &Variant::Integer(141)),
            "the receiver's member plus the argument: 100 + 41"
        );
    }

    /// A named call of a context is the member the name reaches, called with no
    /// name of its own (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2809-2821`).
    #[test]
    fn a_named_call_of_a_context_calls_the_member_it_names() {
        let member = Rc::new(ContextObject::new(
            Code {
                code: vec![
                    vm::CONST,
                    register(1),
                    register(0),
                    vm::SRV,
                    register(1),
                    vm::RET,
                ],
                data: vec![Variant::Integer(7)],
                variable_reserve_count: 2,
                max_frame_count: 1,
                ..Code::default()
            }
            .decoded()
            .expect("the stream decodes"),
            ContextType::Function,
            "m",
        ));
        let holder = Rc::new(ContextObject::new(Code::default(), ContextType::Class, "C"));
        let member: Rc<dyn Dispatch> = member;
        holder
            .define(&TjsString::from("m"), Variant::Object(Closure::new(member)))
            .expect("the member is stored");
        let callee: Rc<dyn Dispatch> = holder;
        let code = code_of(
            vec![
                vm::CONST,
                register(1),
                register(0),
                vm::CALLD,
                register(2),
                register(1),
                register(1),
                0,
                vm::SRV,
                register(2),
                vm::RET,
            ],
            vec![
                Variant::Object(Closure::new(callee)),
                Variant::String(TjsString::from("m")),
            ],
        );
        let answer = run(&code, None, &[]).expect("the call runs");
        assert!(
            super::super::op::discern_equals(&answer, &Variant::Integer(7)),
            "the member answered seven"
        );
    }

    /// A name a context does not hold is a missing member, which a script can
    /// catch (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2248-2250`).
    #[test]
    fn a_named_call_of_a_context_that_holds_no_such_member_raises() {
        let callee: Rc<dyn Dispatch> =
            Rc::new(ContextObject::new(Code::default(), ContextType::Class, "C"));
        let code = code_of(
            vec![
                vm::CONST,
                register(1),
                register(0),
                vm::CALLD,
                register(2),
                register(1),
                register(1),
                0,
                vm::RET,
            ],
            vec![
                Variant::Object(Closure::new(callee)),
                Variant::String(TjsString::from("nope")),
            ],
        );
        let Err(unwind) = run(&code, None, &[]) else {
            panic!("a missing member does not answer");
        };
        assert_eq!(unwind.fault(), Fault::Raised(Raise::MemberNotFound));
        assert!(
            crate::vm::runtime::exec::throw::message_of(&unwind).contains("nope"),
            "the missing member raises its own name"
        );
    }

    /// A property's context is not callable: the engine answers the invalid type
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2799-2801`).
    #[test]
    fn a_property_context_is_not_callable() {
        let callee: Rc<dyn Dispatch> = Rc::new(ContextObject::new(
            Code::default(),
            ContextType::Property,
            "p",
        ));
        let code = one_call(
            &[vm::CALL, register(2), register(1), 0],
            vec![Variant::Object(Closure::new(callee))],
        );
        assert!(
            matches!(
                run(&code, None, &[]),
                Err(unwind) if unwind.fault() == Fault::Raised(Raise::NotCallable)
            ),
            "a property is not a function"
        );
    }

    /// A call made on the frame's own `this` view: the context in front holds no
    /// such member, so the object behind the context answers, which is the
    /// engine's own view rule
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:239-247`).
    #[test]
    fn a_named_call_through_the_this_view_reaches_the_object_behind_the_context() {
        let primary: Rc<dyn Dispatch> = Rc::new(ContextObject::new(
            Code::default(),
            ContextType::TopLevel,
            "global",
        ));
        let callee = Callee::new(Variant::Integer(9));
        let behind = Rc::new(CustomObject::new(Vec::new()));
        behind
            .prop_set(
                &TjsString::from("f"),
                MemberFlags::ENSURE,
                &value(&callee, None),
                None,
            )
            .expect("the object behind the context holds the member");
        let behind: Rc<dyn Dispatch> = behind;
        let view: Rc<dyn Dispatch> =
            Rc::new(super::super::ObjThisContext::new(primary, Some(behind)));
        let code = code_of(
            vec![
                vm::CONST,
                register(1),
                register(0),
                vm::CALLD,
                register(2),
                register(1),
                register(1),
                0,
                vm::SRV,
                register(2),
                vm::RET,
            ],
            vec![
                Variant::Object(Closure::new(view)),
                Variant::String(TjsString::from("f")),
            ],
        );
        let answer = run(&code, None, &[]).expect("the call runs");
        assert!(
            super::super::op::discern_equals(&answer, &Variant::Integer(9)),
            "the object behind the context answered"
        );
        let (called, name, _, _) = callee.seen();
        assert_eq!(called, 1, "the member value was called once");
        assert_eq!(name, "", "a member is called with no name of its own");
    }

    /// A native member's out-parameter lands in the caller's own register, and
    /// the argument list the call handed it keeps the values the call was made
    /// with: what a write reaches is the caller's register, which is the cell a
    /// by-reference parameter names
    /// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2076-2078`).
    #[test]
    fn an_out_parameter_reaches_the_caller_register() {
        let callee = Out::new((0, Variant::Integer(9)), Variant::Void);
        // %1 is the callee and %3 is the one argument; the answer the stream
        // reports is %3 itself, read after the call returned
        let code = code_of(
            vec![
                vm::CONST,
                register(1),
                0,
                vm::CONST,
                register(3),
                register(1),
                vm::CALL,
                register(2),
                register(1),
                1,
                register(3),
                vm::SRV,
                register(3),
                vm::RET,
            ],
            vec![out_value(&callee), Variant::Integer(1)],
        );
        let answer = run(&code, None, &[]).expect("the call runs");
        assert!(
            super::super::op::discern_equals(&answer, &Variant::Integer(9)),
            "the write reached the caller's argument register"
        );
        let handed = callee.handed();
        assert_eq!(handed.len(), 1);
        assert!(
            super::super::op::discern_equals(&handed[0], &Variant::Integer(1)),
            "the callee was handed the value the call was made with"
        );
    }

    /// The instruction lays the writes down before it stores the answer, so a
    /// write to the register the answer goes to loses to the answer.
    #[test]
    fn the_answer_wins_over_a_write_to_its_own_register() {
        let callee = Out::new((0, Variant::Integer(9)), Variant::Integer(5));
        // the call's result register is %3, the register the argument is in
        let code = code_of(
            vec![
                vm::CONST,
                register(1),
                0,
                vm::CONST,
                register(3),
                register(1),
                vm::CALL,
                register(3),
                register(1),
                1,
                register(3),
                vm::SRV,
                register(3),
                vm::RET,
            ],
            vec![out_value(&callee), Variant::Integer(1)],
        );
        let answer = run(&code, None, &[]).expect("the call runs");
        assert!(
            super::super::op::discern_equals(&answer, &Variant::Integer(5)),
            "the answer is stored after the write"
        );
    }

    /// A write past the arguments the call hands over is the out-of-range
    /// failure, which the call raises rather than storing an answer.
    #[test]
    fn an_out_parameter_past_the_list_is_out_of_range() {
        let callee = Out::new((1, Variant::Integer(9)), Variant::Void);
        let code = code_of(
            vec![
                vm::CONST,
                register(1),
                0,
                vm::CONST,
                register(3),
                register(1),
                vm::CALL,
                register(2),
                register(1),
                1,
                register(3),
                vm::SRV,
                register(3),
                vm::RET,
            ],
            vec![out_value(&callee), Variant::Integer(1)],
        );
        let failure = match run(&code, None, &[]) {
            Err(unwind) => unwind,
            Ok(value) => panic!("a write past the list answered {value:?}"),
        };
        assert_eq!(failure.fault(), Fault::Raised(Raise::ScriptError));
        assert_eq!(
            failure.text().map(|text| text.to_string()).as_deref(),
            Some("out-param index out of range")
        );
    }

    /// A list the call passes through names no register the callee may write, so
    /// a write to it is the same out-of-range failure.
    #[test]
    fn a_pass_through_list_names_no_register_to_write() {
        let callee = Out::new((0, Variant::Integer(9)), Variant::Void);
        let code = one_call(
            &[vm::CALL, register(2), register(1), -1],
            vec![out_value(&callee)],
        );
        let argv = [Variant::Integer(11)];
        let failure = match run(&code, None, &argv) {
            Err(unwind) => unwind,
            Ok(value) => panic!("a write through a passed list answered {value:?}"),
        };
        assert_eq!(failure.fault(), Fault::Raised(Raise::ScriptError));
    }
}
