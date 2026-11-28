//! The message table of the fixture tree, with one violation per message rule.

/// One registered message id and its default text.
pub struct Message {
    /// The id a script assigns.
    pub id: &'static str,
    /// The text the id reads as.
    pub text: &'static str,
}

/// Every registered message.
pub const MESSAGES: &[Message] = &[
    Message {
        id: "TJSFixtureTwo",
        text: "The second fixture message, reworded",
    },
    Message {
        id: TJS_UNRESOLVED,
        text: "An entry whose id names no constant this tree declares",
    },
];
