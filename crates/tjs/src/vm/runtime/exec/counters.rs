//! Execution counts per decoded instruction tag: a development instrument for
//! choosing optimisation targets, not part of the script surface.
//!
//! The counters are compiled only with the `op-count` feature, so a production
//! build has no counter code on the interpreter's path. While the feature is
//! enabled and counting is on, the dispatch site adds one to the counter of the
//! tag it is about to run. The counts say how often an instruction runs, not
//! what it costs: a cheap instruction and an expensive one both add one.
//!
//! The counters are indexed by the tag itself, which is what the decoder writes
//! and the run loop reads, so a tag's count is its count whatever the arm that
//! runs it does.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::instruction::tag;

/// Whether the interpreter counts its instructions.
static ENABLED: AtomicBool = AtomicBool::new(false);

/// One counter per tag byte, so the dispatch site indexes the table with the
/// byte it already holds.
static COUNTS: [AtomicU64; 256] = [const { AtomicU64::new(0) }; 256];

/// Starts counting.
pub fn enable() {
    ENABLED.store(true, Ordering::Relaxed);
}

/// Stops counting; the counts stay until [`reset`].
pub fn disable() {
    ENABLED.store(false, Ordering::Relaxed);
}

/// Clears every count.
pub fn reset() {
    for count in &COUNTS {
        count.store(0, Ordering::Relaxed);
    }
}

/// Counts one execution of the instruction `tag` names.
#[inline]
pub fn bump(tag: u8) {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    COUNTS[usize::from(tag)].fetch_add(1, Ordering::Relaxed);
}

/// The current counts, one `(name, count)` per tag in tag order.
pub fn snapshot() -> Vec<(&'static str, u64)> {
    (0..tag::COUNT)
        .map(|index| {
            let index = u8::try_from(index).expect("a tag is a byte");
            (
                tag::NAMES[usize::from(index)],
                COUNTS[usize::from(index)].load(Ordering::Relaxed),
            )
        })
        .collect()
}
