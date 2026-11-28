//! A fixture entry point that refuses a capability by name.
pub(crate) fn refuse(name: &str) -> String {
    format!("Scripts: '{name}': the fixture container is unsupported")
}

/// The tag the refusal names.
const REFUSED_TAG: &str = "FIXTURE-TAG";
