//! Explicit saved HTML usage reports designed by the active model.
//!
//! The panel freezes one `UsageSnapshotV1` for the selected scope and sends it
//! here on `R`. This module builds a bounded, private prompt from that snapshot,
//! sends one tool-free request to the currently selected model without
//! automatic retries, accounts for it as report generation, renders the model's
//! declarative layout locally, and saves the HTML atomically under the state
//! `reports/` directory. It never touches the conversation or creates a turn.

use std::sync::Arc;

use dx_core::error::ProviderError;
use dx_core::event::UsageKind;
use dx_core::journal::{AgentJournal, ModelAttempt, UsageRecord};
use dx_core::metrics::{
    MeasurementContext, Outcome, Purpose, UsageScope, UsageSnapshotV1, flush_sink,
};
use dx_core::provider::{CachePolicy, Provider, ProviderEvent, ProviderRequest, ReasoningEffort};
use dx_core::usage::Usage;
use dx_tui::bridge::{UiControl, UsageReportState};
use futures_util::StreamExt;
use tokio_util::sync::CancellationToken;

use super::events::Events;
use super::frontend::usage_event;
use crate::compose::Session;
use crate::metrics::report::{
    MAX_REPORT_LAYOUT_BYTES, REPORT_MAX_OUTPUT_TOKENS, ReportError, ReportLayoutV1, ReportPrompt,
    build_report_prompt, publish_report, render_report,
};
use crate::session::{SessionId, SessionJournal};
use crate::state::StatePaths;

/// One explicit saved-report request from the usage panel.
pub(super) struct ReportRequest {
    pub(super) panel_generation: u64,
    pub(super) request_generation: u64,
    pub(super) scope: UsageScope,
    pub(super) snapshot: Box<UsageSnapshotV1>,
}

struct ActiveReport {
    panel_generation: u64,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

/// Owns the one in-flight saved-report request for the driver.
pub(super) struct Reports {
    namespace: SessionId,
    seq: u64,
    active: Option<ActiveReport>,
}

impl Reports {
    pub(super) fn new() -> Self {
        Self {
            namespace: crate::session::new_session_id(),
            seq: 0,
            active: None,
        }
    }

    /// Start one report generation for the panel's frozen snapshot.
    pub(super) async fn start(
        &mut self,
        session: &Session,
        paths: &StatePaths,
        request: ReportRequest,
        events: &Events,
    ) {
        self.stop().await;

        let ReportRequest {
            panel_generation,
            request_generation,
            scope,
            snapshot,
        } = request;

        if snapshot.scope != scope {
            publish(
                events,
                panel_generation,
                request_generation,
                &scope,
                UsageReportState::Failed {
                    message: "the usage snapshot does not match the selected scope".to_owned(),
                },
            );

            return;
        }

        let prompt = match build_report_prompt(&snapshot) {
            Ok(prompt) => prompt,
            Err(error) => {
                publish(
                    events,
                    panel_generation,
                    request_generation,
                    &scope,
                    report_error_state(&error),
                );

                return;
            }
        };

        let model = session.agent.model().trim().to_owned();

        if model.is_empty() {
            publish(
                events,
                panel_generation,
                request_generation,
                &scope,
                UsageReportState::Failed {
                    message: "no model is selected: choose one with /model before saving a report"
                        .to_owned(),
                },
            );

            return;
        }

        self.seq = self.seq.saturating_add(1);
        let request_id = format!("report-{}-{}", self.namespace, self.seq);
        let job = ReportJob {
            request_id,
            provider: session.pinned_provider(),
            model,
            prompt,
            snapshot,
            paths: paths.clone(),
            journal: session.journal.clone(),
            measurement: session.agent.measurement_context(),
            events: events.clone(),
        };

        publish(
            events,
            panel_generation,
            request_generation,
            &scope,
            UsageReportState::Generating,
        );

        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let status_events = events.clone();
        let task_scope = scope.clone();
        let task = tokio::spawn(async move {
            let state = run_report(job, task_cancel).await;

            publish(
                &status_events,
                panel_generation,
                request_generation,
                &task_scope,
                state,
            );
        });

        self.active = Some(ActiveReport {
            panel_generation,
            cancel,
            task,
        });
    }

    /// Cancel the in-flight report for one panel generation, if it is still
    /// active.
    pub(super) async fn cancel(&mut self, panel_generation: u64) {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.panel_generation == panel_generation)
        {
            self.stop().await;
        }
    }

    /// Cancel and await any in-flight report, accounting for observed usage
    /// before the driver shuts down or switches sessions.
    pub(super) async fn stop(&mut self) {
        if let Some(active) = self.active.take() {
            active.cancel.cancel();

            if active.task.await.is_err() {
                tracing::warn!("report task failed");
            }
        }
    }
}

