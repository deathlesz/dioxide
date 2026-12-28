/// A structured provider signal, independent of retry policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderFailure {
    QuotaExhausted,
    CreditsExhausted,
    PolicyBlocked,
    /// The provider rejected the request because it exceeds the model context
    /// window. The agent loop recovers from this signal before surfacing it.
    ContextOverflow,
}

/// User-facing explanation for a provider failure reported beside an error event.
pub fn provider_failure_message(route: &str, category: ProviderFailure) -> String {
    let (headline, explanation, next) = match category {
        ProviderFailure::QuotaExhausted => (
            "Quota exhausted",
            "The provider reported a usage or capacity limit.",
            "Check the route's usage limits.",
        ),
        ProviderFailure::CreditsExhausted => (
            "Credits exhausted",
            "The provider reported that the account is out of credits.",
            "Check the route's credit balance.",
        ),
        ProviderFailure::PolicyBlocked => (
            "Policy blocked",
            "The provider blocked this request under its policy or eligibility rules.",
            "Review the route's policy or account settings.",
        ),
        ProviderFailure::ContextOverflow => (
            "Context overflow",
            "The provider rejected the request because it exceeds the model context window.",
            "Compact or start a new session, or choose a model with a larger window.",
        ),
    };

    format!(
        "{headline} · {}\n{explanation} {next}",
        crate::route::display_name(route)
    )
}

/// Failures of a provider request.
///
/// Messages are user-facing: the TUI and headless renderers print them
/// unchanged, so they must stay actionable and free of response bodies that
/// could contain sensitive data.
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error(
        "missing provider credentials: set OPENROUTER_API_KEY, OPENCODE_GO_API_KEY, or \
         LITELLM_API_KEY, or sign in with `dx login <provider>` (for example `dx login chatgpt`) \
         or `/login`"
    )]
    MissingCredentials,

    #[error("provider authentication failed: {0}")]
    Auth(String),

    #[error("model is not available: {0}")]
    UnsupportedModel(String),

    #[error("provider rate limited the request: {message}")]
    RateLimited {
        message: String,
        retry_after_ms: Option<u64>,
    },

    /// The provider refused to generate because the account cannot be billed.
    ///
    /// `limit_source` is the provider's own name for the limit that was hit, so
    /// the retry decision can tell a limit that frees up on its own from one
    /// that can only be fixed by the user adding credits.
    #[error("provider payment required: {message}")]
    PaymentRequired {
        message: String,
        retry_after_ms: Option<u64>,
        limit_source: Option<String>,
    },

    #[error("provider returned HTTP {status}: {message}")]
    Upstream {
        status: u16,
        message: String,
        retry_after_ms: Option<u64>,
    },

    #[error("transport error: {0}")]
    Transport(String),

    #[error("malformed provider stream: {0}")]
    MalformedStream(String),

    #[error("model produced invalid arguments for tool call {index}: {message}")]
    MalformedToolCall { index: u32, message: String },

    #[error("provider stream ended before completion: {0}")]
    IncompleteStream(String),

    /// A remote terminal failure, not a local cancellation. Only static,
    /// provider-mapped descriptions are safe for diagnostics.
    #[error("{message}")]
    StreamFailure {
        kind: &'static str,
        message: &'static str,
    },

    #[error("provider request cancelled")]
    Cancelled,

    #[error("{0}")]
    Other(String),

    #[error("{0}")]
    Classified(#[source] Box<Self>, ProviderFailure),
}

impl ProviderError {
    pub fn classified(self, category: Option<ProviderFailure>) -> Self {
        match category {
            Some(category) => Self::Classified(Box::new(self), category),
            None => self,
        }
    }

    pub fn category(&self) -> Option<ProviderFailure> {
        match self {
            Self::Classified(_, category) => Some(*category),
            _ => None,
        }
    }

    pub fn unclassified(&self) -> &Self {
        match self {
            Self::Classified(error, _) => error.unclassified(),
            other => other,
        }
    }

