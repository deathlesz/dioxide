//! Owns child agents: building them, running their turns, and reporting when a
//! turn ends.
//!
//! This is the one place that knows how to turn a [`SpawnRequest`] into a running
//! [`Agent`], because it is the only place with the provider, the tool registry,
//! the sandbox, and the session's state directory all in scope.
//!
//! Two invariants are enforced structurally:
//!
//! * A child never gains a tool its parent lacks. The registry handed to a child
//!   is filtered by the role *and* by what the parent actually has.
//! * A child inherits the `Policy` and sandbox of its parent. A role's tool list
//!   is a convenience, not a security boundary: a role with `bash` can write
//!   whatever bash can.

use std::sync::Arc;

use async_trait::async_trait;
use dx_core::agent::{Agent, AgentConfig, AgentModelProfile};
use dx_core::error::ProviderFailure;
use dx_core::event::{AgentEvent, EventEmitter, EventSink};
use dx_core::message::Conversation;
use dx_core::policy::{Mode, Policy};
use dx_core::provider::Provider;
use dx_core::subagent::{
    ALWAYS_EXCLUDED_CHILD_TOOLS, AgentId, AgentRegistry, AgentReport, ChildAgent, ChildFactory,
    ChildProfile, ChildStatus, Isolation, MemberCommand, MemberHandle, RoleProfile, SpawnError,
    SpawnRequest, ToolSelection,
};
use dx_core::tool::{ToolContext, ToolRegistry};
use tokio_util::sync::CancellationToken;

use crate::child_journal::{ChildJournal, ChildResume};
use crate::compaction::ModelCompactor;
use crate::config::Settings;
use crate::providers::Route;
use crate::runtime::stream::Publisher;
use crate::state::StatePaths;
use crate::usage::UsageLedger;

/// Everything a child needs that the root session already holds.
///
/// Cheap to clone: every field is shared, so spawning does not copy a provider
/// or a tool registry.
#[derive(Clone)]
pub struct ChildRuntime {
    pub provider: Arc<dyn Provider>,
    pub routing: Option<(
        Arc<crate::providers::RoutingProvider>,
        crate::providers::RouteCell,
    )>,
    /// The parent's tools and prompts. A child gets a filtered subset of exactly
    /// the tools in this view.
    pub root: Arc<std::sync::RwLock<RootView>>,
    /// The root's tool context: project root, sandbox, limits, question router.
    pub context: ToolContext,
    pub max_output_tokens: u32,
    pub roles: std::sync::Arc<std::collections::BTreeMap<String, RoleProfile>>,
    pub settings: std::sync::Arc<Settings>,
    pub paths: StatePaths,
    /// The session every child journal, and the root journal metadata, belongs
    /// to. Shared so a `/resume` or `/new-session` switch is visible to the
    /// spawn path without rebuilding the tools that hold this runtime.
    pub binding: Arc<std::sync::Mutex<SessionBinding>>,
    /// The session task graph. A child's task tools are pinned to the session
    /// that spawned it, so a child that outlives a switch cannot touch the
    /// graph of the session the user moved to.
    pub tasks: Option<Arc<dx_tools::task_tools::SharedTasks>>,
    pub ledger: Option<Arc<UsageLedger>>,
    /// The session's child registry, used to publish live progress.
    pub registry: AgentRegistry,
    /// Shared with the driver so a finished child can wake an idle parent.
    pub events: EventEmitter,
    /// The session's bounded publisher, when the actor owns one. Member events
    /// are scoped to its stream; legacy runs without one nest on `events`.
    pub publisher: Option<Publisher>,
    /// The driver's idle wake, shared with [`crate::spawner::SpawnerState`] so a
    /// report can start a turn on a sleeping parent.
    pub wake: Arc<std::sync::Mutex<Option<Arc<tokio::sync::Notify>>>>,
    /// The swarm runtime, so a member's journal feeds the budget and a child
    /// built for a swarm can inherit its board tools.
    pub swarm: Arc<crate::swarm_hub::SwarmHub>,
}

