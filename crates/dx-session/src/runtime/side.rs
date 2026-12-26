//! The one `/btw` side request the session owns and its latest-value updates.
//!
//! A side answer runs outside the agent loop: no message is journaled, no tool
//! is dispatchable, and the only records are the model attempt and its usage,
//! so spend is accounted for without the text entering the transcript.

use std::sync::Arc;

use dx_core::event::AgentEvent;
use dx_core::journal::{AgentJournal, UsageRecord};
use dx_core::metrics::{MeasurementContext, Outcome, Purpose};
use dx_core::provider::{Provider, ProviderEvent, ProviderRequest};
use dx_core::usage::Usage;
use futures_util::StreamExt;
use tokio_util::sync::CancellationToken;

use super::requests::SideAnswerUpdate;
use super::stream::{Origin, Publisher};
use super::subscriptions::WatchHub;
use crate::compose::Session;
use crate::session::SessionId;

/// The answer grows to this many bytes before the tail is dropped; a side
/// answer is a note, not a document, and the panel shows only the end anyway.
const BTW_MAX_BYTES: usize = 64 * 1024;

pub(super) struct SideQuestions {
    namespace: SessionId,
    pub(super) active: Option<SideQuestion>,
    publisher: Publisher,
    watches: Arc<WatchHub>,
}

pub(super) struct SideQuestion {
    id: u64,
    cancel: CancellationToken,
    pub(super) task: tokio::task::JoinHandle<()>,
}

impl SideQuestions {
    pub(super) fn new(publisher: Publisher, watches: Arc<WatchHub>) -> Self {
        Self {
            namespace: crate::session::new_session_id(),
            active: None,
            publisher,
            watches,
        }
    }

    pub(super) async fn start(
        &mut self,
        id: u64,
        provider: Arc<dyn Provider>,
        request: Option<ProviderRequest>,
        journal: Option<Arc<crate::session::SessionJournal>>,
        measurement: MeasurementContext,
    ) {
        self.stop().await;

        let Some(mut request) = request else {
            self.watches.publish_btw(Some(SideAnswerUpdate::Failed {
                id,
                message: "this turn has not reached the model yet; try again in a moment"
                    .to_owned(),
            }));

            return;
        };
        let request_id = format!("btw-{}-{id}", self.namespace);
        let tracker = measurement.start_request(
            request_id.clone(),
            request.model.clone(),
            Purpose::Btw,
            None,
            None,
        );

        request.measurement = Some(Arc::clone(&tracker));

        self.active = Some(spawn_side_question(
            id,
            request_id,
            provider,
            request,
            journal,
            self.publisher.clone(),
            Arc::clone(&self.watches),
        ));
    }

    pub(super) async fn cancel(&mut self, id: u64) {
        if self.active.as_ref().is_some_and(|side| side.id == id) {
            self.stop().await;
        }
    }

    pub(super) async fn stop(&mut self) {
        if let Some(side) = self.active.take() {
            side.cancel.cancel();

            // Do not tear down or rebind the session before the task has
            // dropped the provider stream and accounted for observed usage.
            if let Err(_error) = side.task.await {
                tracing::warn!("side request task failed");
            }
        }
    }
}

/// Start one side request from an idle session's live conversation.
pub(super) async fn ask_idle(
    btw: &mut SideQuestions,
    session: &Session,
    id: u64,
    question: String,
) {
    let request = session.agent.side_request(&session.conversation, &question);
    btw.start(
        id,
        session.pinned_provider(),
        Some(request),
        session.journal.clone(),
        session.agent.measurement_context(),
    )
    .await;
}

/// Start one side request while a turn owns the live conversation.
pub(super) async fn ask_during_turn(
    btw: &mut SideQuestions,
    session: &Session,
    id: u64,
    question: String,
) {
    let request = session.agent.side_request_snapshot(&question);
    btw.start(
        id,
        session.pinned_provider(),
        request,
        session.journal.clone(),
        session.agent.measurement_context(),
    )
    .await;
}