    /// Whether the provider rejected the request for exceeding the context
    /// window, whatever route or envelope carried the rejection.
    ///
    /// An explicit permanent category is authoritative: `ContextOverflow` is a
    /// context rejection whatever the message says, while `QuotaExhausted`,
    /// `CreditsExhausted`, and `PolicyBlocked` are never one even when the
    /// message mentions a context length (a budget or access refusal must not
    /// be reclassified as a context overflow). Only an unclassified (or
    /// non-permanent) error falls through to the status and message heuristics:
    /// an HTTP 400/413/422 rejection, an in-band error, or a terminal stream
    /// failure must name a context-length limit, and a bare 413 is
    /// request-too-large by definition.
    pub fn is_context_overflow(&self) -> bool {
        match self.category() {
            Some(ProviderFailure::ContextOverflow) => return true,
            Some(
                ProviderFailure::QuotaExhausted
                | ProviderFailure::CreditsExhausted
                | ProviderFailure::PolicyBlocked,
            ) => return false,
            None => {}
        }

        match self.unclassified() {
            Self::Upstream {
                status, message, ..
            } => {
                matches!(*status, 400 | 413 | 422)
                    && (*status == 413 || context_overflow_text(message))
            }
            Self::Other(message) => context_overflow_text(message),
            Self::StreamFailure { kind, message } => {
                *kind == "context_length_exceeded" || context_overflow_text(message)
            }
            _ => false,
        }
    }
}

/// Whether a provider's wording describes a context-window rejection.
///
/// Only a bounded sample is normalized, so a huge provider message cannot make
/// detection itself expensive.
pub fn context_overflow_text(message: &str) -> bool {
    const PATTERNS: &[&str] = &[
        "context_length_exceeded",
        "context_length",
        "context length",
        "context window",
        "context limit",
        "maximum context",
        "prompt is too long",
        "prompt too long",
        "input is too long",
        "input is too large",
        "input too large",
        "request is too large",
        "request too large",
        "reduce the length of the messages",
        "too many tokens",
        "tokens exceed",
        "exceeds the context",
    ];
    let sample = message
        .chars()
        .take(2_048)
        .collect::<String>()
        .to_ascii_lowercase();

    PATTERNS.iter().any(|pattern| sample.contains(pattern))
}

/// Failures of one agent turn.
#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    #[error(transparent)]
    Provider(#[from] ProviderError),

    #[error("turn cancelled")]
    Cancelled,

    /// The turn was stopped at a step boundary without interrupting the tool
    /// that was running.
    #[error("turn stopped at a step boundary")]
    Stopped,

    #[error("event consumer disconnected during the turn")]
    EventSinkClosed,

    #[error("session journal failed: {0}")]
    Journal(String),

    #[error("context compaction failed: {0}")]
    Compaction(String),

    /// The provider rejected the request for context length and bounded
    /// compaction or output-budget recovery could not make it fit.
    #[error("context overflow: {0}")]
    ContextOverflow(String),

    #[error("input required: {0}")]
    InputRequired(String),
}

impl AgentError {
    /// Whether this error is a provider context-window rejection, before or
    /// after bounded recovery failed.
    pub fn is_context_overflow(&self) -> bool {
        match self {
            Self::Provider(error) => error.is_context_overflow(),
            Self::ContextOverflow(_) => true,
            _ => false,
        }
    }

    pub(crate) fn upstream_status(&self) -> Option<u16> {
        if let Self::Provider(error) = self
            && let ProviderError::Upstream { status, .. } = error.unclassified()
        {
            return Some(*status);
        }

        None
    }

    // Never use Display or Debug here: errors can include arbitrary remote
    // text, tool arguments, paths or prompt fragments.
    pub fn diagnostic(&self) -> &'static str {
        match self {
            Self::Provider(error) => match error.unclassified() {
                ProviderError::MissingCredentials => "missing_credentials",
                ProviderError::Auth(_) => "authentication",
                ProviderError::UnsupportedModel(_) => "unsupported_model",
                ProviderError::RateLimited { .. } => "rate_limited",
                ProviderError::PaymentRequired { .. } => "payment_required",
                ProviderError::Upstream { .. } => "upstream",
                ProviderError::Transport(_) => "transport",
                ProviderError::MalformedStream(_) => "malformed_stream",
                ProviderError::MalformedToolCall { .. } => "malformed_tool_call",
                ProviderError::IncompleteStream(_) => "incomplete_stream",
                ProviderError::StreamFailure { kind, .. } => kind,
                ProviderError::Cancelled => "provider_cancelled",
                ProviderError::Other(_) | ProviderError::Classified(..) => "provider",
            },
            Self::Cancelled => "cancelled",
            Self::Stopped => "stopped",
            Self::EventSinkClosed => "event_sink_closed",
            Self::Journal(_) => "journal",
            Self::Compaction(_) => "compaction",
            Self::ContextOverflow(_) => "context_overflow",
            Self::InputRequired(_) => "input_required",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ProviderError, ProviderFailure};

