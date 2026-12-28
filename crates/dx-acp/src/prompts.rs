//! Per-session prompt admission, serialization, and response mapping.

use std::sync::Arc;

use agent_client_protocol::{Error, RequestCancellation, v1, v2};
use dx_core::AgentError;
use dx_core::agent::TurnFinishReason;
use dx_session::SessionError;
use dx_session::runtime::Prompt;
use dx_session::runtime::requests::AttachmentInput;
use dx_session::runtime::subscriptions::{CatalogSnapshot, McpSnapshot};
use tokio::sync::{OwnedSemaphorePermit, watch};
use tokio::task::JoinHandle;

use crate::content::{IncomingBlock, PromptBudget, encoded_size, prepare_prompt};
use crate::errors::{agent_error_message, internal_error, invalid_params, map_session_error};
use crate::protocol::Version;
use crate::session::{KeyedPrompt, QueuedPrompt, SessionState};
use crate::updates::{OutStopReason, stop_reason_v1};

pub(crate) enum PromptResponder {
    V1(v1::Responder<v1::schema::PromptResponse>),
    V2(v2::Responder<v2::schema::PromptResponse>),
}

impl PromptResponder {
    pub(crate) fn cancellation(&self) -> RequestCancellation {
        match self {
            Self::V1(responder) => responder.cancellation(),
            Self::V2(responder) => responder.cancellation(),
        }
    }

    pub(crate) fn respond_error(self, error: Error) {
        match self {
            Self::V1(responder) => {
                let _ = responder.respond_with_error(error);
            }
            Self::V2(responder) => {
                let _ = responder.respond_with_error(error);
            }
        }
    }

    pub(crate) fn respond_cancelled(self) {
        match self {
            Self::V1(responder) => {
                let _ = responder.respond(v1::schema::PromptResponse::new(
                    v1::schema::StopReason::Cancelled,
                ));
            }
            Self::V2(responder) => {
                let _ = responder.respond_with_error(Error::request_cancelled());
            }
        }
    }

    pub(crate) fn respond_v2_accept(self, message_id: &str) -> Result<(), Error> {
        match self {
            Self::V2(responder) => responder.respond(v2::schema::PromptResponse::new(
                v2::schema::MessageId::new(message_id.to_owned()),
            )),
            Self::V1(_) => Ok(()),
        }
    }

    fn respond_v1_stop(self, stop_reason: v1::schema::StopReason) {
        match self {
            Self::V1(responder) => {
                let _ = responder.respond(v1::schema::PromptResponse::new(stop_reason));
            }
            Self::V2(_) => {}
        }
    }
}

pub(crate) fn enqueue<'a>(
    session: &SessionState,
    blocks: impl Iterator<Item = IncomingBlock<'a>>,
    key: Option<&str>,
    responder: PromptResponder,
) {
    let mut state = session.prompt.lock().expect("prompt lock");
    if let Some(key) = key {
        match state.idempotency.get(key) {
            Some(KeyedPrompt::Inserted(message_id)) => {
                let message_id = message_id.clone();
                drop(state);
                let _ = responder.respond_v2_accept(&message_id);
                return;
            }
            Some(KeyedPrompt::Pending { inserted }) => {
                let Ok(permit) = session.pending_retry_slots.clone().try_acquire_owned() else {
                    drop(state);
                    responder.respond_error(invalid_params("pending prompt retry limit reached"));
                    return;
                };

                let receiver = inserted.subscribe();
                drop(state);
                spawn_pending_retry(responder, receiver, permit);
                return;
            }
            None => {}
        }
    }

    let prepare = || {
        if state.queue.len() >= 64 {
            return Err("prompt queue is full".to_owned());
        }
        let mut budget = PromptBudget::new(session.max_image_encoded_bytes);
        budget.charge_text(key.unwrap_or_default().len())?;
        for job in &state.queue {
            budget.charge_text(job.idempotency_key.as_deref().unwrap_or_default().len())?;
            budget.charge_text(job.prepared.text.len())?;
            for image in &job.prepared.images {
                budget.charge_image(encoded_size(image.bytes.len()), &image.media_type)?;
            }
        }
        prepare_prompt(blocks, budget)
    };
    let prepared = match prepare() {
        Ok(prepared) => prepared,
        Err(message) => {
            drop(state);
            responder.respond_error(invalid_params(message));
            return;
        }
    };

    let key = key.map(str::to_owned);
    if let Some(key) = &key {
        state.idempotency.insert(
            key.clone(),
            KeyedPrompt::Pending {
                inserted: watch::channel(None).0,
            },
        );
    }

    state.queue.push_back(QueuedPrompt {
        prepared,
        idempotency_key: key,
        responder,
    });
    drop(state);
    session.queue_notify.notify_one();
}