fn spawn_side_question(
    id: u64,
    request_id: String,
    provider: Arc<dyn Provider>,
    request: ProviderRequest,
    journal: Option<Arc<crate::session::SessionJournal>>,
    publisher: Publisher,
    watches: Arc<WatchHub>,
) -> SideQuestion {
    let attempt = dx_core::journal::ModelAttempt {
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
        let (outcome, usage) = run_side_question(
            id,
            attempt,
            provider,
            request,
            journal,
            publisher,
            watches,
            task_cancel,
        )
        .await;

        if let Some(tracker) = &tracker {
            tracker.finish(outcome, usage.as_ref());
        }

        let sink = tracker.as_ref().and_then(|tracker| tracker.sink());

        dx_core::metrics::flush_sink(sink).await;
    });

    SideQuestion { id, cancel, task }
}

#[allow(clippy::too_many_arguments)]
async fn run_side_question(
    id: u64,
    attempt: dx_core::journal::ModelAttempt,
    provider: Arc<dyn Provider>,
    request: ProviderRequest,
    journal: Option<Arc<crate::session::SessionJournal>>,
    publisher: Publisher,
    watches: Arc<WatchHub>,
    cancel: CancellationToken,
) -> (Outcome, Option<Usage>) {
    if cancel.is_cancelled() {
        return (Outcome::Cancelled, None);
    }

    if let Some(journal) = &journal
        && let Err(error) = journal
            .append_durable(crate::session::JournalRecord::ModelAttempt(attempt.clone()))
            .await
    {
        if !cancel.is_cancelled() {
            watches.publish_btw(Some(SideAnswerUpdate::Failed {
                id,
                message: format!("could not record the side request attempt: {error}"),
            }));
        }

        return (Outcome::Error, None);
    }

    if cancel.is_cancelled() {
        return (Outcome::Cancelled, None);
    }

    let tracker = request.measurement.clone();
    let mut stream = provider.stream(request);
    let mut answer = String::new();
    let mut last_usage = None;
    let mut dropped = false;

    let stream_error = loop {
        let next = tokio::select! {
            biased;
            () = cancel.cancelled() => break None,
            next = stream.next() => next,
        };

        let Some(item) = next else { break None };

        match item {
            Ok(ProviderEvent::TextDelta(delta)) => {
                if let Some(tracker) = &tracker {
                    tracker.observe_delta(&delta);
                }
                answer.push_str(&delta);

                // The panel shows the end of the answer, so the cap drops
                // the oldest bytes rather than refusing new ones.
                if answer.len() > BTW_MAX_BYTES {
                    let cut = answer.len() - BTW_MAX_BYTES;
                    let cut = (0..=cut)
                        .rev()
                        .find(|index| answer.is_char_boundary(*index))
                        .unwrap_or(0);

                    answer.drain(..cut);
                    dropped = true;
                }

                watches.publish_btw(Some(SideAnswerUpdate::Delta {
                    id,
                    answer: answer.clone(),
                }));
            }
            Ok(ProviderEvent::ReasoningDelta(delta)) => {
                if let Some(tracker) = &tracker {
                    tracker.observe_delta(&delta);
                }
            }
            Ok(ProviderEvent::Usage(usage)) => last_usage = Some(usage),
            Ok(_) => {}
            Err(error) => break Some(error),
        }
    };
    drop(stream);

    let outcome = if cancel.is_cancelled() {
        Outcome::Cancelled
    } else {
        match &stream_error {
            None => Outcome::Ok,
            Some(dx_core::ProviderError::Cancelled) => Outcome::Cancelled,
            Some(_) => Outcome::Error,
        }
    };

    // EOF, errors, and cancellation all account for the last report the
    // task actually observed. Cancellation must not interrupt this write.
    if let Some(usage) = last_usage.clone() {
        let record = UsageRecord {
            request_id: attempt.request_id,
            model: attempt.model,
            agent: attempt.agent,
            kind: "btw".to_owned(),
            usage,
        };

        let scoped = publisher.scoped(publisher.epoch(), None, Origin::Root);

        match &journal {
            Some(journal) => match journal.record_usage(&record).await {
                Ok(notifications) => {
                    for event in notifications {
                        let _ = scoped.publish_agent(event, &cancel).await;
                    }

                    let _ = scoped
                        .publish_agent(AgentEvent::from(&record), &cancel)
                        .await;
                }
                Err(error) => {
                    let _ = scoped
                        .publish_agent(
                            AgentEvent::Error {
                                message: format!("could not record side request usage: {error}"),
                            },
                            &cancel,
                        )
                        .await;
                }
            },
            None => {
                let _ = scoped
                    .publish_agent(AgentEvent::from(&record), &cancel)
                    .await;
            }
        }
    }

    if cancel.is_cancelled() {
        return (outcome, last_usage);
    }

    let update = if let Some(error) = stream_error {
        SideAnswerUpdate::Failed {
            id,
            message: error.to_string(),
        }
    } else {
        if dropped {
            answer.insert_str(0, "… (earlier part of the answer dropped)\n\n");
        }

        SideAnswerUpdate::Finished { id, answer }
    };
    watches.publish_btw(Some(update));

    (outcome, last_usage)
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use dx_core::event::{AgentEvent, UsageKind};
    use dx_core::metrics::MeasurementContext;
    use dx_core::provider::{Provider, ProviderRequest};
    use dx_core::usage::Usage;
    use dx_core::{Message, Mode, ProviderError, ProviderStream, ReasoningEffort};
    use std::sync::Arc;

    use super::SideQuestions;
    use crate::runtime::requests::SideAnswerUpdate;
    use crate::runtime::stream::{EventKind, Publisher};
    use crate::runtime::subscriptions::WatchHub;
    use crate::session::{JournalRecord, SessionJournal};

    struct ScriptedSideProvider(std::sync::Mutex<Option<ProviderStream>>);

    #[async_trait]
    impl Provider for ScriptedSideProvider {
        async fn list_models(&self) -> Result<Vec<dx_core::ModelInfo>, ProviderError> {
            unreachable!("side answers do not discover models");
        }

        fn stream(&self, request: ProviderRequest) -> ProviderStream {
            assert!(request.tools.is_empty());
            self.0.lock().unwrap().take().expect("one side dispatch")
        }
    }

    struct NotifyOnDrop(Arc<tokio::sync::Notify>);

    impl Drop for NotifyOnDrop {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }

    async fn check_side_usage(tokens: &[u64], cancel: bool) {
        use dx_core::ProviderEvent;
        use std::task::Poll;

        let temp = tempfile::tempdir().unwrap();
        let paths = crate::state::StatePaths {
            root: temp.path().to_owned(),
            sessions: temp.path().join("sessions"),
            usage: temp.path().join("usage"),
        };
        let journal = Arc::new(
            SessionJournal::pending(
                &paths,
                temp.path(),
                Some("openrouter:test/model".into()),
                Mode::Coding,
                ReasoningEffort::Default,
                None,
                None,
            )
            .unwrap(),
        );
        let mut script = tokens
            .iter()
            .map(|count| {
                Ok(ProviderEvent::Usage(Usage {
                    input_tokens: Some(*count),
                    ..Default::default()
                }))
            })
            .collect::<Vec<_>>();
        if !cancel {
            script.push(Err(ProviderError::Transport("side stream failed".into())));
        }
        let mut script = script.into_iter();
        let pending = Arc::new(tokio::sync::Notify::new());
        let dropped = Arc::new(tokio::sync::Notify::new());
        let stream_pending = Arc::clone(&pending);
        let guard = NotifyOnDrop(Arc::clone(&dropped));
        let stream = futures_util::stream::poll_fn(move |_| {
            let _guard = &guard;
            match script.next() {
                Some(item) => Poll::Ready(Some(item)),
                None => {
                    stream_pending.notify_one();
                    Poll::Pending
                }
            }
        });
        let provider = Arc::new(ScriptedSideProvider(std::sync::Mutex::new(Some(Box::pin(
            stream,
        )))));
        let (publisher, mut event_rx) = Publisher::open(8);
        let watches = Arc::new(WatchHub::new(publisher.epoch()));
        let btw_watch = watches.subscribe_btw();
        let mut sides = SideQuestions::new(publisher, watches);
        let id = 3;
        let request = ProviderRequest {
            model: "test/model".into(),
            system: String::new(),
            messages: Arc::new(vec![Message::user_text("side question")]),
            tools: Vec::new(),
            supports_parallel_tool_calls: None,
            max_output_tokens: None,
            reasoning: ReasoningEffort::Default,
            reasoning_value: None,
            session_id: Some(journal.id().to_string()),
            cache_policy: dx_core::CachePolicy::Default,
            automatic_retries: true,
            measurement: None,
        };
        sides
            .start(
                id,
                provider,
                Some(request),
                Some(Arc::clone(&journal)),
                MeasurementContext::default(),
            )
            .await;

        let timeout = std::time::Duration::from_secs(5);
        if cancel {
            tokio::time::timeout(timeout, pending.notified())
                .await
                .unwrap();
            assert_eq!(
                journal.barriers_for_test(),
                1,
                "attempt durable before dispatch"
            );
            tokio::time::timeout(timeout, sides.cancel(id))
                .await
                .unwrap();
        } else {
            tokio::time::timeout(timeout, sides.active.take().unwrap().task)
                .await
                .unwrap()
                .unwrap();
        }
        tokio::time::timeout(timeout, dropped.notified())
            .await
            .unwrap();

        let records = std::fs::read_to_string(paths.journal_path(journal.id().as_str())).unwrap();
        let mut attempts = Vec::new();
        let mut usage = Vec::new();
        for line in records.lines() {
            match serde_json::from_str::<JournalRecord>(line).unwrap() {
                JournalRecord::Header { .. } | JournalRecord::Settings { .. } => {}
                JournalRecord::ModelAttempt(attempt) => attempts.push(attempt),
                JournalRecord::Usage { record } => usage.push(record),
                other => panic!("unexpected side request record: {other:?}"),
            }
        }
        assert_eq!(attempts.len(), 1);
        assert_eq!(usage.len(), usize::from(!tokens.is_empty()));
        let mut emitted = Vec::new();
        while let Ok(record) = event_rx.try_recv() {
            if let EventKind::Agent { event, .. } = record.kind
                && let AgentEvent::UsageRecorded {
                    request_id,
                    kind,
                    input_tokens,
                    ..
                } = *event
            {
                emitted.push((request_id, kind, input_tokens));
            }
        }
        if let Some(record) = usage.first() {
            assert_eq!(record.request_id, attempts[0].request_id);
            assert_eq!(record.kind, "btw");
            assert_eq!(record.usage.input_tokens, tokens.last().copied());
            assert_eq!(
                emitted,
                vec![(
                    record.request_id.clone(),
                    UsageKind::Btw,
                    tokens.last().copied()
                )]
            );
        } else {
            assert!(emitted.is_empty());
        }
        if !cancel {
            assert!(
                matches!(
                    btw_watch.borrow().value.clone(),
                    Some(SideAnswerUpdate::Failed { id: 3, message })
                        if message.contains("side stream failed")
                ),
                "{:?}",
                btw_watch.borrow().value
            );
        } else {
            assert!(
                btw_watch.borrow().value.is_none(),
                "a cancelled side request publishes no terminal panel update"
            );
        }
    }

    #[tokio::test]
    async fn side_usage_survives_stream_error() {
        check_side_usage(&[7], false).await;
    }

    #[tokio::test]
    async fn side_usage_survives_cancellation_and_uses_the_latest_report() {
        check_side_usage(&[3, 9], true).await;
    }

    #[tokio::test]
    async fn side_cancellation_before_usage_does_not_invent_it() {
        check_side_usage(&[], true).await;
    }

    #[tokio::test]
    async fn an_undispatched_turn_fails_the_matching_side_panel() {
        let (publisher, _events) = Publisher::open(8);
        let watches = Arc::new(WatchHub::new(publisher.epoch()));
        let btw_watch = watches.subscribe_btw();
        let mut sides = SideQuestions::new(publisher, watches);

        sides
            .start(
                7,
                Arc::new(dx_core::UnavailableProvider),
                None,
                None,
                MeasurementContext::default(),
            )
            .await;

        assert!(matches!(
            btw_watch.borrow().value.clone(),
            Some(SideAnswerUpdate::Failed { id: 7, message })
                if message.contains("has not reached the model")
        ));
    }
}
