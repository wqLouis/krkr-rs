//! The member site: what one member instruction remembers about its last lookup.
//!
//! A member read is a name and an object. The object's member map files the name
//! under its hash and probes for it, walking the bucket's chain and comparing
//! the names. The instruction that reads the member runs again and again with
//! the same name — it is the instruction's own constant — and in a loop or a
//! repeated call on the same object, so the second read asks a question whose
//! answer the last read already found.
//!
//! A site is that memory, one per member-read or member-write instruction, and it holds three
//! values: the identity of the object the answer is about, the generation of
//! that object's member map when the answer was found, and the location the
//! lookup found the member at. A read whose object and generation are the ones
//! the site holds reads the same map at the same layout, so the member at the
//! location is the member the probe would find, and the read skips the probe.
//! Any other read takes the probe, and the site is told what it found.
//!
//! # What makes a hit the same answer
//!
//! Three facts, each owned by the side that can break it:
//!
//! * the object's identity is a value the object model gives out once per object
//!   and never again ([`CustomObject`](super::object::CustomObject)'s id), so a
//!   site names no object but the one it recorded, and an entry cannot survive
//!   its object;
//! * the generation is the member map's own, raised by every change to its
//!   layout and by nothing else, so a location a change could have moved is
//!   never answered from the site;
//! * the name is the instruction's own constant, which is why only the form that
//!   names its member in the constant area consults a site, and the map checks
//!   that the member at the location is filed under the name's own hash, so a
//!   site handed a name it did not record answers nothing.
//!
//! Under those three the member at the location *is* the member the probe would
//! find: an insertion of a new name, a removal, a clearing and the growth an
//! insertion makes each raise the generation, and the one reordering a read does
//! — moving the member it found to the head of its chain — leaves every member
//! in the slot its location names.
//!
//! A site never answers a read the probe would refuse. A miss is not
//! remembered, so an absent member, a member behind a fallback or a base class,
//! and a member the flags create are all the probe's own answer every time; and
//! a site whose object or generation does not match is a miss, never an
//! approximate answer.
//!
//! # Where the sites are
//!
//! The site of an instruction lives beside the instruction stream, in the
//! [`Stream`](super::exec::Stream) the block was decoded into, in a table the
//! decoder fills as it encodes each member read and the read instruction names
//! by an index. The entry is one object's answer about one name, so a block
//! keeps one entry per member read however many calls run it, and two calls of
//! the same code share the memory — a site belongs to the instruction, not to a
//! frame.

use std::cell::Cell;

use super::member::Location;

/// What one member instruction remembers about its last lookup.
///
/// The entry is written by a read that took the probe and read by every read of
/// the same instruction; see the module documentation for what makes a hit the
/// answer the probe would give.
#[derive(Clone, Debug, Default)]
pub struct MemberSite {
    /// The entry, a cell because a read records what it found through the
    /// shared borrow the member surface takes.
    entry: Cell<SiteEntry>,
}

/// The entry a site holds.
#[derive(Clone, Copy, Debug, Default)]
struct SiteEntry {
    /// The id of the object the entry was recorded for, or zero while the site
    /// names no object: the object model's ids start at one, so an empty entry
    /// names nothing.
    owner: u64,
    /// The generation that object's member map was at when the entry was made.
    generation: u64,
    /// Where in that map the read found the member.
    location: Option<Location>,
}

impl MemberSite {
    /// The location the site recorded for `owner` at `generation`, when it
    /// recorded one there.
    ///
    /// A site that names another object, or this object at another generation
    /// of its map, answers `None`: the read then takes the probe.
    #[inline(always)]
    pub(crate) fn location(&self, owner: u64, generation: u64) -> Option<Location> {
        let entry = self.entry.get();
        if entry.owner != owner || entry.generation != generation {
            return None;
        }
        entry.location
    }

    /// Records where `owner`'s member sits, in the map at `generation`.
    #[inline]
    pub(crate) fn record(&self, owner: u64, generation: u64, location: Location) {
        self.entry.set(SiteEntry {
            owner,
            generation,
            location: Some(location),
        });
    }
}

