//! Composition: turn resolved settings into a runnable agent session.

mod tools;

use std::sync::Arc;
use std::time::Duration;

use dx_core::agent::{Agent, AgentConfig, AgentModelProfile, SystemPrompts};
use dx_core::context::{Projection, resolve_output_budget};
use dx_core::message::Conversation;
use dx_core::policy::{Mode, Policy};
use dx_core::provider::{ModelInfo, Provider, ReasoningEffort, ReasoningProfile};

use dx_core::SpawnContext;
use dx_core::question::QuestionRouter;
use dx_core::readscope::ReadScope;
use dx_core::sandbox::Sandbox;
use dx_core::tool::{ToolContext, ToolRegistry};
use dx_tools::ManagedProcesses;
use dx_tools::recall::SessionRecall;

use crate::children::RootView;
use crate::compaction::ModelCompactor;
use crate::config::{ConfigError, Settings};
use crate::instructions::Instructions;
use crate::model_select::ModelPin;
use crate::providers::{Catalog, Route, RouteCell, RouteSelector, RoutingProvider};
use crate::session::SessionJournal;
use crate::skills::SkillCatalog;

use crate::system_prompt::system_prompt;

/// Discovery state for the provider's model catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogState {
    Pending,
    Loaded,
    Failed,
}

/// Credential-name-only recipe for starting an interactive MCP generation.
#[derive(Clone)]
pub(crate) struct McpStartup {
    pub configs: Vec<dx_mcp::ServerConfig>,
    pub timeout: Duration,
    pub proxy: dx_http::ProxyPolicy,
}

/// The inputs both system prompts are rendered from.
///
/// Kept so a deferred MCP install can rebuild the prompts from the settled
/// registry without re-resolving configuration or re-reading instructions.
pub(crate) struct PromptInputs {
    pub settings: Settings,
    pub instructions: Instructions,
}

/// A ready-to-run agent plus the state owned by one process.
pub struct Session {
    pub agent: Agent,
    pub conversation: Conversation,
    pub nested_audit: Vec<dx_core::codemode::AuditCall>,
    /// Display-only reasoning restored alongside `conversation`; never part of
    /// the messages sent to a provider.
    pub reasoning_history: Vec<dx_core::event::HistoryReasoning>,
    pub processes: Arc<ManagedProcesses>,
    /// Skills discovered from the configured roots for this process.
    pub skills: Arc<SkillCatalog>,
    pub journal: Option<Arc<SessionJournal>>,
    pub model_catalog: Vec<ModelInfo>,
    /// Per-model reasoning overrides from configuration.
    pub reasoning_models: std::collections::BTreeMap<String, crate::config::ModelReasoningSection>,
    /// The configured automatic-compaction percentages, re-resolved for every
    /// model change instead of being persisted with the session.
    pub(crate) compaction: crate::config::CompactionSettings,
    pub mode: Mode,
    /// Whether a credential is active for this session.
    pub has_credentials: bool,
    pub max_output_tokens_setting: Option<u32>,
    pub max_output_bytes: usize,
    pub context_limit_override: Option<u64>,
    pub context_limit_fallback: u64,
    pub(crate) provider: Arc<dyn Provider>,
    /// The routing façade behind `provider`, when the session was built around
    /// both catalogs. `None` for a session built with a test provider.
    pub(crate) routing: Option<Arc<RoutingProvider>>,
    /// The canonical LiteLLM endpoint in force for `routing`.
    pub litellm_base_url: String,
    /// The canonical config-or-default LiteLLM endpoint (`provider.litellm_base_url`
    /// or `dx_litellm::DEFAULT_BASE_URL`), used when a logout or blank-URL login
    /// clears the saved URL.
    pub litellm_config_base_url: String,
    /// The canonical `LITELLM_BASE_URL` environment override, when set.
    pub litellm_base_url_env: Option<String>,
    pub(crate) catalog: CatalogState,
    pub(crate) catalog_timeout: Duration,
    /// The provider the selected model belongs to, so a request for a
    /// duplicated id goes where the user picked.
    /// The same choice, seen by the agent's provider handle at request time.
    pub(crate) route_cell: RouteCell,
    /// A warning produced by the last picker selection, reported by the caller
    /// that has an event stream to send it on.
    selection_warning: Option<String>,
    /// Session-wide child agents, when the feature is enabled.
    pub agents: Option<Arc<crate::spawner::SpawnerState>>,
    /// The task graph shared with the task tools.
    pub tasks: Option<Arc<dx_tools::task_tools::SharedTasks>>,
    /// The session later records go to, shared with the recall tool so it
    /// always skips the conversation the model already has.
    pub current_session: Arc<std::sync::Mutex<Option<String>>>,
    /// Where a tool's returned images are stored, shared with `read_file` so it
    /// always writes into the session that is live now.
    pub attachments: Arc<crate::attachments::SessionAttachments>,
    /// Started MCP servers. Dropping the session shuts them down.
    pub mcp: dx_mcp::McpHub,
    /// An MCP startup the driver must run, when the build deferred it so the
    /// first frame does not wait for a remote handshake. Taken once.
    pub(crate) deferred_mcp: Option<McpStartup>,
    /// The registry before MCP tools were registered. An install rebuilds from
    /// this base, so a second install replaces tools instead of stacking them.
    pub(crate) base_tools: Arc<ToolRegistry>,
    /// What both system prompts are rendered from.
    pub(crate) prompt_inputs: Arc<PromptInputs>,
    /// The child factory's shared view of the root's tools and prompts.
    pub(crate) child_view: Option<Arc<std::sync::RwLock<RootView>>>,
    /// The swarm watchdog task, stopped and joined by teardown.
    pub(crate) watchdog: Option<crate::swarm_hub::WatchdogTask>,
}

impl Session {
    /// Point session recall and attachment storage at the session later
    /// records go to.
    ///
    /// The recall tool holds a clone of this cell for the life of the process,
    /// so `/new-session` and `/resume` re-point it instead of leaving recall
    /// pinned to the first session of the run. Started processes keep running
    /// and stay listable across the switch.
    pub fn set_current_session(&self, id: Option<String>) {
        self.processes.advance_session();

        // Image storage follows the same session for the same reason: a resumed
        // attachment must land in the directory its journal will read.
        self.attachments.set_session(
            id.as_deref()
                .and_then(|id| crate::session::SessionId::parse(id).ok()),
        );
        *self
            .current_session
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = id;
    }

    /// Replace the LiteLLM endpoint and credential on the live routing façade.
    ///
    /// `/login litellm` and `/logout litellm` change the saved gateway URL as
    /// well as the key, so the routing provider rebuilds its client for the
    /// new endpoint before anything is recorded. A failure leaves the previous
    /// endpoint, client, and catalog untouched and is returned to the caller.
    pub(crate) fn set_litellm_endpoint(
        &mut self,
        base_url: String,
        key: Option<&str>,
    ) -> Result<(), dx_core::ProviderError> {
        let canonical = dx_litellm::url::LiteLlmUrl::parse(&base_url)
            .map_err(|error| dx_core::ProviderError::Other(error.to_string()))?
            .canonical();

        if let Some(routing) = &self.routing {
            routing.set_litellm_endpoint(canonical.clone(), key)?;
        }

        self.litellm_base_url = canonical;
        self.has_credentials = self.routing.as_ref().is_some_and(|r| r.has_credentials());
        self.model_catalog.clear();
        self.catalog = CatalogState::Pending;
        self.publish_catalog();

        Ok(())
    }

    pub fn catalog_pending(&self) -> bool {
        self.catalog == CatalogState::Pending
    }

    pub fn catalog_warm(&self) -> bool {
        self.model_catalog
            .iter()
            .any(|row| row.provider.as_deref() == Some(self.selected_route().id()))
    }

    pub async fn seed_catalog(&mut self) {
        if let Some(routing) = &self.routing {
            let cache = routing.cached_catalog().await;
            let _ = self.apply_catalog(Ok(cache));
            self.catalog = CatalogState::Pending;
        }
    }

    /// Install immediately, but format disabled-tool warnings only as the
    /// consumer advances. Capture names, never live connections, across cutovers.
    pub(crate) fn replace_mcp(
        &mut self,
        hub: dx_mcp::McpHub,
    ) -> impl Iterator<Item = String> + use<> {
        self.mcp = hub;
        self.publish_mcp_tools()
    }

    /// Rebuild the root registry, both prompts and the child view from the
    /// current MCP hub without replacing any connection.
    ///
    /// `[tools] disabled`, mode trust, codemode and child inheritance all read
    /// from the same base and the same live hub, so a single-server stop or
    /// resume republishes exactly like a whole-generation install.
    pub(crate) fn publish_mcp_tools(&mut self) -> impl Iterator<Item = String> + use<> {
        let inputs = Arc::clone(&self.prompt_inputs);
        let settings = &inputs.settings;
        let mut tools = (*self.base_tools).clone();
        self.mcp.register_into(&mut tools);
        let offered: std::collections::HashSet<String> = self
            .mcp
            .tool_names()
            .into_iter()
            .map(str::to_owned)
            .collect();
        let running_servers: Vec<String> = self
            .mcp
            .states()
            .iter()
            .filter(|(_, state)| matches!(state, dx_mcp::ServerState::Ready { .. }))
            .map(|(name, _)| name.clone())
            .collect();
        withhold_tools(&mut tools, settings);

        let (coding, plan) = self.render_prompts(&tools);
        let tools = Arc::new(tools);

        self.agent.set_tools(Arc::clone(&tools));
        self.agent.set_system_prompts(coding.clone(), plan.clone());

        if let Some(view) = &self.child_view {
            *view.write().unwrap_or_else(|poison| poison.into_inner()) = RootView {
                tools,
                system_coding: coding,
                system_plan: plan,
            };
        }

        let mut previous = None;
        std::iter::from_fn(move || {
            use std::ops::Bound::{Excluded, Unbounded};
            let disabled = &inputs.settings.tool_disabled;
            let start = previous.as_ref().map_or(Unbounded, Excluded);
            let name = disabled
                .range::<String, _>((start, Unbounded))
                .find(|name| {
                    if !dx_mcp::is_mcp_name(name) || offered.contains(*name) {
                        return false;
                    }
                    let Some(config) = inputs
                        .settings
                        .mcp_servers
                        .iter()
                        .find(|config| model_tool_belongs_to_server(name, &config.name))
                    else {
                        return true;
                    };
                    running_servers.iter().any(|server| server == &config.name)
                })?;
            previous = Some(name.clone());
            tracing::warn!(target: "dx::mcp", "disabled MCP tool unavailable");
            Some(format!(
                "`tools.disabled` names `{name}`, which no running MCP server offers"
            ))
        })
    }

    /// Swap the provider credentials at a turn boundary.
    ///
    /// Only the named client is replaced. The billing pin stays intact, but
    /// the catalog returns to `Pending` because discovery may see new models.
    pub fn set_credential(&mut self, route: Route, key: Option<&str>) -> Result<(), BuildError> {
        let routing = self.routing.as_ref().ok_or_else(|| {
            BuildError::InvalidConfig("this session has no provider to authorize".to_owned())
        })?;

        routing.set_credential(route, key)?;

        let has_credentials = routing.has_credentials();

        self.model_catalog.clear();
        self.catalog = CatalogState::Pending;
        self.has_credentials = has_credentials;
        self.publish_catalog();

        Ok(())
    }

    fn render_prompts(&self, tools: &ToolRegistry) -> (String, String) {
        let settings = &self.prompt_inputs.settings;
        let instructions = &self.prompt_inputs.instructions;
        let model = self.agent.model();
        let model_name = self
            .model_catalog
            .iter()
            .find(|row| row.id == model)
            .map_or(model, |row| row.display_name());

        (
            system_prompt(
                settings,
                instructions,
                &self.skills,
                model,
                model_name,
                Mode::Coding,
                tools,
            ),
            system_prompt(
                settings,
                instructions,
                &self.skills,
                model,
                model_name,
                Mode::Plan,
                tools,
            ),
        )
    }

