//! The one side request the driver owns and the channel to its panel.
//!
//! A side answer runs outside the agent loop: no message is journaled, no tool
//! is dispatchable, and the only records are the model attempt and its usage,
//! so the spend is accounted for without the text entering the transcript.

use std::sync::Arc;

use dx_core::event::AgentEvent;
use dx_core::journal::{AgentJournal, UsageRecord};
use dx_core::metrics::{MeasurementContext, Outcome, Purpose};
use dx_core::provider::{Provider, ProviderEvent, ProviderRequest};
use dx_core::usage::Usage;
use dx_tui::bridge::{BtwRequestId, BtwUpdate};
use futures_util::StreamExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::Runtime;
use super::events::Events;
use super::frontend::usage_event;
use crate::compose::Session;
use crate::session::SessionId;

/// The answer grows to this many bytes before the tail is dropped; a side
/// answer is a note, not a document, and the panel shows only the end anyway.
const BTW_MAX_BYTES: usize = 64 * 1024;

pub(super) struct SideQuestions {
    namespace: SessionId,
    pub(super) active: Option<SideQuestion>,
    updates: mpsc::UnboundedSender<BtwUpdate>,
}

pub(super) struct SideQuestion {
    id: BtwRequestId,
    cancel: CancellationToken,
    pub(super) task: tokio::task::JoinHandle<()>,
}

impl SideQuestions {
    pub(super) fn new(updates: mpsc::UnboundedSender<BtwUpdate>) -> Self {
        Self {
            namespace: crate::session::new_session_id(),
            active: None,
            updates,
        }
    }

    pub(super) async fn start(
        &mut self,
        id: BtwRequestId,
        provider: Arc<dyn Provider>,
        request: Option<ProviderRequest>,
        journal: Option<Arc<crate::session::SessionJournal>>,
        events: &Events,
        measurement: MeasurementContext,
    ) {
        self.stop().await;

        let Some(mut request) = request else {
            let _ = self.updates.send(BtwUpdate::Failed {
                id,
                message: "this turn has not reached the model yet; try again in a moment"
                    .to_owned(),
            });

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
            events.clone(),
            self.updates.clone(),
        ));
    }

    pub(super) async fn cancel(&mut self, id: BtwRequestId) {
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

/// `TuiCommand::Btw` while the driver is idle.
pub(super) async fn ask(
    session: &mut Session,
    runtime: &mut Runtime,
    id: BtwRequestId,
    question: String,
    events: &Events,
) {
    let request = session.agent.side_request(&session.conversation, &question);
    runtime
        .btw
        .start(
            id,
            session.pinned_provider(),
            Some(request),
            session.journal.clone(),
            events,
            session.agent.measurement_context(),
        )
        .await;
}

/// `TuiCommand::Btw` while a turn is running.
///
/// The conversation is checked out by the running agent, so the side request
/// reads the snapshot the turn published instead.
pub(super) async fn ask_during_turn(
    session: &Session,
    runtime: &mut Runtime,
    id: BtwRequestId,
    question: String,
    journal: Option<Arc<crate::session::SessionJournal>>,
    events: &Events,
) {
    let request = session.agent.side_request_snapshot(&question);
    runtime
        .btw
        .start(
            id,
            session.pinned_provider(),
            request,
            journal,
            events,
            session.agent.measurement_context(),
        )
        .await;
}

/// `TuiCommand::BtwCancel`.
pub(super) async fn cancel(runtime: &mut Runtime, id: BtwRequestId) {
    runtime.btw.cancel(id).await;
}

/// Run one tool-less request outside the agent loop and stream it to the TUI.
fn spawn_side_question(
    id: BtwRequestId,
    request_id: String,
    provider: Arc<dyn Provider>,
    request: ProviderRequest,
    journal: Option<Arc<crate::session::SessionJournal>>,
    events: Events,
    btw_tx: mpsc::UnboundedSender<BtwUpdate>,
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
            events,
            btw_tx,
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
    id: BtwRequestId,
    attempt: dx_core::journal::ModelAttempt,
    provider: Arc<dyn Provider>,
    request: ProviderRequest,
    journal: Option<Arc<crate::session::SessionJournal>>,
    events: Events,
    btw_tx: mpsc::UnboundedSender<BtwUpdate>,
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
            let _ = btw_tx.send(BtwUpdate::Failed {
                id,
                message: format!("could not record the side request attempt: {error}"),
            });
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

                let _ = btw_tx.send(BtwUpdate::Delta {
                    id,
                    answer: answer.clone(),
                });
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

        let emitter = events.agent().scoped(cancel.clone());

        match &journal {
            Some(journal) => match journal.record_usage(&record).await {
                Ok(notifications) => {
                    for event in notifications {
                        emitter.send(event).await;
                    }

                    emitter.send(usage_event(&record)).await;
                }
                Err(error) => {
                    emitter
                        .send(AgentEvent::Error {
                            message: format!("could not record side request usage: {error}"),
                        })
                        .await;
                }
            },
            None => {
                emitter.send(usage_event(&record)).await;
            }
        }
    }

    if cancel.is_cancelled() {
        return (outcome, last_usage);
    }

    let update = if let Some(error) = stream_error {
        BtwUpdate::Failed {
            id,
            message: error.to_string(),
        }
    } else {
        if dropped {
            answer.insert_str(0, "… (earlier part of the answer dropped)\n\n");
        }

        BtwUpdate::Finished { id, answer }
    };
    let _ = btw_tx.send(update);

    (outcome, last_usage)
}
