//! Model discovery and selection.
//!
//! The catalog fetch runs off the main loop and publishes what the picker and
//! the context footer show. A credential change, a session switch, and an
//! ordinary `/model` all end up here, because they all change what the next
//! request may use.

use dx_core::event::AgentEvent;
use dx_core::provider::ReasoningEffort;
use dx_tui::bridge::{CatalogSnapshot, ModelRow, UiControl};
use tokio::sync::{oneshot, watch};

use super::Runtime;
use super::events::Events;
use super::lifecycle::Lifecycle;
use crate::compose::Session;
use crate::providers::Catalog;

/// Catalog failure text shown while no credential is configured.
pub(super) const NOT_CONNECTED: &str = "not connected; run /login";

/// The catalog fetch currently in flight, plus the channel that publishes it.
///
/// A credential change replaces the whole thing: aborting the old task and
/// dropping its receiver guarantees a stale result from the previous provider
/// can never be published against the new one.
pub(super) struct CatalogRun {
    pub(super) gated: bool,
    pub(super) generation: u64,
    task: Option<tokio::task::JoinHandle<()>>,
    pub(super) result: Option<oneshot::Receiver<Result<Catalog, String>>>,
    snapshot_tx: watch::Sender<CatalogSnapshot>,
}

impl CatalogRun {
    pub(super) fn new(snapshot_tx: watch::Sender<CatalogSnapshot>) -> Self {
        Self {
            gated: false,
            generation: 0,
            task: None,
            result: None,
            snapshot_tx,
        }
    }

    /// Show the picker a fetch that is about to start.
    pub(super) fn publish_pending(&self) {
        let _ = self.snapshot_tx.send(CatalogSnapshot::Pending);
    }

    /// Abort the fetch in flight, if any, and forget its result channel.
    pub(super) fn abort(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }

        self.result = None;
        self.gated = false;
        self.generation += 1;
    }

    /// Fetch the catalog for the session's current providers.
    ///
    /// The routing handle is shared, so the task does not borrow the session;
    /// the result arrives on a one-shot channel the loop can poll alongside
    /// commands.
    pub(super) fn restart(&mut self, session: &Session) {
        self.abort();

        let (result_tx, result_rx) = oneshot::channel();
        let refresh = crate::compose::start_catalog(
            session,
            tokio::time::Instant::now() + session.catalog_timeout,
        );

        self.gated = !session.catalog_warm();
        self.result = Some(result_rx);
        self.task = Some(tokio::spawn(async move {
            let result = refresh.await;

            let _ = result_tx.send(result);
        }));
    }

    pub(super) async fn finish(
        &mut self,
        session: &mut Session,
        result: Result<Catalog, String>,
        lifecycle: &Lifecycle,
        events: &Events,
    ) {
        self.result = None;
        self.gated = false;
        self.task = None;
        self.generation += 1;

        publish_catalog(session, result, &self.snapshot_tx, lifecycle, events).await;
        lifecycle.publish_context(session);
    }

    pub(super) async fn apply_ready(
        &mut self,
        session: &mut Session,
        lifecycle: &Lifecycle,
        events: &Events,
    ) {
        let Some(receiver) = self.result.as_mut() else {
            return;
        };
        match receiver.try_recv() {
            Ok(result) => self.finish(session, result, lifecycle, events).await,
            Err(oneshot::error::TryRecvError::Closed) => {
                self.finish(
                    session,
                    Err("the model catalog task stopped unexpectedly".into()),
                    lifecycle,
                    events,
                )
                .await
            }
            Err(oneshot::error::TryRecvError::Empty) => {}
        }
    }

    /// Report a session that cannot fetch a catalog at all.
    pub(super) fn publish_unauthenticated(&mut self, session: &mut Session, lifecycle: &Lifecycle) {
        self.abort();
        let _ = session.apply_catalog(Err(NOT_CONNECTED.to_owned()));
        let _ = self.snapshot_tx.send(CatalogSnapshot::Failed {
            message: NOT_CONNECTED.to_owned(),
        });
        lifecycle.publish_context(session);
    }
}

pub(super) fn catalog_task_stopped(_: oneshot::error::RecvError) -> Result<Catalog, String> {
    Err("the model catalog task stopped unexpectedly".into())
}

/// Show the catalog the session already cached, before the network result.
pub(super) async fn seed_catalog(
    session: &mut Session,
    catalog: &CatalogRun,
    lifecycle: &Lifecycle,
    events: &Events,
) {
    session.seed_catalog().await;
    if !session.model_catalog.is_empty() {
        let models = session
            .model_catalog
            .iter()
            .map(|model| {
                ModelRow::new(model.id.clone(), model.provider.clone())
                    .with_name(model.name.clone())
            })
            .collect();
        let _ = catalog.snapshot_tx.send(CatalogSnapshot::Loaded { models });
    } else {
        let _ = catalog.snapshot_tx.send(CatalogSnapshot::Pending);
    }
    lifecycle.publish_reasoning(session);
    lifecycle.publish_context(session);
    events.control(UiControl::ModelChanged {
        model: session.agent.model().to_owned(),
        supports_reasoning: session.agent.supports_reasoning(),
    });
    events.control(UiControl::ReasoningEffortChanged {
        effort: session.agent.reasoning_effort(),
    });
}

