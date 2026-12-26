//! Dispatch forwarding through the native seam wrappers.
//!
//! A native instance is a Rust object behind a `CustomObject` member store.
//! Its dispatch surface must forward the store's stateful entries — fallback,
//! member definition, through-writes, call generation, missing handler and
//! deferred deliveries — instead of taking the base trait's no-op defaults.
//! The same forwarding has to stay true for the wrappers around an instance
//! (`Window`, `MenuItem`).

mod common;

use std::cell::Cell;
use std::rc::Rc;

use common::{Env, vm_lock};
use tjs::Variant;
use tjs::native_seam::{NativeClass, NativeInstance};
use tjs::vm::runtime::cache::MemberSite;
use tjs::vm::runtime::object::{CustomObject, Dispatch, MemberFlags, ObjectError};
use tjs::vm::runtime::string::TjsString;

fn name(text: &str) -> TjsString {
    TjsString::from(text)
}

fn integer(result: Result<Variant, ObjectError>) -> i64 {
    match result {
        Ok(Variant::Integer(value)) => value,
        other => panic!("expected an integer, got {other:?}"),
    }
}

/// A fallback member store that counts the reads and writes it receives.
struct CountingFallback {
    reads: Cell<usize>,
    writes: Cell<usize>,
    value: Cell<i64>,
}

impl Dispatch for CountingFallback {
    fn prop_get(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        if name.eq_str("field") {
            self.reads.set(self.reads.get() + 1);
            Ok(Variant::Integer(self.value.get()))
        } else if flags.contains(MemberFlags::MUST_EXIST) {
            Err(ObjectError::MemberMustExist)
        } else {
            Err(ObjectError::MemberNotFound)
        }
    }

    fn prop_set(
        &self,
        name: &TjsString,
        _flags: MemberFlags,
        value: &Variant,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        if !name.eq_str("field") {
            return Err(ObjectError::MemberNotFound);
        }
        self.writes.set(self.writes.get() + 1);
        if let Variant::Integer(value) = value {
            self.value.set(*value);
        }
        Ok(())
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
        Ok(())
    }