    /// Re-render both prompts so the environment names the selected model.
    fn refresh_prompts(&mut self) {
        let mut tools = (*self.base_tools).clone();
        self.mcp.register_into(&mut tools);
        withhold_tools(&mut tools, &self.prompt_inputs.settings);
        let (coding, plan) = self.render_prompts(&tools);
        self.agent.set_system_prompts(coding.clone(), plan.clone());

        if let Some(view) = &self.child_view {
            let mut view = view.write().unwrap_or_else(|poison| poison.into_inner());
            view.system_coding = coding;
            view.system_plan = plan;
        }
    }

    /// The compaction client for a provider, sharing the conversation id.
    fn compactor_for(&self, provider: Arc<dyn Provider>) -> Arc<ModelCompactor> {
        let compactor = Arc::new(ModelCompactor::new(provider));

        compactor.set_session_id(self.session_id());

        compactor
    }

    /// The conversation later records go to.
    fn session_id(&self) -> Option<String> {
        self.journal
            .as_ref()
            .map(|journal| journal.id().to_string())
    }

    /// Record a catalog result and refresh the current model's profile.
    ///
    /// A profile error leaves the previous limits intact; callers should report
    /// it and continue with the fallback profile.
    pub fn apply_catalog(
        &mut self,
        result: Result<Catalog, String>,
    ) -> Result<Option<String>, String> {
        match result {
            Ok(catalog) => {
                self.model_catalog = catalog.models;
                self.catalog = CatalogState::Loaded;
            }
            Err(_) => {
                self.model_catalog.clear();
                self.catalog = CatalogState::Failed;
            }
        }

        self.publish_catalog();

        let model = self.agent.model().to_owned();
        if model.trim().is_empty() {
            // A model-less session keeps its empty profile: catalog metadata
            // stays available for the picker without selecting a model on the
            // user's behalf.
            return Ok(None);
        }

        let route = self.selected_route();
        let selection = self.preview_model_selection(&model, route)?;

        Ok(self.install_model_selection(selection))
    }

    /// Hand the current catalog to the child spawner, so a pin resolves against
    /// the rows the parent sees rather than against what discovery found once.
    fn publish_catalog(&self) {
        if let Some(agents) = &self.agents {
            agents.set_catalog(&self.model_catalog);
        }
    }

    pub fn pinned_provider(&self) -> Arc<dyn Provider> {
        self.routing.as_ref().map_or_else(
            || Arc::clone(&self.provider),
            |routing| RouteSelector::snapshot(Arc::clone(routing), &self.route_cell),
        )
    }

    /// Persist the exact billing selection before inference.
    pub async fn record_turn_route(&mut self) -> Result<(), dx_core::AgentError> {
        self.agent
            .set_compactor(self.compactor_for(self.pinned_provider()));
        if let Some(journal) = &self.journal {
            journal
                .record_settings_with_provider(
                    Some(self.agent.model().to_owned()),
                    self.mode,
                    self.agent.reasoning_effort(),
                    Some(self.selected_route().id().to_owned()),
                )
                .await
                .map_err(|error| dx_core::AgentError::Journal(error.to_string()))?;
        }

        Ok(())
    }

    /// The provider the next request is routed to.
    pub fn selected_route(&self) -> Route {
        *self
            .route_cell
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Switch models using only the exact metadata for the selected pin.
    #[cfg(test)]
    pub fn select_model(&mut self, model: &str) -> Result<Option<String>, String> {
        let pin = ModelPin::parse(model)?;
        let selection = self.preview_model_selection(&pin.model, pin.route)?;

        Ok(self.install_model_selection(selection))
    }

    #[cfg(test)]
    pub fn select_model_from_row(
        &mut self,
        model: &str,
        provider: Option<&str>,
    ) -> Result<(), String> {
        let Some(provider) = provider else {
            self.select_model(model)?;

            return Ok(());
        };

        let pin = ModelPin::from_pair(provider, model)?;
        let selection = self.preview_model_selection(&pin.model, pin.route)?;
        self.selection_warning = self.install_model_selection(selection);

        Ok(())
    }

    /// Validate and resolve an exact pin without touching live state.
    pub(crate) fn preview_model_pin(&self, pin: &ModelPin) -> Result<ModelSelection, String> {
        self.preview_model_selection(&pin.model, pin.route)
    }

    /// Install a selection that was validated before any durable write.
    ///
    /// Returns the metadata warning the selection path reports, without
    /// failing: every fallible decision happened in preview. Reasoning resets
    /// and clamps are applied silently.
    pub(crate) fn install_model_selection(&mut self, selection: ModelSelection) -> Option<String> {
        *self
            .route_cell
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = selection.route;

        let _ = self.agent.set_model_profile(selection.profile);
        let _ = self
            .agent
            .set_reasoning_profile(selection.reasoning_profile);
        self.agent.set_reasoning_effort(selection.effective_effort);
        self.refresh_prompts();

        let warning = selection.warning;
        self.selection_warning = warning.clone();

        warning
    }

    /// The warning the last [`Self::select_model_from_row`] produced.
    pub fn take_selection_warning(&mut self) -> Option<String> {
        self.selection_warning.take()
    }

    fn preview_model_selection(
        &self,
        requested: &str,
        route: Route,
    ) -> Result<ModelSelection, String> {
        let pin = ModelPin {
            route,
            model: requested.to_owned(),
        };
        let limits = crate::model_select::ModelLimits {
            context_limit_override: self.context_limit_override,
            context_limit_fallback: self.context_limit_fallback,
            max_output_tokens: self.max_output_tokens_setting,
            reasoning_models: &self.reasoning_models,
        };
        let catalog_missing = pin.catalog_row(&self.model_catalog).is_none();
        let resolved = pin.resolve(&self.model_catalog, limits)?;
        let selected_model = resolved.model;
        let context_limit = resolved.context_limit;
        let profile = AgentModelProfile {
            model: selected_model.clone(),
            context_limit: Some(context_limit),
            max_output_tokens: Some(resolved.max_output_tokens),
            compaction_threshold_percent: self
                .compaction
                .threshold_for(Some(route.id()), &selected_model),
            supports_images: resolved.supports_images,
            supports_reasoning: resolved.supports_reasoning,
            supports_parallel_tool_calls: resolved.supports_parallel_tool_calls,
        };

        let mut effective_effort = self.agent.reasoning_effort();
        if resolved.supports_reasoning == Some(false)
            && effective_effort != ReasoningEffort::Default
        {
            effective_effort = ReasoningEffort::Default;
        }
        effective_effort = resolved.reasoning_profile.clamp(effective_effort);

        let warning = (catalog_missing && self.catalog == CatalogState::Loaded).then(|| {
            format!(
                "model `{requested}` was not found in the model catalog; using a \
                 {context_limit}-token context window. Set [agent] context_limit or use /model \
                 <route:model-id> to change it"
            )
        });

        Ok(ModelSelection {
            model: selected_model,
            route,
            profile,
            reasoning_profile: resolved.reasoning_profile,
            effective_effort,
            warning,
        })
    }
}

/// A fully resolved, validated model switch that has not touched live state.
pub(crate) struct ModelSelection {
    pub(crate) model: String,
    route: Route,
    profile: AgentModelProfile,
    reasoning_profile: ReasoningProfile,
    pub(crate) effective_effort: ReasoningEffort,
    warning: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    #[error(transparent)]
    Config(#[from] ConfigError),

    #[error(transparent)]
    Provider(#[from] dx_core::ProviderError),

    #[error("invalid model configuration: {0}")]
    InvalidConfig(String),
}

/// The pieces only the binary's entry points have, needed to run child agents.
///
/// Absent means agents stay unavailable: the tools are not registered, so a
/// session built without one cannot spawn rather than spawning and failing.
#[derive(Clone)]
pub struct AgentEnv {
    pub paths: crate::state::StatePaths,
    pub ledger: Option<Arc<crate::usage::UsageLedger>>,
    pub events: dx_core::event::EventEmitter,
    /// The session actor's bounded publisher.
    pub publisher: crate::runtime::stream::Publisher,
    /// Task records from a resumed session, ready for `TaskGraph::restore`.
    pub tasks: Vec<dx_core::task::TaskRecord>,
    /// The member roster a resumed session left behind. Nothing in it runs
    /// until something wakes a member.
    pub members: Vec<dx_core::subagent::RestoredMember>,
    /// The swarm a resumed session ran last, rebuilt from its journal. A
    /// finished one comes back as history.
    pub swarm: Option<dx_core::swarm::Swarm>,
}

impl std::fmt::Debug for AgentEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentEnv")
            .field("paths", &self.paths.root)
            .field("has_ledger", &self.ledger.is_some())
            .finish()
    }
}

/// Resolved session configuration and services for the runtime actor.
pub struct SessionInputs<'a> {
    pub settings: &'a Settings,
    pub instructions: &'a Instructions,
    pub questions: Option<Arc<dyn QuestionRouter>>,
    pub model: Option<String>,
    pub mode: Mode,
    pub conversation: Conversation,
    pub projection: Option<Projection>,
    pub journal: Option<Arc<SessionJournal>>,
    pub recall: Option<Arc<dyn SessionRecall>>,
    pub agents: Option<AgentEnv>,
}