/// The sites' own tally: how many reads a site answered and how many went to
/// the probe.
///
/// A site answers exactly what the probe would, so a test cannot tell a hit
/// from a miss by the answer. This is the count that can, and it exists only in
/// the test build.
#[cfg(test)]
pub(crate) mod tally {
    use std::cell::Cell;

    thread_local! {
        /// The hits and the misses since the last reset.
        static COUNTS: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
    }

    /// Clears the tally.
    pub(crate) fn reset() {
        COUNTS.with(|counts| counts.set((0, 0)));
    }

    /// The number of lookups a site answered.
    pub(crate) fn hits() -> u64 {
        COUNTS.with(|counts| counts.get().0)
    }

    /// The number of lookups that took the probe.
    pub(crate) fn misses() -> u64 {
        COUNTS.with(|counts| counts.get().1)
    }

    /// Counts one lookup a site answered, or one it did not.
    #[inline]
    pub(crate) fn count(hit: bool) {
        COUNTS.with(|counts| {
            let (hits, misses) = counts.get();
            counts.set(if hit {
                (hits + 1, misses)
            } else {
                (hits, misses + 1)
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use super::MemberSite;
    use super::tally;
    use crate::vm::runtime::engine_core::EngineCore;
    use crate::vm::runtime::global::GlobalObject;
    use crate::vm::runtime::object::{CustomObject, Dispatch, MemberFlags, ObjectError};
    use crate::vm::runtime::string::TjsString;
    use crate::vm::runtime::test_support::vm_lock;
    use crate::vm::runtime::variant::Variant;

    /// A name.
    fn name(text: &str) -> TjsString {
        TjsString::from(text)
    }

    /// A plain object with the given members.
    ///
    /// The members are written the way a script writes them, so the map behind
    /// them is the one a script's own object would have.
    fn object_of(members: &[(&str, i64)]) -> Rc<CustomObject> {
        let object = Rc::new(CustomObject::new(Vec::new()));
        for (member, value) in members {
            object
                .prop_set(
                    &name(member),
                    MemberFlags::ENSURE,
                    &Variant::Integer(*value),
                    None,
                )
                .expect("the write is served");
        }
        object
    }

    /// The integer a site's read answered.
    fn read(object: &CustomObject, site: &MemberSite, member: &str) -> i64 {
        match object.prop_get_with(Some(site), &name(member), MemberFlags::NONE, None) {
            Ok(Variant::Integer(value)) => value,
            other => panic!("the read of {member} answered {other:?}"),
        }
    }

    /// The integer an uncached read answered.
    fn probe(object: &CustomObject, member: &str) -> i64 {
        match object.prop_get(&name(member), MemberFlags::NONE, None) {
            Ok(Variant::Integer(value)) => value,
            other => panic!("the read of {member} answered {other:?}"),
        }
    }

    /// A site's write answer.
    fn write(
        object: &CustomObject,
        site: &MemberSite,
        member: &str,
        value: i64,
        flags: MemberFlags,
    ) -> Result<Option<crate::vm::runtime::variant::Closure>, ObjectError> {
        object.prop_set_through_with(
            Some(site),
            &name(member),
            flags,
            &Variant::Integer(value),
            None,
        )
    }

    /// The failure a site's read answered.
    fn fault(object: &CustomObject, site: &MemberSite, member: &str) -> ObjectError {
        match object.prop_get_with(Some(site), &name(member), MemberFlags::NONE, None) {
            Ok(value) => panic!("the read of {member} answered {value:?}"),
            Err(error) => error,
        }
    }

    /// A site is an owner, a generation and a location: the block keeps one per
    /// member read, not one per read of the member.
    #[test]
    fn a_site_is_the_size_its_table_is_sized_by() {
        assert_eq!(std::mem::size_of::<MemberSite>(), 32);
    }

    /// A site answers what the uncached read answers, and the read after the one
    /// that recorded the entry is the one it answers.
    #[test]
    fn a_site_answers_what_the_probe_answers() {
        tally::reset();
        let object = object_of(&[("x", 1), ("y", 2)]);
        let site = MemberSite::default();
        // the first read records where the member sits, the second is the hit
        assert_eq!(read(&object, &site, "x"), 1);
        assert_eq!(read(&object, &site, "x"), 1);
        assert_eq!((tally::hits(), tally::misses()), (1, 1));
        assert_eq!(probe(&object, "x"), 1);
        // a read of a name the site did not record is the probe's, and the site
        // then answers that name
        assert_eq!(read(&object, &site, "y"), 2);
        assert_eq!(read(&object, &site, "y"), 2);
        assert_eq!((tally::hits(), tally::misses()), (2, 2));
        // a name an instruction never reads — the case a site cannot be handed —
        // is a miss that answers the probe, never the entry it held
        let fresh = object_of(&[("x", 1), ("y", 2)]);
        let one = MemberSite::default();
        assert_eq!(read(&fresh, &one, "x"), 1);
        assert_eq!(read(&fresh, &one, "x"), 1);
        tally::reset();
        assert_eq!(read(&fresh, &one, "y"), 2);
        assert_eq!((tally::hits(), tally::misses()), (0, 1));
    }

    /// A write to a member the map already holds keeps its slot, so it is no
    /// change to the layout: the site still answers, with the new value.
    #[test]
    fn writing_a_member_keeps_the_site() {
        tally::reset();
        let object = object_of(&[("x", 1)]);
        let site = MemberSite::default();
        assert_eq!(read(&object, &site, "x"), 1);
        object
            .prop_set(&name("x"), MemberFlags::NONE, &Variant::Integer(7), None)
            .expect("the write is served");
        assert_eq!(read(&object, &site, "x"), 7);
        assert_eq!((tally::hits(), tally::misses()), (1, 1));
        assert_eq!(probe(&object, "x"), 7);
    }

    /// An insertion of a name the map does not hold, a removal, a definition and
    /// an invalidation each change the map's layout, and after each the site
    /// answers what the probe answers.
    #[test]
    fn every_change_to_the_map_invalidates_the_site() {
        tally::reset();
        let object = object_of(&[("x", 1), ("y", 2)]);
        let site = MemberSite::default();
        assert_eq!(read(&object, &site, "x"), 1);
        assert_eq!(read(&object, &site, "x"), 1);
        assert_eq!(tally::hits(), 1);

        // an insertion of a name the map does not hold: enough of them to grow
        // the bucket array too, which re-files every member
        for index in 0..12 {
            let member = format!("added_{index}");
            object
                .prop_set(
                    &name(&member),
                    MemberFlags::ENSURE,
                    &Variant::Integer(index),
                    None,
                )
                .expect("the write is served");
            assert_eq!(read(&object, &site, "x"), 1);
            assert_eq!(probe(&object, "x"), 1);
        }
        assert_eq!(tally::hits(), 1, "every insertion is a miss for the site");

        // a removal, of a member the site read and of one it did not
        tally::reset();
        object
            .delete_member(&name("y"), MemberFlags::NONE, None)
            .expect("the member is removed");
        assert_eq!(read(&object, &site, "x"), 1);
        assert_eq!(fault(&object, &site, "y"), ObjectError::MemberNotFound);
        object
            .delete_member(&name("x"), MemberFlags::NONE, None)
            .expect("the member is removed");
        assert_eq!(fault(&object, &site, "x"), ObjectError::MemberNotFound);
        object
            .prop_set(&name("x"), MemberFlags::ENSURE, &Variant::Integer(3), None)
            .expect("the write is served");
        assert_eq!(read(&object, &site, "x"), 3);
        assert_eq!(probe(&object, "x"), 3);

        // a definition of a new name, and of a name the map holds
        object
            .define_member(&name("defined"), &Variant::Integer(9), None)
            .expect("the definition is served");
        assert_eq!(read(&object, &site, "x"), 3);
        object
            .define_member(&name("x"), &Variant::Integer(11), None)
            .expect("the definition is served");
        assert_eq!(read(&object, &site, "x"), 11);
        assert_eq!(probe(&object, "x"), 11);

        // an invalidation drops every member and refuses every read
        assert!(object.invalidate());
        assert_eq!(fault(&object, &site, "x"), ObjectError::InvalidObject);
        assert!(matches!(
            object.prop_get(&name("x"), MemberFlags::NONE, None),
            Err(ObjectError::InvalidObject)
        ));
    }

    /// A site names one object: a read of another object takes the probe, and
    /// the site then answers for that object.
    #[test]
    fn a_site_never_answers_for_another_object() {
        tally::reset();
        let first = object_of(&[("x", 1)]);
        let second = object_of(&[("x", 2)]);
        let site = MemberSite::default();
        assert_eq!(read(&first, &site, "x"), 1);
        assert_eq!(read(&first, &site, "x"), 1);
        assert_eq!(read(&second, &site, "x"), 2);
        assert_eq!(tally::hits(), 1, "the other object's read is a miss");
        assert_eq!(read(&second, &site, "x"), 2);
        assert_eq!(tally::hits(), 2);
        // and the first object's read is a miss again
        assert_eq!(read(&first, &site, "x"), 1);
        assert_eq!(tally::hits(), 2);
    }

    /// An entry never survives its object: the object that takes a dropped
    /// object's memory is not answered for by the drop's entry.
    #[test]
    fn a_site_never_survives_its_object() {
        tally::reset();
        let first = object_of(&[("x", 1)]);
        let site = MemberSite::default();
        assert_eq!(read(&first, &site, "x"), 1);
        assert_eq!(read(&first, &site, "x"), 1);
        let dropped = Rc::downgrade(&first);
        drop(first);
        assert!(dropped.upgrade().is_none(), "the object is freed");
        // the same member, written the same way, so the new object's map has the
        // shape the site recorded
        let second = object_of(&[("x", 2)]);
        assert_eq!(read(&second, &site, "x"), 2);
        assert_eq!(tally::hits(), 1, "the dropped object's entry is no answer");
        assert_eq!(read(&second, &site, "x"), 2);
        assert_eq!(tally::hits(), 2);
    }

    /// A member the object holds is answered from its store whatever the object
    /// falls through to for the names it does not hold, so changing the fallback
    /// changes neither the answer nor the site that answers it.
    #[test]
    fn a_fallback_change_leaves_a_held_member_alone() {
        tally::reset();
        let object = object_of(&[("x", 1)]);
        let behind = object_of(&[("x", 9), ("only_behind", 4)]);
        let site = MemberSite::default();
        assert_eq!(read(&object, &site, "x"), 1);
        assert_eq!(read(&object, &site, "x"), 1);
        object.set_fallback(Some(Rc::clone(&behind) as Rc<dyn Dispatch>));
        assert_eq!(read(&object, &site, "x"), 1);
        assert_eq!(tally::hits(), 2, "the held member is still the site's");
        // a name only the fallback holds is the probe's every time, and the
        // fallback answers it
        for _ in 0..2 {
            assert_eq!(read(&object, &site, "only_behind"), 4);
        }
        assert_eq!(tally::hits(), 2, "a member behind the fallback is no hit");
    }

    /// A write hit changes the value at the recorded slot, and a miss records
    /// only a member the store actually found.
    #[test]
    fn a_write_site_answers_what_the_probe_answers() {
        tally::reset();
        let object = object_of(&[("x", 1), ("y", 2)]);
        let site = MemberSite::default();
        assert!(
            write(&object, &site, "x", 7, MemberFlags::NONE)
                .expect("the write is served")
                .is_none()
        );
        assert!(
            write(&object, &site, "x", 8, MemberFlags::NONE)
                .expect("the write is served")
                .is_none()
        );
        assert_eq!((tally::hits(), tally::misses()), (1, 1));
        assert_eq!(probe(&object, "x"), 8);
        // A different name misses, records its own slot, and then hits.
        assert!(
            write(&object, &site, "y", 9, MemberFlags::NONE)
                .expect("the write is served")
                .is_none()
        );
        assert!(
            write(&object, &site, "y", 10, MemberFlags::NONE)
                .expect("the write is served")
                .is_none()
        );
        assert_eq!((tally::hits(), tally::misses()), (2, 2));
        assert_eq!(probe(&object, "y"), 10);
        // Creating a member is a miss and is not recorded. The next write finds
        // the member the previous instruction created and records it; only the
        // write after that can hit.
        let created = CustomObject::new(Vec::new());
        let site = MemberSite::default();
        tally::reset();
        for value in 1..=3 {
            assert!(
                write(&created, &site, "new", value, MemberFlags::ENSURE)
                    .expect("the ensuring write is served")
                    .is_none()
            );
        }
        assert_eq!((tally::hits(), tally::misses()), (1, 2));
        assert_eq!(probe(&created, "new"), 3);
    }

    /// Every layout change invalidates a write site just as it invalidates a
    /// read site; an ordinary value write does not.
    #[test]
    fn every_change_to_the_map_invalidates_a_write_site() {
        tally::reset();
        let object = object_of(&[("x", 1), ("y", 2)]);
        let site = MemberSite::default();
        assert!(
            write(&object, &site, "x", 3, MemberFlags::NONE)
                .expect("the write is served")
                .is_none()
        );
        assert!(
            write(&object, &site, "x", 4, MemberFlags::NONE)
                .expect("the write is served")
                .is_none()
        );
        assert_eq!(tally::hits(), 1);
        for index in 0..12 {
            let member = format!("added_{index}");
            object
                .prop_set(
                    &name(&member),
                    MemberFlags::ENSURE,
                    &Variant::Integer(index),
                    None,
                )
                .expect("the insertion is served");
            assert!(
                write(&object, &site, "x", 4, MemberFlags::NONE)
                    .expect("the write is served")
                    .is_none()
            );
        }
        assert_eq!(
            tally::misses(),
            13,
            "the first write and every insertion miss"
        );
        let misses = tally::misses();
        object
            .delete_member(&name("y"), MemberFlags::NONE, None)
            .expect("the removal is served");
        assert!(
            write(&object, &site, "x", 5, MemberFlags::NONE)
                .expect("the write is served")
                .is_none()
        );
        assert_eq!(tally::misses(), misses + 1);
        let misses = tally::misses();
        object
            .define_member(&name("defined"), &Variant::Integer(9), None)
            .expect("the definition is served");
        assert!(
            write(&object, &site, "x", 6, MemberFlags::NONE)
                .expect("the write is served")
                .is_none()
        );
        assert_eq!(tally::misses(), misses + 1);
        let misses = tally::misses();
        object
            .define_member(&name("x"), &Variant::Integer(10), None)
            .expect("the definition is served");
        assert!(
            write(&object, &site, "x", 11, MemberFlags::NONE)
                .expect("the write is served")
                .is_none()
        );
        // Defining a name already in the map changes only its value, so its
        // slot and the site's generation stay the same.
        assert_eq!(tally::misses(), misses);
        assert!(object.invalidate());
        assert!(matches!(
            write(&object, &site, "x", 12, MemberFlags::NONE),
            Err(ObjectError::InvalidObject)
        ));
        // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1572-1585
        // reference/krkr2/cpp/core/tjs2/tjsObject.h:356
        assert!(matches!(
            object.prop_get(&name("x"), MemberFlags::NONE, None),
            Err(ObjectError::InvalidObject)
        ));
        assert!(matches!(
            object.prop_set(&name("x"), MemberFlags::NONE, &Variant::Integer(12), None,),
            Err(ObjectError::InvalidObject)
        ));
    }

    /// A write site names one object, and dropping that object leaves no entry
    /// that can answer for another object at the same address.
    #[test]
    fn a_write_site_never_survives_or_crosses_its_object() {
        tally::reset();
        let first = object_of(&[("x", 1)]);
        let second = object_of(&[("x", 2)]);
        let site = MemberSite::default();
        for value in 3..=4 {
            write(&first, &site, "x", value, MemberFlags::NONE)
                .expect("the first object's write is served");
        }
        write(&second, &site, "x", 5, MemberFlags::NONE)
            .expect("the second object's write is served");
        assert_eq!(tally::hits(), 1, "the other object's write misses");
        assert_eq!(probe(&first, "x"), 4);
        assert_eq!(probe(&second, "x"), 5);
        let dropped = Rc::downgrade(&first);
        drop(first);
        assert!(dropped.upgrade().is_none());
        let third = object_of(&[("x", 6)]);
        write(&third, &site, "x", 7, MemberFlags::NONE).expect("the new object's write is served");
        assert_eq!(tally::hits(), 1, "neither old object's entry is a hit");
        assert_eq!(probe(&third, "x"), 7);
    }

    /// A cached write still returns a held property object to the machine, so
    /// its setter runs instead of the member being overwritten.
    #[test]
    fn a_write_hit_keeps_a_declared_property_setter() {
        use std::cell::Cell;

        use crate::vm::runtime::object::PropertyCall;

        struct Setter(Rc<Cell<i64>>);
        impl PropertyCall for Setter {
            fn call(
                &self,
                value: Option<&Variant>,
                _objthis: Option<&dyn Dispatch>,
            ) -> Result<Variant, ObjectError> {
                let Some(Variant::Integer(value)) = value else {
                    return Err(ObjectError::CallNotServed);
                };
                self.0.set(*value);
                Ok(Variant::Void)
            }
        }

        let object = CustomObject::new(Vec::new());
        let seen = Rc::new(Cell::new(0));
        object
            .define_property(
                name("p"),
                Variant::Integer(1),
                None,
                Some(Rc::new(Setter(Rc::clone(&seen)))),
            )
            .expect("the property is defined");
        let site = MemberSite::default();
        // prop_set runs the declared setter; the through seam answers the write
        // that belongs to the property object.
        object
            .prop_set_through_with(
                Some(&site),
                &name("p"),
                MemberFlags::NONE,
                &Variant::Integer(8),
                None,
            )
            .expect("the property takes the write");
        object
            .prop_set_through_with(
                Some(&site),
                &name("p"),
                MemberFlags::NONE,
                &Variant::Integer(9),
                None,
            )
            .expect("the cached property takes the write");
        assert_eq!(seen.get(), 9);
        assert_eq!(probe(&object, "p"), 1);
    }

    /// A write site still hands a held property object back to the machine: a
    /// loop writes through the property's setter rather than replacing it.
    #[test]
    fn a_script_write_hit_runs_the_held_property_setter() {
        let _lock = vm_lock();
        tally::reset();
        let core = EngineCore::new();
        core.run(
            "global.sets = 0;
class A { property k { setter(v) { global.sets++; } } }
var a = new A();
var d = new Dictionary(); d.p = (&a.k);
function fill() {
    for (var i = 0; i < 100; i++) d.p = i;
    return global.sets;
}",
            "write_property_site",
        )
        .expect("the script runs");
        assert_eq!(integer(core.eval("fill()", "write_property_site")), 100);
        assert!(
            tally::hits() >= 99,
            "the held-property writes hit: {}",
            tally::hits()
        );
    }

    /// A global site holds only an owned member in a scope with no engine copy.
    /// A published class name still wins an ensuring read, and is never shadowed
    /// by the cache.
    #[test]
    fn a_global_site_keeps_published_and_owned_answers() {
        use crate::vm::runtime::exec::op;

        let global = GlobalObject::new();
        let math = name("Math");
        let site = MemberSite::default();
        let published = global
            .prop_get(&math, MemberFlags::NONE, None)
            .expect("Math is published");
        for _ in 0..2 {
            let cached = global
                .prop_get_with(Some(&site), &math, MemberFlags::NONE, None)
                .expect("Math is published");
            assert!(op::discern_equals(&published, &cached));
            let ensured = global
                .prop_get_with(Some(&site), &math, MemberFlags::ENSURE, None)
                .expect("the ensuring read finds Math");
            assert!(op::discern_equals(&published, &ensured));
        }
        tally::reset();
        global
            .prop_set(
                &name("scriptValue"),
                MemberFlags::ENSURE,
                &Variant::Integer(4),
                None,
            )
            .expect("the script member is written");
        for value in [4, 4] {
            let cached = global
                .prop_get_with(Some(&site), &name("scriptValue"), MemberFlags::NONE, None)
                .expect("the script member is read");
            assert!(op::discern_equals(&cached, &Variant::Integer(value)));
        }
        assert_eq!((tally::hits(), tally::misses()), (1, 1));
        global
            .prop_set(
                &name("scriptValue"),
                MemberFlags::NONE,
                &Variant::Integer(5),
                None,
            )
            .expect("the script member changes");
        let cached = global
            .prop_get_with(Some(&site), &name("scriptValue"), MemberFlags::NONE, None)
            .expect("the changed script member is read");
        assert!(op::discern_equals(&cached, &Variant::Integer(5)));
        assert_eq!(tally::hits(), 2, "a value write keeps the location");
        // A native class's instance member belongs to the native surface, not
        // the global's member map, and keeps the native answer.
        let date = global
            .prop_get(&name("Date"), MemberFlags::NONE, None)
            .expect("Date is published");
        let Variant::Object(class) = date else {
            panic!("Date is not a class");
        };
        let instance = class
            .object()
            .expect("Date has an object")
            .create_new(&TjsString::new(), Some(&[Variant::Integer(0)]), None)
            .expect("the date is constructed");
        let Variant::Object(instance) = instance else {
            panic!("the date is not an object");
        };
        let native = instance.object().expect("the date has an object");
        native
            .prop_set(
                &name("scriptMember"),
                MemberFlags::ENSURE,
                &Variant::Integer(17),
                None,
            )
            .expect("the native instance holds a script member");
        let native_site = MemberSite::default();
        let before = native
            .prop_get(&name("scriptMember"), MemberFlags::NONE, None)
            .expect("the native member is read");
        let after = native
            .prop_get_with(
                Some(&native_site),
                &name("scriptMember"),
                MemberFlags::NONE,
                None,
            )
            .expect("the native member is read");
        assert!(op::discern_equals(&before, &after));
    }

    /// An engine-backed global never answers an owned member from a site: an
    /// engine evaluation can move the mirror copy, and the next read adopts the
    /// engine's value exactly as an uncached read does.
    #[test]
    fn an_engine_backed_global_reconfirms_a_moved_mirror() {
        let _lock = vm_lock();

        use std::rc::Rc;

        use crate::Tjs2Engine;
        use crate::vm::runtime::bridge::{CHandle, global_members};
        use crate::vm::runtime::exec::op;

        let engine = Rc::new(Tjs2Engine::new().expect("the engine starts"));
        let detached = engine
            .global_object()
            .expect("the engine has a global object");
        let scope = global_members();
        let global = CHandle::with_members(Rc::clone(&engine), detached, scope)
            .expect("the global has a handle");
        let site = MemberSite::default();
        global
            .prop_set(
                &name("mirrored"),
                MemberFlags::ENSURE,
                &Variant::Integer(1),
                None,
            )
            .expect("the owned member is written");
        global.flush().expect("the engine copy is written");
        let first = global
            .prop_get_with(Some(&site), &name("mirrored"), MemberFlags::NONE, None)
            .expect("the held copy is read");
        assert!(op::discern_equals(&first, &Variant::Integer(1)));
        engine
            .exec_script("mirrored = 2;", "move_global_mirror")
            .expect("the engine moves its copy");
        let moved = global
            .prop_get_with(Some(&site), &name("mirrored"), MemberFlags::NONE, None)
            .expect("the moved copy is read");
        let probe = global
            .prop_get(&name("mirrored"), MemberFlags::NONE, None)
            .expect("the probe reads the adopted copy");
        assert!(op::discern_equals(&moved, &Variant::Integer(2)));
        assert!(op::discern_equals(&moved, &probe));
    }

    /// The interpreter's write reaches its own site and reuses the location on
    /// the next iteration.
    #[test]
    fn a_script_write_records_and_reuses_its_site() {
        let _lock = vm_lock();
        tally::reset();
        let core = EngineCore::new();
        core.run(
            "class Node { var value; }
function fill() {
    var node = new Node();
    for (var i = 0; i < 100; i++) node.value = i;
    return node.value;
}",
            "write_site_loop",
        )
        .expect("the script runs");
        assert_eq!(integer(core.eval("fill()", "write_site_loop")), 99);
        assert!(
            tally::hits() >= 99,
            "the loop's writes hit: {}",
            tally::hits()
        );
    }

    /// The integer an evaluation answered.
    fn integer(answer: Result<Variant, crate::vm::runtime::engine_core::CoreError>) -> i64 {
        match answer {
            Ok(Variant::Integer(value)) => value,
            other => panic!("the call did not answer an integer: {other:?}"),
        }
    }
}
