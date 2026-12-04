//! The event object every native hands to the script.
//!
//! A native that fires an event builds the same object: a dictionary that
//! carries the event's `type` and the object the event happened on as
//! `target`. The dictionary is the VM's own dictionary class, so a script
//! sees a `Dictionary` — and the VM allocates it, so no script is compiled
//! to build it.
//!
//! The KAG's tag dictionary is the same kind of object: the parser keeps one
//! dictionary and clears it before every tag.

use tjs::{DetachedValue, Tjs2Engine};

use crate::natives::construct;

/// Allocate the VM's dictionary object.
///
/// The dictionary is the VM's own dictionary class — the object a script sees
/// as a `Dictionary`.
pub fn event_dictionary(host: &Tjs2Engine) -> Result<DetachedValue, String> {
    construct::dictionary(host)
}