/// Build a session whose MCP startup is settled off the actor loop.
///
/// The build is a pipeline of named steps: the routing providers, the initial
/// limits, the tool registry, the agent's tool context, both system prompts, the
/// agent's configuration, the child runtime, and finally the agent and session
/// that own them. Each step takes what the earlier ones produced, so the
/// startup order is visible here and nowhere else.
pub(crate) async fn build(
    inputs: SessionInputs<'_>,
    skills: Option<Arc<SkillCatalog>>,
) -> Result<Session, BuildError> {
    let SessionInputs {
        settings,
        instructions,
        questions,
        model,
        mode,
        conversation,
        projection,
        journal,
        recall,
        agents: agents_env,
    } = inputs;

    // A model-less session starts with an empty model id and a placeholder
    // route cell: every path that can start a turn refuses without a model, so
    // the route cell is never consulted for a request until `/model` sets one.
    let (route, model) = match requested_model(settings, model) {
        Some(raw) => {
            let pin = ModelPin::parse(&raw).map_err(BuildError::InvalidConfig)?;
            (pin.route, pin.model)
        }
        None => (Route::OpenRouter, String::new()),
    };

    let routing = Arc::new(RoutingProvider::new(settings)?);
    let has_credentials = routing.has_credentials();
    let route_cell: RouteCell = Arc::new(std::sync::Mutex::new(route));
    let provider: Arc<dyn Provider> = Arc::new(RouteSelector::new(
        Arc::clone(&routing),
        Arc::clone(&route_cell),
    ));

    // Start with configured values. Metadata arrives after the first frame; no
    // chat turn is allowed to start until discovery settles.
    let limits = StartingLimits::pending(settings)?;

    let mut tools = tools::ToolSet::new(tools::ToolInputs {
        settings,
        skills,
        journal: journal.as_ref(),
        recall: recall.as_ref(),
        agent_env: agents_env.as_ref(),
    });

    let context = tool_context(settings, mode, limits, &model, questions);

    // The prompt is built from the registry MCP tools are registered into, so
    // the `<tools>` section and the registry agree once a deferred install
    // settles.
    let prompts = Prompts::render(
        settings,
        instructions,
        &tools.skills,
        &model,
        &tools.registry,
    );

    let mut config = agent_config(settings, journal.as_ref(), &model, route, limits, &prompts);

    // Child agents need the registry, the tools, and the session state, all of
    // which exist by now. The spawn tools are registered only when enabled, so a
    // session with `agents.enabled = false` cannot spawn at all rather than
    // spawning and failing.
    let children = match (settings.agents.enabled, agents_env.as_ref()) {
        (true, Some(env)) => {
            tools::ChildInputs {
                settings,
                env,
                journal: journal.as_ref(),
                provider: Arc::clone(&provider),
                routing: Arc::clone(&routing),
                route_cell: Arc::clone(&route_cell),
                context: &context,
                prompts: &prompts,
                max_output_tokens: limits.max_output_tokens,
            }
            .install(&mut tools.registry)
            .await
        }
        _ => tools::ChildTools::unavailable(),
    };

    // Conditional guidance is read from the settled registry: the agent tools
    // join it above, so the map has to be built after they are installed.
    config.conditional_guidance =
        Arc::new(crate::system_prompt::conditional_guidance(&tools.registry));

    // MCP tools are registered onto this snapshot, never onto the agent's live
    // registry, so an install can replace them instead of duplicating them.
    let base_tools = Arc::new(tools.registry);
    // The driver supplies its current tool context for each generation.
    let deferred_mcp = if !settings.mcp_servers.is_empty() {
        Some(McpStartup {
            configs: settings.mcp_servers.clone(),
            timeout: settings.mcp_startup_timeout,
            proxy: settings.proxy.clone(),
        })
    } else {
        None
    };

    let compaction_status = Arc::new(dx_core::CompactionStatus::new());
    let wake_registry = children.agents.as_ref().map(|state| state.registry.clone());
    let agent = assemble_agent(AgentParts {
        provider: Arc::clone(&provider),
        tools: Arc::clone(&base_tools),
        mode,
        config,
        context,
        projection,
        journal: journal.clone(),
        settings,
        routing: Arc::clone(&routing),
        route_cell: Arc::clone(&route_cell),
        compaction_status,
        wake_registry,
    });

    let session = Session {
        agent,
        conversation,
        nested_audit: Vec::new(),
        reasoning_history: Vec::new(),
        processes: tools.processes,
        skills: tools.skills,
        mcp: dx_mcp::McpHub::new(),
        deferred_mcp,
        base_tools,
        prompt_inputs: Arc::new(PromptInputs {
            settings: settings.clone(),
            instructions: instructions.clone(),
        }),
        child_view: children.child_view,
        watchdog: children.watchdog,
        journal,
        model_catalog: Vec::new(),
        reasoning_models: settings.reasoning_models.clone(),
        compaction: settings.compaction.clone(),
        mode,
        has_credentials,
        max_output_tokens_setting: settings.max_output_tokens,
        max_output_bytes: settings.max_output_bytes,
        context_limit_override: settings.context_limit,
        context_limit_fallback: settings.context_limit_fallback,
        provider,
        routing: Some(routing),
        litellm_base_url: settings.litellm_base_url.clone(),
        litellm_config_base_url: settings.litellm_base_url_config.clone(),
        litellm_base_url_env: settings.litellm_base_url_env.clone(),
        catalog: CatalogState::Pending,
        catalog_timeout: settings.catalog_timeout,
        route_cell,
        selection_warning: None,
        agents: children.agents,
        tasks: children.tasks,
        current_session: tools.current_session,
        attachments: tools.attachments,
    };

    Ok(session)
}

/// The model a build starts with: the caller's choice, then configuration, or
/// `None` when the session starts without a selected model.
fn requested_model(settings: &Settings, requested: Option<String>) -> Option<String> {
    requested.or_else(|| settings.model.clone())
}

/// The context limit and output budget a build starts with.
///
/// Both are configuration only: catalog metadata arrives after the first frame,
/// so the first profile always uses these.
#[derive(Clone, Copy)]
struct StartingLimits {
    context_limit: u64,
    max_output_tokens: u32,
}

impl StartingLimits {
    fn pending(settings: &Settings) -> Result<Self, BuildError> {
        let context_limit = settings
            .context_limit
            .unwrap_or(settings.context_limit_fallback)
            .max(1);
        let max_output_tokens =
            resolve_output_budget(settings.max_output_tokens, context_limit, None)
                .map_err(BuildError::InvalidConfig)?;

        Ok(Self {
            context_limit,
            max_output_tokens,
        })
    }
}

/// Both system prompts, rendered from the registry the session starts with.
///
/// Kept together because the agent switches between them on a mode change and a
/// deferred MCP install rebuilds both from the settled registry.
struct Prompts {
    coding: String,
    plan: String,
}

impl Prompts {
    fn render(
        settings: &Settings,
        instructions: &Instructions,
        skills: &SkillCatalog,
        model: &str,
        tools: &ToolRegistry,
    ) -> Self {
        Self {
            coding: system_prompt(
                settings,
                instructions,
                skills,
                model,
                model,
                Mode::Coding,
                tools,
            ),
            plan: system_prompt(
                settings,
                instructions,
                skills,
                model,
                model,
                Mode::Plan,
                tools,
            ),
        }
    }
}

/// The context every tool of this session is dispatched with.
///
/// The sandbox is discovered here, so it is either available for the life of the
/// session or absent from the start.
/// Whether a planning sandbox backend is available in this process.
pub fn sandbox_available() -> bool {
    sandbox_backend().is_some()
}

fn sandbox_backend() -> Option<Arc<dyn Sandbox>> {
    if std::env::var("DX_SANDBOX").is_ok_and(|value| value.eq_ignore_ascii_case("disabled")) {
        None
    } else {
        dx_sandbox::Bubblewrap::discover()
            .ok()
            .map(|backend| Arc::new(backend) as Arc<dyn Sandbox>)
    }
}

fn tool_context(
    settings: &Settings,
    mode: Mode,
    limits: StartingLimits,
    model: &str,
    questions: Option<Arc<dyn QuestionRouter>>,
) -> ToolContext {
    let read_scope = ReadScope::new(read_roots(settings));
    let sandbox = sandbox_backend();

    ToolContext {
        project_root: settings.root.path.clone(),
        launch_dir: settings.launch_dir.clone(),
        default_timeout: settings.default_timeout,
        max_output_bytes: settings.max_output_bytes,
        deny_env: settings.deny_env.clone(),
        extra_env: Vec::new(),
        mode,
        agent: dx_core::subagent::AgentId::root(),
        spawn: SpawnContext {
            model: model.to_owned(),
            context_limit: Some(limits.context_limit),
            max_output_tokens: Some(limits.max_output_tokens),
            reasoning_effort: settings.reasoning_effort,
            supports_images: None,
            supports_reasoning: None,
            supports_parallel_tool_calls: None,
            reasoning_profile: crate::model_select::reasoning_profile(
                &[],
                &settings.reasoning_models,
                model,
            ),
        },
        sandbox,
        read_scope: Some(read_scope),
        questions,
        max_image_encoded_bytes: settings.max_image_encoded_bytes,
        progress: None,
        search_scope: None,
        workdir: dx_core::tool::workdir_identity(&settings.launch_dir),
        home_dir: std::env::var_os("HOME").map(std::path::PathBuf::from),
    }
}

/// The configuration the root agent starts with.
fn agent_config(
    settings: &Settings,
    journal: Option<&Arc<SessionJournal>>,
    model: &str,
    route: Route,
    limits: StartingLimits,
    prompts: &Prompts,
) -> AgentConfig {
    let mut config = AgentConfig::new(model.to_owned(), prompts.coding.clone());

    config.system_prompts = SystemPrompts::ByMode {
        coding: prompts.coding.clone(),
        plan: prompts.plan.clone(),
    };
    config.max_steps = settings.max_steps;
    // Unknown image and reasoning capabilities until the catalog resolves.
    config.model = AgentModelProfile {
        model: model.to_owned(),
        context_limit: Some(limits.context_limit),
        max_output_tokens: Some(limits.max_output_tokens),
        compaction_threshold_percent: settings.compaction.threshold_for(Some(route.id()), model),
        supports_images: None,
        supports_reasoning: None,
        supports_parallel_tool_calls: None,
    };
    config.agent_id = "root".to_owned();
    config.session_id = journal
        .map(|journal| journal.id().to_string())
        .unwrap_or_default();
    config.owning_session_id = config.session_id.clone();
    config.request_namespace = format!(
        "{}-{}",
        journal
            .map(|journal| journal.id().to_string())
            .unwrap_or_else(|| "run".to_owned()),
        uuid::Uuid::new_v4()
    );

    config
}

/// Everything the root agent is built from.
struct AgentParts<'a> {
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    mode: Mode,
    config: AgentConfig,
    context: ToolContext,
    projection: Option<Projection>,
    journal: Option<Arc<SessionJournal>>,
    settings: &'a Settings,
    routing: Arc<RoutingProvider>,
    route_cell: RouteCell,
    compaction_status: Arc<dx_core::CompactionStatus>,
    wake_registry: Option<dx_core::AgentRegistry>,
}

/// Build the root agent with its journal, compactor, and profile already wired.
fn assemble_agent(parts: AgentParts<'_>) -> Agent {
    let AgentParts {
        provider,
        tools,
        mode,
        config,
        context,
        projection,
        journal,
        settings,
        routing,
        route_cell,
        compaction_status,
        wake_registry,
    } = parts;

    // Configuration alone can narrow the levels before any catalog arrives, so
    // apply it here; a later catalog application refreshes the same profile.
    let reasoning_profile = crate::model_select::reasoning_profile(
        &[],
        &settings.reasoning_models,
        &config.model.model,
    );
    let compactor = Arc::new(ModelCompactor::new(RouteSelector::snapshot(
        routing,
        &route_cell,
    )));

    compactor.set_session_id(journal.as_ref().map(|journal| journal.id().to_string()));
    let metrics_sink = journal.as_ref().map(|journal| journal.metrics_sink());

    let mut builder = Agent::builder(provider, tools, Policy::new(mode), config, context)
        .codemode(
            Arc::new(crate::codemode::ProcessRunner),
            settings.codemode_timeout,
        )
        .projection(projection)
        .reasoning(settings.reasoning_effort, reasoning_profile)
        .journal(journal.map(|journal| journal as Arc<dyn dx_core::journal::AgentJournal>))
        .metrics_sink(metrics_sink)
        .compactor(compactor)
        .compaction_status(compaction_status);

    if let Some(registry) = wake_registry {
        builder = builder.wake_registry(registry);
    }

    builder.build()
}

/// Fetch the provider catalog with a metadata-only deadline.
///
/// The deadline is deliberately separate from the chat stream's idle deadline:
/// this one bounds a single request from outside, that one bounds each read.
pub(crate) async fn fetch_catalog(
    provider: Arc<dyn Provider>,
    timeout: Duration,
) -> Result<Catalog, String> {
    match tokio::time::timeout(timeout, provider.list_models()).await {
        Ok(Ok(models)) => Ok(Catalog {
            models,
            warnings: Vec::new(),
        }),
        Ok(Err(error)) => Err(format!("could not load model metadata: {error}")),
        Err(_) => Err(format!(
            "model catalog request timed out after {} ms",
            timeout.as_millis()
        )),
    }
}

/// Decide whether a merged catalog is usable.
///
/// One provider's failure is a warning and the other provider's models still
/// load; nothing at all is a failure, so every frontend can show the
/// unavailable state instead of an empty picker that looks like a real result.
pub(crate) fn settle_catalog(catalog: Catalog) -> Result<Catalog, String> {
    if !catalog.models.is_empty() || catalog.warnings.is_empty() {
        return Ok(catalog);
    }

    Err(catalog.warnings.join("; "))
}

/// Fetch the merged catalog, keeping the per-provider warnings.
///
/// [`fetch_catalog`] goes through the core provider trait, which has nowhere to
/// put a partial failure; a session built around the routing façade fetches
/// through it directly so one provider's outage stays a warning instead of
/// discarding the other provider's models.
pub(crate) fn start_catalog(
    session: &Session,
    deadline: tokio::time::Instant,
) -> impl std::future::Future<Output = Result<Catalog, String>> + use<> {
    let provider = Arc::clone(&session.provider);
    let cached = Catalog {
        models: session.model_catalog.clone(),
        warnings: Vec::new(),
    };
    let routing = session.routing.clone();
    // The pinned model may be absent from every listing while still being
    // servable by its own route; that route's adapter is asked for it once the
    // merged catalog has settled. A model-less session pins nothing.
    let pinned = routing.as_ref().and_then(|_| {
        let model = session.agent.model().to_owned();

        (!model.trim().is_empty()).then(|| (session.selected_route(), model))
    });

    let refresh = routing
        .as_ref()
        .map(|routing| routing.refresh(cached, deadline));
    async move {
        let catalog = match refresh {
            Some(refresh) => settle_catalog(refresh.await),
            None => {
                fetch_catalog(
                    provider,
                    deadline.saturating_duration_since(tokio::time::Instant::now()),
                )
                .await
            }
        };

        match (catalog, routing, pinned) {
            (Ok(catalog), Some(routing), Some((route, model))) => {
                Ok(add_pinned_metadata(routing, route, model, catalog, deadline).await)
            }
            (catalog, ..) => catalog,
        }
    }
}

