//! Tools that start and inspect child agents.
//!
//! Spawning is non-blocking: `spawn_agents` validates the batch, starts each
//! child as an independent task, and returns immediately with the ids. The parent
//! keeps working. When a child stops, its report is pushed onto the parent's
//! notice queue and also becomes readable through `agent_status` and
//! `agent_wait`.
//!
//! The tools never construct an agent themselves. They call an [`AgentSpawner`],
//! which the composition root implements because it owns the provider, the tool
//! registry, and the sandbox.

use dx_core::tool::{BuiltinTool, ToolAction, ToolMetadata};
use std::sync::Arc;

use async_trait::async_trait;
use dx_core::board::{Post, render_notice};
use dx_core::provider::ReasoningEffort;
use dx_core::subagent::{
    AgentId, AgentRegistry, AgentReport, ChildProfile, ChildStatus, Isolation, RoleProfile,
    SpawnRequest, ToolSelection, WakeOutcome, Worktree, validate_member_name,
};
use dx_core::tool::{
    Availability, SpawnContext, Tool, ToolCall, ToolContext, ToolDisplayFacts, ToolEffect,
    ToolError, ToolOutput, ToolSpec,
};
use dx_core::worktree::Worktrees;
use serde::Deserialize;
use serde_json::json;

use crate::board_tools::SwarmBoard;

/// One spawn spec's model selection, before resolution.
///
/// The tool hands this to [`AgentSpawner::preflight`], which resolves the
/// effective route, model, limits, capabilities, and reasoning profile without
/// touching the registry or the worktree source.
#[derive(Debug, Clone)]
pub struct SpawnSelection {
    /// The canonical `route:model-id` pin the caller asked for, if any.
    pub model: Option<String>,
    /// The reasoning level the caller asked for, if any.
    pub reasoning_effort: Option<String>,
    /// The parent's live selection, inherited for every omitted field.
    pub parent: SpawnContext,
}

/// Starts one child. Implemented by the composition root.
///
/// `start` must return as soon as the child is registered and its task is
/// running; it must not wait for the child to finish.
#[async_trait]
pub trait AgentSpawner: Send + Sync {
    /// The profile for a role name, or `None` when the role is unknown.
    fn role(&self, name: &str) -> Option<RoleProfile>;

    /// Resolve one spec's model selection.
    ///
    /// Side-effect free: `spawn_agents` resolves every entry of a batch before
    /// it allocates an id, creates a worktree, journals a spawn, or starts a
    /// child, so a refused selection leaves nothing behind.
    fn preflight(&self, selection: &SpawnSelection) -> Result<ChildProfile, String>;

    /// The registry every child in this session belongs to.
    fn registry(&self) -> AgentRegistry;

    /// The name of the active swarm, when one accepts members.
    ///
    /// A spawner that has no swarm leaves this `None`, and then no spawn joins
    /// one.
    fn active_swarm(&self) -> Option<String> {
        None
    }

    /// The worktree source, or `None` when isolation cannot be provided.
    fn worktrees(&self) -> Arc<dyn Worktrees>;

    /// Allocate an id for the next child.
    ///
    /// A spawner backed by durable state overrides this so a new id cannot
    /// collide with a transcript or worktree an earlier run left behind. An
    /// isolated allocation may prepare its worktree source first, so the branch
    /// scan sees a repository discovered after the session started.
    async fn allocate(&self, _isolation: Isolation) -> Result<AgentId, String> {
        Ok(self.registry().allocate())
    }

    /// Start one child from an already validated request.
    async fn start(&self, request: SpawnRequest) -> Result<(), String>;

    /// Wake (or buffer for) a member with `message`, and say what happened to it.
    ///
    /// Journals nothing itself: the member's own journal records the turn input
    /// when the turn runs. A wake that has to wait for a concurrency slot is
    /// announced as `queued` here, because no turn exists to announce it.
    async fn steer(&self, agent: &AgentId, message: String) -> Result<WakeOutcome, String>;

    /// Remove members permanently.
    ///
    /// Their transcripts, worktrees, and branches stay on disk; an in-flight
    /// turn is cancelled and never replayed.
    async fn remove(&self, agents: &[AgentId]) -> Result<(), String>;

    /// Change the model a member runs its next turn on.
    ///
    /// Validation equals a spawn pin: the route must be authenticated and an
    /// unsupported effort is refused, never clamped. An omitted field keeps the
    /// member's current setting.
    async fn update(
        &self,
        agent: &AgentId,
        model: Option<String>,
        reasoning_effort: Option<String>,
    ) -> Result<ChildProfile, String>;
}

#[derive(Debug, Deserialize)]
struct SpawnArgs {
    agents: Vec<SpawnSpec>,
}

#[derive(Debug, Deserialize)]
struct SpawnSpec {
    #[serde(default = "default_role")]
    role: String,
    prompt: String,
    #[serde(default)]
    isolation: Option<String>,
    /// A canonical `route:model-id` pin. Omitted inherits the parent's live
    /// model and billing route.
    #[serde(default)]
    model: Option<String>,
    /// A reasoning level. Omitted inherits the parent's live effort.
    #[serde(default)]
    reasoning_effort: Option<String>,
    /// An extra system-prompt section, appended after every inherited part.
    #[serde(default)]
    system_prompt: Option<String>,
    /// The member's public name, unique among the members that are not removed.
    ///
    /// `None` leaves the member addressable only by its id.
    #[serde(default)]
    name: Option<String>,
    /// How many numbered members one entry starts, named `name-1..name-N`.
    ///
    /// `None` starts the single member `name` describes. A count requires a
    /// name, because the members it starts are addressed as a group.
    #[serde(default)]
    count: Option<u32>,
    /// How this child's tools combine with the role's effective list. Omitted
    /// keeps the role's list, `[]` starts the child with no tools, a plain list
    /// replaces the role's list, and `+name`/`-name` entries edit it.
    #[serde(default)]
    tools: Option<Vec<String>>,
    /// The public brief posted to the swarm board when the child joins.
    ///
    /// Omitted means the board carries the first paragraph of `prompt`.
    #[serde(default)]
    brief: Option<String>,
    /// Whether this child joins the active swarm. Omitted means it does;
    /// `false` keeps it a plain child with no board.
    #[serde(default)]
    swarm: Option<bool>,
}

fn default_role() -> String {
    "general".to_owned()
}

/// The most members one `count` may expand to.
///
/// A group is a swarm-sized unit of work, not a fleet: eight members is more
/// than the concurrency cap can run at once, so the rest queue.
const MAX_GROUP: u32 = 8;

/// What one address in a `spawn_agents` batch names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AddressKind {
    Member,
    Group,
}

/// One batch entry after `count` expanded it into members.
struct ExpandedSpec<'a> {
    spec: &'a SpawnSpec,
    /// The member's name, when the entry named one (or `count` numbered it).
    name: Option<String>,
    /// The group a numbered entry belongs to.
    group: Option<String>,
}

/// Read the batch's `name` and `count` into the members it starts.
///
/// Every name is validated here, before any side effect: a spawn that would
/// take a malformed or reserved name must not create a worktree first.
fn expand_specs(specs: &[SpawnSpec]) -> Result<Vec<ExpandedSpec<'_>>, ToolError> {
    let mut expanded = Vec::new();

    for spec in specs {
        match spec.count {
            None => {
                if let Some(name) = &spec.name {
                    validate_member_name(name).map_err(ToolError::InvalidArguments)?;
                }

                expanded.push(ExpandedSpec {
                    spec,
                    name: spec.name.clone(),
                    group: None,
                });
            }
            Some(count) => {
                let Some(name) = spec.name.clone() else {
                    return Err(ToolError::InvalidArguments(
                        "a spawn entry needs a `name` to expand `count` into numbered members"
                            .to_owned(),
                    ));
                };

                // The group is an address too (`@worker`), so it follows the
                // same rules as a member name.
                validate_member_name(&name).map_err(ToolError::InvalidArguments)?;

                if !(1..=MAX_GROUP).contains(&count) {
                    return Err(ToolError::InvalidArguments(format!(
                        "`count` must be between 1 and {MAX_GROUP}; `{count}` was given"
                    )));
                }

                for index in 1..=count {
                    let member = format!("{name}-{index}");

                    validate_member_name(&member).map_err(ToolError::InvalidArguments)?;

                    expanded.push(ExpandedSpec {
                        spec,
                        name: Some(member),
                        group: Some(name.clone()),
                    });
                }
            }
        }
    }

    Ok(expanded)
}

/// The `role` description, with the built-in roles this build ships.
///
/// Derived from the catalog so a role can never be installed without being
/// advertised to the model.
fn role_description() -> String {
    let builtin = dx_core::BUILTIN_ROLES
        .iter()
        .map(|role| format!("{} ({})", role.name, role.purpose))
        .collect::<Vec<_>>()
        .join("; ");

    format!(
        "Role name. Defaults to general. Built in: {builtin}. A role the configuration defines \
         under the same name replaces the built-in one."
    )
}

/// The role whose default isolation a live swarm raises.
///
/// A verifier checks the assembled result, which only exists on the swarm's
/// integration branch: running it in the user's checkout would verify code the
/// swarm did not produce. `BUILTIN_ROLES` cannot say this itself, because a
/// verifier outside a swarm has no integration branch to run in.
const VERIFIER_ROLE: &str = "verifier";

/// Resolve a spec's isolation: an explicit mode, else the role's default.
///
/// Both the gate's plan-mode rule and `execute` use this, so the isolation a
/// call is denied for is the isolation that would have run. `swarm` says whether
/// a swarm is live, which is what makes the verifier default meaningful.
fn isolation_for(
    spec: &SpawnSpec,
    role: &RoleProfile,
    swarm: bool,
) -> Result<Isolation, ToolError> {
    match spec.isolation.as_deref() {
        Some(raw) => Isolation::parse(raw).ok_or_else(|| {
            ToolError::InvalidArguments(format!(
                "`{raw}` is not an isolation mode; use shared, worktree, or integration"
            ))
        }),
        None => {
            let by_role = role.isolation.unwrap_or_default();

            match (swarm, spec.role.as_str(), by_role) {
                // A verifier in a swarm reviews the integration branch itself.
                // A role or a call that names a worktree isolation of its own
                // keeps it: only the shared default is raised.
                (true, VERIFIER_ROLE, Isolation::Shared) => Ok(Isolation::Integration),
                _ => Ok(by_role),
            }
        }
    }
}

/// One child of the batch that started, as the report line describes it.
struct StartedChild {
    id: AgentId,
    name: Option<String>,
    worktree: Option<Worktree>,
    isolation: Isolation,
    role: String,
    model: String,
    /// The billing route the child is pinned to, when the spec named one.
    route: Option<String>,
    /// Waiting behind the concurrency cap when the batch returned.
    queued: bool,
}

/// Start one or more child agents without waiting for them.
pub struct SpawnAgentsTool {
    spawner: Arc<dyn AgentSpawner>,
}

impl std::fmt::Debug for SpawnAgentsTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpawnAgentsTool").finish_non_exhaustive()
    }
}

impl SpawnAgentsTool {
    /// The most members one call may start, counted after `count` expansion.
    ///
    /// A group expands into as many members as it asked for, so the cap is on
    /// the members a call starts rather than on the entries it lists.
    pub const MAX_BATCH: usize = 8;

    pub fn new(spawner: Arc<dyn AgentSpawner>) -> Self {
        Self { spawner }
    }
}

/// The attempted agent count and explicit member names from a spawn batch's
/// structured arguments.
pub fn spawn_agents_details(arguments: Option<&serde_json::Value>) -> (usize, Vec<String>) {
    let Some(arguments) = arguments else {
        return (0, Vec::new());
    };
    let Some(agents) = arguments
        .get("agents")
        .and_then(serde_json::Value::as_array)
    else {
        return (0, Vec::new());
    };

    let mut total = 0u64;
    let mut names = Vec::new();

    for agent in agents {
        let count = agent
            .get("count")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(1);

        total = total.saturating_add(count);

        if count == 1
            && let Some(name) = agent
                .get("name")
                .and_then(serde_json::Value::as_str)
                .filter(|name| !name.is_empty())
        {
            names.push(name.to_owned());
        }
    }

    (usize::try_from(total).unwrap_or(usize::MAX), names)
}

/// Attach the attempted agent count of a spawn batch to its display facts.
///
/// Producer facts stay authoritative; legacy rows without them fill what the
/// structured arguments still carry.
pub fn attach_spawn_facts(
    tool: &str,
    arguments: Option<&serde_json::Value>,
    facts: Option<ToolDisplayFacts>,
) -> Option<ToolDisplayFacts> {
    if tool != SpawnAgentsTool::META.name {
        return facts;
    }

    let (count, names) = spawn_agents_details(arguments);

    if count == 0 && names.is_empty() {
        return facts;
    }

    let mut facts = facts.unwrap_or_default();

    if facts.agents.is_none() && count > 0 {
        facts.agents = Some(u32::try_from(count).unwrap_or(u32::MAX));
    }

    if facts.agent_names.is_empty() {
        facts.agent_names = names.into_boxed_slice();
    }

    Some(facts)
}

impl BuiltinTool for SpawnAgentsTool {
    const META: ToolMetadata = ToolMetadata {
        name: "spawn_agents",
        label: "Spawn agents",
        action: Some(&ToolAction::Spawn),
        guidance: None,
        log_name: true,
    };
}

#[async_trait]
impl Tool for SpawnAgentsTool {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        Some(&Self::META)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Self::META.name.to_owned(),
            description: "Start one or more child agents to work in parallel. This returns \
                          immediately with their ids; it does not wait for them. Each child has its \
                          own context, so verbose work it does never enters your conversation. A \
                          member runs its first turn now, reports when the turn ends, and then \
                          sleeps until you steer it; a spawn beyond the concurrency limit waits \
                          in the queue. Give a member a `name` to address it later by name, or a \
                          `name` and `count` to start a numbered group. Use agent_status to see \
                          what they are doing and agent_wait to block until they report. Use \
                          isolation \"worktree\" for a child that writes files, so it cannot \
                          disturb your working tree; its work stays in its own worktree and branch \
                          and is never merged for you. While a swarm is active, every worktree \
                          member is cut from the swarm's integration branch and lands finished work \
                          on it with swarm_land, and isolation \"integration\" runs a member inside \
                          that integration worktree itself, which is how a verifier reviews the \
                          assembled branch. Use \"shared\" for a child that only reads or runs \
                          tests."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "agents": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": SpawnAgentsTool::MAX_BATCH,
                        "description": "The children to start, in order",
                        "items": {
                            "type": "object",
                            "properties": {
                                "role": {
                                    "type": "string",
                                    "description": role_description()
                                },
                                "prompt": {
                                    "type": "string",
                                    "description": "The complete task for the child. It does not see your conversation, so inline everything it needs."
                                },
                                "isolation": {
                                    "type": "string",
                                    "enum": ["shared", "worktree", "integration"],
                                    "description": "shared (default) edits the real tree; worktree gives the child its own checkout, cut from the swarm integration branch for members and from committed HEAD otherwise, excluding parent edits; integration runs the member inside the swarm's integration worktree itself, for a read-only checker that must see the assembled branch, and only works while a swarm is active"
                                },
                                "model": {
                                    "type": "string",
                                    "description": "Model pin in route:model-id form, such as openrouter:vendor/model. Omit to inherit your model and billing route."
                                },
                                "reasoning_effort": {
                                    "type": "string",
                                    // One source with `ReasoningEffort::parse`: a
                                    // level advertised here is a level accepted.
                                    "enum": ReasoningEffort::ALL
                                        .iter()
                                        .map(|level| level.label())
                                        .collect::<Vec<_>>(),
                                    "description": "Reasoning level for this child. Omit to inherit yours. The child refuses a level its model does not offer."
                                },
                                "system_prompt": {
                                    "type": "string",
                                    "description": "An extra system-prompt section for this child, added after the inherited instructions. The prompt stays its complete first message."
                                },
                                "name": {
                                    "type": "string",
                                    "description": "Give each member a descriptive public name, unique among the members that are not removed: 1 to 24 characters, starting with a lowercase letter, then lowercase letters, digits, or `-`. Reserved: all, user, coordinator, dx. With `count`, the members are named name-1..name-N."
                                },
                                "count": {
                                    "type": "integer",
                                    "minimum": 1,
                                    "maximum": MAX_GROUP,
                                    "description": "Start this many members named name-1..name-N as one group instead of a single member. Requires `name`."
                                },
                                "tools": {
                                    "type": "array",
                                    "items": { "type": "string" },
                                    "description": "Tools for this child, applied to the role's tool list. Omit to use the role's list unchanged; [] gives the child no tools. A plain list replaces the role's list with the eligible tools it names, while a list of \"+name\"/\"-name\" entries adds to and removes from it, such as [\"-bash\"]. A child can never gain a tool you lack."
                                },
                                "brief": {
                                    "type": "string",
                                    "description": "The public brief the swarm board carries for this member: what it owns, what it must not touch, and what done means. Omit to use the first paragraph of the prompt."
                                },
                                "swarm": {
                                    "type": "boolean",
                                    "description": "Whether this member joins the active swarm and gets the board tools. Default true while a swarm is active; false keeps it a plain child."
                                }
                            },
                            "required": ["prompt"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["agents"],
                "additionalProperties": false
            }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::Control
    }

