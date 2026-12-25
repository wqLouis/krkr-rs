//! The array model against the engine's recorded member answers.
//!
//! `tests/fixtures/array_members.txt` holds what the engine answered for one
//! array as a script read, wrote, grew, shrank, sorted and deleted it;
//! `crates/tjs/examples/array_oracle.rs` records it. The check below replays
//! the same operations through the array model (`tjs::vm::runtime::array`) in
//! the same order and compares the kind and the text of every answer, so the
//! model's index space and member operations are the engine's and not only
//! their own idea of them.
//!
//! The index rule has a second check: the probes that pin the write past the
//! end, the far write, the fractional index, the negative index and the named
//! key run against a live engine and against the model, so the answers are the
//! engine's own and not this check's idea of them.
//!
//! A record that holds only the header is a failure, not a pass: the table
//! must be recorded before the check means anything.

use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use tjs::vm::runtime::array::{
    ArrayError, ArrayMember, ArrayObject, ComparatorSort, SortFailure, SortOrder,
};
use tjs::vm::runtime::engine_core::EngineCore;
use tjs::vm::runtime::exec::throw::Unwind;
use tjs::vm::runtime::object::{Dispatch, MemberFlags, ObjectError};
use tjs::vm::runtime::octet::Octet;
use tjs::vm::runtime::string::TjsString;
use tjs::vm::runtime::variant::{Closure, Variant};
use tjs::{Tjs2Engine, TjsValue};

/// The text a class object has on the right of `instanceof`: its handle, never
/// its class name (`reference/krkr2/cpp/core/tjs2/tjsVariant.cpp:187-213`).
const CLASS_OBJECT_TEXT: &str = "(object 0:0)";

/// The probes the record must hold, in the recorder's order.
const PROBES: &[&str] = &[
    "length_initial",
    "count_initial",
    "hole",
    "hole_typeof",
    "element",
    "past_end",
    "past_end_typeof",
    "length_after_read",
    "negative_read",
    "negative_beyond",
    "negative_beyond_typeof",
    "write_past",
    "write_gap",
    "length_after_write",
    "shrink",
    "length_after_shrink",
    "shrink_typeof",
    "grow",
    "grown_hole",
    "write_negative",
    "write_negative_read",
    "write_negative_beyond",
    "add",
    "add_read",
    "insert_head",
    "insert_head_read",
    "insert_middle",
    "insert_middle_read",
    "insert_middle_shift",
    "insert_negative",
    "insert_negative_read",
    "insert_too_negative",
    "insert_past",
    "erase",
    "erase_read",
    "erase_negative",
    "erase_past",
    "erase_too_negative",
    "push",
    "find_first",
    "find_start",
    "find_miss",
    "find_kind",
    "find_same",
    "find_negative_start",
    "find_before",
    "remove_first",
    "remove_rest",
    "remove_miss",
    "join",
    "join_purge",
    "reverse",
    "reverse_read",
    "clear",
    "clear_length",
    "clear_read",
    "sort_push",
    "sort_default",
    "sort_default_join",
    "sort_desc",
    "sort_desc_join",
    "sort_text_clear",
    "sort_text_push",
    "sort_numeric",
    "sort_numeric_join",
    "sort_numeric_desc",
    "sort_numeric_desc_join",
    "sort_string",
    "sort_string_join",
    "sort_string_desc",
    "sort_string_desc_join",
    "sort_unknown_letter",
    "sort_unknown_join",
    "sort_stable",
    "sort_stable_join",
    "queue_clear",
    "queue_push",
    "pop",
    "shift",
    "unshift",
    "queue_join",
    "queue_clear2",
    "pop_empty",
    "shift_empty",
    "delete_push",
    "delete_index",
    "delete_read",
    "delete_past",
    "delete_negative",
    "delete_negative_beyond",
    "delete_string_index",
    "named_write",
    "named_read",
    "named_absent_typeof",
    "named_absent_read",
    "named_delete",
    "named_deleted_typeof",
    "named_delete_again",
    "named_void_write",
    "named_void_read",
    "named_length",
    "padded_write",
    "padded_read",
    "signed_read",
    "dotted_read",
    "named_string_typeof",
    "named_string_read",
    "minus_zero",
    "whitespace_index",
    "signed_space_read",
    "assign",
    "assign_length",
    "assign_first",
    "assign_second",
    "named_survives_assign",
    "instanceof_array",
    "instanceof_object",
    "instanceof_dictionary",
    "instanceof_array_name",
    "instanceof_object_name",
    "instanceof_dictionary_name",
    "instanceof_string_name",
    "instanceof_number_name",
    "instanceof_octet_name",
    "instanceof_split_name",
    "instanceof_literal_name",
    "instanceof_new_name",
    "instanceof_invalidated",
    "split_text_count",
    "split_text_first",
    "split_text_second",
    "split_text_third",
    "split_text_join",
    "split_multi_count",
    "split_multi_join",
    "split_empty_pattern_count",
    "split_empty_pattern_first",
    "split_missing_count",
    "split_missing_first",
    "split_leading_count",
    "split_leading_first",
    "split_leading_purge_count",
    "split_trailing_count",
    "split_trailing_last",
    "split_trailing_purge_count",
    "split_consecutive_count",
    "split_consecutive_second",
    "split_consecutive_purge_count",
    "split_consecutive_purge_join",
    "split_empty_text_count",
    "split_empty_text_first",
    "split_empty_text_purge_count",
    "split_purge_zero_count",
    "split_purge_one_count",
    "split_purge_two_count",
    "split_purge_text_count",
    "split_reserved_ignored_count",
    "split_number_pattern_count",
    "split_void_pattern_count",
    "split_void_text_count",
    "split_void_text_first",
    "split_one_param_refused",
    "split_octet_pattern_refused",
    "split_octet_pattern_cleared",
    "split_octet_text_refused",
    "split_octet_text_cleared",
];

/// One recorded answer.
struct Record {
    /// The probe's name.
    probe: String,
    /// The kind `typeof` reports for the answer.
    kind: String,
    /// The answer as text, escaped.
    text: String,
}

#[test]
fn the_array_model_reproduces_the_recorded_member_answers() {
    let records = recorded_answers();
    assert_eq!(
        records.len(),
        PROBES.len(),
        "the record holds {} probes and this check knows {}; record it again with \
         `cargo run -p tjs --example array_oracle`",
        records.len(),
        PROBES.len()
    );
    for (record, probe) in records.iter().zip(PROBES) {
        assert_eq!(
            record.probe.as_str(),
            *probe,
            "the record's probes are not the table this check knows; record it again with \
             `cargo run -p tjs --example array_oracle`"
        );
    }
    let array = replayed();
    for record in &records {
        if DEFERRED.contains(&record.probe.as_str()) {
            continue;
        }
        let (kind, text) = answer(run_probe(&array, &record.probe));
        assert_eq!(record.kind, kind, "probe {}: the kind", record.probe);
        assert_eq!(record.text, text, "probe {}: the text", record.probe);
    }
    deferred_are_what_the_engine_raised(&records);
}

/// An invalidated array refuses the class question with the engine's own
/// invalid-object error, never with `false`.
///
/// reference/krkr2/cpp/core/tjs2/tjsArray.cpp:1750-1758 (a named class question
/// delegates to the custom object);
/// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1764-1765 (the custom object
/// checks its validity before it compares a name).
#[test]
fn an_invalidated_array_refuses_the_class_question() {
    let array = ArrayObject::new();
    assert!(array.invalidate(), "the array invalidates");
    assert_eq!(
        array.is_instance_of(&text("Array"), None),
        Err(ObjectError::InvalidObject)
    );
}

/// The probes whose rule this model cannot answer: the engine raised before the
/// array was ever reached.
const DEFERRED: &[&str] = &["instanceof_object"];

/// A deferred record must say what the engine did, so that the packet which
/// owns the rule has something to turn green instead of a silent skip.
fn deferred_are_what_the_engine_raised(records: &[Record]) {
    for name in DEFERRED {
        let record = records
            .iter()
            .find(|record| record.probe == *name)
            .unwrap_or_else(|| panic!("the record does not hold the deferred probe {name}"));
        // "Object" is not a member of the global object, so the engine raised
        // while resolving the name, before the instance check
        // (`tjsInterCodeExec.cpp`, the member-read opcodes). Name resolution is
        // the context packet's rule, not the array's.
        assert_eq!(
            record.kind, "!raise",
            "the deferred probe {name} no longer raises: its rule has landed, so replay it \
             instead of deferring it"
        );
    }
}

/// The array the recorder's setup builds: a value, a hole, a value, a hole and
/// a value.
fn replayed() -> ArrayObject {
    let array = ArrayObject::new();
    write(&array, "2", &Variant::from("c"));
    write(&array, "0", &Variant::from(1i64));
    write(&array, "4", &Variant::from(5i64));
    array
}

