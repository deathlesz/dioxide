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
    AgentId, AgentRegistry, AgentReport, ChildProfile, ChildStatus, RoleProfile, SpawnRequest,
};
use dx_core::task::{TaskGraph, TaskRecord};
use dx_core::worktree::Worktrees;
use dx_tools::agent_tools::{AgentSpawner, SpawnSelection};
use dx_tools::task_tools::{SharedTasks, TaskSink};

use crate::children::{ChildOutcome, ChildRuntime, SessionBinding, run_child};
use crate::session::SessionJournal;
use crate::worktrees::{GitWorktrees, SessionWorktrees};

/// Shared state the spawn tools and the driver both read.
pub struct SpawnerState {
    pub registry: AgentRegistry,
    /// The one task graph for the session, shared with the `task_*` tools.
    pub tasks: Arc<SharedTasks>,
    /// The child factory state, whose binding names the session records go to.
    pub runtime: ChildRuntime,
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
    pub wake_on_finish: bool,
    /// Shared with the driver's idle wake, so a finish can wake a sleeping parent.
    pub wake: std::sync::Mutex<Option<Arc<tokio::sync::Notify>>>,
    pub task_writer: tokio::sync::mpsc::UnboundedSender<TaskWrite>,
}

impl SpawnerState {
    /// Publish the catalog the parent is using now.
    pub fn set_catalog(&self, models: &[ModelInfo]) {
        *self
            .catalog
            .write()
            .unwrap_or_else(|poison| poison.into_inner()) = models.to_vec();
    }

    pub async fn flush_task_writer(&self) -> Result<(), &'static str> {
        let (ack, done) = tokio::sync::oneshot::channel();
        self.task_writer
            .send(TaskWrite::Barrier(ack))
            .map_err(|_| "the task writer stopped")?;
        done.await
            .map_err(|_| "the task writer did not acknowledge the recovery barrier")
    }

    /// Point the spawner and its children at another session.
    ///
    /// The registered `spawn_agents` and `task_*` tools hold clones of this state
    /// for the life of the process, so a `/resume` or `/new-session` switch
    /// re-points the shared binding and replaces the task graph in place instead
    /// of rebuilding them.
    pub fn rebind(&self, journal: Option<Arc<SessionJournal>>, records: &[TaskRecord]) {
        let id = journal
            .as_ref()
            .map(|journal| journal.id().to_string())
            .unwrap_or_else(|| "run".to_owned());

        // The previous session's children must not outlive the switch: they
        // would mark the new session's task ids and journal those changes here.
        // Cancelling is best effort, so the completion path and the children's
        // task tools are also pinned to the session that spawned them.
        self.registry.abandon_all();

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
    }

    /// Attach the driver's wake. Called once, when the driver starts.
    pub fn set_idle_wake(&self, wake: Arc<tokio::sync::Notify>) {
        *self
            .wake
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(wake);
    }

    /// Whether a finished child should start a turn on an idle parent.
    pub fn wake_on_finish(&self) -> bool {
        self.wake_on_finish
    }

    fn idle_wake(&self) -> Option<Arc<tokio::sync::Notify>> {
        self.wake
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }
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
}

#[async_trait]
impl AgentSpawner for SessionSpawner {
    fn role(&self, name: &str) -> Option<RoleProfile> {
        self.state.roles.get(name).cloned()
    }

