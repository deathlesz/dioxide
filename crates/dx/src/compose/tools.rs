//! The tool registry a session starts with.
//!
//! Registration is one ordered pipeline: the builtins and recall, then the task
//! and spawn tools when child agents are configured, with the configured
//! withholds applied after each group. Order matters twice. The spawner's child
//! runtime snapshots the registry when it is built, so a tool registered later
//! is invisible to children; and the initial system prompt is rendered from this
//! registry, so the `<tools>` section and the registry agree.

use std::sync::{Arc, Mutex, RwLock};

use dx_core::provider::Provider;
use dx_core::subagent::AgentRegistry;
use dx_core::task::TaskGraph;
use dx_core::tool::{ToolContext, ToolRegistry};
use dx_tools::ManagedProcesses;
use dx_tools::builtin_registry;
use dx_tools::recall::{RecallTool, SessionRecall};

use super::{AgentEnv, Prompts};
use crate::children::{ChildRuntime, RootView};
use crate::config::Settings;
use crate::providers::{RouteCell, RoutingProvider};
use crate::session::SessionJournal;
use crate::skills::SkillCatalog;

/// The builtin tools and the per-session state they are wired to.
pub(super) struct ToolSet {
    pub(super) registry: ToolRegistry,
    pub(super) processes: Arc<ManagedProcesses>,
    pub(super) skills: Arc<SkillCatalog>,
    pub(super) attachments: Arc<crate::attachments::SessionAttachments>,
    pub(super) current_session: Arc<Mutex<Option<String>>>,
}

/// What the builtin registry is built from.
pub(super) struct ToolInputs<'a> {
    pub(super) settings: &'a Settings,
    pub(super) skills: Option<Arc<SkillCatalog>>,
    pub(super) journal: Option<&'a Arc<SessionJournal>>,
    pub(super) recall: Option<&'a Arc<dyn SessionRecall>>,
    pub(super) agent_env: Option<&'a AgentEnv>,
}

impl ToolSet {
    /// Register the builtins and recall, then withhold what configuration disables.
    pub(super) fn new(inputs: ToolInputs<'_>) -> Self {
        let ToolInputs {
            settings,
            skills,
            journal,
            recall,
            agent_env,
        } = inputs;

        let processes = Arc::new(ManagedProcesses::new(settings.max_output_bytes));
        let skills =
            skills.unwrap_or_else(|| Arc::new(SkillCatalog::discover(&settings.skill_roots)));
        let skill_library: Arc<dyn dx_tools::skill::SkillLibrary> = skills.clone();

        // Tool-returned images land in the live session's attachment directory. The
        // entry point already resolved the state paths, so they are reused rather
        // than resolved from the environment a second time. The store reads the
        // session id at store time, so `/new` and `/resume` move it along with
        // `current_session`.
        let attachments = Arc::new(match agent_env {
            Some(env) => crate::attachments::SessionAttachments::new(env.paths.clone()),
            None => crate::attachments::SessionAttachments::unbound(),
        });

        attachments.set_session(
            journal
                .and_then(|journal| crate::session::SessionId::parse(journal.id().as_str()).ok()),
        );

        let mut registry = builtin_registry(
            Arc::clone(&processes),
            skill_library,
            Arc::clone(&attachments) as Arc<dyn dx_tools::AttachmentStore>,
        )
        .with_lazy_mcp(settings.lazy_mcp);

        // The cell exists even when recall itself is withheld: the driver keeps it
        // pointing at the live session regardless of which tools are registered.
        let current_session = Arc::new(Mutex::new(journal.map(|journal| journal.id().to_string())));

        if let Some(recall) = recall {
            registry.register(RecallTool::new(
                Arc::clone(recall),
                Arc::clone(&current_session),
            ));
        }

        super::withhold_tools(&mut registry, settings);

        Self {
            registry,
            processes,
            skills,
            attachments,
            current_session,
        }
    }
}

/// The tools and shared state that exist only when child agents are enabled.
pub(super) struct ChildTools {
    pub(super) agents: Option<Arc<crate::spawner::SpawnerState>>,
    pub(super) tasks: Option<Arc<dx_tools::task_tools::SharedTasks>>,
    pub(super) child_view: Option<Arc<RwLock<RootView>>>,
    /// Owned by the composed session so teardown can stop and join it before
    /// releasing the journal and announcing completion.
    pub(super) watchdog: Option<crate::swarm_hub::WatchdogTask>,
}