/// The answer the array model gives for one probe.
///
/// The operations run in the record's order and share the one array, so a
/// probe that writes is a change the probes after it see.
fn run_probe(array: &ArrayObject, probe: &str) -> Result<Variant, ()> {
    match probe {
        "length_initial" | "count_initial" => Ok(count(array)),
        "hole" => read_at(array, 1),
        "hole_typeof" => typeof_at(array, 1),
        "element" => read_at(array, 2),
        "past_end" => read_at(array, 9),
        "past_end_typeof" => typeof_at(array, 9),
        "length_after_read" => Ok(count(array)),
        "negative_read" => read_at(array, -1),
        "negative_beyond" => read_at(array, -9),
        "negative_beyond_typeof" => typeof_at(array, -9),
        "write_past" => {
            array
                .prop_set_by_num(7, MemberFlags::ENSURE, &Variant::from(9i64))
                .expect("the write is served");
            Ok(Variant::from(9i64))
        }
        "write_gap" => read_at(array, 5),
        "length_after_write" => Ok(count(array)),
        "shrink" => {
            write(array, "length", &Variant::from(3i64));
            Ok(Variant::from(3i64))
        }
        "length_after_shrink" => Ok(count(array)),
        "shrink_typeof" => typeof_at(array, 3),
        "grow" => {
            write(array, "length", &Variant::from(5i64));
            Ok(Variant::from(5i64))
        }
        "grown_hole" => read_at(array, 4),
        "write_negative" => {
            array
                .prop_set_by_num(-1, MemberFlags::ENSURE, &Variant::from("z"))
                .expect("the write is served");
            Ok(Variant::from("z"))
        }
        "write_negative_read" => read_at(array, 4),
        "write_negative_beyond" => {
            let error = array
                .prop_set_by_num(-9, MemberFlags::ENSURE, &Variant::from(1i64))
                .expect_err("the write is refused");
            assert_eq!(error, ObjectError::MemberNotFound);
            Err(())
        }
        "add" => {
            let index = array
                .append(Variant::from("a"))
                .expect("the value is appended");
            Ok(Variant::from(
                i64::try_from(index).expect("the index fits a 64-bit integer"),
            ))
        }
        "add_read" => read_at(array, 5),
        "insert_head" => {
            array
                .insert(0, Variant::from("i"))
                .expect("the value is inserted");
            Ok(Variant::Void)
        }
        "insert_head_read" => read_at(array, 0),
        "insert_middle" => {
            array
                .insert(2, Variant::from("m"))
                .expect("the value is inserted");
            Ok(Variant::Void)
        }
        "insert_middle_read" => read_at(array, 2),
        "insert_middle_shift" => read_at(array, 3),
        "insert_negative" => {
            array
                .insert(-1, Variant::from("e"))
                .expect("the value is inserted");
            Ok(Variant::Void)
        }
        "insert_negative_read" => read_at(array, 7),
        "insert_too_negative" => {
            let error = array
                .insert(-99, Variant::from(1i64))
                .expect_err("the position is out of range");
            assert_eq!(error, ArrayError::IndexOutOfRange);
            Err(())
        }
        "insert_past" => {
            let error = array
                .insert(99, Variant::from(1i64))
                .expect_err("the position is out of range");
            assert_eq!(error, ArrayError::IndexOutOfRange);
            Err(())
        }
        "erase" => {
            array.erase(0).expect("the element is removed");
            Ok(Variant::Void)
        }
        "erase_read" => read_at(array, 0),
        "erase_negative" => {
            array.erase(-1).expect("the element is removed");
            Ok(Variant::Void)
        }
        "erase_past" => {
            let error = array.erase(99).expect_err("the position is out of range");
            assert_eq!(error, ArrayError::IndexOutOfRange);
            Err(())
        }
        "erase_too_negative" => {
            let error = array.erase(-99).expect_err("the position is out of range");
            assert_eq!(error, ArrayError::IndexOutOfRange);
            Err(())
        }
        "push" => {
            let length = array
                .push(&[
                    Variant::from(7i64),
                    Variant::from(7i64),
                    Variant::from(8i64),
                ])
                .expect("the values are appended");
            Ok(Variant::from(
                i64::try_from(length).expect("the length fits a 64-bit integer"),
            ))
        }
        "find_first" => Ok(find(array, &Variant::from(7i64), 0)),
        "find_start" => Ok(find(array, &Variant::from(7i64), 8)),
        "find_miss" => Ok(find(array, &Variant::from(99i64), 0)),
        "find_kind" => Ok(find(array, &Variant::from(1.0f64), 0)),
        "find_same" => Ok(find(array, &Variant::from(1i64), 0)),
        "find_negative_start" => Ok(find(array, &Variant::from(8i64), -1)),
        "find_before" => Ok(find(array, &Variant::from(7i64), -99)),
        "remove_first" => Ok(removed(
            array
                .remove(&Variant::from(7i64), false)
                .expect("the elements are removed"),
        )),
        "remove_rest" => Ok(removed(
            array
                .remove(&Variant::from(7i64), true)
                .expect("the elements are removed"),
        )),
        "remove_miss" => Ok(removed(
            array
                .remove(&Variant::from(99i64), true)
                .expect("the elements are removed"),
        )),
        "join" => Ok(Variant::from(
            array
                .join(&TjsString::from("-"), false)
                .expect("the elements join"),
        )),
        "join_purge" => Ok(Variant::from(
            array
                .join(&TjsString::from("-"), true)
                .expect("the elements join"),
        )),
        "reverse" => {
            array.reverse().expect("the elements reverse");
            Ok(Variant::Void)
        }
        "reverse_read" => read_at(array, 0),
        "clear" | "sort_text_clear" | "queue_clear" | "queue_clear2" => {
            array.clear().expect("the elements clear");
            Ok(Variant::Void)
        }
        "clear_length" | "named_length" => Ok(count(array)),
        "clear_read" => read_at(array, 0),
        "sort_push" => {
            let length = array
                .push(&[
                    Variant::from(3i64),
                    Variant::from(1i64),
                    Variant::from(2i64),
                ])
                .expect("the values are appended");
            Ok(Variant::from(
                i64::try_from(length).expect("the length fits a 64-bit integer"),
            ))
        }
        "sort_default" => {
            array
                .sort(SortOrder::Ascending, false)
                .expect("the values sort");
            Ok(Variant::Void)
        }
        "sort_default_join" => Ok(joined(array, ",")),
        "sort_desc" => {
            array
                .sort(SortOrder::Descending, false)
                .expect("the values sort");
            Ok(Variant::Void)
        }
        "sort_desc_join" => Ok(joined(array, ",")),
        "sort_text_push" => {
            let length = array
                .push(&[Variant::from("10"), Variant::from("9"), Variant::from("1")])
                .expect("the values are appended");
            Ok(Variant::from(
                i64::try_from(length).expect("the length fits a 64-bit integer"),
            ))
        }
        "sort_numeric" => {
            array
                .sort(SortOrder::NumericAscending, false)
                .expect("the values sort");
            Ok(Variant::Void)
        }
        "sort_numeric_join" => Ok(joined(array, ",")),
        "sort_numeric_desc" => {
            array
                .sort(SortOrder::NumericDescending, false)
                .expect("the values sort");
            Ok(Variant::Void)
        }
        "sort_numeric_desc_join" => Ok(joined(array, ",")),
        "sort_string" => {
            array
                .sort(SortOrder::TextAscending, false)
                .expect("the values sort");
            Ok(Variant::Void)
        }
        "sort_string_join" => Ok(joined(array, ",")),
        "sort_string_desc" => {
            array
                .sort(SortOrder::TextDescending, false)
                .expect("the values sort");
            Ok(Variant::Void)
        }
        "sort_string_desc_join" => Ok(joined(array, ",")),
        "sort_unknown_letter" => {
            array
                .sort(SortOrder::from_letter(Some('?')), false)
                .expect("the values sort");
            Ok(Variant::Void)
        }
        "sort_unknown_join" => Ok(joined(array, ",")),
        "sort_stable" => {
            array
                .sort(SortOrder::Ascending, true)
                .expect("the values sort");
            Ok(Variant::Void)
        }
        "sort_stable_join" => Ok(joined(array, ",")),
        "queue_push" | "delete_push" => {
            let length = array
                .push(&[
                    Variant::from(1i64),
                    Variant::from(2i64),
                    Variant::from(3i64),
                ])
                .expect("the values are appended");
            Ok(Variant::from(
                i64::try_from(length).expect("the length fits a 64-bit integer"),
            ))
        }
        "pop" => Ok(array.pop().expect("the element is removed")),
        "shift" => Ok(array.shift().expect("the element is removed")),
        "unshift" => {
            let length = array
                .unshift(&[Variant::from(0i64)])
                .expect("the value is inserted");
            Ok(Variant::from(
                i64::try_from(length).expect("the length fits a 64-bit integer"),
            ))
        }
        "queue_join" => Ok(joined(array, ",")),
        "pop_empty" => Ok(array.pop().expect("the empty answer is served")),
        "shift_empty" => Ok(array.shift().expect("the empty answer is served")),
        "delete_index" => delete_at(array, 0),
        "delete_read" => read_at(array, 0),
        "delete_past" => delete_at(array, 9),
        "delete_negative" => delete_at(array, -1),
        "delete_negative_beyond" => delete_at(array, -9),
        "delete_string_index" => delete_name(array, "0"),
        "named_write" => {
            write(array, "note", &Variant::from("n"));
            Ok(Variant::from("n"))
        }
        "named_read" => read_name(array, "note"),
        "named_absent_typeof" => typeof_name(array, "nope"),
        "named_absent_read" => {
            let error = array
                .prop_get(&text("nope"), MemberFlags::NONE, None)
                .expect_err("the member does not exist");
            assert_eq!(error, ObjectError::MemberNotFound);
            Err(())
        }
        "named_delete" => delete_name(array, "note"),
        "named_deleted_typeof" => typeof_name(array, "note"),
        "named_delete_again" => delete_name(array, "note"),
        "named_void_write" => {
            write(array, "blank", &Variant::Void);
            Ok(Variant::Void)
        }
        "named_void_read" => read_name(array, "blank"),
        "padded_write" => {
            write(array, " 2 ", &Variant::from("p"));
            Ok(Variant::from("p"))
        }
        "padded_read" => read_name(array, " 2 "),
        "signed_read" => read_name(array, "+2"),
        "dotted_read" => read_name(array, "2.9"),
        "named_string_typeof" => typeof_name(array, "2x"),
        "named_string_read" => {
            let error = array
                .prop_get(&text("2x"), MemberFlags::NONE, None)
                .expect_err("the member does not exist");
            assert_eq!(error, ObjectError::MemberNotFound);
            Err(())
        }
        "minus_zero" => read_name(array, "-0"),
        "whitespace_index" => read_name(array, "\t1\n"),
        "signed_space_read" => read_name(array, "- 1"),
        "assign" => {
            let source = ArrayObject::new();
            source
                .push(&[Variant::from(4i64), Variant::from(5i64)])
                .expect("the source values are appended");
            array.assign(&source).expect("the elements are assigned");
            Ok(Variant::Void)
        }
        "assign_length" => Ok(count(array)),
        "assign_first" => read_at(array, 0),
        "assign_second" => read_at(array, 1),
        "named_survives_assign" => typeof_name(array, "blank"),
        // `a instanceof Array` compares the class object's handle text, not
        // its class name (`reference/krkr2/cpp/core/tjs2/tjsVariant.cpp:187-213`).
        "instanceof_array" | "instanceof_dictionary" => Ok(instance_of(array, CLASS_OBJECT_TEXT)),
        "instanceof_object" => Ok(instance_of(array, "Object")),
        // reference/krkr2/cpp/core/tjs2/tjsArray.cpp:1750-1758 (a named class
        // question is the custom object's), and
        // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1767-1781 (the custom
        // object answers "Object" or a class name it carries).
        "instanceof_array_name" => Ok(instance_of(array, "Array")),
        "instanceof_object_name" => Ok(instance_of(array, "Object")),
        "instanceof_dictionary_name" => Ok(instance_of(array, "Dictionary")),
        "instanceof_string_name" => Ok(instance_of(array, "String")),
        "instanceof_number_name" => Ok(instance_of(array, "Number")),
        "instanceof_octet_name" => Ok(instance_of(array, "Octet")),
        // A split array, a literal and a construction all carry the class
        // name the native construction adds
        // (`reference/krkr2/cpp/core/tjs2/tjsNative.cpp:323-325`).
        "instanceof_split_name" => {
            let split = ArrayObject::new();
            call_split(
                &split,
                &Variant::from(","),
                &Variant::from("a,b"),
                &Variant::Void,
                &Variant::Void,
            )
            .expect("the split is served");
            Ok(instance_of(&split, "Array"))
        }
        "instanceof_literal_name" => Ok(instance_of(&ArrayObject::new(), "Array")),
        "instanceof_new_name" => Ok(instance_of(&ArrayObject::new(), "Array")),
        // An invalidated array refuses the class question instead of answering
        // false (`reference/krkr2/cpp/core/tjs2/tjsArray.cpp:1750-1758`;
        // `reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1764-1765`).
        "instanceof_invalidated" => {
            let invalidated = ArrayObject::new();
            assert!(invalidated.invalidate(), "the array invalidates");
            let error = invalidated
                .is_instance_of(&text("Array"), None)
                .expect_err("the invalidated array refuses the class question");
            assert_eq!(error, ObjectError::InvalidObject);
            Err(())
        }
        // reference/krkr2/cpp/core/tjs2/tjsArray.cpp:490-560
        "split_text_count" => split_count(
            array,
            &Variant::from(","),
            &Variant::from("a,b,c"),
            &Variant::Void,
            &Variant::Void,
        ),
        "split_text_first" => split_element(
            array,
            &Variant::from(","),
            &Variant::from("a,b,c"),
            &Variant::Void,
            &Variant::Void,
            0,
        ),
        "split_text_second" => split_element(
            array,
            &Variant::from(","),
            &Variant::from("a,b,c"),
            &Variant::Void,
            &Variant::Void,
            1,
        ),
        "split_text_third" => split_element(
            array,
            &Variant::from(","),
            &Variant::from("a,b,c"),
            &Variant::Void,
            &Variant::Void,
            2,
        ),
        "split_text_join" => split_join(
            array,
            &Variant::from(","),
            &Variant::from("a,b,c"),
            &Variant::Void,
            &Variant::Void,
            "|",
        ),
        "split_multi_count" => split_count(
            array,
            &Variant::from(",;"),
            &Variant::from("a,b;c"),
            &Variant::Void,
            &Variant::Void,
        ),
        "split_multi_join" => split_join(
            array,
            &Variant::from(",;"),
            &Variant::from("a,b;c"),
            &Variant::Void,
            &Variant::Void,
            "|",
        ),
        "split_empty_pattern_count" => split_count(
            array,
            &Variant::from(""),
            &Variant::from("abc"),
            &Variant::Void,
            &Variant::Void,
        ),
        "split_empty_pattern_first" => split_element(
            array,
            &Variant::from(""),
            &Variant::from("abc"),
            &Variant::Void,
            &Variant::Void,
            0,
        ),
        "split_missing_count" => split_count(
            array,
            &Variant::from(","),
            &Variant::from("abc"),
            &Variant::Void,
            &Variant::Void,
        ),
        "split_missing_first" => split_element(
            array,
            &Variant::from(","),
            &Variant::from("abc"),
            &Variant::Void,
            &Variant::Void,
            0,
        ),
        "split_leading_count" => split_count(
            array,
            &Variant::from(","),
            &Variant::from(",a"),
            &Variant::Void,
            &Variant::Void,
        ),
        "split_leading_first" => split_element(
            array,
            &Variant::from(","),
            &Variant::from(",a"),
            &Variant::Void,
            &Variant::Void,
            0,
        ),
        "split_leading_purge_count" => split_count(
            array,
            &Variant::from(","),
            &Variant::from(",a"),
            &Variant::Void,
            &Variant::from(1i64),
        ),
        "split_trailing_count" => split_count(
            array,
            &Variant::from(","),
            &Variant::from("a,"),
            &Variant::Void,
            &Variant::Void,
        ),
        "split_trailing_last" => split_element(
            array,
            &Variant::from(","),
            &Variant::from("a,"),
            &Variant::Void,
            &Variant::Void,
            1,
        ),
        "split_trailing_purge_count" => split_count(
            array,
            &Variant::from(","),
            &Variant::from("a,"),
            &Variant::Void,
            &Variant::from(1i64),
        ),
        "split_consecutive_count" => split_count(
            array,
            &Variant::from(","),
            &Variant::from("a,,b"),
            &Variant::Void,
            &Variant::Void,
        ),
        "split_consecutive_second" => split_element(
            array,
            &Variant::from(","),
            &Variant::from("a,,b"),
            &Variant::Void,
            &Variant::Void,
            1,
        ),
        "split_consecutive_purge_count" => split_count(
            array,
            &Variant::from(","),
            &Variant::from("a,,b"),
            &Variant::Void,
            &Variant::from(1i64),
        ),
        "split_consecutive_purge_join" => split_join(
            array,
            &Variant::from(","),
            &Variant::from("a,,b"),
            &Variant::Void,
            &Variant::from(1i64),
            "|",
        ),
        "split_empty_text_count" => split_count(
            array,
            &Variant::from(","),
            &Variant::from(""),
            &Variant::Void,
            &Variant::Void,
        ),
        "split_empty_text_first" => split_element(
            array,
            &Variant::from(","),
            &Variant::from(""),
            &Variant::Void,
            &Variant::Void,
            0,
        ),
        "split_empty_text_purge_count" => split_count(
            array,
            &Variant::from(","),
            &Variant::from(""),
            &Variant::Void,
            &Variant::from(1i64),
        ),
        "split_purge_zero_count" => split_count(
            array,
            &Variant::from(","),
            &Variant::from("a,,b"),
            &Variant::Void,
            &Variant::from(0i64),
        ),
        "split_purge_one_count" => split_count(
            array,
            &Variant::from(","),
            &Variant::from("a,,b"),
            &Variant::Void,
            &Variant::from(1i64),
        ),
        "split_purge_two_count" => split_count(
            array,
            &Variant::from(","),
            &Variant::from("a,,b"),
            &Variant::Void,
            &Variant::from(2i64),
        ),
        "split_purge_text_count" => split_count(
            array,
            &Variant::from(","),
            &Variant::from("a,,b"),
            &Variant::Void,
            &Variant::from("abc"),
        ),
        "split_reserved_ignored_count" => split_count(
            array,
            &Variant::from(","),
            &Variant::from("a,b"),
            &Variant::from(1i64),
            &Variant::from(0i64),
        ),
        "split_number_pattern_count" => split_count(
            array,
            &Variant::from(1i64),
            &Variant::from("a1b"),
            &Variant::Void,
            &Variant::Void,
        ),
        "split_void_pattern_count" => split_count(
            array,
            &Variant::Void,
            &Variant::from("abc"),
            &Variant::Void,
            &Variant::Void,
        ),
        "split_void_text_count" => split_count(
            array,
            &Variant::from(","),
            &Variant::Void,
            &Variant::Void,
            &Variant::Void,
        ),
        "split_void_text_first" => split_element(
            array,
            &Variant::from(","),
            &Variant::Void,
            &Variant::Void,
            &Variant::Void,
            0,
        ),
        "split_one_param_refused" => {
            let answer = array.func_call(&text("split"), Some(&[Variant::from(",")]), None);
            assert!(
                matches!(answer, Err(ObjectError::ParameterCount)),
                "the one-parameter call was served"
            );
            Err(())
        }
        "split_octet_pattern_refused" => split_refused(
            array,
            &Variant::Octet(Octet::from_slice(&[1])),
            &Variant::from("a,b"),
        ),
        "split_octet_pattern_cleared" => Ok(count(array)),
        "split_octet_text_refused" => split_refused(
            array,
            &Variant::from(","),
            &Variant::Octet(Octet::from_slice(&[1])),
        ),
        "split_octet_text_cleared" => Ok(count(array)),
        other => panic!("the check has no replay for the recorded probe: {other}"),
    }
}