    fn plan_mode_denial(&self, call: &ToolCall) -> Option<String> {
        let args: SpawnArgs = serde_json::from_value(call.arguments.clone()).ok()?;

        let swarm = self.spawner.active_swarm().is_some();

        for spec in &args.agents {
            // An unknown role or a bad isolation string is `execute`'s report,
            // not a plan-mode rule.
            let role = self.spawner.role(&spec.role)?;
            let isolation = isolation_for(spec, &role, swarm).ok()?;

            if isolation.is_worktree() {
                let what = match isolation {
                    Isolation::Integration => "the swarm's integration branch",
                    _ => "the repository",
                };

                return Some(format!(
                    "plan mode cannot create a worktree for `{}`: `git worktree add` mutates \
                     {what}; use isolation \"shared\" or leave plan mode",
                    spec.role
                ));
            }
        }

        None
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: SpawnArgs = serde_json::from_value(call.arguments.clone())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;

        if args.agents.is_empty() {
            return Err(ToolError::InvalidArguments(
                "spawn_agents needs at least one agent".to_owned(),
            ));
        }

        // `count` turns one entry into a numbered group, and the cap is on the
        // members a call starts, not on the entries it lists.
        let expanded = expand_specs(&args.agents)?;

        if expanded.len() > Self::MAX_BATCH {
            return Err(ToolError::InvalidArguments(format!(
                "spawn_agents accepts at most {} agents at once; {} were given",
                Self::MAX_BATCH,
                expanded.len()
            )));
        }

        let registry = self.spawner.registry();

        // A name or a group that is taken, or that the same batch takes twice,
        // is refused before anything is allocated: the second member would start
        // without the name its caller asked for. A group is an address in the
        // same space as a member name (`resolve` prefers the name), so both are
        // checked here or `@group` can be silently shadowed.
        let mut addresses: std::collections::BTreeMap<String, AddressKind> =
            std::collections::BTreeMap::new();
        let mut register = |address: &str, kind: AddressKind| -> Result<(), ToolError> {
            if let Some(previous) = addresses.insert(address.to_owned(), kind) {
                let message = match previous == kind {
                    true => match kind {
                        AddressKind::Member => format!(
                            "`{address}` names two members in this batch; every name must be unique"
                        ),
                        AddressKind::Group => format!(
                            "`{address}` names two groups in this batch; every group must be unique"
                        ),
                    },
                    false => format!(
                        "`{address}` is both a member name and a group name in this batch; an \
                         address must mean one member or one group"
                    ),
                };

                return Err(ToolError::InvalidArguments(message));
            }

            if registry.resolve(address).is_ok() {
                return Err(ToolError::InvalidArguments(format!(
                    "`{address}` is already an address in this session (a member or a group); \
                     choose another name"
                )));
            }

            Ok(())
        };

        // One group per `count` entry: every member it expanded carries the
        // same group, so it is checked once.
        for spec in &args.agents {
            if spec.count.is_some()
                && let Some(group) = &spec.name
            {
                register(group, AddressKind::Group)?;
            }
        }

        for entry in &expanded {
            if let Some(name) = &entry.name {
                register(name, AddressKind::Member)?;
            }
        }

        // Validate the whole batch before any side effect: a refused spec must
        // not leave a worktree or a half-started batch behind.
        let mut prepared = Vec::with_capacity(expanded.len());

        // Membership is decided once per batch: every entry that does not opt
        // out joins the swarm that is active now. Read before the loop, because
        // an integration spawn is refused without one.
        let active_swarm = self.spawner.active_swarm();

        for entry in &expanded {
            let spec = entry.spec;

            if spec.prompt.trim().is_empty() {
                return Err(ToolError::InvalidArguments(
                    "every spawned agent needs a prompt".to_owned(),
                ));
            }

            let role_profile = self.spawner.role(&spec.role).ok_or_else(|| {
                ToolError::InvalidArguments(format!(
                    "unknown role `{}`; configure it under [agents.roles.{}] or omit role to \
                     use `general`",
                    spec.role, spec.role
                ))
            })?;

            let isolation = isolation_for(spec, &role_profile, active_swarm.is_some())?;

            // An integration member lands on the swarm's branch, so there has to
            // be one: the spawn is refused here, before any id or worktree
            // exists.
            if isolation == Isolation::Integration
                && (!spec.swarm.unwrap_or(true) || active_swarm.is_none())
            {
                return Err(ToolError::InvalidArguments(
                    "isolation \"integration\" needs an active swarm and a member that joins \
                     it; start one with /swarm start <task>, or use isolation \"worktree\""
                        .to_owned(),
                ));
            }

            let tools = match &spec.tools {
                Some(entries) => Some(
                    ToolSelection::parse(entries)
                        .map_err(|error| ToolError::InvalidArguments(format!("tools: {error}")))?,
                ),
                None => None,
            };

            // The model and reasoning level are resolved here, for every entry,
            // before the batch allocates an id or creates anything.
            let profile = self
                .spawner
                .preflight(&SpawnSelection {
                    model: spec.model.clone(),
                    reasoning_effort: spec.reasoning_effort.clone(),
                    parent: ctx.spawn.clone(),
                })
                .map_err(ToolError::InvalidArguments)?;
            let system_prompt = spec
                .system_prompt
                .clone()
                .filter(|section| !section.trim().is_empty());

            prepared.push((
                entry.name.clone(),
                entry.group.clone(),
                isolation,
                profile,
                system_prompt,
                tools,
            ));
        }

        // Capacity is checked for the whole batch first, so a batch that cannot
        // fit starts nothing instead of half-starting.
        registry
            .check_capacity(prepared.len())
            .map_err(ToolError::Failed)?;

        let mut started: Vec<StartedChild> = Vec::new();
        let mut failure = None;

        for (entry, (name, group, isolation, profile, system_prompt, tools)) in
            expanded.iter().zip(prepared)
        {
            let spec = entry.spec;
            let id = match self.spawner.allocate(isolation).await {
                Ok(id) => id,
                Err(error) => {
                    failure = Some(format!("could not allocate an agent id: {error}"));
                    break;
                }
            };
            // Membership is decided before the worktree: a member's checkout
            // comes from the swarm's branch, not from HEAD.
            let joins = spec.swarm.unwrap_or(true) && active_swarm.is_some();
            let worktree = match isolation {
                Isolation::Shared => None,
                // A member of a live swarm works on the swarm's branch, which
                // only the spawner can create: it makes the integration worktree
                // once and cuts this member from its tip, so a refused swarm
                // leaves nothing behind. A lone worktree child is cut here, from
                // the repository's HEAD.
                Isolation::Worktree if joins => None,
                Isolation::Worktree => match self.spawner.worktrees().create(&id).await {
                    Ok(tree) => Some(tree),
                    Err(error) => {
                        failure = Some(format!("could not start {id}: {error}"));
                        break;
                    }
                },
                // An integration member runs inside the integration worktree
                // itself, which the spawner hands over.
                Isolation::Integration => None,
            };
            // The profile was pinned by the preflight, so a child keeps the
            // model, window, budget, capabilities, and reasoning level the
            // batch resolved even if the parent switches later.
            let request_profile = profile.clone();
            let request = SpawnRequest {
                id: id.clone(),
                role: spec.role.clone(),
                prompt: spec.prompt.clone(),
                swarm: active_swarm.clone().filter(|_| joins),
                brief: spec.brief.clone().filter(|_| joins),
                system_prompt,
                isolation,
                tools,
                profile,
                mode: ctx.mode,
                // The spawner pins the session before the child task starts; a
                // tool has no view of the session binding.
                session_id: String::new(),
                worktree: worktree.clone(),
                name,
                group,
            };

            if let Err(message) = self.spawner.start(request).await {
                failure = Some(format!("could not start {id}: {message}"));
                break;
            }

            // The spawner created the integration member's worktree, so the
            // report line reads the roster the member was registered with
            // rather than what this call created.
            let worktree = registry
                .snapshots_of(std::slice::from_ref(&id))
                .first()
                .and_then(|snapshot| snapshot.worktree.clone())
                .or(worktree);

            // A spawn beyond the concurrency cap is accepted and queued, so the
            // line has to say so rather than claim the member is running.
            let queued = registry
                .snapshots_of(std::slice::from_ref(&id))
                .first()
                .is_some_and(|snapshot| snapshot.queued);

            started.push(StartedChild {
                id,
                name: entry.name.clone(),
                worktree,
                isolation,
                role: spec.role.clone(),
                model: request_profile.model.clone(),
                route: request_profile.route.clone(),
                queued,
            });
        }

        if started.is_empty()
            && let Some(failure) = failure
        {
            return Err(ToolError::Failed(failure));
        }

        let lines = started
            .iter()
            .map(|child| {
                let StartedChild {
                    id,
                    name,
                    worktree,
                    isolation,
                    role,
                    model,
                    route,
                    queued,
                } = child;
                let mut line = format!("{id}");

                if let Some(name) = name {
                    line.push_str(&format!(" @{name}"));
                }

                line.push_str(&format!(
                    " started: role {role}, isolation {}, model {model}",
                    isolation.as_str()
                ));

                if let Some(route) = route {
                    line.push_str(&format!(" on {route}"));
                }

                if let Some(worktree) = worktree {
                    if worktree.branch.is_some() {
                        line.push_str(&format!(
                            ", worktree {} on branch {}",
                            worktree.path.display(),
                            worktree.branch.as_deref().unwrap_or_default()
                        ));
                    }

                    line.push_str(", parent local changes not copied");
                    if !worktree.ignored_paths.is_empty() {
                        line.push_str(&format!(
                            ", ignored paths not copied: {}",
                            summarize(&worktree.ignored_paths, 5)
                        ));
                    }
                }

                if *queued {
                    line.push_str(", queued");
                }

                line
            })
            .collect::<Vec<_>>()
            .join("\n");
        let failure = failure
            .map(|failure| {
                format!("\n\n{failure}\nThe batch stopped after the agents above started.")
            })
            .unwrap_or_default();

        let ids = started
            .iter()
            .map(|child| child.id.as_str().to_owned())
            .collect::<Vec<_>>();
        let agent_names = started
            .iter()
            .filter_map(|child| child.name.clone())
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let facts = ToolDisplayFacts {
            agents: Some(u32::try_from(expanded.len()).unwrap_or(u32::MAX)),
            agent_names,
            ..ToolDisplayFacts::default()
        };

        Ok(ToolOutput {
            content: format!(
                "{lines}{failure}\n\nMembers run their first turn now; a queued one starts when a \
                 slot frees. Keep working, or use agent_wait to block until some report. Each \
                 member reports at the end of every turn and then sleeps; steer it with \
                 agent_steer to give it more work."
            ),
            truncated: false,
            metadata: Some(json!({ "agents": ids })),
            images: Vec::new(),
            facts: Some(facts),
        })
    }
}

/// A bounded list of path names for one report line.
fn summarize(paths: &[String], limit: usize) -> String {
    let shown = paths
        .iter()
        .take(limit)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    let more = paths.len().saturating_sub(limit);

    match more {
        0 => shown,
        extra => format!("{shown} and {extra} more"),
    }
}

#[derive(Debug, Deserialize)]
struct AgentsArgs {
    #[serde(default)]
    agents: Vec<String>,
    /// Milliseconds to wait.
    ///
    /// Absent uses a bounded default; zero waits indefinitely. An unbounded
    /// default would leave a turn with no way back except cancelling it.
    #[serde(default)]
    timeout_ms: Option<u64>,
}

fn render_report(report: &AgentReport) -> String {
    report.render()
}

/// Why the per-member tools are withheld: this session started no child yet.
const NO_CHILDREN: &str = "no child agents in this session";

/// Whether this session has a member the per-member tools can address.
///
/// `spawn_agents` stays static: it is how the first child comes to exist.
fn agent_availability(registry: &AgentRegistry) -> Availability {
    if registry.has_members() {
        Availability::Offered
    } else {
        Availability::Unavailable(NO_CHILDREN.to_owned())
    }
}

/// The members one `agents` list addresses: ids, names, or groups.
///
/// Every entry is resolved before anything is done with the list, so a call
/// that names an unknown member changes nothing.
fn resolve_all(registry: &AgentRegistry, entries: &[String]) -> Result<Vec<AgentId>, ToolError> {
    let mut ids = Vec::new();

    for entry in entries {
        let raw = entry.trim();

        if raw.is_empty() {
            return Err(ToolError::InvalidArguments(
                "an agent id or name cannot be empty".to_owned(),
            ));
        }

        for id in registry.resolve(raw).map_err(ToolError::Failed)? {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }

    Ok(ids)
}

/// The one member an `agent` field addresses.
///
/// A group of more than one member is refused with the members it names: the
/// caller has to pick one, because a steer or a model change applies to one
/// member.
fn resolve_single(registry: &AgentRegistry, raw: &str, verb: &str) -> Result<AgentId, ToolError> {
    let raw = raw.trim();

    // An exact id is left to the registry's own state checks: a removed or
    // failed member is refused with the reason that applies to it, not with
    // "no agent named", which reads like a typo.
    let exact = AgentId::new(raw);

    if registry.turns(&exact).is_some() {
        return Ok(exact);
    }

    let matches = registry.resolve(raw).map_err(ToolError::Failed)?;

    if let [only] = matches.as_slice() {
        return Ok(only.clone());
    }

    let names = registry
        .snapshots_of(&matches)
        .into_iter()
        .map(|snapshot| snapshot.name.unwrap_or_else(|| snapshot.id.to_string()))
        .collect::<Vec<_>>()
        .join(", ");

    Err(ToolError::Failed(format!(
        "`{raw}` names {} agents; {verb} them one at a time: {names}",
        matches.len()
    )))
}

/// How one member is named back to the model: `a3`, or `a3 (worker-1)`.
fn member_label(registry: &AgentRegistry, agent: &AgentId) -> String {
    match registry
        .snapshots_of(std::slice::from_ref(agent))
        .first()
        .and_then(|snapshot| snapshot.name.clone())
    {
        Some(name) => format!("`{agent}` ({name})"),
        None => format!("`{agent}`"),
    }
}

/// Block until a named child reports, or a board post arrives for the caller.
pub struct AgentWaitTool {
    spawner: Arc<dyn AgentSpawner>,
    /// The swarm's board, when the session has one. A post mentioning the
    /// coordinator ends the wait exactly like a member's report does: otherwise
    /// a coordinator that blocks here cannot be reached by the question it is
    /// waiting for.
    board: Option<Arc<dyn SwarmBoard>>,
}

impl std::fmt::Debug for AgentWaitTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentWaitTool").finish_non_exhaustive()
    }
}