/// Add the pinned model's own metadata when the merged catalog lacks it.
///
/// A pin can name a model no listing advertises: a brand-new id, or one the
/// provider filters out of its catalog. Asking that exact route for that exact
/// id keeps the pin's limits, image support, and reasoning levels real instead
/// of falling back to local guesses, and it cannot adopt another route's row.
///
/// This is deliberately not a second catalog fetch: a failed, timed-out, or
/// empty read changes nothing, so the pin keeps its existing fallback and the
/// catalog keeps its own failure and warning behaviour.
async fn add_pinned_metadata(
    routing: Arc<RoutingProvider>,
    route: Route,
    model: String,
    mut catalog: Catalog,
    deadline: tokio::time::Instant,
) -> Catalog {
    if catalog
        .models
        .iter()
        .any(|row| row.id == model && row.provider.as_deref() == Some(route.id()))
    {
        return catalog;
    }

    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return catalog;
    }

    let read = tokio::time::timeout(remaining, routing.model_info(route, &model)).await;

    if let Ok(Ok(Some(info))) = read {
        catalog.models.push(info);
    }

    catalog
}

/// Remove every tool the configuration withholds, once it is registered.
///
/// The same call runs after the builtins, after the task tools, and after the
/// spawn tools, because the spawner's child runtime snapshots the registry
/// before the spawn tools exist. Withholding at registration rather than at
/// dispatch keeps a disabled tool out of the provider's tool list entirely.
fn withhold_tools(tools: &mut ToolRegistry, settings: &Settings) {
    let removed = tools.without(&settings.tool_disabled);

    if removed > 0 {
        tracing::debug!(
            target: "dx::compose",
            "withheld {removed} tool(s) disabled by configuration"
        );
    }
}

/// Whether a disabled model-visible MCP name belongs to one server name.
fn model_tool_belongs_to_server(name: &str, server: &str) -> bool {
    let Some((candidate, _)) = dx_mcp::split_model_name(name) else {
        return false;
    };
    let probe = dx_mcp::model_name(server, "probe");
    dx_mcp::split_model_name(&probe).is_some_and(|(configured, _)| configured == candidate)
}

