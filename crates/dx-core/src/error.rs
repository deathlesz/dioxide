/// A structured provider signal, independent of retry policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderFailure {
    QuotaExhausted,
    CreditsExhausted,
    PolicyBlocked,
}

/// Failures of a provider request.
///
/// Messages are user-facing: the TUI and headless renderers print them
/// unchanged, so they must stay actionable and free of response bodies that
/// could contain sensitive data.
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error(
        "missing provider credentials: set OPENROUTER_API_KEY or OPENCODE_GO_API_KEY, \
         use /login, or run dx login chatgpt"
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
    Upstream { status: u16, message: String },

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

    #[error("input required: {0}")]
    InputRequired(String),
}

impl AgentError {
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
            Self::InputRequired(_) => "input_required",
        }
    }
}
