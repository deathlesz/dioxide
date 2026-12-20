//! Idle session warming: periodic keep-alive requests that keep a provider's
//! prompt cache from expiring while the user pauses between prompts.
//!
//! Warming is opt-in (`[warming] enabled = true`), runs only for top-level
//! interactive TUI sessions while idle, never mutates conversation history or
//! dispatches tools, and cancels immediately when user input arrives.

use std::sync::Arc;

use dx_core::event::UsageKind;
use dx_core::journal::{AgentJournal, ModelAttempt, UsageRecord};
use dx_core::metrics::{Outcome as MetricOutcome, Purpose, RequestTracker};
use dx_core::provider::{Provider, ProviderEvent, ProviderRequest};
use dx_core::usage::Usage;
use futures_util::StreamExt;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::events::Events;
use super::frontend::usage_event;
use crate::compose::Session;
use crate::config::WarmingSettings;
use crate::session::{SessionId, SessionJournal};

/// Result of one background warming call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WarmingOutcome {
    /// Completed without tripping the cache-miss breaker.
    Warmed,
    /// Completed, but provider cache usage showed a miss — stop warming this
    /// session until the next non-warming request.
    CacheMiss,
    /// Provider or journal error; leave the session untouched and try again at
    /// the next interval while the active window remains open.
    Failed,
    /// Cancelled before completion (for example, because the user submitted a
    /// command or switched sessions).
    Cancelled,
}

pub(super) struct ActiveWarming {
    pub(super) cancel: CancellationToken,
    pub(super) task: tokio::task::JoinHandle<WarmingOutcome>,
}

/// Driver-owned warming scheduler and in-flight task handle.
pub(crate) struct Warming {
    settings: WarmingSettings,
    namespace: SessionId,
    seq: u64,
    /// When the latest non-warming model turn started.
    window_start: Option<Instant>,
    /// When the latest non-warming or warming request was sent.
    last_request_at: Option<Instant>,
    /// Set after a warming call misses the cache; cleared on the next normal turn.
    halted_on_miss: bool,
    active: Option<ActiveWarming>,
}

impl Warming {
    pub(crate) fn new(settings: WarmingSettings) -> Self {
        Self {
            settings,
            namespace: crate::session::new_session_id(),
            seq: 0,
            window_start: None,
            last_request_at: None,
            halted_on_miss: false,
            active: None,
        }
    }

    pub(super) fn has_active(&self) -> bool {
        self.active.is_some()
    }

    /// Record the start of a normal (non-warming) model turn or compaction,
    /// resetting both the active warming window and the miss breaker.
    pub(crate) fn record_normal_activity(&mut self, started_at: Instant) {
        self.window_start = Some(started_at);
        self.last_request_at = Some(started_at);
        self.halted_on_miss = false;
    }

    /// The next instant a warming request should fire, or `None` when warming
    /// is disabled, idle without prior activity, halted on a miss, already in
    /// flight, or past the active window.
    pub(super) fn next_deadline(&self) -> Option<Instant> {
        if !self.settings.enabled || self.halted_on_miss || self.active.is_some() {
            return None;
        }

        let window_start = self.window_start?;
        let last_request_at = self.last_request_at?;
        let deadline = last_request_at.checked_add(self.settings.interval)?;
        let window_end = window_start.checked_add(self.settings.duration)?;

        if deadline >= window_end {
            return None;
        }

        Some(deadline)
    }