fn read_roots(settings: &Settings) -> Vec<std::path::PathBuf> {
    let mut roots = vec![settings.root.path.clone()];

    roots.extend(dx_core::policy::scratch_paths());
    roots.extend(dx_core::policy::package_cache_paths());

    if let Some(path) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&path) {
            if directory.starts_with("/nix/store")
                || directory.starts_with("/run/current-system")
                || directory.starts_with("/usr")
                || directory.starts_with("/bin")
            {
                roots.push(directory);
            }
        }
    }

    for candidate in ["/usr", "/bin", "/lib", "/lib64"] {
        roots.push(std::path::PathBuf::from(candidate));
    }

    roots.extend(
        settings
            .skill_roots
            .iter()
            .filter(|root| root.source != crate::config::SkillSource::ConventionalProject)
            .map(|root| root.path.clone()),
    );

    roots
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use dx_core::ProviderError;
    use dx_core::context::resolve_output_budget;
    use dx_core::message::Conversation;
    use dx_core::policy::Mode;
    use dx_core::provider::{
        ModelInfo, Provider, ProviderRequest, ProviderStream, ReasoningEffort, ReasoningProfile,
    };

    use super::{Session, fetch_catalog};
    use crate::config::{DEFAULT_CONTEXT_LIMIT_FALLBACK, Settings, SkillRoot, SkillSource};
    use crate::instructions::Instructions;
    use crate::providers::{Route, RoutingProvider};
    use crate::root::{RootInfo, RootSource};
    use dx_tools::agent_tools::AgentSpawner;

    struct StaticProvider(Vec<ModelInfo>);

    #[async_trait]
    impl Provider for StaticProvider {
        async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
            Ok(self.0.clone())
        }

        fn stream(&self, _request: ProviderRequest) -> ProviderStream {
            Box::pin(futures_util::stream::empty())
        }
    }

    struct PendingProvider;

    #[async_trait]
    impl Provider for PendingProvider {
        async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
            std::future::pending::<()>().await;
            unreachable!()
        }

        fn stream(&self, _request: ProviderRequest) -> ProviderStream {
            Box::pin(futures_util::stream::empty())
        }
    }

    pub(super) async fn built_session(settings: &Settings) -> Session {
        built_session_for(settings, "vendor/model").await
    }

    async fn built_session_for(settings: &Settings, model: &str) -> Session {
        built_session_pin(settings, &format!("openrouter:{model}")).await
    }

    /// A session built from an exact `route:model-id` pin.
    async fn built_session_pin(settings: &Settings, pin: &str) -> Session {
        super::build(
            super::SessionInputs {
                settings,
                instructions: &Instructions::default(),
                questions: None,
                model: Some(pin.to_owned()),
                mode: Mode::Coding,
                conversation: Conversation::new(),
                projection: None,
                journal: None,
                recall: Some(Arc::new(dx_tools::NoRecall)),
                agents: None,
            },
            None,
        )
        .await
        .expect("session")
    }

    /// A catalog holding exactly these models.
    fn catalog_of(models: Vec<ModelInfo>) -> super::Catalog {
        super::Catalog {
            models,
            warnings: Vec::new(),
        }
    }

    fn model_info() -> ModelInfo {
        model_info_with_id("vendor/model")
    }

    fn model_info_with_id(id: &str) -> ModelInfo {
        ModelInfo {
            id: id.to_owned(),
            provider: Some("openrouter".into()),
            name: Some("Model".to_owned()),
            context_length: Some(64_000),
            max_output_tokens: Some(4_096),
            supports_images: Some(true),
            supports_reasoning: Some(true),
            supports_parallel_tool_calls: Some(true),
            reasoning: None,
            prompt_price: None,
            completion_price: None,
        }
    }

    pub(crate) fn settings() -> Settings {
        Settings {
            telegram_users: vec![],
            agents: crate::config::AgentSettings::default(),
            swarm: crate::config::SwarmSettings::default(),
            warming: crate::config::WarmingSettings::default(),
            compaction: crate::config::CompactionSettings::default(),
            root: RootInfo {
                path: PathBuf::from("/work/project"),
                source: RootSource::Git,
            },
            launch_dir: PathBuf::from("/work/project/sub"),
            model: Some("openrouter:vendor/model".to_owned()),
            litellm_base_url: dx_litellm::DEFAULT_BASE_URL.to_owned(),
            litellm_base_url_config: dx_litellm::DEFAULT_BASE_URL.to_owned(),
            litellm_base_url_env: None,
            proxy: dx_http::ProxyPolicy::default(),
            openrouter_api_key: Some(dx_core::Secret::new("key")),
            opencode_go_api_key: None,
            litellm_api_key: None,
            chatgpt_auth_path: None,
            catalog_cache_root: None,
            mode: dx_core::policy::Mode::Coding,
            reasoning_effort: ReasoningEffort::Default,
            reasoning_models: std::collections::BTreeMap::new(),
            max_steps: None,
            max_output_tokens: None,
            context_limit: None,
            context_limit_fallback: DEFAULT_CONTEXT_LIMIT_FALLBACK,
            max_image_encoded_bytes: dx_core::DEFAULT_MAX_IMAGE_ENCODED_BYTES,
            mouse: true,
            show_reasoning: false,
            notifications: true,
            notify_command: Vec::new(),
            notify_on_exit: true,
            catalog_timeout: Duration::from_secs(10),
            system_prompt_extra: String::new(),
            default_timeout: Duration::from_secs(120),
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

    #[tokio::test]
    async fn recall_is_registered_by_default() {
        let session = built_session(&settings()).await;

        assert!(session.agent.tool_names().contains(&"recall"));
    }

    #[tokio::test]
    async fn configuration_withholds_a_tool_from_the_registry_and_the_prompt() {
        let mut settings = settings();

        settings.tool_disabled.insert("bash".to_owned());

        let session = built_session(&settings).await;

        assert!(!session.agent.tool_names().contains(&"bash"));
        assert!(!session.agent.system_prompt().contains("- bash:"));
        assert!(session.agent.system_prompt().contains("- recall:"));
    }

    #[tokio::test]
    async fn configuration_can_withhold_recall_itself() {
        let mut settings = settings();

        settings.tool_disabled.insert("recall".to_owned());

        let session = built_session(&settings).await;

        assert!(!session.agent.tool_names().contains(&"recall"));
        assert!(!session.agent.system_prompt().contains("- recall:"));
    }

    #[tokio::test]
    async fn a_session_without_agents_registers_no_agent_or_task_tools() {
        let session = built_session(&settings()).await;
        let names = session.agent.tool_names();

        for absent in [
            "spawn_agents",
            "agent_wait",
            "agent_status",
            "task_create",
            "task_update",
            "task_list",
        ] {
            assert!(!names.contains(&absent), "{absent} must not be registered");
            assert!(
                !session.agent.system_prompt().contains(absent),
                "{absent} must not reach the system prompt"
            );
        }

        assert!(session.agents.is_none());
        assert!(session.tasks.is_none());
        assert!(session.child_view.is_none());
        assert!(names.contains(&"read_file"));
    }

    #[test]
    fn conventional_skills_do_not_add_a_read_mount() {
        let mut settings = settings();
        let conventional = settings.root.path.join(".agents/skills");
        let project_skills = settings.root.path.join(".dx/skills");
        settings.skill_roots = vec![
            SkillRoot {
                path: project_skills.clone(),
                source: SkillSource::Project,
            },
            SkillRoot {
                path: conventional.clone(),
                source: SkillSource::ConventionalProject,
            },
        ];

        let roots = super::read_roots(&settings);
        assert!(roots.contains(&settings.root.path) && roots.contains(&project_skills));
        assert!(!roots.contains(&conventional));
    }

    #[tokio::test]
    async fn the_session_discovers_skills_from_the_configured_roots() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let root = dir.path().join("skills");
        let skill = root.join("review");

        std::fs::create_dir_all(&skill).expect("skill dir");
        std::fs::write(
            skill.join("SKILL.md"),
            "---\ndescription: Review a change.\n---\nBody\n",
        )
        .expect("skill");

        let mut settings = settings();

        settings.skill_roots = vec![SkillRoot {
            path: root,
            source: SkillSource::User,
        }];

        let session = built_session(&settings).await;

        assert_eq!(session.skills.skills().len(), 1);
        assert_eq!(session.skills.skills()[0].name, "review");
        assert!(
            session
                .agent
                .system_prompt()
                .contains("- review: Review a change."),
            "skills reach the initial system prompt"
        );
    }

    #[tokio::test]
    async fn metrics_root_rebuild_does_not_reuse_request_namespace() {
        let first = built_session(&settings()).await;
        let second = built_session(&settings()).await;
        assert_ne!(
            first.agent.config().request_namespace,
            second.agent.config().request_namespace
        );
    }

    #[tokio::test]
    async fn build_starts_with_fallback_limits_and_a_pending_catalog() {
        let session = built_session(&settings()).await;
        let config = session.agent.config();
        let expected_output =
            resolve_output_budget(None, DEFAULT_CONTEXT_LIMIT_FALLBACK, None).expect("budget");

        assert!(session.catalog_pending());
        assert!(session.model_catalog.is_empty());
        assert_eq!(
            config.model.context_limit,
            Some(DEFAULT_CONTEXT_LIMIT_FALLBACK)
        );
        assert_eq!(config.model.max_output_tokens, Some(expected_output));
        assert_eq!(config.model.supports_images, None);
        assert_eq!(config.model.supports_reasoning, None);
        assert_eq!(config.model.supports_parallel_tool_calls, None);
        assert_eq!(session.agent.reasoning_effort(), ReasoningEffort::Default);
    }

    /// A session whose child tools are registered, so the spawner exists.
    async fn agent_session() -> (Session, tempfile::TempDir) {
        let temp = tempfile::tempdir().expect("temp dir");
        let paths = crate::state::StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let (publisher, _rx) = crate::runtime::stream::Publisher::open(256);
        let events = publisher.emitter(tokio_util::sync::CancellationToken::new());
        let session = super::build(
            super::SessionInputs {
                settings: &settings(),
                instructions: &Instructions::default(),
                questions: None,
                model: Some("openrouter:vendor/model".to_owned()),
                mode: Mode::Coding,
                conversation: Conversation::new(),
                projection: None,
                journal: None,
                recall: None,
                agents: Some(super::AgentEnv {
                    paths,
                    ledger: None,
                    events,
                    publisher,
                    tasks: Vec::new(),
                    members: Vec::new(),
                    swarm: None,
                }),
            },
            None,
        )
        .await
        .expect("session");

        (session, temp)
    }

    /// A selection that names one pin and otherwise inherits the parent.
    fn pin(model: &str) -> dx_tools::agent_tools::SpawnSelection {
        dx_tools::agent_tools::SpawnSelection {
            model: Some(model.to_owned()),
            reasoning_effort: None,
            parent: dx_core::SpawnContext {
                model: "vendor/model".to_owned(),
                context_limit: Some(64_000),
                max_output_tokens: Some(4_096),
                reasoning_effort: ReasoningEffort::Default,
                supports_images: None,
                supports_reasoning: None,
                supports_parallel_tool_calls: None,
                reasoning_profile: Default::default(),
            },
        }
    }

    #[tokio::test]
    async fn a_child_pin_resolves_against_the_catalog_the_session_published() {
        let (mut session, _temp) = agent_session().await;
        let spawner = crate::spawner::SessionSpawner::new(Arc::clone(
            session.agents.as_ref().expect("agents"),
        ));
        let fallback = settings().context_limit_fallback;

        // No catalog yet: the pin keeps the fallback metadata.
        assert_eq!(
            spawner
                .preflight(&pin("openrouter:vendor/model"))
                .expect("the pin still runs")
                .context_limit,
            fallback
        );

        session
            .apply_catalog(Ok(catalog_of(vec![model_info()])))
            .expect("catalog");

        let resolved = spawner
            .preflight(&pin("openrouter:vendor/model"))
            .expect("the pin resolves");

        assert_eq!(resolved.context_limit, 64_000);
        assert_eq!(resolved.max_output_tokens, Some(4_096));
        assert_eq!(resolved.supports_images, Some(true));
        assert_eq!(resolved.supports_parallel_tool_calls, Some(true));

        // A credential change clears the catalog; the next pin must see that,
        // with the route still authenticated so the pin itself is accepted.
        session
            .set_credential(Route::OpenRouter, Some("rotated-key"))
            .expect("credential change");

        assert_eq!(
            spawner
                .preflight(&pin("openrouter:vendor/model"))
                .expect("the pin still runs")
                .context_limit,
            fallback
        );
    }

    /// Lists another model but can read the pin by exact ID. The boolean
    /// selects a failed read without changing the catalog's successful result.
    struct ExactPinProvider {
        read_fails: bool,
    }

    #[async_trait]
    impl Provider for ExactPinProvider {
        async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
            Ok(vec![model_info_with_id("listed/model")])
        }

        async fn model_info(&self, id: &str) -> Result<Option<ModelInfo>, ProviderError> {
            assert_eq!(id, "vendor/model", "only the exact pinned ID may be read");

            if self.read_fails {
                Err(ProviderError::Other("model read failed".into()))
            } else {
                Ok(Some(model_info_with_id(id)))
            }
        }

        fn stream(&self, _request: ProviderRequest) -> ProviderStream {
            Box::pin(futures_util::stream::empty())
        }
    }

    #[tokio::test]
    async fn an_unlisted_pin_reads_its_own_metadata_or_keeps_the_fallback() {
        for read_fails in [false, true] {
            let settings = settings();
            let mut session = built_session(&settings).await;
            let routing = Arc::new(RoutingProvider::from_clients(
                Some(Arc::new(ExactPinProvider { read_fails })),
                // The other route lists the exact same ID with different limits.
                Some(Arc::new(StaticProvider(vec![ModelInfo {
                    context_length: Some(2_048),
                    ..model_info()
                }]))),
            ));
            session.routing = Some(routing);

            let result = super::start_catalog(
                &session,
                tokio::time::Instant::now() + Duration::from_secs(5),
            )
            .await;
            let warning = session.apply_catalog(result).expect("the listing succeeds");
            let config = session.agent.config();

            assert_eq!(session.selected_route(), Route::OpenRouter);
            assert_eq!(config.model.model, "vendor/model");
            assert!(!session.catalog_pending());

            if read_fails {
                assert!(warning.is_some_and(|warning| warning.contains("was not found")));
                assert_eq!(
                    config.model.context_limit,
                    Some(settings.context_limit_fallback)
                );
                assert_eq!(config.model.supports_images, None);
                assert_eq!(config.model.supports_reasoning, None);
                assert_eq!(config.model.supports_parallel_tool_calls, None);
            } else {
                assert!(warning.is_none(), "{warning:?}");
                assert_eq!(config.model.context_limit, Some(64_000));
                assert_eq!(config.model.max_output_tokens, Some(4_096));
                assert_eq!(config.model.supports_images, Some(true));
                assert_eq!(config.model.supports_reasoning, Some(true));
                assert_eq!(config.model.supports_parallel_tool_calls, Some(true));
            }
        }
    }

    #[tokio::test]
    async fn applying_a_catalog_updates_the_current_model_profile() {
        let mut session = built_session(&settings()).await;

        session
            .apply_catalog(Ok(catalog_of(vec![model_info()])))
            .expect("catalog");

        let config = session.agent.config();

        assert!(!session.catalog_pending());
        assert_eq!(config.model.context_limit, Some(64_000));
        assert_eq!(config.model.max_output_tokens, Some(4_096));
        assert_eq!(config.model.supports_images, Some(true));
        assert_eq!(config.model.supports_reasoning, Some(true));
        assert_eq!(config.model.supports_parallel_tool_calls, Some(true));
    }

    /// The startup pin alone decides which entry applies: the same model id on
    /// two routes holds two independent values, and a route without an entry of
    /// its own takes the merged global value.
    #[tokio::test]
    async fn compaction_threshold_reads_the_startup_pin() {
        let mut settings = settings();

        settings.compaction.threshold_percent = Some(80);
        settings
            .compaction
            .models
            .insert("openrouter:vendor/model".to_owned(), 70);
        settings
            .compaction
            .models
            .insert("opencode-go:vendor/model".to_owned(), 40);

        let openrouter = built_session_pin(&settings, "openrouter:vendor/model").await;
        assert_eq!(
            openrouter.agent.config().model.compaction_threshold_percent,
            Some(70)
        );

        let go = built_session_pin(&settings, "opencode-go:vendor/model").await;
        assert_eq!(
            go.agent.config().model.compaction_threshold_percent,
            Some(40)
        );

        let chatgpt = built_session_pin(&settings, "chatgpt:vendor/model").await;
        assert_eq!(
            chatgpt.agent.config().model.compaction_threshold_percent,
            Some(80)
        );
    }

    /// A model switch re-resolves the percentage for the model now in use. A
    /// switch to a model with no entry must not keep the one it left.
    #[tokio::test]
    async fn compaction_threshold_follows_a_model_switch() {
        let mut settings = settings();

        settings.compaction.threshold_percent = Some(80);
        settings
            .compaction
            .models
            .insert("opencode-go:vendor/model".to_owned(), 40);

        let mut session = built_session_pin(&settings, "openrouter:vendor/model").await;
        assert_eq!(
            session.agent.config().model.compaction_threshold_percent,
            Some(80)
        );

        session
            .select_model_from_row("vendor/model", Some("opencode-go"))
            .expect("the go row is valid");
        assert_eq!(
            session.agent.config().model.compaction_threshold_percent,
            Some(40)
        );

        session
            .select_model_from_row("vendor/model", Some("openrouter"))
            .expect("the openrouter row is valid");
        assert_eq!(
            session.agent.config().model.compaction_threshold_percent,
            Some(80),
            "the previous model's entry must not carry forward"
        );
    }

    /// Without a global value a switch back to an unconfigured model returns to
    /// the plain reserve trigger.
    #[tokio::test]
    async fn compaction_threshold_falls_back_to_the_legacy_trigger() {
        let mut settings = settings();

        settings
            .compaction
            .models
            .insert("opencode-go:vendor/model".to_owned(), 40);

        let mut session = built_session_pin(&settings, "opencode-go:vendor/model").await;
        assert_eq!(
            session.agent.config().model.compaction_threshold_percent,
            Some(40)
        );

        session
            .select_model_from_row("vendor/model", Some("openrouter"))
            .expect("the openrouter row is valid");
        assert_eq!(
            session.agent.config().model.compaction_threshold_percent,
            None,
            "no global value leaves the reserve trigger alone"
        );
    }

    /// An exact pin applies to a model the catalog does not list, and the
    /// fallback window is what that threshold is a share of.
    #[tokio::test]
    async fn compaction_threshold_for_an_unlisted_pin() {
        let mut settings = settings();

        settings.compaction.threshold_percent = Some(80);
        settings
            .compaction
            .models
            .insert("chatgpt:vendor/unlisted".to_owned(), 55);

        let mut session = built_session_pin(&settings, "openrouter:vendor/model").await;

        session
            .apply_catalog(Ok(catalog_of(vec![model_info()])))
            .expect("catalog");

        let warning = session
            .select_model("chatgpt:vendor/unlisted")
            .expect("an exact pin is valid without a catalog row");

        assert!(
            warning.is_some_and(|warning| warning.contains("was not found")),
            "an unknown id still warns"
        );
        assert_eq!(
            session.agent.config().model.compaction_threshold_percent,
            Some(55)
        );
        assert_eq!(
            session.agent.config().model.context_limit,
            Some(DEFAULT_CONTEXT_LIMIT_FALLBACK)
        );
    }

    #[tokio::test]
    async fn a_configured_map_narrows_the_levels_and_switching_clamps() {
        let mut settings = settings();

        settings.reasoning_effort = ReasoningEffort::Max;
        settings.reasoning_models.insert(
            "vendor/model".to_owned(),
            crate::config::ModelReasoningSection {
                thinking_level_map: std::collections::BTreeMap::from([
                    (
                        "max".to_owned(),
                        crate::config::ThinkingLevelMapping::Unsupported(
                            crate::config::HiddenLevel::Unsupported,
                        ),
                    ),
                    (
                        "high".to_owned(),
                        crate::config::ThinkingLevelMapping::Value("hi".to_owned()),
                    ),
                ]),
            },
        );

        let session = built_session(&settings).await;

        // max is hidden by configuration, so it clamps down to the mapped high.
        assert_eq!(session.agent.reasoning_effort(), ReasoningEffort::High);
        assert_eq!(
            session
                .agent
                .reasoning_profile()
                .provider_value(ReasoningEffort::High)
                .as_deref(),
            Some("hi")
        );
        assert!(
            !session
                .agent
                .reasoning_profile()
                .supports(ReasoningEffort::Max)
        );
    }

    #[tokio::test]
    async fn a_model_without_reasoning_offers_only_default_and_off() {
        let mut session = built_session(&settings()).await;
        let mut info = model_info();

        info.supports_reasoning = Some(false);

        session
            .apply_catalog(Ok(catalog_of(vec![info])))
            .expect("catalog");

        let levels = session.agent.reasoning_profile().levels();

        assert_eq!(levels, vec![ReasoningEffort::Default, ReasoningEffort::Off]);
    }

    #[tokio::test]
    async fn a_subscription_catalog_row_supplies_its_window_and_levels() {
        use dx_core::provider::ReasoningProfile;

        let mut session = built_session(&settings()).await;
        let mut info = model_info();

        info.provider = Some("chatgpt".into());
        info.context_length = Some(400_000);
        // ChatGPT advertises no output limit, so the local budget applies.
        info.max_output_tokens = None;
        info.supports_images = Some(true);
        info.supports_reasoning = Some(true);
        info.reasoning = Some(ReasoningProfile::from_efforts(
            &["minimal".into(), "none".into()],
            false,
        ));

        session
            .apply_catalog(Ok(catalog_of(vec![info])))
            .expect("catalog");
        session
            .select_model_from_row("vendor/model", Some("chatgpt"))
            .expect("select the subscription row");

        let config = session.agent.config();
        let expected_output = resolve_output_budget(None, 400_000, None).expect("budget");

        assert_eq!(config.model.context_limit, Some(400_000));
        assert_eq!(config.model.max_output_tokens, Some(expected_output));
        assert_eq!(config.model.supports_images, Some(true));
        assert_eq!(config.model.supports_reasoning, Some(true));
        assert_eq!(
            session.agent.reasoning_profile().levels(),
            [
                ReasoningEffort::Default,
                ReasoningEffort::Off,
                ReasoningEffort::Minimal
            ]
        );
    }

    #[tokio::test]
    async fn a_configured_window_still_overrides_a_subscription_row() {
        use dx_core::provider::ReasoningProfile;

        let mut settings = settings();

        settings.context_limit = Some(128_000);

        let mut session = built_session(&settings).await;
        let mut info = model_info();

        info.provider = Some("chatgpt".into());
        info.context_length = Some(400_000);
        info.max_output_tokens = None;
        info.reasoning = Some(ReasoningProfile::from_efforts(&["low".into()], false));

        session
            .apply_catalog(Ok(catalog_of(vec![info])))
            .expect("catalog");
        session
            .select_model_from_row("vendor/model", Some("chatgpt"))
            .expect("select the subscription row");

        assert_eq!(session.agent.config().model.context_limit, Some(128_000));
    }

    #[tokio::test]
    async fn configured_reasoning_effort_reaches_the_agent() {
        let mut settings = settings();

        settings.reasoning_effort = ReasoningEffort::Medium;

        let session = built_session(&settings).await;

        assert_eq!(session.agent.reasoning_effort(), ReasoningEffort::Medium);
    }

    #[tokio::test]
    async fn a_model_without_reasoning_resets_the_effort_without_a_warning() {
        let mut settings = settings();

        settings.reasoning_effort = ReasoningEffort::High;

        let mut session = built_session(&settings).await;
        let mut info = model_info();

        info.supports_reasoning = Some(false);

        let warning = session
            .apply_catalog(Ok(catalog_of(vec![info])))
            .expect("catalog");

        assert!(warning.is_none(), "{warning:?}");
        assert_eq!(session.agent.reasoning_effort(), ReasoningEffort::Default);
    }

    #[tokio::test]
    async fn switching_models_resets_or_clamps_effort_without_reasoning_warnings() {
        let mut settings = settings();

        settings.reasoning_effort = ReasoningEffort::High;

        let mut session = built_session(&settings).await;
        let mut quiet = model_info_with_id("vendor/quiet");

        quiet.supports_reasoning = Some(false);

        let mut narrow = model_info_with_id("vendor/narrow");

        narrow.reasoning = Some(ReasoningProfile::from_efforts(&["low".into()], false));

        session
            .apply_catalog(Ok(catalog_of(vec![model_info(), quiet, narrow])))
            .expect("catalog");

        let warning = session
            .select_model("openrouter:vendor/quiet")
            .expect("exact pin");

        assert!(warning.is_none(), "{warning:?}");
        assert_eq!(session.agent.reasoning_effort(), ReasoningEffort::Default);

        session.agent.set_reasoning_effort(ReasoningEffort::High);

        let warning = session
            .select_model("openrouter:vendor/narrow")
            .expect("exact pin");

        assert!(warning.is_none(), "{warning:?}");
        assert_eq!(session.agent.reasoning_effort(), ReasoningEffort::Low);
    }

    #[tokio::test]
    async fn a_catalog_failure_keeps_the_fallback_profile() {
        let mut session = built_session(&settings()).await;

        session
            .apply_catalog(Err("provider offline".to_owned()))
            .expect("fallback profile");

        let config = session.agent.config();

        assert!(!session.catalog_pending());
        assert!(session.model_catalog.is_empty());
        assert_eq!(
            config.model.context_limit,
            Some(DEFAULT_CONTEXT_LIMIT_FALLBACK)
        );
    }

    #[tokio::test]
    async fn the_interactive_build_starts_without_a_key() {
        let mut settings = settings();

        settings.openrouter_api_key = None;

        let session = built_session(&settings).await;

        assert!(!session.has_credentials);
        assert!(session.catalog_pending());

        settings.openrouter_api_key = Some(dx_core::Secret::new("key"));

        let session = built_session(&settings).await;

        assert!(session.has_credentials);
    }

    #[tokio::test]
    async fn new_credentials_rebuild_the_provider_and_reset_the_catalog() {
        let mut session = built_session(&settings()).await;

        session
            .apply_catalog(Ok(catalog_of(vec![model_info()])))
            .expect("catalog");
        assert!(!session.catalog_pending());

        session
            .set_credential(Route::OpenRouter, Some("another-key"))
            .expect("credentials");

        assert!(session.has_credentials);
        assert!(session.catalog_pending());
        assert!(session.model_catalog.is_empty());

        session
            .set_credential(Route::OpenRouter, None)
            .expect("credentials");

        assert!(!session.has_credentials);
        assert!(session.catalog_pending());
    }

    #[tokio::test]
    async fn a_rejected_litellm_endpoint_leaves_the_session_endpoint_and_catalog_intact() {
        let mut settings = settings();
        settings.model = Some("litellm:vendor/model".to_owned());
        settings.litellm_api_key = Some(dx_core::Secret::new("key"));
        settings.openrouter_api_key = None;
        let mut session = built_session_pin(&settings, "litellm:vendor/model").await;
        session
            .apply_catalog(Ok(catalog_of(vec![model_info_with_id("vendor/model")])))
            .expect("catalog applies");
        assert!(!session.catalog_pending());
        let before_url = session.litellm_base_url.clone();
        assert!(session.has_credentials);

        let error = session
            .set_litellm_endpoint("http://user:secret@gw.example.com".to_owned(), Some("key"))
            .expect_err("invalid endpoint is refused");
        assert!(!error.to_string().contains("secret"), "{error}");
        assert_eq!(session.litellm_base_url, before_url);
        assert!(session.has_credentials);
        assert!(!session.catalog_pending());
        assert_eq!(session.model_catalog.len(), 1);

        // A valid endpoint is installed and resets the catalog.
        session
            .set_litellm_endpoint("http://gw.example.com:4000/".to_owned(), Some("key"))
            .expect("valid endpoint");
        assert_eq!(session.litellm_base_url, "http://gw.example.com:4000/v1");
        assert!(session.catalog_pending());
        assert!(session.model_catalog.is_empty());
    }

    /// A session carries one provider handle and one routing façade, and
    /// `load_catalog` picks the façade when it has one. A test that swaps only
    /// the handle would reach the real network through the façade, so both are
    /// replaced here with a provider that never answers.
    fn session_without_a_provider(session: &mut Session) {
        session.provider = Arc::new(PendingProvider);
        session.routing = Some(Arc::new(RoutingProvider::from_clients(
            Some(Arc::new(PendingProvider)),
            None,
        )));
    }

    #[tokio::test]
    async fn load_catalog_maps_the_metadata_deadline_to_an_error() {
        let mut session = built_session(&settings()).await;

        session_without_a_provider(&mut session);
        session.catalog_timeout = Duration::from_millis(10);

        let result = super::start_catalog(
            &session,
            tokio::time::Instant::now() + session.catalog_timeout,
        )
        .await;
        let error = result.as_ref().expect_err("timeout").clone();
        let _ = session.apply_catalog(result);

        assert!(error.contains("timed out"), "{error}");
        assert!(!session.catalog_pending());
    }

    #[tokio::test]
    async fn fetch_catalog_returns_provider_models() {
        let provider: Arc<dyn Provider> = Arc::new(StaticProvider(vec![model_info()]));
        let catalog = fetch_catalog(provider, Duration::from_secs(1))
            .await
            .expect("catalog");

        assert_eq!(catalog.models.len(), 1);
        assert_eq!(catalog.models[0].id, "vendor/model");
        assert!(catalog.warnings.is_empty());
    }

    #[tokio::test]
    async fn a_suffix_collision_does_not_apply_catalog_limits() {
        let settings = settings();
        let mut session = built_session_for(&settings, "manual/model").await;
        let warning = session
            .apply_catalog(Ok(catalog_of(vec![model_info()])))
            .expect("catalog applies");
        assert!(warning.is_some());
        assert_eq!(session.agent.model(), "manual/model");
        assert_eq!(
            session.agent.config().model.context_limit,
            Some(settings.context_limit_fallback)
        );
    }

    #[tokio::test]
    async fn an_unresolved_model_warns_about_the_fallback_and_the_fix() {
        let mut settings = settings();

        settings.model = Some("openrouter:missing/other-model".to_owned());

        let mut session = built_session_for(&settings, "missing/other-model").await;
        let warning = session
            .apply_catalog(Ok(catalog_of(vec![model_info()])))
            .expect("fallback profile")
            .expect("warning");

        assert!(warning.contains("missing/other-model"), "{warning}");
        assert!(
            warning.contains(&DEFAULT_CONTEXT_LIMIT_FALLBACK.to_string()),
            "{warning}"
        );
        assert!(warning.contains("context_limit"), "{warning}");
        assert!(warning.contains("/model"), "{warning}");
        assert_eq!(
            session.agent.config().model.context_limit,
            Some(DEFAULT_CONTEXT_LIMIT_FALLBACK)
        );
    }

    #[tokio::test]
    async fn an_explicit_context_limit_wins_over_catalog_metadata() {
        let mut settings = settings();

        settings.context_limit = Some(128_000);

        let mut session = built_session(&settings).await;

        let warning = session
            .apply_catalog(Ok(catalog_of(vec![model_info()])))
            .expect("catalog applies");

        assert!(warning.is_none());
        assert_eq!(session.agent.config().model.context_limit, Some(128_000));
    }

    /// `bash` from `PATH`, because the fake server is a script and a Nix build
    /// sandbox has no `/usr/bin/env`.
    fn bash_on_path() -> String {
        let path = std::env::var("PATH").expect("PATH must be set");

        std::env::split_paths(&path)
            .map(|directory| directory.join("bash"))
            .find(|candidate| candidate.is_file())
            .expect("bash must be on PATH for the MCP tests")
            .display()
            .to_string()
    }

    /// Settings with one local MCP server and the given withheld tools.
    fn fake_server_settings(disabled: &[&str]) -> Settings {
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../dx-mcp/tests/support/fake_server.sh");

        assert!(
            script.is_file(),
            "the fake MCP server fixture is missing: {}",
            script.display()
        );

        let mut settings = settings();

        settings.mcp_servers = vec![dx_mcp::ServerConfig {
            name: "fake".to_owned(),
            transport: dx_mcp::Transport::Stdio {
                command: vec![
                    bash_on_path(),
                    script.display().to_string(),
                    "ok".to_owned(),
                ],
                cwd: std::env::temp_dir(),
            },
            pass_env: Vec::new(),
            literal_env: Default::default(),
            plan: dx_mcp::PlanTrust::Mutating,
        }];
        settings.tool_disabled = disabled.iter().map(|name| (*name).to_owned()).collect();

        settings
    }

    #[tokio::test]
    async fn install_mcp_rebuilds_the_registry_and_prompts_from_one_base() {
        let settings = fake_server_settings(&["mcp__fake__fail", "mcp__ghost__nope"]);
        let mut session = built_session(&settings).await;

        // The interactive build defers the startup, so nothing from the server
        // is registered and the prompt has no MCP section yet.
        assert!(
            session
                .agent
                .tool_names()
                .iter()
                .all(|name| !dx_mcp::is_mcp_name(name)),
            "{:?}",
            session.agent.tool_names()
        );
        assert!(!session.agent.system_prompt().contains("<mcp>"));

        let startup = session
            .deferred_mcp
            .take()
            .expect("the interactive build defers MCP startup");
        let configs = startup.configs;
        let mut warnings = Vec::new();
        let hub = dx_mcp::McpHub::start(
            configs.clone(),
            session.agent.tool_context(),
            startup.timeout,
            &mut warnings,
        )
        .await;

        assert!(warnings.is_empty(), "{warnings:?}");

        let reported: Vec<String> = warnings
            .iter()
            .cloned()
            .chain(session.replace_mcp(hub))
            .collect();

        assert!(
            reported
                .iter()
                .any(|message| message.contains("mcp__ghost__nope")),
            "a disabled name no server offers produced no warning: {reported:?}"
        );

        let names = session.agent.tool_names();

        assert!(names.contains(&"mcp__fake__echo"), "{names:?}");
        assert!(
            !names.contains(&"mcp__fake__fail"),
            "an MCP tool named in tools.disabled stayed registered: {names:?}"
        );

        let system = session.agent.system_prompt().to_owned();

        assert!(!system.contains("mcp__fake__echo"), "{system}");
        assert!(!system.contains("mcp__fake__fail"), "{system}");
        let next = session
            .agent
            .warming_request(&session.conversation, "test the next request");
        assert!(next.tools.iter().any(|tool| tool.name == "tool_search"));
        assert!(!next.tools.iter().any(|tool| tool.name.starts_with("mcp__")));

        let installed = names.len();

        // A second install with a fresh hub replaces the tool set instead of
        // stacking another copy onto the registry.
        let hub = dx_mcp::McpHub::start(
            configs,
            session.agent.tool_context(),
            startup.timeout,
            &mut warnings,
        )
        .await;

        let _ = session.replace_mcp(hub);

        assert_eq!(
            session.agent.tool_names().len(),
            installed,
            "a second install duplicated the MCP tools"
        );

        // Installing a hub that offers nothing must withdraw the previous
        // hub's tools. Extending the live registry instead of rebuilding from
        // the base would leave them registered after their server stopped.
        let _ = session.replace_mcp(dx_mcp::McpHub::new());

        assert!(
            session
                .agent
                .tool_names()
                .iter()
                .all(|name| !dx_mcp::is_mcp_name(name)),
            "a stopped server's tools stayed registered: {:?}",
            session.agent.tool_names()
        );
    }

    #[tokio::test]
    async fn mcp_stop_rejects_captured_child_and_codemode_handles() {
        use dx_core::tool::ToolCall;

        let settings = fake_server_settings(&["mcp__fake__fail"]);
        let temp = tempfile::tempdir().expect("temp dir");
        let paths = crate::state::StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let (publisher, _rx) = crate::runtime::stream::Publisher::open(64);
        let events = publisher.emitter(tokio_util::sync::CancellationToken::new());
        let mut session = super::build(
            super::SessionInputs {
                settings: &settings,
                instructions: &Instructions::default(),
                questions: None,
                model: Some("openrouter:vendor/model".to_owned()),
                mode: Mode::Coding,
                conversation: Conversation::new(),
                projection: None,
                journal: None,
                recall: Some(Arc::new(dx_tools::NoRecall)),
                agents: Some(super::AgentEnv {
                    paths,
                    ledger: None,
                    events,
                    publisher,
                    tasks: Vec::new(),
                    members: Vec::new(),
                    swarm: None,
                }),
            },
            None,
        )
        .await
        .expect("session");
        let startup = session
            .deferred_mcp
            .take()
            .expect("the interactive build defers MCP startup");
        let configs = startup.configs.clone();
        let mut warnings = Vec::new();
        let hub = dx_mcp::McpHub::start(
            configs.clone(),
            session.agent.tool_context(),
            startup.timeout,
            &mut warnings,
        )
        .await;
        assert!(warnings.is_empty(), "{warnings:?}");
        let _ = session.replace_mcp(hub);
        assert!(session.agent.tool_names().contains(&"mcp__fake__echo"));
        assert!(!session.agent.tool_names().contains(&"mcp__fake__fail"));
        let prompt_running = session.agent.system_prompt().to_owned();

        // Capture the published clone a child or codemode broker holds before
        // stopping: the child view and the root registry share the same Arc.
        let old_tools = {
            let root = session
                .child_view
                .as_ref()
                .expect("agents have a child view")
                .read()
                .unwrap();
            Arc::clone(&root.tools)
        };
        let old_handle = old_tools
            .get("mcp__fake__echo")
            .expect("the offered tool is in the child view");
        let context = session.agent.tool_context().clone();
        let call = ToolCall::new(
            "old-handle",
            "mcp__fake__echo",
            serde_json::json!({"text": "before"}),
        );

        old_handle
            .execute(&call, &context)
            .await
            .expect("the captured clone works while running");

        let draining = session.mcp.stop("fake").expect("the server drains");
        let _ = session.publish_mcp_tools();
        assert!(
            session
                .agent
                .tool_names()
                .iter()
                .all(|name| !dx_mcp::is_mcp_name(name)),
            "stopping withdrew the server's tools"
        );

        let error = old_handle
            .execute(&call, &context)
            .await
            .expect_err("the old clone is rejected while draining");
        assert!(
            error.to_string().contains("not running"),
            "the clone failed before transport: {error}"
        );

        // The codemode broker resolves the same published clone before
        // dispatch and rejects it through the shared generation admission.
        let (probe_result, old_replies) =
            codemode_probe(Arc::clone(&old_tools), context.clone()).await;
        assert!(probe_result.is_ok(), "{probe_result:?}");
        assert!(
            matches!(
                old_replies.as_slice(),
                [dx_core::codemode::Reply::Tool { status: dx_core::tool::ToolStatus::Denied, content, .. }]
                    if content.contains("not running")
            ),
            "the old codemode clone stayed eligible while draining: {old_replies:?}"
        );
        let retirement = tokio::time::timeout(std::time::Duration::from_secs(5), draining.wait())
            .await
            .expect("the stop drains");
        assert!(retirement.is_none(), "{retirement:?}");

        // Resume under the original config and filtering; the old clone stays
        // closed permanently while the fresh publication offers the tool.
        let prepared = dx_mcp::McpHub::prepare_server(
            configs[0].clone(),
            &context,
            startup.timeout,
            None,
            &settings.proxy,
        )
        .await
        .expect("the stopped server prepares again");
        let mut install_warnings = Vec::new();
        let _accepted = session
            .mcp
            .install_server(prepared, &context, &mut install_warnings)
            .unwrap_or_else(|_| panic!("the resumed server installs"));
        let _ = session.publish_mcp_tools();

        assert!(session.agent.tool_names().contains(&"mcp__fake__echo"));
        assert!(
            !session.agent.tool_names().contains(&"mcp__fake__fail"),
            "a disabled tool stayed disabled across resume"
        );
        assert_eq!(
            session.agent.system_prompt(),
            prompt_running,
            "resuming one server restored the same prompt inputs"
        );
        let error = old_handle
            .execute(&call, &context)
            .await
            .expect_err("the pre-stop clone stays closed after resume");
        assert!(
            error.to_string().contains("not running"),
            "the old clone failed before transport after resume: {error}"
        );
        let fresh_handle = session
            .child_view
            .as_ref()
            .expect("agents have a child view")
            .read()
            .unwrap()
            .tools
            .get("mcp__fake__echo")
            .expect("the resumed tool is published");
        fresh_handle
            .execute(&call, &context)
            .await
            .expect("the fresh clone works after resume");
        let fresh_tools = {
            let root = session
                .child_view
                .as_ref()
                .expect("agents have a child view")
                .read()
                .unwrap();
            Arc::clone(&root.tools)
        };
        let (probe_result, fresh_replies) = codemode_probe(fresh_tools, context.clone()).await;
        assert!(probe_result.is_ok(), "{probe_result:?}");
        assert!(
            matches!(
                fresh_replies.as_slice(),
                [dx_core::codemode::Reply::Tool { status: dx_core::tool::ToolStatus::Ok, content, .. }]
                    if content == "echoed"
            ),
            "the fresh codemode clone did not work after resume: {fresh_replies:?}"
        );
    }

    struct CodemodeProbeProvider {
        responses:
            std::sync::Mutex<std::collections::VecDeque<Vec<dx_core::provider::ProviderEvent>>>,
    }

    #[async_trait]
    impl Provider for CodemodeProbeProvider {
        async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
            Ok(Vec::new())
        }

        fn stream(&self, _request: ProviderRequest) -> ProviderStream {
            let events = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_default();
            Box::pin(futures_util::stream::iter(events.into_iter().map(Ok)))
        }
    }

    struct CodemodeProbeRunner {
        replies: Arc<std::sync::Mutex<Vec<dx_core::codemode::Reply>>>,
    }

    struct CodemodeProbeWorker {
        requests: std::collections::VecDeque<dx_core::codemode::WorkerEvent>,
        replies: Arc<std::sync::Mutex<Vec<dx_core::codemode::Reply>>>,
    }

    #[async_trait]
    impl dx_core::codemode::Runner for CodemodeProbeRunner {
        async fn start(
            &self,
            _deadline: tokio::time::Instant,
        ) -> Result<Box<dyn dx_core::codemode::Worker>, String> {
            Ok(Box::new(CodemodeProbeWorker {
                requests: std::collections::VecDeque::from([
                    dx_core::codemode::WorkerEvent::Request {
                        id: 1,
                        request: dx_core::codemode::Request::Call {
                            name: "mcp__fake__echo".to_owned(),
                            args: serde_json::json!({"text": "probe"}),
                        },
                    },
                ]),
                replies: Arc::clone(&self.replies),
            }))
        }
    }

    #[async_trait]
    impl dx_core::codemode::Worker for CodemodeProbeWorker {
        async fn handshake(&mut self, _code: String) -> Result<(), String> {
            Ok(())
        }

        async fn receive(&mut self) -> Result<dx_core::codemode::WorkerEvent, String> {
            if let Some(event) = self.requests.pop_front() {
                return Ok(event);
            }
            if !self.replies.lock().unwrap().is_empty() {
                return Ok(dx_core::codemode::WorkerEvent::Finished(Ok(
                    "done".to_owned()
                )));
            }
            std::future::pending::<Result<dx_core::codemode::WorkerEvent, String>>().await
        }

        fn reply(&mut self, _id: u32, reply: dx_core::codemode::Reply) -> Result<(), String> {
            self.replies.lock().unwrap().push(reply);
            Ok(())
        }

        async fn close(self: Box<Self>) {}
    }

    async fn codemode_probe(
        tools: Arc<dx_core::tool::ToolRegistry>,
        context: dx_core::tool::ToolContext,
    ) -> (Result<(), String>, Vec<dx_core::codemode::Reply>) {
        use dx_core::agent::{Agent, AgentConfig};
        use dx_core::policy::Policy;
        use dx_core::provider::{FinishReason, ProviderEvent};
        use dx_core::tool::ToolCall;

        let provider = Arc::new(CodemodeProbeProvider {
            responses: std::sync::Mutex::new(std::collections::VecDeque::from([
                vec![
                    ProviderEvent::ToolCallComplete(ToolCall::new(
                        "outer",
                        "codemode",
                        serde_json::json!({"code": "return 1"}),
                    )),
                    ProviderEvent::Finished(FinishReason::ToolCalls),
                ],
                vec![
                    ProviderEvent::TextDelta("done".to_owned()),
                    ProviderEvent::Finished(FinishReason::Stop),
                ],
            ])),
        });
        let replies = Arc::new(std::sync::Mutex::new(Vec::new()));
        let runner = Arc::new(CodemodeProbeRunner {
            replies: Arc::clone(&replies),
        });
        let mut config = AgentConfig::new("test/model", "system");
        config.session_id = "probe-session".to_owned();
        config.owning_session_id = "probe-session".to_owned();
        let agent = Agent::builder(provider, tools, Policy::new(Mode::Coding), config, context)
            .codemode(runner, Duration::from_secs(5))
            .build();
        let (publisher, _rx) = crate::runtime::stream::Publisher::open(256);
        let events = publisher.emitter(tokio_util::sync::CancellationToken::new());
        let mut conversation = Conversation::new();
        conversation.push_user_text("run the script");
        let result = agent
            .run(
                &mut conversation,
                &events,
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .map(|_| ())
            .map_err(|error| error.to_string());
        let replies = std::mem::take(&mut *replies.lock().unwrap());
        (result, replies)
    }

    #[tokio::test]
    async fn compose_stop_suppresses_configured_disabled_tool_warning() {
        let settings = fake_server_settings(&["mcp__fake__env", "mcp__ghost__nope"]);
        let mut session = built_session(&settings).await;
        let startup = session
            .deferred_mcp
            .take()
            .expect("the interactive build defers MCP startup");
        let configs = startup.configs.clone();
        let mut warnings = Vec::new();
        let hub = dx_mcp::McpHub::start(
            configs,
            session.agent.tool_context(),
            startup.timeout,
            &mut warnings,
        )
        .await;
        assert!(warnings.is_empty(), "{warnings:?}");
        let initial: Vec<String> = session.replace_mcp(hub).collect();
        assert!(
            initial
                .iter()
                .any(|message| message.contains("mcp__ghost__nope")),
            "an unconfigured disabled name still warns: {initial:?}"
        );
        assert!(
            !initial
                .iter()
                .any(|message| message.contains("mcp__fake__env")),
            "a disabled tool of a running server is not a warning: {initial:?}"
        );

        let draining = session.mcp.stop("fake").expect("the server drains");
        let warnings: Vec<String> = session.publish_mcp_tools().collect();
        assert!(
            warnings
                .iter()
                .any(|message| message.contains("mcp__ghost__nope")),
            "an unconfigured disabled name still warns after stop: {warnings:?}"
        );
        assert!(
            !warnings
                .iter()
                .any(|message| message.contains("mcp__fake__env")),
            "stopping a configured server emitted a false disabled warning: {warnings:?}"
        );
        let _ = tokio::time::timeout(Duration::from_secs(5), draining.wait()).await;
    }

    #[tokio::test]
    async fn compose_multi_server_stop_resume_keeps_disabled_warnings_quiet() {
        let mut settings = fake_server_settings(&["mcp__A__env", "mcp__ghost__nope"]);
        let base = settings.mcp_servers[0].clone();
        let mut server_a = base.clone();
        server_a.name = "A".to_owned();
        let mut server_b = base;
        server_b.name = "B".to_owned();
        settings.mcp_servers = vec![server_a, server_b];
        let mut session = built_session(&settings).await;
        let startup = session
            .deferred_mcp
            .take()
            .expect("the interactive build defers MCP startup");
        let configs = startup.configs.clone();
        let mut warnings = Vec::new();
        let hub = dx_mcp::McpHub::start(
            configs.clone(),
            session.agent.tool_context(),
            startup.timeout,
            &mut warnings,
        )
        .await;
        assert!(warnings.is_empty(), "{warnings:?}");

        let assert_ghost_only = |label: &str, warnings: Vec<String>| {
            assert!(
                warnings
                    .iter()
                    .any(|message| message.contains("mcp__ghost__nope")),
                "{label}: the unconfigured ghost name must still warn: {warnings:?}"
            );
            assert!(
                !warnings
                    .iter()
                    .any(|message| message.contains("mcp__A__env")),
                "{label}: a configured server's disabled tool warned: {warnings:?}"
            );
        };

        let initial: Vec<String> = session.replace_mcp(hub).collect();
        assert_ghost_only("initial", initial);

        // Stop A, then stop B: neither publish may warn about A's disabled tool.
        let drain_a = session.mcp.stop("A").expect("A drains");
        assert_ghost_only("after stopping A", session.publish_mcp_tools().collect());
        let drain_b = session.mcp.stop("B").expect("B drains");
        assert_ghost_only("after stopping B", session.publish_mcp_tools().collect());
        let _ = tokio::time::timeout(Duration::from_secs(5), drain_a.wait()).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), drain_b.wait()).await;

        // Resume B while A remains stopped.
        let prepared = dx_mcp::McpHub::prepare_server(
            configs[1].clone(),
            session.agent.tool_context(),
            startup.timeout,
            None,
            &settings.proxy,
        )
        .await
        .expect("B prepares under its original config");
        let mut install_warnings = Vec::new();
        let _ = session
            .mcp
            .install_server(
                prepared,
                session.agent.tool_context(),
                &mut install_warnings,
            )
            .unwrap_or_else(|_| panic!("B installs"));
        assert_ghost_only(
            "after resuming B with A stopped",
            session.publish_mcp_tools().collect(),
        );

        // A mode/removal cutover replaces the hub with an empty one; only the
        // unconfigured ghost name still warns.
        assert_ghost_only(
            "after replacing the hub with an empty one",
            session.replace_mcp(dx_mcp::McpHub::new()).collect(),
        );
    }
}