struct ReportJob {
    request_id: String,
    provider: Arc<dyn Provider>,
    model: String,
    prompt: ReportPrompt,
    snapshot: Box<UsageSnapshotV1>,
    paths: StatePaths,
    journal: Option<Arc<SessionJournal>>,
    measurement: MeasurementContext,
    events: Events,
}

async fn run_report(job: ReportJob, cancel: CancellationToken) -> UsageReportState {
    if cancel.is_cancelled() {
        return UsageReportState::Cancelled;
    }

    let ReportJob {
        request_id,
        provider,
        model,
        prompt,
        snapshot,
        paths,
        journal,
        measurement,
        events,
    } = job;
    let tracker = measurement.start_request(
        request_id.clone(),
        model.clone(),
        Purpose::Report,
        None,
        None,
    );
    let sink = tracker.sink();
    let messages = prompt.messages();
    let attempt = ModelAttempt {
        request_id: request_id.clone(),
        model: model.clone(),
        agent: "root".to_owned(),
        step: 0,
        max_output_tokens: Some(REPORT_MAX_OUTPUT_TOKENS),
        message_count: messages.len(),
    };

    if let Some(journal) = &journal {
        if let Err(error) = journal.record_model_attempt(&attempt).await {
            tracker.finish(Outcome::Error, None);
            flush_sink(sink).await;

            return UsageReportState::Failed {
                message: format!("could not record the report request attempt: {error}"),
            };
        }

        if let Err(error) = journal.sync().await {
            tracker.finish(Outcome::Error, None);
            flush_sink(sink).await;

            return UsageReportState::Failed {
                message: format!("could not record the report request attempt: {error}"),
            };
        }
    }

    if cancel.is_cancelled() {
        tracker.finish(Outcome::Cancelled, None);
        flush_sink(sink).await;

        return UsageReportState::Cancelled;
    }

    let request = ProviderRequest {
        model: model.clone(),
        system: prompt.system,
        messages,
        tools: Vec::new(),
        max_output_tokens: Some(REPORT_MAX_OUTPUT_TOKENS),
        reasoning: ReasoningEffort::Default,
        reasoning_value: None,
        session_id: None,
        cache_policy: CachePolicy::Disable,
        automatic_retries: false,
        measurement: Some(Arc::clone(&tracker)),
    };

    let mut stream = provider.stream(request);
    let mut text = String::new();
    let mut last_usage: Option<Usage> = None;
    let mut stream_error: Option<ProviderError> = None;
    let mut oversized = false;
    let mut cancelled = false;

    loop {
        let next = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                cancelled = true;
                break;
            }
            next = stream.next() => next,
        };
        let Some(item) = next else {
            break;
        };

        match item {
            Ok(ProviderEvent::TextDelta(delta)) => {
                tracker.observe_delta(&delta);

                if text.len().saturating_add(delta.len()) > MAX_REPORT_LAYOUT_BYTES {
                    oversized = true;
                    break;
                }

                text.push_str(&delta);
            }
            Ok(ProviderEvent::ReasoningDelta(delta)) => tracker.observe_delta(&delta),
            Ok(ProviderEvent::Usage(usage)) => last_usage = Some(usage),
            Ok(_) => {}
            Err(error) => {
                stream_error = Some(error);
                break;
            }
        }
    }
    drop(stream);

    let metric_outcome = if cancelled {
        Outcome::Cancelled
    } else if let Some(error) = &stream_error {
        if matches!(error.unclassified(), ProviderError::Cancelled) {
            Outcome::Cancelled
        } else {
            Outcome::Error
        }
    } else if oversized {
        Outcome::Error
    } else {
        Outcome::Ok
    };
    tracker.finish(metric_outcome, last_usage.as_ref());

    let mut status = if cancelled {
        Some(UsageReportState::Cancelled)
    } else if let Some(error) = stream_error {
        Some(provider_error_state(&error))
    } else if oversized {
        Some(UsageReportState::Failed {
            message: format!(
                "model returned a report layout larger than {MAX_REPORT_LAYOUT_BYTES} bytes"
            ),
        })
    } else {
        None
    };

    // Account for observed usage even on cancellation or stream error, like
    // other side requests. A model response that fails local validation was
    // still a completed provider request.
    if let Some(usage) = last_usage {
        let record = UsageRecord {
            request_id: request_id.clone(),
            model: model.clone(),
            agent: "root".to_owned(),
            kind: UsageKind::Report.as_str().to_owned(),
            usage,
        };

        match &journal {
            Some(journal) => match journal.record_usage(&record).await {
                Ok(()) => events.send(usage_event(&record)),
                Err(error) => {
                    if status.is_none() {
                        status = Some(UsageReportState::Failed {
                            message: format!("could not record the report request usage: {error}"),
                        });
                    }
                }
            },
            None => events.send(usage_event(&record)),
        }
    }

    let status = match status {
        Some(status) => status,
        None => save_report(&snapshot, &text, &paths, &cancel),
    };

    flush_sink(sink).await;

    status
}

