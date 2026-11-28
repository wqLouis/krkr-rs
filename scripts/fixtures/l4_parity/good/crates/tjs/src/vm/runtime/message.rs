//! The message table of the fixture tree.

pub const TJS_FIXTURE_ONE: &str = "TJSFixtureOne";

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
        id: TJS_FIXTURE_ONE,
        text: "The first fixture message",
    },
    Message {
        id: "TJSFixtureTwo",
        text: "The second fixture message",
    },
];