/// The (kind, text) pair one answer contributes to the record.
fn answer(result: Result<Variant, ()>) -> (String, String) {
    match result {
        Ok(value) => {
            let kind = value.type_name().to_owned();
            let text = value.to_string().expect("the answer has a text");
            (kind, escaped(&text.to_string()))
        }
        Err(()) => (String::from("!raise"), String::new()),
    }
}

/// The number of elements, as the answer a property read gives.
fn count(array: &ArrayObject) -> Variant {
    Variant::from(i64::try_from(array.len()).expect("the count fits a 64-bit integer"))
}

/// The element at `index`, a probe that expects a read to be served.
fn read_at(array: &ArrayObject, index: i64) -> Result<Variant, ()> {
    match array.prop_get_by_num(index, MemberFlags::NONE) {
        Ok(value) => Ok(value),
        Err(error) => panic!("the read at {index} failed: {error}"),
    }
}

/// The element `name` reads, a probe that expects a read to be served.
fn read_name(array: &ArrayObject, name: &str) -> Result<Variant, ()> {
    match array.prop_get(&text(name), MemberFlags::NONE, None) {
        Ok(value) => Ok(value),
        Err(error) => panic!("the read of {name:?} failed: {error}"),
    }
}

/// The kind `typeof` reports for the element at `index`.
fn typeof_at(array: &ArrayObject, index: i64) -> Result<Variant, ()> {
    match array.prop_get_by_num(index, MemberFlags::MUST_EXIST) {
        Ok(Variant::Void) => Ok(Variant::from("void")),
        Ok(value) => Ok(Variant::from(value.type_name())),
        Err(ObjectError::MemberNotFound) => Ok(Variant::from("undefined")),
        Err(error) => panic!("the typeof read at {index} failed: {error}"),
    }
}