    fn is_instance_of(
        &self,
        class: &TjsString,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<bool, ObjectError> {
        Ok(class.eq_str("Object"))
    }

    fn class_names(&self) -> Vec<TjsString> {
        Vec::new()
    }

    fn add_class_name(&self, _name: &TjsString) -> Result<(), ObjectError> {
        Err(ObjectError::CallNotServed)
    }

    fn is_valid(&self) -> bool {
        true
    }

    fn invalidate(&self) -> bool {
        false
    }
}

/// `Scripts.setCallMissing` reaches the native `Window` and `MenuItem`
/// objects, and their absent reads run the handler.
///
/// Reference: `Scripts.setCallMissing` sets the object's
/// `TJS_CII_SET_MISSING` info to the `missing` member
/// (`reference/krkr2/cpp/core/base/ScriptMgnIntf.cpp:1474-1496`);
/// `tTJSCustomObject::PropGet` invokes that handler for an absent member
/// when the flag is set
/// (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1295-1304`,
/// `:2001-2006`).
#[test]
fn set_call_missing_reaches_window_and_menu_item() {
    let _lock = vm_lock();
    let env = Env::new();
    env.run_rust(
        "var win = new Window(); \
         var winHits = 0; \
         win.missing = function(getorset, member, value) { winHits = winHits + 1; return true; }; \
         Scripts.setCallMissing(win); \
         var winValue = win.absentRead; \
         var item = new MenuItem(null, 'probe'); \
         var itemHits = 0; \
         item.missing = function(getorset, member, value) { itemHits = itemHits + 1; return true; }; \
         Scripts.setCallMissing(item); \
         var itemValue = item.absentRead;",
    );
    // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1295-1304
    assert_eq!(
        env.eval_rust_int("winHits"),
        1,
        "the window's missing handler runs for an absent read"
    );
    assert_eq!(
        env.eval_rust_int("itemHits"),
        1,
        "the menu item's missing handler runs for an absent read"
    );
}

/// A named call to an absent member runs the missing handler once and lets
/// its thrown value reach the caller's `catch`.
///
/// Reference: `tTJSCustomObject::FuncCall` looks the member up once and, when
/// it is absent, calls `CallGetMissing` once before invoking the missing
/// value (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1200-1241`);
/// `CallGetMissing` lets a throw from the handler escape unchanged
/// (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:413-451`).
#[test]
fn a_missing_handler_runs_once_for_a_named_call() {
    let _lock = vm_lock();
    let env = Env::new();
    env.run_rust(
        "var win = new Window(); \
         var calls = 0; \
         var caught = 0; \
         win.missing = function(getorset, member, value) { \
             calls = calls + 1; \
             throw %[ marker: 'MissingMarker', member: member ]; \
         }; \
         Scripts.setCallMissing(win); \
         try { \
             win.absentCall(); \
         } catch (error) { \
             if (error.marker == 'MissingMarker' && error.member == 'absentCall') { \
                 caught = 1; \
             } \
         }",
    );
    // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1200-1241
    assert_eq!(
        env.eval_rust_int("calls"),
        1,
        "a named call probes the missing member once, not once per lookup stage"
    );
    assert_eq!(
        env.eval_rust_int("caught"),
        1,
        "the handler's thrown value reaches the caller"
    );
}

/// A native instance forwards fallback members, defines its own members
/// without writing through the fallback, and disables call caching while a
/// fallback is present.
///
/// Reference: a native base's member is read when the instance does not hold
/// the name (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1276-1311`,
/// `:1352-1414`); a class body's member is defined on the instance itself
/// with `TJS_MEMBERENSURE | TJS_IGNOREPROP`, shadowing the base
/// (`reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2717-2748`).
#[test]
fn a_native_instance_forwards_fallback_and_definition() {
    let class = NativeClass::new("ProbeNative", Rc::new(()), Vec::new(), None);
    let fallback: Rc<dyn Dispatch> = Rc::new(CustomObject::new(Vec::new()));
    fallback
        .prop_set(
            &name("nativeMember"),
            MemberFlags::ENSURE,
            &Variant::Integer(1),
            None,
        )
        .expect("the fallback member is stored");
    let instance: Rc<dyn Dispatch> = NativeInstance::new(&class, "ProbeNative", ());
    instance.set_fallback(Some(Rc::clone(&fallback)));

    // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1276-1311
    assert!(instance.fallback().is_some(), "the fallback is installed");
    assert_eq!(
        integer(instance.prop_get(&name("nativeMember"), MemberFlags::NONE, None)),
        1,
        "a member the instance does not hold is read from the fallback"
    );
    assert_eq!(
        instance.call_generation(),
        None,
        "a live fallback disables the cached call generation"
    );

    // reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:2717-2748
    instance
        .define_member(&name("nativeMember"), &Variant::Integer(2), None)
        .expect("the class body defines its member on the instance");
    assert_eq!(
        integer(instance.prop_get(&name("nativeMember"), MemberFlags::NONE, None)),
        2,
        "the instance's own definition shadows the fallback"
    );
    assert_eq!(
        integer(fallback.prop_get(&name("nativeMember"), MemberFlags::NONE, None)),
        1,
        "the definition does not write through the fallback"
    );

    instance.set_fallback(None);
    assert!(instance.fallback().is_none(), "the fallback is cleared");
    assert!(
        instance.call_generation().is_some(),
        "the call generation returns when the fallback is cleared"
    );
}

/// Through-writes on a native instance use the fallback's one member lookup,
/// with and without a member site.
///
/// Reference: `tTJSCustomObject::PropSet` finds the member once and then
/// writes through the one entry it found
/// (`reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1352-1414`).
#[test]
fn a_native_instance_forwards_through_writes() {
    let class = NativeClass::new("ProbeNative", Rc::new(()), Vec::new(), None);
    let fallback = Rc::new(CountingFallback {
        reads: Cell::new(0),
        writes: Cell::new(0),
        value: Cell::new(1),
    });
    let fallback_dispatch: Rc<dyn Dispatch> = Rc::clone(&fallback) as Rc<dyn Dispatch>;
    let instance: Rc<dyn Dispatch> = NativeInstance::new(&class, "ProbeNative", ());
    instance.set_fallback(Some(fallback_dispatch));

    // reference/krkr2/cpp/core/tjs2/tjsObject.cpp:1352-1414
    assert!(
        instance
            .prop_set_through(
                &name("field"),
                MemberFlags::NONE,
                &Variant::Integer(5),
                None
            )
            .expect("the through write is served")
            .is_none()
    );
    assert_eq!(
        fallback.reads.get(),
        1,
        "prop_set_through probes the fallback member once"
    );
    assert_eq!(fallback.writes.get(), 1, "the write lands once");
    assert_eq!(fallback.value.get(), 5);

    fallback.reads.set(0);
    fallback.writes.set(0);
    let site = MemberSite::default();
    assert!(
        instance
            .prop_set_through_with(
                Some(&site),
                &name("field"),
                MemberFlags::NONE,
                &Variant::Integer(6),
                None,
            )
            .expect("the site through write is served")
            .is_none()
    );
    assert_eq!(
        fallback.reads.get(),
        1,
        "prop_set_through_with probes the fallback member once"
    );
    assert_eq!(fallback.writes.get(), 1, "the site write lands once");
    assert_eq!(fallback.value.get(), 6);
}
