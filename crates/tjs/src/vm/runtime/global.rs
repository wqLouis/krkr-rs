//! The global object: a scope's members, and the engine's view of them.
//!
//! A script's top-level scope is one object. A `var` the script declares and a
//! `function` it declares are members of the global scope, the class names it
//! reads are members too, and the object a script calls `this` at the top level
//! is this object.
//!
//! # Two homes, one owner per name
//!
//! The engine's global object is the object the engine's own code reaches its
//! globals through, and this object is what a Rust-run script's top-level scope
//! is. They cannot be the same object, so a name belongs to exactly one of
//! them, and the other holds a copy only for as long as it is being kept
//! current:
//!
//! * a name **this object created** — a `var`, a `function`, any assignment
//!   that made the member — is owned here, and the engine's global object
//!   holds a **projection** of it: the same value, written through before
//!   anything can read a global in the engine, so the engine's own code reads
//!   what the script wrote;
//! * a name the **engine created** stays the engine's: this object keeps no
//!   copy of it, reads it through the engine, and writes reach the engine.
//!
//! A read of a name this object owns never enters the engine, which is what
//! makes a script global as cheap as a register: the engine is asked only for a
//! name this object does not hold, and only for a member the engine may have
//! overwritten since its copy was written.
//!
//! # The record of a name's engine copy
//!
//! A name this object owns has at most one copy in the engine, and the object
//! keeps one record of that copy per name:
//!
//! * a name the engine is given a copy of is **pending** from the write that
//!   changed it until the copy is written, and **held** from then on, stamped
//!   with the moment the two were last known to match;
//! * a name the engine is never given — a class name the script shadowed — is
//!   the object's alone: the engine's own member of that name is a different
//!   thing;
//! * a name with no record has no copy in the engine: what this object holds is
//!   the only value there is.
//!
//! A write records the name, and the flush that keeps the engine current
//! rewrites the record once the copy is written. A read therefore answers an
//! owned name from one member lookup and one record lookup, and reads the
//! moment only when the record says the engine's copy was current before the
//! last entry — a pending copy and an absent one are this object's own value.
//!
//! # When the engine's copy is written
//!
//! A write records the name as pending; the copy is written when something
//! could read it in the engine — every entry into the engine through the
//! adapter ([`crate::vm::runtime::bridge`]) and the end of a script run — and
//! not at the write itself, because a loop over a script's own globals would
//! then pay a crossing per assignment. Nothing reads a global in the engine
//! except while the engine is running, and the engine only runs inside one of
//! those two moments.
//!
//! # When the engine may have overwritten a copy
//!
//! The engine's own code can write its global object: a script the engine
//! evaluates, a method of an engine object, a native that assigns one. A copy
//! that has not been confirmed since the last such entry may therefore differ
//! from the value this object holds, and answering it would be a second home
//! for the name.
//!
//! The scope counts the moments it enters the engine — one counter for the
//! crossings the adapter makes, plus the scripts the engine itself evaluated —
//! and every copy records the moment it was last known to match. A read of a
//! member whose copy is stamped with an earlier moment asks the engine once,
//! and:
//!
//! * adopts the value the engine holds, so the two agree again;
//! * drops the member when the engine no longer holds the name, because the
//!   engine's delete removed the only copy.
//!
//! Between two entries into the engine the stamp never changes, so a loop over
//! a script's own globals reads its own members and enters the engine never. A
//! member whose copy is pending or absent is answered from this object alone,
//! and the moment is not read at all.
//!
//! # The resolution order
//!
//! The object answers a name from three places, in this order:
//!
//! 1. its own members — the names the script created, and a class name it
//!    shadowed;
//! 2. the class objects its registry publishes — `Math`, `Exception`,
//!    `RegExp`, `Date`;
//! 3. the engine's global object, for a name that is neither of those.
//!
//! A name the object does not hold and the registry does not publish is asked
//! of the engine's global object as one source, not merged with it. A name none
//! of the three holds is absent — a different answer from a member that holds
//! the empty value, and the one `typeof` reports as `undefined`.
//!
//! A class name a script deletes stays deleted: the registry does not come back
//! through a deletion, and neither does the engine's copy of the name.

use std::cell::{Cell, RefCell, RefMut};
use std::fmt;
use std::rc::{Rc, Weak};

use super::bridge::CHandle;
use super::cache::MemberSite;
use super::member::MemberMap;
use super::natives::registry::NativeRegistry;
use super::object::{
    CustomObject, Dispatch, Identified, MemberFlags, MemberWrite, Missing, ObjectError, Through,
};
use super::string::TjsString;
use super::variant::{Closure, Variant};
use crate::Tjs2ValueId;