    /// Launch one background warming request for the current idle session.
    ///
    /// `last_request_at` advances even when no request is made, so a session
    /// that cannot warm right now (no credential, no model, empty history)
    /// waits a whole interval instead of spinning the idle loop on a deadline
    /// that has already passed.
    pub(super) fn start(&mut self, session: &Session, events: &Events) {
        if !self.settings.enabled || self.halted_on_miss || self.active.is_some() {
            return;
        }

        self.last_request_at = Some(Instant::now());

        if !session.has_credentials
            || session.agent.model().trim().is_empty()
            || session.conversation.is_empty()
        {
            return;
        }

        self.seq = self.seq.saturating_add(1);
        self.last_request_at = Some(Instant::now());

        let request_id = format!("warming-{}-{}", self.namespace, self.seq);
        let mut request = session
            .agent
            .warming_request(&session.conversation, &self.settings.prompt);
        let tracker = session.agent.measurement_context().start_request(
            request_id.clone(),
            request.model.clone(),
            Purpose::Warming,
            None,
            None,
        );

        request.measurement = Some(tracker);

        self.active = Some(spawn_warming(
            request_id,
            session.pinned_provider(),
            request,
            session.journal.clone(),
            events.clone(),
        ));
    }

    /// Await the currently running warming task (for use in `tokio::select!`).
    ///
    /// Panics if called when `has_active()` is false; guard the select arm with
    /// `if runtime.warming.has_active()`.
    pub(super) async fn wait_active(&mut self) -> WarmingOutcome {
        let active = self
            .active
            .as_mut()
            .expect("wait_active requires an active warming task");

        match (&mut active.task).await {
            Ok(outcome) => outcome,
            Err(_error) => {
                tracing::warn!("warming task failed");

                WarmingOutcome::Failed
            }
        }
    }

    /// Apply the outcome of a finished warming task.
    pub(super) fn finish_active(&mut self, outcome: WarmingOutcome) {
        self.active = None;

        if outcome == WarmingOutcome::CacheMiss {
            tracing::info!("stopping session warming after cache miss until next normal request");
            self.halted_on_miss = true;
        }
    }

    /// Cancel and await any in-flight warming request without clearing the
    /// session's warming window.
    pub(crate) async fn stop_active(&mut self) {
        if let Some(active) = self.active.take() {
            active.cancel.cancel();

            if let Err(_error) = active.task.await {
                tracing::warn!("warming task failed during stop");
            }
        }
    }

    /// Cancel any in-flight warming request and clear all session timers.
    pub(crate) async fn reset(&mut self) {
        self.stop_active().await;
        self.window_start = None;
        self.last_request_at = None;
        self.halted_on_miss = false;
    }
}

/// Whether the provider's reported cache usage proves a cache miss.
///
/// Providers that report neither `cache_read_tokens` nor `cache_write_tokens`
/// never count as a miss. Otherwise, reading zero cached tokens or reading
/// fewer tokens from cache than were written trips the breaker.
pub(super) fn is_cache_miss(usage: &Usage) -> bool {
    if usage.cache_read_tokens.is_none() && usage.cache_write_tokens.is_none() {
        return false;
    }

    if usage.cache_read_tokens == Some(0) {
        return true;
    }

    if let Some(written) = usage.cache_write_tokens {
        return usage.cache_read_tokens.unwrap_or(0) < written;
    }

    false
}

pub(super) fn spawn_warming(
    request_id: String,
    provider: Arc<dyn Provider>,
    request: ProviderRequest,
    journal: Option<Arc<SessionJournal>>,
    events: Events,
) -> ActiveWarming {
    let attempt = ModelAttempt {
        request_id,
        model: request.model.clone(),
        agent: "root".to_owned(),
        step: 0,
        max_output_tokens: request.max_output_tokens,
        message_count: request.messages.len(),
    };
    let tracker = request.measurement.clone();
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();

    let task = tokio::spawn(async move {
        let (outcome, usage) = run_warming_request(
            attempt,
            provider,
            request,
            journal,
            events,
            task_cancel,
            tracker.clone(),
        )
        .await;

        if let Some(tracker) = &tracker {
            let metric_outcome = match outcome {
                WarmingOutcome::Warmed | WarmingOutcome::CacheMiss => MetricOutcome::Ok,
                WarmingOutcome::Cancelled => MetricOutcome::Cancelled,
                WarmingOutcome::Failed => MetricOutcome::Error,
            };

            tracker.finish(metric_outcome, usage.as_ref());
        }

        let sink = tracker.as_ref().and_then(|tracker| tracker.sink());

        dx_core::metrics::flush_sink(sink).await;

        outcome
    });

    ActiveWarming { cancel, task }
}