impl AgentWaitTool {
    /// How long an unspecified wait lasts before reporting progress.
    ///
    /// Bounded on purpose: a wait with no deadline is a turn that cannot end
    /// except by cancellation, which is the worst state to put a person in.
    pub const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

    pub fn new(spawner: Arc<dyn AgentSpawner>) -> Self {
        Self {
            spawner,
            board: None,
        }
    }

    /// Also wait on the swarm's board, so a post mentioning the coordinator ends
    /// the wait with the members still working.
    pub fn with_board(mut self, board: Arc<dyn SwarmBoard>) -> Self {
        self.board = Some(board);

        self
    }
}

/// Marks the coordinator as blocked in `agent_wait` for as long as it lives.
///
/// The mark is dropped with the tool call, so a cancelled wait leaves the swarm
/// reading as a coordinator mid-turn again instead of a coordinator waiting.
struct RootWaiting(Option<Arc<dyn SwarmBoard>>);

impl RootWaiting {
    fn mark(board: &Option<Arc<dyn SwarmBoard>>) -> Self {
        if let Some(board) = board {
            board.note_root_waiting(true);
        }

        Self(board.clone())
    }
}

impl Drop for RootWaiting {
    fn drop(&mut self) {
        if let Some(board) = &self.0 {
            board.note_root_waiting(false);
        }
    }
}

impl BuiltinTool for AgentWaitTool {
    const META: ToolMetadata = ToolMetadata {
        name: "agent_wait",
        label: "Wait for agents",
        action: Some(&ToolAction::AgentWait),
        guidance: Some((
            140,
            "Wait until the named members report, then return their reports",
        )),
        log_name: false,
    };
}

#[async_trait]
impl Tool for AgentWaitTool {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        Some(&Self::META)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Self::META.name.to_owned(),
            description: "Wait until a member you name reports, then return its report. Use it \
                          when your next step depends on what that member produced. The wait ends \
                          with the first report, not the last: members that are still working are \
                          listed, so you can go back to your own work. A member that is already \
                          idle returns its latest report immediately, and a report is never \
                          returned twice. In a swarm the wait also ends when a board post \
                          mentioning @coordinator arrives, and those posts are returned with it."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "agents": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Member ids, names, or groups to wait for. Omit to wait for every member."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "description": "Give up after this many milliseconds and report what is still working. Defaults to 120000; 0 waits indefinitely"
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    fn availability(&self, _caller: &AgentId) -> Availability {
        agent_availability(&self.spawner.registry())
    }

    async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: AgentsArgs = serde_json::from_value(call.arguments.clone())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        let registry = self.spawner.registry();

        // Omitted names every member that is still one. A named entry may be an
        // id, a name, or a group, and a name that resolves to nothing is an
        // error rather than a silent no-op.
        let wanted = match args.agents.is_empty() {
            true => registry
                .snapshots()
                .into_iter()
                .filter(|snapshot| !snapshot.status.is_removed())
                .map(|snapshot| snapshot.id)
                .collect::<Vec<_>>(),
            false => resolve_all(&registry, &args.agents)?,
        };

        let timeout = match args.timeout_ms {
            Some(0) => None,
            Some(ms) => Some(std::time::Duration::from_millis(ms)),
            None => Some(AgentWaitTool::DEFAULT_TIMEOUT),
        };

        // A post that was already waiting is handed over at once, like a report
        // of a member that owes nothing: the caller has work to do on it.
        let board = self
            .board
            .clone()
            .filter(|board| board.active_name().is_some());

        // A coordinator blocked here is waiting for a report or a post, and the
        // watchdog's own post is one of them: the wait is marked on the board for
        // as long as it lasts, and the guard takes the mark off when the tool
        // returns or the call is cancelled.
        let _waiting = RootWaiting::mark(&board);

        // The ticket is read before the posts: a post that lands in between is
        // then either inside the take or newer than the ticket, so none is left
        // waiting behind a version that already counted it.
        let mut version = board.as_ref().map_or(0, |board| board.version());
        let mut posts = match &board {
            Some(board) => board.take_coordinator_posts().await,
            None => Vec::new(),
        };

        // The turn counts are read before the pending set for the same reason: a
        // report that lands in between is then either still a change to wait
        // for or already in `done`. A member that owes nothing at call time
        // already has a report to read; only the ones still working (or queued)
        // have a next report to wait for.
        let counted = wanted
            .iter()
            .map(|id| (id.clone(), registry.turns(id).unwrap_or_default()))
            .collect::<Vec<_>>();
        let outstanding = registry.pending(&wanted);
        let seen = counted
            .into_iter()
            .filter(|(id, _)| outstanding.contains(id))
            .collect::<Vec<_>>();

        if posts.is_empty() && !outstanding.is_empty() {
            // Whichever comes first ends the wait: the first outstanding member
            // that reports, a board post for the coordinator, or the deadline.
            // A wake that does neither (a post for other readers) waits again
            // under the same deadline.
            let deadline = timeout.map(|limit| tokio::time::Instant::now() + limit);

            loop {
                let reported = registry.wait_for_report(&seen, None);
                let posted = async {
                    match &board {
                        Some(board) => board.wait_for_post(version).await,
                        None => std::future::pending::<()>().await,
                    }
                };
                let wait = async {
                    tokio::select! {
                        _ = reported => {}
                        _ = posted => {}
                    }
                };

                let expired = match deadline {
                    Some(deadline) => tokio::time::timeout_at(deadline, wait).await.is_err(),
                    None => {
                        wait.await;

                        false
                    }
                };

                if expired {
                    break;
                }

                if let Some(board) = &board {
                    version = board.version();
                    posts = board.take_coordinator_posts().await;
                }

                if !posts.is_empty() || registry.any_reported(&seen) {
                    break;
                }
            }
        }

        // Whoever owes nothing any more, or finished a turn since the wait
        // began, has a report to return; the rest is what is still working. A
        // member that reported and started its next turn at once is both.
        let running = registry.pending(&wanted);
        let reported = seen
            .iter()
            .filter(|(id, turns)| registry.turns(id).is_some_and(|now| now > *turns))
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        let done = wanted
            .iter()
            .filter(|id| !running.contains(id) || reported.contains(id))
            .cloned()
            .collect::<Vec<_>>();

        // A wait that ended on a board post has nothing to report when every
        // named member is still working, and `reports` reads an empty list as
        // "every member": that would hand over the report of a turn from before
        // the wait, and drop the notice that still owes it.
        let reports = match done.is_empty() {
            true => Vec::new(),
            false => registry.reports(&done),
        };

        // The reports and posts below are the model's copy. Drop their notices
        // so the same content cannot also start a paid turn at the next
        // boundary; the board's read cursor moved with the posts.
        let returned = reports
            .iter()
            .map(|report| report.agent.clone())
            .collect::<Vec<_>>();

        registry.consume_notices(&AgentId::root(), &returned);

        if reports.is_empty() && running.is_empty() && posts.is_empty() {
            return Ok(ToolOutput::text(match args.agents.is_empty() {
                true => "no child agents have been started in this session",
                false => "those agents have not produced a report",
            }));
        }

        let mut sections = reports.iter().map(render_report).collect::<Vec<_>>();

        if !posts.is_empty() {
            let swarm = board
                .as_ref()
                .and_then(|board| board.active_name())
                .unwrap_or_default();
            let references: Vec<&Post> = posts.iter().collect();

            sections.push(format!(
                "{} board post{} for @coordinator:\n{}",
                posts.len(),
                if posts.len() == 1 { "" } else { "s" },
                render_notice(&swarm, &references)
            ));
        }

        if !running.is_empty() {
            sections.push(format!(
                "still working: {}",
                running
                    .iter()
                    .map(AgentId::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }

        let truncated = sections.iter().any(|section| section.len() > 8_000);

        Ok(ToolOutput {
            content: sections.join("\n\n"),
            truncated,
            metadata: Some(json!({
                "finished": reports.len(),
                "running": running.iter().map(AgentId::as_str).collect::<Vec<_>>(),
                "board_posts": posts.iter().map(|post| post.id).collect::<Vec<_>>(),
            })),
            images: Vec::new(),
            facts: None,
        })
    }
}

/// Report what children are doing without waiting.
pub struct AgentStatusTool {
    spawner: Arc<dyn AgentSpawner>,
}

impl std::fmt::Debug for AgentStatusTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentStatusTool").finish_non_exhaustive()
    }
}

impl AgentStatusTool {
    pub fn new(spawner: Arc<dyn AgentSpawner>) -> Self {
        Self { spawner }
    }
}

impl BuiltinTool for AgentStatusTool {
    const META: ToolMetadata = ToolMetadata {
        name: "agent_status",
        label: "Agent status",
        action: Some(&ToolAction::AgentStatus),
        guidance: Some((150, "Report what members are doing without waiting")),
        log_name: false,
    };
}

#[async_trait]
impl Tool for AgentStatusTool {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        Some(&Self::META)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Self::META.name.to_owned(),
            description:
                "Report what child agents are doing without waiting: state, role, elapsed \
                          time, steps taken, and worktree. Finished agents keep their last report, \
                          so this is also how you re-read a report you already dismissed."
                    .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "agents": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Agent ids to report on. Omit to report on every child."
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    fn availability(&self, _caller: &AgentId) -> Availability {
        agent_availability(&self.spawner.registry())
    }

    async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: AgentsArgs = serde_json::from_value(call.arguments.clone())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        let registry = self.spawner.registry();
        let wanted = match args.agents.is_empty() {
            true => Vec::new(),
            false => resolve_all(&registry, &args.agents)?,
        };
        let mut snapshots = registry.snapshots_of(&wanted);
        if wanted.is_empty() {
            snapshots.retain(|snapshot| !snapshot.status.is_removed());
        }

        if snapshots.is_empty() {
            return Ok(ToolOutput::text("no child agents in the live roster"));
        }

        let content = snapshots
            .iter()
            .map(|snapshot| {
                let name = match &snapshot.name {
                    Some(name) => format!(" @{name}"),
                    None => String::new(),
                };
                let mut line = format!(
                    "{}{name} {} {} {} turns {} {:.1}s {} step{}",
                    snapshot.id,
                    snapshot.status_label(),
                    snapshot.role,
                    snapshot.model,
                    snapshot.turns,
                    snapshot.elapsed.as_secs_f64(),
                    snapshot.steps,
                    if snapshot.steps == 1 { "" } else { "s" },
                );

                if let Some(worktree) = &snapshot.worktree {
                    line.push_str(&format!(
                        " worktree {} ({})",
                        worktree.path.display(),
                        worktree.branch.as_deref().unwrap_or("detached")
                    ));
                }

                line
            })
            .collect::<Vec<_>>()
            .join("\n");

        // A finished member's last steps and status are the useful part; the
        // report itself stays available through agent_wait.
        let content = match snapshots
            .iter()
            .find(|snapshot| snapshot.status == ChildStatus::Sleeping)
        {
            Some(_) => format!("{content}\n\nuse agent_wait to read the finished reports"),
            None => content,
        };

        Ok(ToolOutput {
            content,
            truncated: false,
            metadata: Some(json!({
                "working": registry.working(),
            })),
            images: Vec::new(),
            facts: None,
        })
    }
}

#[derive(Debug, Deserialize)]
struct SteerArgs {
    agent: String,
    message: String,
}

/// Wake a member with a message without waiting for it.
pub struct AgentSteerTool {
    spawner: Arc<dyn AgentSpawner>,
}

impl std::fmt::Debug for AgentSteerTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentSteerTool").finish_non_exhaustive()
    }
}

impl AgentSteerTool {
    pub fn new(spawner: Arc<dyn AgentSpawner>) -> Self {
        Self { spawner }
    }
}

impl BuiltinTool for AgentSteerTool {
    const META: ToolMetadata = ToolMetadata {
        name: "agent_steer",
        label: "Message agent",
        action: None,
        guidance: Some((
            110,
            "Wake a sleeping or paused member with a message, or pass it to a working one",
        )),
        log_name: false,
    };
}

#[async_trait]
impl Tool for AgentSteerTool {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        Some(&Self::META)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Self::META.name.to_owned(),
            description: "Wake a sleeping or paused member with a message and return \
                          immediately. A working member is handed the message in its running turn \
                          at its next step boundary. The member keeps its conversation; a removed \
                          or failed member cannot be woken."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "agent": {
                        "type": "string",
                        "description": "Member id or name. A group of more than one member is refused: name the member you mean."
                    },
                    "message": {
                        "type": "string",
                        "description": "The next task for this member. It does not see your conversation, so inline everything it needs."
                    }
                },
                "required": ["agent", "message"],
                "additionalProperties": false
            }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::Control
    }

    fn availability(&self, _caller: &AgentId) -> Availability {
        agent_availability(&self.spawner.registry())
    }

    async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: SteerArgs = serde_json::from_value(call.arguments.clone())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;

        if args.message.trim().is_empty() {
            return Err(ToolError::InvalidArguments(
                "agent_steer needs a message; a member cannot be woken with nothing to do"
                    .to_owned(),
            ));
        }

        let registry = self.spawner.registry();
        let agent = resolve_single(&registry, &args.agent, "steer")?;
        let label = member_label(&registry, &agent);
        let outcome = self
            .spawner
            .steer(&agent, args.message)
            .await
            .map_err(ToolError::Failed)?;

        let content = match outcome {
            WakeOutcome::Started => format!("{label} is working on your message."),
            WakeOutcome::Queued => {
                let working = registry.working();

                format!(
                    "`{agent}` is queued: {working} agent{} {} working (limit {}); it starts \
                     when a slot frees.",
                    if working == 1 { "" } else { "s" },
                    if working == 1 { "is" } else { "are" },
                    registry.limits().max_concurrent
                )
            }
            WakeOutcome::Buffered => {
                format!("`{agent}` is working; your message becomes its next turn's input.")
            }
            WakeOutcome::Steered => {
                format!(
                    "`{agent}` is working; your message reaches it at its next step, or as its \
                     next turn's input if this one is finishing."
                )
            }
        };

        Ok(ToolOutput {
            content,
            truncated: false,
            metadata: Some(json!({ "agent": agent.as_str() })),
            images: Vec::new(),
            facts: None,
        })
    }
}

#[derive(Debug, Deserialize)]
struct RemoveArgs {
    agents: Vec<String>,
}

/// Remove members permanently without deleting anything they produced.
pub struct AgentRemoveTool {
    spawner: Arc<dyn AgentSpawner>,
}

impl std::fmt::Debug for AgentRemoveTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentRemoveTool").finish_non_exhaustive()
    }
}

impl AgentRemoveTool {
    pub fn new(spawner: Arc<dyn AgentSpawner>) -> Self {
        Self { spawner }
    }
}

impl BuiltinTool for AgentRemoveTool {
    const META: ToolMetadata = ToolMetadata {
        name: "agent_remove",
        label: "Remove agents",
        action: Some(&ToolAction::AgentRemove),
        guidance: Some((
            120,
            "Remove members permanently; keep their worktrees and branches",
        )),
        log_name: false,
    };
}