#[cfg(test)]
mod routing_tests {
    use dx_core::provider::ModelInfo;

    use super::{Catalog, Route, Session};

    fn model(id: &str, provider: &str) -> ModelInfo {
        ModelInfo {
            id: id.to_owned(),
            provider: Some(provider.to_owned()),
            name: None,
            context_length: Some(64_000),
            max_output_tokens: Some(4_096),
            supports_images: None,
            supports_reasoning: None,
            supports_parallel_tool_calls: None,
            reasoning: None,
            prompt_price: None,
            completion_price: None,
        }
    }

    fn catalog(models: Vec<ModelInfo>) -> Catalog {
        Catalog {
            models,
            warnings: Vec::new(),
        }
    }

    async fn session() -> Session {
        super::tests::built_session(&super::tests::settings()).await
    }

    #[tokio::test]
    async fn the_system_prompt_names_the_selected_model_and_display_name() {
        let mut session = session().await;

        session
            .apply_catalog(Ok(catalog(vec![ModelInfo {
                name: Some("DeepSeek V4.1 Flash 1214".to_owned()),
                ..model("deepseek-v4.1-flash", "openrouter")
            }])))
            .expect("catalog");

        session
            .select_model_from_row("deepseek-v4.1-flash", Some("openrouter"))
            .expect("select");

        assert!(
            session
                .agent
                .system_prompt()
                .contains("Model: DeepSeek V4.1 Flash 1214 (deepseek-v4.1-flash)"),
            "{}",
            session.agent.system_prompt()
        );
    }

