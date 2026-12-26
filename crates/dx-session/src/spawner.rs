//! The bridge between the spawn tools and running children.
//!
//! [`AgentSpawner`] is the trait the tools call. This module implements it for a
//! session: it validates against the live registry, records the spawn in the
//! root journal, starts the child as an independent task so the parent's turn is
//! never blocked, and publishes the report when the child stops.

use std::sync::Arc;

use async_trait::async_trait;
use dx_core::event::{AgentEvent, EventEmitter};
use dx_core::provider::{ModelInfo, ReasoningEffort};
use dx_core::subagent::{
    AgentId, AgentRegistry, AgentReport, ChildProfile, ChildStatus, Isolation, MemberHandle,
    MemberLauncher, RestoredMember, RoleProfile, SpawnRequest, WakeOutcome,
};
use dx_core::task::{TaskGraph, TaskRecord};
use dx_core::tool::SpawnContext;
use dx_core::worktree::Worktrees;
use dx_tools::agent_tools::{AgentSpawner, SpawnSelection};
use dx_tools::task_tools::{SharedTasks, TaskSink};

use crate::children::{ChildRuntime, SessionBinding, run_member};
use crate::session::SessionJournal;
use crate::worktrees::SessionWorktrees;

/// Shared state the spawn tools and the driver both read.
pub struct SpawnerState {
    pub registry: AgentRegistry,
    /// The one task graph for the session, shared with the `task_*` tools.
    pub tasks: Arc<SharedTasks>,
    /// The child factory state, whose binding names the session records go to.
    pub runtime: ChildRuntime,
    /// The one swarm this session runs, when it runs one.
    pub swarm: Arc<crate::swarm_hub::SwarmHub>,
    /// The worktree source, rebound to the current session by [`Self::rebind`].
    pub worktrees: Arc<SessionWorktrees>,
    pub events: EventEmitter,
    pub roles: std::collections::BTreeMap<String, RoleProfile>,
    /// The session's merged model catalog, kept current by the session.
    ///
    /// A child's model pin resolves against exactly the rows the parent sees:
    /// discovery, a credential change, and a resume all publish here.
    pub catalog: Arc<std::sync::RwLock<Vec<ModelInfo>>>,
    /// Whether a finished child starts a turn on an idle parent.
    /// Shared with the driver's idle wake, so a finish can wake a sleeping parent.
    /// The runtime holds the same handle: a member loop wakes the parent itself.
    pub wake: Arc<std::sync::Mutex<Option<Arc<tokio::sync::Notify>>>>,
    pub task_writer: tokio::sync::mpsc::UnboundedSender<TaskWrite>,
    /// Per-spawn gates held by the member launcher until `AgentSpawned` has
    /// been published, or the spawn future dropped its guard.
    pub spawn_gates: std::sync::Mutex<std::collections::HashMap<AgentId, Arc<tokio::sync::Notify>>>,
}

/// Confirmed member-pause identities and the first persistence failure
/// encountered while recording them.
#[derive(Default)]
pub(crate) struct PausedMembers {
    entries: Vec<(AgentId, Option<String>)>,
    error: Option<crate::session::SessionError>,
}

impl PausedMembers {
    pub(crate) fn events(self) -> impl Iterator<Item = AgentEvent> {
        self.into_parts().0
    }

    pub(crate) fn into_parts(
        self,
    ) -> (
        impl Iterator<Item = AgentEvent>,
        Option<crate::session::SessionError>,
    ) {
        let events = self
            .entries
            .into_iter()
            .map(|(id, name)| AgentEvent::MemberState {
                agent: id.to_string(),
                name,
                status: ChildStatus::Paused,
                queued: false,
            });
        (events, self.error)
    }
}

impl SpawnerState {
    /// Publish the catalog the parent is using now.
    pub fn set_catalog(&self, models: &[ModelInfo]) {
        *self
            .catalog
            .write()
            .unwrap_or_else(|poison| poison.into_inner()) = models.to_vec();
    }

    fn put_spawn_gate(&self, id: &AgentId, gate: Arc<tokio::sync::Notify>) {
        self.spawn_gates
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(id.clone(), gate);
    }

    fn take_spawn_gate(&self, id: &AgentId) -> Option<Arc<tokio::sync::Notify>> {
        self.spawn_gates
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(id)
    }

    pub async fn flush_task_writer(&self) -> Result<(), &'static str> {
        let (ack, done) = tokio::sync::oneshot::channel();
        self.task_writer
            .send(TaskWrite::Barrier(ack))
            .map_err(|_| "the task writer stopped")?;
        done.await
            .map_err(|_| "the task writer did not acknowledge the recovery barrier")
    }

    /// Point the spawner and its members at another session.
    ///
    /// The registered `spawn_agents` and `task_*` tools hold clones of this state
    /// for the life of the process, so a `/resume` or `/new-session` switch
    /// re-points the shared binding and replaces the task graph in place instead
    /// of rebuilding them.
    ///
    /// Nothing of the session left behind keeps running: every working member is
    /// paused first, which journals the interruption into the journal it belongs
    /// to, and only then are the members forgotten. The roster of the session
    /// switched to is restored without a live loop, so no turn is ever replayed.
    #[cfg(test)]
    pub async fn rebind(
        &self,
        journal: Option<Arc<SessionJournal>>,
        records: &[TaskRecord],
        members: Vec<RestoredMember>,
        swarm: Option<dx_core::swarm::Swarm>,
    ) {
        let paused = self
            .rebind_collecting(journal, records, members, swarm)
            .await;

        for event in paused.events() {
            self.events.send(event).await;
        }
    }

    /// Rebind like [`Self::rebind`], returning the member-pause announcements
    /// for the caller to publish after acknowledgment.
    pub async fn rebind_collecting(
        &self,
        journal: Option<Arc<SessionJournal>>,
        records: &[TaskRecord],
        members: Vec<RestoredMember>,
        swarm: Option<dx_core::swarm::Swarm>,
    ) -> PausedMembers {
        // The previous session's members must not outlive the switch: their
        // state changes and reports would be journaled into the new session.
        let previous_journal = self.runtime.journal();
        let paused = self.pause_members_collecting().await;
        if let Some(journal) = previous_journal
            && let Err(error) = journal.sync().await
        {
            tracing::warn!(
                session = journal.id().as_str(),
                "cannot sync the session journal before switching: {error}"
            );
        }
        self.registry.abandon_all();

        self.rebind_prepared(journal, records, members, swarm);

        paused
    }

    /// Rebind after the caller has already quiesced the previous session's
    /// producers and established its retirement barrier. No pause, sync, or
    /// abandon is repeated here.
    pub(crate) fn rebind_prepared(
        &self,
        journal: Option<Arc<SessionJournal>>,
        records: &[TaskRecord],
        members: Vec<RestoredMember>,
        swarm: Option<dx_core::swarm::Swarm>,
    ) {
        let id = journal
            .as_ref()
            .map(|journal| journal.id().to_string())
            .unwrap_or_else(|| "run".to_owned());

        // Kept beside the binding: `switch_session` takes the journal, and the
        // spend tap still has to be installed on it afterwards.
        let spend_journal = journal.clone();

        switch_session(
            &self.tasks,
            &self.runtime.binding,
            id.clone(),
            journal,
            records,
        );

        // An isolated child of the session switched to has to be named after it:
        // its worktree and branch carry the session id, and the ids it is
        // allocated above are scanned under the same prefix.
        self.worktrees.rebind(&id);

        // The roster is restored without a loop: a restored member runs again
        // only when something wakes it.
        self.registry.restore(members);

        // The swarm the session left behind comes back as its journal recorded
        // it: a live one keeps its board and budget, a finished one is history.
        self.swarm.restore(swarm);

        // The journal that now receives root usage feeds the same budget meter.
        if let Some(journal) = &spend_journal {
            journal.set_spend_tap(crate::swarm_hub::WeakSpendTap::tap(&self.swarm));
        }
    }

    /// Journal each confirmed interruption before returning its identity.
    pub(crate) async fn pause_members_collecting(&self) -> PausedMembers {
        self.pause_members_inner(false, false).await
    }

    /// Pause working members for a user cancellation and record the swarm hold.
    /// The registry atomically holds new member work while changed members
    /// exist, until the actor publishes this operation's pause announcement.
    pub(crate) async fn pause_members_for_user_collecting(&self) -> PausedMembers {
        self.pause_members_inner(true, true).await
    }

    async fn pause_members_inner(
        &self,
        note_user_pause: bool,
        hold_work_for_announcement: bool,
    ) -> PausedMembers {
        let journal = self.runtime.journal();
        let changed = if hold_work_for_announcement {
            self.registry.pause_all_for_cancellation()
        } else {
            self.registry.pause_all()
        };
        if note_user_pause && !changed.is_empty() {
            self.swarm.note_user_pause();
        }

        let mut recorded = PausedMembers::default();
        for id in changed {
            let snapshot = self.registry.snapshots_of(std::slice::from_ref(&id)).pop();

            // The turn may have ended between the pause and this record — the
            // runtime reports a turn that finished just before the cancel — and
            // then the member is no longer interrupted. Recording `paused` over
            // its own report would make the journal disagree with the registry.
            if snapshot
                .as_ref()
                .is_none_or(|snapshot| snapshot.status != ChildStatus::Paused)
            {
                continue;
            }

            if let Some(journal) = &journal
                && recorded.error.is_none()
                && let Err(error) = journal
                    .append(crate::session::JournalRecord::MemberState {
                        agent: id.to_string(),
                        status: ChildStatus::Paused,
                    })
                    .await
            {
                tracing::warn!(
                    target: "dx::agents",
                    agent = %id,
                    "cannot journal the pause"
                );
                recorded.error = Some(error);
            }

            recorded
                .entries
                .push((id, snapshot.and_then(|snapshot| snapshot.name)));
        }
        recorded
    }

    /// Attach the driver's wake. Called once, when the driver starts.
    ///
    /// The runtime holds the same cell, because a member loop wakes the parent
    /// itself when its turn ends.
    pub fn set_idle_wake(&self, wake: Arc<tokio::sync::Notify>) {
        *self
            .wake
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(wake);
    }

    /// The swarm's integration worktree, created the first time a member needs
    /// one.
    ///
    /// A worktree member is cut from its tip and an `integration` member runs
    /// inside it, so both need it before they exist. It is recorded on the swarm
    /// before the member is, so a resume restores the branch and a refused spawn
    /// leaves nothing behind but that (idempotent) worktree.
    async fn integration_worktree(
        &self,
        request: &SpawnRequest,
    ) -> Result<dx_core::subagent::Worktree, String> {
        let Some(swarm) = request.swarm.as_deref() else {
            return Err(
                "a member's worktree comes from the swarm's integration branch, which needs an \
                 active swarm; start one with /swarm <task>, or use isolation \"shared\""
                    .to_owned(),
            );
        };

        if self.swarm.active_name().as_deref() != Some(swarm) {
            return Err(format!(
                "swarm `{swarm}` is no longer active, so it has no integration branch to work from"
            ));
        }

        let integration =
            self.worktrees.integration(swarm).await.map_err(|error| {
                format!("cannot create the swarm's integration worktree: {error}")
            })?;

        self.swarm.set_integration(integration.clone()).await;

        Ok(integration)
    }

    /// The worktree a member runs in, given its isolation.
    ///
    /// A worktree member gets a checkout of its own, cut from the swarm's
    /// integration tip, so it builds on what the swarm already landed and lands
    /// its own work back with `swarm_land`. An `integration` member runs inside
    /// the integration worktree itself, for a read-only checker that has to see
    /// the assembled branch. A plain child (`swarm: None`) keeps whatever
    /// worktree the spawn tool created for it.
    async fn member_worktree(
        &self,
        request: &SpawnRequest,
    ) -> Result<Option<dx_core::subagent::Worktree>, String> {
        if request.swarm.is_none() {
            return Ok(None);
        }

        match request.isolation {
            Isolation::Worktree => {
                let integration = self.integration_worktree(request).await?;

                self.worktrees
                    .create_from(&request.id, &integration)
                    .await
                    .map(Some)
                    .map_err(|error| {
                        format!(
                            "cannot create a worktree for {} from the integration branch: {error}",
                            request.id
                        )
                    })
            }
            Isolation::Integration => self.integration_worktree(request).await.map(Some),
            Isolation::Shared => Ok(None),
        }
    }

    /// Finish the swarm: summarize it for the user, retire it, and pause its
    /// members.
    ///
    /// Nothing is deleted and nothing is merged: the integration branch and every
    /// member's worktree and branch stay exactly where they are, reported in the
    /// summary. Returns that summary, or `None` when the session has no live
    /// swarm.
    pub async fn finish_swarm(&self) -> Option<String> {
        let view = self.swarm.view()?;

        if !matches!(
            view.phase,
            dx_core::swarm::SwarmPhase::Live | dx_core::swarm::SwarmPhase::Done
        ) {
            return None;
        }

        let summary = self.swarm_summary(&view);

        // Posted while the board still accepts posts, and addressed to the user:
        // finishing is the user's own command, so the note belongs in the
        // transcript. The members it names in its table are the report, not an
        // address: it wakes nobody, and a turn for each of them is the last thing
        // the user's money should buy.
        let to = vec![dx_core::board::USER.to_owned()];

        if let Err(_error) = self
            .swarm
            .note_to(dx_core::board::DX, to, summary.clone())
            .await
        {
            tracing::warn!(target: "dx::swarm", "cannot post the swarm summary");
        }

        // Finishing retires the swarm, so the roster is read first: after it,
        // the hub no longer lists members.
        let members = self.swarm.member_ids();

        self.swarm.finish().await?;

        match self.remove_members(&members).await {
            Ok(removed) => {
                tracing::debug!(
                    target: "dx::swarm",
                    "finished the swarm with {} member(s) retired",
                    removed.len()
                );
            }
            Err(_error) => {
                tracing::warn!(target: "dx::swarm", "cannot remove the swarm's members");
            }
        }

        Some(summary)
    }

    /// Mark the named members removed and record it.
    ///
    /// A finished swarm's members stop where they are: a cancelled turn is an
    /// unknown outcome and is never replayed, and a removed member cannot be
    /// woken, so nothing spends money on work nobody will land. Removal keeps
    /// everything on disk — the journal, the worktree, the branch, and the last
    /// report — because nothing is deleted by removal or finish.
    ///
    /// A member that already left the roster is skipped rather than refusing the
    /// batch: the coordinator may remove one while `/swarm finish` runs, and the
    /// rest still have to stop. Returns the ids this call removed.
    async fn remove_members(&self, ids: &[AgentId]) -> Result<Vec<AgentId>, String> {
        let snapshots = self.registry.snapshots_of(ids);
        let live = ids
            .iter()
            .filter(|id| {
                snapshots
                    .iter()
                    .find(|snapshot| &snapshot.id == *id)
                    .is_none_or(|snapshot| snapshot.status != ChildStatus::Removed)
            })
            .cloned()
            .collect::<Vec<_>>();

        if live.is_empty() {
            return Ok(Vec::new());
        }

        let removed = self.registry.remove(&live)?;

        for id in &removed {
            if let Some(journal) = self.runtime.journal()
                && let Err(_error) = journal
                    .append(crate::session::JournalRecord::MemberRemoved {
                        agent: id.to_string(),
                    })
                    .await
            {
                tracing::warn!(
                    target: "dx::agents",
                    agent = %id,
                    "cannot journal the removal"
                );
            }

            self.events
                .send(AgentEvent::MemberRemoved {
                    agent: id.to_string(),
                })
                .await;
        }

        Ok(removed)
    }

    /// What `/swarm finish` tells the user, in one board post.
    ///
    /// The post renders as markdown, where a single newline is a soft break that
    /// joins two lines into one paragraph. Every block below is therefore its own
    /// paragraph, and each member is a table row, so the summary reads as a
    /// report instead of one long line.
    fn swarm_summary(&self, view: &crate::swarm_hub::SwarmView) -> String {
        let spent = dx_core::usage::format_usd_str(&view.spent_usd);
        let budget = dx_core::usage::format_usd_str(&view.budget_usd);
        let mut text = format!(
            "@user **Swarm finished** · {} post{} · {spent} of {budget}",
            view.posts.len(),
            if view.posts.len() == 1 { "" } else { "s" },
        );
        let statuses = self.swarm.members_by_status();

        // One row per member: who it was, where it stopped, and where its work
        // sits. A shared member has no branch of its own.
        let mut rows = String::new();

        for member in self.swarm.roster() {
            let status = statuses
                .iter()
                .find(|(name, _)| name == &member.name)
                .map_or("unknown", |(_, status)| status.as_str());
            let branch = self
                .swarm
                .member_worktree(&member.id)
                .and_then(|worktree| worktree.branch)
                .unwrap_or_else(|| "the shared tree".to_owned());

            rows.push_str(&format!("\n| `@{}` | {status} | `{branch}` |", member.name));
        }

        if rows.is_empty() {
            text.push_str("\n\nThe swarm had no members left.");
        } else {
            text.push_str("\n\n| member | state | branch |\n| --- | --- | --- |");
            text.push_str(&rows);
        }

        match &view.integration {
            Some(worktree) => text.push_str(&format!(
                "\n\nIntegration branch `{}` at `{}`.",
                worktree.branch.as_deref().unwrap_or("(detached)"),
                worktree.path.display()
            )),
            None => text.push_str("\n\nNo integration branch: no member needed a worktree."),
        }

        text.push_str(
            "\n\nNothing was merged into your branch and nothing was deleted; the members are \
             removed and keep what they made.",
        );

        text
    }
}

/// Runs member loops for the registry.
///
/// The registry decides who runs and when and never runs a turn itself; this
/// turns each launch into a task. A member that panics is a report, not a
/// registry entry that stays working forever.
#[derive(Debug)]
pub struct SpawnerLauncher {
    state: std::sync::Weak<SpawnerState>,
}

impl SpawnerLauncher {
    pub fn new(state: &Arc<SpawnerState>) -> Self {
        Self {
            state: Arc::downgrade(state),
        }
    }
}