/// Whether `projected` is the engine copy of `owned`, whose receiver or
/// script context the engine cannot hold.
///
/// A value with no receiver is complete in the engine, so its projection is
/// adopted as it is. A value with a receiver keeps the owned form while the
/// engine copy still names the same object. A script context keeps the owned
/// form while the engine copy is its lossy Function handle.
fn keeps_receiver(owned: &Variant, projected: &Variant) -> bool {
    let (Variant::Object(owned), Variant::Object(projected)) = (owned, projected) else {
        return false;
    };
    let (Some(owned_object), Some(projected_object)) = (owned.object(), projected.object()) else {
        return false;
    };
    if owned.objthis().is_some() && Rc::ptr_eq(owned_object, projected_object) {
        return true;
    }
    let projected_function = projected_object
        .class_names()
        .iter()
        .any(|class| class.eq_str("Function"));
    owned_object.context().is_some()
        && projected_object.context().is_none()
        && projected_object.engine_id().is_none()
        && !projected_object.is_host_proxy()
        && projected_function
}

/// The failure an absent name is reported as.
///
/// A read that required the member answers [`ObjectError::MemberMustExist`],
/// and one that did not answers [`ObjectError::MemberNotFound`]; both mean the
/// name is not a member at all.
fn absent(flags: MemberFlags) -> ObjectError {
    if flags.contains(MemberFlags::MUST_EXIST) {
        ObjectError::MemberMustExist
    } else {
        ObjectError::MemberNotFound
    }
}

/// The state of a member's copy on the engine's global object.
///
/// One record per name says everything this object knows about that name's
/// copy, so a read asks it once and only a copy the engine holds costs the
/// moment comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mirror {
    /// The engine is never given a copy: the name is a class name the script
    /// shadowed, and the engine's member of that name is a different thing.
    Private,
    /// The engine's copy is behind the member's value.
    Pending,
    /// The engine holds the member's value as of this moment.
    Held(u64),
}

/// A scope's global object.
///
/// The members a script and the host declare live in a [`CustomObject`], the
/// class objects live in the registry in front of it, and the engine's global
/// object sits behind both as the one source this object does not own. A script
/// that writes a class name shadows it, and one that deletes it leaves the name
/// absent.
pub struct GlobalObject {
    /// The members the script and the host declared.
    members: CustomObject,
    /// The class objects the object publishes.
    natives: Rc<RefCell<NativeRegistry>>,
    /// The class names a script deleted.
    removed: RefCell<NameSet>,
    /// Whether `removed` is empty, cached to skip borrowing on every published
    /// class lookup.
    removed_empty: Cell<bool>,
    /// The names the engine's global object holds a copy of, with the state of
    /// that copy: pending, held as of a moment, or never given to the engine.
    mirror: RefCell<MemberMap<Mirror>>,
    /// The members written since the engine's copy was last kept current.
    ///
    /// A write reaches the engine when something could read it there — an
    /// engine call, an engine script, the end of the script that wrote it —
    /// not at the write itself, because a loop over a script's own globals
    /// must not pay a crossing per assignment.
    pending: RefCell<MemberMap<()>>,
    /// The engine's global object, carrying this object's copies of its
    /// members.
    ///
    /// It is also the object's engine identity: the script-visible global is
    /// the engine's global, with these members in front of it.
    fallback: Option<Rc<CHandle>>,
    /// The global member names in the order the global object files them.
    ///
    /// The global object starts with a larger bucket array than an ordinary
    /// object, so this map records insertion and deletion in the same layout
    /// the object enumeration walks.
    order: RefCell<MemberMap<()>>,
    /// The object's own handle, once the code that made the `Rc` sets it.
    this: RefCell<Option<Weak<GlobalObject>>>,
    /// Objects with a script finalizer that the global object no longer holds.
    /// They wait for the GC pass to run their finalizer and release them.
    graveyard: RefCell<Vec<Variant>>,
}

/// The names a set holds, in the order the text sorts by.
///
/// A text carries the cell its member hash is computed into, so it cannot be a
/// key of an ordered collection from the standard library: a key type must not
/// have interior mutability. The order here is the code units' — which is what
/// the derivation would order by — so the set behaves as the one it replaces.
#[derive(Default)]
struct NameSet {
    names: Vec<TjsString>,
}

impl NameSet {
    /// Holds the name, and answers whether it was new.
    fn insert(&mut self, name: &TjsString) {
        if let Err(at) = self.names.binary_search_by(|held| held.cmp(name)) {
            self.names.insert(at, name.clone());
        }
    }

    /// Whether the name is held.
    fn contains(&self, name: &TjsString) -> bool {
        !self.names.is_empty() && self.names.binary_search_by(|held| held.cmp(name)).is_ok()
    }
}