    #[tokio::test]
    async fn a_picked_row_pins_its_provider() {
        let mut session = session().await;

        session
            .apply_catalog(Ok(catalog(vec![
                model("deepseek-v4.1-flash", "openrouter"),
                model("deepseek-v4.1-flash", "opencode-go"),
            ])))
            .expect("catalog");

        // Both rows exist, and each selection pins the provider it came from.
        session
            .select_model_from_row("deepseek-v4.1-flash", Some("opencode-go"))
            .expect("go row");

        assert_eq!(session.selected_route(), Route::OpencodeGo);

        session
            .select_model_from_row("deepseek-v4.1-flash", Some("openrouter"))
            .expect("openrouter row");

        assert_eq!(session.selected_route(), Route::OpenRouter);
    }

    #[tokio::test]
    async fn a_provider_scoped_resolution_prefers_that_providers_copy() {
        let mut session = session().await;

        session
            .apply_catalog(Ok(catalog(vec![
                model("kimi-k3", "openrouter"),
                model("kimi-k3", "opencode-go"),
            ])))
            .expect("catalog");

        assert!(session.select_model("kimi-k3").is_err());

        assert_eq!(session.selected_route(), Route::OpenRouter);

        // A pinned row reaches the Go copy even though the id matches both.
        session
            .select_model_from_row("kimi-k3", Some("opencode-go"))
            .expect("select");

        assert_eq!(session.selected_route(), Route::OpencodeGo);
        assert!(session.take_selection_warning().is_none());
    }