impl MemberLauncher for SpawnerLauncher {
    fn launch(&self, request: SpawnRequest, handle: MemberHandle) {
        let Some(state) = self.state.upgrade() else {
            return;
        };

        let runtime = Arc::new(state.runtime.clone());
        let reported = Arc::clone(&runtime);
        let unreported = request.clone();
        let gate = state.take_spawn_gate(&request.id);
        let lifetime = handle.lifetime.clone();
        let task_guard = state.registry.track_launcher_task();

        tokio::spawn(async move {
            if let Some(gate) = gate {
                tokio::select! {
                    () = gate.notified() => {}
                    () = lifetime.cancelled() => {}
                }
            }

            let result = tokio::spawn(run_member(runtime, request, handle)).await;
            if let Err(error) = result {
                // The member loop only unwinds on a panic: every other exit is
                // a report the loop made itself. The slot has to be released
                // either way, or every later spawn would queue behind a member
                // that can never finish, and the turn has to reach the same
                // finishing path so the event stream, the journal, and the
                // registry agree.
                let (status, summary) = match error.is_cancelled() {
                    true => (
                        ChildStatus::Paused,
                        "the agent was cancelled before it reported".to_owned(),
                    ),
                    false => (
                        ChildStatus::Failed,
                        crate::children::bounded_failure_diagnostic(&format!(
                            "the agent task stopped unexpectedly: {error}"
                        )),
                    ),
                };
                let failure =
                    (status == ChildStatus::Failed).then(|| dx_core::event::MemberFailureRecord {
                        agent: unreported.id.to_string(),
                        turn: 0,
                        message: summary.clone(),
                        position: 0,
                        launch: false,
                    });

                let events = crate::children::exceptional_member_emitter(
                    &reported,
                    &unreported.id,
                    lifetime,
                );

                crate::children::finish_turn(
                    &reported,
                    &unreported,
                    AgentReport {
                        agent: unreported.id.clone(),
                        role: unreported.role.clone(),
                        status,
                        summary,
                        steps: 0,
                        usage: dx_core::usage::Usage::default(),
                        worktree: unreported.worktree.clone(),
                        elapsed_ms: 0,
                    },
                    status,
                    &events,
                    failure.as_ref(),
                )
                .await;
            }

            drop(reported);
            drop(task_guard);
        });
    }
}

/// The members a resumed session restored as interrupted, named for a warning.
///
/// A restored member is `paused` when its last turn was still running when the
/// process ended: the turn died with the process, so its outcome is unknown and
/// nothing is replayed.
pub fn interrupted_members(agents: &Option<Arc<SpawnerState>>) -> Vec<String> {
    let Some(state) = agents else {
        return Vec::new();
    };

    state
        .registry
        .snapshots()
        .into_iter()
        .filter(|snapshot| snapshot.status == ChildStatus::Paused)
        .map(|snapshot| snapshot.name.unwrap_or_else(|| snapshot.id.to_string()))
        .collect()
}

/// What a person reads when a member was interrupted.
pub fn interrupted_warning(label: &str) -> String {
    format!(
        "@{label} was interrupted; the outcome of its last turn is unknown. It continues only \
         when woken."
    )
}

/// Move the task graph and the session binding to another session together.
///
/// Both change while the graph guard is held. Every task change is made, and
/// its journal destination read, under that same guard, so a change always
/// lands in the session whose graph it was made in. Lock order is graph, then
/// binding, everywhere.
fn switch_session(
    tasks: &SharedTasks,
    binding: &std::sync::Mutex<SessionBinding>,
    id: String,
    journal: Option<Arc<SessionJournal>>,
    records: &[TaskRecord],
) {
    let restored = TaskGraph::restore(records.iter().cloned());
    let mut graph = tasks.graph();

    {
        let mut binding = binding.lock().unwrap_or_else(|poison| poison.into_inner());

        binding.id = id.clone();
        binding.journal = journal;
    }

    graph.switch(id, restored);
}

