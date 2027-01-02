//! The non-cloneable controller, completion tickets, and ordered event reader.
//!
//! Every method sends one typed command to the actor's bounded channel and
//! awaits its oneshot reply. Admission is acknowledged before any publication
//! that might need the caller to drain the event stream.

use dx_core::Secret;
use dx_core::agent::TurnOutcome;
use dx_core::event::SkillInvocation;
use dx_core::metrics::UsageScope;
use dx_core::policy::Mode;
use dx_core::provider::ReasoningEffort;
use tokio::sync::{mpsc, oneshot, watch};

use super::actor::{self, ActorCommand};
use super::open::{OpenOptions, SessionError};
use super::requests::{
    AttachmentInput, MemberHistory, ProcessDetail, ProcessOutput, SessionSummary,
    SkillCatalogSnapshot, UsageSnapshotReply,
};
use super::shutdown::{CancelAllRequest, SessionShutdown};
use super::stream::{SessionEvent, TurnId};
use super::subscriptions::{
    AgentsSnapshot, AuthSnapshot, CatalogSnapshot, ChatGptLoginSnapshot, ContextSnapshot,
    LimitsSnapshot, McpAction, McpSnapshot, ProcessesSnapshot, QueueSnapshot, ReasoningSnapshot,
    SideAnswerSnapshot, TasksSnapshot, Versioned, WatchHub,
};
use crate::model_select::ModelPin;

/// The session state the controller opened with, before any turn runs.
#[derive(Debug, Clone)]
pub struct StartupInfo {
    pub session_id: String,
    pub project_root: std::path::PathBuf,
    pub model: String,
    /// The billing route the opened model pin selects.
    pub route: crate::providers::Route,
    pub mode: Mode,
    pub reasoning_effort: ReasoningEffort,
    pub supports_reasoning: Option<bool>,
    pub context_limit: Option<u64>,
    pub usage: Vec<dx_core::journal::UsageRecord>,
    /// The ordered-stream epoch this session opened at.
    pub epoch: u64,
}