/// The kind `typeof` reports for the member `name`.
fn typeof_name(array: &ArrayObject, name: &str) -> Result<Variant, ()> {
    match array.prop_get(&text(name), MemberFlags::MUST_EXIST, None) {
        Ok(Variant::Void) => Ok(Variant::from("void")),
        Ok(value) => Ok(Variant::from(value.type_name())),
        Err(ObjectError::MemberNotFound | ObjectError::MemberMustExist) => {
            Ok(Variant::from("undefined"))
        }
        Err(error) => panic!("the typeof read of {name:?} failed: {error}"),
    }
}

/// The position of the first element equal to `value`, or `-1`.
fn find(array: &ArrayObject, value: &Variant, start: i64) -> Variant {
    Variant::from(array.find(value, start).expect("the search is served"))
}

/// The number of removed elements as a script number.
fn removed(count: usize) -> Variant {
    Variant::from(i64::try_from(count).expect("the count fits a 64-bit integer"))
}

/// The elements joined with `delimiter`.
fn joined(array: &ArrayObject, delimiter: &str) -> Variant {
    Variant::from(
        array
            .join(&TjsString::from(delimiter), false)
            .expect("the elements join"),
    )
}

/// Deletes the element at `index` and answers the boolean the operator gives.
fn delete_at(array: &ArrayObject, index: i64) -> Result<Variant, ()> {
    match array.delete_member_by_num(index) {
        Ok(()) => Ok(Variant::from(1i64)),
        Err(ObjectError::MemberNotFound) => Ok(Variant::from(0i64)),
        Err(error) => panic!("the delete at {index} failed: {error}"),
    }
}

/// Deletes the member `name` and answers the boolean the operator gives.
fn delete_name(array: &ArrayObject, name: &str) -> Result<Variant, ()> {
    match array.delete_member(&text(name), MemberFlags::NONE, None) {
        Ok(()) => Ok(Variant::from(1i64)),
        Err(ObjectError::MemberNotFound) => Ok(Variant::from(0i64)),
        Err(error) => panic!("the delete of {name:?} failed: {error}"),
    }
}

/// Whether the array belongs to `class`, as the operator's answer.
fn instance_of(array: &ArrayObject, class: &str) -> Variant {
    match array.is_instance_of(&text(class), None) {
        Ok(true) => Variant::from(1i64),
        Ok(false) => Variant::from(0i64),
        Err(error) => panic!("the class test for {class:?} failed: {error}"),
    }
}

/// Calls the array's `split` member through the dispatch surface.
fn call_split(
    array: &ArrayObject,
    pattern: &Variant,
    subject: &Variant,
    reserved: &Variant,
    purge: &Variant,
) -> Result<(), ObjectError> {
    array
        .func_call(
            &text("split"),
            Some(&[
                pattern.clone(),
                subject.clone(),
                reserved.clone(),
                purge.clone(),
            ]),
            None,
        )
        .map(|_answer| ())
}

/// Splits and answers the count.
fn split_count(
    array: &ArrayObject,
    pattern: &Variant,
    text: &Variant,
    reserved: &Variant,
    purge: &Variant,
) -> Result<Variant, ()> {
    match call_split(array, pattern, text, reserved, purge) {
        Ok(()) => Ok(count(array)),
        Err(error) => panic!("the split failed: {error}"),
    }
}

/// Splits and answers the element at `index`.
fn split_element(
    array: &ArrayObject,
    pattern: &Variant,
    text: &Variant,
    reserved: &Variant,
    purge: &Variant,
    index: i64,
) -> Result<Variant, ()> {
    match call_split(array, pattern, text, reserved, purge) {
        Ok(()) => read_at(array, index),
        Err(error) => panic!("the split failed: {error}"),
    }
}

/// Splits and answers the elements joined with `delimiter`.
fn split_join(
    array: &ArrayObject,
    pattern: &Variant,
    text: &Variant,
    reserved: &Variant,
    purge: &Variant,
    delimiter: &str,
) -> Result<Variant, ()> {
    match call_split(array, pattern, text, reserved, purge) {
        Ok(()) => Ok(joined(array, delimiter)),
        Err(error) => panic!("the split failed: {error}"),
    }
}

/// Splits and asserts the dispatch surface refused the call.
fn split_refused(array: &ArrayObject, pattern: &Variant, text: &Variant) -> Result<Variant, ()> {
    match call_split(array, pattern, text, &Variant::Void, &Variant::Void) {
        Err(ObjectError::Engine(_)) => Err(()),
        Ok(()) => panic!("the split answered where the engine raised"),
        Err(error) => panic!("the split failed with another error: {error}"),
    }
}

/// Writes `value` to the member `name` the way an assignment does.
fn write(array: &ArrayObject, name: &str, value: &Variant) {
    array
        .prop_set(&text(name), MemberFlags::ENSURE, value, None)
        .expect("the write is served");
}

/// A name.
fn text(name: &str) -> TjsString {
    TjsString::from(name)
}

/// The text escaped so that one probe stays on one line, the same way the
/// recorder writes it.
fn escaped(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\t' => escaped.push_str("\\t"),
            '\n' => escaped.push_str("\\n"),
            '\\' => escaped.push_str("\\\\"),
            character if character < ' ' => {
                escaped.push_str(&format!("\\x{:02x}", u32::from(character)));
            }
            character => escaped.push(character),
        }
    }
    escaped
}

/// The records of the fixture; a record with no data line is a failure.
fn recorded_answers() -> Vec<Record> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/array_members.txt");
    let table = match fs::read_to_string(&path) {
        Ok(table) => table,
        Err(error) => panic!(
            "the array member fixture {} is not readable: {error}; record it with \
             `cargo run -p tjs --example array_oracle`",
            path.display()
        ),
    };
    let mut records = Vec::new();
    for line in table.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split('\t');
        let (Some(probe), Some(kind), Some(text)) = (fields.next(), fields.next(), fields.next())
        else {
            panic!("the fixture line is not `probe<TAB>kind<TAB>text`: {line:?}");
        };
        assert!(
            fields.next().is_none(),
            "the fixture line has more than three fields: {line:?}"
        );
        records.push(Record {
            probe: probe.to_owned(),
            kind: kind.to_owned(),
            text: text.to_owned(),
        });
    }
    assert!(
        !records.is_empty(),
        "the array member fixture records nothing; record it with \
         `cargo run -p tjs --example array_oracle`"
    );
    records
}

/// The C++ TJS2 VM is single-threaded; serialise the check that boots it.
static VM_LOCK: Mutex<()> = Mutex::new(());

/// The guard the check that boots the engine holds.
fn vm_lock() -> MutexGuard<'static, ()> {
    VM_LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// The script that gives the engine its probe function and the array the index
/// probes act on.
const INDEX_SETUP: &str = r#"function arrayProbe(value) {
    return (typeof (value)) + ":" + ("" + value);
}
var b = new Array();
"#;

/// The index probes: the id the check names the rule by, and the expression the
/// engine evaluates against its own array `b`.
///
/// The probes run in this order and share the one array, so an expression that
/// writes is a change the probes after it see.
const INDEX_PROBES: &[(&str, &str)] = &[
    // a write past the end grows the array, and the positions it skips are
    // holes, not values
    ("extend_write", "(b[5] = 7)"),
    ("extend_count", "b.count"),
    ("extend_hole", "b[3]"),
    ("extend_hole_typeof", "typeof (b[3])"),
    ("extend_element", "b[5]"),
    // a read past the end answers the empty value and does not grow anything
    ("extend_past_read", "b[99]"),
    ("extend_past_typeof", "typeof (b[99])"),
    // an in-range write replaces the element and leaves the count alone
    ("in_range_write", "(b[1] = 9)"),
    ("in_range_read", "b[1]"),
    ("in_range_count", "b.count"),
    // a far write grows to the position it names, not by one
    ("far_write", "(b[100] = 1)"),
    ("far_count", "b.count"),
    ("far_hole", "b[50]"),
    ("far_end_hole", "b[99]"),
    ("far_element", "b[100]"),
    // a negative index counts from the end, and one below the start is refused
    ("negative_write", "(b[-1] = 8)"),
    ("negative_read", "b[100]"),
    ("negative_beyond_write", "(b[-102] = 8)"),
    ("negative_beyond_count", "b.count"),
    // a fractional index is the integer its text names before the point
    ("fractional_write", "(b[1.5] = 4)"),
    ("fractional_read", "b[1]"),
    // a text subscript names an index by the class's own rule, so it grows too
    ("string_index_write", "(b[\"7\"] = 3)"),
    ("string_index_read", "b[\"7\"]"),
    ("shrink", "(b.length = 8)"),
    ("string_grow_write", "(b[\"12\"] = 5)"),
    ("string_grow_count", "b.count"),
    ("string_grow_hole", "b[11]"),
    ("string_grow_read", "b[\"12\"]"),
    // a key that names no index is a named member and leaves the count alone
    ("named_write", "(b[\"text\"] = 1)"),
    ("named_read", "b[\"text\"]"),
    ("named_typeof", "typeof (b[\"text\"])"),
    ("named_count", "b.count"),
    // a delete shifts the tail down and answers a boolean
    ("delete_index", "(delete b[1])"),
    ("delete_read", "b[1]"),
    ("delete_tail", "b[4]"),
    ("delete_count", "b.count"),
    ("delete_past", "(delete b[99])"),
    ("delete_negative", "(delete b[-1])"),
    ("delete_negative_count", "b.count"),
    ("delete_too_negative", "(delete b[-99])"),
    ("named_delete", "(delete b[\"text\"])"),
    ("named_delete_typeof", "typeof (b[\"text\"])"),
    ("named_delete_again", "(delete b[\"text\"])"),
];