fn spawn_pending_retry(
    responder: PromptResponder,
    receiver: watch::Receiver<Option<String>>,
    permit: OwnedSemaphorePermit,
) {
    let cancellation = responder.cancellation();
    tokio::spawn(async move {
        let _permit = permit;
        let result = tokio::select! {
            message_id = wait_for_inserted(receiver) => message_id,
            () = cancellation.cancelled() => None,
        };

        match result {
            Some(message_id) => {
                let _ = responder.respond_v2_accept(&message_id);
            }
            None => responder.respond_error(Error::request_cancelled()),
        }
    });
}

async fn wait_for_inserted(mut receiver: watch::Receiver<Option<String>>) -> Option<String> {
    loop {
        if let Some(message_id) = receiver.borrow().clone() {
            return Some(message_id);
        }
        if receiver.changed().await.is_err() {
            return receiver.borrow().clone();
        }
    }
}

fn mark_idempotency_inserted(session: &SessionState, key: Option<String>, message_id: &str) {
    let Some(key) = key else {
        return;
    };
    let mut state = session.prompt.lock().expect("prompt lock");
    if let Some(KeyedPrompt::Pending { inserted }) = state
        .idempotency
        .insert(key, KeyedPrompt::Inserted(message_id.to_owned()))
    {
        inserted.send_replace(Some(message_id.to_owned()));
    }
}

fn remove_pending_key(session: &SessionState, key: Option<&String>) {
    let Some(key) = key else {
        return;
    };
    let mut state = session.prompt.lock().expect("prompt lock");
    if matches!(
        state.idempotency.get(key),
        Some(KeyedPrompt::Pending { .. })
    ) {
        state.idempotency.remove(key);
    }
}

pub(crate) fn spawn_prompt_worker(session: Arc<SessionState>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut catalog = session.handle.watch_catalog();
        let mut mcp = session.handle.watch_mcp();

        while let Some(job) = next_job(&session).await {
            process_job(&session, job, &mut catalog, &mut mcp).await;
        }
    })
}

async fn next_job(session: &Arc<SessionState>) -> Option<QueuedPrompt> {
    let mut closed = session.closed.subscribe();

    loop {
        if let Some(job) = pop_job(session) {
            return Some(job);
        }

        if session.is_closed() || *closed.borrow() {
            return None;
        }

        let notified = session.queue_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        if let Some(job) = pop_job(session) {
            return Some(job);
        }

        if session.is_closed() || *closed.borrow() {
            return None;
        }

        tokio::select! {
            () = &mut notified => {}
            changed = closed.changed() => {
                if changed.is_err() || *closed.borrow() {
                    return None;
                }
            }
        }
    }
}

fn pop_job(session: &SessionState) -> Option<QueuedPrompt> {
    let mut state = session.prompt.lock().expect("prompt lock");
    let job = state.queue.pop_front()?;
    state.active = true;
    state.active_cancelled = false;
    Some(job)
}

async fn wait_discovery_ready(
    session: &Arc<SessionState>,
    catalog: &mut watch::Receiver<dx_session::runtime::subscriptions::Versioned<CatalogSnapshot>>,
    mcp: &mut watch::Receiver<dx_session::runtime::subscriptions::Versioned<McpSnapshot>>,
) -> bool {
    let mut closed = session.closed.subscribe();

    loop {
        if session.is_closed() || session.is_active_cancelled() || *closed.borrow() {
            return false;
        }

        let catalog_ready = !matches!(catalog.borrow().value, CatalogSnapshot::Pending);
        let mcp_ready = !matches!(mcp.borrow().value, McpSnapshot::Pending);
        if catalog_ready && mcp_ready {
            return true;
        }

        let notified = session.queue_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        if session.is_closed() || session.is_active_cancelled() || *closed.borrow() {
            return false;
        }

        let catalog_ready = !matches!(catalog.borrow().value, CatalogSnapshot::Pending);
        let mcp_ready = !matches!(mcp.borrow().value, McpSnapshot::Pending);
        if catalog_ready && mcp_ready {
            return true;
        }

        tokio::select! {
            changed = catalog.changed(), if !catalog_ready => {
                if changed.is_err() {
                    return false;
                }
            }
            changed = mcp.changed(), if !mcp_ready => {
                if changed.is_err() {
                    return false;
                }
            }
            () = &mut notified => {}
            changed = closed.changed() => {
                if changed.is_err() || *closed.borrow() {
                    return false;
                }
            }
        }
    }
}