fn save_report(
    snapshot: &UsageSnapshotV1,
    response: &str,
    paths: &StatePaths,
    cancel: &CancellationToken,
) -> UsageReportState {
    let layout = match ReportLayoutV1::parse(response) {
        Ok(layout) => layout,
        Err(error) => return report_error_state(&error),
    };
    let html = match render_report(snapshot, &layout) {
        Ok(html) => html,
        Err(error) => return report_error_state(&error),
    };

    match publish_report(paths, &html, cancel) {
        Ok(path) => UsageReportState::Saved {
            path: path.display().to_string(),
        },
        Err(error) => report_error_state(&error),
    }
}

fn publish(
    events: &Events,
    panel_generation: u64,
    request_generation: u64,
    scope: &UsageScope,
    state: UsageReportState,
) {
    events.control(UiControl::UsageReport {
        panel_generation,
        request_generation,
        scope: scope.clone(),
        state,
    });
}

fn report_error_state(error: &ReportError) -> UsageReportState {
    match error {
        ReportError::Cancelled => UsageReportState::Cancelled,
        ReportError::UnsupportedSnapshotVersion(version) => UsageReportState::Failed {
            message: format!("unsupported usage snapshot version {version}"),
        },
        ReportError::UnsupportedLayoutVersion(version) => UsageReportState::Failed {
            message: format!("model returned unsupported report layout version {version}"),
        },
        ReportError::PromptTooLarge { bytes, limit } => UsageReportState::Failed {
            message: format!(
                "the frozen snapshot prompt is {bytes} bytes, over the {limit}-byte report limit"
            ),
        },
        ReportError::LayoutTooLarge { bytes, limit } => UsageReportState::Failed {
            message: format!(
                "model returned a {bytes}-byte report layout, over the {limit}-byte limit"
            ),
        },
        ReportError::InvalidLayoutJson(_) => UsageReportState::Failed {
            message: "model returned invalid report layout JSON".to_owned(),
        },
        ReportError::InvalidLayout(detail) => UsageReportState::Failed {
            message: format!("model returned an invalid report layout: {detail}"),
        },
        ReportError::ReportsDirectory(_)
        | ReportError::CreateFile(_)
        | ReportError::Write(_)
        | ReportError::Publish(_)
        | ReportError::SyncDirectory(_) => UsageReportState::Failed {
            message: format!("could not save the report: {error}"),
        },
        ReportError::NameExhausted => UsageReportState::Failed {
            message: "could not choose a unique report file name".to_owned(),
        },
    }
}

fn provider_error_state(error: &ProviderError) -> UsageReportState {
    match error.unclassified() {
        ProviderError::Cancelled => UsageReportState::Cancelled,
        ProviderError::MissingCredentials => UsageReportState::Failed {
            message:
                "no credential is configured for the selected route; run /login before saving a report"
                    .to_owned(),
        },
        ProviderError::Auth(_) => UsageReportState::Failed {
            message: "provider authentication failed for the report request".to_owned(),
        },
        ProviderError::UnsupportedModel(_) => UsageReportState::Failed {
            message: "the selected model is not available for the report request".to_owned(),
        },
        ProviderError::RateLimited { .. } => UsageReportState::Failed {
            message: "provider rate limited the report request".to_owned(),
        },
        ProviderError::PaymentRequired { .. } => UsageReportState::Failed {
            message: "provider payment required for the report request".to_owned(),
        },
        ProviderError::Upstream { status, .. } => UsageReportState::Failed {
            message: format!("provider returned HTTP {status} for the report request"),
        },
        ProviderError::Transport(_) => UsageReportState::Failed {
            message: "transport error while generating the report".to_owned(),
        },
        ProviderError::MalformedStream(_) => UsageReportState::Failed {
            message: "provider returned a malformed report response".to_owned(),
        },
        ProviderError::IncompleteStream(_) => UsageReportState::Failed {
            message: "provider stream ended before the report was complete".to_owned(),
        },
        ProviderError::StreamFailure { .. } => UsageReportState::Failed {
            message: "provider stream failed while generating the report".to_owned(),
        },
        ProviderError::MalformedToolCall { .. }
        | ProviderError::Other(_)
        | ProviderError::Classified(..) => UsageReportState::Failed {
            message: "provider could not generate the report".to_owned(),
        },
    }
}