/// The index rule on a live engine and on the model, one probe at a time.
///
/// The two sides hold one array each and run the same probes in the same order,
/// so the state a probe sees is the state the probe before it left. Every
/// answer — the kind `typeof` names and the text — must be the same, which is
/// what makes the model's index space the engine's.
///
/// reference/krkr2/cpp/core/tjs2/tjsArray.cpp:1612-1638 — `PropSetByNum`
/// resolves a negative index against the count, refuses a write below the
/// start, and otherwise resizes the sequence to the position plus one before it
/// stores; reference/krkr2/cpp/core/tjs2/tjsArray.cpp:1377-1392 — a read at a
/// position the sequence does not reach answers the empty value, the count is
/// the sequence's size, and `count`/`length` resizes it;
/// reference/krkr2/cpp/core/tjs2/tjsArray.cpp:1652-1684 — a delete shifts the
/// tail down and a position outside the sequence is a missing member.
#[test]
fn the_index_rule_is_the_engines_on_a_live_script_and_on_the_model() {
    let _lock = vm_lock();
    let engine = Tjs2Engine::new().expect("the engine starts");
    engine
        .exec_script_discard_cpp(INDEX_SETUP, "array_members")
        .expect("the setup runs");
    let array = ArrayObject::new();
    for &(probe, expression) in INDEX_PROBES {
        let call = format!("arrayProbe({expression})");
        let recorded = match engine.eval(&call, "array_members") {
            Ok(TjsValue::String(answer)) => split_engine_answer(&answer, probe),
            Ok(other) => panic!("probe {probe}: the engine answered {other:?}"),
            Err(_raised) => (String::from("!raise"), String::new()),
        };
        let replayed = answer(run_index_probe(&array, probe));
        assert_eq!(recorded, replayed, "probe {probe}: `{expression}`");
    }
}

/// The kind and the text an engine answer holds, unescaped and escaped the way
/// the record writes it.
fn split_engine_answer(answer: &str, probe: &str) -> (String, String) {
    match answer.split_once(':') {
        Some((kind, text)) => (kind.to_owned(), escaped(text)),
        None => panic!("probe {probe}: the answer has no kind and text: {answer:?}"),
    }
}

/// One index probe's answer on the model's array.
fn run_index_probe(array: &ArrayObject, probe: &str) -> Result<Variant, ()> {
    match probe {
        "extend_write" => {
            write_num(array, 5, &Variant::from(7i64));
            Ok(Variant::from(7i64))
        }
        "extend_count" => Ok(count(array)),
        "extend_hole" => read_at(array, 3),
        "extend_hole_typeof" => typeof_at(array, 3),
        "extend_element" => read_at(array, 5),
        "extend_past_read" => read_at(array, 99),
        "extend_past_typeof" => typeof_at(array, 99),
        "in_range_write" => {
            write_num(array, 1, &Variant::from(9i64));
            Ok(Variant::from(9i64))
        }
        "in_range_read" => read_at(array, 1),
        "in_range_count" => Ok(count(array)),
        "far_write" => {
            write_num(array, 100, &Variant::from(1i64));
            Ok(Variant::from(1i64))
        }
        "far_count" => Ok(count(array)),
        "far_hole" => read_at(array, 50),
        "far_end_hole" => read_at(array, 99),
        "far_element" => read_at(array, 100),
        "negative_write" => {
            write_num(array, -1, &Variant::from(8i64));
            Ok(Variant::from(8i64))
        }
        "negative_read" => read_at(array, 100),
        "negative_beyond_write" => {
            let error = array
                .prop_set_by_num(-102, MemberFlags::ENSURE, &Variant::from(8i64))
                .expect_err("the write below the start is refused");
            assert_eq!(error, ObjectError::MemberNotFound);
            Err(())
        }
        "negative_beyond_count" => Ok(count(array)),
        "fractional_write" => {
            write(array, "1.5", &Variant::from(4i64));
            Ok(Variant::from(4i64))
        }
        "fractional_read" => read_at(array, 1),
        "string_index_write" => {
            write(array, "7", &Variant::from(3i64));
            Ok(Variant::from(3i64))
        }
        "string_index_read" => read_name(array, "7"),
        "shrink" => {
            write(array, "length", &Variant::from(8i64));
            Ok(Variant::from(8i64))
        }
        "string_grow_write" => {
            write(array, "12", &Variant::from(5i64));
            Ok(Variant::from(5i64))
        }
        "string_grow_count" => Ok(count(array)),
        "string_grow_hole" => read_at(array, 11),
        "string_grow_read" => read_name(array, "12"),
        "named_write" => {
            write(array, "text", &Variant::from(1i64));
            Ok(Variant::from(1i64))
        }
        "named_read" => read_name(array, "text"),
        "named_typeof" => typeof_name(array, "text"),
        "named_count" => Ok(count(array)),
        "delete_index" => delete_at(array, 1),
        "delete_read" => read_at(array, 1),
        "delete_tail" => read_at(array, 4),
        "delete_count" => Ok(count(array)),
        "delete_past" => delete_at(array, 99),
        "delete_negative" => delete_at(array, -1),
        "delete_negative_count" => Ok(count(array)),
        "delete_too_negative" => delete_at(array, -99),
        "named_delete" => delete_name(array, "text"),
        "named_delete_typeof" => typeof_name(array, "text"),
        "named_delete_again" => delete_name(array, "text"),
        other => panic!("the check has no index replay for {other}"),
    }
}

/// Writes `value` at `index` the way a subscript write does.
fn write_num(array: &ArrayObject, index: i64, value: &Variant) {
    array
        .prop_set_by_num(index, MemberFlags::ENSURE, value)
        .expect("the write is served");
}

/// The same rule through a script: an integer subscript reaches the array's
/// number entry and any other name reaches its name entry, and both grow the
/// array the same way.
///
/// reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1539-1601 — the indirect
/// write sends an integer subscript to `PropSetByNum` and every other subscript
/// to `PropSetByVS`, which the array answers through its member-name rule;
/// reference/krkr2/cpp/core/tjs2/tjsArray.cpp:1602-1609 — `PropSet` sends a
/// name that is a number to the same `PropSetByNum`.
#[test]
fn a_script_subscript_extends_the_array_the_same_way() {
    let core = EngineCore::new();
    core.run(
        "var a = (const) [1, 2];\nvar i = 5;\na[i] = 7;\n",
        "extend_number",
    )
    .expect("the script runs");
    assert_eq!(evaluated(&core, "a.count"), "Integer:6");
    assert_eq!(evaluated(&core, "a[3]"), "void:");
    assert_eq!(evaluated(&core, "typeof (a[3])"), "String:void");
    assert_eq!(evaluated(&core, "a[5]"), "Integer:7");
    assert_eq!(evaluated(&core, "a[99]"), "void:");
    assert_eq!(evaluated(&core, "typeof (a[99])"), "String:undefined");

    core.run(
        "var b = (const) [1, 2];\nb[\"7\"] = 3;\nb[1.5] = 4;\nb[-1] = 8;\nb[100] = 1;\n",
        "extend_name",
    )
    .expect("the script runs");
    assert_eq!(evaluated(&core, "b.count"), "Integer:101");
    assert_eq!(evaluated(&core, "b[1]"), "Integer:4");
    assert_eq!(evaluated(&core, "b[\"7\"]"), "Integer:8");
    assert_eq!(evaluated(&core, "b[50]"), "void:");
    assert_eq!(evaluated(&core, "b[99]"), "void:");
    assert_eq!(evaluated(&core, "b[100]"), "Integer:1");
    assert_eq!(evaluated(&core, "typeof (b[50])"), "String:void");
    assert_eq!(evaluated(&core, "typeof (b[101])"), "String:undefined");
}

/// The `kind:text` one expression answers, the way the record writes an answer.
fn evaluated(core: &EngineCore, expression: &str) -> String {
    let value = core.eval(expression, "probe").expect("the expression runs");
    let (kind, text) = answer(Ok(value));
    format!("{kind}:{text}")
}

