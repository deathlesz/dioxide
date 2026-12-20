//! The non-cloneable controller, completion tickets, and ordered event reader.
//!
//! Every method sends one typed command to the actor's bounded channel and
//! awaits its oneshot reply. Admission is acknowledged before any publication
//! that might need the caller to drain the event stream.

use dx_core::agent::TurnOutcome;
use dx_core::policy::Mode;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::actor::{self, ActorCommand};
use super::open::{OpenOptions, SessionError};
use super::stream::{SessionEvent, TurnId};
use super::subscriptions::{
    AgentsSnapshot, ContextSnapshot, ProcessesSnapshot, QueueSnapshot, TasksSnapshot, Versioned,
    WatchHub,
};
use crate::model_select::ModelPin;

/// One user prompt and its ordered attachment identities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    pub text: String,
    pub attachments: Vec<String>,
}

impl Prompt {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            attachments: Vec::new(),
        }
    }

    pub fn with_attachments(mut self, attachments: Vec<String>) -> Self {
        self.attachments = attachments;
        self
    }
}

/// The one controller for a live session.
pub struct SessionHandle {
    #[cfg(test)]
    pub(crate) root_notices: Option<dx_core::subagent::NoticeQueue>,
    commands: mpsc::Sender<ActorCommand>,
    watches: std::sync::Arc<WatchHub>,
    warnings: std::sync::Arc<[String]>,
    shutdown: CancellationToken,
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

impl std::fmt::Debug for SessionHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionHandle").finish_non_exhaustive()
    }
}

impl SessionHandle {
    pub(super) fn new(
        commands: mpsc::Sender<ActorCommand>,
        watches: std::sync::Arc<WatchHub>,
        warnings: std::sync::Arc<[String]>,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            #[cfg(test)]
            root_notices: None,
            commands,
            watches,
            warnings,
            shutdown,
        }
    }

    #[cfg(test)]
    pub(crate) async fn wake_observed(&self) {
        self.watches.wake_observed.notified().await;
    }

    /// Startup warnings that callers may report as data.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    async fn request<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<Result<T, SessionError>>) -> ActorCommand,
    ) -> Result<T, SessionError> {
        let (reply, response) = oneshot::channel();

        self.commands
            .send(make(reply))
            .await
            .map_err(|_| SessionError::Closed)?;

        response.await.map_err(|_| SessionError::Closed)?
    }

    pub async fn submit(&self, prompt: Prompt) -> Result<TurnTicket, SessionError> {
        self.request(|reply| ActorCommand::Submit { prompt, reply })
            .await
    }

    pub async fn steer(&self, text: String) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::Steer { text, reply })
            .await
    }

    pub async fn queue(&self, text: String) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::Queue { text, reply })
            .await
    }

    pub async fn resume(&self, id: crate::session::SessionId) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::Resume { id, reply })
            .await
    }

    pub async fn set_mode(&self, mode: Mode) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::SetMode { mode, reply })
            .await
    }

    pub async fn set_model(&self, pin: ModelPin) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::SetModel { pin, reply })
            .await
    }

    #[cfg(test)]
    pub(crate) async fn fail_next_journal_write(&self) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::FailNextJournalWrite { reply })
            .await
    }

    #[cfg(test)]
    pub(crate) async fn abort_catalog_task_for_test(&self) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::AbortCatalogTask { reply })
            .await
    }

    #[cfg(test)]
    pub(crate) async fn fail_journal_write_containing_for_test(
        &self,
        text: impl Into<String>,
    ) -> Result<(), SessionError> {
        let text = text.into();
        self.request(|reply| ActorCommand::FailJournalWriteContaining { text, reply })
            .await
    }

    #[cfg(test)]
    pub(crate) async fn observe_state(
        &self,
    ) -> Result<super::actor::ObservedSessionState, SessionError> {
        self.request(|reply| ActorCommand::ObserveState { reply })
            .await
    }

    pub fn watch_queue(&self) -> watch::Receiver<Versioned<QueueSnapshot>> {
        self.watches.subscribe_queue()
    }

    pub fn watch_processes(&self) -> watch::Receiver<Versioned<ProcessesSnapshot>> {
        self.watches.subscribe_processes()
    }

    pub fn watch_agents(&self) -> watch::Receiver<Versioned<AgentsSnapshot>> {
        self.watches.subscribe_agents()
    }

    pub fn watch_tasks(&self) -> watch::Receiver<Versioned<TasksSnapshot>> {
        self.watches.subscribe_tasks()
    }

    pub fn watch_context(&self) -> watch::Receiver<Versioned<ContextSnapshot>> {
        self.watches.subscribe_context()
    }
}

/// One admitted turn's completion receiver.
///
/// Dropping the ticket does not cancel the turn.
pub struct TurnTicket {
    id: TurnId,
    finished: oneshot::Receiver<Result<TurnOutcome, SessionError>>,
}

impl std::fmt::Debug for TurnTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnTicket").field("id", &self.id).finish()
    }
}

impl TurnTicket {
    pub(crate) fn new(
        id: TurnId,
        finished: oneshot::Receiver<Result<TurnOutcome, SessionError>>,
    ) -> Self {
        Self { id, finished }
    }

    pub fn id(&self) -> TurnId {
        self.id
    }

    pub async fn finish(self) -> Result<TurnOutcome, SessionError> {
        self.finished.await.map_err(|_| SessionError::Closed)?
    }
}

/// The one ordered session event receiver.
pub struct SessionEvents {
    receiver: mpsc::Receiver<SessionEvent>,
    shutdown: CancellationToken,
}

impl Drop for SessionEvents {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

impl std::fmt::Debug for SessionEvents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionEvents").finish_non_exhaustive()
    }
}

impl SessionEvents {
    pub(crate) fn new(receiver: mpsc::Receiver<SessionEvent>, shutdown: CancellationToken) -> Self {
        Self { receiver, shutdown }
    }

    pub async fn recv(&mut self) -> Option<SessionEvent> {
        self.receiver.recv().await
    }
}

/// Open one session actor and return its controller and event receiver.
pub async fn open(options: OpenOptions) -> Result<(SessionHandle, SessionEvents), SessionError> {
    actor::open(options).await
}
