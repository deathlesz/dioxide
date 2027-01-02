use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use futures_core::Stream;
use futures_util::stream;
use serde::{Deserialize, Serialize};

use crate::continuation::Continuation;
use crate::error::ProviderError;
use crate::message::Message;
use crate::metrics::{ContextBucketCounts, RequestTracker};
use crate::tool::{ToolCall, ToolSpec};
use crate::usage::Usage;

/// Whether a provider request should participate in prompt caching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CachePolicy {
    /// Normal session traffic: enable provider-native prompt caching.
    #[default]
    Default,
    /// One-off traffic (such as compaction summaries): avoid creating new cache
    /// entries on providers that bill cache writes.
    Disable,
}

#[derive(Debug, Clone)]
pub struct ProviderRequest {
    pub model: String,
    pub system: String,
    /// The messages this request sends.
    ///
    /// Shared, so a turn builds one projection per step and hands the same
    /// allocation to the `/btw` snapshot. A provider reads it and never mutates
    /// it.
    pub messages: Arc<Vec<Message>>,
    pub tools: Vec<ToolSpec>,
    /// `Some(true)` confirms the model accepts top-level `parallel_tool_calls`.
    pub supports_parallel_tool_calls: Option<bool>,
    pub max_output_tokens: Option<u32>,
    pub reasoning: ReasoningEffort,
    /// Provider-specific value for `reasoning` when the model maps this level
    /// to something other than the common label.
    pub reasoning_value: Option<String>,
    /// The conversation this request belongs to.
    ///
    /// Providers that need a per-conversation identifier on the wire (OpenCode
    /// Go's `x-opencode-session`, OpenRouter's `session_id`, ChatGPT's
    /// `prompt_cache_key`) derive it from here. It is never sent as part of
    /// the message content.
    pub session_id: Option<String>,
    /// Prompt-caching policy for this request.
    pub cache_policy: CachePolicy,
    /// Whether the transport may automatically retry a rejected send.
    ///
    /// One-shot requests can disable this so a rejected model request is
    /// reported instead of re-sent, including route-specific retry classes.
    pub automatic_retries: bool,
    /// Live local measurement tracker for this logical request, when installed.
    pub measurement: Option<Arc<RequestTracker>>,
}

impl ProviderRequest {
    /// Record the actual billing route selected for this request.
    pub fn set_route(&self, route: &str) {
        if let Some(tracker) = &self.measurement {
            tracker.set_route(route);
        }
    }

    /// Count one actual transport send attempt at the transport boundary.
    pub fn begin_transport_attempt(&self) {
        if let Some(tracker) = &self.measurement {
            tracker.attempt_started();
        }
    }

    /// Observe a forwarded provider event for first-delta timing.
    pub fn observe_event(&self, event: &ProviderEvent) {
        let Some(tracker) = &self.measurement else {
            return;
        };

        match event {
            ProviderEvent::TextDelta(text) | ProviderEvent::ReasoningDelta(text) => {
                tracker.observe_delta(text);
            }
            _ => {}
        }
    }

    /// Set the finalized submission's context bucket counts once, running the
    /// classifier only when this request reports to an installed sink.
    ///
    /// Requests without a measurement tracker or sink discard every
    /// measurement, so they skip the body walk and serialization entirely.
    pub fn set_context_with(&self, classify: impl FnOnce() -> ContextBucketCounts) {
        let Some(tracker) = &self.measurement else {
            return;
        };

        if tracker.sink().is_none() {
            return;
        }

        tracker.set_context(classify());
    }
}