impl std::fmt::Debug for ChildRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChildRuntime")
            .field("roles", &self.roles.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

/// The root's tools and prompts, as the child factory sees them now.
///
/// MCP discovery settles after the session is built, so the runtime reads one
/// shared view instead of holding a copy: a child spawned later in the session
/// inherits the tools and prompts the root has now, not the ones it had at
/// startup. Children can only be spawned during a turn, and no turn starts
/// before discovery settles, so the install never tears a running child.
pub struct RootView {
    pub tools: Arc<ToolRegistry>,
    pub system_coding: String,
    pub system_plan: String,
}

/// Which session records go to.
///
/// The spawner, the child factory, and the task-record writer all share one
/// binding, so switching sessions re-points a single object instead of leaving
/// components writing into the session the user left.
#[derive(Debug)]
pub struct SessionBinding {
    pub id: String,
    pub journal: Option<Arc<crate::session::SessionJournal>>,
}

impl ChildRuntime {
    /// The id of the session this runtime currently records into.
    pub fn session_id(&self) -> String {
        self.binding
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .id
            .clone()
    }

    /// The root journal this runtime currently records into.
    pub fn journal(&self) -> Option<Arc<crate::session::SessionJournal>> {
        self.binding
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .journal
            .clone()
    }

    /// The provider a member runs on and the billing route behind it: the route
    /// its profile pins, or the parent's route as it is now.
    ///
    /// Both come from one resolution because both are the same decision. The
    /// provider is what the member's own requests go to, and the route keys the
    /// compaction threshold and the summary requests' provider, so resolving
    /// them apart could pair a member's requests with another route's
    /// summarizer. A member outlives the turn that started it, so this runs when
    /// the member is built and again for every model change.
    ///
    /// `None` is the route of a child with no routing façade, which is the case
    /// for a session built around one provider: there is no billing route to key
    /// a per-route setting on, so only the global value applies.
    fn provider_and_route(
        &self,
        route: Option<&str>,
    ) -> Result<(Arc<dyn Provider>, Option<crate::providers::Route>), String> {
        let Some((routing, cell)) = &self.routing else {
            return Ok((Arc::clone(&self.provider), None));
        };

        let resolved = match route {
            Some(id) => crate::providers::Route::from_id(id)
                .ok_or_else(|| format!("`{id}` is not a billing route"))?,
            None => *cell.lock().unwrap_or_else(|poison| poison.into_inner()),
        };

        // The snapshot freezes the route, not the client or its credential: a
        // request always follows the selection in force when it started.
        let provider: Arc<dyn Provider> = Arc::new(crate::providers::RouteSelector::new(
            Arc::clone(routing),
            Arc::new(std::sync::Mutex::new(resolved)),
        ));

        Ok((provider, Some(resolved)))
    }

    /// The percentage that may start auto-compaction earlier for one child
    /// profile, keyed by the route that profile's requests are billed to.
    fn compaction_threshold(&self, profile: &ChildProfile, route: Option<Route>) -> Option<u8> {
        self.settings
            .compaction
            .threshold_for(route.map(Route::id), &profile.model)
    }

    /// Wake the driver's idle loop, if it attached one.
    pub fn notify_idle(&self) {
        let wake = self
            .wake
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();

        if let Some(wake) = wake {
            wake.notify_one();
        }
    }
}

/// Builds children from the root session's state.
#[derive(Debug)]
pub struct SessionChildFactory {
    runtime: Arc<ChildRuntime>,
    /// The parent agent's id, so a child knows who started it.
    parent: AgentId,
}

impl SessionChildFactory {
    pub fn new(runtime: Arc<ChildRuntime>, parent: AgentId) -> Self {
        Self { runtime, parent }
    }

    /// The names a child in this role may use.
    ///
    /// The role's selection is applied to the eligible parent tools; a spawn's
    /// own selection is applied to that result, so a spawn edit starts from
    /// what the role already allows instead of from the parent's full list.
    fn tool_names_for(&self, role: &RoleProfile, selection: Option<&ToolSelection>) -> Vec<String> {
        let root = self
            .runtime
            .root
            .read()
            .unwrap_or_else(|poison| poison.into_inner());
        let eligible = root
            .tools
            .names()
            .into_iter()
            .filter(|name| !ALWAYS_EXCLUDED_CHILD_TOOLS.contains(name))
            .map(str::to_owned)
            .collect::<Vec<_>>();

        drop(root);

        let role_tools = match &role.tools {
            None => eligible.clone(),
            Some(role) => role.resolve(&eligible, &eligible),
        };

        let mut allowed = match selection {
            None => role_tools,
            Some(selection) => selection.resolve(&role_tools, &eligible),
        };
        let codemode = dx_core::codemode::NAME;
        allowed.retain(|name| name != codemode);
        if eligible.iter().any(|name| name == codemode)
            && allowed
                .iter()
                .any(|name| dx_core::codemode::target_name(name))
            && !role
                .tools
                .as_ref()
                .is_some_and(|tools| tools.removes(codemode))
            && !selection.is_some_and(|tools| tools.removes(codemode))
        {
            allowed.push(codemode.to_owned());
        }
        allowed
    }

    /// The tools a role may use, checked against what the parent has now.
    ///
    /// Only names in the parent registry can appear: a role or spawn naming a
    /// tool the parent lacks (or one the product always withholds from
    /// children) is silently narrowed to the eligible set.
    pub(crate) fn tools_for(
        &self,
        role: &RoleProfile,
        selection: Option<&ToolSelection>,
    ) -> ToolRegistry {
        let allowed = self.tool_names_for(role, selection);
        let root = self
            .runtime
            .root
            .read()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut registry = ToolRegistry::new().with_lazy_mcp(root.tools.lazy_mcp());

        for name in allowed {
            if let Some(tool) = root.tools.get(&name) {
                registry.register_arc(tool);
            }
        }

        registry
    }

    /// The system prompt for one child.
    ///
    /// It reuses the parent's mode prompt for the mode the child was spawned in
    /// — so plan-mode rules, the sandbox description, skills, and project
    /// instructions are identical — then states the child's own position: which
    /// agent it is, and that it reports and ends its turn rather than stopping
    /// for good. The mode is the request's, not the parent's live one: a member
    /// keeps the mode it was started in for every turn it runs.
    fn system_for(&self, request: &SpawnRequest, role: &RoleProfile) -> String {
        let base = {
            let root = self
                .runtime
                .root
                .read()
                .unwrap_or_else(|poison| poison.into_inner());

            match request.mode {
                Mode::Coding => root.system_coding.clone(),
                Mode::Plan => root.system_plan.clone(),
            }
        };
        let identity = format!(
            "<subagent agent=\"{}\" role=\"{}\">\nYou are a child agent started by \
             {}. Nobody sees your conversation: only your final message reaches the agent that \
             started you, and it should be a compact report of what you found or did, not a \
             transcript of your steps. You cannot ask the user questions or start another agent; if \
             something is genuinely ambiguous, state the assumption you made and continue. When \
             your task is done, report, then end your turn; you may be woken later with more work. \
             Do not start work you were not asked to do.\n</subagent>",
            request.id, request.role, self.parent,
        );
        let instructions = role.instructions.trim();

        let mut system = format!("{base}\n\n{identity}");

        if let Some(swarm) = &request.swarm {
            let name = request.name.as_deref().unwrap_or(request.id.as_str());

            system.push_str(&format!(
                "\n\n<swarm name=\"{swarm}\">\nYou are @{name} in swarm `{swarm}`, coordinated by \
                 @coordinator. Read your brief on the board with board_read. Every member reads \
                 every post, so there are no private messages: coordinate through board_post, and \
                 write @coordinator, another member, or @all in the post to wake them. A mention \
                 pays for a turn, so name only who must act — report to @coordinator, never to \
                 @all. Post when you block, need someone, or finish work the board does not \
                 already show — a landing posts itself; a post that needs nothing from you \
                 needs no reply. When you are \
                 blocked on another member, read the board first — the answer may already be \
                 there — then post the question to them and @coordinator and get on with whatever \
                 is not blocked, or end your turn: never poll or sleep in a shell loop waiting for \
                 another member. If you have a worktree of your own, land finished work with \
                 swarm_land and put anything the coordinator must know about the landing — \
                 deviations from your brief, what you verified, what it must act on — in the \
                 `report` argument: the landing and its report post themselves to the board, so \
                 do not post separately about a landing. Then end your turn — you sleep until \
                 mentioned.\n\
                 </swarm>"
            ));
        }

        if !instructions.is_empty() {
            system.push_str(&format!(
                "\n\n<role name=\"{}\">\n{instructions}\n</role>",
                request.role
            ));
        }

        if let Some(worktree) = &request.worktree {
            // Where the member works decides what it owes the integration
            // branch: a member with a checkout of its own lands its work, and a
            // member standing in the integration worktree reviews it.
            let landing = match (request.isolation, request.swarm.is_some()) {
                (Isolation::Integration, _) => {
                    " It is the swarm's integration worktree itself, so do not edit files or \
                     commit here and do not land: your job is to check what the swarm assembled \
                     and report findings to @coordinator."
                }
                (Isolation::Worktree, true) => {
                    " It was cut from the swarm's integration branch, so build on what the swarm \
                     already landed. Land finished work with swarm_land, which commits for you; \
                     do not commit by hand."
                }
                _ => " Do not commit unless you were asked to.",
            };

            system.push_str(&format!(
                "\n\n<worktree>\nYou are working in {}, a Git worktree on branch {}. The user's \
                 main working tree is elsewhere and is not affected by your edits. Your changes \
                 stay here; nothing is merged for you.{landing}\n</worktree>",
                worktree.path.display(),
                worktree.branch.as_deref().unwrap_or("(detached)"),
            ));
        }

        // The caller's own section goes last: everything above is inherited from
        // the parent, the child's position, its role, and where it works.
        if let Some(section) = request
            .system_prompt
            .as_deref()
            .map(str::trim)
            .filter(|section| !section.is_empty())
        {
            system.push_str(&format!("\n\n{section}"));
        }

        system
    }

    /// The conversation a member continues and the summary projection that
    /// belongs with it.
    ///
    /// A member's input arrives as turns, so a fresh one starts empty; a member
    /// that already has a journal continues the conversation that journal
    /// records, with every unresolved tool call marked indeterminate and none
    /// replayed.
    fn conversation_for(&self, request: &SpawnRequest) -> Result<ChildResume, SpawnError> {
        let session_dir = self.runtime.paths.session_dir(&request.session_id);

        ChildJournal::load_resume(&session_dir, request.id.as_str()).map_err(|error| {
            SpawnError::Refused {
                agent: request.id.to_string(),
                message: format!("cannot rebuild the child conversation: {error}"),
            }
        })
    }
}

#[async_trait]
impl ChildFactory for SessionChildFactory {
    async fn build(&self, request: &SpawnRequest) -> Result<ChildAgent, SpawnError> {
        let role = self
            .runtime
            .roles
            .get(&request.role)
            .cloned()
            .unwrap_or_default();
        let mut tools = self.tools_for(&role, request.tools.as_ref());

        // A swarm member always holds the board tools, whatever its role lists:
        // the board is the only way a member coordinates with the swarm, and the
        // tools themselves refuse a caller the swarm does not offer them to. A
        // member with a worktree of its own also holds `swarm_land`, which is how
        // its work reaches the integration branch.
        if request.swarm.is_some() {
            let root = self
                .runtime
                .root
                .read()
                .unwrap_or_else(|poison| poison.into_inner());

            for name in ["board_post", "board_read"] {
                if let Some(tool) = root.tools.get(name) {
                    tools.register_arc(tool);
                }
            }

            if request.worktree.is_some()
                && let Some(tool) = root.tools.get("swarm_land")
            {
                tools.register_arc(tool);
            }
        }

        if let Some(tasks) = &self.runtime.tasks {
            dx_tools::task_tools::pin_task_tools(&mut tools, tasks, &request.session_id);
        }

        // One resolution serves the member's own requests, its summarize
        // requests, and the route its threshold is keyed to, so the three can
        // never disagree about who pays.
        let (provider, route) = self
            .runtime
            .provider_and_route(request.profile.route.as_deref())
            .map_err(|message| SpawnError::Refused {
                agent: request.id.to_string(),
                message,
            })?;

        // A child keeps one prompt for every mode, so a later mode change cannot
        // swap in the root's prompt and lose its identity, role, swarm, and
        // worktree sections.
        let system = self.system_for(request, &role);
        let mut config = AgentConfig::new(request.profile.model.clone(), system);

        // The window and the budget come from the same model, so a child never
        // pairs a live window with the output budget of a model the parent left.
        config.model = AgentModelProfile {
            model: request.profile.model.clone(),
            context_limit: Some(request.profile.context_limit),
            max_output_tokens: request
                .profile
                .max_output_tokens
                .or(Some(self.runtime.max_output_tokens)),
            compaction_threshold_percent: self
                .runtime
                .compaction_threshold(&request.profile, route),
            supports_images: request.profile.supports_images,
            supports_reasoning: request.profile.supports_reasoning,
        };
        let failure_route = route.map(Route::id);

        config.agent_id = request.id.as_str().to_owned();
        config.owning_session_id = request.session_id.clone();
        // One conversation per child invocation. The parent's id alone would
        // give a provider one prompt-cache and attribution identity to every
        // child of that session, including the parent itself.
        let wire_session = wire_session_id(request);

        config.session_id = wire_session.clone();
        // Request ids must stay unique across the tree, so the agent id is part
        // of the namespace rather than just the session.
        config.request_namespace = format!(
            "{}-{}-{}",
            request.session_id,
            uuid::Uuid::new_v4(),
            request.id.as_str()
        );
        // The child's own registry decides which tools are conditional, so the
        // guidance map is built from the tools this child actually holds.
        config.conditional_guidance = Arc::new(crate::system_prompt::conditional_guidance(&tools));

        // An isolated child sees its own tree as the project root, so relative
        // paths and the shell's start directory match what it is allowed to touch.
        let mut context = self.runtime.context.clone();

        // A child has no user channel. Clearing the inherited router makes that
        // structural even if a tool registry is ever built differently.
        context.questions = None;
        context.mode = request.mode;

        if let Some(worktree) = &request.worktree {
            context.project_root = worktree.path.clone();
            context.launch_dir = worktree.path.clone();
            context.read_scope = Some(dx_core::readscope::ReadScope::new(vec![
                worktree.path.clone(),
            ]));
        }

        // A shared target directory is the difference between N parallel writers
        // paying N cold builds and N writers serializing on one warm cache.
        if let Some(target) = &self.runtime.settings.agents.shared_target_dir {
            context
                .extra_env
                .push(("CARGO_TARGET_DIR".to_owned(), target.display().to_string()));
        }

        // One journal instance per child: two would each keep their own file
        // handle and mutex over the same path, which is two writers to one file.
        let spend = request
            .swarm
            .as_ref()
            .map(|_| crate::swarm_hub::WeakSpendTap::tap(&self.runtime.swarm));
        let journal = Arc::new(
            ChildJournal::new(
                &self.runtime.paths.session_dir(&request.session_id),
                &request.session_id,
                request.id.as_str(),
                self.runtime.ledger.clone(),
            )
            .with_spend_tap(spend),
        );

        journal.materialize().map_err(|error| SpawnError::Refused {
            agent: request.id.to_string(),
            message: format!("cannot create the child journal: {error}"),
        })?;

        let as_trait: Arc<dyn dx_core::journal::AgentJournal> = journal.clone();
        let metrics_sink = self.runtime.journal().map(|journal| journal.metrics_sink());

        let resume = self.conversation_for(request)?;
        let usage = journal.usage();
        let agent = Agent::builder(
            Arc::clone(&provider),
            Arc::new(tools),
            Policy::new(request.mode),
            config,
            context,
        )
        .codemode(
            Arc::new(crate::codemode::ProcessRunner),
            self.runtime.settings.codemode_timeout,
        )
        .journal(Some(as_trait))
        .metrics_sink(metrics_sink)
        .compactor(child_compactor(&provider, &wire_session))
        // The summary the member was compacted with belongs with the
        // conversation the journal replays: without it the restored member
        // re-sends a prefix the model already had summarized, and without the
        // conversation it would summarize messages that are no longer there.
        .projection(resume.projection)
        .reasoning(
            request.profile.reasoning_effort,
            request.profile.reasoning_profile.clone(),
        )
        .build();

        Ok(ChildAgent {
            agent,
            conversation: resume.conversation,
            journal,
            usage,
            failure_route,
        })
    }
}

/// The conversation identity a member's requests carry on the wire.
///
/// One conversation per child invocation: the parent's id alone would give a
/// provider one prompt-cache and attribution identity to every child of that
/// session, including the parent itself.
fn wire_session_id(request: &SpawnRequest) -> String {
    format!("{}-{}", request.session_id, request.id.as_str())
}

/// The summarizer a member compacts with.
///
/// It uses the member's provider and wire conversation identity, so summary
/// requests are attributed to the same conversation and billing route.
fn child_compactor(provider: &Arc<dyn Provider>, wire_session: &str) -> Arc<ModelCompactor> {
    let compactor = Arc::new(ModelCompactor::new(Arc::clone(provider)));

    compactor.set_session_id(Some(wire_session.to_owned()));

    compactor
}

/// Run one member: build the child once, then answer its commands until the
/// member is removed or its registry is abandoned.
///
/// The member keeps its conversation, its journal, and its model across turns,
/// so a turn costs only what the turn does. Its reports go onto the parent's
/// notice queue one per turn, and the parent is never interrupted by one.
pub async fn run_member(
    runtime: Arc<ChildRuntime>,
    request: SpawnRequest,
    mut handle: MemberHandle,
) {
    let factory = SessionChildFactory::new(Arc::clone(&runtime), AgentId::root());
    let child_events = NestedEmitter::new(&runtime, request.id.clone());

    let mut child = match factory.build(&request).await {
        Ok(child) => child,
        Err(SpawnError::Refused { message, .. }) => {
            let report = AgentReport {
                agent: request.id.clone(),
                role: request.role.clone(),
                status: ChildStatus::Failed,
                summary: format!("could not start: {message}"),
                steps: 0,
                usage: dx_core::usage::Usage::default(),
                worktree: request.worktree.clone(),
                elapsed_ms: 0,
            };

            let events = exceptional_member_emitter(&runtime, &request.id, handle.lifetime.clone());
            finish_turn(&runtime, &request, report, ChildStatus::Failed, &events).await;

            return;
        }
    };
    let mut failure_route = child.failure_route;

    // The factory already resolved the route the member's profile pins, or the
    // parent's live route when it inherits, and built both the member's provider
    // and its summarizer from it. Selecting a provider again here would be a
    // second, independent choice: the agent could end up on one route while the
    // compactor it summarizes with stays on another.

    // The member keeps the mode it was spawned in for every later turn. Its
    // policy, tool context, sandbox, and system prompt were all built from the
    // request when the child was constructed, so nothing here reads the parent's
    // mode: a plan-mode child stays sandboxed and a coding child stays coding
    // whatever the user switches to afterwards.

    // A wake that arrives while the member works is handed to the running turn
    // at its next step boundary, exactly as root steering is. The registry needs
    // the queue the agent drains for that, and it keeps it across turns because
    // the agent does.
    runtime
        .registry
        .attach_steering(&request.id, child.agent.steering_handle());

    // The child's stream is nested under its id, so the parent card stays the
    // only root-level trace of the child.
    let usage = std::sync::Arc::clone(&child.usage);

    loop {
        let command = tokio::select! {
            // The lifetime ends when the member is removed or the registry is
            // abandoned. Either way the member is gone: nothing is reported,
            // because there is nobody left to report about it.
            _ = handle.lifetime.cancelled() => return,
            command = handle.commands.recv() => match command {
                Some(command) => command,
                None => return,
            },
        };

        match command {
            MemberCommand::Turn {
                notice,
                input,
                delivered,
                cancel,
                soft_stop,
            } => {
                let turn_root = child_events.root_emitter(cancel.clone());
                let turn_events = child_events.event_emitter(cancel.clone(), failure_route);

                // A turn that starts after the budget is spent would outspend
                // it before its first step boundary, so the member pauses here
                // without making a request. It continues when someone raises the
                // budget and wakes it.
                if runtime.swarm.is_exhausted() {
                    let report = AgentReport {
                        agent: request.id.clone(),
                        role: request.role.clone(),
                        status: ChildStatus::Paused,
                        summary: "the swarm budget is exhausted; the member paused before \
                                  starting its turn"
                            .to_owned(),
                        steps: 0,
                        usage: dx_core::usage::Usage::default(),
                        worktree: request.worktree.clone(),
                        elapsed_ms: 0,
                    };

                    finish_turn(&runtime, &request, report, ChildStatus::Paused, &turn_root).await;

                    continue;
                }

                record_state(&runtime, &request, ChildStatus::Working, &turn_root).await;

                // The turn's messages are recorded before they run, so a member
                // that is restored continues from the turn it was given rather
                // than from an assistant-first fragment. The child journal is
                // authoritative for the conversation, so a failed write warns
                // instead of stopping the turn. The board notice and the text
                // are two messages: a notice followed by steer text in one
                // message parses as neither, and draws as raw XML.
                let mut messages = Vec::with_capacity(2);

                if let Some((_, notice)) = &notice {
                    messages.push((notice.clone(), false));
                }

                if !input.trim().is_empty() {
                    messages.push((input, delivered));
                }

                for (text, delivered) in messages {
                    let delivery_id = delivered.then(dx_core::message::new_delivery_id);
                    let message = match delivered {
                        true => dx_core::message::Message::delivered_user_text_with_id(
                            text.clone(),
                            delivery_id.clone(),
                        ),
                        false => dx_core::message::Message::user_text(text.clone()),
                    };

                    if let Err(_error) = child.journal.record_message(&message).await {
                        tracing::warn!(
                            target: "dx::agents",
                            agent = %request.id,
                            "cannot journal the turn input"
                        );
                    }

                    child.conversation.push(message);

                    // The view watching this member gets the input at the
                    // point the turn receives it, not only on a later journal
                    // rebuild. The notice stays a notice and the text keeps its
                    // delivery provenance.
                    turn_events
                        .send(AgentEvent::UserMessage {
                            text,
                            source: match delivered {
                                true => dx_core::event::UserMessageSource::Delivered,
                                false => dx_core::event::UserMessageSource::Steered,
                            },
                            delivery_id,
                            images: Vec::new(),
                        })
                        .await;
                }

                // The turn now carries every post a board wake brought, so the
                // member has read them: this is the only place a member's read
                // cursor moves for a delivered notice. A notice buffered behind
                // a turn that is interrupted stays unread, and the next wake
                // carries it again.
                if let Some((upto, _)) = notice {
                    runtime.swarm.mark_member_read(&request.id, upto).await;
                }

                // The budget's stop is armed for this turn only: it ends the turn
                // at its next step boundary, after the tool it is running.
                child.agent.set_soft_stop(Some(soft_stop));

                let started = std::time::Instant::now();
                let outcome = child
                    .agent
                    .run(&mut child.conversation, &turn_events, &cancel)
                    .await;

                child.agent.set_soft_stop(None);

                // A cancelled turn on a removed member is not a report: the
                // member is gone, so its outcome is unknown and nobody is
                // waiting for it.
                if matches!(outcome, Err(dx_core::AgentError::Cancelled))
                    && handle.lifetime.is_cancelled()
                {
                    return;
                }

                // The posts the turn was handed at a step boundary are read: its
                // notice was journaled into the conversation before it reached
                // the model. The cursor moves here, when the turn is over, so a
                // notice rendered in the meantime cannot carry them twice and a
                // turn that never delivered one leaves it unread.
                let delivered_posts = child.agent.delivered_board();

                if delivered_posts > 0 {
                    runtime
                        .swarm
                        .mark_member_read(&request.id, delivered_posts)
                        .await;
                }

                // An interrupted turn still took real steps: the report must not
                // tell the parent the member did nothing.
                let steps = match &outcome {
                    Ok(turn) => turn.steps,
                    Err(_) => child.agent.steps_taken(),
                };
                // Any finished turn leaves the member sleeping: it did the work
                // it was given and can be woken again. An interrupted turn is
                // paused, and a failed one cannot continue.
                let (status, failure) = match &outcome {
                    Ok(_) => (ChildStatus::Sleeping, None),
                    // A budget stop and a cancel both leave the member paused: it
                    // did not finish the work it was given, and it continues only
                    // when someone wakes it.
                    Err(dx_core::AgentError::Cancelled | dx_core::AgentError::Stopped) => {
                        (ChildStatus::Paused, None)
                    }
                    Err(error) => (ChildStatus::Failed, Some(error.to_string())),
                };

                let report = AgentReport {
                    agent: request.id.clone(),
                    role: request.role.clone(),
                    status,
                    summary: summary_for(&child.conversation, status, failure, steps),
                    steps,
                    // What this member has spent in THIS process. A restored
                    // member starts from zero here: its earlier turns are in the
                    // child journal's usage records and in the usage ledger,
                    // which is where per-request attribution lives. A report is
                    // a summary for the parent, not an accounting record.
                    usage: usage
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .clone(),
                    worktree: request.worktree.clone(),
                    elapsed_ms: started.elapsed().as_millis(),
                };
                let failed = status == ChildStatus::Failed;

                finish_turn(&runtime, &request, report, status, &turn_root).await;

                // A failed member cannot continue: its loop ends with the
                // report it just made.
                if failed {
                    return;
                }
            }
            MemberCommand::SetProfile(profile) => {
                let root_events = child_events.root_emitter(handle.lifetime.clone());

                if let Ok(route) =
                    apply_profile(&mut child.agent, &runtime, &request, &profile, &root_events)
                        .await
                {
                    failure_route = route;
                }
            }
        }
    }
}

/// The report text for one turn: the child's final message, or why there is
/// none.
///
/// A failed member must say why. The parent cannot see the child's transcript,
/// so an empty summary would leave the failure unexplainable. An interrupted
/// turn is reported as interrupted: the last assistant text of a cancelled turn
/// is a preamble such as "Now the tests:", and quoting it alone reads as a
/// finished member that did nothing.
fn summary_for(
    conversation: &Conversation,
    status: ChildStatus,
    failure: Option<String>,
    steps: u32,
) -> String {
    let summary = conversation
        .messages()
        .iter()
        .rev()
        .find(|message| message.role == dx_core::message::Role::Assistant)
        .map(|message| message.text().trim().to_owned())
        .unwrap_or_default();

    if status == ChildStatus::Paused && failure.is_none() {
        let steps = if steps == 1 {
            "1 step".to_owned()
        } else {
            format!("{steps} steps")
        };

        return if summary.is_empty() {
            format!("interrupted mid-turn after {steps}")
        } else {
            format!("interrupted mid-turn after {steps}; last said: {summary}")
        };
    }

    // Every interrupted turn reports itself above, so what is left here is a
    // finished turn, a failed one, or neither.
    match (summary.is_empty(), failure) {
        (false, _) => summary,
        (true, Some(error)) => format!("the agent failed: {error}"),
        (true, None) => String::new(),
    }
}

/// Emit, journal, and hand on one finished turn, in the order every other
/// completion path uses.
///
/// The member loop calls this after every turn, and the launcher calls it for a
/// member whose task panicked, so a crashed member still publishes its report,
/// journals it, and releases its slot exactly like one that failed normally.
pub(crate) async fn finish_turn(
    runtime: &ChildRuntime,
    request: &SpawnRequest,
    report: AgentReport,
    status: ChildStatus,
    events: &EventEmitter,
) {
    tracing::info!(session = %request.session_id, agent = %request.id, ?status, steps = report.steps, elapsed_ms = report.elapsed_ms, "subagent turn finished");
    events
        .send(AgentEvent::AgentFinished {
            agent: report.agent.to_string(),
            role: report.role.clone(),
            status: report.status,
            summary: report.summary.clone(),
            steps: report.steps,
            worktree: report
                .worktree
                .as_ref()
                .map(|tree| tree.path.display().to_string()),
            branch: report
                .worktree
                .as_ref()
                .and_then(|tree| tree.branch.clone()),
            elapsed_ms: u64::try_from(report.elapsed_ms).unwrap_or(u64::MAX),
        })
        .await;

    // A member abandoned by a session switch must not write into the session
    // the user moved to, mark its task graph, or wake it. The order is the
    // existing one: record the turn in the journal it belongs to, then stop.
    if request.session_id != runtime.session_id() {
        return;
    }

    if let Some(journal) = runtime.journal()
        && let Err(_error) = journal
            .append(crate::session::JournalRecord::AgentFinished {
                agent: report.agent.to_string(),
                status: report.status.as_str().to_owned(),
                steps: report.steps,
                elapsed_ms: u64::try_from(report.elapsed_ms).unwrap_or(u64::MAX),
                worktree: report
                    .worktree
                    .as_ref()
                    .map(|tree| tree.path.display().to_string()),
                summary: report.summary.clone(),
            })
            .await
    {
        tracing::warn!(
            target: "dx::agents",
            agent = %report.agent,
            "cannot journal the end of the turn"
        );
    }

    // The member's state is its own record: a resume reads the last one to
    // decide whether the member was interrupted.
    record_state(runtime, request, status, events).await;

    runtime.registry.end_turn(report, &AgentId::root());
    runtime.notify_idle();
}

/// Record and announce one state change of a member.
async fn record_state(
    runtime: &ChildRuntime,
    request: &SpawnRequest,
    status: ChildStatus,
    events: &EventEmitter,
) {
    if request.session_id != runtime.session_id() {
        return;
    }

    if let Some(journal) = runtime.journal()
        && let Err(_error) = journal
            .append(crate::session::JournalRecord::MemberState {
                agent: request.id.to_string(),
                status,
            })
            .await
    {
        tracing::warn!(
            target: "dx::agents",
            agent = %request.id,
            "cannot journal the member state"
        );
    }

    events
        .send(AgentEvent::MemberState {
            agent: request.id.to_string(),
            name: request.name.clone(),
            status,
            queued: false,
        })
        .await;
}

/// Apply a model change to a member that is not mid-turn.
///
/// The registry only sends this to a member that is sleeping or paused, so the
/// profile applies to the next turn rather than changing the model a request in
/// flight already named. The roster record and the announcement were made when
/// the change was requested, so a restored member without a loop has them too.
async fn apply_profile(
    agent: &mut Agent,
    runtime: &ChildRuntime,
    request: &SpawnRequest,
    profile: &ChildProfile,
    events: &EventEmitter,
) -> Result<Option<&'static str>, ()> {
    let (provider, route) = match runtime.provider_and_route(profile.route.as_deref()) {
        Ok(resolved) => resolved,
        Err(error) => {
            events
                .send(AgentEvent::Warning {
                    message: format!("cannot change the model of {}: {error}", request.id),
                })
                .await;

            return Err(());
        }
    };

    agent.set_provider(Arc::clone(&provider));

    let max_output_tokens = profile
        .max_output_tokens
        .unwrap_or(runtime.max_output_tokens);

    // The percentage follows the profile that replaces the old one, so a model
    // with no entry of its own returns to the global value, and the new route's
    // entry counts only for a model the profiles name the same way.
    agent.set_model_profile(AgentModelProfile {
        model: profile.model.clone(),
        context_limit: Some(profile.context_limit),
        max_output_tokens: Some(max_output_tokens),
        compaction_threshold_percent: runtime.compaction_threshold(profile, route),
        supports_images: profile.supports_images,
        supports_reasoning: profile.supports_reasoning,
    });
    agent.set_reasoning_effort(profile.reasoning_effort);

    let clamp = agent.set_reasoning_profile(profile.reasoning_profile.clone());
    // Summaries are billed like the requests they summarize for, so the
    // summarizer moves with the provider rather than keeping the route the
    // member left.
    agent.set_compactor(child_compactor(&provider, &wire_session_id(request)));

    if let Some(message) = clamp {
        events.send(AgentEvent::Warning { message }).await;
    }

    Ok(route.map(Route::id))
}

