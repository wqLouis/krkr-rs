//! Fixture: a deliberately wrong member table with a renamed member.
//!
//! The self-test compares this against the expected member set and must report
//! both the dropped `literal` and the invented `surprise`.

use tjs::native_seam::{self, MemberFn, NativeClass};

fn wrong_class() -> NativeClass {
    let table: Vec<(&'static str, MemberFn)> = vec![
        ("surprise", native_seam::instance(move |_: &mut u8, _, _| Ok(0))),
        ("constValue", native_seam::value(|_| 0)),
    ];
    NativeClass::new("SeamWrong", (), table, None)
}