    #[test]
    fn missing_credentials_guides_both_the_cli_and_the_tui() {
        let message = ProviderError::MissingCredentials.to_string();

        assert!(message.contains("OPENROUTER_API_KEY"), "{message}");
        assert!(message.contains("OPENCODE_GO_API_KEY"), "{message}");
        assert!(message.contains("LITELLM_API_KEY"), "{message}");
        assert!(message.contains("`dx login <provider>`"), "{message}");
        assert!(message.contains("`/login`"), "{message}");
    }

    #[test]
    fn context_overflow_is_recognized_across_statuses_messages_and_categories() {
        let cases: Vec<(ProviderError, bool, &str)> = vec![
            (
                ProviderError::Upstream {
                    status: 400,
                    message: "This model's maximum context length is 128000 tokens".to_owned(),
                    retry_after_ms: None,
                },
                true,
                "the OpenAI maximum context wording",
            ),
            (
                ProviderError::Upstream {
                    status: 400,
                    message: "prompt is too long: 220000 tokens".to_owned(),
                    retry_after_ms: None,
                },
                true,
                "the Anthropic prompt-too-long wording",
            ),
            (
                ProviderError::Upstream {
                    status: 413,
                    message: "payload too large".to_owned(),
                    retry_after_ms: None,
                },
                true,
                "a request-too-large status",
            ),
            (
                ProviderError::Upstream {
                    status: 400,
                    message: "bad request: invalid tool schema".to_owned(),
                    retry_after_ms: None,
                },
                false,
                "an unrelated 400",
            ),
            (
                ProviderError::Other(
                    "provider reported an error: context_length_exceeded".to_owned(),
                ),
                true,
                "an in-band error without a status",
            ),
            (
                ProviderError::StreamFailure {
                    kind: "context_length_exceeded",
                    message: "ChatGPT context limit reached",
                },
                true,
                "a ChatGPT stream failure kind",
            ),
            (
                ProviderError::Upstream {
                    status: 400,
                    message: "whatever".to_owned(),
                    retry_after_ms: None,
                }
                .classified(Some(ProviderFailure::ContextOverflow)),
                true,
                "a structured provider category",
            ),
            (
                ProviderError::RateLimited {
                    message: "context length".to_owned(),
                    retry_after_ms: Some(1000),
                },
                false,
                "a rate limit that merely mentions context length",
            ),
        ];

        for (error, expected, label) in cases {
            assert_eq!(error.is_context_overflow(), expected, "{label}: {error:?}");
        }

        assert_eq!(
            ProviderError::Upstream {
                status: 400,
                message: "context_length_exceeded".to_owned(),
                retry_after_ms: None,
            }
            .classified(Some(ProviderFailure::ContextOverflow))
            .category(),
            Some(ProviderFailure::ContextOverflow)
        );
    }

    #[test]
    fn a_permanent_refusal_category_outranks_context_overflow_wording() {
        // A budget or access refusal that happens to mention a context length
        // stays a refusal and is never reclassified as a context overflow.
        for category in [
            ProviderFailure::QuotaExhausted,
            ProviderFailure::CreditsExhausted,
            ProviderFailure::PolicyBlocked,
        ] {
            let cases = [
                (
                    "upstream 422 mentioning context length",
                    ProviderError::Upstream {
                        status: 422,
                        message: "budget_exceeded: context length exceeded".to_owned(),
                        retry_after_ms: None,
                    },
                    422,
                ),
                (
                    "other message mentioning maximum context length",
                    ProviderError::Other("maximum context length reached".to_owned()),
                    0,
                ),
                (
                    "stream failure with context length wording",
                    ProviderError::StreamFailure {
                        kind: "context_length_exceeded",
                        message: "context length",
                    },
                    0,
                ),
            ];
            for (label, error, status) in cases {
                let error = error.classified(Some(category));
                assert!(
                    !error.is_context_overflow(),
                    "{category:?} was read as context overflow ({label}): {error:?}"
                );
                if status != 0 {
                    assert!(matches!(
                        error.unclassified(),
                        ProviderError::Upstream { status: found, .. } if *found == status
                    ));
                }
            }
        }

        // The explicit overflow category stays authoritative in the other direction.
        assert!(
            ProviderError::Upstream {
                status: 500,
                message: "upstream failed".to_owned(),
                retry_after_ms: None,
            }
            .classified(Some(ProviderFailure::ContextOverflow))
            .is_context_overflow()
        );
    }
}
