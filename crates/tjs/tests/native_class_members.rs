//! Members a plugin adds to a class that is already registered.
//!
//! A class object resolves its members from the registry's table; adding a
//! member after registration must reach both the class object and an instance
//! without rebuilding either one.

use std::rc::Rc;

use tjs::Tjs2Engine;
use tjs::native_seam;
use tjs::vm::runtime::bridge::{SharedGlobals, global_members};
use tjs::vm::runtime::engine::{ScriptOptions, eval_with_members_options};
use tjs::vm::runtime::natives::registry;
use tjs::vm::runtime::object::MemberFlags;
use tjs::vm::runtime::variant::Variant;

/// Runs one expression through the same global the class registry serves.
fn answer(engine: &Rc<Tjs2Engine>, globals: &SharedGlobals, expression: &str) -> String {
    match eval_with_members_options(
        Rc::new(engine.share()),
        expression,
        "native_class_members",
        Rc::clone(globals),
        ScriptOptions::default(),
    ) {
        Ok(value) => value
            .to_string()
            .expect("the answer has a text")
            .to_string(),
        Err(error) => panic!("{expression}: {error:?}"),
    }
}

/// The member names a class object enumerates.
fn class_members(engine: &Rc<Tjs2Engine>, globals: &SharedGlobals, name: &str) -> Vec<String> {
    let value = eval_with_members_options(
        Rc::new(engine.share()),
        name,
        "native_class_members",
        Rc::clone(globals),
        ScriptOptions::default(),
    )
    .expect("read the class object");
    let Variant::Object(closure) = value else {
        panic!("{name} is not an object");
    };
    let object = closure.object().expect("the class object is present");
    let mut names = Vec::new();
    object
        .enum_members(MemberFlags::ENUM_NO_VALUE, &mut |member, _, _| {
            names.push(member.to_string());
            true
        })
        .expect("enumerate the class object");
    names
}

#[test]
fn a_member_added_after_registration_is_published_and_callable() {
    let engine = Rc::new(Tjs2Engine::new().expect("the engine starts"));
    let globals = global_members();
    answer(&engine, &globals, "0");

    // reference/krkr2/cpp/plugins/saveStruct.cpp:310-313 — `ArrayAdd` attaches
    // its members to the existing `Array` class without `TJS_STATICMEMBER`.
    // reference/krkr2/cpp/core/plugin/ncbind.hpp:2031-2032 — a non-static member
    // is written on the class object.
    // reference/krkr2/cpp/core/tjs2/tjsNative.cpp:346-362 — instance creation
    // copies every non-static class member onto the instance.
    registry::add_member(
        &globals,
        "Array",
        "addedByPlugin",
        native_seam::hidden_member(|_class, _arguments, _objthis| Ok(Variant::Integer(7))),
    )
    .expect("add the member to the registered class");

    assert!(
        class_members(&engine, &globals, "Array")
            .iter()
            .any(|name| name == "addedByPlugin")
    );
    assert_eq!(
        answer(&engine, &globals, "(new Array()).addedByPlugin()"),
        "7"
    );
}