async fn publish_catalog(
    session: &mut Session,
    result: Result<Catalog, String>,
    catalog_tx: &watch::Sender<CatalogSnapshot>,
    lifecycle: &Lifecycle,
    events: &Events,
) {
    match result {
        Ok(catalog) => {
            let model_rows = catalog
                .models
                .iter()
                .map(|model| {
                    ModelRow::new(model.id.clone(), model.provider.clone())
                        .with_name(model.name.clone())
                })
                .collect::<Vec<_>>();

            // A provider whose catalog failed is reported and its models are
            // simply absent; the other provider's models still work.
            for warning in &catalog.warnings {
                tracing::warn!(target: "dx::driver", "provider catalog unavailable");
                events
                    .send(AgentEvent::Warning {
                        message: warning.clone(),
                    })
                    .await;
            }

            match session.apply_catalog(Ok(catalog)) {
                Ok(Some(message)) => {
                    tracing::warn!(target: "dx::driver", "model metadata warning");
                    events.send(AgentEvent::Warning { message }).await;
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(
                        target: "dx::driver",
                        "model metadata was loaded but could not be applied"
                    );
                    events.send(AgentEvent::Warning {
                        message: format!(
                            "model metadata loaded, but its limits could not be applied: {error}"
                        ),
                    }).await;
                }
            }

            // Metadata can change the selected model's capabilities and may
            // reset an unsupported reasoning effort. Publish both so the UI
            // never keeps a stale capability or effort.
            events.control(UiControl::ModelChanged {
                model: session.agent.model().to_owned(),
                supports_reasoning: session.agent.supports_reasoning(),
            });
            events.control(UiControl::ReasoningEffortChanged {
                effort: session.agent.reasoning_effort(),
            });

            let _ = catalog_tx.send(CatalogSnapshot::Loaded { models: model_rows });
            lifecycle.publish_reasoning(session);
        }
        Err(message) => {
            let _ = session.apply_catalog(Err(message.clone()));
            tracing::warn!(
                target: "dx::driver",
                "could not load model metadata; using configured fallback limits"
            );
            let _ = catalog_tx.send(CatalogSnapshot::Failed { message });
        }
    }
}

/// `TuiCommand::SelectModel`: apply the picker's model.
pub(super) async fn select(
    session: &mut Session,
    runtime: &Runtime,
    model: &ModelRow,
    events: &Events,
) {
    apply_model(session, model, events, &runtime.lifecycle).await;
}

/// `TuiCommand::SetReasoningEffort`: apply the picker's level.
pub(super) async fn set_effort(session: &mut Session, effort: ReasoningEffort, events: &Events) {
    apply_reasoning(session, effort, events).await;
}

pub(super) async fn apply_model(
    session: &mut Session,
    model: &ModelRow,
    events: &Events,
    lifecycle: &Lifecycle,
) {
    if let Err(error) = session.select_model_from_row(&model.id, model.provider.as_deref()) {
        events
            .send(AgentEvent::Error {
                message: format!("cannot select model `{}`: {error}", model.label()),
            })
            .await;

        return;
    }

    if let Some(message) = session.take_selection_warning() {
        events.send(AgentEvent::Warning { message }).await;
    }

    let selected = session.agent.model().to_owned();
    let provider = Some(session.selected_route().id().to_owned());

    if let Some(journal) = &session.journal {
        let _ = journal
            .record_settings_with_provider(
                Some(selected.clone()),
                session.mode,
                session.agent.reasoning_effort(),
                provider,
            )
            .await;
    }

    events.control(UiControl::ModelChanged {
        model: selected,
        supports_reasoning: session.agent.supports_reasoning(),
    });
    events.control(UiControl::ReasoningEffortChanged {
        effort: session.agent.reasoning_effort(),
    });

    // The new model may offer a different set of levels, so republish them
    // rather than leaving the picker on the previous model's list.
    lifecycle.publish_reasoning(session);
    lifecycle.publish_context(session);
}

pub(super) async fn apply_reasoning(session: &Session, effort: ReasoningEffort, events: &Events) {
    session.agent.set_reasoning_effort(effort);

    if let Some(journal) = &session.journal {
        let _ = journal.record_settings(None, session.mode, effort).await;
    }

    events.control(UiControl::ReasoningEffortChanged { effort });
}