/// The class's lookup answers one member per name, and a name is the whole
/// name.
///
/// The table's rule is the whole name, not a prefix of it: the members whose
/// names are prefixes of another member (`load`/`loadStruct`,
/// `save`/`saveStruct`, `assign`/`assignStruct`) must stay apart, and no
/// shorter or longer name may reach a member. The recorded rows exercise every
/// member the table publishes by the name the fixture spells.
#[test]
fn a_member_name_is_the_whole_name() {
    let mut resolved = Vec::new();
    for name in ArrayMember::names() {
        let member = ArrayMember::lookup(&text(name));
        assert!(
            member.is_some(),
            "the published name {name:?} names no member"
        );
        resolved.push(member.expect("the name resolves"));
    }
    // no two published names share a member, so every name maps to its own row
    for (index, member) in resolved.iter().enumerate() {
        assert!(
            !resolved[..index].contains(member),
            "two published names resolve to one member"
        );
    }

    // the pairs whose names are prefixes of one another stay apart
    assert_eq!(ArrayMember::lookup(&text("load")), Some(ArrayMember::Load));
    assert_eq!(
        ArrayMember::lookup(&text("loadStruct")),
        Some(ArrayMember::LoadStruct)
    );
    assert_eq!(ArrayMember::lookup(&text("save")), Some(ArrayMember::Save));
    assert_eq!(
        ArrayMember::lookup(&text("saveStruct")),
        Some(ArrayMember::SaveStruct)
    );
    assert_eq!(
        ArrayMember::lookup(&text("assign")),
        Some(ArrayMember::Assign)
    );
    assert_eq!(
        ArrayMember::lookup(&text("assignStruct")),
        Some(ArrayMember::AssignStruct)
    );
    assert_eq!(
        ArrayMember::lookup(&text("count")),
        Some(ArrayMember::Count)
    );
    assert_eq!(
        ArrayMember::lookup(&text("length")),
        Some(ArrayMember::Length)
    );

    // a prefix, a longer name that shares one, and a name that is not there
    for name in [
        "",
        "coun",
        "counts",
        "pus",
        "pushes",
        "lengt",
        "loadStruc",
        "Array",
    ] {
        assert_eq!(
            ArrayMember::lookup(&text(name)),
            None,
            "{name:?} names no member"
        );
    }
}

// ---------------------------------------------------------------------------
// The comparator a sort is given
// ---------------------------------------------------------------------------

/// The script that gives the engine its comparators, the array the comparator
/// probes sort and the probe function.
///
/// The comparators are the shapes a game writes: a boolean ordering, an
/// ordering that calls another script function, a numeric difference, a sign,
/// and one that raises.
const COMPARATOR_SETUP: &str = r#"function comparatorProbe(value) {
    return (typeof (value)) + ":" + ("" + value);
}
function compareLess(left, right) {
    return left < right;
}
function compareMore(left, right) {
    return left > right;
}
function compareDifference(left, right) {
    return left - right;
}
function compareSign(left, right) {
    return (left < right) ? -1 : 1;
}
function compareNested(left, right) {
    return nestedOrder(left, right);
}
function nestedOrder(left, right) {
    return left < right;
}
function compareRaising(left, right) {
    throw new Exception("the comparator raised");
}
function catchSort() {
    try {
        c.sort(compareRaising);
    } catch (exception) {
        return "caught";
    }
    return "not caught";
}
var c = new Array();
"#;

/// The comparator probes: the id the check names the rule by, and the
/// expression the engine evaluates against its own array `c`.
const COMPARATOR_PROBES: &[(&str, &str)] = &[
    ("comparator_clear", "c.clear()"),
    ("comparator_push", "c.push(3, 1, 2)"),
    // a boolean comparator orders the pair the way it says
    ("comparator_less", "c.sort(compareLess)"),
    ("comparator_less_join", "c.join(\",\")"),
    ("comparator_more", "c.sort(compareMore)"),
    ("comparator_more_join", "c.join(\",\")"),
    // the comparator's own call reaches another script function
    ("comparator_nested", "c.sort(compareNested)"),
    ("comparator_nested_join", "c.join(\",\")"),
    // the stable flag is the second argument, and the comparator keeps its
    // place in the first
    ("comparator_stable", "c.sort(compareMore, true)"),
    ("comparator_stable_join", "c.join(\",\")"),
    // a numeric answer is not a sign: both -1 and 1 are true, so the first
    // element goes first either way
    ("comparator_difference", "c.sort(compareDifference, true)"),
    ("comparator_difference_join", "c.join(\",\")"),
    ("comparator_sign", "c.sort(compareSign, true)"),
    ("comparator_sign_join", "c.join(\",\")"),
    // a comparator that raises stops the sort and leaves the elements as they
    // were
    ("comparator_raises", "c.sort(compareRaising)"),
    ("comparator_raises_state", "c.join(\",\")"),
    ("comparator_raises_stable", "c.sort(compareRaising, true)"),
    ("comparator_raises_stable_state", "c.join(\",\")"),
];

/// The comparator a probe's script names, on the model's side.
#[derive(Clone, Copy)]
enum Comparator {
    /// `left < right`
    Less,
    /// `left > right`
    More,
    /// `left - right`
    Difference,
    /// `(left < right) ? -1 : 1`
    Sign,
    /// `nestedOrder(left, right)`, which answers `left < right`
    Nested,
    /// `throw new Exception(...)`
    Raising,
}

impl Comparator {
    /// The answer the script's comparator gives for one pair, or the raise it
    /// makes.
    fn answer(self, left: &Variant, right: &Variant) -> Result<Variant, ()> {
        let ordering = |value: bool| Ok(Variant::from(if value { 1i64 } else { 0i64 }));
        match self {
            Self::Less | Self::Nested => ordering(before(left, right)),
            Self::More => ordering(before(right, left)),
            Self::Difference => {
                let left = left.to_integer().map_err(|_refused| ())?;
                let right = right.to_integer().map_err(|_refused| ())?;
                let difference = left.checked_sub(right).ok_or(())?;
                Ok(Variant::from(difference))
            }
            // the script answers -1 or 1, and both read as true
            Self::Sign => Ok(Variant::from(if before(left, right) {
                -1i64
            } else {
                1i64
            })),
            Self::Raising => Err(()),
        }
    }
}

/// Whether `left` is below `right`, the way the script's `<` reads the pair.
fn before(left: &Variant, right: &Variant) -> bool {
    left.compare(right) == Ok(Some(std::cmp::Ordering::Less))
}

/// The comparator sort a probe asks for, run the way the call machinery runs
/// it: the array publishes the call and the caller that has the machine runs
/// the comparator.
fn comparator_sort(
    array: &ArrayObject,
    comparator: Comparator,
    stable: Option<Variant>,
) -> Result<Variant, ()> {
    let mut arguments = vec![Variant::Object(Closure::null())];
    if let Some(stable) = stable {
        arguments.push(stable);
    }
    let sort = ComparatorSort::parse(&text("sort"), array, &arguments)
        .expect("the call names a comparator sort");
    let mut call = |_value: &Variant, arguments: &[Variant]| match arguments {
        [left, right] => comparator
            .answer(left, right)
            .map_err(|()| SortFailure::Raised(Unwind::from(ObjectError::CallNotServed))),
        _ => panic!("a sort compares one pair of elements at a time"),
    };
    match sort.sort(array, &mut call) {
        Ok(answer) => Ok(answer),
        Err(_failure) => Err(()),
    }
}

/// One comparator probe's answer on the model's array.
fn run_comparator_probe(array: &ArrayObject, probe: &str) -> Result<Variant, ()> {
    let flag = Some(Variant::from(1i64));
    match probe {
        "comparator_clear" => {
            array.clear().expect("the elements clear");
            Ok(Variant::Void)
        }
        "comparator_push" => {
            let length = array
                .push(&[
                    Variant::from(3i64),
                    Variant::from(1i64),
                    Variant::from(2i64),
                ])
                .expect("the values are appended");
            Ok(Variant::from(
                i64::try_from(length).expect("the length fits a 64-bit integer"),
            ))
        }
        "comparator_less" => comparator_sort(array, Comparator::Less, None),
        "comparator_more" => comparator_sort(array, Comparator::More, None),
        "comparator_nested" => comparator_sort(array, Comparator::Nested, None),
        "comparator_stable" => comparator_sort(array, Comparator::More, flag),
        "comparator_difference" => comparator_sort(array, Comparator::Difference, flag),
        "comparator_sign" => comparator_sort(array, Comparator::Sign, flag),
        "comparator_raises" => comparator_sort(array, Comparator::Raising, None),
        "comparator_raises_stable" => comparator_sort(array, Comparator::Raising, flag),
        "comparator_less_join"
        | "comparator_more_join"
        | "comparator_nested_join"
        | "comparator_stable_join"
        | "comparator_difference_join"
        | "comparator_sign_join"
        | "comparator_raises_state"
        | "comparator_raises_stable_state" => Ok(joined(array, ",")),
        other => panic!("the check has no replay for the comparator probe: {other}"),
    }
}

/// The kind and the text the engine answers for one comparator probe.
fn engine_comparator_answer(
    engine: &Tjs2Engine,
    expression: &str,
    probe: &str,
) -> (String, String) {
    let call = format!("comparatorProbe({expression})");
    match engine.eval(&call, "array_members") {
        Ok(TjsValue::String(answer)) => split_engine_answer(&answer, probe),
        Ok(other) => panic!("probe {probe}: the engine answered {other:?}"),
        Err(_raised) => (String::from("!raise"), String::new()),
    }
}

/// The kind and the text the Rust executor answers for one comparator probe.
fn executor_comparator_answer(
    core: &EngineCore,
    expression: &str,
    probe: &str,
) -> (String, String) {
    let call = format!("comparatorProbe({expression})");
    match core.eval(&call, "array_members") {
        Ok(Variant::String(answer)) => split_engine_answer(&answer.to_string(), probe),
        Ok(other) => panic!("probe {probe}: the executor answered {other:?}"),
        Err(_raised) => (String::from("!raise"), String::new()),
    }
}

