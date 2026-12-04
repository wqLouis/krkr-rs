//! Fixture: a deliberately unreadable member table.
//!
//! `future_kind` is not a `MemberFn` constructor. The self-test must fail when
//! it sees this class instead of reporting the class with no members.

use tjs::native_seam::{self, MemberFn, NativeClass};

fn bad_class() -> NativeClass {
    let table: Vec<(&'static str, MemberFn)> = vec![
        ("literal", native_seam::instance(move |_: &mut u8, _, _| Ok(0))),
        ("future", native_seam::future_kind()),
    ];
    NativeClass::new("SeamBad", (), table, None)
}