impl std::fmt::Debug for SpawnerState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpawnerState")
            .field("roles", &self.roles.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

/// The session's implementation of the spawn-tool contract.
#[derive(Debug)]
pub struct SessionSpawner {
    state: Arc<SpawnerState>,
}

impl SessionSpawner {
    pub fn new(state: Arc<SpawnerState>) -> Self {
        Self { state }
    }

    /// The profile a spawn pin or a model change resolves to.
    ///
    /// `base` is what an omitted field inherits: the parent's live selection for
    /// a spawn, the member's current profile for `agent_update`. The pin
    /// rules are one function so a model that a spawn would refuse cannot be set
    /// on a member later, or the other way round.
    fn resolve_profile(
        &self,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
        base: &ChildProfile,
        inherited_note: &str,
    ) -> Result<ChildProfile, String> {
        let settings = &self.state.runtime.settings;

        let (
            route,
            model,
            context_limit,
            max_output_tokens,
            supports_images,
            supports_reasoning,
            supports_parallel_tool_calls,
            reasoning_profile,
        ) = match model {
            None => (
                base.route.clone(),
                base.model.clone(),
                base.context_limit,
                base.max_output_tokens,
                base.supports_images,
                base.supports_reasoning,
                base.supports_parallel_tool_calls,
                base.reasoning_profile.clone(),
            ),
            Some(raw) => {
                let pin = crate::model_select::ModelPin::parse(raw)?;

                // A pin decides which credential pays for the child, so an
                // unauthenticated route is refused rather than attempted.
                if let Some((routing, _)) = &self.state.runtime.routing
                    && !routing.provider_authenticated(pin.route)
                {
                    return Err(format!(
                        "`{raw}` needs a credential for {}; run `dx login {}` or `/login {}` first",
                        pin.route.id(),
                        pin.route.id(),
                        pin.route.id()
                    ));
                }

                let catalog = self
                    .state
                    .catalog
                    .read()
                    .unwrap_or_else(|poison| poison.into_inner());
                let resolved = pin
                    .resolve(&catalog, crate::model_select::ModelLimits::of(settings))
                    .map_err(|error| format!("`{raw}`: {error}"))?;

                (
                    Some(resolved.route.id().to_owned()),
                    resolved.model,
                    resolved.context_limit,
                    Some(resolved.max_output_tokens),
                    resolved.supports_images,
                    resolved.supports_reasoning,
                    resolved.supports_parallel_tool_calls,
                    resolved.reasoning_profile,
                )
            }
        };

        let (reasoning_effort, inherited) = match reasoning_effort {
            Some(raw) => (
                ReasoningEffort::parse(raw).ok_or_else(|| {
                    format!(
                        "`{raw}` is not a reasoning level; use {}",
                        ReasoningEffort::ALL
                            .iter()
                            .map(|level| level.label())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                })?,
                false,
            ),
            None => (base.reasoning_effort, true),
        };

        // A level the effective model does not offer is refused, never clamped
        // and never retried on another route: the caller can choose again. A
        // level nobody named has to say so, or the caller retries unchanged.
        if !reasoning_profile.supports(reasoning_effort) {
            let provenance = match inherited {
                true => inherited_note,
                false => "",
            };

            return Err(format!(
                "`{model}` does not offer reasoning effort `{}`; it offers {}{provenance}",
                reasoning_effort.label(),
                reasoning_profile
                    .levels()
                    .iter()
                    .map(|level| level.label())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }

        Ok(ChildProfile {
            route,
            model,
            context_limit,
            max_output_tokens,
            supports_images,
            supports_reasoning,
            supports_parallel_tool_calls,
            reasoning_effort,
            reasoning_profile,
        })
    }

    /// The profile an omitted spawn field inherits from the parent's selection.
    fn profile_of_parent(parent: &SpawnContext) -> ChildProfile {
        ChildProfile {
            route: None,
            model: parent.model.clone(),
            context_limit: parent
                .context_limit
                .unwrap_or(dx_core::DEFAULT_CONTEXT_LIMIT_FALLBACK),
            max_output_tokens: parent.max_output_tokens,
            supports_images: parent.supports_images,
            supports_reasoning: parent.supports_reasoning,
            supports_parallel_tool_calls: parent.supports_parallel_tool_calls,
            reasoning_effort: parent.reasoning_effort,
            reasoning_profile: parent.reasoning_profile.clone(),
        }
    }
}

#[async_trait]
impl AgentSpawner for SessionSpawner {
    fn role(&self, name: &str) -> Option<RoleProfile> {
        self.state.roles.get(name).cloned()
    }

    fn preflight(&self, selection: &SpawnSelection) -> Result<ChildProfile, String> {
        let base = Self::profile_of_parent(&selection.parent);

        self.resolve_profile(
            selection.model.as_deref(),
            selection.reasoning_effort.as_deref(),
            &base,
            " (inherited from your current selection; name a reasoning_effort this model offers)",
        )
    }

    fn registry(&self) -> AgentRegistry {
        self.state.registry.clone()
    }

    fn active_swarm(&self) -> Option<String> {
        self.state.swarm.active_name()
    }

    fn worktrees(&self) -> Arc<dyn Worktrees> {
        Arc::<SessionWorktrees>::clone(&self.state.worktrees)
    }

    async fn allocate(&self, isolation: Isolation) -> Result<AgentId, String> {
        // A repository can appear after this session started: the user or an
        // agent may initialize one. Probe again before the branch scan for an
        // isolated child, so its id is allocated above the branches that now
        // exist and a worktree can be cut from the commit that now exists.
        // Shared children need no worktree, so they never pay for the probe.
        if isolation.is_worktree() {
            self.state.worktrees.refresh_if_unavailable().await;
        }

        // The registry restarts at zero in every process, while a resumed
        // session keeps its children's journals, worktrees, and branches.
        let session_dir = self
            .state
            .runtime
            .paths
            .session_dir(&self.state.runtime.session_id());
        let mut taken =
            crate::child_journal::ChildJournal::existing_agents(&session_dir).map_err(|error| {
                format!(
                    "cannot list the child journals in {}: {error}",
                    session_dir.display()
                )
            })?;

        taken.extend(self.state.worktrees.existing().await);

        Ok(self.state.registry.allocate_after(&taken))
    }

    async fn start(&self, request: SpawnRequest) -> Result<(), String> {
        // Pin the session once, before the member loop exists: the roster
        // record, the child's journal directory, and its request namespace all
        // name this id even if a switch lands before the loop is first polled.
        let state = Arc::clone(&self.state);
        let mut request = request;

        request.session_id = state.runtime.session_id();

        // A request the registry would refuse must leave no roster entry behind:
        // a resumed session would restore a member that never started. The
        // registry re-checks everything under the lock it inserts under, so this
        // only decides what is worth recording.
        state.registry.check_registerable(&request)?;

        // A swarm member works in a checkout of the swarm's branch: one of its
        // own, cut from the integration tip, or the integration worktree itself
        // for a checker. Both are created here, before the roster entry, so the
        // record carries the worktree the member really ran in and a refused
        // spawn records nothing.
        if let Some(worktree) = state.member_worktree(&request).await? {
            request.worktree = Some(worktree);
        }

        // The roster entry is written before the member can end its first turn,
        // so the journal order is the order the member lived. A failure to
        // append must not strand the member: its own journal is authoritative.
        if let Some(journal) = state.runtime.journal()
            && let Err(_error) = journal
                .append(crate::session::JournalRecord::MemberAdded {
                    request: Box::new(request.clone()),
                })
                .await
        {
            tracing::warn!(
                target: "dx::agents",
                agent = %request.id,
                "cannot journal the spawn"
            );
        }

        // The registry launches the loop and schedules the first turn, so the
        // live member exists before display capacity can suspend this operation.
        // Its loop waits on a gate until `AgentSpawned` is published or this
        // future is dropped, preserving event order without leaving a journaled
        // member absent from the registry.
        let gate = Arc::new(tokio::sync::Notify::new());
        state.put_spawn_gate(&request.id, Arc::clone(&gate));

        struct SpawnGateGuard {
            state: Arc<SpawnerState>,
            id: AgentId,
            gate: Arc<tokio::sync::Notify>,
        }

        impl Drop for SpawnGateGuard {
            fn drop(&mut self) {
                self.state.take_spawn_gate(&self.id);
                self.gate.notify_one();
            }
        }

        let spawn_guard = SpawnGateGuard {
            state: Arc::clone(&state),
            id: request.id.clone(),
            gate,
        };

        state.registry.register(request.clone())?;

        let spawned = AgentEvent::AgentSpawned {
            agent: request.id.to_string(),
            role: request.role.clone(),
            isolation: request.isolation.as_str().to_owned(),
            worktree: request
                .worktree
                .as_ref()
                .map(|tree| tree.path.display().to_string()),
        };

        state.events.send(spawned).await;
        drop(spawn_guard);

        // A member that joined a swarm owes the board its brief. It is posted
        // from the coordinator and marked read for the member, whose first turn
        // already carries the prompt, so no extra turn is spent on it.
        if let Err(_error) = state.swarm.member_joined(&request).await {
            tracing::warn!(
                target: "dx::swarm",
                agent = %request.id,
                "cannot post the member's brief"
            );
        }

        // A first turn that waits for a slot has no loop running yet to
        // announce it, so the queued state is published here. When the slot
        // frees, the member loop's own `working` state replaces it.
        if let Some(snapshot) = state
            .registry
            .snapshots_of(std::slice::from_ref(&request.id))
            .pop()
            && snapshot.queued
        {
            state
                .events
                .send(AgentEvent::MemberState {
                    agent: request.id.to_string(),
                    name: request.name.clone(),
                    status: ChildStatus::Sleeping,
                    queued: true,
                })
                .await;
        }

        Ok(())
    }

    async fn steer(&self, agent: &AgentId, message: String) -> Result<WakeOutcome, String> {
        let state = &self.state;
        let was_queued = state
            .registry
            .snapshots_of(std::slice::from_ref(agent))
            .first()
            .is_some_and(|snapshot| snapshot.queued);

        // A member that still owes board posts is woken with them: a pause drops
        // the notice that carried them, and the message is its next turn either
        // way. The notice is dropped again if the member turns out to have read
        // it, and the message always runs.
        let outcome = match state.swarm.unread_notice(agent) {
            Some((notice, upto)) => state
                .registry
                .wake_board_message(agent, notice, upto, message)?,
            None => state.registry.wake(agent, message)?,
        };

        // A steer that restarts a paused member is the swarm moving again, so a
        // hold a `Ctrl-C` took off the watchdog comes off with it. The user asked
        // for this turn; the swarm is no longer one they stopped.
        state.swarm.note_swarm_moved();

        // A wake that waits for a slot has no turn to announce it, so the
        // transition is recorded here. Without it the member would look idle
        // in every frontend until a slot freed.
        if outcome == WakeOutcome::Queued
            && !was_queued
            && let Some(snapshot) = state
                .registry
                .snapshots_of(std::slice::from_ref(agent))
                .pop()
        {
            if let Some(journal) = state.runtime.journal()
                && let Err(_error) = journal
                    .append(crate::session::JournalRecord::MemberState {
                        agent: agent.to_string(),
                        status: ChildStatus::Sleeping,
                    })
                    .await
            {
                tracing::warn!(
                    target: "dx::agents",
                    agent = %agent,
                    "cannot journal the queued wake"
                );
            }

            state
                .events
                .send(AgentEvent::MemberState {
                    agent: agent.to_string(),
                    name: snapshot.name,
                    status: ChildStatus::Sleeping,
                    queued: true,
                })
                .await;
        }

        Ok(outcome)
    }

    async fn remove(&self, agents: &[AgentId]) -> Result<(), String> {
        self.state.remove_members(agents).await.map(|_removed| ())
    }

    async fn update(
        &self,
        agent: &AgentId,
        model: Option<String>,
        reasoning_effort: Option<String>,
    ) -> Result<ChildProfile, String> {
        let state = &self.state;
        let base = state
            .registry
            .profile(agent)
            .ok_or_else(|| format!("unknown agent `{agent}`"))?;
        let profile = self.resolve_profile(
            model.as_deref(),
            reasoning_effort.as_deref(),
            &base,
            " (inherited from the member's current setting; name a reasoning_effort this model \
             offers)",
        )?;

        // The registry owns the state rule: only a sleeping (not queued) or
        // paused member may change, because a turn in flight named a model.
        state.registry.set_profile(agent, profile.clone())?;

        // Recorded here rather than in the member loop: a restored member has no
        // loop yet, and the roster has to remember the change for the resume
        // that follows.
        if let Some(journal) = state.runtime.journal()
            && let Err(_error) = journal
                .append(crate::session::JournalRecord::MemberModel {
                    agent: agent.to_string(),
                    profile: profile.clone(),
                })
                .await
        {
            tracing::warn!(
                target: "dx::agents",
                agent = %agent,
                "cannot journal the member's model"
            );
        }

        state
            .events
            .send(AgentEvent::MemberModel {
                agent: agent.to_string(),
                model: profile.model.clone(),
                reasoning_effort: Some(profile.reasoning_effort.label().to_owned()),
            })
            .await;

        Ok(profile)
    }
}

/// One entry on the task writer's queue.
pub enum TaskWrite {
    /// A task change and the journal it belongs to, chosen when the change
    /// was made.
    Record {
        journal: Arc<SessionJournal>,
        record: TaskRecord,
    },
    /// Acknowledged once every entry queued before it has been handled.
    Barrier(tokio::sync::oneshot::Sender<()>),

    /// Stops the writer task so teardown tests can exercise a failed barrier.
    #[cfg(test)]
    Stop,
}

/// Start the single writer that appends task records, and return its queue.
///
/// Appends go through one ordered channel drained by a single task. Spawning
/// a writer per change would race, and a record that landed out of order
/// would apply an update before the creation it refers to. Each record
/// carries its journal, chosen when the change was made, so a session switch
/// between the change and the append cannot redirect it.
pub fn spawn_task_writer() -> tokio::sync::mpsc::UnboundedSender<TaskWrite> {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<TaskWrite>();

    tokio::spawn(async move {
        while let Some(write) = receiver.recv().await {
            let (journal, record) = match write {
                TaskWrite::Record { journal, record } => (journal, record),
                TaskWrite::Barrier(ack) => {
                    let _ = ack.send(());

                    continue;
                }
                #[cfg(test)]
                TaskWrite::Stop => break,
            };

            if let Err(_error) = journal
                .append(crate::session::JournalRecord::Task(record))
                .await
            {
                tracing::warn!(
                    target: "dx::tasks",
                    session = %journal.id(),
                    "cannot journal a task change"
                );
            }
        }
    });

    sender
}

/// Records task changes in the root journal and broadcasts them.
pub struct JournalTaskSink {
    pub records: tokio::sync::mpsc::UnboundedSender<TaskWrite>,
    /// The session the graph currently belongs to. The sink is only called
    /// while the graph guard is held, and a switch moves the graph and this
    /// binding under that guard, so the journal read here is always the one
    /// for the graph the change was made in.
    pub binding: Arc<std::sync::Mutex<SessionBinding>>,
    pub events: EventEmitter,
}

impl JournalTaskSink {
    fn record(&self, record: TaskRecord) {
        let journal = self
            .binding
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .journal
            .clone();

        // A run that keeps no journal records nothing.
        let Some(journal) = journal else {
            return;
        };

        let _ = self.records.send(TaskWrite::Record { journal, record });
    }
}

impl std::fmt::Debug for JournalTaskSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JournalTaskSink").finish_non_exhaustive()
    }
}

#[async_trait]
impl TaskSink for JournalTaskSink {
    fn created(
        &self,
        title: &str,
        id: &dx_core::task::TaskId,
        deps: &[dx_core::task::TaskId],
    ) -> Vec<AgentEvent> {
        self.record(TaskRecord::Created {
            id: Some(id.clone()),
            title: title.to_owned(),
            deps: deps.to_vec(),
        });

        vec![AgentEvent::TaskChanged {
            id: id.to_string(),
            title: title.to_owned(),
            state: dx_core::task::TaskState::Pending,
            blocked: false,
        }]
    }

    fn changed(&self, graph: &TaskGraph, id: &dx_core::task::TaskId) -> Vec<AgentEvent> {
        let Some(task) = graph.get(id).cloned() else {
            return Vec::new();
        };

        self.record(TaskRecord::Updated {
            id: task.id.clone(),
            state: task.state,
        });

        vec![AgentEvent::TaskChanged {
            id: task.id.to_string(),
            title: task.title.clone(),
            state: task.state,
            blocked: graph.blocked(&task.id),
        }]
    }

    fn dependency_added(
        &self,
        id: &dx_core::task::TaskId,
        dep: &dx_core::task::TaskId,
    ) -> Vec<AgentEvent> {
        self.record(TaskRecord::DependencyAdded {
            id: id.clone(),
            dep: dep.clone(),
        });

        Vec::new()
    }

    async fn publish(&self, events: Vec<AgentEvent>) {
        for event in events {
            self.events.send(event).await;
        }
    }
}

/// Discover the worktree source for a session.
///
/// A project outside Git is not an error here: read-only children can still run
/// shared. Only a child that asks for `worktree` isolation is refused, and it is
/// refused with an error rather than silently sharing the tree. The inputs are
/// kept on the handle, so an isolated spawn probes again after the user or an
/// agent initializes a repository; the returned source is rebound to each new
/// session by [`SpawnerState::rebind`].
///
/// Runs on the blocking pool: `discover` executes `git rev-parse`, and doing that
/// inline in an async function would block a runtime worker. The pty tests run on
/// a two-worker runtime, where blocking both is enough to stall the interface.
pub async fn discover_worktrees(
    settings: &crate::config::Settings,
    paths: &crate::state::StatePaths,
    session: &str,
) -> Arc<SessionWorktrees> {
    let state_root = settings
        .agents
        .worktree_root
        .clone()
        .unwrap_or_else(|| paths.root.clone());
    let worktrees = SessionWorktrees::discovering(&settings.root.path, &state_root, session);

    worktrees.refresh_if_unavailable().await;

    Arc::new(worktrees)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use dx_core::ProviderError;
    use dx_core::policy::Mode;
    use dx_core::provider::{
        ModelInfo, Provider, ProviderRequest, ProviderStream, ReasoningEffort, ReasoningProfile,
    };
    use dx_core::subagent::{
        AgentId, AgentLimits, AgentNotice, AgentRegistry, AgentReport, ChildProfile, ChildStatus,
        Isolation, SpawnRequest,
    };
    use dx_core::task::{TaskGraph, TaskId, TaskRecord, TaskState};
    use dx_core::tool::{Tool, ToolCall, ToolContext, ToolRegistry};
    use dx_core::worktree::Worktrees;
    use dx_tools::agent_tools::{AgentSpawner, SpawnSelection};
    use dx_tools::task_tools::{SharedTasks, TaskCreateTool, TaskUpdateTool, pin_task_tools};
    use serde_json::json;
    use tempfile::TempDir;

    use super::{JournalTaskSink, SessionSpawner, SpawnerState, spawn_task_writer, switch_session};
    use crate::child_journal::ChildJournal;
    use crate::children::{ChildRuntime, RootView, SessionBinding};
    use crate::session::SessionJournal;
    use crate::state::StatePaths;
    use crate::usage::UsageLedger;
    use crate::worktrees::{GitWorktrees, SessionWorktrees};

    struct Fixture {
        _dir: TempDir,
        paths: StatePaths,
        /// The project the session works in, a Git repository in `git_fixture`.
        project: std::path::PathBuf,
        first: Arc<SessionJournal>,
        second: Arc<SessionJournal>,
        binding: Arc<std::sync::Mutex<SessionBinding>>,
        tasks: Arc<SharedTasks>,
        context: ToolContext,
        /// The spawn tool's own view: the registry, the runtime the next child is
        /// built from, and the graph both are pinned to.
        state: Arc<SpawnerState>,
        /// Every request the fixture's routed children sent, by route.
        billed: Billed,
    }

    /// Two real journals, with the task graph and binding on the first.
    async fn fixture() -> Fixture {
        build_fixture(false).await
    }

    /// The same fixture in a committed Git repository, with a real worktree source.
    async fn git_fixture() -> Fixture {
        build_fixture(true).await
    }

    /// A fixture whose session routes through a real [`RoutingProvider`], with
    /// OpenRouter and OpenCode Go authenticated, so a model pin can be checked
    /// against the route that would bill it.
    async fn routed_fixture() -> Fixture {
        build_fixture_with(false, true, crate::children::tests::test_settings()).await
    }

    /// The same, with configuration-derived reasoning mappings in place.
    async fn routed_fixture_with(settings: crate::config::Settings) -> Fixture {
        build_fixture_with(false, true, settings).await
    }

    async fn build_fixture(git_project: bool) -> Fixture {
        build_fixture_with(git_project, false, crate::children::tests::test_settings()).await
    }

    async fn build_fixture_with(
        git_project: bool,
        routed: bool,
        settings: crate::config::Settings,
    ) -> Fixture {
        let dir = TempDir::new().expect("temp dir");
        let paths = StatePaths {
            root: dir.path().join("state"),
            sessions: dir.path().join("state/sessions"),
            usage: dir.path().join("state/usage"),
        };
        let project = dir.path().join("project");

        std::fs::create_dir_all(&project).expect("project");

        if git_project {
            crate::worktrees::tests::commit_project(&project);
        }

        let ledger = Arc::new(UsageLedger::open(&paths));
        let open = || {
            SessionJournal::create(
                &paths,
                &project,
                None,
                Mode::Coding,
                ReasoningEffort::Default,
                Arc::clone(&ledger),
            )
        };
        let first = Arc::new(open().await.expect("first journal"));
        let second = Arc::new(open().await.expect("second journal"));

        let binding = Arc::new(std::sync::Mutex::new(SessionBinding {
            id: first.id().to_string(),
            journal: Some(Arc::clone(&first)),
        }));
        // The sink and the spawner share one writer, as they do in production.
        // A barrier then drains every queued task record, whichever seam queued
        // it, so a test can read the journal without polling.
        let task_records = spawn_task_writer();
        let tasks = Arc::new(SharedTasks::new(
            TaskGraph::new(),
            first.id().to_string(),
            Arc::new(JournalTaskSink {
                records: task_records.clone(),
                binding: Arc::clone(&binding),
                events: crate::runtime::stream::Publisher::open(1)
                    .0
                    .emitter(tokio_util::sync::CancellationToken::new()),
            }),
        ));

        let registry = AgentRegistry::new(AgentLimits::default());
        let worktrees = match git_project {
            true => Arc::new(SessionWorktrees::discovered(
                GitWorktrees::discover(&project, &paths.root, first.id().as_str())
                    .expect("the fixture project is a repository"),
            )),
            false => Arc::new(SessionWorktrees::unavailable()),
        };
        let billed = Billed::default();
        let routing = routed.then(|| {
            let client = |route: &'static str| {
                Arc::new(RecordingProvider {
                    route,
                    billed: billed.clone(),
                }) as Arc<dyn Provider>
            };

            (
                Arc::new(crate::providers::RoutingProvider::from_clients(
                    Some(client("openrouter")),
                    Some(client("opencode-go")),
                )),
                Arc::new(std::sync::Mutex::new(crate::providers::Route::OpenRouter))
                    as crate::providers::RouteCell,
            )
        });

        let swarm = Arc::new(crate::swarm_hub::SwarmHub::new(
            registry.clone(),
            Arc::clone(&binding),
            crate::runtime::stream::Publisher::open(1)
                .0
                .emitter(tokio_util::sync::CancellationToken::new()),
            Arc::new(std::sync::Mutex::new(None)),
            false,
            crate::config::SwarmSettings::default().budget,
        ));
        let runtime = ChildRuntime {
            provider: Arc::new(NoProvider),
            routing,
            root: Arc::new(std::sync::RwLock::new(RootView {
                tools: Arc::new(ToolRegistry::new()),
                system_coding: "coding rules".to_owned(),
                system_plan: "plan rules".to_owned(),
            })),
            context: ToolContext::new(project.clone(), project.clone()),
            max_output_tokens: 8_192,
            roles: Arc::new(std::collections::BTreeMap::new()),
            settings: Arc::new(settings),
            paths: paths.clone(),
            binding: Arc::clone(&binding),
            tasks: Some(Arc::clone(&tasks)),
            ledger: None,
            registry: registry.clone(),
            publisher: crate::runtime::stream::Publisher::open(1).0,
            wake: Arc::new(std::sync::Mutex::new(None)),
            swarm: Arc::clone(&swarm),
            member_failures: Default::default(),
        };
        let state = Arc::new(SpawnerState {
            registry,
            tasks: Arc::clone(&tasks),
            runtime,
            swarm,
            worktrees,
            catalog: Arc::new(std::sync::RwLock::new(Vec::new())),
            events: crate::runtime::stream::Publisher::open(1)
                .0
                .emitter(tokio_util::sync::CancellationToken::new()),
            roles: std::collections::BTreeMap::new(),
            wake: Arc::new(std::sync::Mutex::new(None)),
            task_writer: task_records,
            spawn_gates: Default::default(),
        });

        // The real launcher: a fixture that starts a member runs the same loop
        // the process does.
        state
            .registry
            .set_launcher(Arc::new(super::SpawnerLauncher::new(&state)));

        Fixture {
            context: ToolContext::new(project.clone(), project.clone()),
            _dir: dir,
            paths,
            project,
            first,
            second,
            binding,
            tasks,
            state,
            billed,
        }
    }

    impl Fixture {
        fn switch_to_second(&self, records: &[TaskRecord]) {
            switch_session(
                &self.tasks,
                &self.binding,
                self.second.id().to_string(),
                Some(Arc::clone(&self.second)),
                records,
            );
        }

        /// The task records a journal holds on disk.
        fn journaled(&self, journal: &SessionJournal) -> Vec<TaskRecord> {
            let path = self.paths.journal_path(journal.id().as_str());
            let text = std::fs::read_to_string(path).expect("journal");

            text.lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("json line"))
                .filter(|line| line["kind"] == "task")
                .map(|line| serde_json::from_value(line).expect("task record"))
                .collect()
        }

        /// Wait until `journal` holds `record`.
        ///
        /// The writer appends in queue order, so once the record queued last
        /// is on disk, every record queued before it has been written too.
        async fn wait_for(&self, journal: &SessionJournal, record: &TaskRecord) {
            tokio::time::timeout(Duration::from_secs(10), async {
                while !self.journaled(journal).contains(record) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the writer drains the queue");
        }
    }

    async fn run(tool: &dyn Tool, context: &ToolContext, arguments: serde_json::Value) {
        tool.execute(&ToolCall::new("call", tool.spec().name, arguments), context)
            .await
            .expect("tool succeeds");
    }

    fn created(id: &str, title: &str) -> TaskRecord {
        TaskRecord::Created {
            id: Some(TaskId::new(id)),
            title: title.to_owned(),
            deps: Vec::new(),
        }
    }

    fn updated(id: &str, state: TaskState) -> TaskRecord {
        TaskRecord::Updated {
            id: TaskId::new(id),
            state,
        }
    }

    #[tokio::test]
    async fn a_task_change_queued_before_a_switch_lands_in_its_own_session() {
        let fixture = fixture().await;
        let create = TaskCreateTool::new(Arc::clone(&fixture.tasks));

        // The change is queued in the first session, and the switch happens
        // before the writer has had a chance to drain it.
        run(&create, &fixture.context, json!({ "title": "schema" })).await;
        fixture.switch_to_second(&[]);
        run(&create, &fixture.context, json!({ "title": "parser" })).await;

        fixture
            .wait_for(&fixture.second, &updated("task-1", TaskState::Pending))
            .await;

        assert_eq!(
            fixture.journaled(&fixture.first),
            vec![
                created("task-1", "schema"),
                updated("task-1", TaskState::Pending),
            ]
        );
        assert_eq!(
            fixture.journaled(&fixture.second),
            vec![
                created("task-1", "parser"),
                updated("task-1", TaskState::Pending),
            ]
        );
    }

    #[tokio::test]
    async fn a_child_outliving_a_switch_cannot_touch_the_new_session() {
        let fixture = fixture().await;
        let first_id = fixture.first.id().to_string();
        let create = TaskCreateTool::new(Arc::clone(&fixture.tasks));

        // The child's tools are pinned to the session that spawned it.
        let mut child = ToolRegistry::new();

        child.register(TaskUpdateTool::new(Arc::clone(&fixture.tasks)));
        pin_task_tools(&mut child, &fixture.tasks, &first_id);

        let child_update = child.get("task_update").expect("pinned tool");

        run(&create, &fixture.context, json!({ "title": "delegated" })).await;
        run(
            child_update.as_ref(),
            &fixture.context,
            json!({ "id": "task-1", "state": "in_progress" }),
        )
        .await;

        // The session switched to has its own, unrelated task-1.
        fixture.switch_to_second(&[created("task-1", "unrelated")]);

        let refused = child_update
            .execute(
                &ToolCall::new(
                    "late",
                    "task_update",
                    json!({ "id": "task-1", "state": "completed" }),
                ),
                &fixture.context,
            )
            .await;

        assert!(refused.is_err(), "a stale child's task update is refused");

        run(&create, &fixture.context, json!({ "title": "marker" })).await;
        fixture
            .wait_for(&fixture.second, &updated("task-2", TaskState::Pending))
            .await;

        assert_eq!(
            fixture.journaled(&fixture.second),
            vec![
                created("task-2", "marker"),
                updated("task-2", TaskState::Pending),
            ],
            "nothing from the abandoned child reached the new session"
        );

        let unrelated = fixture.tasks.graph().get(&TaskId::new("task-1")).cloned();

        assert_eq!(
            unrelated.map(|task| (task.title, task.state)),
            Some(("unrelated".to_owned(), TaskState::Pending))
        );

        // The first session keeps what the child did before the switch.
        assert_eq!(
            fixture.journaled(&fixture.first),
            vec![
                created("task-1", "delegated"),
                updated("task-1", TaskState::Pending),
                updated("task-1", TaskState::InProgress),
            ]
        );
    }

    /// A spawn starts a member and touches nothing else: the dependency-linked
    /// graph the dashboard publishes and the task records the journal keeps are
    /// exactly what the model left before the spawn.
    #[tokio::test]
    async fn spawning_a_real_member_leaves_the_task_graph_unchanged() {
        let fixture = fixture().await;
        let create = TaskCreateTool::new(Arc::clone(&fixture.tasks));
        let update = TaskUpdateTool::new(Arc::clone(&fixture.tasks));

        run(
            &create,
            &fixture.context,
            json!({ "title": "write parser" }),
        )
        .await;
        run(
            &create,
            &fixture.context,
            json!({ "title": "run tests", "deps": ["task-1"] }),
        )
        .await;
        run(
            &create,
            &fixture.context,
            json!({ "title": "land", "deps": ["task-1", "task-2"] }),
        )
        .await;
        run(
            &update,
            &fixture.context,
            json!({ "id": "task-1", "state": "in_progress" }),
        )
        .await;

        fixture
            .state
            .flush_task_writer()
            .await
            .expect("the task writer drains");

        let published = fixture.tasks.graph().rows();
        let recorded = fixture.journaled(&fixture.first);

        // The barrier drained every queued seed record, so this is the model's
        // whole linked graph, not a partially written one.
        assert_eq!(published.len(), 3, "the seeded graph is incomplete");
        assert_eq!(
            published[2].deps,
            vec![TaskId::new("task-1"), TaskId::new("task-2")],
            "the seeded graph lost its link"
        );
        assert_eq!(
            recorded.last(),
            Some(&updated("task-1", TaskState::InProgress)),
            "the last seeded record did not reach the journal"
        );

        SessionSpawner::new(Arc::clone(&fixture.state))
            .start(spawn_request("a1", fixture.first.id().as_str()))
            .await
            .expect("the member starts");

        // Anything the spawn queued is on disk before the journal is read.
        fixture
            .state
            .flush_task_writer()
            .await
            .expect("the task writer drains");

        assert_eq!(
            fixture.state.registry.snapshots().len(),
            1,
            "the fixture's normal spawn path did not start a member"
        );
        assert_eq!(
            fixture.tasks.graph().rows(),
            published,
            "a spawn changed the task graph the dashboard publishes"
        );
        assert_eq!(
            fixture.journaled(&fixture.first),
            recorded,
            "a spawn recorded a task change"
        );
    }

    /// One recorded request: billing route, model id, output budget.
    type BilledRequest = (String, String, Option<u32>);

    /// Every request a routed child sent, as `(route, model, output budget)`.
    ///
    /// The route is the credential that would have paid, which is what a model
    /// pin must decide; the budget shows whose metadata shaped the request.
    #[derive(Clone, Default)]
    struct Billed(Arc<std::sync::Mutex<Vec<BilledRequest>>>);

    impl Billed {
        fn len(&self) -> usize {
            self.0
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .len()
        }

        /// Every request in arrival order.
        fn requests(&self) -> Vec<BilledRequest> {
            self.0
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone()
        }
    }

    /// A route client that records the request and ends the turn at once.
    struct RecordingProvider {
        route: &'static str,
        billed: Billed,
    }

    #[async_trait]
    impl Provider for RecordingProvider {
        async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
            Ok(Vec::new())
        }

        fn stream(&self, request: ProviderRequest) -> ProviderStream {
            self.billed
                .0
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push((
                    self.route.to_owned(),
                    request.model,
                    request.max_output_tokens,
                ));

            Box::pin(futures_util::stream::empty())
        }
    }

    /// A provider that never streams: these tests start children but do not let
    /// them talk to a model.
    struct NoProvider;

    #[async_trait]
    impl Provider for NoProvider {
        async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
            Ok(Vec::new())
        }

        fn stream(&self, _request: ProviderRequest) -> ProviderStream {
            Box::pin(futures_util::stream::empty())
        }
    }

    fn spawn_request(id: &str, session: &str) -> SpawnRequest {
        SpawnRequest {
            id: AgentId::new(id),
            name: None,
            group: None,
            swarm: None,
            brief: None,
            role: "worker".to_owned(),
            prompt: "look at the parser".to_owned(),
            system_prompt: None,
            isolation: Isolation::Shared,
            tools: None,
            profile: ChildProfile {
                route: None,
                model: "vendor/model".to_owned(),
                context_limit: 128_000,
                max_output_tokens: Some(8_192),
                supports_images: None,
                supports_reasoning: None,
                supports_parallel_tool_calls: None,
                reasoning_effort: ReasoningEffort::Default,
                reasoning_profile: ReasoningProfile::unknown(),
            },
            mode: Mode::Coding,
            session_id: session.to_owned(),
            worktree: None,
        }
    }

    fn report(agent: &str) -> AgentReport {
        AgentReport {
            agent: AgentId::new(agent),
            role: "worker".to_owned(),
            status: ChildStatus::Sleeping,
            summary: "done".to_owned(),
            steps: 1,
            usage: dx_core::usage::Usage::default(),
            worktree: None,
            elapsed_ms: 1,
        }
    }

    impl Fixture {
        /// The records of one `kind` a root journal holds on disk.
        fn records(&self, journal: &SessionJournal, kind: &str) -> Vec<serde_json::Value> {
            let path = self.paths.journal_path(journal.id().as_str());
            let text = std::fs::read_to_string(path).expect("journal");

            text.lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("json line"))
                .filter(|line| line["kind"] == kind)
                .collect()
        }
    }

    /// Wait for a file the spawn path creates on another task.
    async fn wait_for_file(path: &std::path::Path) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !path.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{} was never created", path.display()));
    }

    #[tokio::test]
    async fn a_rebind_points_the_next_children_at_the_new_session() {
        let fixture = fixture().await;
        let spawner = SessionSpawner::new(Arc::clone(&fixture.state));

        // A task and a running child of the first session, with the child's report
        // already queued for the parent.
        let create = TaskCreateTool::new(Arc::clone(&fixture.tasks));

        run(&create, &fixture.context, json!({ "title": "schema" })).await;

        fixture
            .state
            .registry
            .register(spawn_request("a1", fixture.first.id().as_str()))
            .expect("a child fits in the registry");

        let notices = fixture.state.registry.notices_for(&AgentId::new("a1"));

        notices.push(AgentNotice {
            report: report("a1"),
        });

        fixture
            .state
            .rebind(
                Some(Arc::clone(&fixture.second)),
                &[created("task-7", "restored")],
                Vec::new(),
                None,
            )
            .await;

        assert_eq!(
            fixture.state.runtime.session_id(),
            fixture.second.id().as_str(),
            "the runtime the next child is built from names the new session"
        );
        assert_eq!(
            fixture
                .state
                .runtime
                .journal()
                .map(|journal| journal.id().to_string()),
            Some(fixture.second.id().to_string()),
            "the root journal of the next child is the new session's"
        );
        assert!(
            fixture.state.registry.is_empty(),
            "the child of the session left behind is stopped and forgotten"
        );
        assert!(
            notices.is_empty(),
            "a stale report cannot be delivered into the new session"
        );
        let graph = fixture.state.tasks.graph();

        assert!(
            graph.get(&TaskId::new("task-7")).is_some(),
            "the new session's graph is restored"
        );
        assert!(
            graph.get(&TaskId::new("task-1")).is_none(),
            "the graph of the session left behind is gone, not merged"
        );

        drop(graph);

        // A child spawned after the switch records into the session switched to.
        // Its request names a session of the caller's choosing, which the spawner
        // overwrites with the bound one.
        spawner
            .start(spawn_request("a2", "the-caller-does-not-choose"))
            .await
            .expect("the new session has room for a child");

        let in_second = ChildJournal::path_for(
            &fixture.paths.session_dir(fixture.second.id().as_str()),
            "a2",
        );

        wait_for_file(&in_second).await;

        assert!(
            !ChildJournal::path_for(
                &fixture.paths.session_dir(fixture.first.id().as_str()),
                "a2"
            )
            .exists(),
            "the child journal did not land in the session left behind"
        );

        let spawned = fixture.records(&fixture.second, "member_added");

        assert_eq!(spawned.len(), 1, "{spawned:?}");
        assert_eq!(spawned[0]["request"]["id"], json!("a2"));
        assert_eq!(spawned[0]["request"]["role"], json!("worker"));
        assert!(
            fixture.records(&fixture.first, "member_added").is_empty(),
            "the session left behind records no spawn of the new one"
        );
    }

    #[tokio::test]
    async fn a_rebind_names_and_scans_worktrees_after_the_session_switched_to() {
        let fixture = git_fixture().await;
        let spawner = SessionSpawner::new(Arc::clone(&fixture.state));
        let first = fixture.first.id().to_string();
        let second = fixture.second.id().to_string();

        // One orphaned branch per session: the branch of the session switched to
        // has to decide the next id, and the one left behind must not.
        crate::worktrees::tests::git(&fixture.project, &["branch", &format!("dx/{first}/a2")]);
        crate::worktrees::tests::git(&fixture.project, &["branch", &format!("dx/{second}/a4")]);

        let before = spawner
            .allocate(Isolation::Worktree)
            .await
            .expect("the first session has room");

        assert_eq!(
            before.as_str(),
            "a3",
            "allocation scans the session that is running"
        );

        let tree = fixture
            .state
            .worktrees
            .create(&before)
            .await
            .expect("created");

        assert_eq!(
            tree.branch.as_deref(),
            Some(format!("dx/{first}/a3").as_str()),
            "the branch names the session that is running"
        );

        fixture
            .state
            .rebind(Some(Arc::clone(&fixture.second)), &[], Vec::new(), None)
            .await;

        let after = spawner
            .allocate(Isolation::Worktree)
            .await
            .expect("the new session has room");

        assert_eq!(
            after.as_str(),
            "a5",
            "allocation follows the session switched to"
        );

        let tree = fixture
            .state
            .worktrees
            .create(&after)
            .await
            .expect("created");

        assert_eq!(
            tree.branch.as_deref(),
            Some(format!("dx/{second}/a5").as_str()),
            "the branch names the session switched to"
        );

        let session_root = fixture.paths.root.join("worktrees").join(&second);

        assert_eq!(
            tree.path,
            session_root.join("a5"),
            "the worktree lives under the session switched to"
        );
    }

    #[tokio::test]
    async fn a_rebind_without_a_journal_names_the_next_children_as_a_run() {
        let fixture = fixture().await;
        let create = TaskCreateTool::new(Arc::clone(&fixture.tasks));

        run(&create, &fixture.context, json!({ "title": "schema" })).await;

        // What `/new-session` in a run that keeps no journal does.
        fixture.state.rebind(None, &[], Vec::new(), None).await;

        assert_eq!(fixture.state.runtime.session_id(), "run");
        assert!(
            fixture.state.runtime.journal().is_none(),
            "a run that keeps no journal keeps none after the switch"
        );
        assert_eq!(
            fixture
                .paths
                .session_dir(&fixture.state.runtime.session_id()),
            fixture.paths.sessions.join("run"),
            "child journals of the run land in the run's own directory"
        );
        assert!(
            fixture
                .state
                .tasks
                .graph()
                .get(&TaskId::new("task-1"))
                .is_none(),
            "the graph of the session left behind is gone, not merged"
        );
    }
    /// The parent's live selection, distinct in every field so a value taken
    /// from the wrong source is visible.
    fn parent_selection() -> dx_core::SpawnContext {
        dx_core::SpawnContext {
            model: "vendor/parent".to_owned(),
            context_limit: Some(64_000),
            max_output_tokens: Some(8_192),
            reasoning_effort: ReasoningEffort::High,
            supports_images: Some(false),
            supports_reasoning: Some(true),
            supports_parallel_tool_calls: Some(true),
            reasoning_profile: ReasoningProfile::from_efforts(
                &["low".to_owned(), "high".to_owned()],
                false,
            ),
        }
    }

    fn selection(model: Option<&str>, effort: Option<&str>) -> SpawnSelection {
        SpawnSelection {
            model: model.map(str::to_owned),
            reasoning_effort: effort.map(str::to_owned),
            parent: parent_selection(),
        }
    }

    /// One catalog row tagged with the route that would bill it.
    fn row(
        route: &str,
        id: &str,
        context: u64,
        maximum: Option<u64>,
        efforts: &[&str],
    ) -> ModelInfo {
        let efforts = efforts
            .iter()
            .map(|effort| (*effort).to_owned())
            .collect::<Vec<_>>();

        ModelInfo {
            id: id.to_owned(),
            provider: Some(route.to_owned()),
            name: None,
            context_length: Some(context),
            max_output_tokens: maximum,
            supports_images: Some(false),
            supports_reasoning: Some(!efforts.is_empty()),
            supports_parallel_tool_calls: Some(true),
            reasoning: (!efforts.is_empty())
                .then(|| ReasoningProfile::from_efforts(&efforts, false)),
            prompt_price: None,
            completion_price: None,
        }
    }

    fn preflight(
        fixture: &Fixture,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<ChildProfile, String> {
        SessionSpawner::new(Arc::clone(&fixture.state)).preflight(&selection(model, effort))
    }

    #[tokio::test]
    async fn an_omitted_selection_inherits_the_parent_profile() {
        let fixture = routed_fixture().await;
        let parent = parent_selection();

        let profile = preflight(&fixture, None, None).expect("the parent's own selection runs");

        assert_eq!(
            profile,
            ChildProfile {
                route: None,
                model: parent.model.clone(),
                context_limit: 64_000,
                max_output_tokens: Some(8_192),
                supports_images: Some(false),
                supports_reasoning: Some(true),
                supports_parallel_tool_calls: Some(true),
                reasoning_effort: ReasoningEffort::High,
                reasoning_profile: parent.reasoning_profile.clone(),
            }
        );
    }

    #[tokio::test]
    async fn an_inherited_selection_follows_the_parent_it_is_resolved_against() {
        let fixture = routed_fixture().await;
        let spawner = SessionSpawner::new(Arc::clone(&fixture.state));
        let mut switched = parent_selection();

        switched.model = "vendor/after-switch".to_owned();
        switched.context_limit = Some(16_000);
        switched.reasoning_effort = ReasoningEffort::Low;

        let profile = spawner
            .preflight(&SpawnSelection {
                model: None,
                reasoning_effort: None,
                parent: switched.clone(),
            })
            .expect("the switched-to selection runs");

        assert_eq!(profile.model, "vendor/after-switch");
        assert_eq!(profile.context_limit, 16_000);
        assert_eq!(profile.reasoning_effort, ReasoningEffort::Low);
    }

    #[tokio::test]
    async fn a_pin_resolves_the_row_of_its_own_route() {
        let fixture = routed_fixture().await;

        // The same model id on two routes. Only the pinned route's row may
        // supply the window, budget, and capabilities.
        fixture.state.set_catalog(&[
            row(
                "openrouter",
                "vendor/dup",
                200_000,
                Some(32_000),
                &["low", "high"],
            ),
            row(
                "opencode-go",
                "vendor/dup",
                100_000,
                Some(4_096),
                &["low", "high"],
            ),
        ]);

        let profile =
            preflight(&fixture, Some("opencode-go:vendor/dup"), Some("low")).expect("the pin runs");

        assert_eq!(profile.route.as_deref(), Some("opencode-go"));
        assert_eq!(profile.model, "vendor/dup");
        assert_eq!(
            profile.context_limit, 100_000,
            "the pinned route's window, not the other route's"
        );
        assert_eq!(profile.max_output_tokens, Some(4_096));
        assert_eq!(profile.supports_images, Some(false));
        assert_eq!(profile.supports_parallel_tool_calls, Some(true));
    }

    #[tokio::test]
    async fn a_pin_the_catalog_lacks_keeps_the_fallback_instead_of_borrowing_a_row() {
        let fixture = routed_fixture().await;

        fixture.state.set_catalog(&[row(
            "openrouter",
            "vendor/only-or",
            200_000,
            None,
            &["low", "high"],
        )]);

        let profile = preflight(&fixture, Some("opencode-go:vendor/only-or"), Some("low"))
            .expect("a pin without a row still runs on its own route");

        assert_eq!(profile.route.as_deref(), Some("opencode-go"));
        assert_eq!(profile.model, "vendor/only-or");
        assert_eq!(
            profile.context_limit, fixture.state.runtime.settings.context_limit_fallback,
            "no other route's row is adopted"
        );
        assert_eq!(
            profile.supports_images, None,
            "capabilities come from the pinned route's row, not another's"
        );
        assert_eq!(profile.supports_parallel_tool_calls, None);
    }

    #[tokio::test]
    async fn an_unauthenticated_pin_route_is_refused() {
        let fixture = routed_fixture().await;

        fixture
            .state
            .set_catalog(&[row("chatgpt", "vendor/gpt", 100_000, None, &["low"])]);

        let error = preflight(&fixture, Some("chatgpt:vendor/gpt"), None).expect_err("refused");

        assert!(
            error.contains("chatgpt") && error.contains("login chatgpt"),
            "the refusal names the route and the remedy: {error}"
        );
    }

    #[tokio::test]
    async fn a_pin_that_is_not_canonical_is_refused() {
        let fixture = routed_fixture().await;

        for (raw, needle) in [
            ("vendor/loose", "route:model-id"),
            ("nowhere:vendor/model", "unsupported billing route"),
            ("openrouter:", "must not be empty"),
        ] {
            let error = preflight(&fixture, Some(raw), None).expect_err("refused");

            assert!(error.contains(needle), "{raw}: {error}");
        }
    }

    #[tokio::test]
    async fn an_unsupported_explicit_effort_names_the_levels_the_model_offers() {
        let fixture = routed_fixture().await;

        fixture.state.set_catalog(&[row(
            "openrouter",
            "vendor/narrow",
            32_000,
            None,
            &["low", "high"],
        )]);

        let error = preflight(&fixture, Some("openrouter:vendor/narrow"), Some("max"))
            .expect_err("refused");

        assert!(
            error.contains("max"),
            "the rejected level is named: {error}"
        );
        assert!(
            error.contains("default") && error.contains("low") && error.contains("high"),
            "the supported levels are named: {error}"
        );
        assert!(
            !error.contains("inherited"),
            "a level the caller named is not reported as inherited: {error}"
        );
    }

    #[tokio::test]
    async fn an_inherited_effort_is_refused_when_the_pinned_model_does_not_offer_it() {
        let fixture = routed_fixture().await;

        // The parent is on `high`; the pinned model offers only `low`.
        fixture
            .state
            .set_catalog(&[row("openrouter", "vendor/narrow", 32_000, None, &["low"])]);

        let error = preflight(&fixture, Some("openrouter:vendor/narrow"), None)
            .expect_err("an inherited level the target model cannot honour is refused");

        assert!(error.contains("high"), "{error}");
        assert!(
            error.contains("inherited from your current selection"),
            "the caller is told the level was not theirs: {error}"
        );
        assert!(
            error.contains("name a reasoning_effort"),
            "the caller is told how to recover: {error}"
        );
    }

    #[tokio::test]
    async fn an_explicit_default_effort_replaces_the_inherited_level() {
        let fixture = routed_fixture().await;

        fixture.state.set_catalog(&[row(
            "openrouter",
            "vendor/narrow",
            32_000,
            None,
            &["low", "high"],
        )]);

        let profile = preflight(&fixture, Some("openrouter:vendor/narrow"), Some("default"))
            .expect("default is always offered");

        assert_eq!(profile.reasoning_effort, ReasoningEffort::Default);
    }

    #[tokio::test]
    async fn a_configured_reasoning_mapping_narrows_a_pinned_model() {
        let mut settings = crate::children::tests::test_settings();

        settings.reasoning_models.insert(
            "vendor/mapped".to_owned(),
            crate::config::ModelReasoningSection {
                thinking_level_map: std::collections::BTreeMap::from([(
                    "high".to_owned(),
                    crate::config::ThinkingLevelMapping::Unsupported(
                        crate::config::HiddenLevel::Unsupported,
                    ),
                )]),
            },
        );

        let fixture = routed_fixture_with(settings).await;

        fixture.state.set_catalog(&[row(
            "openrouter",
            "vendor/mapped",
            32_000,
            None,
            &["low", "high"],
        )]);

        let error = preflight(&fixture, Some("openrouter:vendor/mapped"), None)
            .expect_err("the configured map hides `high`");

        assert!(error.contains("high"), "{error}");
    }

    #[tokio::test]
    async fn a_pin_resolves_the_target_models_window_and_budget() {
        let fixture = routed_fixture().await;

        fixture.state.set_catalog(&[row(
            "openrouter",
            "vendor/small",
            32_000,
            Some(4_096),
            &["low"],
        )]);

        let profile = preflight(&fixture, Some("openrouter:vendor/small"), Some("low"))
            .expect("the pin runs");

        assert_eq!(profile.context_limit, 32_000);
        assert_eq!(
            profile.max_output_tokens,
            Some(4_096),
            "the target model's advertised maximum caps the budget"
        );
    }

    /// Wait until the fixture's children have sent `count` requests.
    async fn wait_for_billed(billed: &Billed, count: usize) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while billed.len() < count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the children reached a provider");
    }

    #[tokio::test]
    async fn a_child_bills_the_route_and_metadata_its_pin_names_for_a_duplicated_id() {
        let fixture = routed_fixture().await;

        // The same model id on two routes with different windows and budgets:
        // neither child may take the other route's metadata.
        fixture.state.set_catalog(&[
            row(
                "openrouter",
                "vendor/dup",
                200_000,
                Some(32_000),
                &["low", "high"],
            ),
            row(
                "opencode-go",
                "vendor/dup",
                100_000,
                Some(4_096),
                &["low", "high"],
            ),
        ]);

        let spawner = SessionSpawner::new(Arc::clone(&fixture.state));
        let session = fixture.first.id().to_string();

        let mut pinned = spawn_request("a1", &session);
        pinned.profile = spawner
            .preflight(&selection(Some("opencode-go:vendor/dup"), Some("low")))
            .expect("the pin resolves");
        // The parent is on the same id through its own route, so the inherited
        // child must keep the parent's route and live budget for that id.
        let mut parent = parent_selection();
        parent.model = "vendor/dup".to_owned();

        let mut inherited = spawn_request("a2", &session);
        inherited.profile = spawner
            .preflight(&SpawnSelection {
                model: None,
                reasoning_effort: None,
                parent,
            })
            .expect("the parent's own selection runs");

        // One at a time, so the arrival order is the assertion order.
        spawner
            .start(pinned)
            .await
            .expect("the pinned child starts");
        wait_for_billed(&fixture.billed, 1).await;

        spawner
            .start(inherited)
            .await
            .expect("the inheriting child starts");
        wait_for_billed(&fixture.billed, 2).await;

        assert_eq!(
            fixture.billed.requests(),
            vec![
                (
                    "opencode-go".to_owned(),
                    "vendor/dup".to_owned(),
                    Some(4_096)
                ),
                (
                    "openrouter".to_owned(),
                    "vendor/dup".to_owned(),
                    Some(8_192)
                ),
            ],
            "the pin decides the credential and the metadata; the inheriting child keeps the \
             parent's route and budget"
        );
    }

    #[tokio::test]
    async fn a_budget_refusal_names_the_pin_that_asked_for_it() {
        let mut settings = crate::children::tests::test_settings();

        settings.max_output_tokens = Some(8_192);

        let fixture = routed_fixture_with(settings).await;

        fixture.state.set_catalog(&[row(
            "openrouter",
            "vendor/small",
            32_000,
            Some(4_096),
            &["low"],
        )]);

        let error = preflight(&fixture, Some("openrouter:vendor/small"), Some("low"))
            .expect_err("the budget exceeds the target model's maximum");

        assert!(
            error.contains("openrouter:vendor/small"),
            "the refusal names the pin the caller has to change: {error}"
        );
        assert!(
            error.contains("max_output_tokens"),
            "the refusal names the setting at fault: {error}"
        );
    }

    #[tokio::test]
    async fn a_padded_pin_resolves_the_row_its_id_names() {
        let fixture = routed_fixture().await;

        fixture.state.set_catalog(&[row(
            "openrouter",
            "vendor/padded",
            48_000,
            None,
            &["low", "high"],
        )]);

        let profile = preflight(&fixture, Some("openrouter: vendor/padded"), Some("low"))
            .expect("the padded pin resolves");

        assert_eq!(profile.model, "vendor/padded");
        assert_eq!(
            profile.context_limit, 48_000,
            "the padded id matched its catalog row instead of falling back"
        );
    }
}