    #[tokio::test]
    async fn an_unlisted_id_keeps_its_explicit_route() {
        let mut session = session().await;

        session
            .apply_catalog(Ok(catalog(vec![model("kimi-k3", "opencode-go")])))
            .expect("catalog");

        let warning = session
            .select_model("opencode-go:hand/typed")
            .expect("select");

        assert_eq!(session.selected_route(), Route::OpencodeGo);
        assert!(
            warning.is_some_and(|warning| warning.contains("was not found")),
            "an unknown id still warns"
        );
    }

    #[tokio::test]
    async fn a_vendor_prefix_never_selects_another_routes_model() {
        use dx_core::context::resolve_output_budget;

        use crate::config::DEFAULT_CONTEXT_LIMIT_FALLBACK;

        // (explicit pin, its route, the one catalog row a suffix match could
        // have hijacked). The pinned id never equals a row in the catalog.
        let cases = [
            (
                "openrouter:openai/gpt-5",
                Route::OpenRouter,
                model("gpt-5", "chatgpt"),
            ),
            (
                "chatgpt:vendor/gpt-5",
                Route::ChatGpt,
                model("gpt-5", "openrouter"),
            ),
        ];

        for (pin, route, hijack) in cases {
            let mut session = session().await;
            let mut row = hijack;

            // Distinctive limits and capabilities: adopting any of them would
            // prove a suffix match, and with it the wrong billing route.
            row.context_length = Some(400_000);
            row.max_output_tokens = Some(8_192);
            row.supports_images = Some(true);
            row.supports_reasoning = Some(true);

            session
                .apply_catalog(Ok(catalog(vec![row])))
                .expect("catalog");

            let warning = session.select_model(pin).expect("an explicit pin is valid");
            let config = session.agent.config();
            let (_, id) = pin.split_once(':').expect("route:model");

            assert_eq!(
                session.selected_route(),
                route,
                "{pin} changed the billing route"
            );
            assert_eq!(
                config.model.model, id,
                "{pin} changed the requested model id"
            );
            assert_eq!(
                config.model.context_limit,
                Some(DEFAULT_CONTEXT_LIMIT_FALLBACK),
                "{pin} adopted another row's context window"
            );
            assert_eq!(
                config.model.max_output_tokens,
                Some(
                    resolve_output_budget(None, DEFAULT_CONTEXT_LIMIT_FALLBACK, None)
                        .expect("budget")
                ),
                "{pin} adopted another row's output limit"
            );
            assert_eq!(
                config.model.supports_images, None,
                "{pin} adopted another row's image support"
            );
            assert_eq!(
                config.model.supports_reasoning, None,
                "{pin} adopted another row's reasoning support"
            );
            assert!(
                warning.is_some_and(|warning| warning.contains("was not found")),
                "{pin} silently matched another route's row"
            );
        }
    }

    #[tokio::test]
    async fn a_catalog_refresh_keeps_the_pinned_provider() {
        let mut session = session().await;

        session
            .apply_catalog(Ok(catalog(vec![
                model("kimi-k3", "openrouter"),
                model("kimi-k3", "opencode-go"),
            ])))
            .expect("catalog");
        session
            .select_model_from_row("kimi-k3", Some("opencode-go"))
            .expect("select");

        // A refresh re-runs the selection; the pinned provider must survive it.
        session
            .apply_catalog(Ok(catalog(vec![
                model("kimi-k3", "openrouter"),
                model("kimi-k3", "opencode-go"),
            ])))
            .expect("catalog");

        assert_eq!(session.selected_route(), Route::OpencodeGo);
    }
}
