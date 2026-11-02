//! The billing routes a build serves, and the names a user may type for them.
//!
//! A route id is schema, not prose: every catalog row tags the route that
//! served it and a session records which route its model pin belongs to. A user
//! also types a route name at `/login` and `/logout`, where the name is
//! trimmed, matched case-insensitively, and accepted through a small alias
//! table. Both the app and the terminal frontend resolve through [`resolve`],
//! so the accepted spellings live here alone.

/// Provider id of the OpenRouter route.
pub const OPENROUTER: &str = "openrouter";

/// Provider id of the OpenCode Go route.
pub const OPENCODE_GO: &str = "opencode-go";

/// Provider id of the ChatGPT subscription route.
pub const CHATGPT: &str = "chatgpt";

/// Provider id of the Google Gemini route.
pub const GOOGLE: &str = "google";

/// Every route id.
pub const ALL: [&str; 4] = [OPENROUTER, OPENCODE_GO, CHATGPT, GOOGLE];

/// Spellings a user may type for a route whose canonical id differs.
///
/// `auth.json` predates the `opencode-go` id, and both shorter spellings are in
/// common use for a hand-typed `/login opencode`.
const ALIASES: &[(&str, &str)] = &[("opencode", OPENCODE_GO), ("opencode_go", OPENCODE_GO)];

/// The canonical route id a typed name names, or `None` for a name no route
/// answers to.
///
/// Typed names are trimmed and matched case-insensitively. A pin read back from
/// a session or a journal is not typed input: it must match a canonical id
/// exactly, so it never reaches this function.
pub fn resolve(typed: &str) -> Option<&'static str> {
    let typed = typed.trim();

    ALL.into_iter()
        .find(|id| id.eq_ignore_ascii_case(typed))
        .or_else(|| {
            ALIASES
                .iter()
                .find(|(alias, _)| alias.eq_ignore_ascii_case(typed))
                .map(|(_, id)| *id)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_route_names_resolve_to_one_canonical_id() {
        for (typed, expected) in [
            ("openrouter", Some(OPENROUTER)),
            ("  OpenRouter  ", Some(OPENROUTER)),
            ("opencode-go", Some(OPENCODE_GO)),
            ("OPENCODE-GO", Some(OPENCODE_GO)),
            ("opencode", Some(OPENCODE_GO)),
            ("opencode_go", Some(OPENCODE_GO)),
            ("OpenCode_Go", Some(OPENCODE_GO)),
            ("chatgpt", Some(CHATGPT)),
            ("ChatGPT", Some(CHATGPT)),
            ("google", Some(GOOGLE)),
            (" Google ", Some(GOOGLE)),
            ("gemini", None),
            ("openai", None),
            ("opencode go", None),
            ("", None),
            ("   ", None),
        ] {
            assert_eq!(resolve(typed), expected, "{typed:?}");
        }
    }
}