    fn preflight(&self, selection: &SpawnSelection) -> Result<ChildProfile, String> {
        let parent = &selection.parent;
        let settings = &self.state.runtime.settings;

        let (
            route,
            model,
            context_limit,
            max_output_tokens,
            supports_images,
            supports_reasoning,
            reasoning_profile,
        ) = match selection.model.as_deref() {
            None => (
                None,
                parent.model.clone(),
                parent
                    .context_limit
                    .unwrap_or(dx_core::DEFAULT_CONTEXT_LIMIT_FALLBACK),
                parent.max_output_tokens,
                parent.supports_images,
                parent.supports_reasoning,
                parent.reasoning_profile.clone(),
            ),
            Some(raw) => {
                let pin = crate::model_select::ModelPin::parse(raw)?;

                // A pin decides which credential pays for the child, so an
                // unauthenticated route is refused rather than attempted.
                if let Some((routing, _)) = &self.state.runtime.routing
                    && !routing.provider_authenticated(pin.route)
                {
                    return Err(format!(
                        "`{raw}` needs a credential for {}; run /login {} first",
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
                    resolved.reasoning_profile,
                )
            }
        };

        let (reasoning_effort, inherited) = match selection.reasoning_effort.as_deref() {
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
            None => (parent.reasoning_effort, true),
        };

        // A level the effective model does not offer is refused, never clamped
        // and never retried on another route: the caller can choose again. A
        // level nobody named has to say so, or the caller retries unchanged.
        if !reasoning_profile.supports(reasoning_effort) {
            let provenance = match inherited {
                true => {
                    " (inherited from your current selection; name a reasoning_effort this model \
                     offers)"
                }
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
            reasoning_effort,
            reasoning_profile,
        })
    }

    fn registry(&self) -> AgentRegistry {
        self.state.registry.clone()
    }

    fn worktrees(&self) -> Arc<dyn Worktrees> {
        Arc::<SessionWorktrees>::clone(&self.state.worktrees)
    }

    async fn allocate(&self) -> Result<AgentId, String> {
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

    fn task_exists(&self, id: &dx_core::task::TaskId) -> bool {
        self.state.tasks.graph().get(id).is_some()
    }

    fn cancel_task(&self, id: &dx_core::task::TaskId) {
        let shared = &self.state.tasks;
        let mut graph = shared.graph();

        if graph
            .set_state(id, dx_core::task::TaskState::Cancelled)
            .is_ok()
        {
            shared.sink().changed(&graph, id);
        }
    }

    fn task_for(&self, title: &str) -> Option<dx_core::task::TaskId> {
        let shared = Arc::clone(&self.state.tasks);
        let id = {
            let mut graph = shared.graph();
            let id = graph.create(title, []).ok()?;

            // Announce through the same sink the task tools use, so the journal
            // and the dashboard see one record per change.
            shared.sink().created(title, &id, &[]);
            shared.sink().changed(&graph, &id);
            id
        };

        Some(id)
    }

    async fn start(&self, request: SpawnRequest) -> Result<(), String> {
        // Pin the session once, before the child task exists: the spawn record,
        // the child's journal directory, and its request namespace all name this
        // id even if a switch lands before the task is first polled.
        let state = Arc::clone(&self.state);
        let journal = state.runtime.journal();
        let mut request = request;
        let mut runtime = state.runtime.clone();
        if let Some((routing, route)) = runtime.routing.take() {
            runtime.provider = match request.profile.route.as_deref() {
                // A pinned child bills the route its pin names, not the route
                // the parent is on now.
                Some(id) => {
                    let pinned = crate::providers::Route::from_id(id)
                        .ok_or_else(|| format!("`{id}` is not a billing route"))?;

                    Arc::new(crate::providers::RouteSelector::new(
                        routing,
                        Arc::new(std::sync::Mutex::new(pinned)),
                    ))
                }
                None => crate::providers::RouteSelector::snapshot(routing, &route),
            };
        }

        request.session_id = state.runtime.session_id();

        // Register and spawn with no await between them: the slot is held and
        // the task exists before the tool returns, so no caller can observe a
        // registered child that has not started.
        let cancel = state.registry.register(request.clone())?;
        // Children are single level: every child reports to the root.
        let parent = AgentId::root();
        let started = std::time::Instant::now();

        tokio::spawn(async move {
            // The root journal is the session's record, but a failure to append
            // must not strand the child: its own journal is authoritative.
            if let Some(journal) = &journal
                && let Err(error) = journal
                    .append(crate::session::JournalRecord::AgentSpawned {
                        agent: request.id.to_string(),
                        role: request.role.clone(),
                        task: request.task.as_ref().map(ToString::to_string),
                        isolation: request.isolation.as_str().to_owned(),
                        worktree: request
                            .worktree
                            .as_ref()
                            .map(|tree| tree.path.display().to_string()),
                        branch: request
                            .worktree
                            .as_ref()
                            .and_then(|tree| tree.branch.clone()),
                    })
                    .await
            {
                tracing::warn!(
                    target: "dx::agents",
                    agent = %request.id,
                    "cannot journal the spawn: {error}"
                );
            }

            state.events.send(AgentEvent::AgentSpawned {
                agent: request.id.to_string(),
                role: request.role.clone(),
                task: request.task.as_ref().map(ToString::to_string),
                isolation: request.isolation.as_str().to_owned(),
                worktree: request
                    .worktree
                    .as_ref()
                    .map(|tree| tree.path.display().to_string()),
            });

            // The child runs in its own task so a panic or an abort becomes a
            // report instead of a permanently running registry entry.
            let child_request = request.clone();
            let inner =
                tokio::spawn(
                    async move { run_child(Arc::new(runtime), child_request, cancel).await },
                );

            let outcome = match inner.await {
                Ok(outcome) => outcome,
                Err(error) if error.is_cancelled() => ChildOutcome {
                    report: AgentReport {
                        agent: request.id.clone(),
                        role: request.role.clone(),
                        status: ChildStatus::Cancelled,
                        summary: "the agent was cancelled before it reported".to_owned(),
                        steps: 0,
                        usage: dx_core::usage::Usage::default(),
                        task: request.task.clone(),
                        worktree: request.worktree.clone(),
                        elapsed_ms: started.elapsed().as_millis(),
                    },
                },
                Err(error) => ChildOutcome {
                    report: AgentReport {
                        agent: request.id.clone(),
                        role: request.role.clone(),
                        status: ChildStatus::Failed,
                        summary: format!("the agent task stopped unexpectedly: {error}"),
                        steps: 0,
                        usage: dx_core::usage::Usage::default(),
                        task: request.task.clone(),
                        worktree: request.worktree.clone(),
                        elapsed_ms: started.elapsed().as_millis(),
                    },
                },
            };
            let report = outcome.report;

            state.events.send(AgentEvent::AgentFinished {
                agent: report.agent.to_string(),
                role: report.role.clone(),
                status: report.status,
                summary: report.summary.clone(),
                steps: report.steps,
                task: report.task.as_ref().map(ToString::to_string),
                worktree: report
                    .worktree
                    .as_ref()
                    .map(|tree| tree.path.display().to_string()),
                branch: report
                    .worktree
                    .as_ref()
                    .and_then(|tree| tree.branch.clone()),
                elapsed_ms: u64::try_from(report.elapsed_ms).unwrap_or(u64::MAX),
            });

            // A child abandoned by a session switch must not mark the new
            // session's task graph, journal into it, or wake it.
            if request.session_id != state.runtime.session_id() {
                return;
            }

            // The check above is not atomic with a switch, so the graph update
            // checks the session again under the graph guard.
            finish_task(&state.tasks, &request.session_id, &report);
            state.registry.finish(report.clone(), &parent);

            if let Some(wake) = state.idle_wake() {
                wake.notify_one();
            }
        });

        Ok(())
    }
}

/// Mark the child's task complete or cancelled, and journal it.
///
/// `session` is the session that spawned the child. A child that outlived a
/// switch leaves the graph alone: its task id names a task in the session it
/// was spawned from, and the same id in the session switched to is a
/// different task.
fn finish_task(tasks: &SharedTasks, session: &str, report: &AgentReport) {
    let Some(task) = &report.task else {
        return;
    };

    // A cancelled child records `cancelled` rather than leaving the task
    // untouched: the work stopped, and a task that still looks pending would
    // suggest it is still going to happen.
    let graph_state = match report.status {
        ChildStatus::Completed => dx_core::task::TaskState::Completed,
        ChildStatus::Failed => dx_core::task::TaskState::Pending,
        ChildStatus::Cancelled => dx_core::task::TaskState::Cancelled,
        ChildStatus::Running => return,
    };

    let Some(mut graph) = tasks.graph_in(session) else {
        tracing::debug!(
            target: "dx::tasks",
            agent = %report.agent,
            "dropping the task update of a child from a session that is no longer open"
        );

        return;
    };

    if graph.set_state(task, graph_state).is_err() {
        return;
    }

    // The sink journals and broadcasts in one place, so a spawn's task
    // update looks exactly like a model-driven one.
    tasks.sink().changed(&graph, task);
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
            };

            if let Err(error) = journal
                .append(crate::session::JournalRecord::Task(record))
                .await
            {
                tracing::warn!(
                    target: "dx::tasks",
                    session = %journal.id(),
                    "cannot journal a task change: {error}"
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

impl TaskSink for JournalTaskSink {
    fn created(&self, title: &str, id: &dx_core::task::TaskId, deps: &[dx_core::task::TaskId]) {
        self.record(TaskRecord::Created {
            id: Some(id.clone()),
            title: title.to_owned(),
            deps: deps.to_vec(),
        });

        self.events.send(AgentEvent::TaskChanged {
            id: id.to_string(),
            title: title.to_owned(),
            state: dx_core::task::TaskState::Pending,
            blocked: false,
            owner: None,
        });
    }

    fn changed(&self, graph: &TaskGraph, id: &dx_core::task::TaskId) {
        let Some(task) = graph.get(id).cloned() else {
            return;
        };

        self.record(TaskRecord::Updated {
            id: task.id.clone(),
            state: task.state,
            owner: task.owner.clone(),
        });

        self.events.send(AgentEvent::TaskChanged {
            id: task.id.to_string(),
            title: task.title.clone(),
            state: task.state,
            blocked: graph.blocked(&task.id),
            owner: task.owner,
        });
    }

    fn dependency_added(&self, id: &dx_core::task::TaskId, dep: &dx_core::task::TaskId) {
        self.record(TaskRecord::DependencyAdded {
            id: id.clone(),
            dep: dep.clone(),
        });
    }
}

/// Discover the worktree source for a session.
///
/// A project outside Git is not an error here: read-only children can still run
/// shared. Only a child that asks for `worktree` isolation is refused, and it is
/// refused with an error rather than silently sharing the tree. The returned
/// source is rebound to each new session by [`SpawnerState::rebind`].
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
    let project = settings.root.path.clone();
    let identity = session.to_owned();
    let discovered = tokio::task::spawn_blocking(move || {
        GitWorktrees::discover(&project, &state_root, &identity)
    })
    .await;

    let discovered = match discovered {
        Ok(result) => result,
        Err(error) => {
            tracing::debug!(
                target: "dx::agents",
                "worktree discovery task failed: {error}"
            );

            return Arc::new(SessionWorktrees::unavailable());
        }
    };

    match discovered {
        Ok(trees) => Arc::new(SessionWorktrees::discovered(trees)),
        Err(error) => {
            tracing::debug!(
                target: "dx::agents",
                "worktree isolation is unavailable: {error}"
            );

            Arc::new(SessionWorktrees::unavailable())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use dx_core::ProviderError;
    use dx_core::event::EventEmitter;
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

    use super::{
        JournalTaskSink, SessionSpawner, SpawnerState, finish_task, spawn_task_writer,
        switch_session,
    };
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
        let tasks = Arc::new(SharedTasks::new(
            TaskGraph::new(),
            first.id().to_string(),
            Arc::new(JournalTaskSink {
                records: spawn_task_writer(),
                binding: Arc::clone(&binding),
                events: EventEmitter::channel().0,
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
            events: EventEmitter::channel().0,
        };
        let state = Arc::new(SpawnerState {
            registry,
            tasks: Arc::clone(&tasks),
            runtime,
            worktrees,
            catalog: Arc::new(std::sync::RwLock::new(Vec::new())),
            events: EventEmitter::channel().0,
            roles: std::collections::BTreeMap::new(),
            wake_on_finish: false,
            wake: std::sync::Mutex::new(None),
            task_writer: spawn_task_writer(),
        });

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

    fn updated(id: &str, state: TaskState, owner: Option<&str>) -> TaskRecord {
        TaskRecord::Updated {
            id: TaskId::new(id),
            state,
            owner: owner.map(str::to_owned),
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
            .wait_for(
                &fixture.second,
                &updated("task-1", TaskState::Pending, None),
            )
            .await;

        assert_eq!(
            fixture.journaled(&fixture.first),
            vec![
                created("task-1", "schema"),
                updated("task-1", TaskState::Pending, None),
            ]
        );
        assert_eq!(
            fixture.journaled(&fixture.second),
            vec![
                created("task-1", "parser"),
                updated("task-1", TaskState::Pending, None),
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
            json!({ "id": "task-1", "state": "in_progress", "owner": "a1" }),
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

        // The late completion report names the first session's task-1.
        finish_task(
            &fixture.tasks,
            &first_id,
            &AgentReport {
                agent: AgentId::new("a1"),
                role: "worker".to_owned(),
                status: ChildStatus::Completed,
                summary: "done".to_owned(),
                steps: 1,
                usage: dx_core::usage::Usage::default(),
                task: Some(TaskId::new("task-1")),
                worktree: None,
                elapsed_ms: 1,
            },
        );

        run(&create, &fixture.context, json!({ "title": "marker" })).await;
        fixture
            .wait_for(
                &fixture.second,
                &updated("task-2", TaskState::Pending, None),
            )
            .await;

        assert_eq!(
            fixture.journaled(&fixture.second),
            vec![
                created("task-2", "marker"),
                updated("task-2", TaskState::Pending, None),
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
                updated("task-1", TaskState::Pending, None),
                updated("task-1", TaskState::InProgress, Some("a1")),
            ]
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
            role: "worker".to_owned(),
            prompt: "look at the parser".to_owned(),
            system_prompt: None,
            task: None,
            isolation: Isolation::Shared,
            tools: None,
            profile: ChildProfile {
                route: None,
                model: "vendor/model".to_owned(),
                context_limit: 128_000,
                max_output_tokens: Some(8_192),
                supports_images: None,
                supports_reasoning: None,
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
            status: ChildStatus::Completed,
            summary: "done".to_owned(),
            steps: 1,
            usage: dx_core::usage::Usage::default(),
            task: None,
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

        let cancel = fixture
            .state
            .registry
            .register(spawn_request("a1", fixture.first.id().as_str()))
            .expect("a child fits in the registry");
        let notices = fixture.state.registry.notices_for(&AgentId::new("a1"));

        notices.push(AgentNotice {
            report: report("a1"),
        });

        fixture.state.rebind(
            Some(Arc::clone(&fixture.second)),
            &[created("task-7", "restored")],
        );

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
            cancel.is_cancelled(),
            "the child of the session left behind is stopped"
        );
        assert!(
            fixture.state.registry.is_empty(),
            "the registry starts the new session with no children"
        );
        assert!(
            notices.is_empty(),
            "a stale report cannot be delivered into the new session"
        );
        assert!(
            spawner.task_exists(&TaskId::new("task-7")),
            "the new session's graph is restored"
        );
        assert!(
            !spawner.task_exists(&TaskId::new("task-1")),
            "the graph of the session left behind is gone, not merged"
        );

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

        let spawned = fixture.records(&fixture.second, "agent_spawned");

        assert_eq!(spawned.len(), 1, "{spawned:?}");
        assert_eq!(spawned[0]["agent"], json!("a2"));
        assert_eq!(spawned[0]["role"], json!("worker"));
        assert!(
            fixture.records(&fixture.first, "agent_spawned").is_empty(),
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
            .allocate()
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

        fixture.state.rebind(Some(Arc::clone(&fixture.second)), &[]);

        let after = spawner.allocate().await.expect("the new session has room");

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
        let spawner = SessionSpawner::new(Arc::clone(&fixture.state));
        let create = TaskCreateTool::new(Arc::clone(&fixture.tasks));

        run(&create, &fixture.context, json!({ "title": "schema" })).await;

        // What `/new-session` in a run that keeps no journal does.
        fixture.state.rebind(None, &[]);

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
            !spawner.task_exists(&TaskId::new("task-1")),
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