/// Wraps a child's events so they arrive attributed to it.
struct NestedEmitter {
    /// The legacy session emitter used when no bounded publisher is attached.
    inner: EventEmitter,
    /// The root session publisher over the bounded stream, when attached.
    session_publisher: Option<Publisher>,
    /// The member-scoped publisher over the session stream, when attached.
    member_publisher: Option<Publisher>,
    agent: AgentId,
    registry: AgentRegistry,
    /// Steps seen so far, published to the registry as the child works.
    steps: std::sync::Arc<std::sync::atomic::AtomicU32>,
}

/// A member-scoped emitter for top-level member events such as state changes
/// and completion, for callers outside [`run_member`].
pub(crate) fn member_root_emitter(
    runtime: &ChildRuntime,
    agent: &AgentId,
    cancel: CancellationToken,
) -> EventEmitter {
    NestedEmitter::new(runtime, agent.clone()).root_emitter(cancel)
}

/// The emitter for exceptional member settlement (startup refusal or panic
/// recovery), scoped to the active turn when one exists so pausing the member
/// releases a settlement blocked on stream capacity.
pub(crate) fn exceptional_member_emitter(
    runtime: &ChildRuntime,
    agent: &AgentId,
    lifetime: CancellationToken,
) -> EventEmitter {
    let cancel = runtime.registry.turn_cancel(agent).unwrap_or(lifetime);

    member_root_emitter(runtime, agent, cancel)
}

impl NestedEmitter {
    fn new(runtime: &ChildRuntime, agent: AgentId) -> Self {
        let session_publisher = runtime.publisher.clone();
        let member_publisher = session_publisher
            .as_ref()
            .map(|publisher| publisher.member_for(agent.as_str()));

        Self {
            inner: runtime.events.clone(),
            session_publisher,
            member_publisher,
            agent,
            registry: runtime.registry.clone(),
            steps: std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0)),
        }
    }

    /// The emitter for top-level member state and completion events in one
    /// cancellation scope.
    fn root_emitter(&self, cancel: CancellationToken) -> EventEmitter {
        match &self.member_publisher {
            Some(publisher) => EventEmitter::from_sink(Arc::new(publisher.clone()), cancel),
            None => self.inner.scoped(cancel),
        }
    }

    /// Build the member's nested emitter for one turn.
    ///
    /// Nesting happens inside the sink itself, so no intermediate unbounded
    /// channel or forwarding task sits in front of the bounded stream. The
    /// member-scoped publisher supplies the member origin; the resolved route
    /// pairs classified provider failures with their error event. Session-wide
    /// notifications bypass nesting through the root session sink.
    fn event_emitter(
        &self,
        cancel: CancellationToken,
        failure_route: Option<&'static str>,
    ) -> EventEmitter {
        let (inner, session): (Arc<dyn EventSink>, Arc<dyn EventSink>) =
            match (&self.member_publisher, &self.session_publisher) {
                (Some(member), Some(session)) => {
                    (Arc::new(member.clone()), Arc::new(session.clone()))
                }
                _ => {
                    let sink = self.inner.sink();

                    (Arc::clone(&sink), sink)
                }
            };
        let sink = Arc::new(NestedSink {
            inner,
            session,
            agent: self.agent.clone(),
            registry: self.registry.clone(),
            steps: std::sync::Arc::clone(&self.steps),
        });
        let emitter = EventEmitter::from_sink(sink, cancel);

        match failure_route {
            Some(route) => emitter.with_failure_route(route),
            None => emitter,
        }
    }
}

/// Sink adapter that attributes a member's events and counts its steps.
struct NestedSink {
    inner: Arc<dyn EventSink>,
    /// The session sink for session-wide notifications that must not nest.
    session: Arc<dyn EventSink>,
    agent: AgentId,
    registry: AgentRegistry,
    steps: std::sync::Arc<std::sync::atomic::AtomicU32>,
}