#[cfg(test)]
mod member_tests {
    //! A session switch is the `/new`, `/resume`, and exit path in one place: no
    //! member of the session left behind may keep running, and the interruption
    //! has to be visible in the journal that member belongs to.

    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use dx_core::ProviderError;
    use dx_core::error::ProviderFailure;
    use dx_core::event::{AgentEvent, EventEmitter, EventSink};
    use dx_core::policy::Mode;
    use dx_core::provider::{
        FinishReason, ModelInfo, Provider, ProviderEvent, ProviderRequest, ProviderStream,
        ReasoningEffort, ReasoningProfile,
    };
    use dx_core::subagent::{
        AgentId, AgentLimits, AgentRegistry, AgentReport, ChildProfile, ChildStatus, Isolation,
        MemberHandle, MemberLauncher, RestoredMember, SpawnRequest, ToolSelection,
    };
    use dx_core::task::TaskState;
    use dx_core::tool::{
        Tool, ToolCall, ToolContext, ToolEffect, ToolError, ToolOutput, ToolRegistry, ToolSpec,
    };
    use dx_tools::agent_tools::AgentSpawner;
    use tokio::sync::mpsc;

    use tokio_util::sync::CancellationToken;

    use super::{
        SessionBinding, SessionSpawner, SpawnerLauncher, SpawnerState, discover_worktrees,
        spawn_task_writer,
    };
    use crate::children::{ChildRuntime, RootView};
    use crate::runtime::stream::{EventKind, Publisher, SessionEvent, SessionTransition};
    use crate::state::StatePaths;

