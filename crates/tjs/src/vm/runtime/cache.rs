//! The member site: what one member instruction remembers about its last read.
//!
//! A member read is a name and an object. The object's member map files the name
//! under its hash and probes for it, walking the bucket's chain and comparing
//! the names. The instruction that reads the member runs again and again with
//! the same name — it is the instruction's own constant — and in a loop or a
//! repeated call on the same object, so the second read asks a question whose
//! answer the last read already found.
//!
//! A site is that memory, one per member-read instruction, and it holds three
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

/// What one member instruction remembers about its last read.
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

    /// The number of reads a site answered.
    pub(crate) fn hits() -> u64 {
        COUNTS.with(|counts| counts.get().0)
    }

    /// The number of reads that took the probe.
    pub(crate) fn misses() -> u64 {
        COUNTS.with(|counts| counts.get().1)
    }

    /// Counts one read a site answered, or one it did not.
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

    /// The interpreter's read reaches the site: a class instance read in a loop
    /// answers from the entry the first read recorded.
    #[test]
    fn a_script_read_records_and_reuses_its_site() {
        let _lock = vm_lock();
        tally::reset();
        let core = EngineCore::new();
        core.run(
            "class Node { var value; }
function scan() {
    var node = new Node();
    var total = 0;
    for (var i = 0; i < 100; i++) {
        node.value = i;
        total = total + node.value;
    }
    return total;
}",
            "site_loop",
        )
        .expect("the script runs");
        assert_eq!(integer(core.eval("scan()", "site_loop")), 4950);
        assert!(
            tally::hits() >= 99,
            "the loop's reads answer from the site: {} hits",
            tally::hits()
        );
    }

    /// A script that inserts a member, and one that reads two objects through
    /// one instruction, both answer what the probe answers.
    #[test]
    fn a_script_change_answers_what_the_probe_answers() {
        let _lock = vm_lock();
        tally::reset();
        let core = EngineCore::new();
        core.run(
            "class Node { var value; }
function scan() {
    var node = new Node();
    var seen = \"\";
    for (var i = 0; i < 8; i++) {
        node.value = i;
        seen = seen + node.value;
        if (i == 3) {
            node.other = 5;
        }
        seen = seen + \":\" + node.value;
    }
    return seen;
}
function reach(node) {
    return node.value;
}
function mixed() {
    var first = new Node();
    var second = new Node();
    var total = 0;
    for (var i = 0; i < 10; i++) {
        first.value = i;
        second.value = i * 2;
        total = total + reach(first) + reach(second);
    }
    return total;
}",
            "site_change",
        )
        .expect("the script runs");
        // every iteration appends the value it wrote, then the value it reads
        // after the possible insertion
        let expected: String = (0..8).map(|value| format!("{value}:{value}")).collect();
        let answer = core
            .eval("scan()", "site_change")
            .expect("the call answers");
        let Variant::String(seen) = &answer else {
            panic!("the call did not answer a text: {answer:?}");
        };
        assert_eq!(seen.to_string(), expected);
        // the same script run again answers the same, with the sites it filled
        let again = core
            .eval("scan()", "site_change")
            .expect("the call answers");
        let Variant::String(seen) = &again else {
            panic!("the call did not answer a text: {again:?}");
        };
        assert_eq!(seen.to_string(), expected);

        // one instruction, two objects: each read is the probe's answer
        assert_eq!(integer(core.eval("mixed()", "site_change")), 135);
    }

    /// The integer an evaluation answered.
    fn integer(answer: Result<Variant, crate::vm::runtime::engine_core::CoreError>) -> i64 {
        match answer {
            Ok(Variant::Integer(value)) => value,
            other => panic!("the call did not answer an integer: {other:?}"),
        }
    }
}