async fn run_warming_request(
    attempt: ModelAttempt,
    provider: Arc<dyn Provider>,
    request: ProviderRequest,
    journal: Option<Arc<SessionJournal>>,
    events: Events,
    cancel: CancellationToken,
    tracker: Option<Arc<RequestTracker>>,
) -> (WarmingOutcome, Option<Usage>) {
    if cancel.is_cancelled() {
        return (WarmingOutcome::Cancelled, None);
    }

    if let Some(journal) = &journal {
        if let Err(_error) = journal.record_model_attempt(&attempt).await {
            tracing::warn!("warming attempt could not be journaled");

            return (WarmingOutcome::Failed, None);
        }

        if let Err(_error) = journal.sync().await {
            tracing::warn!("warming attempt could not be synced");

            return (WarmingOutcome::Failed, None);
        }
    }

    if cancel.is_cancelled() {
        return (WarmingOutcome::Cancelled, None);
    }

    let started = Instant::now();
    let mut stream = provider.stream(request);
    let mut last_usage: Option<Usage> = None;
    let mut stream_error = None;

    loop {
        let next = tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            next = stream.next() => next,
        };

        let Some(item) = next else { break };

        match item {
            Ok(ProviderEvent::TextDelta(delta)) | Ok(ProviderEvent::ReasoningDelta(delta)) => {
                if let Some(tracker) = &tracker {
                    tracker.observe_delta(&delta);
                }
            }
            Ok(ProviderEvent::Usage(usage)) => last_usage = Some(usage),
            Ok(_) => {}
            Err(error) => {
                stream_error = Some(error);
                break;
            }
        }
    }

    drop(stream);

    // Account for any observed usage even on cancellation or stream error.
    if let Some(usage) = last_usage.clone() {
        let record = UsageRecord {
            request_id: attempt.request_id,
            model: attempt.model,
            agent: attempt.agent,
            kind: UsageKind::Warming.as_str().to_owned(),
            usage,
        };

        let recorded = match &journal {
            Some(journal) => match journal.record_usage(&record).await {
                Ok(notifications) => {
                    let emitter = events.agent().scoped(cancel.clone());

                    for event in notifications {
                        emitter.send(event).await;
                    }

                    Some(())
                }
                Err(_error) => {
                    tracing::warn!("could not record warming usage");

                    None
                }
            },
            None => Some(()),
        };

        if recorded.is_some() {
            events
                .agent()
                .scoped(cancel.clone())
                .send(usage_event(&record))
                .await;
        }
    }

    if cancel.is_cancelled() {
        return (WarmingOutcome::Cancelled, last_usage);
    }

    if let Some(error) = stream_error {
        tracing::warn!(
            category = dx_core::AgentError::Provider(error).diagnostic(),
            elapsed_ms = started.elapsed().as_millis(),
            "session warming request failed"
        );

        return (WarmingOutcome::Failed, last_usage);
    }

    if last_usage.as_ref().is_some_and(is_cache_miss) {
        return (WarmingOutcome::CacheMiss, last_usage);
    }

    (WarmingOutcome::Warmed, last_usage)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use dx_core::usage::Usage;
    use tokio::time::Instant;

    use super::{Warming, WarmingOutcome, is_cache_miss};
    use crate::config::WarmingSettings;

    fn enabled_settings(interval_secs: u64, duration_secs: u64) -> WarmingSettings {
        WarmingSettings {
            enabled: true,
            interval: Duration::from_secs(interval_secs),
            duration: Duration::from_secs(duration_secs),
            prompt: "Reply OK".to_owned(),
        }
    }

    #[test]
    fn deadline_respects_enabled_window_and_miss_breaker() {
        let mut warming = Warming::new(WarmingSettings::default());
        let t0 = Instant::now();

        warming.record_normal_activity(t0);
        assert_eq!(warming.next_deadline(), None, "disabled warming never arms");

        let mut warming = Warming::new(enabled_settings(60, 180));
        assert_eq!(warming.next_deadline(), None, "no normal activity yet");

        warming.record_normal_activity(t0);
        assert_eq!(warming.next_deadline(), Some(t0 + Duration::from_secs(60)));

        // Advance last_request_at near the end of the active window.
        warming.last_request_at = Some(t0 + Duration::from_secs(120));
        assert_eq!(
            warming.next_deadline(),
            None,
            "deadline at or beyond window end does not fire"
        );

        // Cache miss halts warming until the next normal turn.
        warming.last_request_at = Some(t0);
        warming.finish_active(WarmingOutcome::CacheMiss);
        assert_eq!(warming.next_deadline(), None);

        warming.record_normal_activity(t0 + Duration::from_secs(200));
        assert_eq!(warming.next_deadline(), Some(t0 + Duration::from_secs(260)));
    }

    #[test]
    fn an_absurd_interval_never_overflows_the_instant_arithmetic() {
        let mut warming = Warming::new(WarmingSettings {
            enabled: true,
            interval: Duration::from_secs(u64::MAX),
            duration: Duration::from_secs(u64::MAX),
            prompt: "Reply OK".to_owned(),
        });

        warming.record_normal_activity(Instant::now());

        assert_eq!(
            warming.next_deadline(),
            None,
            "an overflowing deadline must disarm warming instead of panicking"
        );
    }

    #[test]
    fn cache_miss_breaker_handles_reported_and_unreported_usage() {
        // Neither field reported: never a miss.
        assert!(!is_cache_miss(&Usage::default()));

        // Strong hit: read > write.
        assert!(!is_cache_miss(&Usage {
            cache_read_tokens: Some(4_000),
            cache_write_tokens: Some(20),
            ..Usage::default()
        }));

        // Implicit hit with no write field.
        assert!(!is_cache_miss(&Usage {
            cache_read_tokens: Some(3_000),
            cache_write_tokens: None,
            ..Usage::default()
        }));

        // Explicit miss: read < write.
        assert!(is_cache_miss(&Usage {
            cache_read_tokens: Some(100),
            cache_write_tokens: Some(4_000),
            ..Usage::default()
        }));

        // Explicit zero cache read on an implicit-caching route.
        assert!(is_cache_miss(&Usage {
            cache_read_tokens: Some(0),
            cache_write_tokens: None,
            ..Usage::default()
        }));
    }

    #[tokio::test]
    async fn warming_records_attempt_and_usage_and_trips_on_miss() {
        use std::sync::{Arc, Mutex};

        use async_trait::async_trait;
        use dx_core::error::ProviderError;
        use dx_core::event::{AgentEvent, EventEmitter, UsageKind};
        use dx_core::message::Message;
        use dx_core::provider::{
            CachePolicy, FinishReason, ModelInfo, Provider, ProviderEvent, ProviderRequest,
            ProviderStream, ReasoningEffort,
        };
        use futures_util::stream;
        use tokio::sync::mpsc;

        struct FakeProvider {
            usage: Usage,
            seen: Mutex<Vec<ProviderRequest>>,
        }

        #[async_trait]
        impl Provider for FakeProvider {
            async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
                Ok(Vec::new())
            }

            fn stream(&self, request: ProviderRequest) -> ProviderStream {
                self.seen.lock().unwrap().push(request);

                let usage = self.usage.clone();

                Box::pin(stream::iter(vec![
                    Ok(ProviderEvent::TextDelta("OK".to_owned())),
                    Ok(ProviderEvent::Usage(usage)),
                    Ok(ProviderEvent::Finished(FinishReason::Stop)),
                ]))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let paths = crate::state::StatePaths {
            root: dir.path().to_owned(),
            sessions: dir.path().join("sessions"),
            usage: dir.path().join("usage"),
        };
        let journal = Arc::new(
            crate::session::SessionJournal::pending(
                &paths,
                dir.path(),
                Some("openrouter:anthropic/claude-sonnet-5.5".to_owned()),
                dx_core::Mode::Coding,
                ReasoningEffort::Default,
                None,
                None,
            )
            .unwrap(),
        );
        let (emitter, mut event_rx) = EventEmitter::channel();
        let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
        let events = crate::driver::events::Events::new(emitter, ui_tx);

        let provider = Arc::new(FakeProvider {
            usage: Usage {
                input_tokens: Some(5_000),
                output_tokens: Some(2),
                cache_read_tokens: Some(0),
                cache_write_tokens: Some(5_000),
                ..Usage::default()
            },
            seen: Mutex::new(Vec::new()),
        });

        let request = ProviderRequest {
            model: "anthropic/claude-sonnet-5.5".to_owned(),
            system: "sys".to_owned(),
            messages: vec![Message::user_text("hello"), Message::user_text("Reply OK")].into(),
            tools: Vec::new(),
            max_output_tokens: None,
            reasoning: ReasoningEffort::Default,
            reasoning_value: None,
            session_id: Some(journal.id().to_string()),
            cache_policy: CachePolicy::Default,
            measurement: None,
            automatic_retries: true,
        };

        let active = super::spawn_warming(
            "warming-test-1".to_owned(),
            provider.clone(),
            request,
            Some(Arc::clone(&journal)),
            events,
        );

        let outcome = active.task.await.unwrap();

        assert_eq!(outcome, WarmingOutcome::CacheMiss);
        assert_eq!(provider.seen.lock().unwrap().len(), 1);

        let mut saw_warming_usage = false;

        while let Ok(seq) = event_rx.try_recv() {
            if let AgentEvent::UsageRecorded {
                kind,
                cache_write_tokens,
                ..
            } = seq.event
            {
                assert_eq!(kind, UsageKind::Warming);
                assert_eq!(cache_write_tokens, Some(5_000));
                saw_warming_usage = true;
            }
        }

        assert!(saw_warming_usage, "warming must emit UsageKind::Warming");
    }

    #[tokio::test]
    async fn stopping_an_active_warming_request_cancels_it_without_a_request_result() {
        use std::sync::Arc;

        use async_trait::async_trait;
        use dx_core::error::ProviderError;
        use dx_core::event::EventEmitter;
        use dx_core::message::Message;
        use dx_core::provider::{
            CachePolicy, ModelInfo, Provider, ProviderEvent, ProviderRequest, ProviderStream,
            ReasoningEffort,
        };
        use futures_util::stream;
        use tokio::sync::mpsc;

        /// A provider that holds its stream open until the caller drops it.
        struct HangingProvider;

        #[async_trait]
        impl Provider for HangingProvider {
            async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
                Ok(Vec::new())
            }

            fn stream(&self, _request: ProviderRequest) -> ProviderStream {
                Box::pin(stream::pending::<Result<ProviderEvent, ProviderError>>())
            }
        }

        let (emitter, _event_rx) = EventEmitter::channel();
        let (ui_tx, _ui_rx) = mpsc::unbounded_channel();
        let events = crate::driver::events::Events::new(emitter, ui_tx);
        let request = ProviderRequest {
            model: "anthropic/claude-sonnet-5.5".to_owned(),
            system: "sys".to_owned(),
            messages: vec![Message::user_text("hello")].into(),
            tools: Vec::new(),
            max_output_tokens: None,
            reasoning: ReasoningEffort::Default,
            reasoning_value: None,
            session_id: None,
            cache_policy: CachePolicy::Default,
            measurement: None,
            automatic_retries: true,
        };

        let mut warming = Warming::new(WarmingSettings::default());
        warming.active = Some(super::spawn_warming(
            "warming-cancel".to_owned(),
            Arc::new(HangingProvider),
            request,
            None,
            events,
        ));

        assert!(warming.has_active());

        // Must return promptly: the user is typing and the call has no result.
        tokio::time::timeout(Duration::from_secs(5), warming.stop_active())
            .await
            .expect("stop_active cancels a hung warming request");

        assert!(!warming.has_active());
    }
}