    /// A provider these tests never run: they drive the registry and the
    /// journal, not a model.
    struct NoProvider;

    #[async_trait]
    impl Provider for NoProvider {
        async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
            Ok(Vec::new())
        }

        fn stream(&self, _request: ProviderRequest) -> ProviderStream {
            Box::pin(futures_util::stream::empty())
        }
    }

    /// Starts each member and never runs it, so its turn stays in flight.
    #[derive(Default)]
    struct HoldingMembers {
        handles: std::sync::Mutex<Vec<MemberHandle>>,
    }

    impl MemberLauncher for HoldingMembers {
        fn launch(&self, _request: SpawnRequest, handle: MemberHandle) {
            self.handles
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(handle);
        }
    }

    impl HoldingMembers {
        /// The next command the registry sent `agent`, if one is waiting.
        fn next(&self, agent: &str) -> Option<dx_core::subagent::MemberCommand> {
            let mut handles = self
                .handles
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let handle = handles
                .iter_mut()
                .find(|handle| handle.agent.as_str() == agent)?;

            handle.commands.try_recv().ok()
        }
    }

    /// A spawner over one journal, with a registry whose members never run.
    fn spawner(
        dir: &std::path::Path,
        journal: Arc<crate::session::SessionJournal>,
    ) -> (Arc<SpawnerState>, Arc<HoldingMembers>) {
        let (state, launcher, _) = spawner_with_events(dir, journal, AgentLimits::default());

        (state, launcher)
    }

    /// The same, with the limits and the event stream a test wants to read.
    fn spawner_with_events(
        dir: &std::path::Path,
        journal: Arc<crate::session::SessionJournal>,
        limits: AgentLimits,
    ) -> (
        Arc<SpawnerState>,
        Arc<HoldingMembers>,
        tokio::sync::mpsc::Receiver<SessionEvent>,
    ) {
        let registry = AgentRegistry::new(limits);
        let launcher = Arc::new(HoldingMembers::default());

        registry.set_launcher(launcher.clone());

        let (publisher, received) = Publisher::open(256);
        let events = publisher.emitter(CancellationToken::new());

        let binding = Arc::new(std::sync::Mutex::new(SessionBinding {
            id: journal.id().to_string(),
            journal: Some(Arc::clone(&journal)),
        }));
        let swarm = Arc::new(crate::swarm_hub::SwarmHub::new(
            registry.clone(),
            Arc::clone(&binding),
            events.clone(),
            Arc::new(std::sync::Mutex::new(None)),
            false,
            crate::config::SwarmSettings::default().budget,
        ));
        let runtime = ChildRuntime {
            provider: Arc::new(NoProvider),
            routing: None,
            root: Arc::new(std::sync::RwLock::new(RootView {
                tools: Arc::new(ToolRegistry::new()),
                system_coding: "coding".to_owned(),
                system_plan: "plan".to_owned(),
            })),
            context: ToolContext::new(dir.to_path_buf(), dir.to_path_buf()),
            max_output_tokens: 1_024,
            roles: Arc::new(std::collections::BTreeMap::new()),
            settings: Arc::new(crate::children::tests::test_settings()),
            paths: crate::state::StatePaths {
                root: dir.to_path_buf(),
                sessions: dir.join("sessions"),
                usage: dir.join("usage"),
            },
            binding,
            tasks: None,
            ledger: None,
            registry: registry.clone(),
            publisher,
            wake: Arc::new(std::sync::Mutex::new(None)),
            swarm: Arc::clone(&swarm),
            member_failures: Default::default(),
        };
        let state = Arc::new(SpawnerState {
            registry,
            tasks: Arc::new(dx_tools::task_tools::SharedTasks::new(
                dx_core::task::TaskGraph::new(),
                journal.id().to_string(),
                Arc::new(dx_tools::task_tools::NullTaskSink),
            )),
            runtime,
            swarm,
            worktrees: Arc::new(crate::worktrees::SessionWorktrees::unavailable()),
            events,
            roles: std::collections::BTreeMap::new(),
            catalog: Arc::new(std::sync::RwLock::new(Vec::new())),
            wake: Arc::new(std::sync::Mutex::new(None)),
            task_writer: spawn_task_writer(),
            spawn_gates: Default::default(),
        });

        (state, launcher, received)
    }

    struct SpawnPublicationProbe {
        inner: Publisher,
        entered: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl EventSink for SpawnPublicationProbe {
        async fn publish(
            &self,
            event: AgentEvent,
            failure: Option<(&'static str, ProviderFailure)>,
            cancel: &CancellationToken,
        ) -> bool {
            if matches!(event, AgentEvent::AgentSpawned { .. }) {
                self.entered.notify_one();
            }

            self.inner.publish(event, failure, cancel).await
        }
    }

    fn spawner_with_publisher(
        dir: &std::path::Path,
        journal: Arc<crate::session::SessionJournal>,
        entered: Arc<tokio::sync::Notify>,
    ) -> (Arc<SpawnerState>, Publisher, mpsc::Receiver<SessionEvent>) {
        let registry = AgentRegistry::new(AgentLimits::default());
        let (publisher, received) = Publisher::open(1);
        let events = EventEmitter::from_sink(
            Arc::new(SpawnPublicationProbe {
                inner: publisher.clone(),
                entered,
            }),
            CancellationToken::new(),
        );
        let binding = Arc::new(std::sync::Mutex::new(SessionBinding {
            id: journal.id().to_string(),
            journal: Some(Arc::clone(&journal)),
        }));
        let swarm = Arc::new(crate::swarm_hub::SwarmHub::new(
            registry.clone(),
            Arc::clone(&binding),
            events.clone(),
            Arc::new(std::sync::Mutex::new(None)),
            false,
            crate::config::SwarmSettings::default().budget,
        ));
        let runtime = ChildRuntime {
            provider: Arc::new(NoProvider),
            routing: None,
            root: Arc::new(std::sync::RwLock::new(RootView {
                tools: Arc::new(ToolRegistry::new()),
                system_coding: "coding".to_owned(),
                system_plan: "plan".to_owned(),
            })),
            context: ToolContext::new(dir.to_path_buf(), dir.to_path_buf()),
            max_output_tokens: 1_024,
            roles: Arc::new(std::collections::BTreeMap::new()),
            settings: Arc::new(crate::children::tests::test_settings()),
            paths: crate::state::StatePaths {
                root: dir.to_path_buf(),
                sessions: dir.join("sessions"),
                usage: dir.join("usage"),
            },
            binding,
            tasks: None,
            ledger: None,
            registry: registry.clone(),
            publisher: publisher.clone(),
            wake: Arc::new(std::sync::Mutex::new(None)),
            swarm: Arc::clone(&swarm),
            member_failures: Default::default(),
        };
        let state = Arc::new(SpawnerState {
            registry,
            tasks: Arc::new(dx_tools::task_tools::SharedTasks::new(
                dx_core::task::TaskGraph::new(),
                journal.id().to_string(),
                Arc::new(dx_tools::task_tools::NullTaskSink),
            )),
            runtime,
            swarm,
            worktrees: Arc::new(crate::worktrees::SessionWorktrees::unavailable()),
            events,
            roles: std::collections::BTreeMap::new(),
            catalog: Arc::new(std::sync::RwLock::new(Vec::new())),
            wake: Arc::new(std::sync::Mutex::new(None)),
            task_writer: spawn_task_writer(),
            spawn_gates: Default::default(),
        });
        state
            .registry
            .set_launcher(Arc::new(SpawnerLauncher::new(&state)));

        (state, publisher, received)
    }

    /// A finished-turn report for a test member.
    fn report(id: &str, status: ChildStatus) -> AgentReport {
        AgentReport {
            agent: AgentId::new(id),
            role: "general".to_owned(),
            status,
            summary: "done".to_owned(),
            steps: 1,
            usage: dx_core::usage::Usage::default(),
            worktree: None,
            elapsed_ms: 10,
        }
    }

    fn pending_journal(
        dir: &std::path::Path,
    ) -> (
        crate::state::StatePaths,
        Arc<crate::session::SessionJournal>,
    ) {
        let paths = crate::state::StatePaths {
            root: dir.to_path_buf(),
            sessions: dir.join("sessions"),
            usage: dir.join("usage"),
        };
        let journal = crate::session::SessionJournal::pending(
            &paths,
            dir,
            Some("openrouter:vendor/model".to_owned()),
            Mode::Coding,
            ReasoningEffort::Default,
            None,
            None,
        )
        .expect("journal");

        (paths, Arc::new(journal))
    }

    fn request(id: &str) -> SpawnRequest {
        SpawnRequest {
            id: AgentId::new(id),
            name: None,
            group: None,
            swarm: None,
            brief: None,
            role: "general".to_owned(),
            prompt: "long job".to_owned(),
            system_prompt: None,
            isolation: Isolation::Shared,
            tools: Some(ToolSelection::parse(&["read_file".to_owned()]).expect("selection")),
            profile: ChildProfile {
                route: None,
                model: "vendor/model".to_owned(),
                context_limit: 8_192,
                max_output_tokens: Some(1_024),
                supports_images: None,
                supports_reasoning: None,
                supports_parallel_tool_calls: None,
                reasoning_effort: ReasoningEffort::Default,
                reasoning_profile: ReasoningProfile::unknown(),
            },
            mode: Mode::Coding,
            session_id: String::new(),
            worktree: None,
        }
    }

    /// A tool that unwinds instead of returning: the member's task dies with it.
    struct Boom;

    #[async_trait]
    impl Tool for Boom {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "boom".to_owned(),
                description: "panics".to_owned(),
                parameters: serde_json::json!({ "type": "object" }),
            }
        }

        fn effect(&self) -> ToolEffect {
            ToolEffect::ReadOnly
        }

        async fn execute(
            &self,
            _call: &ToolCall,
            _ctx: &ToolContext,
        ) -> Result<ToolOutput, ToolError> {
            panic!("the member's tool panicked");
        }
    }

    /// A provider that asks the member to call the panicking tool.
    struct BoomProvider;

    #[async_trait]
    impl Provider for BoomProvider {
        async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
            Ok(Vec::new())
        }

        fn stream(&self, _request: ProviderRequest) -> ProviderStream {
            Box::pin(futures_util::stream::iter(vec![
                Ok(ProviderEvent::ToolCallComplete(ToolCall::new(
                    "call-boom",
                    "boom",
                    serde_json::json!({}),
                ))),
                Ok(ProviderEvent::Finished(FinishReason::ToolCalls)),
            ]))
        }
    }

    /// A spawner whose members really run, over a provider that panics.
    fn panicking_spawner(
        dir: &std::path::Path,
        journal: Arc<crate::session::SessionJournal>,
    ) -> (Arc<SpawnerState>, tokio::sync::mpsc::Receiver<SessionEvent>) {
        let (state, launcher) = spawner(dir, journal);

        // The registry holds the real launcher, so a member loop actually runs.
        state
            .registry
            .set_launcher(Arc::new(SpawnerLauncher::new(&state)));

        drop(launcher);

        let (publisher, received) = Publisher::open(256);
        let events = publisher.emitter(CancellationToken::new());
        let mut tools = ToolRegistry::new();

        tools.register(Boom);

        let runtime = ChildRuntime {
            provider: Arc::new(BoomProvider),
            root: Arc::new(std::sync::RwLock::new(RootView {
                tools: Arc::new(tools),
                system_coding: "coding".to_owned(),
                system_plan: "plan".to_owned(),
            })),
            publisher,
            ..state.runtime.clone()
        };
        let state = Arc::new(SpawnerState {
            registry: state.registry.clone(),
            tasks: Arc::clone(&state.tasks),
            runtime,
            swarm: Arc::clone(&state.swarm),
            worktrees: Arc::clone(&state.worktrees),
            events,
            roles: std::collections::BTreeMap::new(),
            catalog: Arc::new(std::sync::RwLock::new(Vec::new())),
            wake: Arc::clone(&state.wake),
            task_writer: spawn_task_writer(),
            spawn_gates: Default::default(),
        });

        state
            .registry
            .set_launcher(Arc::new(SpawnerLauncher::new(&state)));

        (state, received)
    }

    /// A tool that fills the capacity-one member stream and then unwinds once
    /// the test has paused its member, leaving settlement to a saturated stream.
    struct SaturatedBoom {
        publisher: Publisher,
        filled: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        unwinding: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl Tool for SaturatedBoom {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "boom".to_owned(),
                description: "panics after filling the stream".to_owned(),
                parameters: serde_json::json!({ "type": "object" }),
            }
        }

        fn effect(&self) -> ToolEffect {
            ToolEffect::ReadOnly
        }

        async fn execute(
            &self,
            _call: &ToolCall,
            _ctx: &ToolContext,
        ) -> Result<ToolOutput, ToolError> {
            let cancel = CancellationToken::new();

            assert!(
                self.publisher
                    .publish_transition(
                        SessionTransition::SessionChanged {
                            session_id: "filled".to_owned(),
                        },
                        &cancel,
                    )
                    .await,
                "the capacity-one stream takes the filler"
            );
            self.filled.notify_one();
            self.release.notified().await;
            self.unwinding.notify_one();
            panic!("the saturated member's tool panicked");
        }
    }

    struct PanickingSpawner {
        state: Arc<SpawnerState>,
        filled: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        unwinding: Arc<tokio::sync::Notify>,
        received: mpsc::Receiver<SessionEvent>,
    }

    /// The panicking spawner with a bounded publisher and a panicking tool that
    /// lets the test pause the member before the task unwinds.
    fn panicking_spawner_with_publisher(
        dir: &std::path::Path,
        journal: Arc<crate::session::SessionJournal>,
    ) -> PanickingSpawner {
        let entered = Arc::new(tokio::sync::Notify::new());
        let (base, publisher, received) = spawner_with_publisher(dir, journal, entered);
        let filled = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let unwinding = Arc::new(tokio::sync::Notify::new());
        let mut tools = ToolRegistry::new();

        tools.register(SaturatedBoom {
            publisher: publisher.clone(),
            filled: Arc::clone(&filled),
            release: Arc::clone(&release),
            unwinding: Arc::clone(&unwinding),
        });

        let runtime = ChildRuntime {
            provider: Arc::new(BoomProvider),
            root: Arc::new(std::sync::RwLock::new(RootView {
                tools: Arc::new(tools),
                system_coding: "coding".to_owned(),
                system_plan: "plan".to_owned(),
            })),
            ..base.runtime.clone()
        };
        let state = Arc::new(SpawnerState {
            registry: base.registry.clone(),
            tasks: Arc::clone(&base.tasks),
            runtime,
            swarm: Arc::clone(&base.swarm),
            worktrees: Arc::clone(&base.worktrees),
            events: base.events.clone(),
            roles: std::collections::BTreeMap::new(),
            catalog: Arc::new(std::sync::RwLock::new(Vec::new())),
            wake: Arc::clone(&base.wake),
            task_writer: spawn_task_writer(),
            spawn_gates: Default::default(),
        });

        state
            .registry
            .set_launcher(Arc::new(SpawnerLauncher::new(&state)));

        PanickingSpawner {
            state,
            filled,
            release,
            unwinding,
            received,
        }
    }

    /// The `member_state` statuses a root journal holds, in order.
    fn member_states(
        paths: &crate::state::StatePaths,
        journal: &crate::session::SessionJournal,
    ) -> Vec<String> {
        let text =
            std::fs::read_to_string(paths.journal_path(journal.id().as_str())).expect("journal");

        text.lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("json line"))
            .filter(|line| line["kind"] == serde_json::json!("member_state"))
            .filter_map(|line| line["status"].as_str().map(str::to_owned))
            .collect()
    }

    #[tokio::test]
    async fn a_session_switch_pauses_every_member_and_records_it() {
        let dir = tempfile::tempdir().expect("state dir");
        let (paths, journal) = pending_journal(dir.path());
        let (state, launcher) = spawner(dir.path(), Arc::clone(&journal));

        state
            .registry
            .register(request("a1"))
            .expect("the member starts");

        assert_eq!(state.registry.working(), 1, "one member is running");
        let barriers = journal.barriers_for_test();

        // What `/new` does: adopt a session that has no roster of its own.
        state
            .rebind(Some(Arc::clone(&journal)), &[], Vec::new(), None)
            .await;

        assert!(state.registry.is_empty(), "no member outlives the switch");
        assert_eq!(
            member_states(&paths, &journal),
            vec!["paused".to_owned()],
            "the interruption is recorded in the journal the member belonged to"
        );
        assert!(
            journal.barriers_for_test() > barriers,
            "the pause record must be synced before the session switch"
        );

        let handles = launcher
            .handles
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        assert_eq!(
            handles.len(),
            1,
            "the member was started once, not replayed"
        );
    }

    /// `/swarm finish` reads the roster and then removes it, so the coordinator
    /// can take a member out in between. One id that already left must not veto
    /// the batch: the members still working are exactly the ones the user asked
    /// to stop paying for.
    #[tokio::test]
    async fn removing_a_batch_skips_the_members_that_already_left() {
        let dir = tempfile::tempdir().expect("state dir");
        let (_paths, journal) = pending_journal(dir.path());
        let (state, _launcher) = spawner(dir.path(), Arc::clone(&journal));
        let spawner = SessionSpawner::new(Arc::clone(&state));

        state.registry.register(request("a1")).expect("a1 starts");
        state.registry.register(request("a2")).expect("a2 starts");

        spawner
            .remove(&[AgentId::new("a2")])
            .await
            .expect("the coordinator removes one member");

        let removed = state
            .remove_members(&[AgentId::new("a1"), AgentId::new("a2")])
            .await
            .expect("the rest of the roster is retired");

        assert_eq!(removed, vec![AgentId::new("a1")]);
        assert_eq!(
            state.registry.working(),
            0,
            "no member is left working behind a finished swarm"
        );
        assert!(
            state
                .registry
                .snapshots()
                .iter()
                .all(|snapshot| snapshot.status == ChildStatus::Removed),
            "{:?}",
            state.registry.snapshots()
        );
    }

    #[tokio::test]
    async fn a_refused_spawn_leaves_no_roster_entry() {
        let dir = tempfile::tempdir().expect("state dir");
        let (paths, journal) = pending_journal(dir.path());
        let (state, _launcher) = spawner(dir.path(), Arc::clone(&journal));
        let spawner = SessionSpawner::new(Arc::clone(&state));

        let mut first = request("a1");

        first.name = Some("worker-1".to_owned());
        spawner.start(first).await.expect("the first member starts");

        let mut second = request("a2");

        second.name = Some("worker-1".to_owned());

        let error = spawner.start(second).await.expect_err("the name is taken");

        assert!(error.contains("worker-1"), "{error}");

        // A refused spawn must record nothing: a resume that read the roster
        // would otherwise restore a member that never existed.
        let loaded = crate::session::load_read_only(&paths, journal.id())
            .expect("the journal of the running session");

        assert_eq!(loaded.members.len(), 1, "{:?}", loaded.members);
        assert_eq!(loaded.members[0].request.id.as_str(), "a1");
    }

    #[tokio::test]
    async fn a_panicking_member_reports_its_failure_and_releases_its_slot() {
        let dir = tempfile::tempdir().expect("state dir");
        let (paths, journal) = pending_journal(dir.path());
        let (state, mut emitted) = panicking_spawner(dir.path(), Arc::clone(&journal));
        let spawner = SessionSpawner::new(Arc::clone(&state));

        // The member is given the panicking tool and nothing else.
        let mut request = request("a1");

        request.tools =
            Some(ToolSelection::parse(&["boom".to_owned()]).expect("the panicking tool"));

        spawner.start(request).await.expect("the member starts");

        assert!(
            state
                .registry
                .wait_for_change(
                    &[AgentId::new("a1")],
                    Some(std::time::Duration::from_secs(10))
                )
                .await,
            "the member's task ended"
        );

        let snapshot = state
            .registry
            .snapshots_of(&[AgentId::new("a1")])
            .pop()
            .expect("one member");

        assert_eq!(snapshot.status, ChildStatus::Failed);
        assert_eq!(
            state.registry.working(),
            0,
            "a panicked member releases its slot"
        );

        // The finishing path is the one a failed turn uses, in the journal too.
        assert_eq!(
            member_states(&paths, &journal),
            vec!["working".to_owned(), "failed".to_owned()]
        );

        let text =
            std::fs::read_to_string(paths.journal_path(journal.id().as_str())).expect("journal");
        let finished = text
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("json line"))
            .filter(|line| line["kind"] == serde_json::json!("agent_finished"))
            .collect::<Vec<_>>();

        assert_eq!(finished.len(), 1, "{finished:?}");
        assert_eq!(finished[0]["status"], serde_json::json!("failed"));

        // The parent still hears about it: a crash is a report, not silence.
        let mut reported = Vec::new();

        while let Ok(sequenced) = emitted.try_recv() {
            let EventKind::Agent { event, .. } = sequenced.kind else {
                continue;
            };
            if let AgentEvent::AgentFinished {
                status, summary, ..
            } = *event
            {
                reported.push((status, summary));
            }
        }

        assert_eq!(reported.len(), 1, "one report for the crashed member");
        assert_eq!(reported[0].0, ChildStatus::Failed);
        assert!(
            reported[0].1.contains("stopped unexpectedly"),
            "{}",
            reported[0].1
        );
    }

    /// A steer is a wake like any other, so it hands over the board posts the
    /// member never saw: a pause dropped the notice that carried them.
    #[tokio::test]
    async fn steering_a_member_with_unread_posts_carries_them() {
        let dir = tempfile::tempdir().expect("state dir");
        let (_, journal) = pending_journal(dir.path());
        let (state, launcher) = spawner(dir.path(), journal);
        let id = AgentId::new("a1");
        let budget = crate::config::SwarmSettings::default().budget;
        let swarm = state
            .swarm
            .start("fix the auth flow", budget)
            .await
            .expect("started");
        let mut member = request("a1");

        member.swarm = Some(swarm);
        member.name = Some("worker-1".to_owned());
        state.registry.register(member).expect("a1 starts");
        assert!(
            matches!(
                launcher.next("a1"),
                Some(dx_core::subagent::MemberCommand::Turn { .. })
            ),
            "the first turn is the prompt"
        );

        // The post waits in the working member's inbox, and the pause drops it
        // without moving the read cursor.
        state
            .swarm
            .post(
                dx_core::board::COORDINATOR,
                "@worker-1 read the parser first".to_owned(),
                false,
            )
            .await
            .expect("posted");
        assert_eq!(state.registry.pause(std::slice::from_ref(&id)).len(), 1);

        let spawner = SessionSpawner::new(Arc::clone(&state));

        spawner
            .steer(&id, "then the lexer".to_owned())
            .await
            .expect("the member wakes");

        let Some(dx_core::subagent::MemberCommand::Turn { notice, input, .. }) =
            launcher.next("a1")
        else {
            panic!("the steer started a turn");
        };

        let Some((upto, notice)) = notice else {
            panic!("the posts the member never saw ride with the steer");
        };

        assert!(
            notice.contains("read the parser first"),
            "the posts the member never saw ride with the steer: {notice}"
        );
        assert_eq!(input, "then the lexer", "the message is its own text");
        assert_eq!(upto, 1, "the turn carries the post's mark");
    }

    /// A steer that restarts a paused member is the swarm moving again, so the
    /// hold a `Ctrl-C` took off the watchdog comes off with it.
    #[tokio::test]
    async fn steering_a_paused_member_takes_the_user_pause_off() {
        let dir = tempfile::tempdir().expect("state dir");
        let (_, journal) = pending_journal(dir.path());
        let (state, _launcher) = spawner(dir.path(), journal);
        let id = AgentId::new("a1");
        let budget = crate::config::SwarmSettings::default().budget;
        let swarm = state
            .swarm
            .start("fix the auth flow", budget)
            .await
            .expect("started");
        let mut member = request("a1");

        member.swarm = Some(swarm);
        member.name = Some("worker-1".to_owned());
        state.registry.register(member).expect("a1 starts");
        assert_eq!(state.registry.pause(std::slice::from_ref(&id)).len(), 1);

        state.swarm.note_user_pause();

        SessionSpawner::new(Arc::clone(&state))
            .steer(&id, "then the lexer".to_owned())
            .await
            .expect("the member wakes");

        assert!(
            !state.swarm.user_paused(),
            "the pause outlived the steer that restarted the member"
        );
    }

    #[tokio::test]
    async fn a_wake_that_waits_for_a_slot_is_announced_as_queued() {
        let dir = tempfile::tempdir().expect("state dir");
        let (paths, journal) = pending_journal(dir.path());
        let (state, _launcher, mut emitted) = spawner_with_events(
            dir.path(),
            Arc::clone(&journal),
            AgentLimits {
                max_concurrent: 1,
                max_spawns_per_turn: 8,
            },
        );

        state.registry.register(request("a1")).expect("a1 starts");
        state
            .registry
            .end_turn(report("a1", ChildStatus::Sleeping), &AgentId::root());

        // a2 takes the only slot, so waking a1 has to wait.
        state.registry.register(request("a2")).expect("a2 starts");

        let spawner = SessionSpawner::new(Arc::clone(&state));
        let outcome = spawner
            .steer(&AgentId::new("a1"), "more work".to_owned())
            .await
            .expect("the wake is accepted");

        assert_eq!(outcome, dx_core::subagent::WakeOutcome::Queued);
        assert_eq!(
            member_states(&paths, &journal),
            vec!["sleeping".to_owned()],
            "the queued wake is in the journal the member belongs to"
        );

        let queued = tokio::time::timeout(Duration::from_secs(5), emitted.recv())
            .await
            .expect("the queued transition is announced")
            .expect("the event stream is open");

        assert!(
            matches!(
                match &queued.kind {EventKind::Agent{event,..}=>event.as_ref(),_=>panic!("expected member event")},
                AgentEvent::MemberState {
                    agent,
                    status: ChildStatus::Sleeping,
                    queued: true,
                    ..
                } if agent == "a1"
            ),
            "{:?}",
            queued.kind
        );

        // When the working member ends its turn the queued one starts, so the
        // queued label cannot outlive the wait.
        state
            .registry
            .end_turn(report("a2", ChildStatus::Sleeping), &AgentId::root());

        let snapshot = state
            .registry
            .snapshots_of(&[AgentId::new("a1")])
            .pop()
            .expect("a1 is a member");

        assert_eq!(snapshot.status, ChildStatus::Working);
        assert!(
            !snapshot.queued,
            "the queued flag is cleared when it starts"
        );
    }

    #[tokio::test]
    async fn a_spawn_that_waits_for_a_slot_is_announced_as_queued() {
        let dir = tempfile::tempdir().expect("state dir");
        let (_paths, journal) = pending_journal(dir.path());
        let (state, _launcher, mut emitted) = spawner_with_events(
            dir.path(),
            Arc::clone(&journal),
            AgentLimits {
                max_concurrent: 1,
                max_spawns_per_turn: 8,
            },
        );
        let spawner = SessionSpawner::new(Arc::clone(&state));

        spawner.start(request("a1")).await.expect("a1 starts");
        spawner.start(request("a2")).await.expect("a2 is accepted");

        let snapshot = |id: &str| {
            state
                .registry
                .snapshots_of(&[AgentId::new(id)])
                .pop()
                .expect("the member")
        };

        assert!(snapshot("a2").queued, "a2 waits for the only slot");

        let mut queued = Vec::new();

        while let Ok(sequenced) = emitted.try_recv() {
            let EventKind::Agent { event, .. } = sequenced.kind else {
                continue;
            };
            if let AgentEvent::MemberState {
                agent,
                status: ChildStatus::Sleeping,
                queued: true,
                ..
            } = *event
            {
                queued.push(agent);
            }
        }

        assert_eq!(
            queued,
            vec!["a2".to_owned()],
            "the spawn beyond the cap announces its queued state"
        );

        // When the working member ends its turn, the queued one starts and its
        // loop announces the working state.
        state
            .registry
            .end_turn(report("a1", ChildStatus::Sleeping), &AgentId::root());

        let started = snapshot("a2");

        assert_eq!(started.status, ChildStatus::Working);
        assert!(!started.queued, "the queued flag is cleared when it starts");
    }

    /// A member's life and the task list are separate: removing one leaves
    /// every task exactly as the model left it.
    #[tokio::test]
    async fn removing_a_member_leaves_the_task_graph_alone() {
        let dir = tempfile::tempdir().expect("state dir");
        let (_paths, journal) = pending_journal(dir.path());
        let (state, _launcher) = spawner(dir.path(), Arc::clone(&journal));

        let task = state.tasks.graph().create("delegated", []).expect("a task");

        state
            .tasks
            .graph()
            .set_state(&task, TaskState::InProgress)
            .expect("state");
        state.registry.register(request("a1")).expect("a1 starts");

        SessionSpawner::new(Arc::clone(&state))
            .remove(&[AgentId::new("a1")])
            .await
            .expect("removed");

        assert_eq!(
            state.tasks.graph().get(&task).map(|task| task.state),
            Some(TaskState::InProgress),
            "removing a member cannot change a task"
        );
    }

    #[tokio::test]
    async fn a_resume_restores_the_roster_without_starting_anything() {
        let dir = tempfile::tempdir().expect("state dir");
        let (_paths, journal) = pending_journal(dir.path());
        let (state, launcher) = spawner(dir.path(), journal);

        state.registry.restore(vec![RestoredMember {
            request: request("a1"),
            status: ChildStatus::Sleeping,
            report: None,
            turns: 2,
        }]);

        let snapshot = state
            .registry
            .snapshots_of(&[AgentId::new("a1")])
            .pop()
            .expect("the restored member");

        assert_eq!(snapshot.status, ChildStatus::Sleeping);
        assert_eq!(snapshot.turns, 2, "the journal's turn count is restored");
        assert_eq!(
            state.registry.working(),
            0,
            "a restored member spends nothing until it is woken"
        );
        assert!(
            launcher
                .handles
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .is_empty(),
            "restoring a member does not start it"
        );
    }

    /// A provider that drives a two-member swarm end to end.
    ///
    /// The member the system prompt calls `@poster` posts once through the real
    /// `board_post` tool and then reports; every other request answers with text.
    struct SwarmProvider {
        requests: Arc<std::sync::Mutex<Vec<ProviderRequest>>>,
    }

    #[async_trait]
    impl Provider for SwarmProvider {
        async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
            Ok(Vec::new())
        }

        fn stream(&self, request: ProviderRequest) -> ProviderStream {
            let posted = request
                .messages
                .iter()
                .flat_map(|message| message.results())
                .any(|result| result.name == "board_post");
            // The first turn of every member is its prompt; the poster is told to
            // post in a later wake, once every member of the batch exists.
            let told_to_post = request
                .messages
                .iter()
                .rev()
                .find(|message| message.role == dx_core::message::Role::User)
                .is_some_and(|message| message.text().contains("post to the watcher"));

            self.requests
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(request.clone());

            let steps = if request.system.contains("You are @poster") && told_to_post && !posted {
                vec![
                    Ok(ProviderEvent::ToolCallComplete(ToolCall::new(
                        "call-post",
                        "board_post",
                        serde_json::json!({ "text": "@watcher the parser is done" }),
                    ))),
                    Ok(ProviderEvent::Finished(FinishReason::ToolCalls)),
                ]
            } else {
                vec![
                    Ok(ProviderEvent::TextDelta("ok".to_owned())),
                    Ok(ProviderEvent::Finished(FinishReason::Stop)),
                ]
            };

            Box::pin(futures_util::stream::iter(steps))
        }
    }

    /// A spawner whose members really run, over a swarm provider, with the board
    /// tools in the root registry.
    fn swarm_spawner(
        dir: &std::path::Path,
        journal: Arc<crate::session::SessionJournal>,
    ) -> (
        Arc<SpawnerState>,
        Arc<std::sync::Mutex<Vec<ProviderRequest>>>,
    ) {
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let registry = AgentRegistry::new(AgentLimits::default());
        let (publisher, _received) = Publisher::open(256);
        let events = publisher.emitter(CancellationToken::new());
        let binding = Arc::new(std::sync::Mutex::new(SessionBinding {
            id: journal.id().to_string(),
            journal: Some(journal),
        }));
        let wake = Arc::new(std::sync::Mutex::new(None));
        let swarm = Arc::new(crate::swarm_hub::SwarmHub::new(
            registry.clone(),
            Arc::clone(&binding),
            events.clone(),
            Arc::clone(&wake),
            false,
            crate::config::SwarmSettings::default().budget,
        ));
        let mut tools = ToolRegistry::new();

        tools.register(dx_tools::board_tools::BoardPostTool::new(
            Arc::clone(&swarm) as Arc<dyn dx_tools::board_tools::SwarmBoard>,
        ));
        tools.register(
            dx_tools::board_tools::BoardReadTool::new(
                Arc::clone(&swarm) as Arc<dyn dx_tools::board_tools::SwarmBoard>
            )
            .with_reads(Arc::clone(&swarm) as Arc<dyn dx_tools::board_tools::BoardReads>),
        );

        let roles: std::collections::BTreeMap<String, dx_core::subagent::RoleProfile> =
            dx_core::BUILTIN_ROLES
                .iter()
                .map(|role| (role.name.to_owned(), role.profile()))
                .collect();
        let runtime = ChildRuntime {
            provider: Arc::new(SwarmProvider {
                requests: Arc::clone(&requests),
            }),
            routing: None,
            root: Arc::new(std::sync::RwLock::new(RootView {
                tools: Arc::new(tools),
                system_coding: "coding rules".to_owned(),
                system_plan: "plan rules".to_owned(),
            })),
            context: ToolContext::new(dir.to_path_buf(), dir.to_path_buf()),
            max_output_tokens: 1_024,
            roles: Arc::new(roles.clone()),
            settings: Arc::new(crate::children::tests::test_settings()),
            paths: crate::state::StatePaths {
                root: dir.to_path_buf(),
                sessions: dir.join("sessions"),
                usage: dir.join("usage"),
            },
            binding,
            tasks: None,
            ledger: None,
            registry: registry.clone(),
            publisher,
            wake,
            swarm: Arc::clone(&swarm),
            member_failures: Default::default(),
        };
        let state = Arc::new(SpawnerState {
            registry,
            tasks: Arc::new(dx_tools::task_tools::SharedTasks::new(
                dx_core::task::TaskGraph::new(),
                "session-1".to_owned(),
                Arc::new(dx_tools::task_tools::NullTaskSink),
            )),
            runtime,
            swarm,
            worktrees: Arc::new(crate::worktrees::SessionWorktrees::unavailable()),
            events,
            roles,
            catalog: Arc::new(std::sync::RwLock::new(Vec::new())),
            wake: Arc::new(std::sync::Mutex::new(None)),
            task_writer: spawn_task_writer(),
            spawn_gates: Default::default(),
        });

        state
            .registry
            .set_launcher(Arc::new(SpawnerLauncher::new(&state)));

        (state, requests)
    }

    #[tokio::test]
    async fn a_member_post_wakes_only_its_addressee_with_a_board_notice() {
        let dir = tempfile::tempdir().expect("state dir");
        let (_, journal) = pending_journal(dir.path());
        let (state, requests) = swarm_spawner(dir.path(), journal);
        let spawner = Arc::new(SessionSpawner::new(Arc::clone(&state)));

        state
            .swarm
            .start(
                "fix the auth flow",
                dx_core::usage::Decimal::parse("5").expect("budget"),
            )
            .await
            .expect("the swarm starts");

        let tool = dx_tools::agent_tools::SpawnAgentsTool::new(
            spawner as Arc<dyn dx_tools::agent_tools::AgentSpawner>,
        );
        let context = ToolContext::new(dir.path().to_path_buf(), dir.path().to_path_buf());
        let call = ToolCall::new(
            "call-spawn",
            "spawn_agents",
            serde_json::json!({
                "agents": [
                    { "prompt": "own the parser", "name": "poster", "brief": "owns src/parser.rs" },
                    { "prompt": "check the parser", "name": "watcher" },
                    { "prompt": "unrelated work", "name": "plain", "swarm": false }
                ]
            }),
        );

        tool.execute(&call, &context).await.expect("spawned");

        // Every member exists now, so the roster is complete when the poster is
        // told to post.
        state
            .swarm
            .post(
                "coordinator",
                "@poster post to the watcher now".to_owned(),
                false,
            )
            .await
            .expect("the coordinator wakes the poster");

        // The watcher's next request carries the post: member A posted, and only
        // member B was mentioned.
        let noticed = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let found = requests
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .iter()
                    .any(|request| {
                        request.system.contains("You are @watcher")
                            && request.messages.iter().any(|message| {
                                message.text().contains("<board_notice")
                                    && message.text().contains("the parser is done")
                            })
                    });

                if found {
                    return;
                }

                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;

        noticed.expect("the addressed member is woken with a board notice");

        let requests = requests.lock().unwrap_or_else(|poison| poison.into_inner());
        let tools_of = |name: &str| {
            requests
                .iter()
                .find(|request| request.system.contains(&format!("You are @{name}")))
                .map(|request| {
                    request
                        .tools
                        .iter()
                        .map(|tool| tool.name.as_str())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_else(|| panic!("no request from {name}"))
        };
        let plain = requests
            .iter()
            .find(|request| {
                request
                    .messages
                    .first()
                    .is_some_and(|message| message.text() == "unrelated work")
            })
            .map(|request| {
                request
                    .tools
                    .iter()
                    .map(|tool| tool.name.as_str())
                    .collect::<Vec<_>>()
            })
            .expect("a request from the plain child");

        assert!(
            tools_of("poster").contains(&"board_post"),
            "a member is offered the board"
        );
        assert!(
            tools_of("watcher").contains(&"board_post"),
            "a member is offered the board"
        );
        assert!(
            !plain.contains(&"board_post"),
            "a swarm: false child is never offered the board"
        );
        assert!(
            !plain.contains(&"board_read"),
            "a swarm: false child is never offered the board"
        );
    }

    /// A provider that writes nothing itself: the member the system prompt calls
    /// `@worker-a` lands its worktree once it is woken to, and every other
    /// request answers with text.
    struct LandingProvider;

    #[async_trait]
    impl Provider for LandingProvider {
        async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
            Ok(Vec::new())
        }

        fn stream(&self, request: ProviderRequest) -> ProviderStream {
            let landed = request
                .messages
                .iter()
                .flat_map(|message| message.results())
                .any(|result| result.name == "swarm_land");
            let told = request
                .messages
                .iter()
                .rev()
                .find(|message| message.role == dx_core::message::Role::User)
                .is_some_and(|message| message.text().contains("land your work"));

            // A member told to wait stays in its turn, so a test can finish the
            // swarm while it is working.
            let held = request
                .messages
                .iter()
                .rev()
                .find(|message| message.role == dx_core::message::Role::User)
                .is_some_and(|message| message.text().contains("hold still"));

            if held {
                return Box::pin(futures_util::stream::pending());
            }

            let steps = if request.system.contains("You are @worker-a") && told && !landed {
                vec![
                    Ok(ProviderEvent::ToolCallComplete(ToolCall::new(
                        "call-land",
                        "swarm_land",
                        serde_json::json!({ "summary": "add member.txt" }),
                    ))),
                    Ok(ProviderEvent::Finished(FinishReason::ToolCalls)),
                ]
            } else {
                vec![
                    Ok(ProviderEvent::TextDelta("ok".to_owned())),
                    Ok(ProviderEvent::Finished(FinishReason::Stop)),
                ]
            };

            Box::pin(futures_util::stream::iter(steps))
        }
    }

    /// A spawner over a real repository, whose members really run, with the board
    /// and land tools registered as the composition root registers them.
    fn landing_spawner(
        project: &std::path::Path,
        state_dir: &std::path::Path,
    ) -> (Arc<SpawnerState>, Arc<crate::worktrees::SessionWorktrees>) {
        let worktrees = Arc::new(crate::worktrees::SessionWorktrees::discovered(
            crate::worktrees::GitWorktrees::discover(project, state_dir, "s1")
                .expect("a repository"),
        ));
        let state = landing_spawner_with(project, state_dir, Arc::clone(&worktrees));

        (state, worktrees)
    }

    /// The same spawner over an already discovered worktree source.
    fn landing_spawner_with(
        project: &std::path::Path,
        state_dir: &std::path::Path,
        worktrees: Arc<crate::worktrees::SessionWorktrees>,
    ) -> Arc<SpawnerState> {
        let registry = AgentRegistry::new(AgentLimits::default());
        let (publisher, _received) = Publisher::open(256);
        let events = publisher.emitter(CancellationToken::new());
        let binding = Arc::new(std::sync::Mutex::new(SessionBinding {
            id: "s1".to_owned(),
            journal: None,
        }));
        let wake = Arc::new(std::sync::Mutex::new(None));
        let swarm = Arc::new(crate::swarm_hub::SwarmHub::new(
            registry.clone(),
            Arc::clone(&binding),
            events.clone(),
            Arc::clone(&wake),
            false,
            crate::config::SwarmSettings::default().budget,
        ));
        let mut tools = ToolRegistry::new();

        tools.register(dx_tools::board_tools::BoardPostTool::new(
            Arc::clone(&swarm) as Arc<dyn dx_tools::board_tools::SwarmBoard>,
        ));
        tools.register(
            dx_tools::board_tools::BoardReadTool::new(
                Arc::clone(&swarm) as Arc<dyn dx_tools::board_tools::SwarmBoard>
            )
            .with_reads(Arc::clone(&swarm) as Arc<dyn dx_tools::board_tools::BoardReads>),
        );
        tools.register(dx_tools::swarm_land::SwarmLandTool::new(Arc::new(
            crate::landing::SessionLanding::new(
                registry.clone(),
                Arc::clone(&swarm),
                Arc::clone(&worktrees),
            ),
        )));

        let roles: std::collections::BTreeMap<String, dx_core::subagent::RoleProfile> =
            dx_core::BUILTIN_ROLES
                .iter()
                .map(|role| (role.name.to_owned(), role.profile()))
                .collect();
        let runtime = ChildRuntime {
            provider: Arc::new(LandingProvider),
            routing: None,
            root: Arc::new(std::sync::RwLock::new(RootView {
                tools: Arc::new(tools),
                system_coding: "coding rules".to_owned(),
                system_plan: "plan rules".to_owned(),
            })),
            context: ToolContext::new(project.to_path_buf(), project.to_path_buf()),
            max_output_tokens: 1_024,
            roles: Arc::new(roles.clone()),
            settings: Arc::new(crate::children::tests::test_settings()),
            paths: crate::state::StatePaths {
                root: state_dir.to_path_buf(),
                sessions: state_dir.join("sessions"),
                usage: state_dir.join("usage"),
            },
            binding,
            tasks: None,
            ledger: None,
            registry: registry.clone(),
            publisher,
            wake,
            swarm: Arc::clone(&swarm),
            member_failures: Default::default(),
        };
        let state = Arc::new(SpawnerState {
            registry,
            tasks: Arc::new(dx_tools::task_tools::SharedTasks::new(
                dx_core::task::TaskGraph::new(),
                "s1".to_owned(),
                Arc::new(dx_tools::task_tools::NullTaskSink),
            )),
            runtime,
            swarm,
            worktrees,
            events,
            roles,
            catalog: std::sync::RwLock::new(Vec::new()).into(),
            wake: Arc::new(std::sync::Mutex::new(None)),
            task_writer: spawn_task_writer(),
            spawn_gates: Default::default(),
        });

        state
            .registry
            .set_launcher(Arc::new(SpawnerLauncher::new(&state)));

        state
    }

    /// A session that starts outside Git can run isolated children once the
    /// project becomes a repository with a commit, and the existing refusals
    /// still hold until it does.
    #[tokio::test]
    async fn isolated_spawn_discovers_a_repository_initialized_during_the_session() {
        let project = tempfile::tempdir().expect("project");
        let state_dir = tempfile::tempdir().expect("state");

        // The source the composition root builds, before the project is a repo.
        let mut settings = crate::children::tests::test_settings();
        settings.root.path = project.path().to_path_buf();
        let paths = StatePaths {
            root: state_dir.path().to_path_buf(),
            sessions: state_dir.path().join("sessions"),
            usage: state_dir.path().join("usage"),
        };
        let worktrees = discover_worktrees(&settings, &paths, "s1").await;
        let state = landing_spawner_with(project.path(), state_dir.path(), worktrees);
        let spawner = Arc::new(SessionSpawner::new(Arc::clone(&state)));
        let tool = dx_tools::agent_tools::SpawnAgentsTool::new(
            spawner as Arc<dyn dx_tools::agent_tools::AgentSpawner>,
        );
        let context = ToolContext::new(project.path().to_path_buf(), project.path().to_path_buf());
        let spawn_isolated = |name: &str| {
            ToolCall::new(
                "call-spawn",
                "spawn_agents",
                serde_json::json!({
                    "agents": [{
                        "prompt": "own the parser",
                        "name": name,
                        "isolation": "worktree"
                    }]
                }),
            )
        };

        let refused = tool
            .execute(&spawn_isolated("worker-a"), &context)
            .await
            .expect_err("a directory outside Git has no worktree to offer");

        assert!(
            refused.to_string().contains("isolation \"shared\""),
            "the refusal still offers the shared tree: {refused}"
        );

        // A repository with no commit has no HEAD to cut a worktree from.
        crate::worktrees::tests::git(project.path(), &["init", "--initial-branch=main"]);

        let refused = tool
            .execute(&spawn_isolated("worker-a"), &context)
            .await
            .expect_err("an unborn HEAD has no worktree base");

        assert!(
            refused.to_string().contains("isolation \"shared\""),
            "the refusal still offers the shared tree: {refused}"
        );
        assert!(
            !project.path().join(".git/refs/heads/dx").exists(),
            "a refused spawn creates no branch"
        );

        // The user's first commit is the base the session could not have earlier.
        crate::worktrees::tests::commit_project(project.path());
        std::fs::write(project.path().join("fixture.txt"), "fixture\n").expect("write");
        crate::worktrees::tests::git(project.path(), &["add", "fixture.txt"]);
        crate::worktrees::tests::git(project.path(), &["commit", "-m", "fixture"]);
        let head = git_stdout(project.path(), &["rev-parse", "HEAD"]);

        std::fs::write(project.path().join("fixture.txt"), "uncommitted\n").expect("write");
        let started = tool
            .execute(&spawn_isolated("worker-standalone"), &context)
            .await
            .expect("standalone");
        assert!(
            started.content.contains("local changes"),
            "{}",
            started.content
        );
        let standalone = state
            .registry
            .snapshots()
            .pop()
            .expect("standalone")
            .worktree
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(standalone.path.join("fixture.txt")).unwrap(),
            "fixture\n"
        );

        // The same session now has an isolated member and an integration base.
        let swarm_name = state
            .swarm
            .start(
                "fix the parser",
                dx_core::usage::Decimal::parse("5").expect("budget"),
            )
            .await
            .expect("the swarm starts");

        tool.execute(&spawn_isolated("worker-a"), &context)
            .await
            .expect("the isolated spawn starts after the first commit");

        let member = state.registry.snapshots().pop().expect("the member");
        let member_branch = format!("dx/s1/{}", member.id);
        let worktree = member.worktree.expect("the member has a worktree");
        let integration = state.swarm.integration().expect("the integration base");
        let integration_branch = format!("dx/s1/swarm-{swarm_name}");

        assert_eq!(
            worktree.branch.as_deref(),
            Some(member_branch.as_str()),
            "{worktree:?}"
        );
        assert_eq!(
            worktree.base_commit.as_deref(),
            Some(head.as_str()),
            "the member starts at the commit the session now has: {worktree:?}"
        );
        assert_eq!(
            integration.branch.as_deref(),
            Some(integration_branch.as_str()),
            "{integration:?}"
        );
        assert_eq!(
            integration.base_commit.as_deref(),
            Some(head.as_str()),
            "the integration base is the current HEAD: {integration:?}"
        );
        assert_eq!(git_stdout(&integration.path, &["rev-parse", "HEAD"]), head);
        assert!(
            worktree.path.join("fixture.txt").exists(),
            "the worktree holds the committed fixture"
        );
    }

    /// The trimmed stdout of one git query, with the developer's global
    /// configuration ignored, so a signing policy cannot decide these tests.
    fn git_stdout(dir: &std::path::Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .expect("git runs");

        assert!(
            output.status.success(),
            "git {args:?} failed in {}: {}",
            dir.display(),
            String::from_utf8_lossy(&output.stderr)
        );

        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// Wait until `query` answers something other than an empty string.
    async fn wait_until(mut query: impl FnMut() -> String) -> String {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let answer = query();

                if !answer.is_empty() {
                    return answer;
                }

                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the swarm got there")
    }

    /// One `integration` member lands its worktree's work, and the next member
    /// starts from what it landed. The user's checkout and branch never move.
    #[tokio::test]
    async fn worktree_members_are_cut_from_the_integration_branch_and_land_onto_it() {
        let project = tempfile::tempdir().expect("project");
        let state_dir = tempfile::tempdir().expect("state");

        crate::worktrees::tests::commit_project(project.path());

        let before_head = git_stdout(project.path(), &["rev-parse", "HEAD"]);
        let before_status = git_stdout(project.path(), &["status", "--porcelain"]);

        let (state, _worktrees) = landing_spawner(project.path(), state_dir.path());
        let spawner = Arc::new(SessionSpawner::new(Arc::clone(&state)));
        let swarm_name = state
            .swarm
            .start(
                "audit the parser",
                dx_core::usage::Decimal::parse("5").expect("budget"),
            )
            .await
            .expect("the swarm starts");
        let tool = dx_tools::agent_tools::SpawnAgentsTool::new(
            spawner as Arc<dyn dx_tools::agent_tools::AgentSpawner>,
        );
        let context = ToolContext::new(project.path().to_path_buf(), project.path().to_path_buf());

        tool.execute(
            &ToolCall::new(
                "call-spawn-a",
                "spawn_agents",
                serde_json::json!({
                    "agents": [{
                        "prompt": "own the parser",
                        "name": "worker-a",
                        "brief": "owns src/parser.rs",
                        "isolation": "worktree"
                    }]
                }),
            ),
            &context,
        )
        .await
        .expect("the worktree member starts");

        let first = state
            .registry
            .snapshots_of(&[AgentId::new("a1")])
            .pop()
            .expect("the member");
        let first_worktree = first.worktree.clone().expect("a worktree of its own");
        let integration = state.swarm.integration().expect("the integration branch");

        assert!(
            integration
                .branch
                .as_deref()
                .is_some_and(|branch| branch.ends_with(&format!("swarm-{swarm_name}"))),
            "{integration:?}"
        );
        assert_ne!(
            first_worktree.path, integration.path,
            "a worktree member writes in a checkout of its own"
        );
        assert_eq!(
            git_stdout(&first_worktree.path, &["rev-parse", "HEAD"]),
            git_stdout(&integration.path, &["rev-parse", "HEAD"]),
            "the first worktree member creates the integration branch and starts from its tip"
        );

        // Wait for the member's first turn to end, then give it work to land.
        assert!(
            state
                .registry
                .wait_for_change(&[AgentId::new("a1")], Some(Duration::from_secs(20)))
                .await
        );
        std::fs::write(first_worktree.path.join("member.txt"), "from worker-a\n").expect("write");
        state
            .registry
            .wake(&AgentId::new("a1"), "land your work".to_owned())
            .expect("the member is woken");

        let landed_subject = wait_until(|| {
            let discussed = git_stdout(
                project.path(),
                &[
                    "log",
                    "-1",
                    "--format=%s",
                    &format!("dx/s1/swarm-{swarm_name}"),
                ],
            );

            match discussed == "@worker-a: add member.txt" {
                true => discussed,
                false => String::new(),
            }
        })
        .await;

        assert_eq!(landed_subject, "@worker-a: add member.txt");
        assert!(
            integration.path.join("member.txt").exists(),
            "the landing fast-forwarded the integration worktree"
        );

        // The swarm learns what landed, without the member having to post it.
        // The board post follows the Git work, so it is waited for.
        let announced = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let found = state
                    .swarm
                    .read(None, Some("worker-a"), None)
                    .into_iter()
                    .find(|post| post.text.contains("landed"));

                if let Some(post) = found {
                    return post;
                }

                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the landing is announced on the board");

        assert_eq!(announced.to, vec!["coordinator".to_owned()]);
        assert!(announced.text.contains("member.txt"), "{}", announced.text);

        // A member spawned after the landing builds on it.
        tool.execute(
            &ToolCall::new(
                "call-spawn-b",
                "spawn_agents",
                serde_json::json!({
                    "agents": [{
                        "prompt": "extend the parser",
                        "name": "worker-b",
                        "isolation": "worktree"
                    }]
                }),
            ),
            &context,
        )
        .await
        .expect("the second worktree member starts");

        let second = state
            .registry
            .snapshots_of(&[AgentId::new("a2")])
            .pop()
            .expect("the second member");
        let second_worktree = second.worktree.clone().expect("a worktree of its own");

        assert_eq!(
            git_stdout(&second_worktree.path, &["rev-parse", "HEAD"]),
            git_stdout(&integration.path, &["rev-parse", "HEAD"]),
            "the second member starts from what the first landed"
        );
        assert!(
            second_worktree.path.join("member.txt").exists(),
            "the second member sees the first member's landed work"
        );
        assert_ne!(
            first_worktree.path, second_worktree.path,
            "each member has a worktree of its own"
        );

        // The user's checkout and branch are exactly where they were.
        assert_eq!(
            git_stdout(project.path(), &["rev-parse", "HEAD"]),
            before_head
        );
        assert_eq!(
            git_stdout(project.path(), &["status", "--porcelain"]),
            before_status
        );
        assert_eq!(
            git_stdout(project.path(), &["rev-parse", "--abbrev-ref", "HEAD"]),
            "main"
        );
        assert!(!project.path().join("member.txt").exists());
    }

    /// An `integration` member runs inside the integration worktree itself: it
    /// gets no branch of its own, and the swarm creates the worktree for it.
    #[tokio::test]
    async fn an_integration_member_runs_inside_the_integration_worktree() {
        let project = tempfile::tempdir().expect("project");
        let state_dir = tempfile::tempdir().expect("state");

        crate::worktrees::tests::commit_project(project.path());

        let (state, _worktrees) = landing_spawner(project.path(), state_dir.path());
        let spawner = Arc::new(SessionSpawner::new(Arc::clone(&state)));
        let swarm_name = state
            .swarm
            .start(
                "audit the parser",
                dx_core::usage::Decimal::parse("5").expect("budget"),
            )
            .await
            .expect("the swarm starts");
        let tool = dx_tools::agent_tools::SpawnAgentsTool::new(
            spawner as Arc<dyn dx_tools::agent_tools::AgentSpawner>,
        );
        let context = ToolContext::new(project.path().to_path_buf(), project.path().to_path_buf());

        tool.execute(
            &ToolCall::new(
                "call-spawn-verifier",
                "spawn_agents",
                serde_json::json!({
                    "agents": [{
                        "prompt": "verify the parser",
                        "name": "checker",
                        "role": "verifier"
                    }]
                }),
            ),
            &context,
        )
        .await
        .expect("the verifier starts");

        let member = state
            .registry
            .snapshots_of(&[AgentId::new("a1")])
            .pop()
            .expect("the member");
        let integration = state.swarm.integration().expect("the integration branch");

        assert_eq!(
            member.isolation,
            Isolation::Integration,
            "a verifier checks the assembled branch"
        );
        assert_eq!(
            member
                .worktree
                .as_ref()
                .map(|worktree| worktree.path.clone()),
            Some(integration.path.clone()),
            "the verifier runs in the integration worktree itself"
        );
        assert!(
            integration
                .branch
                .as_deref()
                .is_some_and(|branch| branch == format!("dx/s1/swarm-{swarm_name}")),
            "{integration:?}"
        );
        assert!(
            !project
                .path()
                .join(".git/refs/heads")
                .join("dx/s1/a1")
                .exists(),
            "an integration member gets no branch of its own"
        );
        assert!(
            state
                .swarm
                .integration()
                .is_some_and(|tree| tree.path == integration.path),
            "the swarm records the worktree it runs in"
        );
    }

    /// Finishing removes the swarm's members and keeps everything they made: the
    /// integration branch, its worktree, and every member worktree and branch.
    #[tokio::test]
    async fn finishing_removes_the_members_and_keeps_their_work() {
        let project = tempfile::tempdir().expect("project");
        let state_dir = tempfile::tempdir().expect("state");

        crate::worktrees::tests::commit_project(project.path());

        let (state, _worktrees) = landing_spawner(project.path(), state_dir.path());
        let spawner = Arc::new(SessionSpawner::new(Arc::clone(&state)));
        let swarm_name = state
            .swarm
            .start(
                "audit the parser",
                dx_core::usage::Decimal::parse("5").expect("budget"),
            )
            .await
            .expect("the swarm starts");
        let tool = dx_tools::agent_tools::SpawnAgentsTool::new(
            spawner as Arc<dyn dx_tools::agent_tools::AgentSpawner>,
        );
        let context = ToolContext::new(project.path().to_path_buf(), project.path().to_path_buf());

        tool.execute(
            &ToolCall::new(
                "call-spawn-a",
                "spawn_agents",
                serde_json::json!({
                    "agents": [{
                        "prompt": "own the parser",
                        "name": "worker-a",
                        "isolation": "worktree"
                    }]
                }),
            ),
            &context,
        )
        .await
        .expect("the worktree member starts");

        let worktree = state
            .registry
            .snapshots_of(&[AgentId::new("a1")])
            .pop()
            .and_then(|snapshot| snapshot.worktree)
            .expect("a worktree of its own");
        let integration = state.swarm.integration().expect("the integration branch");
        let branch = integration.branch.clone().expect("a branch");

        // Make the member work again, so finishing has a turn to cancel.
        assert!(
            state
                .registry
                .wait_for_change(&[AgentId::new("a1")], Some(Duration::from_secs(20)))
                .await
        );
        state
            .registry
            .wake(&AgentId::new("a1"), "hold still".to_owned())
            .expect("the member is woken");

        tokio::time::timeout(Duration::from_secs(20), async {
            while state.registry.working() == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the member is working");

        let summary = state.finish_swarm().await.expect("the swarm finished");

        assert!(summary.contains("Swarm finished"), "{summary}");
        assert!(summary.contains(&branch), "{summary}");
        assert!(summary.contains("nothing was deleted"), "{summary}");
        assert!(
            summary.contains(&integration.path.display().to_string()),
            "the worktree the user reviews is named: {summary}"
        );

        // The post renders as markdown, where one newline is a soft break: the
        // report only reads as a report if every block is its own paragraph and
        // each member sits on a row of its own.
        let lines = summary.lines().collect::<Vec<_>>();

        assert!(
            lines[0].starts_with("@user **Swarm finished** · ")
                && lines[0].contains("$0.00 of $5.00")
                && lines[0].contains(" post")
                && !lines[0].contains(&swarm_name),
            "the headline is its own line and hides the generated name: {summary}"
        );
        assert!(
            lines.contains(&"| member | state | branch |"),
            "the members are a table: {summary}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("`@worker-a`") && line.contains("`dx/s1/a1`")),
            "each member's state and branch share one row: {summary}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("Integration branch")),
            "the integration branch is its own paragraph: {summary}"
        );
        assert!(
            lines
                .last()
                .is_some_and(|line| line.starts_with("Nothing was merged")),
            "the closing sentence is its own paragraph: {summary}"
        );

        let member = state
            .registry
            .snapshots_of(&[AgentId::new("a1")])
            .pop()
            .expect("the member");

        assert_eq!(
            member.status,
            ChildStatus::Removed,
            "finishing retires the swarm's members without replaying their turn"
        );
        assert_eq!(state.swarm.active_name(), None, "the swarm is history");
        assert!(state.finish_swarm().await.is_none(), "finishing is final");

        // A removed member cannot be woken, by the composer or by the model:
        // its work is preserved for the user, not extended after the swarm ends.
        let error = state
            .registry
            .wake(&AgentId::new("a1"), "keep going".to_owned())
            .expect_err("a removed member cannot be woken");

        assert!(error.contains("removed"), "{error}");
        assert!(
            SessionSpawner::new(Arc::clone(&state))
                .steer(&AgentId::new("a1"), "keep going".to_owned())
                .await
                .is_err(),
            "steering a removed member has to be refused"
        );

        assert_eq!(
            state.registry.working(),
            0,
            "no member is left working behind a finished swarm"
        );

        // Nothing on disk was removed.
        assert!(worktree.path.exists(), "the member worktree stays");
        assert!(integration.path.exists(), "the integration worktree stays");
        assert_eq!(
            git_stdout(
                project.path(),
                &["rev-parse", "--verify", &format!("refs/heads/{branch}")]
            )
            .len(),
            40,
            "the integration branch stays"
        );
        assert_eq!(
            git_stdout(
                project.path(),
                &["rev-parse", "--verify", "refs/heads/dx/s1/a1"]
            )
            .len(),
            40,
            "the member branch stays"
        );

        // The user reviews the summary on the board, which mentions them.
        let posted = state
            .swarm
            .read(None, None, None)
            .into_iter()
            .last()
            .expect("the summary post");

        assert_eq!(posted.from, dx_core::board::DX);
        assert_eq!(
            posted.to,
            vec![dx_core::board::USER.to_owned()],
            "the summary is the user's, not an address to the members its table names"
        );
        assert!(
            posted.text.starts_with("@user **Swarm finished** · ")
                && posted.text.contains("$0.00 of $5.00")
                && !posted
                    .text
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .contains(&swarm_name),
            "{}",
            posted.text
        );
    }

    /// The completion post uses the shared USD formatter while the event and
    /// journal fields keep their exact decimal values.
    #[tokio::test]
    async fn swarm_completion_post_formats_shared_usd() {
        let project = tempfile::tempdir().expect("project");
        let state_dir = tempfile::tempdir().expect("state");

        crate::worktrees::tests::commit_project(project.path());

        let (state, _worktrees) = landing_spawner(project.path(), state_dir.path());

        state
            .swarm
            .start(
                "audit the parser",
                dx_core::usage::Decimal::parse("5").expect("budget"),
            )
            .await
            .expect("the swarm starts");
        state
            .swarm
            .record_spend(
                &AgentId::root(),
                Some(dx_core::usage::Decimal::parse("2.17543351").expect("spend")),
            )
            .await;

        let view = state.swarm.view().expect("a swarm");
        assert_eq!(view.spent_usd, "2.17543351");
        assert_eq!(view.budget_usd, "5");

        let summary = state.swarm_summary(&view);

        assert!(summary.contains("$2.18 of $5.00"), "{summary}");

        let mut malformed = view.clone();
        malformed.spent_usd = "n/a".to_owned();
        malformed.budget_usd = "$n/a".to_owned();
        let summary = state.swarm_summary(&malformed);

        assert!(summary.contains("$n/a of $n/a"), "{summary}");
        assert!(!summary.contains("$$n/a"), "{summary}");
    }

    /// Generated reports hide the swarm name while keeping the exact spent
    /// status, user posts, and internal identifier.
    #[tokio::test]
    async fn session_swarm_reports_omit_generated_name() {
        let project = tempfile::tempdir().expect("project");
        let state_dir = tempfile::tempdir().expect("state");

        crate::worktrees::tests::commit_project(project.path());

        let (state, _worktrees) = landing_spawner(project.path(), state_dir.path());
        let name = state
            .swarm
            .start(
                "audit the parser",
                dx_core::usage::Decimal::parse("5").expect("budget"),
            )
            .await
            .expect("the swarm starts");

        assert_eq!(name, "audit-the-parser");

        let user_post = format!("the swarm {name} stays in this user post");
        state
            .swarm
            .post(dx_core::board::USER, user_post.clone(), false)
            .await
            .expect("user post");

        state
            .swarm
            .record_spend(
                &AgentId::root(),
                Some(dx_core::usage::Decimal::parse("2.17543351").expect("spend")),
            )
            .await;

        let view = state.swarm.view().expect("a swarm");
        assert_eq!(view.name, name, "structured view keeps the identifier");
        assert_eq!(view.spent_usd, "2.17543351");
        assert_eq!(view.budget_usd, "5");

        let summary = state.swarm_summary(&view);
        let headline = summary.lines().next().expect("headline");

        assert!(
            headline.starts_with("@user **Swarm finished** · 1 post · $2.18 of $5.00"),
            "{summary}"
        );
        assert!(!headline.contains(&name), "{headline}");

        let posts = state.swarm.read(None, None, None);
        assert!(
            posts.iter().any(|post| post.text == user_post),
            "a user post containing the name survives: {posts:?}"
        );

        state
            .swarm
            .record_spend(
                &AgentId::root(),
                Some(dx_core::usage::Decimal::parse("2.82456649").expect("rest of budget")),
            )
            .await;

        let exhausted = state
            .swarm
            .read(None, None, None)
            .into_iter()
            .find(|post| post.from == dx_core::board::DX && post.text.contains("exhausted"))
            .expect("the budget notice");

        assert!(
            exhausted
                .text
                .contains("budget of $5.00 exhausted ($5.00 spent)"),
            "{}",
            exhausted.text
        );
        assert!(!exhausted.text.contains(&name), "{}", exhausted.text);
    }

    /// The summary reads as a report before anyone joins it: no table to draw,
    /// and the post count agrees with the number of posts.
    #[tokio::test]
    async fn a_summary_with_no_members_counts_its_posts() {
        let project = tempfile::tempdir().expect("project");
        let state_dir = tempfile::tempdir().expect("state");

        crate::worktrees::tests::commit_project(project.path());

        let (state, _worktrees) = landing_spawner(project.path(), state_dir.path());

        state
            .swarm
            .start(
                "audit the parser",
                dx_core::usage::Decimal::parse("5").expect("budget"),
            )
            .await
            .expect("the swarm starts");

        state
            .swarm
            .note_to(
                dx_core::board::DX,
                vec![dx_core::board::USER.to_owned()],
                "one post".to_owned(),
            )
            .await
            .expect("a post");

        let summary = state.swarm_summary(&state.swarm.view().expect("a swarm"));

        assert!(summary.contains("· 1 post ·"), "{summary}");
        assert!(
            summary.contains("The swarm had no members left."),
            "{summary}"
        );
        assert!(
            !summary.contains("| member | state | branch |"),
            "an empty roster has no table to draw: {summary}"
        );

        state
            .swarm
            .note_to(
                dx_core::board::DX,
                vec![dx_core::board::USER.to_owned()],
                "another post".to_owned(),
            )
            .await
            .expect("a second post");

        let summary = state.swarm_summary(&state.swarm.view().expect("a swarm"));

        assert!(summary.contains("· 2 posts ·"), "{summary}");
    }
    #[tokio::test]
    async fn saturated_spawn_cancellation_keeps_live_and_replayed_roster_equal() {
        let dir = tempfile::tempdir().expect("state dir");
        let (paths, journal) = pending_journal(dir.path());
        let entered = Arc::new(tokio::sync::Notify::new());
        let (state, publisher, mut received) =
            spawner_with_publisher(dir.path(), Arc::clone(&journal), Arc::clone(&entered));
        let filler = CancellationToken::new();

        assert!(
            publisher
                .publish_transition(
                    SessionTransition::SessionChanged {
                        session_id: "full".to_owned(),
                    },
                    &filler,
                )
                .await,
            "the capacity-one stream is full"
        );

        let spawner = Arc::new(SessionSpawner::new(Arc::clone(&state)));
        let starting = Arc::clone(&spawner);
        let task = tokio::spawn(async move { starting.start(request("a1")).await });

        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("the spawn reaches AgentSpawned publication");

        task.abort();
        let _ = task.await;

        let id = AgentId::new("a1");
        assert_eq!(
            state.registry.snapshots_of(std::slice::from_ref(&id)).len(),
            1,
            "the live registry keeps the journaled member after cancellation"
        );

        // Let the member task released by the dropped publication finish its
        // turn so live and replayed state can be compared.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let _ = received.try_recv();

                if state.registry.report(&id).is_some()
                    && state
                        .registry
                        .snapshots_of(std::slice::from_ref(&id))
                        .first()
                        .is_some_and(|snapshot| snapshot.status == ChildStatus::Failed)
                {
                    break;
                }

                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the released member settles");

        let _ = received.try_recv();
        journal.sync().await.expect("journal sync");

        let live = state
            .registry
            .snapshots_of(std::slice::from_ref(&id))
            .pop()
            .expect("the live member");
        let replayed =
            crate::session::load_read_only(&paths, journal.id()).expect("the session replays");
        assert_eq!(replayed.members.len(), 1, "{:?}", replayed.members);
        assert_eq!(replayed.members[0].request.id, live.id);

        let mut expected = request("a1");

        expected.session_id = journal.id().to_string();
        assert_eq!(replayed.members[0].request, expected);
        assert_eq!(
            replayed.members[0].status, live.status,
            "replayed member status matches the live registry"
        );
    }

    #[tokio::test]
    async fn panicking_member_cancellation_settles_without_draining() {
        let dir = tempfile::tempdir().expect("state dir");
        let (paths, journal) = pending_journal(dir.path());
        let PanickingSpawner {
            state,
            filled,
            release,
            unwinding,
            mut received,
        } = panicking_spawner_with_publisher(dir.path(), Arc::clone(&journal));
        let spawner = Arc::new(SessionSpawner::new(Arc::clone(&state)));
        let mut request = request("a1");

        request.tools =
            Some(ToolSelection::parse(&["boom".to_owned()]).expect("the panicking tool"));
        let starting = Arc::clone(&spawner);
        let start_task = tokio::spawn(async move { starting.start(request).await });

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let record = received.recv().await.expect("the stream is open");

                if let EventKind::Agent { event, .. } = &record.kind
                    && let AgentEvent::AgentEvent { event: inner, .. } = event.as_ref()
                    && matches!(
                        inner.as_ref(),
                        AgentEvent::ToolCallStarted { tool, .. } if tool == "boom"
                    )
                {
                    break;
                }
            }
        })
        .await
        .expect("the member reaches the panicking tool");

        tokio::time::timeout(Duration::from_secs(5), filled.notified())
            .await
            .expect("the panicking tool fills the capacity-one stream");
        tokio::time::timeout(Duration::from_secs(5), start_task)
            .await
            .expect("the start completes")
            .expect("the start task finishes")
            .expect("the member starts");

        assert_eq!(
            received.len(),
            1,
            "the capacity-one stream is full before the task unwinds"
        );

        let id = AgentId::new("a1");

        release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), unwinding.notified())
            .await
            .expect("the panicking tool unwinds");
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }

        assert_eq!(
            state.registry.snapshots_of(std::slice::from_ref(&id))[0].status,
            ChildStatus::Working,
            "panic recovery is stalled before settlement"
        );
        assert!(
            state.registry.report(&id).is_none(),
            "the panicked turn has not settled while the stream is full"
        );
        state.registry.pause(std::slice::from_ref(&id));

        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if state.registry.report(&id).is_some() {
                    return;
                }

                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("pausing a panicking member settles it without draining the stream");

        let snapshot = state
            .registry
            .snapshots_of(std::slice::from_ref(&id))
            .pop()
            .expect("the member remains in the roster");
        assert_eq!(snapshot.status, ChildStatus::Failed);
        assert_eq!(snapshot.turns, 1, "registry settlement completed");
        assert_eq!(
            state.registry.working(),
            0,
            "the panicked member releases its slot"
        );
        assert_eq!(
            received.len(),
            1,
            "the receiver was never drained to settle the member"
        );
        assert_eq!(
            member_states(&paths, &journal),
            vec!["working".to_owned(), "failed".to_owned()],
            "the panic settlement is journaled"
        );
    }
}