/// A sort's comparator is called through the machine of the call, and its
/// answer is read as a boolean.
///
/// reference/krkr2/cpp/core/tjs2/tjsArray.cpp:618-642 — `sort` takes a
/// comparator when the first argument is an object and a letter otherwise;
/// reference/krkr2/cpp/core/tjs2/tjsArray.cpp:644-647 — the stable flag is the
/// second argument, read as a boolean; reference/krkr2/cpp/core/tjs2/tjsArray.cpp:705-713
/// — a comparator keeps its place in front of either sort;
/// reference/krkr2/cpp/core/tjs2/tjsArray.cpp:193-216 — the comparison calls
/// the closure with the two elements, re-throws the failure of that call
/// (`:212-213`), and answers `result.operator bool()` (`:215`), so an answer of
/// `-1` and one of `1` are both true; reference/krkr2/cpp/core/tjs2/tjsVariant.h:911-929
/// — a value reads as a boolean.
#[test]
fn the_sort_comparator_is_the_engines_on_a_live_script_and_on_the_model() {
    let _lock = vm_lock();
    let engine = Tjs2Engine::new().expect("the engine starts");
    engine
        .exec_script_discard_cpp(COMPARATOR_SETUP, "array_members")
        .expect("the setup runs");
    let array = ArrayObject::new();
    for &(probe, expression) in COMPARATOR_PROBES {
        let recorded = engine_comparator_answer(&engine, expression, probe);
        let replayed = answer(run_comparator_probe(&array, probe));
        assert_eq!(recorded, replayed, "probe {probe}: `{expression}`");
    }
    // the raise a comparator makes is the script's own, so a handler around the
    // sort catches it and the code after the sort runs
    assert_eq!(
        engine_comparator_answer(&engine, "catchSort()", "comparator_raises_caught"),
        (String::from("String"), String::from("caught"))
    );
}

/// The same comparators through the Rust executor: the interpreter is the
/// engine's caller, so it runs the comparator on the call's own machine.
#[test]
fn a_script_sort_calls_its_comparator_through_the_interpreter() {
    let core = EngineCore::new();
    core.run(COMPARATOR_SETUP, "array_members")
        .expect("the setup runs");
    let array = ArrayObject::new();
    for &(probe, expression) in COMPARATOR_PROBES {
        let executed = executor_comparator_answer(&core, expression, probe);
        let replayed = answer(run_comparator_probe(&array, probe));
        assert_eq!(executed, replayed, "probe {probe}: `{expression}`");
    }
    // the raise the comparator makes is the script's own, so a handler around
    // the sort catches it and the code after the sort runs
    assert_eq!(evaluated(&core, "catchSort()"), "String:caught");
}

// reference/krkr2/cpp/core/tjs2/tjsNative.cpp:340-375 — a native class copies
// its non-static members onto each instance at construction.
// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1537-1552 — DeleteMember removes
// the instance's own member rather than hiding the class table.
// reference/krkr2/cpp/core/tjs2/tjsArray.cpp:1652-1684 — an index delete shifts
// the sequence, while a named delete delegates to the custom object.
#[test]
fn deleting_an_array_class_member_removes_the_instance_copy() {
    let core = EngineCore::new();
    let answer = match core.run(
        r#"
var a = new Array();
a[0] = "x";
delete a.length;
var length_type = typeof a.length;
var b = new Array();
delete b.push;
var push_type = typeof b.push;
var c = new Array();
delete c.length;
c.length = 5;
var write_after = typeof c.length + ":" + c.length + ":" + c.count;
var d = new Array();
d[0] = "y";
delete d.count;
var count_type = typeof d.count + ":" + typeof d.length;
return length_type + "|" + push_type + "|" + write_after + "|" + count_type;
"#,
        "array_delete_class_member",
    ) {
        Ok(Variant::String(text)) => text.to_string(),
        Ok(other) => panic!("the script answered {other:?}"),
        Err(error) => panic!("the script did not run: {error}"),
    };
    assert_eq!(answer, "undefined|undefined|Integer:5:0|undefined:Integer");
}

// reference/krkr2/cpp/core/tjs2/tjsNative.cpp:340-375 — a deleted class member
// is absent from the instance, and a write after deletion creates an ordinary
// own member.
// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1537-1552 — DeleteMember removes
// the member from the instance's map.
#[test]
fn a_deleted_array_member_call_is_absent_and_an_own_write_shadows() {
    let core = EngineCore::new();
    let answer = match core.run(
        r#"
var a = new Array();
a.push(1);
delete a.push;
var call = "";
try { a.push(2); call = "served"; } catch (e) { call = e.message; }
var b = new Array();
delete b.push;
b.push = 7;
var own = typeof b.push + ":" + b.push;
var c = new Array();
c.push = 3;
delete c.push;
var removed = typeof c.push;
return call + "|" + own + "|" + removed;
"#,
        "array_deleted_member_call",
    ) {
        Ok(Variant::String(text)) => text.to_string(),
        Ok(other) => panic!("the script answered {other:?}"),
        Err(error) => panic!("the script did not run: {error}"),
    };
    assert_eq!(answer, "Member \"push\" does not exist|Integer:7|undefined");
}

// reference/krkr2/cpp/core/tjs2/tjsArray.h:221-225 — tTJSArrayObject::EnumMembers
// answers TJS_E_NOTIMPL, so a member walk visits no member;
// reference/tjs-vm/tjs2/tjsArray.h:221-225 has the same override in the
// compiled oracle.
#[test]
fn an_array_instance_enumerates_no_members() {
    let array = ArrayObject::new();
    array
        .push(&[Variant::from(1i64), Variant::from(2i64)])
        .expect("the elements are appended");
    array
        .prop_set(
            &text("note"),
            MemberFlags::ENSURE,
            &Variant::from(3i64),
            None,
        )
        .expect("the named member is written");
    array
        .delete_member(&text("push"), MemberFlags::NONE, None)
        .expect("deleting the class member succeeds");
    let mut names = Vec::new();
    array
        .enum_members(MemberFlags::ENUM_NO_VALUE, &mut |name, _, _| {
            names.push(name.to_string());
            true
        })
        .expect("the array answers the walk without visiting a member");
    assert!(names.is_empty(), "the walk visited {names:?}");
}

// reference/krkr2/cpp/core/tjs2/tjsArray.cpp:650-660 — the default sort runs
// std::sort on the live item buffer; a comparison that converts an element and
// throws leaves the partial permutation it had reached.
// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1971-1983 — an object has no
// numeric conversion, so comparing it raises.
#[test]
fn a_default_sort_that_fails_conversion_keeps_the_partial_permutation() {
    let _lock = vm_lock();
    let script = r#"
var a = [3, 2, 2, 1, "a"];
a.push(new Dictionary());
try { a.sort(); } catch (exception) {}
var text = "";
for (var i = 0; i < a.count; i = i + 1) {
    if (typeof a[i] != "Object") {
        text = text + "," + ("" + a[i]);
    }
}
return a.count + ":" + text;
"#;
    let engine = Tjs2Engine::new().expect("the engine starts");
    let compiled = match engine.exec_script_cpp(script, "array_sort_partial") {
        Ok(TjsValue::String(text)) => text,
        Ok(other) => panic!("the compiled engine answered {other:?}"),
        Err(error) => panic!("the compiled engine raised: {error}"),
    };
    let core = EngineCore::new();
    let executed = match core.run(script, "array_sort_partial") {
        Ok(Variant::String(text)) => text.to_string(),
        Ok(other) => panic!("the Rust executor answered {other:?}"),
        Err(error) => panic!("the Rust executor raised: {error}"),
    };
    assert_eq!(executed, compiled);
    assert_ne!(
        executed, "6:,3,2,2,1,a",
        "the failed sort did not leave the original order"
    );
}

// reference/krkr2/cpp/core/tjs2/tjsArray.cpp:650-660 — the default stable sort
// runs std::stable_sort on the live item buffer; a comparison that converts an
// element and throws leaves the partial permutation it had reached.
// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1971-1983 — an object has no
// numeric conversion, so comparing it raises.
#[test]
fn a_stable_sort_that_fails_conversion_keeps_the_partial_permutation() {
    let _lock = vm_lock();
    let script = r#"
var a = [];
for (var i = 16; i >= 0; i = i - 1) { a.push(i); }
a[16] = new Dictionary();
try { a.sort("+", true); } catch (exception) {}
var text = "";
for (var i = 0; i < a.count; i = i + 1) {
    if (typeof a[i] == "Object") {
        text = text + ",OBJ";
    } else {
        text = text + "," + ("" + a[i]);
    }
}
return a.count + ":" + text;
"#;
    let engine = Tjs2Engine::new().expect("the engine starts");
    let compiled = match engine.exec_script_cpp(script, "array_stable_sort_partial") {
        Ok(TjsValue::String(text)) => text,
        Ok(other) => panic!("the compiled engine answered {other:?}"),
        Err(error) => panic!("the compiled engine raised: {error}"),
    };
    let core = EngineCore::new();
    let executed = match core.run(script, "array_stable_sort_partial") {
        Ok(Variant::String(text)) => text.to_string(),
        Ok(other) => panic!("the Rust executor answered {other:?}"),
        Err(error) => panic!("the Rust executor raised: {error}"),
    };
    assert_eq!(executed, compiled);
    assert_ne!(
        executed, "17:,16,15,14,13,12,11,10,9,8,7,6,5,4,3,2,1,OBJ",
        "the failed stable sort did not leave the original order"
    );
}

// reference/krkr2/cpp/core/tjs2/tjsArray.cpp:731-749 — assign clears the
// receiver before it converts param[0] to an object closure.
// reference/krkr2/cpp/core/tjs2/tjsArray.cpp:752-772 — assignStruct clears the
// receiver before the same conversion.
#[test]
fn assign_and_assign_struct_clear_before_the_source_is_converted() {
    let values = [Variant::from(1i64), Variant::from(2i64)];
    let cases = [
        (
            Variant::from(5i64),
            "Cannot convert the variable type ((int)5 to Object)",
        ),
        (
            Variant::from("abc"),
            "Cannot convert the variable type ((string)\"abc\" to Object)",
        ),
        (
            Variant::Void,
            "Cannot convert the variable type (() to Object)",
        ),
        (
            Variant::Octet(Octet::from_slice(&[1])),
            "Cannot convert the variable type ((octet)<% 01 %> to Object)",
        ),
        (
            Variant::Object(Closure::null()),
            "Accessing to nullptr object",
        ),
    ];
    for member in ["assign", "assignStruct"] {
        for (source, message) in &cases {
            let array = ArrayObject::new();
            array.push(&values).expect("the elements are appended");
            let error = array
                .func_call(&text(member), Some(std::slice::from_ref(source)), None)
                .expect_err("the source is refused");
            assert_eq!(
                error,
                ObjectError::Engine(text(message)),
                "member {member}, source {source:?}"
            );
            assert_eq!(array.len(), 0, "member {member} leaves the array empty");
        }
    }
}