impl GlobalObject {
    /// The registry this scope's scripts read, for a Rust-side class
    /// registration entry.
    pub(crate) fn natives_mut(&self) -> RefMut<'_, NativeRegistry> {
        self.natives.borrow_mut()
    }

    /// A global with the registry's classes, no declared member and nothing
    /// behind it.
    pub fn new() -> Self {
        Self::over(None)
    }

    /// A new global with its own handle installed.
    pub fn new_rc() -> Rc<Self> {
        let global = Rc::new(Self::new());
        global.set_self(&global);
        global
    }

    /// Gives the global its own handle.
    pub(crate) fn set_self(&self, this: &Rc<GlobalObject>) {
        *self.this.borrow_mut() = Some(Rc::downgrade(this));
        let owner: Rc<dyn Dispatch> = this.clone();
        self.members.set_owner_handle(&owner);
    }

    /// A global whose unheld names are asked of `fallback`.
    ///
    /// `fallback` is the engine's global object, which is the one source a name
    /// this object does not hold is asked of, and the object the copies of the
    /// members this object owns are written to.
    pub fn over(fallback: Option<Rc<CHandle>>) -> Self {
        Self::with_registry(
            Rc::new(RefCell::new(NativeRegistry::over(fallback.clone()))),
            fallback,
        )
    }

    /// A global that publishes the classes of a registry someone else owns.
    ///
    /// One registry serves every global that must expose the same classes, so
    /// a class object is the same object whichever global a script reads it
    /// through.
    pub fn with_registry_rc(
        natives: Rc<RefCell<NativeRegistry>>,
        fallback: Option<Rc<CHandle>>,
    ) -> Rc<Self> {
        let global = Rc::new(Self::with_registry(natives, fallback));
        global.set_self(&global);
        global
    }

    /// A global that publishes the classes of a shared registry.
    pub fn with_registry(
        natives: Rc<RefCell<NativeRegistry>>,
        fallback: Option<Rc<CHandle>>,
    ) -> Self {
        let mut order = MemberMap::with_hash_bits(7);
        for name in ["Array", "Dictionary", "Date", "Math", "Exception", "RegExp"] {
            order.insert(TjsString::from(name), ());
        }
        Self {
            members: CustomObject::new(Vec::new()),
            natives,
            removed: RefCell::new(NameSet::default()),
            removed_empty: Cell::new(true),
            mirror: RefCell::new(MemberMap::new()),
            pending: RefCell::new(MemberMap::new()),
            order: RefCell::new(order),
            fallback,
            this: RefCell::new(None),
            graveyard: RefCell::new(Vec::new()),
        }
    }

    /// Files a name that a lookup reached.
    ///
    /// A lookup of an existing global member walks its bucket in the global
    /// table, and a name this object had not filed yet joins the table here.
    fn note_lookup(&self, name: &TjsString) {
        let mut order = self.order.borrow_mut();
        if order.get(name).is_none() {
            order.insert(name.clone(), ());
        }
    }

    /// Removes a name the global object no longer holds.
    fn note_delete(&self, name: &TjsString) {
        self.order.borrow_mut().remove(name);
    }

    /// Whether the registry publishes the name and the script has not deleted
    /// it.
    fn is_published(&self, name: &TjsString) -> bool {
        (self.removed_empty.get() || !self.removed.borrow().contains(name))
            && self.natives.borrow().contains(name)
    }

    /// The class object the name denotes, when the object publishes it.
    #[inline]
    fn published(&self, name: &TjsString) -> Option<Variant> {
        if !self.removed_empty.get() && self.removed.borrow().contains(name) {
            return None;
        }
        self.natives.borrow().get(name)
    }

    /// The moment the engine may last have changed a member of its global
    /// object.
    fn epoch(&self) -> u64 {
        match &self.fallback {
            Some(fallback) => fallback.epoch(),
            None => 0,
        }
    }

    /// Whether the engine may hold a different value for `name` than this
    /// object does.
    ///
    /// Only a copy the engine holds is one that can have moved since it was
    /// written; a name the engine is never given, and one it has not been
    /// given yet, are answered from this object alone. An object with no engine
    /// behind it holds no copy that could move, which is why the moment is read
    /// for a held copy and never otherwise.
    fn engine_copy_moved(&self, name: &TjsString) -> bool {
        if self.fallback.is_none() {
            return false;
        }
        match self.mirror.borrow().get(name) {
            Some(Mirror::Held(stamp)) => *stamp != self.epoch(),
            _ => false,
        }
    }

    /// Writes `value` to the engine's member of that name and records that the
    /// engine now holds it.
    ///
    /// A name this object does not hold yet is created on the engine's global
    /// object, so a copy always has a member to be written into.
    ///
    /// # Errors
    ///
    /// The engine refused the write, or could not publish the value.
    fn project(&self, name: &TjsString, value: &Variant) -> Result<(), ObjectError> {
        let Some(fallback) = &self.fallback else {
            return Ok(());
        };
        fallback.project_member(name, value)?;
        let stamp = fallback.epoch();
        if let Some(state) = self.mirror.borrow_mut().get_mut(name) {
            *state = Mirror::Held(stamp);
        }
        Ok(())
    }

    /// Records that `name` holds a value the engine's copy does not.
    ///
    /// The name is queued once, at the first write the engine has not been
    /// given: a name the engine is never given keeps its record and is never
    /// queued, and one that is already waiting to be written is queued again
    /// only when a flush took it out.
    fn record_write(&self, name: &TjsString) {
        if self.fallback.is_none() {
            return;
        }
        {
            let mut mirror = self.mirror.borrow_mut();
            match mirror.get_mut(name) {
                // the engine is never given this name
                Some(Mirror::Private) => return,
                Some(state) => *state = Mirror::Pending,
                None => {
                    mirror.insert(name.clone(), Mirror::Pending);
                }
            }
        }
        let mut pending = self.pending.borrow_mut();
        if pending.get(name).is_none() {
            pending.insert(name.clone(), ());
        }
    }

    /// Writes `name`, and answers the property object a member of that name
    /// holds when the write belongs to it.
    ///
    /// `through` is the store's rule for a member whose value is a property
    /// object: a write that goes through the value answers it instead of
    /// overwriting it, and a write of the member itself lands on the member. A
    /// write of the member records the name for the engine's copy, and a write
    /// the value takes records nothing because the member kept its value.
    /// Gives an object the host did not number an identity before it is
    /// stored, so the value that reaches the bridge can name its anchor.
    ///
    /// Returns `None` when `value` already carries an identity or is not an
    /// object, avoiding an unnecessary clone on every global write.
    #[inline]
    fn identified(value: &Variant) -> Option<Variant> {
        let Variant::Object(closure) = value else {
            return None;
        };
        let object = closure.object()?;
        if object.object_id().is_some() || object.engine_id().is_some() {
            return None;
        }
        let identified: Rc<dyn Dispatch> = Rc::new(Identified::over(Rc::clone(object)));
        let closure = match closure.objthis() {
            Some(receiver) if Rc::ptr_eq(receiver, object) => Closure::bound(identified),
            Some(receiver) => Closure::with(Some(identified), Some(Rc::clone(receiver))),
            None => Closure::new(identified),
        };
        Some(Variant::Object(closure))
    }

    /// Keeps an old member value whose object has a script finalizer until the
    /// next GC pass, so its finalizer can run with the object still alive.
    fn stash_old_value(&self, old: &Option<Variant>) {
        let Some(old) = old.as_ref() else {
            return;
        };
        let script_finalizer = match old {
            Variant::Object(closure) => closure.object().is_some_and(|object| {
                match object.prop_get(
                    &TjsString::from("finalize"),
                    MemberFlags::IGNORE_PROPERTY,
                    Some(object.as_ref()),
                ) {
                    Ok(Variant::Object(finalizer)) => {
                        finalizer.object().and_then(|f| f.context()).is_some()
                    }
                    _ => false,
                }
            }),
            _ => false,
        };
        if script_finalizer {
            self.graveyard.borrow_mut().push(old.clone());
        }
    }

    /// Runs the script finalizer of each stashed global value and releases it.
    pub(crate) fn drain_graveyard(&self, machine: &crate::vm::runtime::exec::Machine) {
        let values: Vec<Variant> = std::mem::take(&mut *self.graveyard.borrow_mut());
        for value in values {
            if let Variant::Object(closure) = &value
                && let Some(object) = closure.object()
                && object.is_valid()
            {
                let _ = crate::vm::runtime::exec::call::call_finalizer(machine, object);
            }
            drop(value);
        }
    }

    /// Records `name` for the engine's copy when the write left a member on
    /// the object.
    ///
    /// A missing handler that consumed the write without creating a member
    /// leaves nothing to project.
    fn record_written(&self, name: &TjsString) -> Result<(), ObjectError> {
        if self.fallback.is_none() {
            return Ok(());
        }
        if self
            .members
            .read_own(name, MemberFlags::IGNORE_PROPERTY, None, None)?
            .is_some()
        {
            self.record_write(name);
        }
        Ok(())
    }

    fn write(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
        through: Through,
        site: Option<&MemberSite>,
    ) -> Result<Option<Closure>, ObjectError> {
        let old = self
            .members
            .read_own(name, MemberFlags::IGNORE_PROPERTY, None, None)
            .ok()
            .flatten();
        let wrapped = Self::identified(value);
        let value = wrapped.as_ref().unwrap_or(value);
        // A name in the store is the one this write changes. The ensuring flag
        // asks for a name the store does not hold, so the probe leaves it out;
        // a published class and the engine are asked only when the store misses.
        let probe = MemberFlags::from_bits(flags.bits() & !MemberFlags::ENSURE.bits());
        match self.members.write_member(MemberWrite {
            name,
            flags: probe,
            value,
            receiver: objthis,
            through,
            missing: Missing::ByFlags,
            site,
        }) {
            Ok(Some(held)) => Ok(Some(held)),
            Ok(None) => {
                self.stash_old_value(&old);
                self.record_written(name)?;
                Ok(None)
            }
            // the name is not a member yet: a class name the object publishes is
            // the member this write makes, whatever the flags say about creating
            // one, and any other name is the engine's. A write that asks for the
            // member to be created makes it here, with the store's own rule for
            // a name that must already exist.
            Err(error @ (ObjectError::MemberNotFound | ObjectError::MemberMustExist)) => {
                if self.is_published(name) {
                    return self.write_published(name, flags, value, objthis, through);
                }
                if flags.contains(MemberFlags::ENSURE) {
                    return match self.members.write_member(MemberWrite {
                        name,
                        flags,
                        value,
                        receiver: objthis,
                        through,
                        missing: Missing::ByFlags,
                        site,
                    }) {
                        Ok(Some(held)) => Ok(Some(held)),
                        Ok(None) => {
                            self.stash_old_value(&old);
                            self.record_written(name)?;
                            Ok(None)
                        }
                        Err(error) => Err(error),
                    };
                }
                let flags = flags | MemberFlags::MUST_EXIST;
                match &self.fallback {
                    Some(fallback) => fallback
                        .prop_set(name, flags, value, objthis)
                        .map(|()| None),
                    // no engine holds the name: the write reached nothing
                    None => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }

    /// Writes `name` as a member of this object, for a name a class the object
    /// publishes stands for.
    ///
    /// The name is this object's from the write on, so the engine is never given
    /// a copy of it: the engine's member of that name is the class it publishes,
    /// and not this member. The write is the store's — the one seam, which finds
    /// the member and answers the property object it holds — and the class object
    /// the name stands for is never written into the member, so a member that
    /// holds a property object takes the write instead of being replaced.
    fn write_published(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
        through: Through,
    ) -> Result<Option<Closure>, ObjectError> {
        match self.members.write_member(MemberWrite {
            name,
            flags,
            value,
            receiver: objthis,
            through,
            missing: Missing::Always,
            site: None,
        }) {
            // the property object the member holds takes the write, and the
            // member keeps it: nothing was written, so no record changes
            Ok(Some(held)) => Ok(Some(held)),
            Ok(None) => {
                self.mirror
                    .borrow_mut()
                    .insert(name.clone(), Mirror::Private);
                self.pending.borrow_mut().remove(name);
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Records that the engine's copy of `name` is still behind the member's
    /// value.
    fn mark_pending(&self, name: &TjsString) {
        if self.fallback.is_none() {
            return;
        }
        self.pending.borrow_mut().insert(name.clone(), ());
    }

    /// Gives the engine every value the member set has changed since the last
    /// time it was kept current.
    ///
    /// The write of one member may publish a Rust object behind an anchor, and
    /// that walk can reach this object again, so the set is taken out before
    /// anything is written.
    ///
    /// # Errors
    ///
    /// A copy the engine refused. The names that were refused stay pending, so
    /// a later flush offers them again rather than leaving the engine's copy
    /// behind for good.
    pub fn flush(&self) -> Result<(), ObjectError> {
        if self.pending.borrow().is_empty() {
            return Ok(());
        }
        let names: Vec<TjsString> = {
            let mut pending = self.pending.borrow_mut();
            let names = pending.iter().map(|(name, ())| name.clone()).collect();
            pending.clear();
            names
        };
        let mut failure = None;
        for name in names {
            let written =
                match self
                    .members
                    .read_own(&name, MemberFlags::IGNORE_PROPERTY, None, None)
                {
                    Ok(Some(value)) => self.project(&name, &value),
                    // the member left the object after it was written
                    Ok(None) | Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist) => {
                        Ok(())
                    }
                    Err(error) => Err(error),
                };
            if let Err(error) = written {
                self.mark_pending(&name);
                if failure.is_none() {
                    failure = Some(error);
                }
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Asks the engine for the value of a member whose copy it may have
    /// overwritten, and makes the answer this object's member.
    ///
    /// `None` when the engine no longer holds the name: the member leaves this
    /// object, because the engine's delete removed the one copy there was.
    ///
    /// # Errors
    ///
    /// The read or the adoption of the engine's value failed.
    fn reconfirm(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Option<Variant>, ObjectError> {
        let Some(fallback) = &self.fallback else {
            return Ok(None);
        };
        let read_flags = if flags.contains(MemberFlags::IGNORE_PROPERTY) {
            MemberFlags::IGNORE_PROPERTY
        } else {
            MemberFlags::NONE
        };
        let owned = self
            .members
            .prop_get(name, MemberFlags::IGNORE_PROPERTY, None)
            .ok();
        match fallback.read_projection(name, read_flags, objthis) {
            Ok(value) => {
                // The engine's object value carries no receiver, so a projected
                // closure that still names the owned object is the projection of
                // the owned value and not a newer value: the owned value keeps
                // the receiver the projection cannot carry.
                if let Some(owned) = owned
                    && keeps_receiver(&owned, &value)
                {
                    let stamp = fallback.epoch();
                    if let Some(state) = self.mirror.borrow_mut().get_mut(name) {
                        *state = Mirror::Held(stamp);
                    }
                    return Ok(Some(owned));
                }
                self.members.prop_set(
                    name,
                    MemberFlags::ENSURE | MemberFlags::IGNORE_PROPERTY,
                    &value,
                    None,
                )?;
                let stamp = fallback.epoch();
                if let Some(state) = self.mirror.borrow_mut().get_mut(name) {
                    *state = Mirror::Held(stamp);
                }
                Ok(Some(value))
            }
            Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist) => {
                self.drop_member(name)?;
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// The class names the object publishes, with their class objects.
    ///
    /// # Errors
    ///
    /// [`ObjectError::CallNotServed`] when a name the registry lists does not
    /// resolve, which its own key list makes impossible; the walk reports it
    /// rather than leaving the name out.
    fn published_entries(
        &self,
        flags: MemberFlags,
    ) -> Result<Vec<(TjsString, Variant)>, ObjectError> {
        let mut entries = Vec::new();
        for published in self.natives.borrow().names() {
            let name = TjsString::from(published);
            if !self.is_published(&name) {
                continue;
            }
            let value = if flags.contains(MemberFlags::ENUM_NO_VALUE) {
                Variant::Void
            } else {
                match self.natives.borrow().get(&name) {
                    Some(value) => value,
                    None => return Err(ObjectError::CallNotServed),
                }
            };
            entries.push((name, value));
        }
        Ok(entries)
    }

    /// Drops this object's member of `name`, and the record of its engine copy,
    /// when it holds one.
    ///
    /// # Errors
    ///
    /// [`ObjectError::InvalidObject`] when the object has been invalidated; a
    /// name the object does not hold is not a failure, because the caller is
    /// removing a member on the engine's word that the name is gone.
    fn drop_member(&self, name: &TjsString) -> Result<(), ObjectError> {
        self.mirror.borrow_mut().remove(name);
        self.pending.borrow_mut().remove(name);
        self.note_delete(name);
        match self.members.delete_member(name, MemberFlags::NONE, None) {
            Ok(()) | Err(ObjectError::MemberNotFound) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

impl Default for GlobalObject {
    fn default() -> Self {
        Self::new()
    }
}

impl Dispatch for GlobalObject {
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

    #[inline]
    fn call_generation(&self) -> Option<u64> {
        if self.fallback.is_some() {
            return None;
        }
        self.members.call_generation()
    }

    fn mirror_changes(
        &self,
        generation: u64,
    ) -> Result<Option<(u64, Vec<(TjsString, Variant)>)>, ObjectError> {
        self.members.mirror_changes(generation)
    }

    fn prop_get_with(
        &self,
        site: Option<&MemberSite>,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        if !flags.contains(MemberFlags::ENSURE) {
            if let Some(value) = self.members.read_own(name, flags, objthis, site)? {
                if self.fallback.is_none() || !self.engine_copy_moved(name) {
                    self.note_lookup(name);
                    return Ok(value);
                }
                self.flush()?;
                if let Some(value) = self.reconfirm(name, flags, objthis)? {
                    self.note_lookup(name);
                    return Ok(value);
                }
            }
        } else {
            if let Some(value) = self.published(name) {
                self.note_lookup(name);
                return Ok(value);
            }
            match self.members.prop_get_with(None, name, flags, objthis) {
                Ok(value) => {
                    if self.fallback.is_none() || !self.engine_copy_moved(name) {
                        self.note_lookup(name);
                        return Ok(value);
                    }
                    self.flush()?;
                    if let Some(value) = self.reconfirm(name, flags, objthis)? {
                        self.note_lookup(name);
                        return Ok(value);
                    }
                }
                Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist) => {}
                Err(error) => return Err(error),
            }
        }
        if let Some(value) = self.published(name) {
            self.note_lookup(name);
            return Ok(value);
        }
        if let Some(fallback) = &self.fallback {
            match fallback.prop_get(name, flags, objthis) {
                Ok(value) => {
                    self.note_lookup(name);
                    return Ok(value);
                }
                Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist) => {}
                Err(error) => return Err(error),
            }
        }
        if !flags.contains(MemberFlags::ENSURE) {
            match self.members.prop_get_with(None, name, flags, objthis) {
                Ok(value) => return Ok(value),
                Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist) => {}
                Err(error) => return Err(error),
            }
        }
        Err(absent(flags))
    }

    fn prop_get(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.prop_get_with(None, name, flags, objthis)
    }

    fn prop_set(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        // a write of the member lands on the member, whatever it holds
        self.write(name, flags, value, objthis, Through::Store, None)?;
        self.note_lookup(name);
        Ok(())
    }

    /// Writes a member, and answers the property object it holds when the write
    /// belongs to it.
    fn prop_set_through(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Option<Closure>, ObjectError> {
        let held = self.write(name, flags, value, objthis, Through::Held, None)?;
        self.note_lookup(name);
        Ok(held)
    }

    /// Writes through the member the instruction's site found, when it found
    /// one.
    fn prop_set_through_with(
        &self,
        site: Option<&MemberSite>,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Option<Closure>, ObjectError> {
        let held = self.write(name, flags, value, objthis, Through::Held, site)?;
        self.note_lookup(name);
        Ok(held)
    }

    fn delete_member(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        let published = self.is_published(name);
        let stored = match self.members.delete_member(name, flags, objthis) {
            Ok(()) => true,
            Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist) => false,
            Err(error) => return Err(error),
        };
        self.mirror.borrow_mut().remove(name);
        self.pending.borrow_mut().remove(name);
        if published {
            self.removed.borrow_mut().insert(name);
            self.removed_empty.set(false);
            self.members.bump_generation();
        }
        let engine = match &self.fallback {
            Some(fallback) => match fallback.delete_member(name, flags, objthis) {
                Ok(()) => true,
                Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist) => false,
                Err(error) => return Err(error),
            },
            None => false,
        };
        if published || stored || engine {
            self.note_delete(name);
            return Ok(());
        }
        Err(absent(flags))
    }

    fn enum_members(
        &self,
        flags: MemberFlags,
        callback: &mut dyn FnMut(&TjsString, u32, &Variant) -> bool,
    ) -> Result<(), ObjectError> {
        if !self.is_valid() {
            return Err(ObjectError::InvalidObject);
        }
        let mut member_entries: Vec<(TjsString, u32, Variant)> = Vec::new();
        self.members
            .enum_members(flags, &mut |name, member_flags, value| {
                member_entries.push((name.clone(), member_flags, value.clone()));
                true
            })?;
        let mut published_entries: Vec<(TjsString, u32, Variant)> = self
            .published_entries(flags)?
            .into_iter()
            .map(|(name, value)| (name, 0, value))
            .collect();
        let mut fallback_entries: Vec<(TjsString, u32, Variant)> = Vec::new();
        if let Some(fallback) = &self.fallback {
            fallback.enum_members(flags, &mut |name, member_flags, value| {
                fallback_entries.push((name.clone(), member_flags, value.clone()));
                true
            })?;
        }
        let ordered_names: Vec<TjsString> = self
            .order
            .borrow()
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        let mut seen: Vec<TjsString> = Vec::new();
        for name in ordered_names {
            if let Some((_, member_flags, value)) =
                member_entries.iter().find(|(held, _, _)| held == &name)
            {
                seen.push(name.clone());
                if !callback(&name, *member_flags, value) {
                    return Ok(());
                }
                continue;
            }
            if self.is_published(&name) {
                let Some(value) = self.published(&name) else {
                    continue;
                };
                let value = if flags.contains(MemberFlags::ENUM_NO_VALUE) {
                    Variant::Void
                } else {
                    value
                };
                seen.push(name.clone());
                if !callback(&name, 0, &value) {
                    return Ok(());
                }
                continue;
            }
            if let Some((_, member_flags, value)) =
                fallback_entries.iter().find(|(held, _, _)| held == &name)
            {
                seen.push(name.clone());
                if !callback(&name, *member_flags, value) {
                    return Ok(());
                }
            }
        }
        for (name, member_flags, value) in member_entries.drain(..) {
            if seen.contains(&name) {
                continue;
            }
            self.note_lookup(&name);
            if !callback(&name, member_flags, &value) {
                return Ok(());
            }
        }
        for (name, member_flags, value) in published_entries.drain(..) {
            if seen.contains(&name) || self.removed.borrow().contains(&name) {
                continue;
            }
            self.note_lookup(&name);
            if !callback(&name, member_flags, &value) {
                return Ok(());
            }
        }
        for (name, member_flags, value) in fallback_entries.drain(..) {
            if seen.contains(&name) || self.removed.borrow().contains(&name) {
                continue;
            }
            self.note_lookup(&name);
            if !callback(&name, member_flags, &value) {
                return Ok(());
            }
        }
        Ok(())
    }

    fn is_instance_of(
        &self,
        class: &TjsString,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<bool, ObjectError> {
        self.members.is_instance_of(class, objthis)
    }

    fn class_names(&self) -> Vec<TjsString> {
        self.members.class_names()
    }

    fn text_type(&self) -> Option<TjsString> {
        Some(TjsString::from("the global object"))
    }

    fn add_class_name(&self, name: &TjsString) -> Result<(), ObjectError> {
        self.members.add_class_name(name)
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

    /// The engine's retained id for the global object, when there is one behind
    /// this object.
    ///
    /// The script-visible global is the engine's global with these members in
    /// front of it, so a value that holds this object can cross into an engine
    /// call as that object.
    fn engine_id(&self) -> Option<Tjs2ValueId> {
        self.fallback.as_ref().map(|fallback| fallback.id())
    }

    /// The member a named call reaches: this object's own, or an anchored Rust
    /// object on the engine's global object.
    ///
    /// The frame's `this` view asks this before its call entry, so a function a
    /// script declared at the top level is called by the value this answers,
    /// whether it is declared on this object or published on the engine's
    /// global behind an anchor. Only a value whose call can run — an object —
    /// is answered here: a name of a value that is not callable is left to the
    /// call entry, which reports the name with the refusal.
    fn rust_member(&self, name: &TjsString) -> Option<Variant> {
        match self.members.read_own(name, MemberFlags::NONE, None, None) {
            Ok(Some(value @ Variant::Object(_))) => return Some(value),
            Ok(Some(_)) => return None,
            Ok(None) => {}
            Err(
                ObjectError::MemberNotFound
                | ObjectError::MemberMustExist
                | ObjectError::CallNotServed
                | ObjectError::ParameterCount
                | ObjectError::ArgumentOutOfRange
                | ObjectError::NotImplemented
                | ObjectError::InvalidObject
                | ObjectError::InvalidType
                | ObjectError::NoIdentity
                | ObjectError::NoCanonicalId
                | ObjectError::Engine(_),
            ) => {}
        }
        self.fallback
            .as_ref()
            .and_then(|fallback| fallback.anchored_member(name))
    }

    /// The member a named call reaches, resolved through this object's own
    /// order.
    ///
    /// A named call reads the name and calls the value it reached, so the lookup
    /// is [`Self::prop_get`]: the object's own members, then the class objects,
    /// then the engine's global object. The executor calls the value, which is
    /// how a `function` a script declared at the top level is callable as
    /// `this.f(...)`. A lookup that fails travels as the failure it is, so a
    /// member that takes another number of arguments is not reported as a name
    /// that does not exist.
    fn func_member(
        &self,
        name: &TjsString,
        objthis: Option<&dyn Dispatch>,
    ) -> Option<Result<Variant, ObjectError>> {
        Some(self.prop_get(name, MemberFlags::NONE, objthis))
    }

    fn is_valid(&self) -> bool {
        self.members.is_valid()
    }

    fn invalidate(&self) -> bool {
        self.mirror.borrow_mut().clear();
        self.pending.borrow_mut().clear();
        self.members.invalidate()
    }

    /// A call that names no member is refused: the global object is not a
    /// function, and a named call is the member's own ([`Self::func_member`]).
    fn func_call(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        if name.is_empty() {
            return Err(ObjectError::CallNotServed);
        }
        match &self.fallback {
            Some(fallback) => fallback.func_call(name, argv, objthis),
            None => Err(ObjectError::CallNotServed),
        }
    }
}

impl fmt::Debug for GlobalObject {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GlobalObject")
            .field("members", &self.members.len())
            .field("natives", &self.natives.borrow().names().count())
            .field("pending", &self.pending.borrow().len())
            .field("mirror", &self.mirror.borrow().len())
            .field("fallback", &self.fallback.is_some())
            .finish()
    }
}
