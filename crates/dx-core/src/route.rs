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

/// Provider id of the LiteLLM gateway route.
pub const LITELLM: &str = "litellm";

/// Every route id.
pub const ALL: [&str; 4] = [OPENROUTER, OPENCODE_GO, CHATGPT, LITELLM];

/// Spellings a user may type for a route whose canonical id differs.
///
/// `auth.json` predates the `opencode-go` id, and both shorter spellings are in
/// common use for a hand-typed `/login opencode`.
const ALIASES: &[(&str, &str)] = &[("opencode", OPENCODE_GO), ("opencode_go", OPENCODE_GO)];

/// The human-friendly name shown for a route, falling back to the id.
///
/// Route ids stay the stable schema; this label is display-only.
pub fn display_name(id: &str) -> &str {
    match id {
        OPENROUTER => "OpenRouter",
        OPENCODE_GO => "OpenCode Go",
        CHATGPT => "ChatGPT",
        LITELLM => "LiteLLM",
        other => other,
    }
}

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
    fn route_ids_have_friendly_display_names() {
        for (id, expected) in [
            (OPENROUTER, "OpenRouter"),
            (OPENCODE_GO, "OpenCode Go"),
            (CHATGPT, "ChatGPT"),
            (LITELLM, "LiteLLM"),
            ("custom", "custom"),
        ] {
            assert_eq!(display_name(id), expected, "{id}");
        }
    }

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
            ("litellm", Some(LITELLM)),
            ("  LiteLLM  ", Some(LITELLM)),
            ("openai", None),
            ("opencode go", None),
            ("", None),
            ("   ", None),
        ] {
            assert_eq!(resolve(typed), expected, "{typed:?}");
        }
    }
}
