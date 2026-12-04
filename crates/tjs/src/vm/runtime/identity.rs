//! The identity a value answers in its runtime.
//!
//! One object is named by more than one handle: a native call hands its
//! receiver over as a second one, and a read of an engine member answers a
//! fresh handle over the value the read found. The object's identity is
//! therefore neither the handle it arrived in nor the address of either. It is
//! an id this table gives the value the first time it asks about it, and every
//! handle that names that value answers the same id.
//!
//! # The id
//!
//! Ids come from a counter that only moves forward, so an id is never handed
//! out twice and a freed object's id cannot name a later one. A value is named
//! by the canonical retained id the engine keeps for it, so two handles over
//! one value reach one entry of this table whichever retention they arrived
//! in.
//!
//! The table belongs to the VM and not to a scope: every store a handle is
//! built over, and every value published through it, asks this one table. An
//! object therefore answers one id for the whole VM, and a handle built over a
//! scope of its own answers the id the rest of the VM knows the object by.
//!
//! The id is the runtime's own: it is not written into any value the engine
//! holds, so nothing a script reads carries it, and a value's identity does not
//! depend on a member of a container the engine lends it.
//!
//! # The anchors
//!
//! An object the runtime owns cannot be held by the engine as itself, so the
//! bridge publishes it behind a value the engine can hold, a dictionary
//! anchor, and that anchor is the object's stand-in on the engine's side. Some
//! anchors are made before their object is published: a native base call
//! receives a class instance the runtime has not named yet, and the anchor it
//! writes to is filled in by a later crossing. Which values are such anchors is
//! a fact about the runtime's values, so it is kept here by identity, beside
//! the id, and not as a hidden member of the value itself.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crate::Tjs2ValueId;
use crate::vm::runtime::object::Dispatch;

/// The ids one runtime gives the values it names, and what it knows about them.
pub(crate) struct Identities {
    /// The id each value answers, keyed by the canonical retained id the engine
    /// keeps for that value.
    ids: RefCell<HashMap<Tjs2ValueId, u64>>,
    /// The id the next value seen answers.
    next: Cell<u64>,
    /// The generation each anchor last mirrored, by identity.
    mirrored: RefCell<HashMap<u64, u64>>,
    /// The identities of the anchors the bridge made for a receiver.
    receiver_anchors: RefCell<HashSet<u64>>,
    /// The Rust object each anchor stands for, by the anchor's id.
    ///
    /// A store files the object it stands in front of, but one VM can run more
    /// than one store root, so a handle built over another root asks this table
    /// rather than the store it was not published through.
    anchor_hosts: RefCell<HashMap<Tjs2ValueId, Rc<dyn Dispatch>>>,
}

impl Default for Identities {
    fn default() -> Self {
        Self {
            ids: RefCell::new(HashMap::new()),
            next: Cell::new(1),
            mirrored: RefCell::new(HashMap::new()),
            receiver_anchors: RefCell::new(HashSet::new()),
            anchor_hosts: RefCell::new(HashMap::new()),
        }
    }
}

impl Identities {
    /// The id `canonical` answers.
    ///
    /// The first question about a value gives it an id, and every later
    /// question about the same value answers that id, from any handle that
    /// names it and from any scope.
    pub(crate) fn id(&self, canonical: Tjs2ValueId) -> u64 {
        if let Some(id) = self.ids.borrow().get(&canonical) {
            return *id;
        }
        let id = self.next.get();
        // sixty-four bits, and one id per value: a repeat is not reachable
        self.next.set(id.wrapping_add(1));
        self.ids.borrow_mut().insert(canonical, id);
        id
    }

    /// The generation the anchor `identity` last mirrored, when it has one.
    pub(crate) fn mirrored(&self, identity: u64) -> Option<u64> {
        self.mirrored.borrow().get(&identity).copied()
    }

    /// Remembers the generation the anchor `identity` mirrored.
    pub(crate) fn set_mirrored(&self, identity: u64, generation: u64) {
        self.mirrored.borrow_mut().insert(identity, generation);
    }

    /// Records that `canonical` is an anchor the bridge made for a receiver.
    ///
    /// The anchor stands in for an object a native base call has not published
    /// yet, so it mirrors an object the runtime does not hold on it: a name it
    /// does not carry is no member at all rather than an empty one.
    pub(crate) fn record_receiver_anchor(&self, canonical: Tjs2ValueId) {
        let identity = self.id(canonical);
        self.receiver_anchors.borrow_mut().insert(identity);
    }

    /// Whether `canonical` is an anchor the bridge made for a receiver.
    pub(crate) fn is_receiver_anchor(&self, canonical: Tjs2ValueId) -> bool {
        let identity = self.id(canonical);
        self.receiver_anchors.borrow().contains(&identity)
    }

    /// Files `object` as the Rust object the anchor `canonical` stands for.
    ///
    /// The anchor is filed in the store it was published through, and this
    /// table answers for it from any store of the VM.
    pub(crate) fn set_anchor_host(&self, canonical: Tjs2ValueId, object: Rc<dyn Dispatch>) {
        self.anchor_hosts.borrow_mut().insert(canonical, object);
    }

    /// The Rust object the anchor `canonical` stands for, when it names one.
    pub(crate) fn anchor_host(&self, canonical: Tjs2ValueId) -> Option<Rc<dyn Dispatch>> {
        self.anchor_hosts.borrow().get(&canonical).cloned()
    }
}