/// Requested reasoning effort. `Default` selects no explicit effort or level.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    #[default]
    Default,
    Off,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl ReasoningEffort {
    pub const ALL: [Self; 8] = [
        Self::Default,
        Self::Off,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
    ];

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value.trim().to_ascii_lowercase().as_str() {
            "default" => Self::Default,
            "off" => Self::Off,
            "minimal" => Self::Minimal,
            "low" => Self::Low,
            "medium" => Self::Medium,
            "high" => Self::High,
            "xhigh" | "x-high" | "x_high" => Self::XHigh,
            "max" => Self::Max,
            _ => return None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// The reasoning levels one model actually offers.
///
/// This follows Pi: a common vocabulary (`off` through `max`), narrowed by an
/// optional per-model map whose entries either name the provider value for a
/// level or mark the level unsupported. Without a map, reasoning models offer
/// `off` through `high` and the extended levels stay unsupported.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct ReasoningProfile {
    available: Vec<ReasoningEffort>,
    mapped: std::collections::BTreeMap<ReasoningEffort, Option<String>>,
}

impl ReasoningProfile {
    /// Levels offered when nothing is known about a model.
    pub fn unknown() -> Self {
        Self::from_support(None)
    }

    pub fn from_support(supports_reasoning: Option<bool>) -> Self {
        let available = match supports_reasoning {
            Some(false) => vec![ReasoningEffort::Default, ReasoningEffort::Off],
            Some(true) | None => vec![
                ReasoningEffort::Default,
                ReasoningEffort::Off,
                ReasoningEffort::Minimal,
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
            ],
        };

        Self {
            available,
            mapped: std::collections::BTreeMap::new(),
        }
    }

    /// Build a profile from the efforts a provider advertises for a model.
    ///
    /// OpenRouter reports `supported_efforts` per model, so the picker can show
    /// exactly what that model accepts instead of a fixed menu. The advertised
    /// spelling `none` means "no reasoning", which dx calls `off`. dx's
    /// `default` is always offered and selects no explicit effort or level.
    pub fn from_efforts(efforts: &[String], mandatory: bool) -> Self {
        let mut profile = Self {
            available: vec![ReasoningEffort::Default],
            mapped: std::collections::BTreeMap::new(),
        };

        for effort in efforts {
            let level = match ReasoningEffort::parse(effort) {
                Some(ReasoningEffort::Default) | None => match effort.trim() {
                    "none" => ReasoningEffort::Off,
                    _ => continue,
                },
                Some(level) => level,
            };

            if !profile.available.contains(&level) {
                profile.available.push(level);
            }
        }

        // A mandatory model always reasons, so `off` stays unavailable even
        // though dx could ask for it.
        if mandatory {
            profile
                .available
                .retain(|level| *level != ReasoningEffort::Off);
        }

        profile.sort_available();

        profile
    }

    /// Record the provider value for one level, or `None` to hide it.
    ///
    /// `Default` selects no mapped provider level, so an override for it is ignored.
    pub fn with_mapped(mut self, effort: ReasoningEffort, value: Option<String>) -> Self {
        if effort == ReasoningEffort::Default {
            return self;
        }

        if value.is_some() {
            if !self.available.contains(&effort) {
                self.available.push(effort);
            }
        } else {
            self.available.retain(|level| *level != effort);
        }

        self.mapped.insert(effort, value);
        self.sort_available();

        self
    }

    fn sort_available(&mut self) {
        self.available.sort_by_key(|effort| {
            ReasoningEffort::ALL
                .iter()
                .position(|candidate| candidate == effort)
                .unwrap_or_default()
        });
    }

    pub fn levels(&self) -> Vec<ReasoningEffort> {
        self.available.clone()
    }

    pub fn supports(&self, effort: ReasoningEffort) -> bool {
        self.available.contains(&effort)
    }

    /// The provider value for a level, when the model overrides the default.
    pub fn provider_value(&self, effort: ReasoningEffort) -> Option<String> {
        self.mapped.get(&effort).cloned().flatten()
    }

    /// The closest supported level: prefer a stronger one, then a weaker one.
    pub fn clamp(&self, effort: ReasoningEffort) -> ReasoningEffort {
        if self.supports(effort) {
            return effort;
        }

        let start = ReasoningEffort::ALL
            .iter()
            .position(|candidate| *candidate == effort)
            .unwrap_or_default();

        for candidate in ReasoningEffort::ALL.iter().skip(start) {
            if self.supports(*candidate) {
                return *candidate;
            }
        }

        for candidate in ReasoningEffort::ALL.iter().take(start).rev() {
            if self.supports(*candidate) {
                return *candidate;
            }
        }

        ReasoningEffort::Default
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderEvent {
    /// Display-only reasoning text. It never enters the conversation, though
    /// the agent journals it as display-only for transcript replay.
    ReasoningDelta(String),
    TextDelta(String),
    ToolCallComplete(ToolCall),
    /// Provider state that must accompany this response on the next request in
    /// the same conversation. Supplemental to the text and calls: it is never
    /// displayed, searched, or dispatched, and at most one arrives per response.
    Continuation(Continuation),
    Usage(Usage),
    Finished(FinishReason),
    /// A display-only notice from the transport, such as a retry it is about to
    /// wait out. It never enters the conversation and is never journaled.
    Warning(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinishReason {
    Stop,
    Length,
    ToolCalls,
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelInfo {
    pub id: String,
    /// The provider this model came from, set by the layer that composed the
    /// catalog (for example `openrouter` or `opencode-go`).
    ///
    /// Display and routing metadata only: it is never sent to the API.
    pub provider: Option<String>,
    pub name: Option<String>,
    pub context_length: Option<u64>,
    /// Provider-advertised maximum output tokens, when known.
    pub max_output_tokens: Option<u64>,
    /// `Some(false)` means the model is known not to accept images.
    pub supports_images: Option<bool>,
    /// `Some(false)` means the model does not advertise reasoning parameters.
    pub supports_reasoning: Option<bool>,
    /// `Some(false)` means the model does not advertise parallel tool calls.
    pub supports_parallel_tool_calls: Option<bool>,
    /// The reasoning levels the model offers, when a provider or configuration
    /// overrides the defaults derived from `supports_reasoning`.
    pub reasoning: Option<ReasoningProfile>,
    pub prompt_price: Option<String>,
    pub completion_price: Option<String>,
}

impl ModelInfo {
    /// The provider-supplied human label, falling back to the model id.
    pub fn display_name(&self) -> &str {
        self.name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.id)
    }
}

pub type ProviderStream = Pin<Box<dyn Stream<Item = Result<ProviderEvent, ProviderError>> + Send>>;

#[async_trait]
pub trait Provider: Send + Sync {
    /// Discover models the account can use.
    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError>;

    /// Discover metadata for one model, when the provider can do so cheaply.
    /// The default reports that metadata is unavailable.
    async fn model_info(&self, _model: &str) -> Result<Option<ModelInfo>, ProviderError> {
        Ok(None)
    }

    /// Start a streamed completion.
    ///
    /// Dropping the returned stream cancels the request; the agent records any
    /// already dispatched tool call as indeterminate instead of replaying it.
    fn stream(&self, request: ProviderRequest) -> ProviderStream;

    /// Bind this provider to the immutable client and routing generation in
    /// force now, when the provider has mutable routing state.
    ///
    /// Background work uses the snapshot so a credential or endpoint change
    /// cannot redirect later chunks or let a stale result commit.
    fn freeze(&self) -> Option<Arc<dyn Provider>> {
        None
    }

    /// Whether a frozen snapshot still matches the live routing generation.
    fn is_current(&self) -> bool {
        true
    }
}

/// Provider used by tests and by callers that only need core behavior.
pub struct UnavailableProvider;

#[async_trait]
impl Provider for UnavailableProvider {
    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        Err(ProviderError::Other(
            "no provider is configured for this operation".to_owned(),
        ))
    }

    fn stream(&self, _request: ProviderRequest) -> ProviderStream {
        Box::pin(stream::once(async {
            Err(ProviderError::Other(
                "no provider is configured for this operation".to_owned(),
            ))
        }))
    }
}

#[cfg(test)]
mod reasoning_profile_tests {
    use super::{ReasoningEffort, ReasoningProfile};

    #[test]
    fn support_flags_and_custom_maps_select_the_available_levels() {
        for (support, expected) in [
            (
                Some(false),
                vec![ReasoningEffort::Default, ReasoningEffort::Off],
            ),
            (
                Some(true),
                vec![
                    ReasoningEffort::Default,
                    ReasoningEffort::Off,
                    ReasoningEffort::Minimal,
                    ReasoningEffort::Low,
                    ReasoningEffort::Medium,
                    ReasoningEffort::High,
                ],
            ),
        ] {
            assert_eq!(ReasoningProfile::from_support(support).levels(), expected);
        }

        let unknown = ReasoningProfile::from_support(None);

        assert!(unknown.supports(ReasoningEffort::High));
        assert!(!unknown.supports(ReasoningEffort::XHigh));

        let mapped = ReasoningProfile::from_support(Some(true))
            .with_mapped(ReasoningEffort::Minimal, None)
            .with_mapped(ReasoningEffort::High, Some("high".to_owned()))
            .with_mapped(ReasoningEffort::Max, Some("max".to_owned()));

        assert_eq!(
            mapped.levels(),
            vec![
                ReasoningEffort::Default,
                ReasoningEffort::Off,
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
                ReasoningEffort::Max,
            ]
        );
        assert_eq!(
            mapped.provider_value(ReasoningEffort::High).as_deref(),
            Some("high")
        );
        assert_eq!(mapped.provider_value(ReasoningEffort::Low), None);

        let upward = ReasoningProfile::from_support(Some(true))
            .with_mapped(ReasoningEffort::Minimal, None)
            .with_mapped(ReasoningEffort::Low, None)
            .with_mapped(ReasoningEffort::Medium, None)
            .with_mapped(ReasoningEffort::High, None)
            .with_mapped(ReasoningEffort::XHigh, Some("xhigh".to_owned()));

        assert_eq!(
            upward.clamp(ReasoningEffort::Medium),
            ReasoningEffort::XHigh
        );

        let narrow = ReasoningProfile::from_support(Some(true))
            .with_mapped(ReasoningEffort::Low, None)
            .with_mapped(ReasoningEffort::Medium, None)
            .with_mapped(ReasoningEffort::High, None);

        assert_eq!(
            narrow.clamp(ReasoningEffort::High),
            ReasoningEffort::Minimal
        );
        assert_eq!(
            narrow.clamp(ReasoningEffort::Default),
            ReasoningEffort::Default
        );
    }

    #[test]
    fn advertised_efforts_define_the_levels_and_off() {
        let all = |entries: &[&str], mandatory| {
            ReasoningProfile::from_efforts(
                &entries
                    .iter()
                    .map(|entry| (*entry).to_owned())
                    .collect::<Vec<_>>(),
                mandatory,
            )
        };

        // `none` is the provider spelling for dx's `off`.
        let full = all(&["max", "xhigh", "high", "medium", "low", "none"], false);

        assert_eq!(
            full.levels(),
            vec![
                ReasoningEffort::Default,
                ReasoningEffort::Off,
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
                ReasoningEffort::XHigh,
                ReasoningEffort::Max,
            ]
        );
        assert!(full.supports(ReasoningEffort::XHigh));
        assert!(full.supports(ReasoningEffort::Max));
        assert!(!full.supports(ReasoningEffort::Minimal));

        // OpenRouter reports mandatory models without `none`.
        let mandatory = all(&["max", "xhigh", "high", "medium", "low"], true);

        assert_eq!(
            mandatory.levels(),
            vec![
                ReasoningEffort::Default,
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
                ReasoningEffort::XHigh,
                ReasoningEffort::Max,
            ]
        );
        assert!(!mandatory.supports(ReasoningEffort::Off));

        assert_eq!(
            all(&["high", "low"], true).levels(),
            vec![
                ReasoningEffort::Default,
                ReasoningEffort::Low,
                ReasoningEffort::High
            ]
        );

        let with_off = all(&["high", "low", "none"], false);

        assert!(with_off.supports(ReasoningEffort::Off));
        assert_eq!(
            with_off.levels(),
            vec![
                ReasoningEffort::Default,
                ReasoningEffort::Off,
                ReasoningEffort::Low,
                ReasoningEffort::High
            ]
        );
    }
}

#[cfg(test)]
mod measurement_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use super::{CachePolicy, ProviderRequest, ReasoningEffort};
    use crate::metrics::{
        ContextBucketCounts, MeasurementContext, MeasurementV1, MetricsSink, Outcome, Purpose,
        RequestTracker,
    };

    struct RecordingSink {
        events: Mutex<Vec<MeasurementV1>>,
    }

    impl MetricsSink for RecordingSink {
        fn record(&self, event: MeasurementV1) {
            self.events.lock().unwrap().push(event);
        }

        fn flush(&self) {}
    }

    fn request(measurement: Option<Arc<RequestTracker>>) -> ProviderRequest {
        ProviderRequest {
            model: "vendor/model".to_owned(),
            system: String::new(),
            messages: Vec::new().into(),
            tools: Vec::new(),
            supports_parallel_tool_calls: None,
            max_output_tokens: None,
            reasoning: ReasoningEffort::Default,
            reasoning_value: None,
            session_id: None,
            cache_policy: CachePolicy::Default,
            automatic_retries: true,
            measurement,
        }
    }

    #[test]
    fn metrics_context_classifier_runs_only_with_a_sink() {
        let calls = AtomicUsize::new(0);
        let classify = || {
            calls.fetch_add(1, Ordering::Relaxed);

            ContextBucketCounts {
                conversation: 7,
                ..ContextBucketCounts::default()
            }
        };

        request(None).set_context_with(classify);

        let unsunk = MeasurementContext::new(None, "session-a", None, "root");
        let tracker = unsunk.start_request("req-unsunk", "vendor/model", Purpose::Turn, None, None);

        request(Some(tracker)).set_context_with(classify);
        assert_eq!(calls.load(Ordering::Relaxed), 0);

        let sink = Arc::new(RecordingSink {
            events: Mutex::new(Vec::new()),
        });
        let context = MeasurementContext::new(
            Some(sink.clone()),
            "session-a",
            Some("session-a".to_owned()),
            "root",
        );
        let tracker = context.start_request("req-sunk", "vendor/model", Purpose::Turn, None, None);

        request(Some(Arc::clone(&tracker))).set_context_with(classify);
        tracker.finish(Outcome::Ok, None);

        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let events = sink.events.lock().unwrap();
        let MeasurementV1::Request(measurement) = &events[0] else {
            panic!("request measurement");
        };
        assert_eq!(
            measurement.context,
            Some(ContextBucketCounts {
                conversation: 7,
                ..ContextBucketCounts::default()
            })
        );
    }
}
