//! The member map's growth is the rebuild an explicit rehash request asked for.
//!
//! The reference's periodic rehash only bumped a rebuild magic; each object
//! rebuilt its member table on its next property access
//! (`reference/cpp/core/tjs2/tjsObject.cpp:1280-1282`). The map here grows
//! when an insertion fills it and re-files every member
//! (`reference/cpp/core/tjs2/tjsObject.cpp:493-560`).

use tjs::vm::runtime::member::MemberMap;
use tjs::vm::runtime::string::TjsString;

/// Growth re-files every member, so a map that outgrew its first bucket array
/// still finds and enumerates all of them
/// (`reference/cpp/core/tjs2/tjsObject.cpp:493-560`).
#[test]
fn growth_rebuilds_the_member_map() {
    const COUNT: usize = 100_000;
    let mut members = MemberMap::new();
    for index in 0..COUNT {
        let name = TjsString::from(format!("k{index}"));
        assert!(members.insert(name, index).is_none());
    }
    assert_eq!(members.len(), COUNT);

    for index in 0..COUNT {
        let name = TjsString::from(format!("k{index}"));
        assert_eq!(members.get(&name), Some(&index), "member {index} is lost");
    }
    assert_eq!(members.iter().count(), COUNT);
}