#[async_trait]
impl EventSink for NestedSink {
    async fn publish(
        &self,
        event: AgentEvent,
        failure: Option<(&'static str, ProviderFailure)>,
        cancel: &CancellationToken,
    ) -> bool {
        // Each `ModelStarted` is one more step the child has taken, so
        // `agent_status` shows real progress instead of a flat zero.
        if matches!(&event, AgentEvent::ModelStarted { .. }) {
            let count = self
                .steps
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1;

            self.registry.set_steps(&self.agent, count);
        }

        self.inner
            .publish(
                AgentEvent::AgentEvent {
                    agent: self.agent.to_string(),
                    event: Box::new(event),
                },
                failure,
                cancel,
            )
            .await
    }

    async fn publish_notification(&self, event: AgentEvent, cancel: &CancellationToken) -> bool {
        self.session.publish(event, None, cancel).await
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use dx_core::AgentLimits;
    use dx_core::event::EventEmitter;
    use dx_core::policy::{Decision, Mode};
    use dx_core::provider::{
        ModelInfo, Provider, ProviderRequest, ProviderStream, ReasoningEffort, ReasoningProfile,
    };
    use dx_core::subagent::{
        AgentId, ChildProfile, Isolation, RoleProfile, SpawnRequest, ToolSelection, Worktree,
    };
    use dx_core::tool::{
        Tool, ToolCall, ToolContext, ToolEffect, ToolError, ToolOutput, ToolRegistry, ToolSpec,
    };

    use dx_core::subagent::ChildFactory;

    use super::{ChildRuntime, Route, SessionChildFactory};

    /// A provider that never streams: these tests build agents, they do not run
    /// them.
    struct NoProvider;

    #[async_trait]
    impl Provider for NoProvider {
        async fn list_models(&self) -> Result<Vec<ModelInfo>, dx_core::ProviderError> {
            Ok(Vec::new())
        }

        fn stream(&self, _request: ProviderRequest) -> ProviderStream {
            Box::pin(futures_util::stream::empty())
        }
    }

    #[derive(Debug)]
    pub(crate) struct Named {
        name: &'static str,
        effect: ToolEffect,
    }

    #[async_trait]
    impl Tool for Named {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.to_owned(),
                description: "test tool".to_owned(),
                parameters: serde_json::json!({ "type": "object" }),
            }
        }

        fn effect(&self) -> ToolEffect {
            self.effect
        }

        async fn execute(
            &self,
            _call: &ToolCall,
            _ctx: &ToolContext,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text("ok"))
        }
    }

    pub(crate) fn registry(names: &[&'static str]) -> ToolRegistry {
        let tools = names
            .iter()
            .map(|name| (*name, ToolEffect::ReadOnly))
            .collect::<Vec<_>>();

        registry_with(&tools)
    }

    pub(crate) fn registry_with(tools: &[(&'static str, ToolEffect)]) -> ToolRegistry {
        let mut registry = ToolRegistry::new();

        for (name, effect) in tools {
            registry.register(Named {
                name,
                effect: *effect,
            });
        }

        registry
    }

    fn runtime(tools: ToolRegistry) -> Arc<ChildRuntime> {
        runtime_at(std::path::Path::new("/state/dx"), tools)
    }

    pub(crate) fn runtime_at(state: &std::path::Path, tools: ToolRegistry) -> Arc<ChildRuntime> {
        let settings = crate::config::Settings {
            agents: crate::config::AgentSettings {
                limits: AgentLimits::default(),
                ..crate::config::AgentSettings::default()
            },
            ..test_settings()
        };

        build_runtime(state, tools, settings, None)
    }

    /// A runtime whose children resolve providers through the routing façade, so
    /// a child without a route pin follows the parent's live route.
    fn routed_runtime(
        state: &std::path::Path,
        tools: ToolRegistry,
        settings: crate::config::Settings,
        route: crate::providers::Route,
    ) -> Arc<ChildRuntime> {
        let routing = Arc::new(
            crate::providers::RoutingProvider::new(&settings).expect("the fixture credentials"),
        );
        let cell = Arc::new(std::sync::Mutex::new(route));

        build_runtime(state, tools, settings, Some((routing, cell)))
    }

    pub(crate) fn build_runtime(
        state: &std::path::Path,
        tools: ToolRegistry,
        settings: crate::config::Settings,
        routing: Option<(
            Arc<crate::providers::RoutingProvider>,
            crate::providers::RouteCell,
        )>,
    ) -> Arc<ChildRuntime> {
        let binding = Arc::new(std::sync::Mutex::new(super::SessionBinding {
            id: "session-1".to_owned(),
            journal: None,
        }));
        let registry = dx_core::AgentRegistry::new(dx_core::AgentLimits::default());
        let (events, _) = EventEmitter::channel();
        let wake = Arc::new(std::sync::Mutex::new(None));
        let swarm = Arc::new(crate::swarm_hub::SwarmHub::new(
            registry.clone(),
            Arc::clone(&binding),
            events.clone(),
            Arc::clone(&wake),
            false,
            crate::config::SwarmSettings::default().budget,
        ));

        Arc::new(ChildRuntime {
            provider: Arc::new(NoProvider),
            routing,
            root: Arc::new(std::sync::RwLock::new(super::RootView {
                tools: Arc::new(tools),
                system_coding: "coding rules".to_owned(),
                system_plan: "plan rules".to_owned(),
            })),
            context: ToolContext::new("/work".into(), "/work".into()),
            max_output_tokens: 8_192,
            roles: Arc::new(std::collections::BTreeMap::new()),
            settings: Arc::new(settings),
            paths: crate::state::StatePaths {
                root: state.to_path_buf(),
                sessions: state.join("sessions"),
                usage: state.join("usage"),
            },
            binding,
            tasks: None,
            ledger: None,
            registry,
            events,
            publisher: None,
            wake,
            swarm,
        })
    }

    pub(crate) fn test_settings() -> crate::config::Settings {
        crate::config::Settings {
            agents: crate::config::AgentSettings::default(),
            swarm: crate::config::SwarmSettings::default(),
            warming: crate::config::WarmingSettings::default(),
            compaction: crate::config::CompactionSettings::default(),
            root: crate::root::RootInfo {
                path: "/work".into(),
                source: crate::root::RootSource::Git,
            },
            launch_dir: "/work".into(),
            model: Some("vendor/model".to_owned()),
            base_url: "http://127.0.0.1".to_owned(),
            proxy: dx_http::ProxyPolicy::default(),
            openrouter_api_key: Some("key".to_owned()),
            opencode_go_api_key: None,
            chatgpt_auth_path: None,
            chatgpt_usage_token: None,
            chatgpt_account_id: None,
            catalog_cache_root: None,
            mode: Mode::Coding,
            reasoning_effort: ReasoningEffort::Default,
            reasoning_models: std::collections::BTreeMap::new(),
            max_steps: None,
            max_output_tokens: None,
            context_limit: None,
            context_limit_fallback: 128_000,
            max_image_encoded_bytes: 1024,
            mouse: true,
            show_reasoning: false,
            notifications: true,
            notify_command: Vec::new(),
            notify_on_exit: true,
            catalog_timeout: std::time::Duration::from_secs(1),
            system_prompt_extra: String::new(),
            default_timeout: std::time::Duration::from_secs(1),
            max_output_bytes: 1024,
            deny_env: Vec::new(),
            tool_disabled: std::collections::BTreeSet::new(),
            lazy_mcp: true,
            codemode_timeout: std::time::Duration::from_secs(300),
            skill_roots: Vec::new(),
            mcp_servers: Vec::new(),
            mcp_startup_timeout: dx_mcp::DEFAULT_STARTUP_TIMEOUT,
            config_sources: Vec::new(),
            warnings: Vec::new(),
        }
    }

    fn profile() -> ChildProfile {
        ChildProfile {
            route: None,
            model: "vendor/model".to_owned(),
            context_limit: 128_000,
            max_output_tokens: Some(8_192),
            supports_images: None,
            supports_reasoning: None,
            reasoning_effort: ReasoningEffort::Default,
            reasoning_profile: ReasoningProfile::unknown(),
        }
    }

    pub(crate) fn request(isolation: Isolation, worktree: Option<Worktree>) -> SpawnRequest {
        SpawnRequest {
            id: AgentId::new("a1"),
            role: "general".to_owned(),
            prompt: "look at the parser".to_owned(),
            system_prompt: None,
            isolation,
            tools: None,
            profile: profile(),
            mode: Mode::Coding,
            session_id: "session-1".to_owned(),
            worktree,
            name: None,
            group: None,
            swarm: None,
            brief: None,
        }
    }

    /// A tool with a fixed name and effect, for a registry a test builds itself.
    pub(crate) fn named(name: &'static str, effect: ToolEffect) -> Named {
        Named { name, effect }
    }

    fn worktree() -> Worktree {
        Worktree {
            path: "/state/worktrees/a1".into(),
            branch: Some("dx/s1/a1".to_owned()),
            base_commit: Some("abc123".to_owned()),
            ignored_paths: Vec::new(),
        }
    }

    fn factory(runtime: Arc<ChildRuntime>) -> SessionChildFactory {
        SessionChildFactory::new(runtime, AgentId::root())
    }

    fn selection(entries: &[&str]) -> Option<ToolSelection> {
        let entries = entries
            .iter()
            .map(|entry| (*entry).to_owned())
            .collect::<Vec<_>>();

        Some(ToolSelection::parse(&entries).expect("a well-formed tools list"))
    }

    #[test]
    fn a_child_gets_only_the_tools_both_the_role_and_the_parent_allow() {
        let runtime = runtime(registry(&["read_file", "write_file", "bash"]));
        let factory = factory(Arc::clone(&runtime));
        let role = RoleProfile {
            tools: selection(&["read_file", "web_search"]),
            ..RoleProfile::default()
        };

        let tools = factory.tools_for(&role, None);

        assert_eq!(tools.names(), vec!["read_file"]);
        assert!(
            tools.get("web_search").is_none(),
            "a role cannot name a tool the parent lacks"
        );
    }

    #[test]
    fn child_registry_inherits_parent_mcp_discovery_option() {
        let mut selected = Vec::new();

        for lazy in [false, true] {
            let factory = factory(runtime(
                registry(&["read_file", "write_file", "bash"]).with_lazy_mcp(lazy),
            ));
            let role = RoleProfile {
                tools: selection(&["read_file", "web_search"]),
                ..RoleProfile::default()
            };

            let tools = factory.tools_for(&role, None);

            assert_eq!(
                tools.lazy_mcp(),
                lazy,
                "the child inherits the root setting"
            );
            selected.push(
                tools
                    .names()
                    .into_iter()
                    .map(str::to_owned)
                    .collect::<Vec<_>>(),
            );
        }

        assert_eq!(
            selected,
            [vec!["read_file".to_owned()], vec!["read_file".to_owned()]],
            "the option changes discovery, not the tools a child may use"
        );
    }

    #[test]
    fn codemode_follows_the_children_target_ceiling_and_respects_explicit_removals() {
        let factory = factory(runtime(registry(&[
            "read_file",
            "write_file",
            "bash",
            "process_wait",
            "codemode",
        ])));
        for (role_tools, spawn_tools, want) in [
            (
                selection(&["read_file"]),
                None,
                vec!["codemode", "read_file"],
            ),
            (
                None,
                selection(&["read_file"]),
                vec!["codemode", "read_file"],
            ),
            (None, selection(&[]), vec![]),
            // `bash` became a script target, so a shell-only child keeps codemode.
            (
                None,
                selection(&["bash", "codemode"]),
                vec!["bash", "codemode"],
            ),
            // A blocking wait is not a target: it alone does not earn codemode.
            (None, selection(&["process_wait"]), vec!["process_wait"]),
            (
                selection(&["-codemode"]),
                selection(&["read_file", "codemode"]),
                vec!["read_file"],
            ),
            (
                selection(&["read_file"]),
                selection(&["-codemode"]),
                vec!["read_file"],
            ),
        ] {
            let role = RoleProfile {
                tools: role_tools,
                ..RoleProfile::default()
            };
            assert_eq!(factory.tools_for(&role, spawn_tools.as_ref()).names(), want);
        }
    }

    #[test]
    fn a_role_without_a_tool_list_gets_every_eligible_parent_tool() {
        let runtime = runtime(registry(&["read_file", "bash", "spawn_agents"]));
        let factory = factory(runtime);

        let tools = factory.tools_for(&RoleProfile::default(), None);

        assert_eq!(tools.names(), vec!["bash", "read_file"]);
    }

    #[test]
    fn an_empty_role_tools_list_gives_a_child_no_tools() {
        let runtime = runtime(registry(&["read_file", "bash"]));
        let factory = factory(runtime);
        let role = RoleProfile {
            tools: selection(&[]),
            ..RoleProfile::default()
        };

        assert!(factory.tools_for(&role, None).names().is_empty());
    }

    #[test]
    fn a_signed_role_tools_list_edits_the_eligible_parent_tools() {
        let runtime = runtime(registry(&["bash", "read_file", "write_file"]));
        let factory = factory(runtime);
        let role = RoleProfile {
            tools: selection(&["-bash", "+write_file"]),
            ..RoleProfile::default()
        };

        assert_eq!(
            factory.tools_for(&role, None).names(),
            vec!["read_file", "write_file"]
        );
    }

    #[test]
    fn a_spawn_tools_list_is_resolved_against_the_roles_effective_tools() {
        let runtime = runtime(registry(&["bash", "read_file", "write_file"]));
        let factory = factory(runtime);
        let role = RoleProfile {
            tools: selection(&["read_file", "bash"]),
            ..RoleProfile::default()
        };
        // (the spawn's own list, the child's tools)
        let cases = [
            (None, vec!["bash", "read_file"]),
            (selection(&[]), Vec::new()),
            (selection(&["write_file"]), vec!["write_file"]),
            (
                selection(&["+write_file"]),
                vec!["bash", "read_file", "write_file"],
            ),
            (selection(&["-bash"]), vec!["read_file"]),
        ];

        for (spawn, want) in cases {
            assert_eq!(
                factory.tools_for(&role, spawn.as_ref()).names(),
                want,
                "{spawn:?}"
            );
        }
    }

    #[test]
    fn a_spawn_cannot_add_a_tool_the_parent_lacks_or_the_product_excludes() {
        let runtime = runtime(registry(&["bash", "spawn_agents", "ask_user_question"]));
        let factory = factory(runtime);

        let tools = factory.tools_for(
            &RoleProfile::default(),
            selection(&["+spawn_agents", "+ask_user_question", "+web_search"]).as_ref(),
        );

        assert_eq!(tools.names(), vec!["bash"]);
    }

    #[test]
    fn a_late_install_reaches_the_tools_and_prompts_a_child_inherits() {
        let runtime = runtime(registry(&["read_file"]));
        let factory = factory(Arc::clone(&runtime));
        let role = RoleProfile::default();

        assert_eq!(factory.tools_for(&role, None).names(), vec!["read_file"]);

        // MCP discovery settles after the runtime was built. The install
        // rewrites the one shared view, so a child spawned now inherits the
        // wider registry and the prompt rebuilt from it.
        {
            let mut view = runtime.root.write().expect("root view");

            view.tools = Arc::new(registry(&["read_file", "mcp__fake__echo"]));
            view.system_coding = "coding with mcp".to_owned();
            view.system_plan = "plan with mcp".to_owned();
        }

        assert_eq!(
            factory.tools_for(&role, None).names(),
            vec!["mcp__fake__echo", "read_file"]
        );

        let system = factory.system_for(&request(Isolation::Shared, None), &role);

        assert!(system.starts_with("coding with mcp"), "{system}");
    }

    #[test]
    fn a_child_never_gets_delegation_or_user_interaction_tools() {
        let runtime = runtime(registry(&[
            "read_file",
            "spawn_agents",
            "agent_wait",
            "agent_status",
            "ask_user_question",
            "present_plan",
            "task_list",
        ]));
        let factory = factory(runtime);
        let role = RoleProfile {
            tools: selection(&["spawn_agents", "agent_wait", "task_list"]),
            ..RoleProfile::default()
        };

        let tools = factory.tools_for(&role, None);

        assert_eq!(tools.names(), vec!["task_list"]);
    }

    #[test]
    fn a_child_prompt_states_its_identity_and_the_stop_rule() {
        let runtime = runtime(registry(&["read_file"]));
        let factory = factory(runtime);

        let system = factory.system_for(&request(Isolation::Shared, None), &RoleProfile::default());

        assert!(system.starts_with("coding rules"), "{system}");
        assert!(system.contains("<subagent agent=\"a1\" role=\"general\">"));
        assert!(system.contains("started by root"));
        assert!(system.contains("only your final message reaches the agent"));
        assert!(system.contains("You cannot ask the user questions"));
        assert!(
            system.contains(
                "When your task is done, report, then end your turn; you may be woken later with \
                 more work."
            ),
            "{system}"
        );
        assert!(system.contains("</subagent>"));
    }

    #[test]
    fn a_plan_mode_child_receives_the_plan_prompt() {
        let runtime = runtime(registry(&["read_file"]));
        let factory = factory(runtime);
        let mut request = request(Isolation::Shared, None);
        request.mode = Mode::Plan;

        let system = factory.system_for(&request, &RoleProfile::default());

        assert!(system.starts_with("plan rules"), "{system}");
        assert!(!system.contains("coding rules"));
    }

    #[test]
    fn a_role_adds_its_instructions_as_a_named_section() {
        let runtime = runtime(registry(&["read_file"]));
        let factory = factory(runtime);
        let role = RoleProfile {
            instructions: "Only read. Never edit.".to_owned(),
            ..RoleProfile::default()
        };

        let system = factory.system_for(&request(Isolation::Shared, None), &role);

        assert!(system.contains("<role name=\"general\">"));
        assert!(system.contains("Only read. Never edit."));
        assert!(system.contains("</role>"));
    }

    #[test]
    fn a_role_without_instructions_adds_no_section() {
        let runtime = runtime(registry(&["read_file"]));
        let factory = factory(runtime);

        let system = factory.system_for(&request(Isolation::Shared, None), &RoleProfile::default());

        assert!(!system.contains("<role name="));
    }

    #[test]
    fn an_isolated_child_is_told_where_its_worktree_is() {
        let runtime = runtime(registry(&["read_file"]));
        let factory = factory(runtime);

        let system = factory.system_for(
            &request(Isolation::Worktree, Some(worktree())),
            &RoleProfile::default(),
        );

        assert!(system.contains("<worktree>"));
        assert!(system.contains("/state/worktrees/a1"));
        assert!(system.contains("branch dx/s1/a1"));
        assert!(system.contains("not affected by your edits"));
        assert!(system.contains("Do not commit unless you were asked"));
        assert!(
            !system.contains("do not edit files or commit here"),
            "a plain worktree member lands its own work"
        );
    }

    /// A member that runs inside the integration worktree is told what that
    /// means: it checks the assembled branch, and it lands nothing.
    #[test]
    fn an_integration_member_is_told_to_check_and_not_to_land() {
        let runtime = runtime(registry(&["read_file"]));
        let factory = factory(runtime);
        let mut request = request(
            Isolation::Integration,
            Some(Worktree {
                path: "/state/worktrees/s1/swarm-audit".into(),
                branch: Some("dx/s1/swarm-audit".to_owned()),
                base_commit: Some("abc123".to_owned()),
                ignored_paths: Vec::new(),
            }),
        );

        request.swarm = Some("audit".to_owned());
        request.name = Some("checker".to_owned());

        let system = factory.system_for(&request, &RoleProfile::default());

        assert!(
            system.contains("is the swarm's integration worktree itself"),
            "{system}"
        );
        assert!(system.contains("do not land"), "{system}");
        assert!(
            system.contains("report findings to @coordinator"),
            "{system}"
        );
        assert!(
            !system.contains("Land finished work with swarm_land"),
            "an integration member has nothing of its own to land: {system}"
        );
    }

    /// Where a section starts, so ordering can be asserted instead of guessed.
    fn position(system: &str, section: &str) -> usize {
        system
            .find(section)
            .unwrap_or_else(|| panic!("the system prompt has no {section:?}: {system}"))
    }

    #[test]
    fn a_caller_system_section_is_appended_after_every_inherited_one() {
        let runtime = runtime(registry(&["read_file"]));
        let factory = factory(runtime);
        let role = RoleProfile {
            instructions: "Only read.".to_owned(),
            ..RoleProfile::default()
        };
        let mut request = request(Isolation::Worktree, Some(worktree()));

        request.system_prompt = Some("Report in one line.".to_owned());

        let system = factory.system_for(&request, &role);
        let order = [
            "coding rules",
            "<subagent",
            "<role name=\"general\">",
            "<worktree>",
            "Report in one line.",
        ];

        for pair in order.windows(2) {
            assert!(
                position(&system, pair[0]) < position(&system, pair[1]),
                "{} comes before {}: {system}",
                pair[0],
                pair[1]
            );
        }

        assert!(
            system.trim_end().ends_with("Report in one line."),
            "the caller's section is the last part: {system}"
        );
    }

    #[test]
    fn a_blank_system_section_leaves_the_system_prompt_unchanged() {
        let runtime = runtime(registry(&["read_file"]));
        let factory = factory(runtime);
        let role = RoleProfile::default();
        let inherited = factory.system_for(&request(Isolation::Shared, None), &role);
        let mut blank = request(Isolation::Shared, None);

        blank.system_prompt = Some("  \n\t ".to_owned());

        assert_eq!(factory.system_for(&blank, &role), inherited);
    }

    #[test]
    fn a_shared_child_gets_no_worktree_section() {
        let runtime = runtime(registry(&["read_file"]));
        let factory = factory(runtime);

        let system = factory.system_for(&request(Isolation::Shared, None), &RoleProfile::default());

        assert!(!system.contains("<worktree>"));
    }

    #[tokio::test]
    async fn two_children_of_one_parent_get_distinct_conversation_ids() {
        let dir = tempfile::tempdir().expect("state dir");
        let factory = factory(runtime_at(dir.path(), registry(&["read_file"])));
        let first = request(Isolation::Shared, None);
        let mut second = request(Isolation::Shared, None);

        second.id = AgentId::new("a2");

        let first = factory.build(&first).await.expect("first child");
        let second = factory.build(&second).await.expect("second child");

        // Providers that key prompt caching on the conversation identity must
        // see one value per child, not one value for the whole parent.
        assert_eq!(first.agent.config().session_id, "session-1-a1");
        assert_eq!(second.agent.config().session_id, "session-1-a2");
        assert_ne!(
            first.agent.config().session_id,
            second.agent.config().session_id
        );
    }

    /// Security tier: a child runs under the mode it was spawned in, for every
    /// turn, whatever the parent is in later. Nothing on the child's turn path
    /// reads the parent's mode, so a plan-mode child keeps the planning policy,
    /// the planning tool context the shell reads for its sandbox, and the plan
    /// prompt.
    #[tokio::test]
    async fn a_child_keeps_the_mode_it_was_spawned_in() {
        let dir = tempfile::tempdir().expect("state dir");
        let runtime = runtime_at(dir.path(), registry(&["read_file", "write_file"]));
        let factory = factory(runtime);

        for mode in [Mode::Coding, Mode::Plan] {
            let mut request = request(Isolation::Shared, None);

            request.mode = mode;

            let child = factory.build(&request).await.expect("built");

            assert_eq!(child.agent.policy().mode(), mode);
            assert_eq!(
                child.agent.tool_context().mode,
                mode,
                "the sandbox the shell reads follows the child's own mode"
            );
            assert_eq!(
                child.agent.system_prompt(),
                factory
                    .system_for(&request, &RoleProfile::default())
                    .as_str()
            );
        }
    }

    /// A child config carries no root prompt pair, so a mode switch on a child
    /// cannot replace its identity, role, swarm, and worktree sections with the
    /// root's prompt.
    #[tokio::test]
    async fn a_mode_switch_on_a_child_cannot_swap_in_the_root_prompt() {
        let dir = tempfile::tempdir().expect("state dir");
        let runtime = runtime_at(dir.path(), registry(&["read_file"]));
        let factory = factory(runtime);
        let mut request = request(Isolation::Shared, None);

        request.mode = Mode::Plan;

        let mut child = factory.build(&request).await.expect("built");
        let own = child.agent.system_prompt().to_owned();

        assert!(own.starts_with("plan rules"), "{own}");
        assert!(own.contains("<subagent"), "{own}");

        child.agent.set_mode(Mode::Coding);
        assert_eq!(child.agent.system_prompt(), own.as_str());

        child.agent.set_mode(Mode::Plan);
        assert_eq!(child.agent.system_prompt(), own.as_str());
    }

    #[tokio::test]
    async fn a_childs_offered_tools_and_plan_policy_come_from_the_resolved_selection() {
        let dir = tempfile::tempdir().expect("state dir");
        let runtime = runtime_at(
            dir.path(),
            registry_with(&[
                ("read_file", ToolEffect::ReadOnly),
                ("write_file", ToolEffect::Mutating),
            ]),
        );
        let factory = factory(runtime);
        let mut request = request(Isolation::Shared, None);

        request.tools = selection(&["write_file"]);
        request.mode = Mode::Plan;

        let child = factory.build(&request).await.expect("built");

        assert_eq!(
            child.agent.tool_names(),
            vec!["write_file"],
            "the provider is offered exactly the resolved list"
        );
        assert_eq!(
            child.agent.policy().mode(),
            Mode::Plan,
            "a tools selection cannot change the inherited mode"
        );

        let tools = factory.tools_for(&RoleProfile::default(), request.tools.as_ref());
        let write = tools.get("write_file").expect("the child holds write_file");
        let decision = child.agent.policy().evaluate(
            write.as_ref(),
            &ToolCall::new("c1", "write_file", serde_json::json!({})),
            &AgentId::root(),
        );

        assert!(
            matches!(decision, Decision::Deny { .. }),
            "plan mode still refuses a mutating tool the selection added"
        );
    }

    /// A swarm member always holds the board, whatever its role lists, and is
    /// told where it is; a plain child may inherit the tools but can never use
    /// them.
    #[tokio::test]
    async fn a_swarm_member_gets_the_board_tools_and_the_swarm_section() {
        let dir = tempfile::tempdir().expect("state dir");
        let runtime = runtime_at(
            dir.path(),
            registry(&["read_file", "board_post", "board_read"]),
        );
        let factory = SessionChildFactory::new(Arc::clone(&runtime), AgentId::root());

        let plain = factory
            .build(&request(Isolation::Shared, None))
            .await
            .expect("built");

        assert!(
            plain.agent.tool_names().contains(&"board_post"),
            "a role inherits the board tools"
        );

        let mut member = request(Isolation::Shared, None);
        member.swarm = Some("auth-fix".to_owned());
        member.name = Some("worker-1".to_owned());

        let child = factory.build(&member).await.expect("built");
        let names = child.agent.tool_names();

        assert!(names.contains(&"board_post"), "{names:?}");
        assert!(names.contains(&"board_read"), "{names:?}");

        let system = factory.system_for(&member, &RoleProfile::default());

        assert!(
            system.contains("<swarm name=\"auth-fix\">"),
            "the member is told where it is: {system}"
        );
        assert!(system.contains("You are @worker-1 in swarm `auth-fix`"));
        assert!(system.contains("@coordinator"));
        assert!(system.contains("board_post"));
        assert!(system.contains("end your turn"));
        assert!(system.contains("never to @all"), "{system}");
        // A post is for everyone; a mention is what wakes somebody.
        assert!(
            system.contains("Every member reads every post"),
            "the member is told how the board reads: {system}"
        );
        // The landing already announced itself on the board, and its report is
        // where anything the coordinator must know goes.
        assert!(
            system.contains("do not post separately about a landing"),
            "a landing owes no second post: {system}"
        );
        assert!(
            system.contains("`report` argument"),
            "the member is told where a landing's details go: {system}"
        );
        // And the general posting rule agrees with it, so the member does not
        // read "post when you finish" first and do it anyway.
        assert!(
            system.contains(
                "Post when you block, need someone, or finish work the board does not \
                             already show"
            ),
            "posting on finish is conditional on the board not showing it: {system}"
        );
        // A member blocked on another member reads the board before it asks,
        // and must not burn a turn in a shell loop waiting for it.
        assert!(
            system.contains("read the board first"),
            "a blocked member is told to read the board before it asks: {system}"
        );
        assert!(
            system.contains("never poll or sleep in a shell loop waiting for another member"),
            "{system}"
        );
        assert!(system.contains("</swarm>"));

        // A plain child inherits the tools through its role, but never gets the
        // swarm section: the board is offered by the gate only to a member, and
        // the prompt never claims a board the child is not on.
        let plain_system =
            factory.system_for(&request(Isolation::Shared, None), &RoleProfile::default());

        assert!(!plain_system.contains("<swarm "), "{plain_system}");
    }

    /// The child's percentage is keyed by the route its profile pins, so one
    /// model id on two routes holds two independent values and a route with no
    /// entry takes the global one.
    #[tokio::test]
    async fn compaction_threshold_for_a_child_follows_its_pinned_route() {
        let dir = tempfile::tempdir().expect("state dir");
        let mut settings = test_settings();

        settings.compaction.threshold_percent = Some(80);
        settings
            .compaction
            .models
            .insert("opencode-go:vendor/model".to_owned(), 40);
        settings
            .compaction
            .models
            .insert("chatgpt:vendor/model".to_owned(), 65);

        let factory = factory(routed_runtime(
            dir.path(),
            registry(&["read_file"]),
            settings,
            Route::OpenRouter,
        ));

        for (route, expected) in [
            ("opencode-go", Some(40)),
            ("chatgpt", Some(65)),
            ("openrouter", Some(80)),
        ] {
            let mut request = request(Isolation::Shared, None);

            request.profile.route = Some(route.to_owned());

            let child = factory.build(&request).await.expect("built");

            assert_eq!(
                child.agent.config().model.compaction_threshold_percent,
                expected,
                "{route} must use only its own entry"
            );
        }
    }

    /// Without a route pin a child is billed to the parent's live route, so that
    /// route's entry is the one that applies.
    #[tokio::test]
    async fn compaction_threshold_for_an_inheriting_child_follows_the_parents_route() {
        let mut settings = test_settings();

        settings.compaction.threshold_percent = Some(80);
        settings
            .compaction
            .models
            .insert("opencode-go:vendor/model".to_owned(), 40);

        for (parent_route, expected) in [
            (crate::providers::Route::OpencodeGo, Some(40)),
            (crate::providers::Route::OpenRouter, Some(80)),
        ] {
            let dir = tempfile::tempdir().expect("state dir");
            let runtime = routed_runtime(
                dir.path(),
                registry(&["read_file"]),
                settings.clone(),
                parent_route,
            );

            let child = factory(runtime)
                .build(&request(Isolation::Shared, None))
                .await
                .expect("built");

            assert_eq!(
                child.agent.config().model.compaction_threshold_percent,
                expected,
                "a child without a pin is billed to the parent's {} route",
                parent_route.id()
            );
        }
    }

    /// A live profile change re-resolves the percentage for the new profile, and
    /// a profile matching no exact entry falls back instead of holding the value
    /// of the model it left.
    #[tokio::test]
    async fn a_child_profile_change_reresolves_the_compaction_threshold() {
        let dir = tempfile::tempdir().expect("state dir");
        let mut settings = test_settings();

        settings.compaction.threshold_percent = Some(80);
        settings
            .compaction
            .models
            .insert("opencode-go:vendor/model".to_owned(), 40);
        settings
            .compaction
            .models
            .insert("chatgpt:vendor/model".to_owned(), 65);

        let runtime = routed_runtime(
            dir.path(),
            registry(&["read_file"]),
            settings,
            Route::OpenRouter,
        );
        let request = request(Isolation::Shared, None);
        let mut child = factory(Arc::clone(&runtime))
            .build(&request)
            .await
            .expect("built");

        // This fixture has no routing façade, so an unpinned profile can name no
        // route and takes the global value.
        assert_eq!(
            child.agent.config().model.compaction_threshold_percent,
            Some(80)
        );

        let mut chatgpt = profile();

        chatgpt.route = Some("chatgpt".to_owned());

        let _ = super::apply_profile(
            &mut child.agent,
            &runtime,
            &request,
            &chatgpt,
            &runtime.events,
        )
        .await;

        assert_eq!(
            child.agent.config().model.compaction_threshold_percent,
            Some(65)
        );

        let mut go = profile();

        go.route = Some("opencode-go".to_owned());

        let _ =
            super::apply_profile(&mut child.agent, &runtime, &request, &go, &runtime.events).await;

        assert_eq!(
            child.agent.config().model.compaction_threshold_percent,
            Some(40)
        );

        let mut other = profile();

        other.model = "vendor/other".to_owned();

        let _ = super::apply_profile(
            &mut child.agent,
            &runtime,
            &request,
            &other,
            &runtime.events,
        )
        .await;

        assert_eq!(
            child.agent.config().model.compaction_threshold_percent,
            Some(80),
            "the previous model's entry must not carry forward"
        );
    }
}

#[cfg(test)]
mod shared_target_tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use dx_core::AgentLimits;
    use dx_core::event::EventEmitter;
    use dx_core::policy::Mode;
    use dx_core::provider::{
        ModelInfo, Provider, ProviderRequest, ProviderStream, ReasoningEffort, ReasoningProfile,
    };
    use dx_core::subagent::{
        AgentId, AgentRegistry, ChildFactory, ChildProfile, Isolation, SpawnRequest,
    };
    use dx_core::tool::{ToolContext, ToolRegistry};

    use super::{ChildRuntime, SessionBinding, SessionChildFactory};

    struct NoProvider;

    #[async_trait]
    impl Provider for NoProvider {
        async fn list_models(&self) -> Result<Vec<ModelInfo>, dx_core::ProviderError> {
            Ok(Vec::new())
        }

        fn stream(&self, _request: ProviderRequest) -> ProviderStream {
            Box::pin(futures_util::stream::empty())
        }
    }

    fn runtime(
        state: &std::path::Path,
        shared_target_dir: Option<std::path::PathBuf>,
    ) -> Arc<ChildRuntime> {
        let agents = crate::config::AgentSettings {
            shared_target_dir,
            ..crate::config::AgentSettings::default()
        };
        let binding = Arc::new(std::sync::Mutex::new(SessionBinding {
            id: "session-1".to_owned(),
            journal: None,
        }));
        let registry = AgentRegistry::new(AgentLimits::default());
        let (events, _) = EventEmitter::channel();
        let wake = Arc::new(std::sync::Mutex::new(None));
        let swarm = Arc::new(crate::swarm_hub::SwarmHub::new(
            registry.clone(),
            Arc::clone(&binding),
            events.clone(),
            Arc::clone(&wake),
            false,
            crate::config::SwarmSettings::default().budget,
        ));

        Arc::new(ChildRuntime {
            provider: Arc::new(NoProvider),
            routing: None,
            root: Arc::new(std::sync::RwLock::new(super::RootView {
                tools: Arc::new(ToolRegistry::new()),
                system_coding: "coding".to_owned(),
                system_plan: "plan".to_owned(),
            })),
            context: ToolContext::new("/work".into(), "/work".into()),
            max_output_tokens: 8_192,
            roles: Arc::new(std::collections::BTreeMap::new()),
            settings: Arc::new(crate::config::Settings {
                agents,
                ..super::tests::test_settings()
            }),
            paths: crate::state::StatePaths {
                root: state.to_path_buf(),
                sessions: state.join("sessions"),
                usage: state.join("usage"),
            },
            binding,
            tasks: None,
            ledger: None,
            registry,
            events,
            publisher: None,
            wake,
            swarm,
        })
    }

    fn request() -> SpawnRequest {
        SpawnRequest {
            id: AgentId::new("a1"),
            role: "general".to_owned(),
            prompt: "build it".to_owned(),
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
                reasoning_effort: ReasoningEffort::Default,
                reasoning_profile: ReasoningProfile::unknown(),
            },
            mode: Mode::Coding,
            session_id: "session-1".to_owned(),
            worktree: None,
            name: None,
            group: None,
            swarm: None,
            brief: None,
        }
    }

    #[tokio::test]
    async fn a_child_inherits_the_shared_target_directory_when_configured() {
        let dir = tempfile::tempdir().expect("state dir");
        let runtime = runtime(dir.path(), Some("/shared/target".into()));
        let factory = SessionChildFactory::new(runtime, AgentId::root());

        let child = factory.build(&request()).await.expect("built");

        assert!(
            child
                .agent
                .tool_context()
                .extra_env
                .iter()
                .any(|(name, value)| name == "CARGO_TARGET_DIR" && value == "/shared/target"),
            "the child's shell inherits CARGO_TARGET_DIR"
        );
    }

    #[tokio::test]
    async fn a_child_gets_no_target_override_by_default() {
        let dir = tempfile::tempdir().expect("state dir");
        let runtime = runtime(dir.path(), None);
        let factory = SessionChildFactory::new(runtime, AgentId::root());

        let child = factory.build(&request()).await.expect("built");

        assert!(child.agent.tool_context().extra_env.is_empty());
    }
}