// reference/krkr2/cpp/core/tjs2/tjsArray.cpp:1000 — the count setter casts
// the integer to tjs_uint before it resizes the elements.
// reference/krkr2/cpp/core/tjs2/tjsArray.cpp:1020 — the length setter casts
// the same way.
// reference/krkr2/cpp/core/tjs2/tjsTypes.h:52 — tjs_uint is a 32-bit
// unsigned integer, so the cast keeps the low 32 bits of the value.
#[test]
fn a_length_or_count_write_keeps_the_low_32_bits() {
    let _lock = vm_lock();
    let script = r#"
var a = [1, 2, 3];
var text = "";
a.length = 4294967297;
text = text + a.length;
a.length = 9007199254740993;
text = text + "," + a.length;
a.length = -4294967295;
text = text + "," + a.length;
a.length = 0;
text = text + "," + a.count;
var b = [1, 2, 3];
b.count = 4294967296;
text = text + "," + b.count;
return text;
"#;
    let engine = Tjs2Engine::new().expect("the engine starts");
    let compiled = match engine.exec_script_cpp(script, "array_length_wrap") {
        Ok(TjsValue::String(text)) => text,
        Ok(other) => panic!("the compiled engine answered {other:?}"),
        Err(error) => panic!("the compiled engine raised: {error}"),
    };
    let core = EngineCore::new();
    let executed = match core.run(script, "array_length_wrap") {
        Ok(Variant::String(text)) => text.to_string(),
        Ok(other) => panic!("the Rust executor answered {other:?}"),
        Err(error) => panic!("the Rust executor raised: {error}"),
    };
    assert_eq!(compiled, "1,1,1,0,0");
    assert_eq!(executed, compiled);
}

// reference/krkr2/cpp/core/tjs2/tjsDictionary.cpp:344-369 — assign reads an
// array source's items in name/value pairs and converts the name with
// AsStringNoAddRef before it checks whether a value follows, so the unpaired
// last item still converts and can raise.
#[test]
fn a_dictionary_assign_from_an_odd_array_converts_the_last_name() {
    let _lock = vm_lock();
    let script = r#"
var source = [1];
var target = new Dictionary();
var text = "";
try {
    (Dictionary.assign incontextof target)(source);
    text = "ok";
} catch (exception) {
    text = exception.message;
}
return text;
"#;
    let engine = Tjs2Engine::new().expect("the engine starts");
    let compiled = match engine.exec_script_cpp(script, "dictionary_assign_odd_array") {
        Ok(TjsValue::String(text)) => text,
        Ok(other) => panic!("the compiled engine answered {other:?}"),
        Err(error) => panic!("the compiled engine raised: {error}"),
    };
    let core = EngineCore::new();
    let executed = match core.run(script, "dictionary_assign_odd_array") {
        Ok(Variant::String(text)) => text.to_string(),
        Ok(other) => panic!("the Rust executor answered {other:?}"),
        Err(error) => panic!("the Rust executor raised: {error}"),
    };
    assert_eq!(executed, compiled);
    assert_eq!(
        executed,
        "Cannot convert the variable type ((int)1 to string)"
    );
}

// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1537-1552 — deleting a member
// removes the instance's own copy.
// reference/krkr2/cpp/core/tjs2/tjsNative.cpp:340-375 — a native class copies
// its non-static members onto each instance at construction.
// reference/krkr2/cpp/core/tjs2/tjsArray.cpp:596-718 — sort operates on the
// array's own item buffer rather than reading its `count` member.
#[test]
fn a_comparator_sort_still_runs_after_count_is_deleted() {
    let _lock = vm_lock();
    let script = r#"
var a = new Array();
a[0] = "y";
a[1] = "x";
delete a.count;
var type = typeof a.count;
a.sort(function (left, right) { return left > right; });
return type + ":" + a.join(",");
"#;
    let engine = Tjs2Engine::new().expect("the engine starts");
    let compiled = match engine.exec_script_cpp(script, "array_sort_deleted_count") {
        Ok(TjsValue::String(text)) => text,
        Ok(other) => panic!("the compiled engine answered {other:?}"),
        Err(error) => panic!("the compiled engine raised: {error}"),
    };
    let core = EngineCore::new();
    let executed = match core.run(script, "array_sort_deleted_count") {
        Ok(Variant::String(text)) => text.to_string(),
        Ok(other) => panic!("the Rust executor answered {other:?}"),
        Err(error) => panic!("the Rust executor raised: {error}"),
    };
    assert_eq!(executed, compiled);
    assert_eq!(executed, "undefined:y,x");
}

// reference/krkr2/cpp/core/tjs2/tjsArray.cpp:784-799 — erase reads its position
// through tjs_int.
// reference/krkr2/cpp/core/tjs2/tjsArray.cpp:829-845 — insert reads its
// position through tjs_int.
// reference/krkr2/cpp/core/tjs2/tjsArray.cpp:934-971 — find reads its start
// through tjs_int.
// reference/krkr2/cpp/core/tjs2/tjsVariant.h:933-935 — the conversion casts
// AsInteger() to tjs_int.
// reference/krkr2/cpp/core/tjs2/tjsTypes.h:51 — tjs_int is a 32-bit signed
// integer, so the cast keeps the low 32 bits.
#[test]
fn array_position_arguments_keep_the_low_32_bits() {
    let _lock = vm_lock();
    let script = r#"
var a = [3, 1, 2, "a", 2];
a.erase(9007199254740993);
var b = [1, 2];
b.insert(4294967297, 9);
var c = [1, 2, 3];
var d = [1, 2, 3];
var e = [1, 2, 3];
return a.count + ":" + a.join(",") + "|" + b.join(",") + "|"
    + c.find(2, 4294967297) + "|" + d.find(2, -4294967295)
    + "|" + e.find(2, 9007199254740993);
"#;
    let engine = Tjs2Engine::new().expect("the engine starts");
    let compiled = match engine.exec_script_cpp(script, "array_argument_width") {
        Ok(TjsValue::String(text)) => text,
        Ok(other) => panic!("the compiled engine answered {other:?}"),
        Err(error) => panic!("the compiled engine raised: {error}"),
    };
    let core = EngineCore::new();
    let executed = match core.run(script, "array_argument_width") {
        Ok(Variant::String(text)) => text.to_string(),
        Ok(other) => panic!("the Rust executor answered {other:?}"),
        Err(error) => panic!("the Rust executor raised: {error}"),
    };
    assert_eq!(executed, compiled);
    assert_eq!(executed, "4:3,2,a,2|1,9,2|1|1|1");
}

// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1170-1193 — a member holding the
// null object is not callable, so a call answers TJS_E_INVALIDTYPE.
// reference/krkr2/cpp/core/tjs2/tjsError.h:269-270 — TJS_E_INVALIDTYPE is the
// text "Not a function or invalid method/property type".
#[test]
fn a_null_class_member_call_is_not_callable() {
    let _lock = vm_lock();
    let script = r#"
class C {
    function bump(x) { return x; }
}
C.bump = null;
var text = "";
try {
    C.bump(1);
    text = "served";
} catch (exception) {
    text = exception.message;
}
return text;
"#;
    let engine = Tjs2Engine::new().expect("the engine starts");
    let compiled = match engine.exec_script_cpp(script, "class_member_null_call") {
        Ok(TjsValue::String(text)) => text,
        Ok(other) => panic!("the compiled engine answered {other:?}"),
        Err(error) => panic!("the compiled engine raised: {error}"),
    };
    let core = EngineCore::new();
    let executed = match core.run(script, "class_member_null_call") {
        Ok(Variant::String(text)) => text.to_string(),
        Ok(other) => panic!("the Rust executor answered {other:?}"),
        Err(error) => panic!("the Rust executor raised: {error}"),
    };
    assert_eq!(executed, compiled);
    assert_eq!(executed, "Not a function or invalid method/property type");
}

// reference/krkr2/cpp/core/tjs2/tjsArray.cpp:1396-1406 — invalidating an array
// clears its items.
// reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1940-1955 — a class method called
// with a receiver reaches the receiver's native instance without checking its
// validity, so push appends to the invalidated array's item buffer.
// reference/krkr2/cpp/core/tjs2/tjsArray.cpp:1063-1087 — Array.assign copies
// the source array's item buffer directly.
// reference/krkr2/cpp/core/tjs2/tjsDictionary.cpp:344-369 — Dictionary.assign
// reads an array source's item buffer directly and converts each name to text.
#[test]
fn assign_reads_an_invalidated_arrays_own_items() {
    let _lock = vm_lock();
    let script = r#"
var source = new Array();
invalidate source;
(Array.push incontextof source)(7);
var copy = [1, 2];
copy.assign(source);
var dictionary = new Dictionary();
var message = "";
try {
    (Dictionary.assign incontextof dictionary)(source);
    message = "ok";
} catch (exception) {
    message = exception.message;
}
return copy.count + ":" + copy.join(",") + "|" + message;
"#;
    let engine = Tjs2Engine::new().expect("the engine starts");
    let compiled = match engine.exec_script_cpp(script, "assign_invalidated_array_items") {
        Ok(TjsValue::String(text)) => text,
        Ok(other) => panic!("the compiled engine answered {other:?}"),
        Err(error) => panic!("the compiled engine raised: {error}"),
    };
    let core = EngineCore::new();
    let executed = match core.run(script, "assign_invalidated_array_items") {
        Ok(Variant::String(text)) => text.to_string(),
        Ok(other) => panic!("the Rust executor answered {other:?}"),
        Err(error) => panic!("the Rust executor raised: {error}"),
    };
    assert_eq!(executed, compiled);
    assert_eq!(
        executed,
        "1:7|Cannot convert the variable type ((int)7 to string)"
    );
}