#[async_trait]
impl Tool for AgentRemoveTool {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        Some(&Self::META)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Self::META.name.to_owned(),
            description: "Remove members permanently. A turn in flight is cancelled and its \
                          outcome is never replayed; the member's transcript, worktree, and branch \
                          stay on disk. Each entry may be an id, a name, or a group."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "agents": {
                        "type": "array",
                        "minItems": 1,
                        "items": { "type": "string" },
                        "description": "Members to remove: ids, names, or groups."
                    }
                },
                "required": ["agents"],
                "additionalProperties": false
            }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::Control
    }

    fn availability(&self, _caller: &AgentId) -> Availability {
        agent_availability(&self.spawner.registry())
    }

    async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: RemoveArgs = serde_json::from_value(call.arguments.clone())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;

        if args.agents.is_empty() {
            return Err(ToolError::InvalidArguments(
                "agent_remove needs at least one member".to_owned(),
            ));
        }

        let registry = self.spawner.registry();

        // Every entry is resolved before anything is removed, so a list with an
        // unknown member changes nothing.
        let ids = resolve_all(&registry, &args.agents)?;
        let snapshots = registry.snapshots_of(&ids);

        self.spawner.remove(&ids).await.map_err(ToolError::Failed)?;

        let listed = snapshots
            .iter()
            .map(|snapshot| match &snapshot.name {
                Some(name) => format!("{} ({name})", snapshot.id),
                None => snapshot.id.to_string(),
            })
            .collect::<Vec<_>>()
            .join(", ");
        let mut content = format!("removed {listed}\nTheir worktrees and branches were kept.");

        for snapshot in &snapshots {
            if let Some(worktree) = &snapshot.worktree {
                content.push_str(&format!(
                    "\n{} worktree {} ({})",
                    snapshot.id,
                    worktree.path.display(),
                    worktree.branch.as_deref().unwrap_or("detached")
                ));
            }
        }

        Ok(ToolOutput {
            content,
            truncated: false,
            metadata: Some(json!({
                "removed": snapshots.iter().map(|snapshot| snapshot.id.to_string()).collect::<Vec<_>>(),
            })),
            images: Vec::new(),
            facts: None,
        })
    }
}

#[derive(Debug, Deserialize)]
struct UpdateArgs {
    agent: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
}

/// Change the model a member runs its next turn on.
pub struct AgentUpdateTool {
    spawner: Arc<dyn AgentSpawner>,
}

impl std::fmt::Debug for AgentUpdateTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentUpdateTool").finish_non_exhaustive()
    }
}

impl AgentUpdateTool {
    pub fn new(spawner: Arc<dyn AgentSpawner>) -> Self {
        Self { spawner }
    }
}

impl BuiltinTool for AgentUpdateTool {
    const META: ToolMetadata = ToolMetadata {
        name: "agent_update",
        label: "Update agent",
        action: Some(&ToolAction::AgentUpdate),
        guidance: Some((
            130,
            "Change an idle member's model or reasoning level from its next turn",
        )),
        log_name: false,
    };
}