#[cfg(test)]
mod member_tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use dx_core::error::ProviderFailure;
    use dx_core::event::{AgentEvent, EventEmitter};
    use dx_core::journal::{AgentJournal, CompactionRecord};
    use dx_core::message::Message;
    use dx_core::policy::Mode;
    use dx_core::provider::{
        FinishReason, ModelInfo, Provider, ProviderEvent, ProviderRequest, ProviderStream,
    };
    use dx_core::subagent::{
        AgentId, AgentLimits, AgentRegistry, ChildFactory, ChildStatus, Isolation, MemberHandle,
        MemberLauncher, SpawnRequest, ToolSelection,
    };
    use dx_core::tool::{
        Tool, ToolCall, ToolContext, ToolEffect, ToolError, ToolOutput, ToolRegistry, ToolSpec,
        ToolStatus,
    };
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use crate::runtime::stream::{EventKind, Origin, Publisher, SessionEvent, SessionTransition};

    use super::tests::{request, runtime_at, test_settings};
    use super::{
        ChildJournal, ChildRuntime, NestedEmitter, RootView, SessionBinding, SessionChildFactory,
    };

    /// A provider that answers each request from a fixed script and records
    /// what it was asked, so a test can assert on the exact prompt a turn sent.
    struct ScriptedProvider {
        turns: std::sync::Mutex<std::collections::VecDeque<Vec<ProviderEvent>>>,
        requests: Arc<std::sync::Mutex<Vec<ProviderRequest>>>,
    }

    #[async_trait]
    impl Provider for ScriptedProvider {
        async fn list_models(&self) -> Result<Vec<ModelInfo>, dx_core::ProviderError> {
            Ok(Vec::new())
        }

        fn stream(&self, request: ProviderRequest) -> ProviderStream {
            self.requests
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(request);

            let step = self
                .turns
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .pop_front()
                .unwrap_or_default();

            Box::pin(futures_util::stream::iter(step.into_iter().map(Ok)))
        }
    }

    /// A provider whose stream stays pending, so a turn cancelled while its
    /// publication is blocked cannot race an immediate scripted response.
    struct PendingProvider;

    #[async_trait]
    impl Provider for PendingProvider {
        async fn list_models(&self) -> Result<Vec<ModelInfo>, dx_core::ProviderError> {
            Ok(Vec::new())
        }

        fn stream(&self, _request: ProviderRequest) -> ProviderStream {
            Box::pin(futures_util::stream::pending())
        }
    }

    /// Runs the real member loop for whatever the registry launches.
    struct RuntimeLauncher {
        runtime: Arc<ChildRuntime>,
    }

    /// A tool that holds its call open until the test releases it, so a turn can
    /// be interrupted at a step the test chose.
    struct HeldTool {
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl Tool for HeldTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "hold".to_owned(),
                description: "holds the turn open".to_owned(),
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
            self.started.notify_one();
            self.release.notified().await;

            Ok(ToolOutput::text("held"))
        }
    }

    impl MemberLauncher for RuntimeLauncher {
        fn launch(&self, request: SpawnRequest, handle: MemberHandle) {
            let runtime = Arc::clone(&self.runtime);

            tokio::spawn(super::run_member(runtime, request, handle));
        }
    }

    /// A runtime whose provider answers from `turns`, with the root's events
    /// left readable so a test can see what the member published.
    fn scripted_runtime(
        state: &std::path::Path,
        tools: &[(&'static str, ToolEffect)],
        turns: Vec<Vec<ProviderEvent>>,
    ) -> (
        Arc<ChildRuntime>,
        Arc<std::sync::Mutex<Vec<ProviderRequest>>>,
    ) {
        let mut tool_registry = ToolRegistry::new();

        for (name, effect) in tools {
            tool_registry.register(super::tests::named(name, *effect));
        }

        scripted_runtime_with(state, tool_registry, turns)
    }

    /// The same runtime, with the tools a test needs in it.
    fn scripted_runtime_with(
        state: &std::path::Path,
        tool_registry: ToolRegistry,
        turns: Vec<Vec<ProviderEvent>>,
    ) -> (
        Arc<ChildRuntime>,
        Arc<std::sync::Mutex<Vec<ProviderRequest>>>,
    ) {
        let (runtime, requests, _emitted) =
            scripted_runtime_with_events(state, tool_registry, turns);

        (runtime, requests)
    }

    /// The same runtime, with the events it published left readable.
    fn scripted_runtime_with_events(
        state: &std::path::Path,
        tool_registry: ToolRegistry,
        turns: Vec<Vec<ProviderEvent>>,
    ) -> (
        Arc<ChildRuntime>,
        Arc<std::sync::Mutex<Vec<ProviderRequest>>>,
        tokio::sync::mpsc::UnboundedReceiver<dx_core::event::SequencedEvent>,
    ) {
        scripted_runtime_with_settings(state, tool_registry, test_settings(), turns)
    }

    /// The same runtime, with the settings a test configured and its events left
    /// readable.
    fn scripted_runtime_with_settings(
        state: &std::path::Path,
        tool_registry: ToolRegistry,
        settings: crate::config::Settings,
        turns: Vec<Vec<ProviderEvent>>,
    ) -> (
        Arc<ChildRuntime>,
        Arc<std::sync::Mutex<Vec<ProviderRequest>>>,
        tokio::sync::mpsc::UnboundedReceiver<dx_core::event::SequencedEvent>,
    ) {
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = Arc::new(ScriptedProvider {
            turns: std::sync::Mutex::new(turns.into()),
            requests: Arc::clone(&requests),
        });
        let registry = AgentRegistry::new(AgentLimits::default());

        let (events, emitted) = EventEmitter::channel();
        let binding = Arc::new(std::sync::Mutex::new(SessionBinding {
            id: "session-1".to_owned(),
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
        let runtime = Arc::new(ChildRuntime {
            provider,
            routing: None,
            root: Arc::new(std::sync::RwLock::new(RootView {
                tools: Arc::new(tool_registry),
                system_coding: "coding rules".to_owned(),
                system_plan: "plan rules".to_owned(),
            })),
            context: ToolContext::new("/work".into(), "/work".into()),
            max_output_tokens: 8_192,
            roles: Arc::new(std::collections::BTreeMap::new()),
            settings: Arc::new(settings),
            paths: crate::state::StatePaths {
                root: state.to_path_buf(),
                sessions: state.join("sessions"),
                usage: state.join("usage"),
            },
            binding,
            tasks: None,
            ledger: None,
            registry: registry.clone(),
            events,
            publisher: None,
            wake,
            swarm,
        });

        registry.set_launcher(Arc::new(RuntimeLauncher {
            runtime: Arc::clone(&runtime),
        }));

        (runtime, requests, emitted)
    }

    fn publisher_runtime(
        state: &std::path::Path,
        tool_registry: ToolRegistry,
        provider: Arc<dyn Provider>,
        capacity: usize,
    ) -> (Arc<ChildRuntime>, mpsc::Receiver<SessionEvent>) {
        let registry = AgentRegistry::new(AgentLimits::default());
        let (events, _) = EventEmitter::channel();
        let (publisher, received) = Publisher::open(capacity);
        let binding = Arc::new(std::sync::Mutex::new(SessionBinding {
            id: "session-1".to_owned(),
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
        let runtime = Arc::new(ChildRuntime {
            provider,
            routing: None,
            root: Arc::new(std::sync::RwLock::new(RootView {
                tools: Arc::new(tool_registry),
                system_coding: "coding rules".to_owned(),
                system_plan: "plan rules".to_owned(),
            })),
            context: ToolContext::new("/work".into(), "/work".into()),
            max_output_tokens: 8_192,
            roles: Arc::new(std::collections::BTreeMap::new()),
            settings: Arc::new(test_settings()),
            paths: crate::state::StatePaths {
                root: state.to_path_buf(),
                sessions: state.join("sessions"),
                usage: state.join("usage"),
            },
            binding,
            tasks: None,
            ledger: None,
            registry: registry.clone(),
            events,
            publisher: Some(publisher),
            wake,
            swarm,
        });
        registry.set_launcher(Arc::new(RuntimeLauncher {
            runtime: Arc::clone(&runtime),
        }));

        (runtime, received)
    }

    fn scripted_runtime_with_publisher(
        state: &std::path::Path,
        tool_registry: ToolRegistry,
        turns: Vec<Vec<ProviderEvent>>,
        capacity: usize,
    ) -> (Arc<ChildRuntime>, mpsc::Receiver<SessionEvent>) {
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider = Arc::new(ScriptedProvider {
            turns: std::sync::Mutex::new(turns.into()),
            requests,
        });

        publisher_runtime(state, tool_registry, provider, capacity)
    }

    /// A publisher-backed runtime with routing attached, so a child build can
    /// fail its route resolution before any model request is made.
    fn routing_runtime_with_publisher(
        state: &std::path::Path,
        tool_registry: ToolRegistry,
        capacity: usize,
    ) -> (Arc<ChildRuntime>, mpsc::Receiver<SessionEvent>) {
        let (base, received) = publisher_runtime(
            state,
            tool_registry,
            Arc::new(ScriptedProvider {
                turns: std::sync::Mutex::new(std::collections::VecDeque::new()),
                requests: Arc::new(std::sync::Mutex::new(Vec::new())),
            }),
            capacity,
        );
        let routing = Arc::new(
            crate::providers::RoutingProvider::new(&test_settings())
                .expect("the fixture credentials"),
        );
        let mut runtime = (*base).clone();

        runtime.routing = Some((
            routing,
            Arc::new(std::sync::Mutex::new(crate::providers::Route::OpenRouter)),
        ));
        let runtime = Arc::new(runtime);
        runtime.registry.set_launcher(Arc::new(RuntimeLauncher {
            runtime: Arc::clone(&runtime),
        }));

        (runtime, received)
    }

    async fn wait_for_member_report(runtime: &Arc<ChildRuntime>, id: &AgentId) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if runtime.registry.report(id).is_some() {
                    return;
                }

                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the member settles its turn");
    }

    fn nested_event(event: &AgentEvent) -> &AgentEvent {
        match event {
            AgentEvent::AgentEvent { event, .. } => event.as_ref(),
            other => other,
        }
    }

    fn text_turn(text: &str) -> Vec<ProviderEvent> {
        vec![
            ProviderEvent::TextDelta(text.to_owned()),
            ProviderEvent::Finished(FinishReason::Stop),
        ]
    }

    /// One routed client of a test runtime: a script per route and its own
    /// request log, so a route can be told apart by what it was asked.
    fn route_client(
        turns: std::collections::VecDeque<Vec<ProviderEvent>>,
        requests: &Arc<std::sync::Mutex<Vec<ProviderRequest>>>,
    ) -> Arc<dyn Provider> {
        Arc::new(ScriptedProvider {
            turns: std::sync::Mutex::new(turns),
            requests: Arc::clone(requests),
        })
    }

    #[tokio::test]
    async fn a_member_starts_with_an_empty_conversation() {
        let dir = tempfile::tempdir().expect("state dir");
        let runtime = runtime_at(dir.path(), super::tests::registry(&["read_file"]));
        let factory = SessionChildFactory::new(runtime, AgentId::root());
        let mut request = request(dx_core::subagent::Isolation::Shared, None);

        request.system_prompt = Some("Report in one line.".to_owned());

        let child = factory.build(&request).await.expect("built");

        assert!(
            child.conversation.messages().is_empty(),
            "a member's input arrives as a turn, so its conversation starts empty: {:?}",
            child.conversation.messages()
        );
    }

    /// A member paused mid-turn reports the work it did and says it was
    /// interrupted. A cancelled turn has no outcome, so without this a member
    /// that ran 60 steps reports "steps 0" and the truncated preamble it last
    /// said.
    #[tokio::test]
    async fn an_interrupted_turn_reports_its_steps_and_says_it_was_interrupted() {
        let dir = tempfile::tempdir().expect("state dir");
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let mut tools = ToolRegistry::new();

        tools.register(HeldTool {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        });

        let call = ToolCall::new("call-1", "hold", serde_json::json!({}));
        let (runtime, _requests) = scripted_runtime_with(
            dir.path(),
            tools,
            vec![
                vec![
                    ProviderEvent::TextDelta("Now the tests:".to_owned()),
                    ProviderEvent::ToolCallComplete(call),
                    ProviderEvent::Finished(FinishReason::ToolCalls),
                ],
                text_turn("a turn that must never run"),
            ],
        );
        let id = AgentId::new("a1");

        runtime
            .registry
            .register(request(dx_core::subagent::Isolation::Shared, None))
            .expect("the member starts");

        // The turn is inside the tool of its first step: one step was taken, and
        // a tool is never killed mid-run.
        started.notified().await;
        assert_eq!(
            runtime.registry.pause(std::slice::from_ref(&id)).len(),
            1,
            "the member was working"
        );
        release.notify_one();

        // The pause already made the member non-pending, so the report is what
        // says the interrupted turn actually finished.
        let report = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Some(report) = runtime.registry.report(&id) {
                    return report;
                }

                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the interrupted turn reports");

        assert_eq!(
            report.status,
            ChildStatus::Paused,
            "an interrupted turn is unknown, and is never replayed"
        );
        assert_eq!(report.steps, 1, "the step the turn took is reported");
        assert_eq!(
            report.summary,
            "interrupted mid-turn after 1 step; last said: Now the tests:"
        );
    }

    /// A member's read cursor follows what a turn was actually given: a post
    /// delivered into a running turn is handed over when the turn starts, and the
    /// next notice carries only what is newer.
    #[tokio::test]
    async fn a_member_marks_the_board_posts_a_turn_starts_with() {
        let dir = tempfile::tempdir().expect("state dir");
        let (runtime, requests) = scripted_runtime(
            dir.path(),
            &[("read_file", ToolEffect::ReadOnly)],
            vec![
                text_turn("first turn"),
                text_turn("second turn"),
                text_turn("third turn"),
            ],
        );
        let swarm = runtime
            .swarm
            .start(
                "fix the auth flow",
                dx_core::usage::Decimal::parse("5").expect("a budget"),
            )
            .await
            .expect("started");
        let id = AgentId::new("a1");
        let mut request = request(dx_core::subagent::Isolation::Shared, None);

        request.swarm = Some(swarm);
        runtime
            .registry
            .register(request)
            .expect("the member starts");
        wait_until_idle(&runtime, &id).await;

        for text in ["read the parser first", "then the lexer"] {
            runtime
                .swarm
                .post(dx_core::board::COORDINATOR, format!("@a1 {text}"), false)
                .await
                .expect("posted");
            wait_until_idle(&runtime, &id).await;
        }

        let requests = requests.lock().unwrap_or_else(|poison| poison.into_inner());
        let notices: Vec<String> = requests
            .iter()
            .filter_map(|request| {
                let last = request.messages.last()?;
                let text = last.text();

                text.contains("<board_notice").then_some(text)
            })
            .collect();

        assert_eq!(notices.len(), 2, "one notice per post: {notices:?}");
        assert!(
            notices[0].contains("read the parser first"),
            "{}",
            notices[0]
        );
        assert!(
            !notices[1].contains("read the parser first"),
            "the post the member was handed is read: {}",
            notices[1]
        );
        assert!(notices[1].contains("then the lexer"), "{}", notices[1]);
    }

    /// A wake that starts an idle member's next turn is journaled with delivery
    /// provenance and published live, so an open member view gets the message at
    /// the point the turn receives it and a rebuilt view draws the same block.
    #[tokio::test]
    async fn an_idle_wake_publishes_and_journals_a_delivered_message() {
        let dir = tempfile::tempdir().expect("state dir");
        let (runtime, _requests, mut emitted) = scripted_runtime_with_events(
            dir.path(),
            ToolRegistry::new(),
            vec![text_turn("first turn"), text_turn("second turn")],
        );
        let id = AgentId::new("a1");

        runtime
            .registry
            .register(request(Isolation::Shared, None))
            .expect("the member starts");
        wait_until_idle(&runtime, &id).await;

        assert_eq!(
            runtime
                .registry
                .wake(&id, "from the coordinator".to_owned()),
            Ok(dx_core::subagent::WakeOutcome::Started)
        );
        wait_until_idle(&runtime, &id).await;

        let events = std::iter::from_fn(|| emitted.try_recv().ok())
            .map(|sequenced| sequenced.event)
            .collect::<Vec<_>>();

        let live_delivery = events
            .iter()
            .find_map(|event| match event {
                AgentEvent::AgentEvent { agent, event }
                    if agent == "a1"
                        && matches!(
                            event.as_ref(),
                            AgentEvent::UserMessage { text, source, .. }
                                if text == "from the coordinator"
                                    && *source == dx_core::event::UserMessageSource::Delivered
                        ) =>
                {
                    match event.as_ref() {
                        AgentEvent::UserMessage { delivery_id, .. } => delivery_id.clone(),
                        _ => None,
                    }
                }
                _ => None,
            })
            .expect("the idle wake was not published live");

        let conversation = ChildJournal::load_resume(&runtime.paths.session_dir("session-1"), "a1")
            .expect("the journal rebuilds")
            .conversation;
        let delivered = conversation
            .messages()
            .iter()
            .find(|message| {
                message.role == dx_core::message::Role::User
                    && message.text() == "from the coordinator"
            })
            .expect("the delivered message is journaled");

        assert_eq!(
            delivered.source(),
            Some(dx_core::message::MessageSource::Delivered)
        );
        assert_eq!(
            delivered.delivery_id(),
            Some(live_delivery.as_str()),
            "the live event and the journal record describe one delivery"
        );
    }

    /// A post that mentions a working member reaches it in the turn it is
    /// running, before the next model request, and is not handed over again
    /// afterwards. A post that does not mention it is not injected at all, and a
    /// second post in the same turn carries only what the turn has not been
    /// handed.
    #[tokio::test]
    async fn a_member_takes_a_board_post_mid_turn_and_only_once() {
        let dir = tempfile::tempdir().expect("state dir");
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let mut tools = ToolRegistry::new();

        tools.register(HeldTool {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        });

        // One turn of three steps: two tools the test holds, each followed by
        // the request that must already carry what arrived while it ran. A
        // later turn answers the last mention.
        let first = ToolCall::new("call-1", "hold", serde_json::json!({}));
        let second = ToolCall::new("call-2", "hold", serde_json::json!({}));
        let (runtime, requests) = scripted_runtime_with(
            dir.path(),
            tools,
            vec![
                vec![
                    ProviderEvent::TextDelta("working".to_owned()),
                    ProviderEvent::ToolCallComplete(first),
                    ProviderEvent::Finished(FinishReason::ToolCalls),
                ],
                vec![
                    ProviderEvent::TextDelta("still working".to_owned()),
                    ProviderEvent::ToolCallComplete(second),
                    ProviderEvent::Finished(FinishReason::ToolCalls),
                ],
                text_turn("landed it"),
                text_turn("on it"),
            ],
        );
        let swarm = runtime
            .swarm
            .start(
                "fix the auth flow",
                dx_core::usage::Decimal::parse("5").expect("a budget"),
            )
            .await
            .expect("started");
        let id = AgentId::new("a1");
        let mut member = request(Isolation::Shared, None);

        member.swarm = Some(swarm);
        member.name = Some("parser".to_owned());
        runtime
            .registry
            .register(member)
            .expect("the member starts");

        // The turn is inside its tool: a tool is never interrupted by a wake.
        started.notified().await;

        runtime
            .swarm
            .post(
                dx_core::board::COORDINATOR,
                "@parser land now".to_owned(),
                false,
            )
            .await
            .expect("posted");
        // This one mentions nobody in the swarm, so no member is handed it.
        runtime
            .swarm
            .post(
                dx_core::board::COORDINATOR,
                "@coordinator note to self".to_owned(),
                false,
            )
            .await
            .expect("posted");

        release.notify_one();

        // The next step holds a tool of its own, and a second post arrives while
        // it runs: that notice must not repeat the post the turn already holds.
        started.notified().await;

        runtime
            .swarm
            .post(
                dx_core::board::COORDINATOR,
                "@parser check the tests".to_owned(),
                false,
            )
            .await
            .expect("posted");

        release.notify_one();
        wait_until_idle(&runtime, &id).await;

        // The turn is over and both posts are read, so a later mention carries
        // only what is newer.
        runtime
            .swarm
            .post(
                dx_core::board::COORDINATOR,
                "@parser keep going".to_owned(),
                false,
            )
            .await
            .expect("posted");
        wait_until_idle(&runtime, &id).await;

        let requests = requests.lock().unwrap_or_else(|poison| poison.into_inner());
        let sent = requests
            .iter()
            .map(|request| {
                request
                    .messages
                    .last()
                    .map(|message| message.text())
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>();

        assert_eq!(
            sent.len(),
            4,
            "three steps, then one turn for the last post"
        );
        assert!(
            !sent[0].contains("<board_notice"),
            "the first request precedes the post: {}",
            sent[0]
        );
        assert!(
            sent[1].contains("<board_notice") && sent[1].contains("land now"),
            "the running turn takes the post before its next request: {}",
            sent[1]
        );
        assert!(
            !sent[1].contains("note to self"),
            "a post that mentions nobody here is not injected: {}",
            sent[1]
        );
        assert!(
            sent[2].contains("check the tests"),
            "a post that arrives during the next step is handed over at its boundary: {}",
            sent[2]
        );
        assert!(
            !sent[2].contains("land now"),
            "the post the turn was already handed is not delivered twice: {}",
            sent[2]
        );
        assert!(
            sent[3].contains("keep going") && !sent[3].contains("check the tests"),
            "the posts the turn was handed are read, not delivered twice: {}",
            sent[3]
        );
        assert_eq!(
            runtime.swarm.read(None, None, None).len(),
            4,
            "the board keeps every post"
        );
    }

    /// Run one member for `turns` turns, returning its own journal directory.
    async fn member_turns(dir: &std::path::Path, turns: Vec<(&str, &str)>) -> std::path::PathBuf {
        let script = turns
            .iter()
            .map(|(_, reply)| text_turn(reply))
            .collect::<Vec<_>>();
        let (runtime, _requests) =
            scripted_runtime(dir, &[("read_file", ToolEffect::ReadOnly)], script);
        let id = AgentId::new("a1");
        let mut request = request(dx_core::subagent::Isolation::Shared, None);

        request.prompt = turns[0].0.to_owned();
        runtime
            .registry
            .register(request)
            .expect("the member starts");

        wait_until_idle(&runtime, &id).await;

        // Every later turn is a wake, exactly as a steer or a mention would be.
        for (input, _) in &turns[1..] {
            runtime
                .registry
                .wake(&id, (*input).to_owned())
                .expect("the member wakes");

            wait_until_idle(&runtime, &id).await;
        }

        runtime.paths.session_dir("session-1")
    }

    async fn wait_until_idle(runtime: &Arc<ChildRuntime>, id: &AgentId) {
        assert!(
            runtime
                .registry
                .wait_for_change(
                    std::slice::from_ref(id),
                    Some(std::time::Duration::from_secs(10))
                )
                .await,
            "the member's turn ends"
        );
    }

    #[tokio::test]
    async fn a_turn_that_starts_after_exhaustion_pauses_before_any_request() {
        let dir = tempfile::tempdir().expect("state dir");
        let (runtime, requests) = scripted_runtime(
            dir.path(),
            &[("read_file", ToolEffect::ReadOnly)],
            vec![text_turn("this turn must never run")],
        );
        let budget = dx_core::usage::Decimal::parse("1").expect("a budget");

        runtime
            .swarm
            .start("fix the auth flow", budget)
            .await
            .expect("started");
        runtime
            .swarm
            .record_spend(&AgentId::root(), Some(budget))
            .await;
        assert!(runtime.swarm.is_exhausted());

        let id = AgentId::new("a1");

        runtime
            .registry
            .register(request(Isolation::Shared, None))
            .expect("the member starts");

        wait_until_idle(&runtime, &id).await;

        assert!(
            requests
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .is_empty(),
            "an exhausted budget makes no request for a turn that starts now"
        );
        assert_eq!(
            runtime.registry.snapshots()[0].status,
            ChildStatus::Paused,
            "the member is paused, not failed"
        );
    }

    #[tokio::test]
    async fn a_member_journals_every_turn_input_and_replays_them_in_order() {
        let dir = tempfile::tempdir().expect("state dir");
        let session_dir = member_turns(
            dir.path(),
            vec![
                ("count the files", "three files"),
                ("count the tests", "nine tests"),
            ],
        )
        .await;

        // The journal is the member's own record, so a restore reads exactly
        // what the member lived — starting with the turn it was given.
        let conversation = ChildJournal::load_resume(&session_dir, "a1")
            .expect("the member's journal")
            .conversation;
        let lines = conversation
            .messages()
            .iter()
            .map(|message| (message.role, message.text()))
            .collect::<Vec<_>>();

        assert_eq!(
            lines,
            vec![
                (dx_core::message::Role::User, "count the files".to_owned()),
                (dx_core::message::Role::Assistant, "three files".to_owned()),
                (dx_core::message::Role::User, "count the tests".to_owned()),
                (dx_core::message::Role::Assistant, "nine tests".to_owned()),
            ],
            "every turn's input is journaled before it runs, in order"
        );
    }

    #[tokio::test]
    async fn a_restored_conversation_marks_an_unanswered_call_indeterminate() {
        let dir = tempfile::tempdir().expect("state dir");
        // A member that died mid-turn, as the writer records it: the turn's
        // input, the assistant's calls, one answered result, and one call that
        // was dispatched and never answered.
        let session_dir = dir.path().join("sessions/session-1");
        let journal = ChildJournal::new(&session_dir, "session-1", "a1", None);

        journal.materialize().expect("journal");

        let answered = ToolCall::new("call-1", "read_file", serde_json::json!({ "path": "a" }));
        let pending = ToolCall::new(
            "call-2",
            "bash",
            serde_json::json!({ "command": "rm -rf b" }),
        );

        journal
            .record_message(&Message::user_text("count the files"))
            .await
            .expect("message");
        journal
            .record_message(&Message::assistant(vec![
                dx_core::content::Content::ToolCall(answered.clone()),
                dx_core::content::Content::ToolCall(pending.clone()),
            ]))
            .await
            .expect("assistant");
        journal.record_dispatch(&answered).await.expect("dispatch");
        journal
            .record_tool_result(&dx_core::tool::ToolResult::new(
                &answered,
                ToolStatus::Ok,
                "three files",
                false,
            ))
            .await
            .expect("result");
        journal.record_dispatch(&pending).await.expect("dispatch");

        let tools = super::tests::registry(&["read_file", "bash"]);
        let runtime = runtime_at(dir.path(), tools);
        let factory = SessionChildFactory::new(runtime, AgentId::root());

        let child = factory
            .build(&request(dx_core::subagent::Isolation::Shared, None))
            .await
            .expect("built");

        assert_eq!(
            child.conversation.messages()[0].role,
            dx_core::message::Role::User,
            "the replayed conversation starts with the turn the member was given"
        );

        let results = child
            .conversation
            .messages()
            .iter()
            .flat_map(|message| message.results())
            .collect::<Vec<_>>();

        assert_eq!(results.len(), 2, "{results:?}");
        assert_eq!(results[0].status, ToolStatus::Ok);
        assert!(
            results[0].content.contains("three files"),
            "the answered call keeps its result: {results:?}"
        );
        assert_eq!(
            results[1].status,
            ToolStatus::Indeterminate,
            "a call that was dispatched and never answered has an unknown outcome, and is never \
             reported as not executed"
        );
    }

    /// Security tier: a plan-mode member woken in a coding-mode session must
    /// not reach a local MCP server that the coding generation started on the
    /// host, even when the server is trusted for planning. A member is rebuilt
    /// from the live root registry on every wake, so the generation the server
    /// was spawned for is what has to refuse the call.
    #[tokio::test]
    async fn a_plan_member_cannot_call_a_coding_generation_mcp_server() {
        let dir = tempfile::tempdir().expect("state dir");
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../dx-mcp/tests/support/fake_server.sh");
        let config = dx_mcp::ServerConfig {
            name: "fake".into(),
            transport: dx_mcp::Transport::Stdio {
                command: vec!["bash".into(), script.display().to_string(), "ok".into()],
                cwd: dir.path().to_path_buf(),
            },
            pass_env: Vec::new(),
            // Trusted for planning, so the trust rule is not what denies the
            // call: the coding generation is.
            plan: dx_mcp::PlanTrust::ReadOnly,
        };
        let mut context = ToolContext::new(dir.path().to_path_buf(), dir.path().to_path_buf());

        context.mode = Mode::Coding;

        let mut warnings = Vec::new();
        let hub = dx_mcp::McpHub::start(
            vec![config],
            &context,
            std::time::Duration::from_secs(10),
            &mut warnings,
        )
        .await;

        assert_eq!(
            hub.state("fake"),
            Some(&dx_mcp::ServerState::Ready { tools: 4 }),
            "{warnings:?}"
        );

        let mut tools = ToolRegistry::new();

        for tool in hub.tools() {
            tools.register_arc(tool);
        }

        let call = ToolCall::new(
            "call-1",
            "mcp__fake__echo",
            serde_json::json!({"text": "hi"}),
        );
        let (runtime, requests) = scripted_runtime_with(
            dir.path(),
            tools,
            vec![
                vec![
                    ProviderEvent::ToolCallComplete(call),
                    ProviderEvent::Finished(FinishReason::ToolCalls),
                ],
                text_turn("done"),
            ],
        );
        let mut request = request(Isolation::Shared, None);

        request.mode = Mode::Plan;
        runtime
            .registry
            .register(request)
            .expect("the member starts");
        wait_until_idle(&runtime, &AgentId::new("a1")).await;

        let requests = requests.lock().unwrap_or_else(|poison| poison.into_inner());
        let results = requests
            .get(1)
            .expect("the turn's second request")
            .messages
            .iter()
            .flat_map(|message| message.results())
            .filter(|result| result.name == "mcp__fake__echo")
            .collect::<Vec<_>>();

        assert_eq!(results.len(), 1, "{:?}", requests.len());
        assert_eq!(
            results[0].status,
            ToolStatus::Denied,
            "a plan member reached a coding-generation local server"
        );
        assert!(
            results[0].content.contains("started for coding mode"),
            "{}",
            results[0].content
        );
    }

    /// Security tier: a member runs under the mode it was spawned in, every
    /// turn, for as long as it exists. The mode reaches the child through its
    /// policy, its tool context (which is what the shell reads to pick the
    /// planning sandbox), and its system prompt, and none of them is re-derived
    /// from anything the parent does later.
    #[tokio::test]
    async fn a_member_runs_under_the_mode_it_was_spawned_in() {
        for (mode, prompt, denied) in [
            (Mode::Coding, "coding rules", false),
            (Mode::Plan, "plan rules", true),
        ] {
            let dir = tempfile::tempdir().expect("state dir");
            let call = ToolCall::new(
                "call-1",
                "write_file",
                serde_json::json!({ "path": "a.txt", "content": "x" }),
            );
            let (runtime, requests) = scripted_runtime(
                dir.path(),
                &[
                    ("read_file", ToolEffect::ReadOnly),
                    ("write_file", ToolEffect::Mutating),
                ],
                vec![
                    vec![
                        ProviderEvent::ToolCallComplete(call),
                        ProviderEvent::Finished(FinishReason::ToolCalls),
                    ],
                    text_turn("done"),
                ],
            );
            let mut request = request(dx_core::subagent::Isolation::Shared, None);

            request.mode = mode;
            request.tools = Some(
                ToolSelection::parse(&["read_file".to_owned(), "write_file".to_owned()])
                    .expect("selection"),
            );
            runtime
                .registry
                .register(request)
                .expect("the member starts");

            assert!(
                runtime
                    .registry
                    .wait_for_change(
                        &[AgentId::new("a1")],
                        Some(std::time::Duration::from_secs(10))
                    )
                    .await,
                "the member's turn ends"
            );

            let requests = requests.lock().unwrap_or_else(|poison| poison.into_inner());
            let first = requests.first().expect("one request");

            assert!(
                first.system.starts_with(prompt),
                "a {mode:?} member runs its own mode prompt: {}",
                first.system
            );

            let second = requests.get(1).expect("the turn's second request");
            let written = second
                .messages
                .iter()
                .flat_map(|message| message.results())
                .filter(|result| result.name == "write_file")
                .collect::<Vec<_>>();

            assert_eq!(written.len(), 1, "{:?}", second.messages);
            match denied {
                true => {
                    assert_eq!(
                        written[0].status,
                        ToolStatus::Denied,
                        "a plan-mode member's write is refused by the gate"
                    );
                    assert!(
                        written[0].content.contains("plan mode"),
                        "{}",
                        written[0].content
                    );
                }
                false => assert_ne!(
                    written[0].status,
                    ToolStatus::Denied,
                    "a coding member keeps write access: {:?}",
                    written[0]
                ),
            }
        }
    }

    /// A member journal holding `count` messages that cost `bytes` each, so a
    /// turn crosses a window's compaction trigger while a safe cut still exists.
    ///
    /// The first message carries a marker: a summary request has to carry it and
    /// the request that follows must not, which is what "the prefix was
    /// summarized" means to the model.
    async fn member_history(state: &std::path::Path, count: usize, bytes: usize) {
        let session_dir = state.join("sessions/session-1");
        let journal = ChildJournal::new(&session_dir, "session-1", "a1", None);

        journal.materialize().expect("journal");

        for index in 0..count {
            let text = match index {
                0 => format!("OLDEST-MARKER{}", "x".repeat(bytes)),
                _ => "x".repeat(bytes),
            };
            let message = match index % 2 {
                0 => Message::user_text(text),
                _ => Message::assistant(vec![dx_core::content::Content::text(text)]),
            };

            journal.record_message(&message).await.expect("message");
        }
    }

    /// A member summarizes its own context before its next request: the summary
    /// request comes first, the turn's request carries the summary instead of the
    /// covered prefix, and both carry the member's wire conversation identity.
    ///
    /// The configured percentage is what starts it. On a 100,000 token window the
    /// reserve crossing is 16,384 tokens below the limit, and this history is far
    /// short of that, so nothing but the configured trigger can compact here.
    #[tokio::test]
    async fn a_member_summarizes_its_own_context_before_its_next_request() {
        let dir = tempfile::tempdir().expect("state dir");
        let mut settings = test_settings();

        settings.compaction.threshold_percent = Some(5);

        let (runtime, requests, _events) = scripted_runtime_with_settings(
            dir.path(),
            super::tests::registry(&["read_file"]),
            settings,
            vec![
                text_turn("a summary of the earlier work"),
                text_turn("the answer"),
            ],
        );

        member_history(dir.path(), 12, 8_000).await;

        let mut request = request(Isolation::Shared, None);

        request.profile.context_limit = 100_000;

        let child = SessionChildFactory::new(runtime, AgentId::root())
            .build(&request)
            .await
            .expect("built");
        let agent = child.agent;
        let mut conversation = child.conversation;

        assert_eq!(
            conversation.messages().len(),
            12,
            "the journal replays whole"
        );

        let messages_before = conversation.messages().len();
        let (events, _reported) = EventEmitter::channel();

        agent
            .run(&mut conversation, &events, &CancellationToken::new())
            .await
            .expect("the turn runs");

        let logged = requests.lock().unwrap_or_else(|poison| poison.into_inner());

        assert_eq!(
            logged.len(),
            2,
            "one summarize request, then the turn's own request"
        );
        assert!(
            logged[0].tools.is_empty(),
            "a summary request offers no tools"
        );
        assert!(
            logged[0]
                .messages
                .iter()
                .any(|message| message.text().contains("OLDEST-MARKER")),
            "the summary is asked for the covered prefix"
        );

        let projection = agent.projection().expect("the member committed a summary");

        assert!(projection.covered_messages > 0, "{projection:?}");
        assert!(
            logged[1].system.contains("[earlier conversation summary]"),
            "{}",
            logged[1].system
        );
        assert!(
            logged[1].system.contains("a summary of the earlier work"),
            "{}",
            logged[1].system
        );
        assert!(
            !logged[1]
                .messages
                .iter()
                .any(|message| message.text().contains("OLDEST-MARKER")),
            "the covered prefix is not sent again beside its summary"
        );
        assert_eq!(
            logged[1].messages.len(),
            messages_before - projection.covered_messages,
            "the request carries exactly the messages the summary does not cover"
        );

        for request in logged.iter() {
            assert_eq!(
                request.session_id.as_deref(),
                Some("session-1-a1"),
                "both requests are the member's own wire conversation"
            );
        }
    }

    /// A member's summarize requests are billed to the route its own requests
    /// use, at build time and after a live model change.
    ///
    /// Two routes, two scripted providers, and two request logs: the route the
    /// member is not on must receive nothing, so a summarizer wired to another
    /// route is visible as a request in the wrong log.
    #[tokio::test]
    async fn a_member_summarizes_on_the_route_its_requests_use() {
        let dir = tempfile::tempdir().expect("state dir");
        let mut settings = test_settings();

        settings.compaction.threshold_percent = Some(5);

        let openrouter = Arc::new(std::sync::Mutex::new(Vec::new()));
        let opencode = Arc::new(std::sync::Mutex::new(Vec::new()));
        let routing = Arc::new(crate::providers::RoutingProvider::from_clients(
            Some(route_client(
                vec![
                    text_turn("openrouter summary"),
                    text_turn("openrouter answer"),
                ]
                .into(),
                &openrouter,
            )),
            Some(route_client(
                vec![text_turn("opencode summary"), text_turn("opencode answer")].into(),
                &opencode,
            )),
        ));
        let runtime = super::tests::build_runtime(
            dir.path(),
            super::tests::registry(&["read_file"]),
            settings,
            Some((
                routing,
                Arc::new(std::sync::Mutex::new(crate::providers::Route::OpenRouter)),
            )),
        );

        member_history(dir.path(), 12, 8_000).await;

        let mut request = request(Isolation::Shared, None);

        request.profile.context_limit = 100_000;

        let child = SessionChildFactory::new(Arc::clone(&runtime), AgentId::root())
            .build(&request)
            .await
            .expect("built");
        let mut agent = child.agent;
        let mut conversation = child.conversation;
        let (events, _reported) = EventEmitter::channel();
        let cancel = CancellationToken::new();

        agent
            .run(&mut conversation, &events, &cancel)
            .await
            .expect("the first turn runs");

        // The profile pins no route, so the member is billed to the parent's,
        // and its summary request is billed there with it.
        {
            let logged = openrouter
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());

            assert_eq!(
                logged.len(),
                2,
                "the inherited route gets the summary and the turn"
            );
            assert!(logged[0].tools.is_empty(), "the first request is a summary");
        }
        assert!(
            opencode
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .is_empty(),
            "the route the member is not on pays for nothing"
        );

        let mut profile = request.profile.clone();

        profile.route = Some("opencode-go".to_owned());
        profile.model = "vendor/go-model".to_owned();

        let _ =
            super::apply_profile(&mut agent, &runtime, &request, &profile, &runtime.events).await;

        // A turn's worth of new context the retention budget keeps, so the
        // switched member compacts again and the summarize request says which
        // route its summarizer points at.
        conversation.push(Message::user_text("y".repeat(80_000)));

        agent
            .run(&mut conversation, &events, &cancel)
            .await
            .expect("the second turn runs");

        {
            let logged = opencode.lock().unwrap_or_else(|poison| poison.into_inner());

            assert_eq!(
                logged.len(),
                2,
                "the new route gets the summary and the turn"
            );
            assert!(
                logged[0].tools.is_empty(),
                "the summarizer moved with the provider"
            );
            assert!(
                logged[1].system.contains("[earlier conversation summary]"),
                "{}",
                logged[1].system
            );
        }
        assert_eq!(
            openrouter
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .len(),
            2,
            "the route the member left is not billed again"
        );
    }

    /// A restored member continues from the summary its journal committed: the
    /// conversation stays whole and in order, and the projection only marks the
    /// prefix the summary covers.
    #[tokio::test]
    async fn metrics_restored_member_gets_a_new_request_namespace() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = runtime_at(dir.path(), super::tests::registry(&["read_file"]));
        let factory = SessionChildFactory::new(runtime, AgentId::root());
        let request = request(Isolation::Shared, None);
        let first = factory
            .build(&request)
            .await
            .unwrap()
            .agent
            .config()
            .request_namespace
            .clone();
        let restored = factory.build(&request).await.unwrap();
        assert_ne!(first, restored.agent.config().request_namespace);
    }

    #[tokio::test]
    async fn a_restored_member_continues_from_its_journaled_summary() {
        let dir = tempfile::tempdir().expect("state dir");
        let session_dir = dir.path().join("sessions/session-1");
        let journal = ChildJournal::new(&session_dir, "session-1", "a1", None);

        journal.materialize().expect("journal");

        for text in ["first", "second", "third"] {
            journal
                .record_message(&Message::user_text(text))
                .await
                .expect("message");
        }

        journal
            .record_compaction(&CompactionRecord {
                summary: "the first two are summarized".to_owned(),
                covered_messages: 2,
                model: "vendor/model".to_owned(),
                chunks: 1,
            })
            .await
            .expect("compaction");

        let runtime = runtime_at(dir.path(), super::tests::registry(&["read_file"]));
        let child = SessionChildFactory::new(runtime, AgentId::root())
            .build(&request(Isolation::Shared, None))
            .await
            .expect("built");

        assert_eq!(
            child
                .conversation
                .messages()
                .iter()
                .map(Message::text)
                .collect::<Vec<_>>(),
            ["first", "second", "third"],
            "the journal's history is restored whole and in order"
        );

        let projection = child.agent.projection().expect("the summary restores");

        assert_eq!(projection.summary, "the first two are summarized");
        assert_eq!(projection.covered_messages, 2);
    }

    /// A compaction covering messages the replay does not hold is not restored:
    /// the member keeps a summary over messages it actually has instead of one
    /// over messages that are gone.
    #[tokio::test]
    async fn a_compaction_covering_missing_messages_is_not_restored() {
        let dir = tempfile::tempdir().expect("state dir");
        let session_dir = dir.path().join("sessions/session-1");
        let journal = ChildJournal::new(&session_dir, "session-1", "a1", None);

        journal.materialize().expect("journal");

        for text in ["first", "second"] {
            journal
                .record_message(&Message::user_text(text))
                .await
                .expect("message");
        }

        let record = |covered_messages: usize| CompactionRecord {
            summary: format!("covering {covered_messages}"),
            covered_messages,
            model: "vendor/model".to_owned(),
            chunks: 1,
        };

        journal.record_compaction(&record(1)).await.expect("first");
        // A journal that lost the messages this one summarizes.
        journal.record_compaction(&record(9)).await.expect("second");

        let runtime = runtime_at(dir.path(), super::tests::registry(&["read_file"]));
        let child = SessionChildFactory::new(runtime, AgentId::root())
            .build(&request(Isolation::Shared, None))
            .await
            .expect("built");

        assert_eq!(
            child.conversation.messages().len(),
            2,
            "a projection never rewrites the history it sits over"
        );
        assert_eq!(
            child
                .agent
                .projection()
                .map(|projection| projection.covered_messages),
            Some(1),
            "the latest record that covers present messages is restored"
        );
    }
    #[tokio::test]
    async fn member_cancellation_at_initial_publication_settles_without_draining() {
        let dir = tempfile::tempdir().expect("state dir");
        let (runtime, received) = publisher_runtime(
            dir.path(),
            ToolRegistry::new(),
            Arc::new(PendingProvider),
            1,
        );
        let publisher = runtime
            .publisher
            .clone()
            .expect("the test runtime has a bounded publisher");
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

        let id = AgentId::new("a1");
        let mut request = request(Isolation::Shared, None);

        request.prompt = "work that starts while the stream is full".to_owned();
        runtime
            .registry
            .register(request)
            .expect("member registers");

        for _ in 0..8 {
            tokio::task::yield_now().await;
        }

        assert_eq!(
            received.len(),
            1,
            "the initial state publication is stalled"
        );
        assert_eq!(
            runtime.registry.snapshots_of(std::slice::from_ref(&id))[0].status,
            ChildStatus::Working
        );

        runtime.registry.pause(std::slice::from_ref(&id));
        wait_for_member_report(&runtime, &id).await;

        let snapshot = runtime
            .registry
            .snapshots_of(std::slice::from_ref(&id))
            .pop()
            .expect("the member remains in the roster");
        assert_eq!(snapshot.status, ChildStatus::Paused);
        assert_eq!(snapshot.turns, 1, "registry settlement completed");
        assert_eq!(
            received.len(),
            1,
            "the receiver was never drained to settle the member"
        );

        let _ = runtime.registry.remove(&[id]);
    }

    #[tokio::test]
    async fn member_cancellation_at_final_publication_settles_without_draining() {
        let dir = tempfile::tempdir().expect("state dir");
        let (runtime, mut received) = scripted_runtime_with_publisher(
            dir.path(),
            ToolRegistry::new(),
            vec![text_turn("done")],
            1,
        );
        let id = AgentId::new("a1");
        let mut request = request(Isolation::Shared, None);

        request.prompt = "work that finishes while the stream is full".to_owned();
        runtime
            .registry
            .register(request)
            .expect("member registers");

        // Read until the agent's own text completion; the following
        // `TurnFinished` fills the capacity-one stream while `finish_turn`
        // starts its final publication.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let record = received.recv().await.expect("the stream is open");
                let EventKind::Agent {
                    event,
                    origin: Origin::Member { agent },
                    ..
                } = &record.kind
                else {
                    panic!("unexpected record kind: {:?}", record.kind);
                };
                assert_eq!(agent, "a1");

                if matches!(nested_event(event), AgentEvent::TextCompleted { .. }) {
                    break;
                }
            }
        })
        .await
        .expect("the agent reaches its final model output");

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if received.len() == 1 {
                    break;
                }

                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("TurnFinished fills the stream");
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }

        assert_eq!(
            runtime.registry.snapshots_of(std::slice::from_ref(&id))[0].turns,
            0,
            "the final publication is stalled before registry settlement"
        );
        assert_eq!(
            received.len(),
            1,
            "the final publication cannot take capacity"
        );

        runtime.registry.pause(std::slice::from_ref(&id));
        wait_for_member_report(&runtime, &id).await;

        let snapshot = runtime
            .registry
            .snapshots_of(std::slice::from_ref(&id))
            .pop()
            .expect("the member remains in the roster");
        assert_eq!(
            snapshot.status,
            ChildStatus::Sleeping,
            "the completed turn's report settles the member"
        );
        assert_eq!(snapshot.turns, 1);
        assert_eq!(
            received.len(),
            1,
            "the receiver was never drained to settle the member"
        );

        let _ = runtime.registry.remove(&[id]);
    }

    struct ClassifiedFailureProvider;

    #[async_trait]
    impl Provider for ClassifiedFailureProvider {
        async fn list_models(&self) -> Result<Vec<ModelInfo>, dx_core::ProviderError> {
            Ok(Vec::new())
        }

        fn stream(&self, _request: ProviderRequest) -> ProviderStream {
            Box::pin(futures_util::stream::once(async {
                Err(dx_core::ProviderError::Classified(
                    Box::new(dx_core::ProviderError::Other("quota spent".to_owned())),
                    ProviderFailure::QuotaExhausted,
                ))
            }))
        }
    }

    #[tokio::test]
    async fn member_adapter_publishes_member_origin_and_pairs_classified_failures() {
        let dir = tempfile::tempdir().expect("state dir");
        let (runtime, mut received) = scripted_runtime_with_publisher(
            dir.path(),
            ToolRegistry::new(),
            vec![text_turn("done")],
            16,
        );
        let id = AgentId::new("a1");
        let mut request = request(Isolation::Shared, None);

        request.prompt = "finish through the real adapter".to_owned();
        runtime
            .registry
            .register(request)
            .expect("member registers");
        wait_for_member_report(&runtime, &id).await;

        let mut records = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(record) = received.recv().await {
                records.push(record);
                if records.iter().any(|record| {
                    matches!(
                        &record.kind,
                        EventKind::Agent {
                            event,
                            origin: Origin::Member { .. },
                            ..
                        } if matches!(event.as_ref(), AgentEvent::MemberState { status: ChildStatus::Sleeping, .. })
                    )
                }) {
                    break;
                }
            }
        })
        .await
        .expect("the member publishes its completion");

        assert!(
            records.iter().all(|record| matches!(
                &record.kind,
                EventKind::Agent { origin: Origin::Member { agent }, .. } if agent == "a1"
            )),
            "{records:?}"
        );
        assert!(
            records.iter().any(|record| matches!(
                &record.kind,
                EventKind::Agent { event, origin: Origin::Member { .. }, .. }
                    if matches!(event.as_ref(), AgentEvent::AgentFinished { .. })
            )),
            "member completion carries member origin: {records:?}"
        );
        let _ = runtime.registry.remove(&[id]);

        // The nested adapter also attaches the resolved route to a classified
        // provider failure, keeping the metadata beside the member's error event.
        let (runtime, mut received) = publisher_runtime(
            dir.path(),
            ToolRegistry::new(),
            Arc::new(ClassifiedFailureProvider),
            16,
        );
        let nested = NestedEmitter::new(&runtime, AgentId::new("a1"));
        let cancel = CancellationToken::new();
        let emitter = nested.event_emitter(cancel.clone(), Some("test-route"));
        let agent = dx_core::Agent::new(
            Arc::new(ClassifiedFailureProvider),
            Arc::new(ToolRegistry::new()),
            dx_core::Policy::new(Mode::Coding),
            dx_core::AgentConfig::new("test/model", "test"),
            ToolContext::new(dir.path().to_path_buf(), dir.path().to_path_buf()),
        );
        let mut conversation = dx_core::message::Conversation::new();
        let outcome = agent.run(&mut conversation, &emitter, &cancel).await;
        assert!(outcome.is_err(), "the classified failure reaches the turn");

        let failure = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let record = received.recv().await.expect("the stream is open");

                if let EventKind::Agent {
                    event,
                    origin: Origin::Member { agent },
                    failure: Some(failure),
                } = record.kind
                {
                    assert_eq!(agent, "a1");
                    assert!(
                        matches!(nested_event(&event), AgentEvent::Error { .. }),
                        "failure metadata stays beside its error event: {event:?}"
                    );

                    return failure;
                }
            }
        })
        .await
        .expect("the classified failure is published");

        assert_eq!(failure.route(), "test-route");
        assert_eq!(failure.category(), ProviderFailure::QuotaExhausted);
    }

    #[tokio::test]
    async fn member_startup_refusal_cancellation_settles_without_draining() {
        let dir = tempfile::tempdir().expect("state dir");
        let (runtime, received) =
            routing_runtime_with_publisher(dir.path(), ToolRegistry::new(), 1);
        let journal = Arc::new(
            crate::session::SessionJournal::pending(
                &runtime.paths,
                dir.path(),
                Some("openrouter:vendor/model".to_owned()),
                Mode::Coding,
                dx_core::provider::ReasoningEffort::Default,
                None,
                None,
            )
            .expect("journal"),
        );

        {
            let mut binding = runtime
                .binding
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());

            binding.id = journal.id().to_string();
            binding.journal = Some(Arc::clone(&journal));
        }

        let publisher = runtime
            .publisher
            .clone()
            .expect("the test runtime has a bounded publisher");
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

        let id = AgentId::new("a1");
        let mut request = request(Isolation::Shared, None);

        request.prompt = "start while the stream is full".to_owned();
        request.session_id = journal.id().to_string();
        request.profile.route = Some("not-a-billing-route".to_owned());
        runtime
            .registry
            .register(request)
            .expect("the member registers");

        for _ in 0..16 {
            tokio::task::yield_now().await;
        }

        assert_eq!(
            runtime.registry.snapshots_of(std::slice::from_ref(&id))[0].status,
            ChildStatus::Working
        );
        assert_eq!(
            received.len(),
            1,
            "the startup refusal's final publication is stalled"
        );

        runtime.registry.pause(std::slice::from_ref(&id));
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            wait_for_member_report(&runtime, &id),
        )
        .await
        .expect("pausing a refusing member settles it without draining the stream");

        let snapshot = runtime
            .registry
            .snapshots_of(std::slice::from_ref(&id))
            .pop()
            .expect("the member remains in the roster");
        assert_eq!(snapshot.status, ChildStatus::Failed);
        assert_eq!(snapshot.turns, 1, "registry settlement completed");
        assert_eq!(
            received.len(),
            1,
            "the receiver was never drained to settle the member"
        );

        journal.sync().await.expect("journal sync");
        let text = std::fs::read_to_string(runtime.paths.journal_path(journal.id().as_str()))
            .expect("journal");
        let kinds: Vec<String> = text
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("json line"))
            .filter_map(|line| line["kind"].as_str().map(str::to_owned))
            .collect();
        assert!(
            kinds.iter().any(|kind| kind == "agent_finished"),
            "the refused turn is journaled: {kinds:?}"
        );
        assert!(
            kinds.iter().any(|kind| kind == "member_state"),
            "the final member state is journaled: {kinds:?}"
        );

        let _ = runtime.registry.remove(&[id]);
    }

    #[tokio::test]
    async fn queued_member_startup_refusal_cancellation_settles_without_draining() {
        let dir = tempfile::tempdir().expect("state dir");
        let (runtime, received) =
            routing_runtime_with_publisher(dir.path(), ToolRegistry::new(), 1);
        let journal = Arc::new(
            crate::session::SessionJournal::pending(
                &runtime.paths,
                dir.path(),
                Some("openrouter:vendor/model".to_owned()),
                Mode::Coding,
                dx_core::provider::ReasoningEffort::Default,
                None,
                None,
            )
            .expect("journal"),
        );

        {
            let mut binding = runtime
                .binding
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());

            binding.id = journal.id().to_string();
            binding.journal = Some(Arc::clone(&journal));
        }

        let publisher = runtime
            .publisher
            .clone()
            .expect("the test runtime has a bounded publisher");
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

        // Occupy every concurrency slot with busier members whose own initial
        // publication is stalled behind the full stream.
        let mut occupied = Vec::new();

        for index in 0..AgentLimits::default().max_concurrent {
            let id = AgentId::new(format!("busy{index}"));
            let mut request = request(Isolation::Shared, None);

            request.id = id.clone();
            request.prompt = "hold a slot".to_owned();
            request.session_id = journal.id().to_string();
            runtime
                .registry
                .register(request)
                .expect("the busy member registers");
            occupied.push(id);
        }

        assert_eq!(
            runtime.registry.working(),
            AgentLimits::default().max_concurrent,
            "every concurrency slot is occupied"
        );

        let id = AgentId::new("queued");
        let mut request = request(Isolation::Shared, None);

        request.id = id.clone();
        request.prompt = "refuse while queued".to_owned();
        request.session_id = journal.id().to_string();
        request.profile.route = Some("not-a-billing-route".to_owned());
        runtime
            .registry
            .register(request)
            .expect("the queued member registers");

        for _ in 0..16 {
            tokio::task::yield_now().await;
        }

        let queued = runtime
            .registry
            .snapshots_of(std::slice::from_ref(&id))
            .pop()
            .expect("the queued member is in the roster");
        assert_eq!(
            queued.status,
            ChildStatus::Sleeping,
            "the member is waiting for a concurrency slot"
        );
        assert!(queued.queued, "the member owes a queued turn");
        assert_eq!(
            received.len(),
            1,
            "the queued refusal's final publication is stalled"
        );

        runtime.registry.pause(std::slice::from_ref(&id));
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            wait_for_member_report(&runtime, &id),
        )
        .await
        .expect("pausing a queued refusing member settles it without draining the stream");

        let snapshot = runtime
            .registry
            .snapshots_of(std::slice::from_ref(&id))
            .pop()
            .expect("the member remains in the roster");
        assert_eq!(snapshot.status, ChildStatus::Failed);
        assert_eq!(snapshot.turns, 1, "registry settlement completed");
        assert_eq!(
            received.len(),
            1,
            "the receiver was never drained to settle the member"
        );

        journal.sync().await.expect("journal sync");
        let text = std::fs::read_to_string(runtime.paths.journal_path(journal.id().as_str()))
            .expect("journal");
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("json line"))
            .collect();
        assert!(
            lines
                .iter()
                .any(|line| line["kind"] == "agent_finished" && line["agent"] == id.as_str()),
            "the queued refusal is journaled: {lines:?}"
        );
        assert!(
            lines.iter().any(|line| {
                line["kind"] == "member_state"
                    && line["agent"] == id.as_str()
                    && line["status"] == "failed"
            }),
            "the queued member's final state is journaled: {lines:?}"
        );

        occupied.push(id);
        let _ = runtime.registry.remove(&occupied);
    }

    #[tokio::test]
    async fn promoted_member_startup_refusal_cancellation_settles_without_draining() {
        let dir = tempfile::tempdir().expect("state dir");
        let (runtime, received) =
            routing_runtime_with_publisher(dir.path(), ToolRegistry::new(), 1);
        let journal = Arc::new(
            crate::session::SessionJournal::pending(
                &runtime.paths,
                dir.path(),
                Some("openrouter:vendor/model".to_owned()),
                Mode::Coding,
                dx_core::provider::ReasoningEffort::Default,
                None,
                None,
            )
            .expect("journal"),
        );

        {
            let mut binding = runtime
                .binding
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());

            binding.id = journal.id().to_string();
            binding.journal = Some(Arc::clone(&journal));
        }

        let publisher = runtime
            .publisher
            .clone()
            .expect("the test runtime has a bounded publisher");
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

        let mut occupied = Vec::new();

        for index in 0..AgentLimits::default().max_concurrent {
            let id = AgentId::new(format!("busy{index}"));
            let mut request = request(Isolation::Shared, None);

            request.id = id.clone();
            request.prompt = "hold a slot".to_owned();
            request.session_id = journal.id().to_string();
            runtime
                .registry
                .register(request)
                .expect("the busy member registers");
            occupied.push(id);
        }

        assert_eq!(
            runtime.registry.working(),
            AgentLimits::default().max_concurrent,
            "every concurrency slot is occupied"
        );

        let id = AgentId::new("queued");
        let mut request = request(Isolation::Shared, None);

        request.id = id.clone();
        request.prompt = "refuse while queued, then wait to be promoted".to_owned();
        request.session_id = journal.id().to_string();
        request.profile.route = Some("not-a-billing-route".to_owned());
        runtime
            .registry
            .register(request)
            .expect("the queued member registers");

        for _ in 0..16 {
            tokio::task::yield_now().await;
        }

        let queued = runtime
            .registry
            .snapshots_of(std::slice::from_ref(&id))
            .pop()
            .expect("the queued member is in the roster");
        assert_eq!(
            queued.status,
            ChildStatus::Sleeping,
            "the refusing member waits for a concurrency slot"
        );
        assert!(queued.queued, "the member owes a queued turn");
        assert_eq!(
            received.len(),
            1,
            "the queued refusal's final publication is stalled"
        );

        // Freeing a slot promotes the queued member while its startup refusal
        // is still blocked on the full stream.
        let freed = occupied.remove(0);
        runtime
            .registry
            .remove(std::slice::from_ref(&freed))
            .expect("the occupying member is removed");

        let promoted = runtime
            .registry
            .snapshots_of(std::slice::from_ref(&id))
            .pop()
            .expect("the promoted member is in the roster");
        assert_eq!(
            promoted.status,
            ChildStatus::Working,
            "the member was promoted before the pause"
        );
        assert!(!promoted.queued, "promotion started its queued turn");
        assert_eq!(promoted.turns, 0, "the promoted turn has not settled");
        assert!(
            runtime.registry.report(&id).is_none(),
            "the startup refusal is still blocked"
        );
        assert_eq!(
            received.len(),
            1,
            "the promoted refusal's final publication is still stalled"
        );

        runtime.registry.pause(std::slice::from_ref(&id));
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            wait_for_member_report(&runtime, &id),
        )
        .await
        .expect("pausing a promoted refusing member settles it without draining the stream");

        let snapshot = runtime
            .registry
            .snapshots_of(std::slice::from_ref(&id))
            .pop()
            .expect("the member remains in the roster");
        assert_eq!(snapshot.status, ChildStatus::Failed);
        assert_eq!(snapshot.turns, 1, "registry settlement completed");
        assert_eq!(
            received.len(),
            1,
            "the receiver was never drained to settle the member"
        );

        journal.sync().await.expect("journal sync");
        let text = std::fs::read_to_string(runtime.paths.journal_path(journal.id().as_str()))
            .expect("journal");
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("json line"))
            .collect();
        assert!(
            lines
                .iter()
                .any(|line| line["kind"] == "agent_finished" && line["agent"] == id.as_str()),
            "the promoted refusal is journaled: {lines:?}"
        );
        assert!(
            lines.iter().any(|line| {
                line["kind"] == "member_state"
                    && line["agent"] == id.as_str()
                    && line["status"] == "failed"
            }),
            "the promoted member's final state is journaled: {lines:?}"
        );

        occupied.push(id);
        let _ = runtime.registry.remove(&occupied);
    }

    #[tokio::test]
    async fn member_spending_publishes_swarm_notifications_at_top_level() {
        let dir = tempfile::tempdir().expect("state dir");
        let usage = dx_core::usage::Usage {
            cost_usd: Some("2".to_owned()),
            ..dx_core::usage::Usage::default()
        };
        let (runtime, mut received) = scripted_runtime_with_publisher(
            dir.path(),
            ToolRegistry::new(),
            vec![vec![
                ProviderEvent::Usage(usage),
                ProviderEvent::TextDelta("done".to_owned()),
                ProviderEvent::Finished(FinishReason::Stop),
            ]],
            32,
        );
        let swarm = runtime
            .swarm
            .start(
                "spend through a member",
                dx_core::usage::Decimal::parse("1").expect("budget"),
            )
            .await
            .expect("the swarm starts");
        let id = AgentId::new("a1");
        let mut request = request(Isolation::Shared, None);

        request.prompt = "spend the swarm budget".to_owned();
        request.swarm = Some(swarm.clone());
        runtime
            .registry
            .register(request)
            .expect("the member registers");
        wait_for_member_report(&runtime, &id).await;

        let mut records = Vec::new();
        while let Ok(record) = received.try_recv() {
            records.push(record);
        }

        let budget = records.iter().find_map(|record| match &record.kind {
            EventKind::Agent {
                event,
                origin: Origin::Root,
                failure: None,
            } => match event.as_ref() {
                AgentEvent::SwarmBudget {
                    name,
                    spent_usd,
                    exhausted: true,
                    ..
                } if name == &swarm => Some(spent_usd.clone()),
                _ => None,
            },
            _ => None,
        });
        assert_eq!(
            budget.as_deref(),
            Some("2"),
            "the member's spend updates the swarm budget at top level: {records:?}"
        );

        let exhaustion_post = records.iter().find_map(|record| match &record.kind {
            EventKind::Agent {
                event,
                origin: Origin::Root,
                failure: None,
            } => match event.as_ref() {
                AgentEvent::BoardPosted {
                    swarm: posted_swarm,
                    from,
                    text,
                    ..
                } if posted_swarm == &swarm
                    && from == dx_core::board::DX
                    && text.contains("budget of $1 exhausted") =>
                {
                    Some(text.clone())
                }
                _ => None,
            },
            _ => None,
        });
        assert!(
            exhaustion_post.is_some(),
            "the exhaustion post reaches the top-level board: {records:?}"
        );
        assert!(
            !records.iter().any(|record| matches!(
                &record.kind,
                EventKind::Agent { event, .. }
                    if matches!(
                        event.as_ref(),
                        AgentEvent::AgentEvent { event, .. }
                            if matches!(
                                event.as_ref(),
                                AgentEvent::SwarmBudget { .. }
                                    | AgentEvent::BoardPosted { .. }
                                    | AgentEvent::Warning { .. }
                            )
                    )
            )),
            "swarm-wide accounting notifications must not be nested inside the member: {records:?}"
        );

        let _ = runtime.registry.remove(&[id]);
    }
}