/// How an explicit skill activation should reach its target session or member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillDelivery {
    /// Enter: start an idle turn, or steer the running turn at its next
    /// step boundary.
    Enter,
    /// Ctrl+Q: add one separate follow-up to the ordinary queue, where the
    /// target supports one.
    FollowUp,
}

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
    pub(crate) process_exits: tokio::sync::broadcast::Receiver<dx_tools::ProcessExit>,
    #[cfg(test)]
    pub(crate) root_notices: Option<dx_core::subagent::NoticeQueue>,
    #[cfg(test)]
    pub(crate) member_waiting: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    commands: Option<mpsc::Sender<ActorCommand>>,
    watches: std::sync::Arc<WatchHub>,
    warnings: std::sync::Arc<[String]>,
    startup: StartupInfo,
    shutdown: std::sync::Arc<SessionShutdown>,
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        self.shutdown.begin_shutdown();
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
        startup: StartupInfo,
        shutdown: std::sync::Arc<SessionShutdown>,
        #[cfg(test)] publisher: &super::stream::Publisher,
        #[cfg(test)] process_exits: tokio::sync::broadcast::Receiver<dx_tools::ProcessExit>,
    ) -> Self {
        Self {
            #[cfg(test)]
            process_exits,
            #[cfg(test)]
            root_notices: None,
            #[cfg(test)]
            member_waiting: publisher.member_waiting_counter(),
            commands: Some(commands),
            watches,
            warnings,
            startup,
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

    /// The session state this controller opened with.
    pub fn startup_info(&self) -> &StartupInfo {
        &self.startup
    }

    pub(super) async fn request<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<Result<T, SessionError>>) -> ActorCommand,
    ) -> Result<T, SessionError> {
        if self.shutdown.lifetime().is_cancelled() {
            return Err(SessionError::Closed);
        }

        let (reply, response) = oneshot::channel();

        self.commands
            .as_ref()
            .ok_or(SessionError::Closed)?
            .send(make(reply))
            .await
            .map_err(|_| SessionError::Closed)?;

        response.await.map_err(|_| SessionError::Closed)?
    }

    /// Cancel the active turn without sending through the command channel or
    /// waiting for event capacity. An idle session is a no-op, and an older
    /// request never reaches a later turn.
    pub async fn cancel(&self) -> Result<(), SessionError> {
        self.shutdown.cancel_active();
        Ok(())
    }

    /// Cancel the active turn and pause every working member through one
    /// coalesced watch request acknowledged after member settlement.
    pub async fn cancel_all(&self) -> Result<(), SessionError> {
        match self.shutdown.begin_cancel_all() {
            CancelAllRequest::Terminal => self.shutdown.wait_terminal().await,
            CancelAllRequest::Batch(batch) => {
                #[cfg(test)]
                self.shutdown.park_cancel_all_signal_for_test().await;
                self.shutdown.announce_pause();
                self.shutdown.wait_for_batch(&batch).await
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn force_pause_pending_for_test(&self, forced: bool) {
        self.shutdown.force_pause_pending_for_test(forced);
    }

    #[cfg(test)]
    pub(crate) fn arm_cancel_all_signal_park_for_test(
        &self,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        self.shutdown.arm_cancel_all_signal_park_for_test()
    }

    /// Idempotently cancel the lifetime and await the actor's one terminal
    /// result. Every concurrent caller observes that same result.
    pub async fn shutdown(&self) -> Result<(), SessionError> {
        self.shutdown.begin_shutdown();
        self.shutdown.wait_terminal().await
    }

    /// Quiesce producers, pause remaining members, snapshot the swarm after
    /// pausing, publish the final records and close the ordered stream.
    ///
    /// This is a healthy run finish; forced teardown remains [`Self::shutdown`].
    /// The caller drains the ordered stream to EOF while this settles, then
    /// awaits `shutdown()` for the shared terminal result.
    pub async fn finish_run(&self) -> Result<Option<dx_core::event::SwarmSummary>, SessionError> {
        self.request(|reply| ActorCommand::FinishRun { reply })
            .await
    }

    #[cfg(test)]
    pub(crate) fn close_command_channel_for_test(&mut self) {
        self.commands.take();
    }

    #[cfg(test)]
    pub(crate) async fn arm_admission_park_for_test(
        &self,
    ) -> Result<(oneshot::Receiver<()>, oneshot::Sender<()>), SessionError> {
        let (parked_tx, parked_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        self.request(|reply| ActorCommand::ArmAdmissionPark {
            parked: parked_tx,
            release: release_rx,
            reply,
        })
        .await?;
        Ok((parked_rx, release_tx))
    }

    #[cfg(test)]
    pub(crate) async fn arm_progress_exit_park_for_test(
        &self,
    ) -> Result<oneshot::Receiver<()>, SessionError> {
        let (entered_tx, entered_rx) = oneshot::channel();
        self.request(|reply| ActorCommand::ArmProgressExitPark {
            entered: entered_tx,
            reply,
        })
        .await?;
        Ok(entered_rx)
    }

    #[cfg(test)]
    pub(crate) async fn arm_automatic_admission_park_for_test(
        &self,
    ) -> Result<(oneshot::Receiver<()>, oneshot::Sender<()>), SessionError> {
        let (parked_tx, parked_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        self.request(|reply| ActorCommand::ArmAutomaticAdmissionPark {
            parked: parked_tx,
            release: release_rx,
            reply,
        })
        .await?;
        Ok((parked_rx, release_tx))
    }

    #[cfg(test)]
    pub(crate) async fn hold_journal_write_containing_for_test(
        &self,
        text: impl Into<String>,
    ) -> Result<std::sync::Arc<crate::session::WriteHold>, SessionError> {
        let text = text.into();
        self.request(|reply| ActorCommand::HoldJournalWriteContaining { text, reply })
            .await
    }

    #[cfg(test)]
    pub(crate) async fn hold_journal_sync_for_test(
        &self,
    ) -> Result<std::sync::Arc<crate::session::WriteHold>, SessionError> {
        self.request(|reply| ActorCommand::HoldJournalSyncForTest { reply })
            .await
    }

    #[cfg(test)]
    pub(crate) async fn inject_pressure_publication_for_test(
        &self,
        marker: impl Into<String>,
    ) -> Result<(), SessionError> {
        let marker = marker.into();
        self.request(|reply| ActorCommand::InjectPressurePublication { marker, reply })
            .await
    }

    #[cfg(test)]
    pub(crate) async fn watch_pending_write_barrier_for_test(
        &self,
    ) -> Result<watch::Receiver<u64>, SessionError> {
        self.request(|reply| ActorCommand::WatchPendingWriteBarrier { reply })
            .await
    }

    #[cfg(test)]
    pub(crate) async fn wait_for_journal_idle_for_test(&self) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::WaitForJournalIdle { reply })
            .await
    }

    #[cfg(test)]
    pub(crate) fn commands_full_for_test(&self) -> bool {
        self.commands.as_ref().expect("controller").capacity() == 0
    }

    #[cfg(test)]
    pub(crate) async fn steer_member_for_test(
        &self,
        agent: impl Into<String>,
        text: impl Into<String>,
    ) -> Result<(), SessionError> {
        let agent = agent.into();
        let text = text.into();
        self.request(|reply| ActorCommand::SteerMemberForTest { agent, text, reply })
            .await
    }

    #[cfg(test)]
    pub(crate) async fn fail_next_watchdog_stop_for_test(&self) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::FailNextWatchdogStop { reply })
            .await
    }

    #[cfg(test)]
    pub(crate) async fn task_writer_for_test(
        &self,
    ) -> Result<mpsc::UnboundedSender<crate::spawner::TaskWrite>, SessionError> {
        self.request(|reply| ActorCommand::TaskWriterForTest { reply })
            .await
    }

    #[cfg(test)]
    pub(crate) async fn stop_task_writer_for_test(&self) -> Result<(), SessionError> {
        self.task_writer_for_test()
            .await?
            .send(crate::spawner::TaskWrite::Stop)
            .map_err(|_| SessionError::Closed)
    }

    #[cfg(test)]
    pub(crate) fn member_send_blocked_for_test(&self) -> usize {
        self.member_waiting
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub async fn submit(&self, prompt: Prompt) -> Result<TurnTicket, SessionError> {
        self.request(|reply| ActorCommand::Submit {
            prompt,
            reply,
            idle_only: false,
        })
        .await
    }

    /// Reject instead of queueing a text-only follow-up if a turn started during upload.
    pub async fn submit_if_idle(&self, prompt: Prompt) -> Result<TurnTicket, SessionError> {
        self.request(|reply| ActorCommand::Submit {
            prompt,
            reply,
            idle_only: true,
        })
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
        self.set_model_with_persistence(pin).await.map(|_| ())
    }

    /// Returns true only if the selection was persisted as the default.
    /// A deferred selection or a disabled or failed write returns false.
    pub async fn set_model_with_persistence(&self, pin: ModelPin) -> Result<bool, SessionError> {
        self.request(|reply| ActorCommand::SetModel { pin, reply })
            .await
    }

    pub async fn dequeue(&self) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::Dequeue { reply }).await
    }

    pub async fn fork(&self) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::Fork { reply }).await
    }

    /// Summarize older context now, cancelling any running turn first. Refused
    /// when no model is selected or model discovery is still settling.
    pub async fn compact(&self) -> Result<(), SessionError> {
        self.compact_focused("").await
    }

    pub async fn compact_focused(&self, focus: &str) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::Compact {
            focus: focus.trim().to_owned(),
            reply,
        })
        .await
    }

    /// Summarize one member's own context now, cancelling its active turn first.
    pub async fn compact_member(&self, agent: impl Into<String>) -> Result<(), SessionError> {
        self.compact_member_focused(agent, "").await
    }

    pub async fn compact_member_focused(
        &self,
        agent: impl Into<String>,
        focus: &str,
    ) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::CompactMember {
            focus: focus.trim().to_owned(),
            agent: agent.into(),
            reply,
        })
        .await
    }

    /// Cancel a pending or running manual compaction for one member.
    pub async fn cancel_member_compaction(
        &self,
        agent: impl Into<String>,
    ) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::CancelMemberCompaction {
            agent: agent.into(),
            reply,
        })
        .await
    }

    pub async fn handoff(&self) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::Handoff { reply }).await
    }

    pub async fn rewind(&self, user_index: usize) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::Rewind { user_index, reply })
            .await
    }

    pub async fn new_session(
        &self,
        mode: Option<Mode>,
        seed: Option<String>,
    ) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::NewSession {
            mode,
            seed,
            reply,
            idle_only: false,
        })
        .await
    }

    /// Reject a reset during an active turn rather than scheduling it at the boundary.
    pub async fn new_session_if_idle(&self) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::NewSession {
            mode: None,
            seed: None,
            reply,
            idle_only: true,
        })
        .await
    }

    pub async fn remove_attachment(&self, id: String) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::RemoveAttachment { id, reply })
            .await
    }

    /// Activate one skill for the session identified by `epoch` and either its
    /// root (`agent` is `None`) or one member by id.
    pub async fn activate_skill(
        &self,
        epoch: u64,
        agent: Option<String>,
        invocation: SkillInvocation,
        delivery: SkillDelivery,
    ) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::ActivateSkill {
            epoch,
            agent,
            invocation,
            delivery,
            reply,
        })
        .await
    }

    /// Load a skill into the conversation for the next caller-submitted turn,
    /// without starting an idle turn on its own.
    pub async fn load_skill(&self, invocation: SkillInvocation) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::LoadSkill { invocation, reply })
            .await
    }

    pub async fn set_reasoning_effort(&self, effort: ReasoningEffort) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::SetReasoningEffort { effort, reply })
            .await
    }

    pub async fn stop_process(&self, id: String) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::StopProcess { id, reply })
            .await
    }

    /// `epoch` is the session that requested the image, before any asynchronous preparation.
    pub async fn attach(&self, epoch: u64, input: AttachmentInput) -> Result<String, SessionError> {
        self.request(|reply| ActorCommand::Attach {
            epoch,
            input,
            reply,
        })
        .await
    }

    pub async fn inspect_process(&self, id: String) -> Result<ProcessDetail, SessionError> {
        self.request(|reply| ActorCommand::InspectProcess { id, reply })
            .await
    }

    /// Read one managed process's bounded output through the internal output
    /// request; the terminal details view reads [`Self::inspect_process`].
    pub async fn process_output(&self, id: String) -> Result<ProcessOutput, SessionError> {
        self.request(|reply| ActorCommand::ProcessOutput { id, reply })
            .await
    }

    pub async fn swarm_view(&self) -> Result<Option<super::requests::SwarmView>, SessionError> {
        self.request(|reply| ActorCommand::SwarmView { reply })
            .await
    }

    pub async fn processes_snapshot(&self) -> Result<ProcessesSnapshot, SessionError> {
        self.request(|reply| ActorCommand::ProcessesSnapshot { reply })
            .await
    }

    pub async fn member_history(
        &self,
        agent: String,
        epoch: u64,
        open_generation: u64,
    ) -> Result<MemberHistory, SessionError> {
        self.request(|reply| ActorCommand::MemberHistory {
            agent,
            epoch,
            open_generation,
            reply,
        })
        .await
    }

    pub async fn usage_snapshot(
        &self,
        scope: UsageScope,
    ) -> Result<UsageSnapshotReply, SessionError> {
        self.request(|reply| ActorCommand::UsageSnapshot { scope, reply })
            .await
    }

    pub async fn open_usage_limits(&self, request_id: u64) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::OpenUsageLimits { request_id, reply })
            .await
    }

    pub async fn close_usage_limits(&self, request_id: u64) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::CloseUsageLimits { request_id, reply })
            .await
    }

    pub async fn save_api_key(
        &self,
        provider: &'static str,
        key: Secret,
    ) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::SaveApiKey {
            provider,
            key,
            reply,
        })
        .await
    }

    /// Save the LiteLLM API key and, when given, its normalized gateway URL.
    ///
    /// A `None` URL keeps any stored URL (so a blank answer at the URL prompt
    /// saves nothing new). The live routing provider is reinstalled against
    /// the effective endpoint and the auth snapshot is republished.
    pub async fn save_litellm(&self, url: Option<String>, key: Secret) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::SaveLitellm { url, key, reply })
            .await
    }

    pub async fn chatgpt_login(&self, generation: u64) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::ChatGptLogin { generation, reply })
            .await
    }

    pub async fn chatgpt_paste(&self, generation: u64, key: Secret) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::ChatGptPaste {
            generation,
            key,
            reply,
        })
        .await
    }

    pub async fn chatgpt_cancel(&self, generation: u64) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::ChatGptCancel { generation, reply })
            .await
    }

    pub async fn logout(&self, provider: String) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::Logout { provider, reply })
            .await
    }

    pub async fn record_onboarding(
        &self,
        status: crate::onboarding::OnboardingStatus,
    ) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::RecordOnboarding { status, reply })
            .await
    }

    pub async fn list_sessions(&self) -> Result<Vec<SessionSummary>, SessionError> {
        self.request(|reply| ActorCommand::ListSessions { reply })
            .await
    }

    /// Delete one saved session other than the live one.
    pub async fn delete_session(&self, id: crate::session::SessionId) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::DeleteSession { id, reply })
            .await
    }

    pub async fn skills(
        &self,
        target: Option<String>,
        generation: u64,
    ) -> Result<SkillCatalogSnapshot, SessionError> {
        self.request(|reply| ActorCommand::Skills {
            target,
            generation,
            reply,
        })
        .await
    }

    pub async fn prompt_history(&self) -> Result<Vec<String>, SessionError> {
        self.request(|reply| ActorCommand::PromptHistory { reply })
            .await
    }

    pub async fn btw(&self, id: u64, question: String) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::Btw {
            id,
            question,
            reply,
        })
        .await
    }

    pub async fn btw_cancel(&self, id: u64) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::BtwCancel { id, reply })
            .await
    }

    pub async fn swarm(&self, command: crate::swarm::SwarmCommand) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::Swarm { command, reply })
            .await
    }

    pub async fn message_member(&self, target: String, text: String) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::MessageMember {
            target,
            text,
            reply,
        })
        .await
    }

    /// Restart model discovery without changing credentials.
    pub async fn retry_catalog(&self) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::RetryCatalog { reply })
            .await
    }

    pub async fn catalog_snapshot(&self) -> Result<CatalogSnapshot, SessionError> {
        self.request(|reply| ActorCommand::CatalogSnapshot { reply })
            .await
    }

    pub async fn mcp_snapshot(&self) -> Result<McpSnapshot, SessionError> {
        self.request(|reply| ActorCommand::McpSnapshot { reply })
            .await
    }

    /// Stop or resume one configured MCP server in this session generation.
    ///
    /// The caller captures `epoch`, the server identity and `generation` from
    /// the published row before any asynchronous work; a stale value is
    /// rejected without mutating server state.
    pub async fn mcp_action(
        &self,
        epoch: u64,
        server: String,
        generation: u64,
        action: McpAction,
    ) -> Result<(), SessionError> {
        self.request(|reply| ActorCommand::McpAction {
            epoch,
            server,
            generation,
            action,
            reply,
        })
        .await
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn fail_next_journal_write(&self) -> Result<(), SessionError> {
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

    #[cfg(test)]
    pub(crate) async fn observe_diagnostics(
        &self,
    ) -> Result<super::actor::ObservedDiagnostics, SessionError> {
        self.request(|reply| ActorCommand::ObserveDiagnostics { reply })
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

    pub fn watch_reasoning(&self) -> watch::Receiver<Versioned<ReasoningSnapshot>> {
        self.watches.subscribe_reasoning()
    }

    pub fn watch_catalog(&self) -> watch::Receiver<Versioned<CatalogSnapshot>> {
        self.watches.subscribe_catalog()
    }

    pub fn watch_mcp(&self) -> watch::Receiver<Versioned<McpSnapshot>> {
        self.watches.subscribe_mcp()
    }

    pub fn watch_auth(&self) -> watch::Receiver<Versioned<AuthSnapshot>> {
        self.watches.subscribe_auth()
    }

    pub fn watch_chatgpt_login(&self) -> watch::Receiver<Versioned<Option<ChatGptLoginSnapshot>>> {
        self.watches.subscribe_chatgpt_login()
    }

    pub fn watch_limits(&self) -> watch::Receiver<Versioned<LimitsSnapshot>> {
        self.watches.subscribe_limits()
    }

    pub fn watch_btw(&self) -> watch::Receiver<Versioned<SideAnswerSnapshot>> {
        self.watches.subscribe_btw()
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
    shutdown: std::sync::Arc<SessionShutdown>,
}

impl futures_util::Stream for SessionEvents {
    type Item = SessionEvent;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.receiver.poll_recv(cx)
    }
}

impl Drop for SessionEvents {
    fn drop(&mut self) {
        self.shutdown.begin_shutdown();
    }
}

impl std::fmt::Debug for SessionEvents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionEvents").finish_non_exhaustive()
    }
}

impl SessionEvents {
    pub(crate) fn new(
        receiver: mpsc::Receiver<SessionEvent>,
        shutdown: std::sync::Arc<SessionShutdown>,
    ) -> Self {
        Self { receiver, shutdown }
    }

    #[cfg(test)]
    pub(super) fn is_full(&self) -> bool {
        self.receiver.capacity() == 0
    }

    pub async fn recv(&mut self) -> Option<SessionEvent> {
        self.receiver.recv().await
    }
}

/// Open one session actor and return its controller and event receiver.
pub async fn open(options: OpenOptions) -> Result<(SessionHandle, SessionEvents), SessionError> {
    actor::open(options).await
}