#[async_trait]
impl Tool for AgentUpdateTool {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        Some(&Self::META)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Self::META.name.to_owned(),
            description: "Change the model or reasoning level an idle member uses from its next \
                          turn. The member keeps its conversation. A model pin is validated like a \
                          spawn pin: the route must be authenticated, and an unsupported reasoning \
                          level is refused rather than clamped."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "agent": {
                        "type": "string",
                        "description": "Member id or name. Only a sleeping (not queued) or paused member can change its model."
                    },
                    "model": {
                        "type": "string",
                        "description": "Model pin in route:model-id form, such as openrouter:vendor/model. Omit to keep the member's current model."
                    },
                    "reasoning_effort": {
                        "type": "string",
                        "enum": ReasoningEffort::ALL
                            .iter()
                            .map(|level| level.label())
                            .collect::<Vec<_>>(),
                        "description": "Reasoning level for the member's next turn. Omit to keep its current one; the new model must offer it."
                    }
                },
                "required": ["agent"],
                "additionalProperties": false
            }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::Control
    }

    fn availability(&self, _caller: &AgentId) -> Availability {
        agent_availability(&self.spawner.registry())
    }

    async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: UpdateArgs = serde_json::from_value(call.arguments.clone())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        let model = args
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(str::to_owned);
        let effort = args
            .reasoning_effort
            .as_deref()
            .map(str::trim)
            .filter(|effort| !effort.is_empty())
            .map(str::to_owned);

        if model.is_none() && effort.is_none() {
            return Err(ToolError::InvalidArguments(
                "agent_update needs a model, a reasoning effort, or both".to_owned(),
            ));
        }

        let registry = self.spawner.registry();
        // The same resolution as `agent_steer`: an exact id reaches the
        // registry's own state check, so a removed member reads as removed
        // rather than as an unknown name.
        let agent = resolve_single(&registry, &args.agent, "update")?;
        let label = member_label(&registry, &agent);
        let profile = self
            .spawner
            .update(&agent, model, effort)
            .await
            .map_err(ToolError::Failed)?;
        let model = match &profile.route {
            Some(route) => format!("{route}:{}", profile.model),
            None => profile.model.clone(),
        };

        Ok(ToolOutput {
            content: format!(
                "{label} will use `{model}` with reasoning effort `{}` from its next turn; its \
                 conversation is kept.",
                profile.reasoning_effort.label()
            ),
            truncated: false,
            metadata: Some(json!({
                "agent": agent.as_str(),
                "model": model,
                "reasoning_effort": profile.reasoning_effort.label(),
            })),
            images: Vec::new(),
            facts: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use dx_core::agent::Steering;
    use dx_core::provider::{ReasoningEffort, ReasoningProfile};
    use dx_core::subagent::{
        AgentId, AgentLimits, AgentRegistry, AgentReport, ChildProfile, ChildStatus, Isolation,
        RoleProfile, SpawnRequest, WakeOutcome, Worktree,
    };
    use dx_core::tool::{
        Availability, SpawnContext, Tool, ToolCall, ToolContext, ToolEffect, ToolError,
    };
    use dx_core::usage::Usage;
    use dx_core::worktree::{NoWorktrees, WorktreeError, Worktrees};
    use serde_json::json;

    use super::{
        AgentRemoveTool, AgentSpawner, AgentStatusTool, AgentSteerTool, AgentUpdateTool,
        AgentWaitTool, SpawnAgentsTool, SpawnSelection,
    };

    /// The launcher a registry needs to start a member.
    ///
    /// It keeps each handle and runs no loop, so a test drives the registry's
    /// state machine directly instead of through a member runtime.
    #[derive(Default)]
    struct HoldingLauncher {
        handles: std::sync::Mutex<Vec<dx_core::subagent::MemberHandle>>,
    }

    impl dx_core::subagent::MemberLauncher for HoldingLauncher {
        fn launch(&self, _request: SpawnRequest, handle: dx_core::subagent::MemberHandle) {
            self.handles
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(handle);
        }
    }

    struct FakeSpawner {
        registry: AgentRegistry,
        roles: Vec<String>,
        /// Default isolation of a role that names one.
        role_isolation: std::sync::Mutex<std::collections::BTreeMap<String, Isolation>>,
        worktrees: Arc<dyn Worktrees>,
        started: std::sync::Mutex<Vec<SpawnRequest>>,
        /// The selections the tool asked this spawner to resolve.
        selections: std::sync::Mutex<Vec<SpawnSelection>>,
        /// Refuse the selection at this batch index with this message.
        refused: std::sync::Mutex<Option<(usize, String)>>,
        /// Allow this many successful starts, then refuse; `None` never refuses.
        fail_after: std::sync::Mutex<Option<usize>>,
        /// The swarm this spawner reports as active, when a test runs one.
        swarm: std::sync::Mutex<Option<String>>,
        /// The worktree this spawner gives an `integration` member, as the real
        /// spawner cuts one from the swarm's integration branch.
        integration_worktree: std::sync::Mutex<Option<Worktree>>,
    }

    impl std::fmt::Debug for FakeSpawner {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("FakeSpawner").finish_non_exhaustive()
        }
    }

    impl FakeSpawner {
        fn new() -> Arc<Self> {
            Self::with_limits(AgentLimits::default())
        }

        fn with_limits(limits: AgentLimits) -> Arc<Self> {
            let registry = AgentRegistry::new(limits);

            registry.set_launcher(Arc::new(HoldingLauncher::default()));

            Arc::new(Self {
                registry,
                roles: vec![
                    "general".to_owned(),
                    "researcher".to_owned(),
                    "verifier".to_owned(),
                ],
                role_isolation: std::sync::Mutex::new(std::collections::BTreeMap::new()),
                worktrees: Arc::new(NoWorktrees),
                started: std::sync::Mutex::new(Vec::new()),
                selections: std::sync::Mutex::new(Vec::new()),
                refused: std::sync::Mutex::new(None),
                fail_after: std::sync::Mutex::new(None),
                swarm: std::sync::Mutex::new(None),
                integration_worktree: std::sync::Mutex::new(None),
            })
        }

        /// Hand an `integration` member the integration worktree the real
        /// spawner would create for the swarm.
        fn give_integration_members(&self, worktree: Worktree) {
            *self
                .integration_worktree
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = Some(worktree);
        }

        /// Report `name` as the active swarm, as the runtime does while one
        /// accepts members.
        fn report_active_swarm(&self, name: &str) {
            *self
                .swarm
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = Some(name.to_owned());
        }

        /// Register `a1` as a named member that is working now.
        fn start_a_member(&self) -> AgentId {
            self.start_member(Some("worker-1"))
        }

        /// Register the next member, optionally named, working now.
        fn start_member(&self, name: Option<&str>) -> AgentId {
            let id = self.registry.allocate();
            let request = SpawnRequest {
                id: id.clone(),
                name: name.map(str::to_owned),
                group: None,
                swarm: None,
                brief: None,
                role: "general".to_owned(),
                prompt: "work".to_owned(),
                system_prompt: None,
                isolation: Isolation::Shared,
                tools: None,
                profile: inherited_profile(&live_spawn_context().spawn),
                mode: dx_core::policy::Mode::Coding,
                session_id: String::new(),
                worktree: None,
            };

            self.registry.register(request).expect("a member starts");

            id
        }

        /// End one member's turn with `summary`.
        fn finish(&self, id: &AgentId, status: ChildStatus, summary: &str, steps: u32) {
            self.registry.end_turn(
                AgentReport {
                    agent: id.clone(),
                    role: "general".to_owned(),
                    status,
                    summary: summary.to_owned(),
                    steps,
                    usage: Usage::default(),
                    worktree: None,
                    elapsed_ms: 100,
                },
                &AgentId::root(),
            );
        }

        fn started(&self) -> Vec<SpawnRequest> {
            self.started
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone()
        }

        fn fail_start_after(&self, count: usize) {
            *self
                .fail_after
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = Some(count);
        }

        fn give_role_a_default_isolation(&self, role: &str, isolation: Isolation) {
            self.role_isolation
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .insert(role.to_owned(), isolation);
        }

        fn selections(&self) -> Vec<SpawnSelection> {
            self.selections
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone()
        }

        /// Refuse the selection at `index` with `message`, as a real spawner
        /// refuses an unsupported model or reasoning level.
        fn refuse_preflight(&self, index: usize, message: &str) {
            *self
                .refused
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = Some((index, message.to_owned()));
        }

        fn finish_first(&self, status: ChildStatus) {
            let request = self.started().into_iter().next().expect("one started");

            self.registry.end_turn(
                AgentReport {
                    agent: request.id.clone(),
                    role: request.role.clone(),
                    status,
                    summary: "read the parser and found three call sites".to_owned(),
                    steps: 5,
                    usage: Usage::default(),
                    worktree: request.worktree.clone(),
                    elapsed_ms: 900,
                },
                &AgentId::root(),
            );
        }
    }

    #[async_trait::async_trait]
    impl AgentSpawner for FakeSpawner {
        fn role(&self, name: &str) -> Option<RoleProfile> {
            self.roles
                .iter()
                .any(|role| role == name)
                .then(|| RoleProfile {
                    isolation: self
                        .role_isolation
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .get(name)
                        .copied(),
                    ..RoleProfile::default()
                })
        }

        fn preflight(&self, selection: &SpawnSelection) -> Result<ChildProfile, String> {
            let mut selections = self
                .selections
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());

            selections.push(selection.clone());

            let index = selections.len() - 1;

            drop(selections);

            if let Some((refused, message)) = self
                .refused
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .as_ref()
                && *refused == index
            {
                return Err(message.clone());
            }

            let inherited = inherited_profile(&selection.parent);

            match selection.model.as_deref() {
                None => Ok(inherited),
                Some(raw) => {
                    let (route, model) = raw
                        .split_once(':')
                        .expect("this fake spawner pins in route:model form");

                    Ok(ChildProfile {
                        route: Some(route.to_owned()),
                        model: model.to_owned(),
                        ..inherited
                    })
                }
            }
        }

        fn registry(&self) -> AgentRegistry {
            self.registry.clone()
        }

        fn active_swarm(&self) -> Option<String> {
            self.swarm
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone()
        }

        fn worktrees(&self) -> Arc<dyn Worktrees> {
            Arc::clone(&self.worktrees)
        }

        async fn start(&self, request: SpawnRequest) -> Result<(), String> {
            let started = self
                .started
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let limit = *self
                .fail_after
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());

            if limit.is_some_and(|limit| started.len() >= limit) {
                return Err("refused by the test spawner".to_owned());
            }

            drop(started);

            // The real spawner creates an integration member's worktree here,
            // because only it owns the integration branch.
            let mut request = request;

            if request.isolation == Isolation::Integration {
                request.worktree = self
                    .integration_worktree
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .clone()
                    .filter(|_| request.worktree.is_none());
            }

            self.registry.register(request.clone())?;
            self.started
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(request);

            Ok(())
        }

        async fn steer(&self, agent: &AgentId, message: String) -> Result<WakeOutcome, String> {
            self.registry.wake(agent, message)
        }

        async fn remove(&self, agents: &[AgentId]) -> Result<(), String> {
            self.registry.remove(agents).map(|_| ())
        }

        async fn update(
            &self,
            agent: &AgentId,
            model: Option<String>,
            reasoning_effort: Option<String>,
        ) -> Result<ChildProfile, String> {
            let mut profile = self
                .registry
                .profile(agent)
                .ok_or_else(|| format!("unknown agent `{agent}`"))?;

            if let Some(raw) = model {
                let (route, id) = raw
                    .split_once(':')
                    .expect("this fake spawner pins in route:model form");

                profile.route = Some(route.to_owned());
                profile.model = id.to_owned();
            }

            if let Some(raw) = reasoning_effort {
                profile.reasoning_effort = ReasoningEffort::parse(&raw)
                    .ok_or_else(|| format!("`{raw}` is not a reasoning level"))?;
            }

            self.registry.set_profile(agent, profile.clone())?;

            Ok(profile)
        }
    }

    fn context() -> ToolContext {
        ToolContext::new("/tmp".into(), "/tmp".into())
    }

    /// The profile a spawner inherits when the spec names nothing.
    fn inherited_profile(parent: &SpawnContext) -> ChildProfile {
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

    /// A live dispatch context whose values differ from each other and from the
    /// defaults, so a request field filled from the wrong source is visible.
    fn live_spawn_context() -> ToolContext {
        let mut context = context();

        context.spawn = SpawnContext {
            model: "parent/model-a".to_owned(),
            context_limit: Some(200_000),
            max_output_tokens: Some(32_000),
            reasoning_effort: ReasoningEffort::Low,
            supports_images: Some(false),
            supports_reasoning: Some(true),
            supports_parallel_tool_calls: Some(true),
            reasoning_profile: ReasoningProfile::from_efforts(&["low".to_owned()], false),
        };

        context
    }

    fn only_started_request(spawner: &FakeSpawner) -> SpawnRequest {
        let mut started = spawner.started();

        assert_eq!(started.len(), 1, "exactly one child was started");

        started.remove(0)
    }

    fn call(arguments: serde_json::Value) -> ToolCall {
        ToolCall::new("c1", "spawn_agents", arguments)
    }

    /// A swarm board holding the coordinator's posts, with a signal a test can
    /// use to deliver one while `agent_wait` is blocked.
    struct WaitBoard {
        name: String,
        state: std::sync::Mutex<WaitBoardState>,
        posted: tokio::sync::Notify,
        /// A post that lands between the tool's look at the board and its take
        /// of the posts.
        missed_post: std::sync::Mutex<Option<String>>,
    }

    #[derive(Default)]
    struct WaitBoardState {
        posts: Vec<dx_core::board::Post>,
        read: u64,
    }

    impl WaitBoard {
        fn active(name: &str) -> Arc<Self> {
            Arc::new(Self {
                name: name.to_owned(),
                state: std::sync::Mutex::new(WaitBoardState::default()),
                posted: tokio::sync::Notify::new(),
                missed_post: std::sync::Mutex::new(None),
            })
        }

        /// Post `text` from inside the first take of the posts, and hand back
        /// nothing: the post is on the board but not in the caller's hands.
        fn land_a_post_in_the_first_take(&self, text: &str) {
            *self
                .missed_post
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = Some(text.to_owned());
        }

        fn posts(&self) -> Vec<dx_core::board::Post> {
            self.state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .posts
                .clone()
        }

        fn post(&self, text: &str) {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let id = state.posts.len() as u64 + 1;

            state.posts.push(dx_core::board::Post {
                id,
                at_ms: 1_000,
                from: "worker-1".to_owned(),
                to: dx_core::board::mentions(text),
                text: text.to_owned(),
                done: false,
            });

            drop(state);
            self.posted.notify_one();
        }

        /// The posts the coordinator has not been handed yet.
        fn unread(&self) -> Vec<dx_core::board::Post> {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());

            state
                .posts
                .iter()
                .filter(|post| post.id > state.read)
                .filter(|post| {
                    post.to
                        .iter()
                        .any(|target| target == "coordinator" || target == "all")
                })
                .cloned()
                .collect()
        }
    }

    #[async_trait]
    impl crate::board_tools::SwarmBoard for WaitBoard {
        fn active_name(&self) -> Option<String> {
            Some(self.name.clone())
        }

        fn offered_to(&self, _caller: &AgentId) -> bool {
            true
        }

        fn sender_of(&self, caller: &AgentId) -> String {
            caller.to_string()
        }

        async fn post(
            &self,
            from: &str,
            text: String,
            done: bool,
        ) -> Result<crate::board_tools::Posted, String> {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let post = dx_core::board::Post {
                id: state.posts.len() as u64 + 1,
                at_ms: 1_000,
                from: from.to_owned(),
                to: dx_core::board::mentions(&text),
                text,
                done,
            };

            state.posts.push(post.clone());

            Ok(crate::board_tools::Posted {
                post,
                errors: Vec::new(),
                unmatched: Vec::new(),
            })
        }

        fn read(
            &self,
            since: Option<u64>,
            _from: Option<&str>,
            limit: Option<usize>,
        ) -> Vec<dx_core::board::Post> {
            self.state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .posts
                .iter()
                .filter(|post| since.is_none_or(|since| post.id > since))
                .take(limit.unwrap_or(usize::MAX))
                .cloned()
                .collect()
        }

        fn version(&self) -> u64 {
            self.state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .posts
                .last()
                .map_or(0, |post| post.id)
        }

        async fn wait_for_post(&self, version: u64) {
            loop {
                let signalled = self.posted.notified();

                if self.version() != version {
                    return;
                }

                signalled.await;
            }
        }

        async fn take_coordinator_posts(&self) -> Vec<dx_core::board::Post> {
            let landed = self
                .missed_post
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .take();

            if let Some(text) = landed {
                self.post(&text);

                return Vec::new();
            }

            let unread = self.unread();

            if let Some(upto) = unread.last().map(|post| post.id) {
                self.state
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .read = upto;
            }

            unread
        }
    }

    #[tokio::test]
    async fn a_spawn_batch_joins_the_active_swarm_with_its_brief_unless_it_opts_out() {
        let spawner = FakeSpawner::new();
        spawner.report_active_swarm("audit");

        let tool = SpawnAgentsTool::new(spawner.clone());

        tool.execute(
            &call(json!({
                "agents": [
                    {
                        "prompt": "own the parser",
                        "name": "parser",
                        "brief": "owns src/parser.rs; done means the parser tests pass"
                    },
                    { "prompt": "check the tests", "name": "verifier" },
                    { "prompt": "plain work", "name": "plain", "swarm": false }
                ]
            })),
            &context(),
        )
        .await
        .expect("spawned");

        let started = spawner.started();

        assert_eq!(started.len(), 3);
        assert_eq!(started[0].swarm.as_deref(), Some("audit"), "an entry joins");
        assert_eq!(
            started[0].brief.as_deref(),
            Some("owns src/parser.rs; done means the parser tests pass"),
            "the brief reaches the member's request"
        );
        assert_eq!(started[1].swarm.as_deref(), Some("audit"));
        assert_eq!(
            started[1].brief, None,
            "the runtime derives the brief from the prompt"
        );
        assert_eq!(
            started[2].swarm, None,
            "`swarm: false` keeps the child out of the swarm"
        );
        assert_eq!(started[2].brief, None);

        // A `swarm: true` entry with no active swarm stays a plain child too.
        let idle = FakeSpawner::new();

        SpawnAgentsTool::new(idle.clone())
            .execute(
                &call(json!({
                    "agents": [{ "prompt": "work", "name": "lonely", "swarm": true }]
                })),
                &context(),
            )
            .await
            .expect("spawned");

        assert_eq!(idle.started()[0].swarm, None);
    }

    #[tokio::test]
    async fn spawning_returns_immediately_with_ids() {
        let spawner = FakeSpawner::new();
        let tool = SpawnAgentsTool::new(spawner.clone());

        let output = tool
            .execute(
                &call(json!({ "agents": [{ "prompt": "read the parser" }] })),
                &context(),
            )
            .await
            .expect("spawned");

        assert!(output.content.contains("a1 started"), "{}", output.content);
        assert!(
            output.content.contains("role general"),
            "{}",
            output.content
        );
        assert!(
            output.content.contains("isolation shared"),
            "{}",
            output.content
        );
        assert_eq!(
            spawner.registry.working(),
            1,
            "the tool did not wait for the child"
        );
        assert_eq!(spawner.started().len(), 1);
    }

    #[tokio::test]
    async fn a_batch_of_children_starts_together() {
        let spawner = FakeSpawner::new();
        let tool = SpawnAgentsTool::new(spawner.clone());

        tool.execute(
            &call(json!({
                "agents": [
                    { "prompt": "first" },
                    { "prompt": "second", "role": "researcher" },
                ]
            })),
            &context(),
        )
        .await
        .expect("spawned");

        assert_eq!(spawner.registry.working(), 2);

        let started = spawner.started();

        assert_eq!(started[0].id.as_str(), "a1");
        assert_eq!(started[1].id.as_str(), "a2");
        assert_eq!(started[1].role, "researcher");
        assert!(
            started
                .iter()
                .all(|request| request.isolation == Isolation::Shared)
        );
    }

    #[tokio::test]
    async fn an_unknown_role_is_rejected_before_anything_starts() {
        let spawner = FakeSpawner::new();
        let tool = SpawnAgentsTool::new(spawner.clone());

        let error = tool
            .execute(
                &call(json!({ "agents": [{ "prompt": "x", "role": "wizard" }] })),
                &context(),
            )
            .await
            .expect_err("rejected");

        assert!(error.to_string().contains("unknown role `wizard`"));
        assert_eq!(spawner.registry.working(), 0);
    }

    #[tokio::test]
    async fn an_empty_prompt_is_rejected() {
        let spawner = FakeSpawner::new();
        let error = SpawnAgentsTool::new(spawner)
            .execute(
                &call(json!({ "agents": [{ "prompt": "   " }] })),
                &context(),
            )
            .await
            .expect_err("rejected");

        assert!(error.to_string().contains("needs a prompt"));
    }

    #[tokio::test]
    async fn an_empty_batch_is_rejected() {
        let spawner = FakeSpawner::new();
        let error = SpawnAgentsTool::new(spawner)
            .execute(&call(json!({ "agents": [] })), &context())
            .await
            .expect_err("rejected");

        assert!(error.to_string().contains("at least one agent"));
    }

    #[tokio::test]
    async fn an_oversized_batch_is_rejected() {
        let spawner = FakeSpawner::new();
        let agents = (0..9)
            .map(|index| json!({ "prompt": format!("task {index}") }))
            .collect::<Vec<_>>();

        let error = SpawnAgentsTool::new(spawner)
            .execute(&call(json!({ "agents": agents })), &context())
            .await
            .expect_err("rejected");

        assert!(error.to_string().contains("at most 8 agents"));
    }

    #[tokio::test]
    async fn a_bad_isolation_mode_names_the_valid_ones() {
        let spawner = FakeSpawner::new();
        let error = SpawnAgentsTool::new(spawner)
            .execute(
                &call(json!({ "agents": [{ "prompt": "x", "isolation": "sandbox" }] })),
                &context(),
            )
            .await
            .expect_err("rejected");

        assert!(
            error
                .to_string()
                .contains("use shared, worktree, or integration")
        );
    }

    #[tokio::test]
    async fn an_integration_spawn_is_refused_without_an_active_swarm() {
        let spawner = FakeSpawner::new();
        let error = SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [{ "prompt": "x", "isolation": "integration" }] })),
                &context(),
            )
            .await
            .expect_err("refused");

        let message = error.to_string();

        assert!(message.contains("needs an active swarm"), "{message}");
        assert!(message.contains("/swarm start"), "{message}");
        assert_eq!(spawner.registry.working(), 0, "nothing started");

        // An entry that opts out of the swarm has no integration branch to cut
        // from either, even while one is live.
        spawner.report_active_swarm("audit");

        let error = SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({
                    "agents": [
                        { "prompt": "x", "isolation": "integration", "swarm": false }
                    ]
                })),
                &context(),
            )
            .await
            .expect_err("refused");

        assert!(
            error.to_string().contains("needs an active swarm"),
            "{error}"
        );
        assert_eq!(spawner.registry.working(), 0, "nothing started");
    }

    #[tokio::test]
    async fn integration_isolated_members_run_inside_the_integration_worktree() {
        let mut spawner = FakeSpawner::new();
        let counting = Arc::new(CountingWorktrees::default());

        spawner.report_active_swarm("audit");
        // The spawner owns the swarm's integration worktree: it creates it once
        // and hands it to every member that runs inside it.
        spawner.give_integration_members(Worktree {
            path: "/state/worktrees/s1/swarm-audit".into(),
            branch: Some("dx/s1/swarm-audit".to_owned()),
            base_commit: Some("abc123".to_owned()),
            ignored_paths: Vec::new(),
        });

        let owned = Arc::get_mut(&mut spawner).expect("sole owner");

        owned.worktrees = counting.clone();

        let output = SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({
                    "agents": [
                        { "prompt": "verify the parser", "name": "verifier-1",
                          "isolation": "integration" }
                    ]
                })),
                &context(),
            )
            .await
            .expect("spawned");

        assert_eq!(
            counting.created(),
            0,
            "an integration member runs in the swarm's own worktree, which the tool cannot cut"
        );
        assert!(
            output.content.contains("isolation integration"),
            "{}",
            output.content
        );
        assert!(
            output
                .content
                .contains("worktree /state/worktrees/s1/swarm-audit on branch dx/s1/swarm-audit"),
            "the report names the worktree the member was registered with: {}",
            output.content
        );

        let started = spawner.started();

        assert_eq!(started[0].isolation, Isolation::Integration);
        assert_eq!(started[0].swarm.as_deref(), Some("audit"));
        assert_eq!(
            started[0]
                .worktree
                .as_ref()
                .and_then(|worktree| worktree.branch.as_deref()),
            Some("dx/s1/swarm-audit")
        );
    }

    /// A worktree member of a live swarm works on the swarm's branch: the
    /// spawner cuts its checkout from the integration tip, so the tool creates
    /// nothing of its own.
    #[tokio::test]
    async fn a_worktree_member_of_a_swarm_is_cut_by_the_spawner() {
        let mut spawner = FakeSpawner::new();
        let counting = Arc::new(CountingWorktrees::default());

        spawner.report_active_swarm("audit");

        let owned = Arc::get_mut(&mut spawner).expect("sole owner");

        owned.worktrees = counting.clone();

        let output = SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({
                    "agents": [
                        { "prompt": "own the parser", "name": "worker-1",
                          "isolation": "worktree" }
                    ]
                })),
                &context(),
            )
            .await
            .expect("spawned");

        assert_eq!(
            counting.created(),
            0,
            "the spawner cuts a member's worktree from the integration branch"
        );
        assert!(
            output.content.contains("isolation worktree"),
            "{}",
            output.content
        );

        let started = spawner.started();

        assert_eq!(started[0].isolation, Isolation::Worktree);
        assert_eq!(started[0].swarm.as_deref(), Some("audit"));
    }

    /// A verifier has to check the branch the swarm assembled, so its default
    /// isolation is raised from the role's shared to the integration worktree —
    /// and only while a swarm is live.
    #[tokio::test]
    async fn a_verifier_checks_the_integration_worktree_of_a_live_swarm() {
        let spawner = FakeSpawner::new();

        spawner.give_integration_members(Worktree {
            path: "/state/worktrees/s1/swarm-audit".into(),
            branch: Some("dx/s1/swarm-audit".to_owned()),
            base_commit: Some("abc123".to_owned()),
            ignored_paths: Vec::new(),
        });

        let tool = SpawnAgentsTool::new(spawner.clone());
        let verifier = |name: &str| {
            call(json!({
                "agents": [{ "prompt": "verify it", "name": name, "role": "verifier" }]
            }))
        };

        // No swarm: the verifier stays a shared child with no checkout of its
        // own, and nothing needs an integration branch.
        tool.execute(&verifier("checker"), &context())
            .await
            .expect("spawned");

        assert_eq!(spawner.started()[0].isolation, Isolation::Shared);
        assert!(spawner.started()[0].worktree.is_none());

        // A live swarm: the verifier runs inside the integration worktree.
        spawner.report_active_swarm("audit");

        tool.execute(&verifier("checker-swarm"), &context())
            .await
            .expect("spawned");

        let started = spawner.started();

        assert_eq!(started[1].isolation, Isolation::Integration);
        assert_eq!(
            started[1]
                .worktree
                .as_ref()
                .map(|worktree| worktree.path.display().to_string()),
            Some("/state/worktrees/s1/swarm-audit".to_owned())
        );

        // An isolation the caller or the role names is never overridden.
        tool.execute(
            &call(json!({
                "agents": [
                    { "prompt": "verify it", "name": "checker-2", "role": "verifier",
                      "isolation": "shared" }
                ]
            })),
            &context(),
        )
        .await
        .expect("spawned");

        assert_eq!(spawner.started()[2].isolation, Isolation::Shared);
    }

    #[tokio::test]
    async fn an_unavailable_worktree_source_refuses_instead_of_sharing() {
        let spawner = FakeSpawner::new();
        let error = SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [{ "prompt": "x", "isolation": "worktree" }] })),
                &context(),
            )
            .await
            .expect_err("refused");

        assert!(error.to_string().contains("isolation \"shared\""));
        assert_eq!(spawner.registry.working(), 0, "nothing started");
    }

    #[derive(Debug)]
    struct StaticWorktrees;

    #[async_trait::async_trait]
    impl Worktrees for StaticWorktrees {
        async fn create(&self, agent: &AgentId) -> Result<Worktree, WorktreeError> {
            Ok(Worktree {
                path: format!("/state/worktrees/{}", agent.as_str()).into(),
                branch: Some(format!("dx/s1/{}", agent.as_str())),
                base_commit: Some("abc123".to_owned()),
                ignored_paths: vec!["target/".to_owned()],
            })
        }

        async fn remove(&self, _worktree: &Worktree) -> Result<(), WorktreeError> {
            Ok(())
        }
    }

    /// A worktree source that records how many Checkouts it created.
    #[derive(Debug, Default)]
    struct CountingWorktrees {
        created: std::sync::atomic::AtomicUsize,
    }

    impl CountingWorktrees {
        fn created(&self) -> usize {
            self.created.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl Worktrees for CountingWorktrees {
        async fn create(&self, agent: &AgentId) -> Result<Worktree, WorktreeError> {
            self.created
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

            Ok(Worktree {
                path: format!("/state/worktrees/{}", agent.as_str()).into(),
                branch: Some(format!("dx/s1/{}", agent.as_str())),
                base_commit: Some("abc123".to_owned()),
                ignored_paths: Vec::new(),
            })
        }

        async fn remove(&self, _worktree: &Worktree) -> Result<(), WorktreeError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn an_isolated_child_gets_a_worktree_and_reports_it() {
        let mut spawner = FakeSpawner::new();

        // Rebuild the fixture with a worktree source that works.
        let owned = Arc::get_mut(&mut spawner).expect("sole owner");
        owned.worktrees = Arc::new(StaticWorktrees);

        let output = SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [{ "prompt": "x", "isolation": "worktree" }] })),
                &context(),
            )
            .await
            .expect("spawned");

        assert!(
            output.content.contains("isolation worktree"),
            "{}",
            output.content
        );
        assert!(
            output.content.contains("worktree /state/worktrees/a1"),
            "{}",
            output.content
        );
        assert!(
            output.content.contains("branch dx/s1/a1"),
            "{}",
            output.content
        );
        assert!(
            output.content.contains("ignored paths not copied: target/"),
            "an ignored path in the parent is reported, not hidden: {}",
            output.content
        );

        let started = spawner.started();

        assert_eq!(started[0].isolation, Isolation::Worktree);
        assert_eq!(
            started[0].worktree.as_ref().map(|tree| tree.branch.clone()),
            Some(Some("dx/s1/a1".to_owned()))
        );
    }

    /// A spawn starts an agent, not a task: the two are separate things, and the
    /// reported line names no task id.
    #[tokio::test]
    async fn a_spawn_reports_no_task() {
        let spawner = FakeSpawner::new();

        let output = SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [{ "prompt": "read the parser" }] })),
                &context(),
            )
            .await
            .expect("spawned");

        assert!(output.content.contains("a1 started"), "{}", output.content);
        assert!(!output.content.contains("task"), "{}", output.content);
    }

    #[tokio::test]
    async fn a_spawn_request_carries_the_parent_live_model_settings() {
        let spawner = FakeSpawner::new();

        SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [{ "prompt": "read the parser" }] })),
                &live_spawn_context(),
            )
            .await
            .expect("spawned");

        let request = only_started_request(&spawner);

        assert_eq!(request.profile.model, "parent/model-a");
        assert_eq!(request.profile.context_limit, 200_000);
        assert_eq!(request.profile.max_output_tokens, Some(32_000));
        assert_eq!(request.profile.reasoning_effort, ReasoningEffort::Low);
        assert_eq!(request.profile.supports_parallel_tool_calls, Some(true));
        assert_eq!(
            request.profile.route, None,
            "an inheriting child is not pinned to a route"
        );
    }

    #[tokio::test]
    async fn a_spec_selection_reaches_the_preflight_with_the_parent_values() {
        let spawner = FakeSpawner::new();

        SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [{
                    "prompt": "read",
                    "model": "openrouter:vendor/cheap",
                    "reasoning_effort": "minimal"
                }] })),
                &live_spawn_context(),
            )
            .await
            .expect("spawned");

        let selections = spawner.selections();

        assert_eq!(selections.len(), 1);
        assert_eq!(
            selections[0].model.as_deref(),
            Some("openrouter:vendor/cheap")
        );
        assert_eq!(selections[0].reasoning_effort.as_deref(), Some("minimal"));
        assert_eq!(selections[0].parent.model, "parent/model-a");
        assert_eq!(selections[0].parent.context_limit, Some(200_000));
        assert_eq!(selections[0].parent.reasoning_effort, ReasoningEffort::Low);
    }

    #[tokio::test]
    async fn a_started_child_reports_the_model_and_pinned_route_it_runs_on() {
        let spawner = FakeSpawner::new();

        let output = SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [
                    { "prompt": "pinned", "model": "opencode-go:vendor/cheap" },
                    { "prompt": "inheriting" }
                ] })),
                &live_spawn_context(),
            )
            .await
            .expect("spawned");

        let pinned = output
            .content
            .lines()
            .find(|line| line.starts_with("a1 started"))
            .expect("the pinned child's line");

        assert!(
            pinned.contains("model vendor/cheap on opencode-go"),
            "the pinned child's line names its model and route: {pinned}"
        );

        let inherited = output
            .content
            .lines()
            .find(|line| line.starts_with("a2 started"))
            .expect("the inheriting child's line");

        assert!(
            inherited.contains("model parent/model-a"),
            "the inheriting child's line names the model it inherited: {inherited}"
        );
        assert!(
            !inherited.contains(" on "),
            "an inherited route is the parent's, not a pin: {inherited}"
        );
    }

    #[tokio::test]
    async fn a_request_keeps_the_system_section_verbatim_and_drops_a_blank_one() {
        let spawner = FakeSpawner::new();

        SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [
                    { "prompt": "first", "system_prompt": "Report in one line.\n" },
                    { "prompt": "second", "system_prompt": "  \n\t " }
                ] })),
                &context(),
            )
            .await
            .expect("spawned");

        let started = spawner.started();

        assert_eq!(
            started[0].system_prompt.as_deref(),
            Some("Report in one line.\n")
        );
        assert_eq!(
            started[1].system_prompt, None,
            "a whitespace-only section is no addition at all"
        );
    }

    #[test]
    fn the_spawn_schema_advertises_the_tools_list() {
        let tool = SpawnAgentsTool::new(FakeSpawner::new());
        let fields = &tool.spec().parameters["properties"]["agents"]["items"]["properties"];
        let tools = &fields["tools"];

        assert_eq!(tools["type"], json!("array"));
        assert_eq!(tools["items"]["type"], json!("string"));
        assert!(
            tools["description"]
                .as_str()
                .is_some_and(|description| description.contains("Omit")),
            "the schema says what an omitted list means: {tools}"
        );
    }

    #[tokio::test]
    async fn a_spawn_tools_list_reaches_the_request_as_a_typed_selection() {
        let spawner = FakeSpawner::new();

        SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [
                    { "prompt": "inherits the role list" },
                    { "prompt": "gets no tools", "tools": [] },
                    { "prompt": "edits the role list", "tools": ["-bash", "+write_file"] }
                ] })),
                &context(),
            )
            .await
            .expect("spawned");

        let started = spawner.started();

        assert_eq!(started.len(), 3);
        assert_eq!(
            started[0].tools, None,
            "an omitted list leaves the role's list alone"
        );
        assert_eq!(
            started[1].tools,
            Some(dx_core::ToolSelection::Replace(Vec::new())),
            "an empty list is a child with no tools, not a missing one"
        );
        assert_eq!(
            started[2].tools,
            Some(dx_core::ToolSelection::Edit(vec![
                dx_core::ToolEdit {
                    tool: "bash".to_owned(),
                    add: false,
                },
                dx_core::ToolEdit {
                    tool: "write_file".to_owned(),
                    add: true,
                },
            ]))
        );
    }

    #[tokio::test]
    async fn a_malformed_spawn_tools_list_rejects_the_whole_batch_before_anything_starts() {
        let mut spawner = FakeSpawner::new();
        let worktrees = Arc::new(CountingWorktrees::default());

        Arc::get_mut(&mut spawner).expect("sole owner").worktrees =
            Arc::clone(&worktrees) as Arc<dyn Worktrees>;

        let cases = [
            json!([""]),
            json!(["read_file", "-bash"]),
            json!(["+"]),
            json!(["+bash", "-bash"]),
        ];

        for tools in cases {
            let error = SpawnAgentsTool::new(spawner.clone())
                .execute(
                    &call(json!({ "agents": [
                        { "prompt": "read the parser", "isolation": "worktree" },
                        { "prompt": "read the lexer", "tools": tools }
                    ] })),
                    &context(),
                )
                .await
                .expect_err(&format!("{tools} is not a readable tools list"));

            assert!(matches!(error, ToolError::InvalidArguments(_)));
        }

        assert!(spawner.started().is_empty(), "nothing started");
        assert_eq!(
            worktrees.created(),
            0,
            "a refused batch creates no worktree"
        );
    }

    #[tokio::test]
    async fn a_refused_selection_starts_nothing_and_creates_no_worktree() {
        let mut spawner = FakeSpawner::new();
        let worktrees = Arc::new(CountingWorktrees::default());

        Arc::get_mut(&mut spawner).expect("sole owner").worktrees =
            Arc::clone(&worktrees) as Arc<dyn Worktrees>;

        spawner.refuse_preflight(1, "vendor/cheap does not offer reasoning effort `xhigh`");

        let error = SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [
                    { "prompt": "read the parser", "isolation": "worktree" },
                    { "prompt": "read the lexer", "reasoning_effort": "xhigh" }
                ] })),
                &context(),
            )
            .await
            .expect_err("the second entry is refused");

        assert!(
            error
                .to_string()
                .contains("does not offer reasoning effort"),
            "{error}"
        );
        assert!(spawner.started().is_empty(), "nothing started");
        assert_eq!(
            worktrees.created(),
            0,
            "a refused batch creates no worktree"
        );
    }

    #[test]
    fn the_spawn_schema_documents_the_selection_fields() {
        let tool = SpawnAgentsTool::new(FakeSpawner::new());
        let schema = tool.spec().parameters;
        let fields = &schema["properties"]["agents"]["items"]["properties"];

        assert_eq!(fields["model"]["type"], json!("string"));
        assert_eq!(fields["reasoning_effort"]["type"], json!("string"));
        assert_eq!(fields["system_prompt"]["type"], json!("string"));
        // The advertised menu has to be exactly what `execute` can parse: a
        // level the schema offers but the parser refuses is an uncallable tool,
        // and a level the parser accepts but the schema hides is unreachable.
        let advertised = fields["reasoning_effort"]["enum"]
            .as_array()
            .expect("the levels are an enum");
        let parsed = advertised
            .iter()
            .map(|level| {
                ReasoningEffort::parse(level.as_str().expect("a level is a string"))
                    .unwrap_or_else(|| panic!("the schema advertises an unparseable level {level}"))
            })
            .collect::<Vec<_>>();

        assert_eq!(
            advertised.len(),
            ReasoningEffort::ALL.len(),
            "every level the parser accepts is advertised"
        );
        assert_eq!(parsed, ReasoningEffort::ALL.to_vec());
    }

    #[tokio::test]
    async fn a_batch_that_fails_after_one_started_returns_the_started_id() {
        let spawner = FakeSpawner::new();

        spawner.fail_start_after(1);

        let output = SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({
                    "agents": [
                        { "prompt": "read the parser" },
                        { "prompt": "read the lexer" }
                    ]
                })),
                &context(),
            )
            .await
            .expect("partial success is reported, not discarded");

        assert!(output.content.contains("a1 started"), "{}", output.content);
        assert!(
            output.content.contains("could not start a2"),
            "{}",
            output.content
        );
        assert_eq!(spawner.started().len(), 1);
        let facts = output.facts.expect("spawn facts");
        assert_eq!(
            facts.agents,
            Some(2),
            "a partial failure keeps the attempted batch size"
        );
        assert!(facts.agent_names.is_empty(), "only started names are facts");
    }

    #[tokio::test]
    async fn spawn_facts_report_the_attempted_batch_and_started_names() {
        let spawner = FakeSpawner::new();
        let output = SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({
                    "agents": [
                        { "prompt": "one", "name": "worker", "count": 2 },
                        { "prompt": "two", "name": "solo" }
                    ]
                })),
                &context(),
            )
            .await
            .expect("spawned");

        let facts = output.facts.expect("spawn facts");
        assert_eq!(facts.agents, Some(3));
        assert_eq!(facts.agent_names.as_ref(), ["worker-1", "worker-2", "solo"]);
        assert!(facts.shell.is_none());
    }

    /// A spawn spec that still carries the removed `task` field starts the
    /// member and links nothing: tasks and agents are separate.
    #[tokio::test]
    async fn a_spawn_spec_naming_a_task_links_no_task() {
        let spawner = FakeSpawner::new();

        let output = SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({
                    "agents": [{ "prompt": "read the parser", "task": "task-1" }]
                })),
                &context(),
            )
            .await
            .expect("the member starts; a task is not a spawn field any more");

        assert!(output.content.contains("a1 started"), "{}", output.content);
        assert!(!output.content.contains("task"), "{}", output.content);
        assert_eq!(spawner.started().len(), 1);
    }

    #[test]
    fn plan_mode_refuses_a_worktree_spawn_by_argument_and_by_role_default() {
        let spawner = FakeSpawner::new();

        spawner.give_role_a_default_isolation("researcher", Isolation::Worktree);

        let tool = SpawnAgentsTool::new(spawner);
        // (arguments, a denial that must name this role)
        let cases = [
            (
                json!({ "agents": [{ "prompt": "edit it", "isolation": "worktree" }] }),
                "general",
            ),
            (
                json!({ "agents": [{ "prompt": "edit it", "role": "researcher" }] }),
                "researcher",
            ),
            (
                json!({ "agents": [{ "prompt": "edit it", "isolation": "integration" }] }),
                "general",
            ),
        ];

        for (arguments, role) in cases {
            let reason = tool
                .plan_mode_denial(&call(arguments))
                .expect("plan mode may not create a worktree");

            assert!(reason.contains(role), "{role}: {reason}");
            assert!(reason.contains("isolation \"shared\""), "{reason}");
        }
    }

    /// A verifier's integration worktree is refused in plan mode, because it is
    /// still `git worktree add` — and only while a swarm makes it its default.
    #[test]
    fn plan_mode_refuses_the_worktree_a_verifier_would_use_in_a_swarm() {
        let spawner = FakeSpawner::new();
        let tool = SpawnAgentsTool::new(spawner.clone());
        let verifier = call(json!({
            "agents": [{ "prompt": "check it", "role": "verifier" }]
        }));

        assert!(
            tool.plan_mode_denial(&verifier).is_none(),
            "without a swarm the verifier has no integration worktree to create"
        );

        spawner.report_active_swarm("audit");

        let reason = tool
            .plan_mode_denial(&verifier)
            .expect("plan mode may not create the integration worktree");

        assert!(reason.contains("verifier"), "{reason}");
        assert!(reason.contains("integration branch"), "{reason}");
    }

    #[test]
    fn a_shared_spawn_and_unreadable_arguments_have_no_plan_mode_rule() {
        let tool = SpawnAgentsTool::new(FakeSpawner::new());

        for arguments in [
            json!({ "agents": [{ "prompt": "read it" }] }),
            json!({ "agents": [{ "prompt": "read it", "isolation": "shared" }] }),
            // Unknown roles and bad isolation strings are `execute`'s report.
            json!({ "agents": [{ "prompt": "read it", "role": "absent" }] }),
            json!({ "agents": [{ "prompt": "read it", "isolation": "elsewhere" }] }),
            json!({ "agents": "not a list" }),
        ] {
            assert!(
                tool.plan_mode_denial(&call(arguments.clone())).is_none(),
                "{arguments}"
            );
        }
    }

    #[tokio::test]
    async fn a_failed_worktree_starts_nothing() {
        let spawner = FakeSpawner::new();

        SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({
                    "agents": [{ "prompt": "edit it", "isolation": "worktree" }]
                })),
                &context(),
            )
            .await
            .expect_err("no worktree source");

        assert!(spawner.started().is_empty());
    }

    #[tokio::test]
    async fn waiting_returns_the_report_of_a_finished_child() {
        let spawner = FakeSpawner::new();

        SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [{ "prompt": "read the parser" }] })),
                &context(),
            )
            .await
            .expect("spawned");
        spawner.finish_first(ChildStatus::Sleeping);

        let output = AgentWaitTool::new(spawner.clone())
            .execute(&call(json!({})), &context())
            .await
            .expect("waited");

        assert!(
            output.content.contains("a1 (general) sleeping"),
            "{}",
            output.content
        );
        assert!(
            output.content.contains("three call sites"),
            "{}",
            output.content
        );
        assert!(
            spawner.registry().notices_for(&AgentId::root()).is_empty(),
            "a report read through agent_wait must not be queued again"
        );
    }

    #[tokio::test]
    async fn waiting_with_a_timeout_reports_what_is_still_running() {
        let spawner = FakeSpawner::new();

        SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [{ "prompt": "slow work" }] })),
                &context(),
            )
            .await
            .expect("spawned");

        let started = std::time::Instant::now();
        let output = AgentWaitTool::new(spawner)
            .execute(&call(json!({ "timeout_ms": 40 })), &context())
            .await
            .expect("waited");

        assert!(started.elapsed() >= std::time::Duration::from_millis(30));
        assert!(
            output.content.contains("still working: a1"),
            "{}",
            output.content
        );
    }

    #[tokio::test]
    async fn waiting_ends_with_the_first_report_and_lists_who_is_still_working() {
        let spawner = FakeSpawner::new();

        SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({
                    "agents": [{ "prompt": "read the parser" }, { "prompt": "read the lexer" }]
                })),
                &context(),
            )
            .await
            .expect("spawned");

        // The first member reports while the second keeps working.
        let finishing = spawner.clone();

        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            finishing.finish(
                &AgentId::new("a1"),
                ChildStatus::Sleeping,
                "three call sites",
                2,
            );
        });

        // An unbounded wait, so only the first report can end it: a wait that
        // insists on both members would still be running here.
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            AgentWaitTool::new(spawner).execute(
                &call(json!({ "agents": ["a1", "a2"], "timeout_ms": 0 })),
                &context(),
            ),
        )
        .await
        .expect("the wait ends with the first report")
        .expect("waited");

        assert!(
            output.content.contains("three call sites"),
            "the report that did arrive is returned: {}",
            output.content
        );
        assert!(
            output.content.contains("still working: a2"),
            "the member that is still working is named: {}",
            output.content
        );
    }

    /// A post mentioning the coordinator is a reason to stop waiting: the
    /// report of a member that is still working is not the only news, and a
    /// coordinator blocked in `agent_wait` cannot be reached any other way.
    #[tokio::test]
    async fn waiting_ends_on_a_board_post_for_the_coordinator_and_consumes_it() {
        let spawner = FakeSpawner::new();
        let board = WaitBoard::active("audit");

        SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [{ "prompt": "build the login" }] })),
                &context(),
            )
            .await
            .expect("spawned");

        let posting = Arc::clone(&board);

        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            posting.post("@coordinator the loader is fixed");
        });

        let board_tool: Arc<dyn crate::board_tools::SwarmBoard> = board.clone();
        let output = AgentWaitTool::new(spawner)
            .with_board(board_tool)
            .execute(&call(json!({ "timeout_ms": 500 })), &context())
            .await
            .expect("waited");

        assert!(
            output.content.contains("the loader is fixed"),
            "the post the wait ended on is returned: {}",
            output.content
        );
        assert!(
            output.content.contains("<board_notice swarm=\"audit\">"),
            "a post is rendered exactly as a board notice renders it: {}",
            output.content
        );
        assert!(
            output.content.contains("still working: a1"),
            "{}",
            output.content
        );
        assert!(
            board.unread().is_empty(),
            "the posts are consumed, so no later delivery repeats them"
        );
    }

    /// A wait that ends on a board post with every named member still working
    /// has no report to return. A member that finished an earlier turn is not
    /// this wait's news: handing its report over would break "a report is never
    /// returned twice" and drop the queued notice that still owes it.
    #[tokio::test]
    async fn waiting_on_a_working_member_does_not_return_an_earlier_members_report() {
        let spawner = FakeSpawner::new();
        let board = WaitBoard::active("audit");

        let a1 = spawner.start_member(Some("worker-1"));
        let a2 = spawner.start_member(Some("worker-2"));

        spawner.finish(&a2, ChildStatus::Sleeping, "the lexer is clean", 2);
        board.post("@coordinator the loader is fixed");

        let board_tool: Arc<dyn crate::board_tools::SwarmBoard> = board.clone();
        let output = AgentWaitTool::new(spawner.clone())
            .with_board(board_tool)
            .execute(
                &call(json!({ "agents": [a1.as_str()], "timeout_ms": 500 })),
                &context(),
            )
            .await
            .expect("waited");

        assert!(
            output.content.contains("the loader is fixed"),
            "the post the wait ended on is returned: {}",
            output.content
        );
        assert!(
            !output.content.contains("the lexer is clean"),
            "a member that finished before the wait is not its report: {}",
            output.content
        );
        assert!(
            output.content.contains("still working: a1"),
            "{}",
            output.content
        );
        assert_eq!(
            output
                .metadata
                .as_ref()
                .and_then(|metadata| metadata["finished"].as_u64()),
            Some(0),
            "nothing finished during the wait"
        );
        assert_eq!(
            spawner
                .registry()
                .notices_for(&AgentId::root())
                .drain()
                .len(),
            1,
            "the earlier report still owes the coordinator its notice"
        );
    }

    /// A member's post is news for its author, not for the coordinator: the
    /// wait goes back to waiting instead of ending on it.
    #[tokio::test]
    async fn waiting_ignores_a_board_post_that_does_not_mention_the_coordinator() {
        let spawner = FakeSpawner::new();
        let board = WaitBoard::active("audit");

        SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [{ "prompt": "build the login" }] })),
                &context(),
            )
            .await
            .expect("spawned");

        let posting = Arc::clone(&board);

        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            posting.post("@verifier please check the loader");
        });

        let board_tool: Arc<dyn crate::board_tools::SwarmBoard> = board.clone();
        let started = std::time::Instant::now();
        let output = AgentWaitTool::new(spawner)
            .with_board(board_tool)
            .execute(&call(json!({ "timeout_ms": 100 })), &context())
            .await
            .expect("waited");

        assert!(
            !output.content.contains("please check the loader"),
            "{}",
            output.content
        );
        assert!(
            output.content.contains("still working: a1"),
            "{}",
            output.content
        );
        // The post did land while the wait was blocked, and the wait carried on
        // to its deadline instead of ending on it.
        assert_eq!(
            board.posts().len(),
            1,
            "the post never reached the board, so the wake was never tested"
        );
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(90),
            "a post for another reader ended the wait"
        );
    }

    /// A post that lands between the tool reading the board's version and taking
    /// the posts must still be returned: reading the version after the take
    /// leaves the wait sitting behind the very post it was woken for, for the
    /// whole timeout (forever with `timeout_ms: 0`).
    #[tokio::test]
    async fn waiting_catches_a_post_that_lands_while_it_takes_the_board() {
        let spawner = FakeSpawner::new();
        let board = WaitBoard::active("audit");

        board.land_a_post_in_the_first_take("@coordinator the loader is fixed");

        SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [{ "prompt": "build the login" }] })),
                &context(),
            )
            .await
            .expect("spawned");

        let board_tool: Arc<dyn crate::board_tools::SwarmBoard> = board.clone();
        let output = AgentWaitTool::new(spawner)
            .with_board(board_tool)
            .execute(&call(json!({ "timeout_ms": 500 })), &context())
            .await
            .expect("waited");

        assert!(
            output.content.contains("the loader is fixed"),
            "the post the wait was woken for was missed: {}",
            output.content
        );
    }

    /// A member that reports and starts its next turn at once — a peer's post
    /// was buffered behind the turn it just finished — is `Working` the moment
    /// its report exists. The wait must return that report instead of waiting
    /// out its whole timeout for the member to go idle.
    #[tokio::test]
    async fn waiting_returns_the_report_of_a_member_that_reported_and_kept_working() {
        let spawner = FakeSpawner::new();
        let member = spawner.start_a_member();

        // The wake is buffered behind the running turn, so ending the turn
        // publishes the report and starts the buffered input in one step.
        spawner
            .registry()
            .wake(&member, "check the loader".to_owned())
            .expect("the message is buffered");

        let finishing = spawner.clone();
        let agent = member.clone();

        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            finishing.finish(&agent, ChildStatus::Sleeping, "three call sites", 2);
        });

        // An unbounded wait: only the report can end it.
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            AgentWaitTool::new(spawner).execute(
                &call(json!({ "agents": [member], "timeout_ms": 0 })),
                &context(),
            ),
        )
        .await
        .expect("the wait ends with the report")
        .expect("waited");

        assert!(
            output.content.contains("three call sites"),
            "the report of a member that kept working was not returned: {}",
            output.content
        );
        assert!(
            output.content.contains("still working: a1"),
            "the member is working again, and that is worth saying: {}",
            output.content
        );
    }

    #[tokio::test]
    async fn waiting_for_an_unknown_agent_is_an_error() {
        let spawner = FakeSpawner::new();
        let error = AgentWaitTool::new(spawner)
            .execute(&call(json!({ "agents": ["a9"] })), &context())
            .await
            .expect_err("unknown");

        assert!(error.to_string().contains("no agent named `a9`"));
    }

    #[tokio::test]
    async fn waiting_when_nothing_was_ever_spawned_says_so() {
        let spawner = FakeSpawner::new();
        let output = AgentWaitTool::new(spawner)
            .execute(&call(json!({})), &context())
            .await
            .expect("waited");

        assert!(output.content.contains("no child agents"));
    }

    #[tokio::test]
    async fn status_shows_a_running_child_without_blocking() {
        let spawner = FakeSpawner::new();

        SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [{ "prompt": "slow work" }] })),
                &context(),
            )
            .await
            .expect("spawned");

        let started = std::time::Instant::now();
        let output = AgentStatusTool::new(spawner)
            .execute(&call(json!({})), &context())
            .await
            .expect("status");

        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert!(
            output.content.contains("a1 working general"),
            "{}",
            output.content
        );
    }

    #[tokio::test]
    async fn status_after_a_finish_points_at_agent_wait() {
        let spawner = FakeSpawner::new();

        SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [{ "prompt": "read" }] })),
                &context(),
            )
            .await
            .expect("spawned");
        spawner.finish_first(ChildStatus::Sleeping);

        let output = AgentStatusTool::new(spawner)
            .execute(&call(json!({})), &context())
            .await
            .expect("status");

        assert!(
            output.content.contains("a1 sleeping general"),
            "{}",
            output.content
        );
        assert!(output.content.contains("agent_wait"), "{}", output.content);
    }

    #[tokio::test]
    async fn status_when_nothing_was_spawned_says_so() {
        let spawner = FakeSpawner::new();
        let output = AgentStatusTool::new(spawner)
            .execute(&call(json!({})), &context())
            .await
            .expect("status");

        assert!(output.content.contains("no child agents"));
    }

    #[test]
    fn the_tools_declare_their_effects() {
        let spawner = FakeSpawner::new();

        assert_eq!(
            SpawnAgentsTool::new(spawner.clone()).effect(),
            ToolEffect::Control
        );
        assert_eq!(
            AgentWaitTool::new(spawner.clone()).effect(),
            ToolEffect::ReadOnly
        );
        assert_eq!(
            AgentStatusTool::new(spawner.clone()).effect(),
            ToolEffect::ReadOnly
        );

        for tool in [
            Box::new(AgentSteerTool::new(spawner.clone() as Arc<dyn AgentSpawner>))
                as Box<dyn Tool>,
            Box::new(AgentRemoveTool::new(
                spawner.clone() as Arc<dyn AgentSpawner>
            )),
            Box::new(AgentUpdateTool::new(spawner as Arc<dyn AgentSpawner>)),
        ] {
            assert_eq!(tool.effect(), ToolEffect::Control, "{}", tool.spec().name);
        }
    }

    #[tokio::test]
    async fn a_failed_start_reports_which_agent_failed() {
        #[derive(Debug)]
        struct Refusing;

        #[async_trait::async_trait]
        impl AgentSpawner for Refusing {
            fn role(&self, _name: &str) -> Option<RoleProfile> {
                Some(RoleProfile::default())
            }

            fn registry(&self) -> AgentRegistry {
                AgentRegistry::new(AgentLimits::default())
            }

            fn preflight(&self, selection: &SpawnSelection) -> Result<ChildProfile, String> {
                Ok(inherited_profile(&selection.parent))
            }

            fn worktrees(&self) -> Arc<dyn Worktrees> {
                Arc::new(NoWorktrees)
            }

            async fn start(&self, _request: SpawnRequest) -> Result<(), String> {
                Err("provider is unavailable".to_owned())
            }

            async fn steer(
                &self,
                _agent: &AgentId,
                _message: String,
            ) -> Result<WakeOutcome, String> {
                Err("this test spawner starts nothing".to_owned())
            }

            async fn remove(&self, _agents: &[AgentId]) -> Result<(), String> {
                Err("this test spawner starts nothing".to_owned())
            }

            async fn update(
                &self,
                _agent: &AgentId,
                _model: Option<String>,
                _reasoning_effort: Option<String>,
            ) -> Result<ChildProfile, String> {
                Err("this test spawner starts nothing".to_owned())
            }
        }

        let error = SpawnAgentsTool::new(Arc::new(Refusing))
            .execute(&call(json!({ "agents": [{ "prompt": "x" }] })), &context())
            .await
            .expect_err("failed");

        assert!(matches!(error, ToolError::Failed(_)));
        assert!(error.to_string().contains("could not start a1"));
        assert!(error.to_string().contains("provider is unavailable"));
    }

    // -----------------------------------------------------------------------
    // member control: steering, removal, model changes, names and groups
    // -----------------------------------------------------------------------

    fn member_tools(spawner: &Arc<FakeSpawner>) -> Vec<Box<dyn Tool>> {
        let spawner = Arc::clone(spawner) as Arc<dyn AgentSpawner>;

        vec![
            Box::new(AgentSteerTool::new(Arc::clone(&spawner))),
            Box::new(AgentRemoveTool::new(Arc::clone(&spawner))),
            Box::new(AgentUpdateTool::new(Arc::clone(&spawner))),
            Box::new(AgentWaitTool::new(Arc::clone(&spawner))),
            Box::new(AgentStatusTool::new(spawner)),
        ]
    }

    fn tool_named<'a>(tools: &'a [Box<dyn Tool>], name: &str) -> &'a dyn Tool {
        tools
            .iter()
            .map(AsRef::as_ref)
            .find(|tool| tool.spec().name == name)
            .unwrap_or_else(|| panic!("no tool named {name}"))
    }

    async fn run(tool: &dyn Tool, arguments: serde_json::Value) -> Result<String, ToolError> {
        tool.execute(&ToolCall::new("c", tool.spec().name, arguments), &context())
            .await
            .map(|output| output.content)
    }

    #[tokio::test]
    async fn the_member_tools_are_offered_only_while_a_member_exists() {
        let spawner = FakeSpawner::new();
        let tools = member_tools(&spawner);
        let caller = AgentId::root();

        for tool in &tools {
            assert_eq!(
                tool.availability(&caller),
                Availability::Unavailable("no child agents in this session".to_owned()),
                "{} before any member",
                tool.spec().name
            );
        }

        // `spawn_agents` is how the first member comes to exist, so it stays
        // static whatever the registry holds.
        assert_eq!(
            SpawnAgentsTool::new(spawner.clone()).availability(&caller),
            Availability::Always
        );

        let id = spawner.start_a_member();

        for tool in &tools {
            assert_eq!(
                tool.availability(&caller),
                Availability::Offered,
                "{} after a member started",
                tool.spec().name
            );
        }

        spawner.registry().remove(&[id]).expect("removed");

        for tool in &tools {
            assert_eq!(
                tool.availability(&caller),
                Availability::Unavailable("no child agents in this session".to_owned()),
                "{} after the only member was removed",
                tool.spec().name
            );
        }
    }

    #[tokio::test]
    async fn steering_a_sleeping_member_starts_its_next_turn() {
        let spawner = FakeSpawner::new();

        spawner.start_a_member();
        spawner.finish(&AgentId::new("a1"), ChildStatus::Sleeping, "first", 1);

        let tools = member_tools(&spawner);
        let content = run(
            tool_named(&tools, "agent_steer"),
            json!({ "agent": "a1", "message": "count the tests" }),
        )
        .await
        .expect("steered");

        assert_eq!(content, "`a1` (worker-1) is working on your message.");
        assert_eq!(spawner.registry.working(), 1);
    }

    #[tokio::test]
    async fn steering_a_working_member_buffers_the_message_for_its_next_turn() {
        let spawner = FakeSpawner::new();

        spawner.start_a_member();

        let tools = member_tools(&spawner);
        let content = run(
            tool_named(&tools, "agent_steer"),
            json!({ "agent": "worker-1", "message": "also count the tests" }),
        )
        .await
        .expect("steered");

        assert_eq!(
            content,
            "`a1` is working; your message becomes its next turn's input."
        );
    }

    /// A working member with a live turn is handed the message at its next step
    /// boundary, and the tool says so.
    #[tokio::test]
    async fn steering_a_working_member_with_a_live_turn_delivers_mid_turn() {
        let spawner = FakeSpawner::new();
        let id = spawner.start_a_member();

        spawner.registry.attach_steering(&id, Steering::default());

        let tools = member_tools(&spawner);
        let content = run(
            tool_named(&tools, "agent_steer"),
            json!({ "agent": "worker-1", "message": "also count the tests" }),
        )
        .await
        .expect("steered");

        assert_eq!(
            content,
            "`a1` is working; your message reaches it at its next step, or as its next turn's input if \
             this one is finishing."
        );
    }

    #[tokio::test]
    async fn steering_while_the_cap_is_full_reports_the_queue() {
        let spawner = FakeSpawner::with_limits(AgentLimits {
            max_concurrent: 1,
            max_spawns_per_turn: 8,
        });

        spawner.start_a_member();
        spawner.finish(&AgentId::new("a1"), ChildStatus::Sleeping, "first", 1);
        spawner.start_member(Some("worker-2"));

        let tools = member_tools(&spawner);
        let content = run(
            tool_named(&tools, "agent_steer"),
            json!({ "agent": "a1", "message": "count the tests" }),
        )
        .await
        .expect("steered");

        assert_eq!(
            content,
            "`a1` is queued: 1 agent is working (limit 1); it starts when a slot frees."
        );
    }

    #[tokio::test]
    async fn steer_requires_a_message_and_one_member() {
        let spawner = FakeSpawner::new();

        spawner.start_a_member();

        let tools = member_tools(&spawner);
        let steer = tool_named(&tools, "agent_steer");
        let empty = run(steer, json!({ "agent": "a1", "message": "  " }))
            .await
            .expect_err("an empty message is refused");

        assert!(empty.to_string().contains("needs a message"), "{empty}");

        let unknown = run(steer, json!({ "agent": "a9", "message": "go" }))
            .await
            .expect_err("an unknown member is refused");

        assert!(unknown.to_string().contains("no agent named `a9`"));
    }

    #[tokio::test]
    async fn steering_a_group_names_the_members_to_steer_one_at_a_time() {
        let spawner = FakeSpawner::new();

        SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [{ "prompt": "work", "name": "worker", "count": 2 }] })),
                &context(),
            )
            .await
            .expect("spawned");

        let tools = member_tools(&spawner);
        let error = run(
            tool_named(&tools, "agent_steer"),
            json!({ "agent": "worker", "message": "go" }),
        )
        .await
        .expect_err("a group is not one member");

        assert_eq!(
            error.to_string(),
            "`worker` names 2 agents; steer them one at a time: worker-1, worker-2"
        );
    }

    #[tokio::test]
    async fn a_removed_member_cannot_be_steered() {
        let spawner = FakeSpawner::new();

        spawner.start_a_member();

        let tools = member_tools(&spawner);
        run(
            tool_named(&tools, "agent_remove"),
            json!({ "agents": ["a1"] }),
        )
        .await
        .expect("removed");

        let status = AgentStatusTool::new(spawner);
        let live = status
            .execute(&call(json!({})), &context())
            .await
            .expect("live");
        assert!(!live.content.contains("a1"), "{}", live.content);
        let history = status
            .spawner
            .registry()
            .snapshots_of(&[AgentId::new("a1")]);
        assert_eq!(history[0].status, ChildStatus::Removed);

        let error = run(
            tool_named(&tools, "agent_steer"),
            json!({ "agent": "a1", "message": "go" }),
        )
        .await
        .expect_err("a removed member cannot be woken");

        assert_eq!(error.to_string(), "`a1` was removed; it cannot be woken");
    }

    #[tokio::test]
    async fn removing_names_each_member_and_keeps_its_worktree() {
        let mut spawner = FakeSpawner::new();

        Arc::get_mut(&mut spawner).expect("sole owner").worktrees = Arc::new(StaticWorktrees);

        SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [
                    { "prompt": "edit it", "isolation": "worktree", "name": "writer" }
                ] })),
                &context(),
            )
            .await
            .expect("spawned");

        let tools = member_tools(&spawner);
        let content = run(
            tool_named(&tools, "agent_remove"),
            json!({ "agents": ["writer"] }),
        )
        .await
        .expect("removed");

        assert!(content.contains("removed a1 (writer)"), "{content}");
        assert!(
            content.contains("Their worktrees and branches were kept."),
            "{content}"
        );
        assert!(
            content.contains("worktree /state/worktrees/a1 (dx/s1/a1)"),
            "{content}"
        );
        assert_eq!(spawner.registry.working(), 0);
    }

    #[tokio::test]
    async fn removing_a_group_removes_every_member_of_it_and_an_empty_list_is_refused() {
        let spawner = FakeSpawner::new();

        SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [
                    { "prompt": "one", "name": "worker", "count": 2 }
                ] })),
                &context(),
            )
            .await
            .expect("spawned");

        let tools = member_tools(&spawner);
        let remove = tool_named(&tools, "agent_remove");
        let empty = run(remove, json!({ "agents": [] }))
            .await
            .expect_err("an empty list removes nothing");

        assert!(empty.to_string().contains("at least one member"), "{empty}");

        let content = run(remove, json!({ "agents": ["worker"] }))
            .await
            .expect("removed");

        assert!(
            content.contains("removed a1 (worker-1), a2 (worker-2)"),
            "{content}"
        );
        assert!(!spawner.registry.has_members());
    }

    #[tokio::test]
    async fn setting_a_model_repins_an_idle_member_and_reports_the_change() {
        let spawner = FakeSpawner::new();

        spawner.start_a_member();
        spawner.finish(&AgentId::new("a1"), ChildStatus::Sleeping, "first", 1);

        let tools = member_tools(&spawner);
        let content = run(
            tool_named(&tools, "agent_update"),
            json!({ "agent": "a1", "model": "openrouter:vendor/cheap", "reasoning_effort": "high" }),
        )
        .await
        .expect("model changed");

        assert_eq!(
            content,
            "`a1` (worker-1) will use `openrouter:vendor/cheap` with reasoning effort `high` from \
             its next turn; its conversation is kept."
        );

        let profile = spawner
            .registry
            .profile(&AgentId::new("a1"))
            .expect("profile");

        assert_eq!(profile.model, "vendor/cheap");
        assert_eq!(profile.route.as_deref(), Some("openrouter"));
        assert_eq!(profile.reasoning_effort, ReasoningEffort::High);
    }

    #[tokio::test]
    async fn setting_a_model_is_refused_while_the_member_works_or_names_nothing() {
        let spawner = FakeSpawner::new();

        spawner.start_a_member();

        let tools = member_tools(&spawner);
        let set = tool_named(&tools, "agent_update");
        let working = run(
            set,
            json!({ "agent": "a1", "model": "openrouter:vendor/cheap" }),
        )
        .await
        .expect_err("a working member keeps its model");

        assert!(working.to_string().contains("is working"), "{working}");

        let nothing = run(set, json!({ "agent": "a1" }))
            .await
            .expect_err("nothing to change");

        assert!(
            nothing
                .to_string()
                .contains("needs a model, a reasoning effort, or both"),
            "{nothing}"
        );
    }

    #[tokio::test]
    async fn a_named_group_expands_to_numbered_members_and_a_taken_name_is_refused() {
        let spawner = FakeSpawner::new();

        let output = SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [{ "prompt": "work", "name": "worker", "count": 2 }] })),
                &context(),
            )
            .await
            .expect("spawned");

        let started = spawner.started();

        assert_eq!(started.len(), 2);
        assert_eq!(started[0].name.as_deref(), Some("worker-1"));
        assert_eq!(started[0].group.as_deref(), Some("worker"));
        assert_eq!(started[1].name.as_deref(), Some("worker-2"));
        assert!(
            output.content.contains("a1 @worker-1 started"),
            "{}",
            output.content
        );
        assert!(
            output.content.contains("a2 @worker-2 started"),
            "{}",
            output.content
        );

        let duplicate = SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [{ "prompt": "work", "name": "worker-2" }] })),
                &context(),
            )
            .await
            .expect_err("the name is taken");

        assert!(
            duplicate.to_string().contains("already an address"),
            "{duplicate}"
        );
        assert_eq!(spawner.started().len(), 2, "nothing new started");
    }

    #[tokio::test]
    async fn a_single_named_member_has_a_name_and_no_group() {
        let spawner = FakeSpawner::new();

        SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [{ "prompt": "work", "name": "writer" }] })),
                &context(),
            )
            .await
            .expect("spawned");

        let started = spawner.started();

        assert_eq!(started[0].name.as_deref(), Some("writer"));
        assert_eq!(started[0].group, None);
    }

    #[tokio::test]
    async fn a_count_without_a_name_or_out_of_range_is_refused() {
        let spawner = FakeSpawner::new();
        let tool = SpawnAgentsTool::new(spawner.clone());

        for arguments in [
            json!({ "agents": [{ "prompt": "work", "count": 2 }] }),
            json!({ "agents": [{ "prompt": "work", "name": "worker", "count": 0 }] }),
            json!({ "agents": [{ "prompt": "work", "name": "worker", "count": 9 }] }),
            json!({ "agents": [{ "prompt": "work", "name": "Worker" }] }),
            json!({ "agents": [{ "prompt": "work", "name": "all" }] }),
        ] {
            assert!(
                tool.execute(&call(arguments.clone()), &context())
                    .await
                    .is_err(),
                "{arguments} is refused"
            );
        }

        assert!(spawner.started().is_empty(), "nothing started");
    }

    #[tokio::test]
    async fn the_per_call_cap_counts_expanded_members() {
        let spawner = FakeSpawner::new();

        let error = SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [
                    { "prompt": "one", "name": "worker", "count": 8 },
                    { "prompt": "two", "name": "extra" }
                ] })),
                &context(),
            )
            .await
            .expect_err("nine members exceed the cap");

        assert!(error.to_string().contains("at most 8 agents"), "{error}");
        assert!(spawner.started().is_empty());
    }

    /// Spawn one batch through the tool, for tests that only care about the
    /// requests it produced.
    async fn spawn_batch(
        tool: &SpawnAgentsTool,
        agents: serde_json::Value,
    ) -> Result<(), ToolError> {
        tool.execute(&call(json!({ "agents": agents })), &context())
            .await
            .map(|_| ())
    }

    #[tokio::test]
    async fn a_group_address_cannot_collide_with_a_member_name() {
        let one = json!({ "prompt": "one", "name": "worker" });
        let group = json!({ "prompt": "two", "name": "worker", "count": 2 });

        // A member named `worker` first: a later group of that name would be
        // shadowed, because `resolve` prefers a name over a group.
        let spawner = FakeSpawner::new();
        let tool = SpawnAgentsTool::new(spawner.clone());

        spawn_batch(&tool, json!([one]))
            .await
            .expect("the member starts");

        let error = spawn_batch(&tool, json!([group]))
            .await
            .expect_err("the group would shadow the member");

        assert!(error.to_string().contains("already an address"), "{error}");
        assert_eq!(spawner.started().len(), 1, "nothing new started");

        // The other order: the group exists, then a member takes its name.
        let spawner = FakeSpawner::new();
        let tool = SpawnAgentsTool::new(spawner.clone());

        spawn_batch(&tool, json!([group]))
            .await
            .expect("the group starts");

        let error = spawn_batch(&tool, json!([one]))
            .await
            .expect_err("the member name would shadow the group");

        assert!(error.to_string().contains("already an address"), "{error}");
        assert_eq!(spawner.started().len(), 2, "nothing new started");

        // And inside one batch, both orders, where nothing exists yet: the
        // addresses collide with each other before any spawn side effect.
        for agents in [json!([group, one]), json!([one, group])] {
            let spawner = FakeSpawner::new();
            let tool = SpawnAgentsTool::new(spawner.clone());

            let error = spawn_batch(&tool, agents)
                .await
                .expect_err("the batch takes one address twice");

            assert!(
                error
                    .to_string()
                    .contains("both a member name and a group name"),
                "{error}"
            );
            assert!(spawner.started().is_empty(), "nothing started");
        }
    }

    #[tokio::test]
    async fn updating_a_removed_member_by_id_and_a_group_use_the_registry_messages() {
        let spawner = FakeSpawner::new();

        SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [{ "prompt": "work", "name": "worker", "count": 2 }] })),
                &context(),
            )
            .await
            .expect("spawned");

        let tools = member_tools(&spawner);
        let update = tool_named(&tools, "agent_update");
        let group = run(
            update,
            json!({ "agent": "worker", "model": "openrouter:vendor/cheap" }),
        )
        .await
        .expect_err("a group is more than one member");

        assert_eq!(
            group.to_string(),
            "`worker` names 2 agents; update them one at a time: worker-1, worker-2"
        );

        for id in ["a1", "a2"] {
            spawner.finish(&AgentId::new(id), ChildStatus::Sleeping, "first", 1);
        }

        spawner
            .registry
            .remove(&[AgentId::new("a1")])
            .expect("removed");

        let removed = run(
            update,
            json!({ "agent": "a1", "model": "openrouter:vendor/cheap" }),
        )
        .await
        .expect_err("a removed member cannot change its model");

        assert_eq!(
            removed.to_string(),
            "`a1` was removed; its model cannot be changed"
        );
    }

    #[tokio::test]
    async fn waiting_on_a_name_returns_that_members_report() {
        let spawner = FakeSpawner::new();

        SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [{ "prompt": "work", "name": "worker" }] })),
                &context(),
            )
            .await
            .expect("spawned");
        spawner.finish(&AgentId::new("a1"), ChildStatus::Sleeping, "counted", 2);

        let tools = member_tools(&spawner);
        let content = run(
            tool_named(&tools, "agent_wait"),
            json!({ "agents": ["worker"] }),
        )
        .await
        .expect("waited");

        assert!(content.contains("counted"), "{content}");
    }

    #[tokio::test]
    async fn waiting_returns_the_next_report_not_the_one_already_read() {
        let spawner = FakeSpawner::new();

        spawner.start_a_member();
        spawner.finish(&AgentId::new("a1"), ChildStatus::Sleeping, "FIRST", 1);

        let tools = member_tools(&spawner);
        run(
            tool_named(&tools, "agent_steer"),
            json!({ "agent": "a1", "message": "do it again" }),
        )
        .await
        .expect("steered");

        let wait = run(
            tool_named(&tools, "agent_wait"),
            json!({ "agents": ["a1"], "timeout_ms": 2_000 }),
        );
        let finish = async {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            spawner.finish(&AgentId::new("a1"), ChildStatus::Sleeping, "SECOND", 2);
        };

        let (content, ()) = tokio::join!(wait, finish);
        let content = content.expect("waited");

        assert!(content.contains("SECOND"), "{content}");
        assert!(
            !content.contains("FIRST"),
            "the old report is not returned: {content}"
        );
    }

    #[tokio::test]
    async fn status_lists_the_name_model_turns_and_steps() {
        let spawner = FakeSpawner::new();

        SpawnAgentsTool::new(spawner.clone())
            .execute(
                &call(json!({ "agents": [{ "prompt": "work", "name": "worker" }] })),
                &live_spawn_context(),
            )
            .await
            .expect("spawned");
        spawner.finish(&AgentId::new("a1"), ChildStatus::Sleeping, "done", 5);

        let tools = member_tools(&spawner);
        let content = run(
            tool_named(&tools, "agent_status"),
            json!({ "agents": ["worker"] }),
        )
        .await
        .expect("status");

        assert!(
            content.starts_with("a1 @worker sleeping general parent/model-a turns 1"),
            "{content}"
        );
        assert!(content.contains("5 steps"), "{content}");
    }
}
