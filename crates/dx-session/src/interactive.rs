//! Command syntax shared by interactive frontends.

use dx_core::provider::ReasoningEffort;

/// A syntactically valid effort can still be unsupported by this model.
pub fn reasoning_choice(token: &str, levels: &[ReasoningEffort]) -> Option<ReasoningEffort> {
    ReasoningEffort::parse(token).filter(|level| levels.contains(level))
}

pub fn split_slash_input(input: &str) -> (&str, Option<&str>) {
    input
        .split_once(char::is_whitespace)
        .map_or((input, None), |(name, rest)| (name, Some(rest.trim())))
}