async fn process_job(
    session: &Arc<SessionState>,
    job: QueuedPrompt,
    catalog: &mut watch::Receiver<dx_session::runtime::subscriptions::Versioned<CatalogSnapshot>>,
    mcp: &mut watch::Receiver<dx_session::runtime::subscriptions::Versioned<McpSnapshot>>,
) {
    let QueuedPrompt {
        prepared,
        idempotency_key,
        responder,
    } = job;
    let cancellation = responder.cancellation();
    let cancelled = || session.is_active_cancelled() || cancellation.is_cancelled();
    session.clear_expected_user_messages();
    let submit_gate = session.submit_gate.lock().await;
    let mut attachments = Vec::with_capacity(prepared.images.len());

    let admission = async {
        if !wait_discovery_ready(session, catalog, mcp).await {
            return Err(SessionError::Agent(AgentError::Cancelled));
        }

        for image in prepared.images {
            if cancelled() {
                return Err(SessionError::Agent(AgentError::Cancelled));
            }
            let input = AttachmentInput::Bytes {
                bytes: image.bytes,
                media_type: Some(image.media_type),
            };
            attachments.push(session.handle.attach(session.startup.epoch, input).await?);
        }

        let gate = session.update_gate.lock().await;
        if cancelled() {
            return Err(SessionError::Agent(AgentError::Cancelled));
        }

        let baseline = session.settled_baseline();
        let message_id = session.allocate_message_id("user-message");
        session.push_expected_user_message(message_id.clone());
        let prompt = Prompt::new(prepared.text).with_attachments(attachments.clone());
        match session.handle.submit(prompt).await {
            Ok(ticket) => Ok((ticket, gate, baseline, message_id)),
            Err(error) => {
                session.remove_expected_user_message(&message_id);
                Err(error)
            }
        }
    }
    .await;

    let (ticket, gate, baseline, message_id) = match admission {
        Ok(accepted) => accepted,
        Err(error) => {
            let mut failed = 0;
            for id in attachments {
                if session.handle.remove_attachment(id).await.is_err() {
                    failed += 1;
                }
            }
            remove_pending_key(session, idempotency_key.as_ref());
            if failed > 0 {
                responder.respond_error(internal_error(format!(
                    "failed to remove {failed} pending prompt image(s)"
                )));
            } else if cancelled() || matches!(error, SessionError::Agent(AgentError::Cancelled)) {
                responder.respond_cancelled();
            } else {
                responder.respond_error(map_session_error(
                    session.version,
                    Some(&session.id),
                    error,
                ));
            }
            session.finish_active_prompt();
            return;
        }
    };
    let mut responder = Some(responder);
    drop(submit_gate);

    if session.version == Version::V2 {
        let v2_responder = responder.take().expect("v2 responder present");
        if let Err(error) = v2_responder.respond_v2_accept(&message_id) {
            session.remove_expected_user_message(&message_id);
            drop(gate);
            remove_pending_key(session, idempotency_key.as_ref());
            let _ = session.handle.cancel().await;
            let _ = error;
            session.finish_active_prompt();
            return;
        }
        mark_idempotency_inserted(session, idempotency_key.clone(), &message_id);
    }

    drop(gate);

    if session.is_active_cancelled() {
        let _ = session.handle.cancel().await;
        let _ = session.handle.dequeue().await;
    }

    let outcome = ticket.finish().await;
    let settled = session.flush_pump(baseline).await;
    let cancelled = session.is_active_cancelled()
        || matches!(&outcome, Err(SessionError::Agent(AgentError::Cancelled)));

    if !settled {
        session.remove_expected_user_message(&message_id);
    }

    if session.version == Version::V1 {
        if let Some(v1_responder) = responder.take() {
            if cancelled {
                v1_responder.respond_v1_stop(v1::schema::StopReason::Cancelled);
            } else {
                match &outcome {
                    Ok(turn) => {
                        let reason =
                            OutStopReason::from_turn_finish(TurnFinishReason::from(turn.finish));
                        v1_responder.respond_v1_stop(stop_reason_v1(reason));
                    }
                    Err(SessionError::Agent(AgentError::Stopped)) => {
                        v1_responder.respond_v1_stop(v1::schema::StopReason::EndTurn);
                    }
                    Err(error) => {
                        let safe = session
                            .take_last_error()
                            .unwrap_or_else(|| error_message(error));
                        v1_responder.respond_error(internal_error(safe));
                    }
                }
            }
        }
    } else if !settled {
        let stop_reason = fallback_stop_reason(&outcome, cancelled);
        let error = if stop_reason == OutStopReason::Error {
            Some(
                session
                    .take_last_error()
                    .unwrap_or_else(|| "the turn failed".to_owned()),
            )
        } else {
            None
        };
        session.send_fallback_idle(stop_reason, error).await;
    }

    if !settled {
        remove_pending_key(session, idempotency_key.as_ref());
    }

    session.finish_active_prompt();
}

fn fallback_stop_reason(
    outcome: &Result<dx_core::agent::TurnOutcome, SessionError>,
    cancelled: bool,
) -> OutStopReason {
    if cancelled {
        OutStopReason::Cancelled
    } else {
        match outcome {
            Ok(_) | Err(SessionError::Agent(AgentError::Stopped)) => OutStopReason::EndTurn,
            Err(_) => OutStopReason::Error,
        }
    }
}

fn error_message(error: &SessionError) -> String {
    match error {
        SessionError::Agent(error) => agent_error_message(error),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsettled_failure_uses_an_error_idle_state() {
        let outcome: Result<dx_core::agent::TurnOutcome, SessionError> =
            Err(SessionError::Storage("journal failed".to_owned()));

        assert_eq!(fallback_stop_reason(&outcome, false), OutStopReason::Error);
        assert_eq!(
            fallback_stop_reason(&outcome, true),
            OutStopReason::Cancelled
        );
    }
}