impl ChildTools {
    /// No child runtime: the tools are absent, so the session cannot spawn.
    pub(super) fn unavailable() -> Self {
        Self {
            agents: None,
            tasks: None,
            child_view: None,
            watchdog: None,
        }
    }
}

/// Everything the spawn tools and the child runtime inherit from the parent build.
pub(super) struct ChildInputs<'a> {
    pub(super) settings: &'a Settings,
    pub(super) env: &'a AgentEnv,
    pub(super) journal: Option<&'a Arc<SessionJournal>>,
    pub(super) provider: Arc<dyn Provider>,
    pub(super) routing: Arc<RoutingProvider>,
    pub(super) route_cell: RouteCell,
    pub(super) context: &'a ToolContext,
    pub(super) prompts: &'a Prompts,
    pub(super) max_output_tokens: u32,
}

impl ChildInputs<'_> {
    /// Register the task and spawn tools, then build the child factory.
    ///
    /// The task tools are registered before the child runtime snapshots the
    /// registry: `tools_for` intersects a role's tool names with that snapshot,
    /// so registering them afterwards would silently leave `task_*` out of every
    /// child's registry. Spawning creates no task; the tools only serve the
    /// model's own checklist.
    pub(super) async fn install(self, registry: &mut ToolRegistry) -> ChildTools {
        let ChildInputs {
            settings,
            env,
            journal,
            provider,
            routing,
            route_cell,
            context,
            prompts,
            max_output_tokens,
        } = self;

        let agents = AgentRegistry::new(settings.agents.limits);
        let swarm_budget = settings.swarm.budget;

        // The roster of a resumed session comes back without a loop: a member
        // runs again only when something wakes it, so no turn is replayed.
        agents.restore(env.members.clone());
        let identity = journal
            .map(|journal| journal.id().to_string())
            .unwrap_or_else(|| "run".to_owned());
        let worktrees = crate::spawner::discover_worktrees(settings, &env.paths, &identity).await;

        // A resumed session rebuilds its graph from the journal, including
        // dependencies and dangling references.
        let task_graph = TaskGraph::restore(env.tasks.iter().cloned());

        // The session this run records into. A `/resume` or `/new-session`
        // switch re-points it together with the task graph.
        let binding = Arc::new(Mutex::new(crate::children::SessionBinding {
            id: identity.clone(),
            journal: journal.cloned(),
        }));

        // Task records reach the journal through one ordered writer. Each
        // record names its journal when the change is made, so a switch
        // before the writer drains it cannot redirect it.
        let task_records = crate::spawner::spawn_task_writer();

        // One graph, shared by the spawn path and the `task_*` tools: a
        // second copy here would hide a spawned child's task from task_list.
        let tasks = Arc::new(dx_tools::task_tools::SharedTasks::new(
            task_graph,
            identity.clone(),
            Arc::new(crate::spawner::JournalTaskSink {
                records: task_records.clone(),
                binding: Arc::clone(&binding),
                events: env.events.clone(),
            }),
        ));

        registry.register(dx_tools::task_tools::TaskCreateTool::new(Arc::clone(
            &tasks,
        )));
        registry.register(dx_tools::task_tools::TaskUpdateTool::new(Arc::clone(
            &tasks,
        )));
        registry.register(dx_tools::task_tools::TaskListTool::new(Arc::clone(&tasks)));

        // One cell, shared by the runtime that wakes the parent and the state
        // the driver attaches the wake to.
        let wake = Arc::new(Mutex::new(None));

        // The swarm hub exists before the child view is snapshotted: the board
        // tools belong to the registry children inherit from, and the hub is the
        // one place a post, a spend record, and a watchdog notice are written.
        let swarm = Arc::new(crate::swarm_hub::SwarmHub::new(
            agents.clone(),
            Arc::clone(&binding),
            env.events.clone(),
            Arc::clone(&wake),
            settings.agents.wake_on_finish,
            swarm_budget,
        ));

        swarm.restore(env.swarm.clone());

        // Root usage feeds the budget from the journal that records it.
        if let Some(journal) = journal {
            journal.set_spend_tap(crate::swarm_hub::WeakSpendTap::tap(&swarm));
        }

        registry.register(dx_tools::board_tools::BoardPostTool::new(
            Arc::clone(&swarm) as Arc<dyn dx_tools::board_tools::SwarmBoard>,
        ));
        registry.register(
            dx_tools::board_tools::BoardReadTool::new(
                Arc::clone(&swarm) as Arc<dyn dx_tools::board_tools::SwarmBoard>
            )
            .with_reads(Arc::clone(&swarm) as Arc<dyn dx_tools::board_tools::BoardReads>),
        );

        // A member's way of putting finished work on the swarm's integration
        // branch. It is offered to a member with a worktree and to nobody else,
        // which the tool decides from the roster.
        registry.register(dx_tools::swarm_land::SwarmLandTool::new(Arc::new(
            crate::landing::SessionLanding::new(
                agents.clone(),
                Arc::clone(&swarm),
                Arc::clone(&worktrees),
            ),
        )));

        // Withhold before the snapshot below, so a child cannot inherit a
        // namespace the root configuration took away.
        super::withhold_tools(registry, settings);

        // One shared view: a deferred MCP install rewrites it, so a child
        // spawned later in the session inherits the settled tools and the
        // prompts rebuilt from them.
        let child_view = Arc::new(RwLock::new(RootView {
            tools: Arc::new(registry.clone()),
            system_coding: prompts.coding.clone(),
            system_plan: prompts.plan.clone(),
        }));

        let runtime = ChildRuntime {
            provider,
            routing: Some((routing, route_cell)),
            root: Arc::clone(&child_view),
            context: (*context).clone(),
            max_output_tokens,
            roles: Arc::new(settings.agents.roles.clone()),
            settings: Arc::new(settings.clone()),
            paths: env.paths.clone(),
            binding: Arc::clone(&binding),
            tasks: Some(Arc::clone(&tasks)),
            ledger: env.ledger.clone(),
            registry: agents.clone(),
            events: env.events.clone(),
            publisher: env.publisher.clone(),
            wake: Arc::clone(&wake),
            swarm: Arc::clone(&swarm),
        };

        let state = Arc::new(crate::spawner::SpawnerState {
            registry: agents,
            tasks: Arc::clone(&tasks),
            runtime,
            swarm: Arc::clone(&swarm),
            worktrees,
            catalog: Arc::new(RwLock::new(Vec::new())),
            events: env.events.clone(),
            roles: settings.agents.roles.clone(),
            wake_on_finish: settings.agents.wake_on_finish,
            wake,
            task_writer: task_records,
            spawn_gates: Default::default(),
        });

        // The registry decides who runs and when; the launcher turns that into
        // a member loop with the route the member's profile pins.
        state
            .registry
            .set_launcher(Arc::new(crate::spawner::SpawnerLauncher::new(&state)));

        let spawner = Arc::new(crate::spawner::SessionSpawner::new(Arc::clone(&state)));

        // The watchdog is code, not a model: it wakes on member transitions and
        // board posts, and does nothing while the swarm is busy. The session
        // owns its handle so teardown stops and joins it.
        let watchdog = Some(crate::swarm_hub::spawn_watchdog(&swarm));

        // Beside the task tools. These cannot precede the RootView snapshot:
        // their spawner owns the state built from it. A child never receives
        // them anyway, because `ALWAYS_EXCLUDED_CHILD_TOOLS` filters the names
        // out of the snapshot the child factory reads.
        registry.register(dx_tools::agent_tools::SpawnAgentsTool::new(
            spawner.clone() as Arc<dyn dx_tools::agent_tools::AgentSpawner>
        ));
        registry.register(
            dx_tools::agent_tools::AgentWaitTool::new(
                spawner.clone() as Arc<dyn dx_tools::agent_tools::AgentSpawner>
            )
            .with_board(Arc::clone(&swarm) as Arc<dyn dx_tools::board_tools::SwarmBoard>),
        );
        registry.register(dx_tools::agent_tools::AgentStatusTool::new(
            spawner.clone() as Arc<dyn dx_tools::agent_tools::AgentSpawner>
        ));
        registry.register(dx_tools::agent_tools::AgentSteerTool::new(
            spawner.clone() as Arc<dyn dx_tools::agent_tools::AgentSpawner>
        ));
        registry.register(dx_tools::agent_tools::AgentRemoveTool::new(
            spawner.clone() as Arc<dyn dx_tools::agent_tools::AgentSpawner>
        ));
        registry.register(dx_tools::agent_tools::AgentUpdateTool::new(
            spawner as Arc<dyn dx_tools::agent_tools::AgentSpawner>,
        ));
        super::withhold_tools(registry, settings);

        ChildTools {
            agents: Some(state),
            tasks: Some(tasks),
            child_view: Some(child_view),
            watchdog,
        }
    }
}
