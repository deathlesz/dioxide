//! Secret strings shared by the credential store, provider clients, and UI bridge.

use std::fmt;

use serde::{Deserialize, Serialize};
use zeroize::ZeroizeOnDrop;

/// Environment variables that hold provider credentials or private account ids.
///
/// Shell commands, plan-mode sandboxes, browser helpers, and MCP `pass_env`
/// all withhold matching names from one rule, so a new provider credential
/// cannot leave one of those surfaces behind.
pub const CREDENTIAL_VARIABLES: &[&str] = &[
    "OPENROUTER_API_KEY",
    "OPENCODE_GO_API_KEY",
    "LITELLM_API_KEY",
    "OPENAI_API_KEY",
    "DX_CHATGPT_ACCOUNT_ID",
];

/// Whether `name` is a credential variable that must not reach an untrusted
/// environment.
///
/// Besides the exact names, every `DX_CHATGPT_*_TOKEN` variable is protected
/// so a provider-specific token cannot be introduced without updating a list.
pub fn is_credential_variable(name: &str) -> bool {
    CREDENTIAL_VARIABLES.contains(&name)
        || (name.starts_with("DX_CHATGPT_") && name.ends_with("_TOKEN"))
}

/// Redacts formatting and wipes its allocation on drop. Serialization is
/// intentionally unredacted for the credential store; never serialize for logs.
/// This does not wipe independent copies made by the OS or HTTP/JSON libraries.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize, ZeroizeOnDrop)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn push_str(&mut self, text: &str) {
        self.0.push_str(text);
    }

    pub fn pop(&mut self) {
        self.0.pop();
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

#[cfg(test)]
mod tests {
    use super::{Secret, is_credential_variable};

    /// A credential long enough that any accidental release is unmistakable.
    const VALUE: &str = "sk-or-very-secret-0123456789";

    /// A caller's own type that carries a credential, which is how most leaks
    /// happen: someone derives `Debug` on the struct that holds the `Secret`.
    #[derive(Debug)]
    struct SignIn {
        account: &'static str,
        token: Secret,
    }

    #[test]
    fn credential_predicate_covers_exact_and_namespace_names() {
        for name in [
            "OPENROUTER_API_KEY",
            "OPENCODE_GO_API_KEY",
            "LITELLM_API_KEY",
            "OPENAI_API_KEY",
            "DX_CHATGPT_ACCOUNT_ID",
            "DX_CHATGPT_SAMPLE_TOKEN",
        ] {
            assert!(is_credential_variable(name), "{name}");
        }

        for name in [
            "PATH",
            "DX_CHATGPT_SAMPLE_ACCOUNT",
            "DX_CHATGPT_SAMPLE_KEY",
            "MY_DX_CHATGPT_SAMPLE_TOKEN",
            "OPENAI_API_KEY_EXTRA",
        ] {
            assert!(!is_credential_variable(name), "{name}");
        }
    }

    #[test]
    fn credentials_never_appear_in_debug_output() {
        let secret = Secret::new("sk-or-very-secret");

        assert!(!format!("{secret:?}").contains("secret"));
        assert!(!format!("{secret}").contains("secret"));
        assert_eq!(secret.expose(), "sk-or-very-secret");
    }

    #[test]
    fn no_formatting_surface_prints_the_credential() {
        let secret = Secret::new(VALUE);
        let rendered = [
            format!("{secret:?}"),
            format!("{secret}"),
            format!("{secret:#?}"),
            format!("{secret:>40}"),
            format!("{secret:.3}"),
            format!("{secret:?}/{secret}"),
            format!("{:?}", Some(&secret)),
            format!("{:?}", std::slice::from_ref(&secret)),
            format!("{:?}", vec![secret.clone()]),
            format!("{:?}", (1, secret.clone())),
            format!(
                "{:?}",
                std::collections::HashMap::from([("key", secret.clone())])
            ),
        ];

        for text in rendered {
            assert!(!text.contains(VALUE), "credential leaked: {text}");
            assert!(!text.contains("very-secret"), "credential leaked: {text}");
        }
    }

    #[test]
    fn a_caller_type_with_derived_debug_redacts_only_the_credential() {
        let sign_in = SignIn {
            account: "me@example.com",
            token: Secret::new(VALUE),
        };
        let printed = format!("{sign_in:?}");
        let pretty = format!("{sign_in:#?}");

        for text in [&printed, &pretty] {
            assert!(!text.contains(VALUE), "credential leaked: {text}");
            assert!(
                text.contains(sign_in.account),
                "the surrounding context still prints: {text}"
            );
        }

        assert_eq!(sign_in.token.expose(), VALUE);
    }

    #[test]
    fn debug_and_display_render_only_a_fixed_placeholder() {
        assert_eq!(format!("{:?}", Secret::new(VALUE)), "Secret(***)");
        assert_eq!(format!("{}", Secret::new(VALUE)), "***");
        assert_eq!(format!("{:?}", Secret::default()), "Secret(***)");
        assert_eq!(format!("{}", Secret::default()), "***");
    }

    #[test]
    fn only_the_explicit_accessor_reads_the_value() {
        assert_eq!(Secret::new(VALUE).expose(), VALUE);
        assert_eq!(Secret::default().expose(), "");

        let mut edited = Secret::new("ab");

        edited.push_str(VALUE);

        assert_eq!(edited.expose(), format!("ab{VALUE}"));

        edited.pop();

        assert_eq!(edited.expose(), format!("ab{}", &VALUE[..VALUE.len() - 1]));
        assert_eq!(format!("{edited:?}"), "Secret(***)");
    }

    #[test]
    fn a_stored_credential_survives_the_credential_store_encoding() {
        // The store persists `Secret` values, so the wire form is the value on
        // purpose; formatting is the redacted surface. A redacting serializer would
        // silently save an unusable credential.
        let encoded = serde_json::to_string(&Secret::new(VALUE)).expect("encode");

        assert_eq!(encoded, format!("\"{VALUE}\""));

        let restored: Secret = serde_json::from_str(&encoded).expect("decode");

        assert_eq!(restored.expose(), VALUE);
        assert_eq!(format!("{restored:?}"), "Secret(***)");
    }
}
