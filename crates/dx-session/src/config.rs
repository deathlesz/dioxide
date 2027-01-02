//! Configuration loading and precedence.
//!
//! Precedence, highest first: CLI flags, environment, project, user, system,
//! built-in defaults. Credentials are read from the environment only and never
//! persisted into generated configuration.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use dx_core::policy::Mode;
use dx_core::provider::ReasoningEffort;
use serde::{Deserialize, Serialize};

use crate::root::RootInfo;
use crate::trust::ProjectTrust;

pub const DEFAULT_OPENCODE_GO_BASE_URL: &str = dx_opencode::DEFAULT_BASE_URL;
/// The provider a bare, unresolvable model id defaults to.
pub const DEFAULT_TIMEOUT_MS: u64 = 120_000;
/// Default wall for one codemode script, including nested calls.
pub const DEFAULT_CODEMODE_TIMEOUT_MS: u64 = 300_000;
pub const MIN_CODEMODE_TIMEOUT_MS: u64 = 1_000;
pub const MAX_CODEMODE_TIMEOUT_MS: u64 = 3_600_000;
const MIN_COMPACTION_PERCENT: u64 = 1;
const MAX_COMPACTION_PERCENT: u64 = 100;
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 256 * 1024;
pub const DEFAULT_CONTEXT_LIMIT_FALLBACK: u64 = dx_core::DEFAULT_CONTEXT_LIMIT_FALLBACK;
pub const DEFAULT_CATALOG_TIMEOUT_MS: u64 = 10_000;
/// The swarm budget in US dollars when none is configured.
pub const DEFAULT_SWARM_BUDGET_USD: &str = "5";

/// Every tool name `[tools] disabled` accepts.
///
/// Conditionally registered tools are accepted even when the feature that adds
/// them is off, so one configuration file works whether or not `[agents]` is
/// enabled.
pub fn known_tool_names() -> Vec<&'static str> {
    tool_metadata().map(|meta| meta.name).collect()
}

/// Includes disabled and conditional built-ins for configuration and journal replay.
pub fn tool_metadata() -> impl Iterator<Item = &'static dx_core::tool::ToolMetadata> {
    use dx_core::tool::{BuiltinTool, ToolMetadata};
    use dx_tools::{agent_tools, task_tools};
    const SESSION: &[ToolMetadata] = &[
        dx_tools::RecallTool::META,
        task_tools::TaskCreateTool::META,
        task_tools::TaskUpdateTool::META,
        task_tools::TaskListTool::META,
        agent_tools::SpawnAgentsTool::META,
        agent_tools::AgentWaitTool::META,
        agent_tools::AgentStatusTool::META,
        agent_tools::AgentSteerTool::META,
        agent_tools::AgentRemoveTool::META,
        agent_tools::AgentUpdateTool::META,
        dx_tools::BoardPostTool::META,
        dx_tools::BoardReadTool::META,
        dx_tools::SwarmLandTool::META,
    ];
    dx_tools::BUILTIN_METADATA.iter().chain(SESSION)
}

pub fn builtin_metadata(name: &str) -> Option<&'static dx_core::tool::ToolMetadata> {
    tool_metadata().find(|meta| meta.name == name)
}

/// Default idle interval between session-warming requests.
pub const DEFAULT_WARMING_INTERVAL: Duration = Duration::from_secs(4 * 60);

/// Default active window for session warming after the last normal request.
pub const DEFAULT_WARMING_DURATION: Duration = Duration::from_secs(30 * 60);

/// Default transient keep-alive prompt sent by session warming.
pub const DEFAULT_WARMING_PROMPT: &str =
    "Do not perform any work or call any tools. Reply with: OK";

/// Ceiling for a configured warming interval or window, so an absurd duration
/// cannot overflow the `Instant` arithmetic the idle loop uses.
pub const MAX_WARMING_DURATION: Duration = Duration::from_secs(24 * 60 * 60);

/// Configuration input read from any file layer.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct FileConfig {
    pub telegram: TelegramSection,
    pub provider: ProviderSection,
    pub network: NetworkConfig,
    pub agent: AgentSection,
    pub shell: ShellSection,
    pub ui: UiSection,
    pub skills: SkillsSection,
    pub agents: AgentsSection,
    pub tools: ToolsSection,
    pub swarm: SwarmSection,
    pub warming: WarmingSection,
    pub mcp: dx_mcp::McpSection,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct TelegramSection {
    pub allowed_user_ids: Option<Vec<std::num::NonZeroU64>>,
}

/// Non-secret transport configuration. Still redact the unvalidated string:
/// someone may have included credentials before we had a chance to reject it.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct NetworkConfig {
    pub proxy: Option<String>,
}

impl std::fmt::Debug for NetworkConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetworkConfig")
            .field("proxy", &self.proxy.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Optional idle session warming (`[warming]`), disabled by default.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct WarmingSection {
    pub enabled: Option<bool>,
    pub interval: Option<String>,
    pub duration: Option<String>,
    pub prompt: Option<String>,
}

impl WarmingSection {
    fn merge_from(&mut self, higher: WarmingSection) {
        self.enabled = higher.enabled.or(self.enabled);
        self.interval = higher.interval.or(self.interval.take());
        self.duration = higher.duration.or(self.duration.take());
        self.prompt = higher.prompt.or(self.prompt.take());
    }

    fn has_authority_setting(&self) -> bool {
        self.enabled == Some(true)
            || self.interval.is_some()
            || self.duration.is_some()
            || self.prompt.is_some()
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ProviderSection {
    pub model: Option<String>,
    /// LiteLLM gateway URL, normalized to `<root>/v1` when resolved.
    pub litellm_base_url: Option<String>,
    /// Deadline for the model catalog request, in milliseconds.
    pub catalog_timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct AgentSection {
    pub max_steps: Option<u32>,
    pub max_output_tokens: Option<u32>,
    /// Explicit context window for the active model. Wins over catalog metadata.
    pub context_limit: Option<u64>,
    /// Used only when the catalog has no usable context length for the model.
    pub context_limit_fallback: Option<u64>,
    pub mode: Option<Mode>,
    pub reasoning_effort: Option<String>,
    /// Per-model reasoning overrides: `[agent.models."vendor/model"]`.
    pub models: BTreeMap<String, ModelReasoningSection>,
    pub system_prompt_extra: Option<String>,
    /// When automatic compaction may start early: `[agent.compaction]`.
    pub compaction: CompactionSection,
}

/// `[agent.compaction]`: the configured earlier trigger, as percentages of the
/// active model's context window.
///
/// Percentages are integers from 1 through 100. Keys in `models` are exact
/// canonical `route:model-id` pins; an empty table grants nothing.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct CompactionSection {
    pub background: Option<bool>,
    pub keep_recent_tokens: Option<u64>,
    /// Global percentage, or `None` for the built-in reserve trigger alone.
    pub threshold_percent: Option<u32>,
    /// Exact-pin percentages that win over the global value.
    pub models: BTreeMap<String, u32>,
}

impl CompactionSection {
    fn merge_from(&mut self, higher: CompactionSection) {
        self.background = higher.background.or(self.background);
        self.keep_recent_tokens = higher.keep_recent_tokens.or(self.keep_recent_tokens);
        self.threshold_percent = higher.threshold_percent.or(self.threshold_percent);
        // Entry by entry, so a lower layer's other pins survive.
        self.models.extend(higher.models);
    }

    /// Whether this section carries a value instead of being an empty table.
    fn has_authority_setting(&self) -> bool {
        self.background.is_some()
            || self.keep_recent_tokens.is_some()
            || self.threshold_percent.is_some()
            || !self.models.is_empty()
    }
}

/// One model's reasoning overrides, in Pi's vocabulary.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ModelReasoningSection {
    /// Provider value per level, or `unsupported` to hide the level.
    pub thinking_level_map: BTreeMap<String, ThinkingLevelMapping>,
}

/// How one common level maps onto a model's own vocabulary.
///
/// A bare string is the provider value to send; the literal `unsupported`
/// hides the level, mirroring Pi's `null` entry (TOML has no null).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum ThinkingLevelMapping {
    /// The model does not offer this level.
    Unsupported(HiddenLevel),
    /// Send this value when the level is selected.
    Value(String),
}

/// The literal `"unsupported"` spelling for a hidden level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HiddenLevel {
    Unsupported,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ShellSection {
    pub default_timeout_ms: Option<u64>,
    pub max_output_bytes: Option<usize>,
    pub deny_env: Option<Vec<String>>,
    /// Wake an idle agent when a background process exits. On by default.
    pub notify_on_exit: Option<bool>,
}

/// Per-tool switches. A disabled tool is never offered to the model.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ToolsSection {
    /// Tool names withheld from the model. Unknown names are a startup error.
    pub disabled: Vec<String>,
    /// User presentation preference: defer schemas until search (default).
    pub lazy_mcp: Option<bool>,
    /// Hard wall for one codemode script, in milliseconds. Raising it above the
    /// default lengthens unattended shell work, so an untrusted layer may only
    /// lower it.
    pub codemode_timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct SkillsSection {
    /// Ordered persistent instructions. An explicit empty list clears lower layers.
    pub active: Option<Vec<String>>,
    /// Extra trusted skill roots.
    pub paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct AgentsSection {
    /// Whether child agents may be spawned. On by default.
    pub enabled: Option<bool>,
    /// Accepted for compatibility and ignored: children are single level.
    pub max_depth: Option<u32>,
    /// Children running at once across the session.
    pub max_concurrent: Option<usize>,
    /// Children one root turn may start in total.
    pub max_spawns_per_turn: Option<u32>,
    /// Directory worktrees are created under. Defaults to the state directory,
    /// deliberately outside the project so a worktree is never walked by its own
    /// build.
    pub worktree_root: Option<PathBuf>,
    /// A shared `CARGO_TARGET_DIR` exported into children.
    ///
    /// Without one, N parallel writers each pay a cold build of the whole
    /// workspace; with one, their builds serialize on a warm cache instead.
    pub shared_target_dir: Option<PathBuf>,
    /// Start a turn to deliver a completion notice to an idle parent.
    ///
    /// On by default: a notice nobody reads is not a notification. It spends
    /// money unattended, so it can be turned off.
    pub wake_on_finish: Option<bool>,
    /// Reusable child profiles by name.
    pub roles: BTreeMap<String, RoleSection>,
}

/// The `[swarm]` section.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct SwarmSection {
    /// The swarm budget in US dollars. Zero, negative, and non-numeric values are
    /// refused; the default is five dollars.
    pub budget_usd: Option<String>,
}

impl SwarmSection {
    fn merge_from(&mut self, higher: SwarmSection) {
        self.budget_usd = higher.budget_usd.or(self.budget_usd.take());
    }
}

/// One child profile.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct RoleSection {
    /// Extra instructions prepended to the child's system prompt.
    pub instructions: Option<String>,
    /// Tools the role may use, as configured. Omit to inherit every eligible
    /// parent tool, `[]` for none, a plain list to replace the inherited set,
    /// or `+name`/`-name` entries to edit it.
    pub tools: Option<Vec<String>>,
    /// `shared` or `worktree`. Unset means shared.
    pub isolation: Option<String>,
}

impl AgentsSection {
    fn merge_from(&mut self, higher: AgentsSection) {
        self.enabled = higher.enabled.or(self.enabled);
        self.max_depth = higher.max_depth.or(self.max_depth);
        self.max_concurrent = higher.max_concurrent.or(self.max_concurrent);
        self.max_spawns_per_turn = higher.max_spawns_per_turn.or(self.max_spawns_per_turn);
        self.worktree_root = higher.worktree_root.or(self.worktree_root.take());
        self.shared_target_dir = higher.shared_target_dir.or(self.shared_target_dir.take());
        self.wake_on_finish = higher.wake_on_finish.or(self.wake_on_finish);

        if !higher.roles.is_empty() {
            self.roles.extend(higher.roles);
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct UiSection {
    pub max_image_encoded_bytes: Option<usize>,
    /// Enable terminal mouse capture and wheel scrolling.
    pub mouse: Option<bool>,
    /// Show provider reasoning as dim italic text. Hidden by default.
    pub show_reasoning: Option<bool>,
    /// Ring the bell and raise a desktop notification. On by default.
    pub notifications: Option<bool>,
    /// Command that replaces `notify-send dx <message>`.
    pub notify_command: Option<Vec<String>>,
}

impl FileConfig {
    /// Overlay `higher`; restricted layers can only add to denials.
    fn merge(mut self, higher: FileConfig, may_grant_authority: bool) -> FileConfig {
        self.provider.model = higher.provider.model.or(self.provider.model);
        self.provider.litellm_base_url = higher
            .provider
            .litellm_base_url
            .or(self.provider.litellm_base_url);
        self.provider.catalog_timeout_ms = higher
            .provider
            .catalog_timeout_ms
            .or(self.provider.catalog_timeout_ms);
        self.network.proxy = higher.network.proxy.or(self.network.proxy);
        self.agent.max_steps = higher.agent.max_steps.or(self.agent.max_steps);
        self.agent.max_output_tokens = higher
            .agent
            .max_output_tokens
            .or(self.agent.max_output_tokens);
        self.agent.context_limit = higher.agent.context_limit.or(self.agent.context_limit);
        self.agent.context_limit_fallback = higher
            .agent
            .context_limit_fallback
            .or(self.agent.context_limit_fallback);
        self.agent.mode = higher.agent.mode.or(self.agent.mode);
        self.agent.reasoning_effort = higher
            .agent
            .reasoning_effort
            .or(self.agent.reasoning_effort);
        self.agent.system_prompt_extra = higher
            .agent
            .system_prompt_extra
            .or(self.agent.system_prompt_extra);
        if !higher.agent.models.is_empty() {
            self.agent.models = higher.agent.models;
        }
        self.shell.default_timeout_ms = higher
            .shell
            .default_timeout_ms
            .or(self.shell.default_timeout_ms);
        self.shell.max_output_bytes = higher
            .shell
            .max_output_bytes
            .or(self.shell.max_output_bytes);
        if may_grant_authority {
            self.shell.deny_env = higher.shell.deny_env.or(self.shell.deny_env);
        } else if let Some(denied) = higher.shell.deny_env {
            append_new_names(self.shell.deny_env.get_or_insert_with(Vec::new), denied);
        }
        self.shell.notify_on_exit = higher.shell.notify_on_exit.or(self.shell.notify_on_exit);
        self.ui.max_image_encoded_bytes = higher
            .ui
            .max_image_encoded_bytes
            .or(self.ui.max_image_encoded_bytes);
        self.ui.mouse = higher.ui.mouse.or(self.ui.mouse);
        self.ui.show_reasoning = higher.ui.show_reasoning.or(self.ui.show_reasoning);
        self.ui.notifications = higher.ui.notifications.or(self.ui.notifications);
        self.ui.notify_command = higher.ui.notify_command.or(self.ui.notify_command.take());
        if higher.skills.active.is_some() {
            self.skills.active = higher.skills.active;
        }

        if !higher.skills.paths.is_empty() {
            self.skills.paths = higher.skills.paths;
        }
        if may_grant_authority {
            if !higher.tools.disabled.is_empty() {
                self.tools.disabled = higher.tools.disabled;
            }
        } else {
            append_new_names(&mut self.tools.disabled, higher.tools.disabled);
        }
        self.telegram.allowed_user_ids = higher
            .telegram
            .allowed_user_ids
            .or(self.telegram.allowed_user_ids);
        self.tools.lazy_mcp = higher.tools.lazy_mcp.or(self.tools.lazy_mcp);
        self.tools.codemode_timeout_ms = higher
            .tools
            .codemode_timeout_ms
            .or(self.tools.codemode_timeout_ms);
        self.mcp.startup_timeout_ms = higher
            .mcp
            .startup_timeout_ms
            .or(self.mcp.startup_timeout_ms);
        // Servers are merged by name: a higher layer replaces one definition
        // whole rather than blending a local command with a remote URL.
        self.mcp.servers.extend(higher.mcp.servers);
        self.agent.compaction.merge_from(higher.agent.compaction);
        self.agents.merge_from(higher.agents);
        self.swarm.merge_from(higher.swarm);
        self.warming.merge_from(higher.warming);

        self
    }

    /// Apply values from `overrides` where present.
    fn apply_overrides(&mut self, overrides: &CliOverrides) {
        if let Some(model) = &overrides.model {
            self.provider.model = Some(model.clone());
        }

        if let Some(max_steps) = overrides.max_steps {
            self.agent.max_steps = Some(max_steps);
        }

        if let Some(mode) = overrides.mode {
            self.agent.mode = Some(mode);
        }
    }

    fn apply_env(&mut self, env: &EnvSource) -> Result<(), ConfigError> {
        if let Some(model) = env.get("DX_MODEL") {
            self.provider.model = Some(model);
        }

        if let Some(raw) = non_empty(env.get("DX_MODE")) {
            self.agent.mode = Some(Mode::parse(&raw).ok_or_else(|| {
                ConfigError::Invalid("DX_MODE: expected `plan` or `coding`".to_owned())
            })?);
        }

        Ok(())
    }
}

fn append_new_names(lower: &mut Vec<String>, higher: Vec<String>) {
    for name in higher {
        if !lower.contains(&name) {
            lower.push(name);
        }
    }
}

/// Highest-priority command-line values.
#[derive(Debug, Clone, Default)]
pub struct CliOverrides {
    pub model: Option<String>,
    pub max_steps: Option<u32>,
    pub mode: Option<Mode>,
}

/// Injectable environment lookup so tests never mutate the process environment.
#[derive(Debug, Clone)]
pub enum EnvSource {
    Process,
    /// An explicit environment for embedded sessions.
    Map(BTreeMap<String, String>),
}

impl EnvSource {
    pub fn get(&self, name: &str) -> Option<String> {
        match self {
            Self::Process => std::env::var(name).ok(),
            Self::Map(values) => values.get(name).cloned(),
        }
    }
    pub fn xdg_home(&self, variable: &str, home_suffix: &str) -> Option<PathBuf> {
        self.get(variable)
            .as_deref()
            .and_then(absolute_path)
            .or_else(|| {
                self.get("HOME")
                    .as_deref()
                    .and_then(absolute_path)
                    .map(|home| home.join(home_suffix))
            })
    }
}

fn absolute_path(value: &str) -> Option<PathBuf> {
    let path = Path::new(value);

    path.is_absolute().then(|| path.to_owned())
}

/// Where configuration files may live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigPaths {
    pub system: Vec<PathBuf>,
    /// Directories behind [`ConfigPaths::system`], without the `dx` suffix.
    pub system_dirs: Vec<PathBuf>,
    pub user: PathBuf,
    pub project: PathBuf,
    pub explicit: Option<PathBuf>,
}

impl ConfigPaths {
    pub fn discover(root: &Path, explicit: Option<PathBuf>, env: &EnvSource) -> Self {
        let system_dirs = env
            .get("XDG_CONFIG_DIRS")
            .filter(|value| !value.trim().is_empty())
            .map(|value| {
                value
                    .split(':')
                    .filter_map(absolute_path)
                    .collect::<Vec<_>>()
            })
            .filter(|paths| !paths.is_empty())
            .unwrap_or_else(|| vec![PathBuf::from("/etc/xdg")]);
        let system = system_dirs
            .iter()
            .map(|dir| dir.join("dx/config.toml"))
            .collect();

        let user = env
            .xdg_home("XDG_CONFIG_HOME", ".config")
            .map(|base| base.join("dx/config.toml"))
            .unwrap_or_default();

        Self {
            system,
            system_dirs,
            user,
            project: root.join(".dx/config.toml"),
            explicit,
        }
    }

    fn layers(&self) -> Vec<(PathBuf, LayerKind)> {
        let mut layers = self
            .system
            .iter()
            .cloned()
            .map(|path| (path, LayerKind::System))
            .collect::<Vec<_>>();

        layers.push((self.user.clone(), LayerKind::User));
        layers.push((self.project.clone(), LayerKind::Project));

        if let Some(explicit) = &self.explicit {
            layers.push((explicit.clone(), LayerKind::Explicit));
        }

        layers
            .into_iter()
            .filter(|(path, _)| !path.as_os_str().is_empty())
            .collect()
    }
}

/// Where one effective setting came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigSource {
    Cli,
    Environment,
    ExplicitFile,
    TrustedProject,
    UntrustedProject,
    User,
    System,
    Stored,
    Default,
}

impl ConfigSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Cli => "CLI",
            Self::Environment => "environment",
            Self::ExplicitFile => "explicit file",
            Self::TrustedProject => "trusted project",
            Self::UntrustedProject => "project (untrusted)",
            Self::User => "user",
            Self::System => "system",
            Self::Stored => "stored",
            Self::Default => "default",
        }
    }
}

/// One effective configuration setting with its winning source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingRow {
    pub key: String,
    pub value: String,
    pub source: ConfigSource,
}

/// Effective settings and the warnings produced while merging them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigReport {
    pub settings: Vec<SettingRow>,
    pub warnings: Vec<String>,
    /// Project settings an untrusted project layer could not apply.
    pub restricted: Vec<String>,
}

/// Provenance of a configuration file layer.
///
/// System and project files are part of the checkout or the host's defaults:
/// they may adjust ordinary behavior but cannot grant authority to run
/// mutating tools or redirect credentials to another endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LayerKind {
    System,
    User,
    Project,
    Explicit,
}

impl LayerKind {
    fn description(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Project => "project",
            Self::Explicit => "explicitly selected",
        }
    }

    /// Whether this layer may grant authority.
    ///
    /// System configuration never may: it is root-owned and there is nobody to
    /// ask. A project layer may only when the user has trusted that project.
    fn may_grant_authority(self, project: ProjectTrust) -> bool {
        match self {
            Self::User | Self::Explicit => true,
            Self::Project => project.is_trusted(),
            Self::System => false,
        }
    }
}

/// Where a skill root sits in the discovery precedence order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillSource {
    Project,
    ConventionalProject,
    User,
    System,
    Extra,
}

impl SkillSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::ConventionalProject => "project (.agents)",
            Self::User => "user",
            Self::System => "system",
            Self::Extra => "extra",
        }
    }
}

/// One ordered skill discovery root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillRoot {
    pub path: PathBuf,
    pub source: SkillSource,
}

/// Fully resolved run settings.
///
/// Credentials are held as [`dx_core::Secret`], so the derived `Debug` never
/// prints a key.
#[derive(Debug, Clone)]
pub struct Settings {
    pub telegram_users: Vec<std::num::NonZeroU64>,
    pub root: RootInfo,
    /// Directory dx was launched from; shell commands start here.
    pub launch_dir: PathBuf,
    pub agents: AgentSettings,
    /// The swarm budget `[swarm] budget_usd` resolves to.
    pub swarm: SwarmSettings,
    /// Opt-in idle session warming (`[warming]`).
    pub warming: WarmingSettings,
    /// When automatic compaction starts early (`[agent.compaction]`).
    pub compaction: CompactionSettings,
    pub model: Option<String>,
    /// The LiteLLM endpoint in force after `config::resolve`: the validated
    /// `LITELLM_BASE_URL` value, else the validated `provider.litellm_base_url`,
    /// else `dx_litellm::DEFAULT_BASE_URL`, always in canonical `<root>/v1`
    /// form. `auth::apply_auth` overrides it with a saved `auth.json` URL when
    /// `litellm_base_url_env` is `None`.
    pub litellm_base_url: String,
    /// The validated `provider.litellm_base_url` (or `dx_litellm::DEFAULT_BASE_URL`
    /// when unset), ignoring `LITELLM_BASE_URL` and `auth.json`. This is the
    /// endpoint a live session falls back to once its saved URL is removed or
    /// left blank.
    pub litellm_base_url_config: String,
    /// The canonical `LITELLM_BASE_URL` value when set; it outranks a saved
    /// `auth.json` URL.
    pub litellm_base_url_env: Option<String>,
    pub proxy: dx_http::ProxyPolicy,
    /// OpenRouter credential.
    pub openrouter_api_key: Option<dx_core::Secret>,
    /// OpenCode Go credential, from `OPENCODE_GO_API_KEY` or `/login`.
    pub opencode_go_api_key: Option<dx_core::Secret>,
    /// LiteLLM credential, from `LITELLM_API_KEY` or `/login`.
    pub litellm_api_key: Option<dx_core::Secret>,
    pub chatgpt_auth_path: Option<PathBuf>,
    /// Provider a bare, unresolvable model id defaults to.
    pub mode: Mode,
    pub reasoning_effort: ReasoningEffort,
    /// Per-model reasoning overrides keyed by model id or bare name.
    pub reasoning_models: BTreeMap<String, ModelReasoningSection>,
    /// Per-turn model step limit. `None` leaves a turn unbounded.
    pub max_steps: Option<u32>,
    pub max_output_tokens: Option<u32>,
    pub context_limit: Option<u64>,
    /// Used only when the model catalog has no context length for the model.
    pub context_limit_fallback: u64,
    pub max_image_encoded_bytes: usize,
    /// Capture mouse events for wheel scrolling in the TUI.
    pub mouse: bool,
    /// Show provider reasoning in the TUI. Display-only.
    pub show_reasoning: bool,
    /// Ring the bell and raise a desktop notification on attention events.
    pub notifications: bool,
    /// Command that replaces the `notify-send` fallback.
    pub notify_command: Vec<String>,
    /// Wake an idle agent when a background process exits.
    pub notify_on_exit: bool,
    /// Deadline for model catalog discovery, independent of chat requests.
    pub catalog_timeout: Duration,
    pub catalog_cache_root: Option<PathBuf>,
    pub system_prompt_extra: String,
    pub default_timeout: Duration,
    pub max_output_bytes: usize,
    pub deny_env: Vec<String>,
    /// Tools withheld from the model for this run.
    pub tool_disabled: BTreeSet<String>,
    pub lazy_mcp: bool,
    /// Hard wall for one codemode script, including nested calls.
    pub codemode_timeout: Duration,
    /// Skill roots in precedence order: project, user, system, extras.
    pub skill_roots: Vec<SkillRoot>,
    pub active_skills: Vec<String>,
    pub(crate) trusted_project_skills: bool,
    /// Configured MCP servers, resolved and credential-free.
    pub mcp_servers: Vec<dx_mcp::ServerConfig>,
    /// Per-server MCP startup deadline.
    pub mcp_startup_timeout: Duration,
    pub config_sources: Vec<PathBuf>,
    pub warnings: Vec<String>,
}

impl Settings {
    pub fn require_model(&self) -> Result<&str, ConfigError> {
        match self.model.as_deref() {
            Some(model) if !model.trim().is_empty() => Ok(model),
            _ => Err(ConfigError::ModelNotConfigured),
        }
    }
}

/// Fully resolved child-agent settings.
#[derive(Debug, Clone)]
pub struct AgentSettings {
    pub enabled: bool,
    pub limits: dx_core::AgentLimits,
    pub worktree_root: Option<PathBuf>,
    pub shared_target_dir: Option<PathBuf>,
    pub wake_on_finish: bool,
    /// Configured roles plus every built-in role the configuration left absent.
    pub roles: BTreeMap<String, dx_core::RoleProfile>,
}

impl Default for AgentSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            limits: dx_core::AgentLimits::default(),
            worktree_root: None,
            shared_target_dir: None,
            wake_on_finish: true,
            roles: BTreeMap::new(),
        }
    }
}

/// Fully resolved swarm settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwarmSettings {
    /// The budget one `/swarm` starts with, and the ceiling a restricted project
    /// layer may lower but not raise.
    pub budget: dx_core::usage::Decimal,
}

impl Default for SwarmSettings {
    fn default() -> Self {
        Self {
            budget: default_swarm_budget(),
        }
    }
}

/// Fully resolved idle session-warming settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarmingSettings {
    pub enabled: bool,
    pub interval: Duration,
    pub duration: Duration,
    pub prompt: String,
}

impl Default for WarmingSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            interval: DEFAULT_WARMING_INTERVAL,
            duration: DEFAULT_WARMING_DURATION,
            prompt: DEFAULT_WARMING_PROMPT.to_owned(),
        }
    }
}

/// Fully resolved automatic-compaction settings (`[agent.compaction]`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactionSettings {
    pub background: bool,
    pub keep_recent_tokens: Option<u64>,
    /// Global percentage of the context window, or `None` for the reserve
    /// trigger alone.
    pub threshold_percent: Option<u8>,
    /// Exact `route:model-id` percentages that win over the global value.
    pub models: BTreeMap<String, u8>,
}

impl CompactionSettings {
    pub fn retention(&self) -> u64 {
        self.keep_recent_tokens
            .unwrap_or(dx_core::context::COMPACTION_KEEP_RECENT_TOKENS)
    }

    /// The percentage that may start auto-compaction earlier for one model.
    ///
    /// `route` is the canonical billing route id of the request (`openrouter`,
    /// `opencode-go`, or `chatgpt`), or `None` when no route is known. An exact
    /// `route:model-id` entry wins over the global value; `None` matches no
    /// exact entry but still finds the global one. With no percentage at all the
    /// reserve-based trigger stands alone.
    pub fn threshold_for(&self, route: Option<&str>, model: &str) -> Option<u8> {
        if let Some(route) = route
            && let Some(percent) = self.models.get(&format!("{route}:{model}"))
        {
            return Some(*percent);
        }

        self.threshold_percent
    }
}

/// Add every built-in role whose name the resolved configuration leaves absent.
///
/// Installed after the last configuration layer is resolved, so a role the user
/// configured under the same name stays exactly as written — nothing from the
/// built-in is merged into it — and no configuration layer ever sees a built-in
/// to override. Installation follows the `[tools]` diagnostics so a built-in's
/// tool list is never reported as a role the user configured. `general` is one
/// of these, which is why an ad hoc spawn needs no configuration.
fn install_builtin_roles(roles: &mut BTreeMap<String, dx_core::RoleProfile>) {
    for builtin in &dx_core::BUILTIN_ROLES {
        roles
            .entry(builtin.name.to_owned())
            .or_insert_with(|| builtin.profile());
    }
}

/// Validate and flatten the `[agents]` section.
fn resolve_agents(
    section: AgentsSection,
    warnings: &mut Vec<String>,
) -> Result<AgentSettings, ConfigError> {
    let mut limits = dx_core::AgentLimits::default();

    if section.max_depth.is_some() {
        warnings.push("children are single level; `agents.max_depth` is ignored".to_owned());
    }

    if let Some(concurrent) = section.max_concurrent {
        limits.max_concurrent = concurrent;
    }

    if let Some(spawns) = section.max_spawns_per_turn {
        limits.max_spawns_per_turn = spawns;
    }

    let mut roles = BTreeMap::new();

    for (name, role) in section.roles {
        let isolation = match role.isolation.as_deref().map(str::trim) {
            Some("") | None => None,
            Some(raw) => match dx_core::Isolation::parse(raw) {
                Some(isolation) => Some(isolation),
                None => {
                    warnings.push(format!(
                        "unknown agents.roles.{name}.isolation `{raw}`; expected `shared`, \
                         `worktree`, or `integration`; using `shared`"
                    ));
                    None
                }
            },
        };

        let tools = match role.tools {
            None => None,
            Some(entries) => Some(dx_core::ToolSelection::parse(&entries).map_err(|error| {
                ConfigError::Invalid(format!("agents.roles.{name}.tools: {error}"))
            })?),
        };
        for tool in tools.iter().flat_map(dx_core::ToolSelection::additions) {
            if dx_core::ALWAYS_EXCLUDED_CHILD_TOOLS.contains(&tool) {
                warnings.push(format!(
                    "`agents.roles.{name}.tools` lists `{tool}`; child agents cannot use it, so \
                     it is ignored"
                ));
            }
        }

        roles.insert(
            name.clone(),
            dx_core::RoleProfile {
                instructions: role.instructions.unwrap_or_default(),
                tools,
                isolation,
            },
        );
    }

    Ok(AgentSettings {
        enabled: section.enabled.unwrap_or(true),
        limits,
        worktree_root: section.worktree_root,
        shared_target_dir: section.shared_target_dir,
        wake_on_finish: section.wake_on_finish.unwrap_or(true),
        roles,
    })
}

/// Validate and flatten the `[swarm]` section.
fn resolve_swarm(section: SwarmSection) -> Result<SwarmSettings, ConfigError> {
    let budget = match section.budget_usd.as_deref().map(str::trim) {
        None | Some("") => default_swarm_budget(),
        Some(raw) => parse_swarm_budget(raw)?,
    };

    Ok(SwarmSettings { budget })
}

fn parse_swarm_budget(value: &str) -> Result<dx_core::usage::Decimal, ConfigError> {
    dx_core::swarm::parse_usd(value).map_err(|_| {
        ConfigError::Invalid("`swarm.budget_usd`: expected a positive dollar amount".to_owned())
    })
}

/// The built-in swarm budget.
fn default_swarm_budget() -> dx_core::usage::Decimal {
    dx_core::usage::Decimal::parse(DEFAULT_SWARM_BUDGET_USD)
        .expect("the built-in swarm budget is a dollar amount")
}

/// Validate and flatten the `[agent.compaction]` section.
///
/// The map is keyed by the canonical pin, so a lookup is one exact string. A
/// key that does not round-trip through [`ModelPin`](crate::model_select::ModelPin)
/// is refused rather than normalized: two spellings of one pin would otherwise
/// silently become two entries, one of them unreachable.
fn resolve_compaction(section: CompactionSection) -> Result<CompactionSettings, ConfigError> {
    let threshold_percent = match section.threshold_percent {
        Some(percent) => Some(compaction_percent(
            "agent.compaction.threshold_percent",
            percent,
        )?),
        None => None,
    };
    let mut models = BTreeMap::new();

    for (raw, percent) in section.models {
        let pin = crate::model_select::ModelPin::parse(&raw).map_err(|error| {
            ConfigError::Invalid(format!("`agent.compaction.models` key `{raw}`: {error}"))
        })?;
        let canonical = pin.to_string();

        if canonical != raw {
            return Err(ConfigError::Invalid(format!(
                "`agent.compaction.models` key `{raw}` is not a canonical pin; write `{canonical}`"
            )));
        }

        let setting = format!("agent.compaction.models.\"{canonical}\"");

        models.insert(canonical, compaction_percent(&setting, percent)?);
    }

    Ok(CompactionSettings {
        background: section.background.unwrap_or_default(),
        keep_recent_tokens: section.keep_recent_tokens,
        threshold_percent,
        models,
    })
}

/// Validate one configured percentage, naming the setting that carried it.
fn compaction_percent(setting: &str, percent: u32) -> Result<u8, ConfigError> {
    let percent_u64 = u64::from(percent);

    if !(MIN_COMPACTION_PERCENT..=MAX_COMPACTION_PERCENT).contains(&percent_u64) {
        return Err(ConfigError::Invalid(format!(
            "`{setting}` must be between {MIN_COMPACTION_PERCENT} and {MAX_COMPACTION_PERCENT}"
        )));
    }

    Ok(percent as u8)
}

/// Parse a human-readable positive duration such as `"30s"`, `"4m"`, `"4m30s"`,
/// `"1h"`, `"5 minutes"`, or `"1 hour"`.
pub fn parse_warming_duration(raw: &str) -> Result<Duration, String> {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return Err("duration must not be empty".to_owned());
    }

    let bytes = trimmed.as_bytes();
    let mut index = 0;
    let mut total_secs: u64 = 0;
    let mut saw_part = false;

    while index < bytes.len() {
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }

        if index >= bytes.len() {
            break;
        }

        let num_start = index;

        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }

        if index == num_start {
            return Err(format!("invalid duration `{trimmed}`"));
        }

        let value: u64 = trimmed[num_start..index]
            .parse()
            .map_err(|_| format!("duration `{trimmed}` is too large"))?;

        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }

        let unit_start = index;

        while index < bytes.len() && bytes[index].is_ascii_alphabetic() {
            index += 1;
        }

        let unit = trimmed[unit_start..index].to_ascii_lowercase();
        let multiplier: u64 = match unit.as_str() {
            "s" | "sec" | "secs" | "second" | "seconds" => 1,
            "m" | "min" | "mins" | "minute" | "minutes" => 60,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600,
            _ => return Err(format!("unknown duration unit `{unit}` in `{trimmed}`")),
        };

        let part = value
            .checked_mul(multiplier)
            .ok_or_else(|| format!("duration `{trimmed}` overflows"))?;

        total_secs = total_secs
            .checked_add(part)
            .ok_or_else(|| format!("duration `{trimmed}` overflows"))?;
        saw_part = true;
    }

    if !saw_part || total_secs == 0 {
        return Err(format!("duration `{trimmed}` must be greater than zero"));
    }

    Ok(Duration::from_secs(total_secs))
}

/// Validate and flatten the `[warming]` section.
///
/// Invalid timing while `enabled = true` logs a warning and disables warming
/// rather than blocking startup.
fn resolve_warming(section: WarmingSection, warnings: &mut Vec<String>) -> WarmingSettings {
    let mut settings = WarmingSettings::default();

    if let Some(prompt) = section.prompt {
        let trimmed = prompt.trim();

        if !trimmed.is_empty() {
            settings.prompt = trimmed.to_owned();
        }
    }

    if !section.enabled.unwrap_or(false) {
        return settings;
    }

    let interval = match section.interval.as_deref() {
        Some(raw) => match parse_warming_duration(raw) {
            Ok(duration) => duration,
            Err(error) => {
                warnings.push(format!(
                    "disabling session warming: warming.interval: {error}"
                ));

                return settings;
            }
        },
        None => DEFAULT_WARMING_INTERVAL,
    };

    let duration = match section.duration.as_deref() {
        Some(raw) => match parse_warming_duration(raw) {
            Ok(duration) => duration,
            Err(error) => {
                warnings.push(format!(
                    "disabling session warming: warming.duration: {error}"
                ));

                return settings;
            }
        },
        None => DEFAULT_WARMING_DURATION,
    };

    if interval >= duration {
        warnings.push(
            "disabling session warming: `warming.interval` must be shorter than `warming.duration`"
                .to_owned(),
        );

        return settings;
    }

    // A deadline is an `Instant` offset, so an absurd configured duration must
    // not be allowed to overflow it in the idle loop.
    if interval > MAX_WARMING_DURATION || duration > MAX_WARMING_DURATION {
        warnings.push(format!(
            "disabling session warming: `warming.interval` and `warming.duration` must be at most\
             {} hours",
            MAX_WARMING_DURATION.as_secs() / 3_600
        ));

        return settings;
    }

    settings.enabled = true;
    settings.interval = interval;
    settings.duration = duration;

    settings
}

/// Validate and deduplicate the `[tools]` section.
///
/// A misspelled name is an error rather than a silent no-op: a typo that
/// disables nothing is indistinguishable from one that disabled the wrong tool.
fn resolve_tools(
    section: ToolsSection,
    roles: &BTreeMap<String, dx_core::RoleProfile>,
    warnings: &mut Vec<String>,
) -> Result<BTreeSet<String>, ConfigError> {
    let known = known_tool_names();
    let mut disabled = BTreeSet::new();

    for name in section.disabled {
        let name = name.trim();

        // An `mcp__` name cannot be validated here: the set depends on which
        // servers started. It is resolved against the live registry after
        // startup, and a name that matches nothing is a warning rather than an
        // error because a server may legitimately be down for this run.
        if dx_mcp::is_mcp_name(name) {
            disabled.insert(name.to_owned());

            continue;
        }

        if !known.contains(&name) {
            return Err(ConfigError::Invalid(format!(
                "unknown tool `{name}` in `tools.disabled`: expected one of {}",
                known.join(", ")
            )));
        }

        disabled.insert(name.to_owned());
    }

    for (role, profile) in roles {
        for tool in profile
            .tools
            .iter()
            .flat_map(dx_core::ToolSelection::additions)
        {
            if disabled.contains(tool) {
                warnings.push(format!(
                    "`agents.roles.{role}.tools` lists `{tool}`, which `tools.disabled` withholds; \
                     the role will not have it"
                ));
            }
        }
    }

    Ok(disabled)
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read configuration file {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("invalid configuration in {path}: {message}")]
    Parse { path: PathBuf, message: String },

    #[error("invalid configuration in {path}: {message}")]
    InvalidIn { path: PathBuf, message: String },

    #[error("invalid configuration: {0}")]
    Invalid(String),

    #[error("cannot write configuration file {path}: {source}")]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error(
        "no model is configured: pass --model, set DX_MODEL, or set `provider.model` in a dx \
         configuration file"
    )]
    ModelNotConfigured,

    #[error("{}", .0.missing_credentials_message())]
    MissingCredentials(crate::providers::Route),

    #[error("cannot read project instructions {path}: {source}")]
    Instructions {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error(transparent)]
    Mcp(#[from] dx_mcp::ConfigError),
}

/// The exact project configuration observed at startup, even if absent.
pub struct ProjectConfigSnapshot(Option<PresentProjectConfig>);

struct PresentProjectConfig {
    parsed: FileConfig,
    warnings: Vec<String>,
    hash: String,
}

impl ProjectConfigSnapshot {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let read_error = |source| ConfigError::Read {
            path: path.to_owned(),
            source,
        };
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Self(None)),
            Err(error) => return Err(read_error(error)),
        };
        let text = std::str::from_utf8(&bytes).map_err(|error| {
            read_error(std::io::Error::new(std::io::ErrorKind::InvalidData, error))
        })?;
        let mut warnings = Vec::new();
        let parsed = parse_layer(path, text, &mut warnings)?;

        Ok(Self(Some(PresentProjectConfig {
            parsed,
            warnings,
            hash: digest(&bytes),
        })))
    }

    pub fn hash(&self) -> Option<&str> {
        self.0.as_ref().map(|snapshot| snapshot.hash.as_str())
    }

    pub fn requires_trust(&self) -> Vec<String> {
        self.0
            .as_ref()
            .map(|snapshot| snapshot.parsed.requires_trust())
            .unwrap_or_default()
    }

    /// The project settings the restricted layer actually strips, given the
    /// lower layers from `paths`.
    pub fn restricted_keys(&self, paths: &ConfigPaths) -> Result<Vec<String>, ConfigError> {
        Ok(load(paths, self, ProjectTrust::Restricted)?.restricted)
    }
}

/// SHA-256 of the bytes, in the lowercase hex format used by trust.json.
fn digest(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;

    let hash = Sha256::digest(bytes);
    let mut hex = String::with_capacity(hash.len() * 2);

    for byte in hash {
        write!(hex, "{byte:02x}").expect("writing to a String cannot fail");
    }

    hex
}

#[derive(Debug, Clone)]
struct SettingOrigin {
    source: ConfigSource,
    path: Option<PathBuf>,
}

struct LoadedConfig {
    merged: FileConfig,
    sources: Vec<PathBuf>,
    warnings: Vec<String>,
    setting_sources: BTreeMap<String, SettingOrigin>,
    restricted: Vec<String>,
}

/// Resolve every existing configuration layer, lowest priority first.
fn load(
    paths: &ConfigPaths,
    snapshot: &ProjectConfigSnapshot,
    project: ProjectTrust,
) -> Result<LoadedConfig, ConfigError> {
    let mut merged = FileConfig::default();
    let mut sources = Vec::new();
    let mut warnings = Vec::new();
    let mut setting_sources = BTreeMap::new();
    let mut restricted = Vec::new();
    let mut seen_system = false;

    for (path, kind) in paths.layers() {
        let mut parsed = if kind == LayerKind::Project {
            let Some(snapshot) = &snapshot.0 else {
                continue;
            };

            warnings.extend(snapshot.warnings.iter().cloned());
            snapshot.parsed.clone()
        } else {
            if !path.exists() || (kind == LayerKind::System && seen_system) {
                continue;
            }

            let text = std::fs::read_to_string(&path).map_err(|source| ConfigError::Read {
                path: path.clone(),
                source,
            })?;
            parse_layer(&path, &text, &mut warnings)?
        };

        let may_grant_authority = kind.may_grant_authority(project);

        if matches!(kind, LayerKind::System | LayerKind::Project)
            && parsed.telegram.allowed_user_ids.take().is_some()
        {
            warnings.push("ignoring `telegram.allowed_user_ids`: only user configuration or --config may grant access".to_owned());
        }

        if matches!(kind, LayerKind::System | LayerKind::Project)
            && parsed.tools.lazy_mcp.take().is_some()
        {
            warnings.push(format!(
                "ignoring `tools.lazy_mcp` from {} configuration {}: select it in user configuration or --config",
                kind.description(),
                path.display(),
            ));
        }

        if !may_grant_authority {
            let mut layer_restricted = Vec::new();
            restrict_untrusted_layer(
                &mut parsed,
                &merged,
                kind,
                &path,
                &mut warnings,
                &mut layer_restricted,
            );

            if kind == LayerKind::Project {
                restricted = layer_restricted;
            }
        }

        record_layer_sources(
            &parsed,
            layer_source(kind, project),
            &path,
            &mut setting_sources,
        );
        merged = merged.merge(parsed, may_grant_authority);
        sources.push(path);

        if kind == LayerKind::System {
            seen_system = true;
        }
    }

    Ok(LoadedConfig {
        merged,
        sources,
        warnings,
        setting_sources,
        restricted,
    })
}

fn layer_source(kind: LayerKind, project: ProjectTrust) -> ConfigSource {
    match kind {
        LayerKind::System => ConfigSource::System,
        LayerKind::User => ConfigSource::User,
        LayerKind::Explicit => ConfigSource::ExplicitFile,
        LayerKind::Project if project.is_trusted() => ConfigSource::TrustedProject,
        LayerKind::Project => ConfigSource::UntrustedProject,
    }
}

/// Record every setting one restricted layer carries, so the report can name
/// the layer that won each key without replaying the merge.
fn record_layer_sources(
    config: &FileConfig,
    source: ConfigSource,
    path: &Path,
    sources: &mut BTreeMap<String, SettingOrigin>,
) {
    let origin = SettingOrigin {
        source,
        path: Some(path.to_path_buf()),
    };
    let put = |sources: &mut BTreeMap<String, SettingOrigin>, key: &str| {
        sources.insert(key.to_owned(), origin.clone());
    };
    macro_rules! record_options {
        ($($($field:ident).+),+ $(,)?) => {
            $(if config.$($field).+.is_some() {
                put(sources, stringify!($($field).+));
            })+
        };
    }
    record_options!(
        provider.model,
        provider.litellm_base_url,
        provider.catalog_timeout_ms,
        network.proxy,
        agent.max_steps,
        agent.max_output_tokens,
        agent.context_limit,
        agent.context_limit_fallback,
        agent.mode,
        agent.reasoning_effort,
        agent.system_prompt_extra,
        agent.compaction.background,
        agent.compaction.keep_recent_tokens,
        agent.compaction.threshold_percent,
        shell.default_timeout_ms,
        shell.max_output_bytes,
        shell.deny_env,
        shell.notify_on_exit,
        ui.max_image_encoded_bytes,
        ui.mouse,
        ui.show_reasoning,
        ui.notifications,
        ui.notify_command,
        agents.enabled,
        agents.max_depth,
        agents.max_concurrent,
        agents.max_spawns_per_turn,
        agents.worktree_root,
        agents.shared_target_dir,
        agents.wake_on_finish,
        telegram.allowed_user_ids,
        tools.lazy_mcp,
        tools.codemode_timeout_ms,
        swarm.budget_usd,
        warming.enabled,
        warming.interval,
        warming.duration,
        warming.prompt,
        mcp.startup_timeout_ms,
    );

    if !config.agent.models.is_empty() {
        put(sources, "agent.models");
        for name in config.agent.models.keys() {
            sources.insert(format!("agent.models.{name}"), origin.clone());
        }
    }
    if !config.agent.compaction.models.is_empty() {
        put(sources, "agent.compaction.models");
        for pin in config.agent.compaction.models.keys() {
            sources.insert(format!("agent.compaction.models.{pin}"), origin.clone());
        }
    }
    if config.skills.active.is_some() {
        put(sources, "skills.active");
    }

    if !config.skills.paths.is_empty() {
        put(sources, "skills.paths");
    }
    if !config.agents.roles.is_empty() {
        put(sources, "agents.roles");
        for name in config.agents.roles.keys() {
            sources.insert(format!("agents.roles.{name}"), origin.clone());
        }
    }
    if !config.tools.disabled.is_empty() {
        put(sources, "tools.disabled");
    }
    if !config.mcp.servers.is_empty() {
        put(sources, "mcp.servers");
        for name in config.mcp.servers.keys() {
            sources.insert(format!("mcp.servers.{name}"), origin.clone());
        }
    }
}

impl FileConfig {
    /// The keys in this layer that a restricted project may not set.
    ///
    /// One predicate, used to decide whether to ask the user and to name the
    /// settings the restriction pass strips, so the two lists cannot drift
    /// apart. An empty result means this configuration is ordinary and a
    /// project carrying only it never prompts.
    ///
    /// A lone layer has no lower layers to compare against, so a limit counts
    /// as raised when it goes above the built-in default. The merge pass does
    /// have the lower layers and judges a raise against them instead.
    pub fn requires_trust(&self) -> Vec<String> {
        let mut keys = Vec::new();

        if self.provider.litellm_base_url.is_some() {
            keys.push("provider.litellm_base_url".to_owned());
        }

        if self.network.proxy.is_some() {
            keys.push("network.proxy".to_owned());
        }

        if self.provider.model.is_some() {
            keys.push("provider.model".to_owned());
        }

        if self.skills.active.is_some() {
            keys.push("skills.active".to_owned());
        }

        if !self.skills.paths.is_empty() {
            keys.push("skills.paths".to_owned());
        }

        if self.ui.notify_command.is_some() {
            keys.push("ui.notify_command".to_owned());
        }

        if matches!(self.agent.mode, Some(Mode::Coding)) {
            keys.push("agent.mode = \"coding\"".to_owned());
        }

        if raises_output_budget(self.agent.max_output_tokens, None) {
            keys.push("agent.max_output_tokens".to_owned());
        }

        if raises_reasoning_effort(self.agent.reasoning_effort.as_deref(), None) {
            keys.push("agent.reasoning_effort".to_owned());
        }

        if raises(self.shell.max_output_bytes, None, DEFAULT_MAX_OUTPUT_BYTES) {
            keys.push("shell.max_output_bytes".to_owned());
        }

        if raises(
            self.tools.codemode_timeout_ms,
            None,
            DEFAULT_CODEMODE_TIMEOUT_MS,
        ) {
            keys.push("tools.codemode_timeout_ms".to_owned());
        }

        let limits = dx_core::AgentLimits::default();

        if raises(self.agents.max_concurrent, None, limits.max_concurrent) {
            keys.push("agents.max_concurrent".to_owned());
        }

        if raises(
            self.agents.max_spawns_per_turn,
            None,
            limits.max_spawns_per_turn,
        ) {
            keys.push("agents.max_spawns_per_turn".to_owned());
        }

        if raises(self.agents.enabled, None, true) {
            keys.push("agents.enabled".to_owned());
        }

        if raises(self.agents.wake_on_finish, None, true) {
            keys.push("agents.wake_on_finish".to_owned());
        }

        if raises_swarm_budget(self.swarm.budget_usd.as_deref(), None) {
            keys.push("swarm.budget_usd".to_owned());
        }

        if self.warming.has_authority_setting() {
            keys.push("warming".to_owned());
        }

        if self.agent.compaction.has_authority_setting() {
            keys.push("agent.compaction".to_owned());
        }

        for (name, server) in &self.mcp.servers {
            keys.push(mcp_server_trust_key(name, server));
        }

        keys
    }
}

/// Name what an MCP server would do, because "defines an MCP server" does not
/// tell the user whether it runs a program or talks to a remote endpoint with
/// their token.
fn mcp_server_trust_key(name: &str, server: &dx_mcp::ServerSection) -> String {
    let detail = if server.command.is_some() {
        "runs a program at startup"
    } else {
        "connects to a remote endpoint"
    };

    format!("mcp.servers.{name} ({detail})")
}

/// Whether an untrusted layer raises a bounded setting above the value the
/// lower layers already carry.
///
/// `None` means the lower layers leave the built-in `default` in force, so a
/// layer that names a bigger value is raising it. A layer that omits the
/// setting never raises it.
fn raises<T: Ord>(layer: Option<T>, baseline: Option<T>, default: T) -> bool {
    match layer {
        Some(layer) => layer > baseline.unwrap_or(default),
        None => false,
    }
}

/// Whether an untrusted layer raises the per-request output budget.
///
/// An unset lower value means the budget is a share of the model's context
/// window, which this pass cannot compute, so an explicit value counts as a
/// raise unless a lower layer named a budget it can lower.
fn raises_output_budget(layer: Option<u32>, baseline: Option<u32>) -> bool {
    match (layer, baseline) {
        (Some(value), Some(baseline)) => value > baseline,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

/// Whether an untrusted layer asks for deeper reasoning than the lower layers.
///
/// An unparseable value is not a raise here: it stays for the ordinary
/// validation error instead of being silently dropped.
fn raises_reasoning_effort(layer: Option<&str>, baseline: Option<&str>) -> bool {
    let Some(level) = layer.and_then(ReasoningEffort::parse) else {
        return false;
    };
    let baseline = baseline
        .and_then(ReasoningEffort::parse)
        .unwrap_or_default();

    level > baseline
}

/// Whether an untrusted layer raises the swarm budget above the lower layers'.
///
/// An unparseable value is not a raise here: it stays for the ordinary
/// validation error instead of being silently dropped.
fn raises_swarm_budget(layer: Option<&str>, baseline: Option<&str>) -> bool {
    let Some(amount) = layer.and_then(|value| dx_core::swarm::parse_usd(value.trim()).ok()) else {
        return false;
    };
    let baseline = baseline
        .and_then(|value| dx_core::swarm::parse_usd(value.trim()).ok())
        .unwrap_or_else(default_swarm_budget);

    amount > baseline
}

/// Keep an untrusted layer to tightening authority, never granting it.
///
/// The exhaustive destructuring is deliberate: a new `FileConfig` section must
/// come with a decision about whether System and Project files may set it.
/// Authority-bearing settings are the provider endpoint and model pin, extra
/// skill mounts, the notifier command, coding mode, and any limit raised above
/// the value `baseline` already carries. The remaining
/// sections are ordinary project configuration and cannot grant a tool the
/// parent does not already have. Values are never echoed in the warnings.
fn restrict_untrusted_layer(
    config: &mut FileConfig,
    baseline: &FileConfig,
    kind: LayerKind,
    path: &Path,
    warnings: &mut Vec<String>,
    restricted: &mut Vec<String>,
) {
    let FileConfig {
        telegram: _,
        provider,
        network,
        agent,
        shell,
        ui,
        skills,
        agents,
        tools,
        swarm,
        warming,
        mcp,
    } = config;

    if skills.active.take().is_some() {
        warnings.push(format!(
            "ignoring `skills.active` from {} configuration {}: only user configuration, an \
             explicitly selected --config file, or a trusted project may activate skills",
            kind.description(),
            path.display()
        ));
        restricted.push("skills.active".to_owned());
    }

    if !skills.paths.is_empty() {
        warnings.push(format!(
            "ignoring `skills.paths` from {} configuration {}: only user configuration, an \
             explicitly selected --config file, or a trusted project may widen the plan-mode \
             shell mount set",
            kind.description(),
            path.display()
        ));
        skills.paths.clear();
        restricted.push("skills.paths".to_owned());
    }

    // The LiteLLM endpoint is allowed from system, user, explicit, and trusted
    // project layers; only an untrusted project may not redirect it.
    if kind == LayerKind::Project && provider.litellm_base_url.is_some() {
        warnings.push(format!(
            "ignoring `provider.litellm_base_url` from {} configuration {}: only system or user \
             configuration, LITELLM_BASE_URL, an explicitly selected --config file, or a trusted \
             project may select the LiteLLM endpoint",
            kind.description(),
            path.display()
        ));
        provider.litellm_base_url = None;
        restricted.push("provider.litellm_base_url".to_owned());
    }

    if network.proxy.take().is_some() {
        warnings.push(format!(
            "ignoring `network.proxy` from {} configuration {}: only user configuration, an \
             explicitly selected --config file, or a trusted project may change the network proxy",
            kind.description(),
            path.display()
        ));
        restricted.push("network.proxy".to_owned());
    }

    if provider.model.is_some() {
        warnings.push(format!(
            "ignoring `provider.model` from {} configuration {}: only user configuration, --model, \
             DX_MODEL, an explicitly selected --config file, or a trusted project may choose the \
             model and the credential that pays for it",
            kind.description(),
            path.display()
        ));
        provider.model = None;
        restricted.push("provider.model".to_owned());
    }

    if ui.notify_command.is_some() {
        warnings.push(format!(
            "ignoring `ui.notify_command` from {} configuration {}: only user configuration, an \
             explicitly selected --config file, or a trusted project may select a host command",
            kind.description(),
            path.display()
        ));
        ui.notify_command = None;
        restricted.push("ui.notify_command".to_owned());
    }

    // A server definition selects a program to run and a URL to receive
    // credentials, which is the same class of setting as `provider.litellm_base_url`
    // and `skills.paths`. An untrusted layer may not add or override one.
    if !mcp.servers.is_empty() {
        warnings.push(format!(
            "ignoring {} MCP server definition(s) from {} configuration {}: only user \
             configuration, an explicitly selected --config file, or a trusted project may define \
             an MCP server",
            mcp.servers.len(),
            kind.description(),
            path.display()
        ));
        for (name, server) in mcp.servers.iter() {
            restricted.push(mcp_server_trust_key(name, server));
        }

        mcp.servers.clear();
    }

    // A lower-trust layer may tighten to plan mode, but selecting coding mode
    // is a grant. Dropping the value lets a user or system plan default stand.
    if matches!(agent.mode, Some(Mode::Coding)) {
        warnings.push(format!(
            "ignoring `agent.mode = \"coding\"` from {} configuration {}: untrusted configuration \
             may only select plan mode; pass --mode coding, set DX_MODE=coding, trust the \
             project, or select it in user configuration",
            kind.description(),
            path.display()
        ));
        agent.mode = None;
        restricted.push("agent.mode = \"coding\"".to_owned());
    }

    // The child fleet and the per-request budget multiply unattended spend.
    // Lowering them is ordinary project configuration; raising them is the
    // same class of authority as selecting the endpoint.
    let limits = dx_core::AgentLimits::default();

    if raises(
        agents.max_concurrent,
        baseline.agents.max_concurrent,
        limits.max_concurrent,
    ) {
        warnings.push(format!(
            "ignoring `agents.max_concurrent` from {} configuration {}: untrusted configuration \
             may lower the child-agent limit but not raise it; trust the project or raise it in \
             user configuration",
            kind.description(),
            path.display()
        ));
        agents.max_concurrent = None;
        restricted.push("agents.max_concurrent".to_owned());
    }

    if raises(
        agents.max_spawns_per_turn,
        baseline.agents.max_spawns_per_turn,
        limits.max_spawns_per_turn,
    ) {
        warnings.push(format!(
            "ignoring `agents.max_spawns_per_turn` from {} configuration {}: untrusted \
             configuration may lower the spawn limit but not raise it; trust the project or raise \
             it in user configuration",
            kind.description(),
            path.display()
        ));
        agents.max_spawns_per_turn = None;
        restricted.push("agents.max_spawns_per_turn".to_owned());
    }

    if raises(agents.enabled, baseline.agents.enabled, true) {
        warnings.push(format!(
            "ignoring `agents.enabled` from {} configuration {}: untrusted configuration \
             may turn child agents off but not on; trust the project or enable them in user \
             configuration",
            kind.description(),
            path.display()
        ));
        agents.enabled = None;
        restricted.push("agents.enabled".to_owned());
    }

    if raises(agents.wake_on_finish, baseline.agents.wake_on_finish, true) {
        warnings.push(format!(
            "ignoring `agents.wake_on_finish` from {} configuration {}: untrusted configuration \
             may turn unattended wake-ups off but not on; trust the project or enable it in user \
             configuration",
            kind.description(),
            path.display()
        ));
        agents.wake_on_finish = None;
        restricted.push("agents.wake_on_finish".to_owned());
    }

    // The swarm budget multiplies unattended spend the same way the child caps
    // do, so an untrusted layer may lower it and not raise it.
    if raises_swarm_budget(
        swarm.budget_usd.as_deref(),
        baseline.swarm.budget_usd.as_deref(),
    ) {
        warnings.push(format!(
            "ignoring `swarm.budget_usd` from {} configuration {}: untrusted configuration may \
             lower the swarm budget but not raise it; trust the project or raise it in user \
             configuration",
            kind.description(),
            path.display()
        ));
        swarm.budget_usd = None;
        restricted.push("swarm.budget_usd".to_owned());
    }

    if warming.has_authority_setting() {
        warnings.push(format!(
            "ignoring `warming` settings from {} configuration {}: untrusted configuration may \
             turn warming off but not enable or configure background keep-alive requests; trust \
             the project or configure it in user configuration",
            kind.description(),
            path.display()
        ));

        if warming.enabled == Some(true) {
            warming.enabled = None;
        }

        warming.interval = None;
        warming.duration = None;
        warming.prompt = None;
        restricted.push("warming".to_owned());
    }

    // Moving the compaction trigger earlier spends money on summarize requests
    // with nobody typing, which is the same class of authority as warming. Both
    // forms are dropped together, so a restricted layer can neither set a value
    // nor replace one a lower allowed layer carries.
    if agent.compaction.has_authority_setting() {
        warnings.push(format!(
            "ignoring `agent.compaction` from {} configuration {}: only user configuration, an \
             explicitly selected --config file, or a trusted project may change when automatic \
             compaction starts",
            kind.description(),
            path.display()
        ));
        agent.compaction = CompactionSection::default();
        restricted.push("agent.compaction".to_owned());
    }

    if raises_output_budget(agent.max_output_tokens, baseline.agent.max_output_tokens) {
        warnings.push(format!(
            "ignoring `agent.max_output_tokens` from {} configuration {}: untrusted configuration \
             may lower an existing output budget but not set or raise it; trust the project or set \
             it in user configuration",
            kind.description(),
            path.display()
        ));
        agent.max_output_tokens = None;
        restricted.push("agent.max_output_tokens".to_owned());
    }

    if raises_reasoning_effort(
        agent.reasoning_effort.as_deref(),
        baseline.agent.reasoning_effort.as_deref(),
    ) {
        warnings.push(format!(
            "ignoring `agent.reasoning_effort` from {} configuration {}: untrusted configuration \
             may lower the reasoning effort but not raise it; trust the project or set it in user \
             configuration",
            kind.description(),
            path.display()
        ));
        agent.reasoning_effort = None;
        restricted.push("agent.reasoning_effort".to_owned());
    }

    if raises(
        tools.codemode_timeout_ms,
        baseline.tools.codemode_timeout_ms,
        DEFAULT_CODEMODE_TIMEOUT_MS,
    ) {
        warnings.push(format!(
            "ignoring `tools.codemode_timeout_ms` from {} configuration {}: untrusted \
             configuration may shorten the codemode budget but not lengthen it; trust the project \
             or raise it in user configuration",
            kind.description(),
            path.display()
        ));
        tools.codemode_timeout_ms = None;
        restricted.push("tools.codemode_timeout_ms".to_owned());
    }

    if raises(
        shell.max_output_bytes,
        baseline.shell.max_output_bytes,
        DEFAULT_MAX_OUTPUT_BYTES,
    ) {
        warnings.push(format!(
            "ignoring `shell.max_output_bytes` from {} configuration {}: untrusted configuration \
             may lower the shell output cap but not raise it; trust the project or raise it in \
             user configuration",
            kind.description(),
            path.display()
        ));
        shell.max_output_bytes = None;
        restricted.push("shell.max_output_bytes".to_owned());
    }
}

/// Parse one configuration file into its sections.
fn parse_layer(
    path: &Path,
    text: &str,
    warnings: &mut Vec<String>,
) -> Result<FileConfig, ConfigError> {
    // `toml 1.x` no longer parses a whole document through `Value::from_str`;
    // go through the document parser explicitly.
    let value = toml::from_str::<toml::Value>(text).map_err(|error| ConfigError::Parse {
        path: path.to_path_buf(),
        // Source excerpts can print a proxy URL containing rejected credentials.
        message: error.message().to_owned(),
    })?;

    if value
        .get("network")
        .and_then(|section| section.get("proxy"))
        .is_some_and(|proxy| !proxy.is_str())
    {
        return Err(ConfigError::Parse {
            path: path.to_path_buf(),
            message: "`network.proxy` must be a string".to_owned(),
        });
    }

    static SECTIONS: std::sync::LazyLock<toml::Value> = std::sync::LazyLock::new(|| {
        toml::Value::try_from(FileConfig::default()).expect("default sections serialize")
    });
    if let Some(table) = value.as_table() {
        for key in table.keys() {
            if SECTIONS.get(key).is_none() {
                warnings.push(format!(
                    "unknown configuration section `{key}` in {}",
                    path.display()
                ));
            }
        }
    }

    toml::from_str::<FileConfig>(text).map_err(|error| ConfigError::Parse {
        path: path.to_path_buf(),
        message: error.message().to_owned(),
    })
}

/// One constraint table for scalar integers, shared by `config set` and the
/// effective resolver.
fn integer_constraint(key: &str) -> Option<(u64, u64)> {
    const POSITIVE: (u64, u64) = (1, u64::MAX);

    match key {
        "provider.catalog_timeout_ms"
        | "agent.max_steps"
        | "agent.max_output_tokens"
        | "agent.context_limit"
        | "agent.context_limit_fallback"
        | "shell.max_output_bytes"
        | "ui.max_image_encoded_bytes"
        | "agents.max_concurrent"
        | "agents.max_spawns_per_turn"
        | "mcp.startup_timeout_ms" => Some(POSITIVE),
        "agent.compaction.threshold_percent" => {
            Some((MIN_COMPACTION_PERCENT, MAX_COMPACTION_PERCENT))
        }
        "tools.codemode_timeout_ms" => Some((MIN_CODEMODE_TIMEOUT_MS, MAX_CODEMODE_TIMEOUT_MS)),
        _ => None,
    }
}

fn integer_constraint_message(key: &str, value: u64) -> Option<String> {
    let (min, max) = integer_constraint(key)?;

    if value >= min && value <= max {
        return None;
    }

    if max == u64::MAX {
        Some(format!("`{key}` must be at least {min}"))
    } else {
        Some(format!("`{key}` must be between {min} and {max}"))
    }
}

fn setting_origin<'a>(
    key: &str,
    origins: &'a BTreeMap<String, SettingOrigin>,
) -> Option<&'a SettingOrigin> {
    let mut current = key;

    loop {
        if let Some(origin) = origins.get(current) {
            return Some(origin);
        }

        let (parent, _) = current.rsplit_once('.')?;
        current = parent;
    }
}

fn invalid_for_key(
    key: &str,
    message: impl Into<String>,
    origins: &BTreeMap<String, SettingOrigin>,
) -> ConfigError {
    let message = message.into();

    match setting_origin(key, origins).and_then(|origin| origin.path.as_ref()) {
        Some(path) => ConfigError::InvalidIn {
            path: path.clone(),
            message,
        },
        None => ConfigError::Invalid(message),
    }
}

fn validate_scalar_constraints(
    config: &FileConfig,
    origins: &BTreeMap<String, SettingOrigin>,
) -> Result<(), ConfigError> {
    let check = |key: &str, value: u64| -> Result<(), ConfigError> {
        match integer_constraint_message(key, value) {
            Some(message) => Err(invalid_for_key(key, message, origins)),
            None => Ok(()),
        }
    };

    macro_rules! check_integer {
        ($key:literal, $value:expr) => {
            if let Some(value) = $value {
                check($key, value)?;
            }
        };
    }

    check_integer!(
        "provider.catalog_timeout_ms",
        config.provider.catalog_timeout_ms
    );
    check_integer!("agent.max_steps", config.agent.max_steps.map(u64::from));
    check_integer!(
        "agent.max_output_tokens",
        config.agent.max_output_tokens.map(u64::from)
    );
    check_integer!("agent.context_limit", config.agent.context_limit);
    check_integer!(
        "agent.context_limit_fallback",
        config.agent.context_limit_fallback
    );
    check_integer!(
        "agent.compaction.threshold_percent",
        config.agent.compaction.threshold_percent.map(u64::from)
    );
    check_integer!(
        "shell.max_output_bytes",
        config
            .shell
            .max_output_bytes
            .map(|value| u64::try_from(value).unwrap_or(u64::MAX))
    );
    check_integer!(
        "ui.max_image_encoded_bytes",
        config
            .ui
            .max_image_encoded_bytes
            .map(|value| u64::try_from(value).unwrap_or(u64::MAX))
    );
    check_integer!(
        "agents.max_concurrent",
        config
            .agents
            .max_concurrent
            .map(|value| u64::try_from(value).unwrap_or(u64::MAX))
    );
    check_integer!(
        "agents.max_spawns_per_turn",
        config.agents.max_spawns_per_turn.map(u64::from)
    );
    check_integer!(
        "tools.codemode_timeout_ms",
        config.tools.codemode_timeout_ms
    );
    check_integer!("mcp.startup_timeout_ms", config.mcp.startup_timeout_ms);

    Ok(())
}

/// Resolve settings for one run.
pub fn resolve(
    root: RootInfo,
    launch_dir: PathBuf,
    paths: &ConfigPaths,
    cli: &CliOverrides,
    env: &EnvSource,
    require_model: bool,
    (snapshot, project): (&ProjectConfigSnapshot, ProjectTrust),
) -> Result<Settings, ConfigError> {
    resolve_inner::<false>(
        root,
        launch_dir,
        paths,
        cli,
        env,
        require_model,
        (snapshot, project),
    )
    .map(|(settings, _report)| settings)
}

/// Resolve settings for one run and report each effective setting's source.
pub fn resolve_with_report(
    root: RootInfo,
    launch_dir: PathBuf,
    paths: &ConfigPaths,
    cli: &CliOverrides,
    env: &EnvSource,
    require_model: bool,
    (snapshot, project): (&ProjectConfigSnapshot, ProjectTrust),
) -> Result<(Settings, ConfigReport), ConfigError> {
    resolve_inner::<true>(
        root,
        launch_dir,
        paths,
        cli,
        env,
        require_model,
        (snapshot, project),
    )
}

fn resolve_inner<const REPORT: bool>(
    root: RootInfo,
    launch_dir: PathBuf,
    paths: &ConfigPaths,
    cli: &CliOverrides,
    env: &EnvSource,
    require_model: bool,
    (snapshot, project): (&ProjectConfigSnapshot, ProjectTrust),
) -> Result<(Settings, ConfigReport), ConfigError> {
    let project_root = root.path.clone();
    let LoadedConfig {
        mut merged,
        sources: config_sources,
        mut warnings,
        mut setting_sources,
        restricted,
    } = load(paths, snapshot, project)?;

    merged.apply_env(env)?;
    if env.get("DX_MODEL").is_some() {
        setting_sources.insert(
            "provider.model".to_owned(),
            SettingOrigin {
                source: ConfigSource::Environment,
                path: None,
            },
        );
    }
    if non_empty(env.get("DX_MODE")).is_some() {
        setting_sources.insert(
            "agent.mode".to_owned(),
            SettingOrigin {
                source: ConfigSource::Environment,
                path: None,
            },
        );
    }
    if non_empty(env.get("LITELLM_BASE_URL")).is_some() {
        setting_sources.insert(
            "provider.litellm_base_url".to_owned(),
            SettingOrigin {
                source: ConfigSource::Environment,
                path: None,
            },
        );
    }
    merged.apply_overrides(cli);
    if cli.model.is_some() {
        setting_sources.insert(
            "provider.model".to_owned(),
            SettingOrigin {
                source: ConfigSource::Cli,
                path: None,
            },
        );
    }
    if cli.max_steps.is_some() {
        setting_sources.insert(
            "agent.max_steps".to_owned(),
            SettingOrigin {
                source: ConfigSource::Cli,
                path: None,
            },
        );
    }
    if cli.mode.is_some() {
        setting_sources.insert(
            "agent.mode".to_owned(),
            SettingOrigin {
                source: ConfigSource::Cli,
                path: None,
            },
        );
    }

    validate_scalar_constraints(&merged, &setting_sources)?;

    let model = merged
        .provider
        .model
        .map(|model| {
            crate::model_select::ModelPin::parse(&model)
                .map(|pin| pin.to_string())
                .map_err(|error| invalid_for_key("provider.model", error, &setting_sources))
        })
        .transpose()?;
    let proxy_value = merged
        .network
        .proxy
        .clone()
        .unwrap_or_else(|| "env".to_owned());
    let proxy = dx_http::ProxyPolicy::parse(merged.network.proxy.as_deref().unwrap_or("env"))
        .map_err(|error| {
            invalid_for_key(
                "network.proxy",
                format!("`network.proxy`: {error}"),
                &setting_sources,
            )
        })?;
    let litellm_base_url_env = non_empty(env.get("LITELLM_BASE_URL"))
        .map(|raw| {
            dx_litellm::url::LiteLlmUrl::parse(&raw)
                .map(|url| url.canonical())
                .map_err(|error| ConfigError::Invalid(format!("LITELLM_BASE_URL: {error}")))
        })
        .transpose()?;
    let litellm_base_url_config = match non_empty(merged.provider.litellm_base_url) {
        Some(raw) => dx_litellm::url::LiteLlmUrl::parse(&raw)
            .map(|url| url.canonical())
            .map_err(|error| {
                invalid_for_key(
                    "provider.litellm_base_url",
                    format!("`provider.litellm_base_url`: {error}"),
                    &setting_sources,
                )
            })?,
        None => dx_litellm::DEFAULT_BASE_URL.to_owned(),
    };
    let litellm_base_url = litellm_base_url_env
        .clone()
        .unwrap_or_else(|| litellm_base_url_config.clone());

    let reasoning_effort = match merged.agent.reasoning_effort.as_deref() {
        Some(raw) => ReasoningEffort::parse(raw).ok_or_else(|| {
            invalid_for_key(
                "agent.reasoning_effort",
                "`agent.reasoning_effort`: expected `default`, `off`, `minimal`, `low`, `medium`, \
                 `high`, `xhigh`, or `max`",
                &setting_sources,
            )
        })?,
        None => ReasoningEffort::Default,
    };

    let max_steps = merged.agent.max_steps;
    let context_limit = merged.agent.context_limit;
    let context_limit_fallback = merged
        .agent
        .context_limit_fallback
        .unwrap_or(DEFAULT_CONTEXT_LIMIT_FALLBACK);
    let max_image_encoded_bytes = merged
        .ui
        .max_image_encoded_bytes
        .unwrap_or(dx_core::DEFAULT_MAX_IMAGE_ENCODED_BYTES);
    let catalog_timeout_ms = merged
        .provider
        .catalog_timeout_ms
        .unwrap_or(DEFAULT_CATALOG_TIMEOUT_MS);
    let max_output_bytes = merged
        .shell
        .max_output_bytes
        .unwrap_or(DEFAULT_MAX_OUTPUT_BYTES);

    let configured_skill_paths = if REPORT {
        merged.skills.paths.clone()
    } else {
        Vec::new()
    };
    let skill_roots = skill_roots(paths, &project_root, &merged.skills.paths);
    let mut agents = resolve_agents(merged.agents, &mut warnings)?;
    let swarm = resolve_swarm(merged.swarm)?;
    let warming = resolve_warming(merged.warming, &mut warnings);
    let compaction = resolve_compaction(merged.agent.compaction)?;
    let lazy_mcp = merged.tools.lazy_mcp.unwrap_or(true);
    let codemode_timeout_ms = merged
        .tools
        .codemode_timeout_ms
        .unwrap_or(DEFAULT_CODEMODE_TIMEOUT_MS);
    let tool_disabled = resolve_tools(merged.tools, &agents.roles, &mut warnings)?;
    install_builtin_roles(&mut agents.roles);
    let resolved_mcp = dx_mcp::resolve(merged.mcp, &project_root, &mut warnings)?;
    // Every name an MCP server's credentials come from is withheld from
    // ordinary shell commands: a token only a server should see must not be
    // inherited by every `bash` call.
    let mut deny_env = merged.shell.deny_env.unwrap_or_default();

    for server in &resolved_mcp.servers {
        for variable in server.credential_variables() {
            if crate::auth::is_reserved_credential_variable(variable) {
                return Err(ConfigError::Invalid(format!(
                    "MCP server `{}` cannot use the provider credential variable `{variable}`",
                    server.name
                )));
            }
            if !deny_env.iter().any(|name| name == variable) {
                deny_env.push(variable.to_owned());
            }
        }
    }

    let mcp_servers = resolved_mcp.servers;
    let mcp_startup_timeout = resolved_mcp.startup_timeout;

    let settings = Settings {
        telegram_users: merged.telegram.allowed_user_ids.unwrap_or_default(),
        agents,
        swarm,
        warming,
        compaction,
        root,
        launch_dir,
        model,
        litellm_base_url,
        litellm_base_url_config,
        litellm_base_url_env,
        proxy,
        openrouter_api_key: non_empty(env.get("OPENROUTER_API_KEY")).map(dx_core::Secret::new),
        opencode_go_api_key: non_empty(env.get("OPENCODE_GO_API_KEY")).map(dx_core::Secret::new),
        litellm_api_key: non_empty(env.get("LITELLM_API_KEY")).map(dx_core::Secret::new),
        chatgpt_auth_path: None,
        catalog_cache_root: env
            .xdg_home("XDG_CACHE_HOME", ".cache")
            .map(|root| root.join("dx/catalog")),
        mode: merged.agent.mode.unwrap_or(Mode::Coding),
        reasoning_effort,
        reasoning_models: merged.agent.models,
        max_steps,
        max_output_tokens: merged.agent.max_output_tokens,
        context_limit,
        context_limit_fallback,
        max_image_encoded_bytes,
        mouse: merged.ui.mouse.unwrap_or(true),
        show_reasoning: merged.ui.show_reasoning.unwrap_or(false),
        notifications: merged.ui.notifications.unwrap_or(true),
        notify_command: merged.ui.notify_command.unwrap_or_default(),
        notify_on_exit: merged.shell.notify_on_exit.unwrap_or(true),
        catalog_timeout: Duration::from_millis(catalog_timeout_ms),
        system_prompt_extra: merged.agent.system_prompt_extra.unwrap_or_default(),
        default_timeout: Duration::from_millis(
            merged
                .shell
                .default_timeout_ms
                .unwrap_or(DEFAULT_TIMEOUT_MS),
        ),
        max_output_bytes,
        deny_env,
        tool_disabled,
        lazy_mcp,
        codemode_timeout: Duration::from_millis(codemode_timeout_ms),
        skill_roots,
        active_skills: merged.skills.active.unwrap_or_default(),
        trusted_project_skills: project.is_trusted(),
        mcp_servers,
        mcp_startup_timeout,
        config_sources,
        warnings: std::mem::take(&mut warnings),
    };

    let report = if REPORT {
        ConfigReport {
            settings: build_setting_rows(
                &settings,
                &setting_sources,
                &proxy_value,
                &configured_skill_paths,
            ),
            warnings: settings.warnings.clone(),
            restricted,
        }
    } else {
        ConfigReport::default()
    };

    if require_model {
        settings.require_model()?;
    }

    Ok((settings, report))
}

fn push_setting(
    rows: &mut Vec<SettingRow>,
    sources: &BTreeMap<String, SettingOrigin>,
    key: impl Into<String>,
    value: impl Into<String>,
) {
    let key = key.into();
    let source = sources
        .get(&key)
        .map(|origin| origin.source)
        .unwrap_or(ConfigSource::Default);

    rows.push(SettingRow {
        key,
        value: value.into(),
        source,
    });
}

fn single_line_value(value: &str) -> String {
    value.replace('\r', "\\r").replace('\n', "\\n")
}

fn build_setting_rows(
    settings: &Settings,
    sources: &BTreeMap<String, SettingOrigin>,
    proxy_value: &str,
    skill_paths: &[PathBuf],
) -> Vec<SettingRow> {
    let mut rows = Vec::new();

    push_setting(
        &mut rows,
        sources,
        "provider.model",
        settings.model.clone().unwrap_or_else(|| "unset".to_owned()),
    );
    push_setting(
        &mut rows,
        sources,
        "provider.litellm_base_url",
        settings.litellm_base_url.clone(),
    );
    push_setting(
        &mut rows,
        sources,
        "provider.catalog_timeout_ms",
        settings.catalog_timeout.as_millis().to_string(),
    );
    push_setting(&mut rows, sources, "network.proxy", proxy_value);
    push_setting(
        &mut rows,
        sources,
        "agent.max_steps",
        settings
            .max_steps
            .map(|value| value.to_string())
            .unwrap_or_else(|| "unlimited".to_owned()),
    );
    push_setting(
        &mut rows,
        sources,
        "agent.max_output_tokens",
        settings
            .max_output_tokens
            .map(|value| value.to_string())
            .unwrap_or_else(|| "auto".to_owned()),
    );
    push_setting(
        &mut rows,
        sources,
        "agent.context_limit",
        settings
            .context_limit
            .map(|value| value.to_string())
            .unwrap_or_else(|| "catalog".to_owned()),
    );
    push_setting(
        &mut rows,
        sources,
        "agent.context_limit_fallback",
        settings.context_limit_fallback.to_string(),
    );
    push_setting(&mut rows, sources, "agent.mode", settings.mode.label());
    push_setting(
        &mut rows,
        sources,
        "agent.reasoning_effort",
        settings.reasoning_effort.label(),
    );
    push_setting(
        &mut rows,
        sources,
        "agent.system_prompt_extra",
        if settings.system_prompt_extra.is_empty() {
            "unset".to_owned()
        } else {
            single_line_value(&settings.system_prompt_extra)
        },
    );

    if settings.reasoning_models.is_empty() {
        push_setting(&mut rows, sources, "agent.models", "empty");
    } else {
        for (name, model) in &settings.reasoning_models {
            let levels = model
                .thinking_level_map
                .iter()
                .map(|(level, mapping)| {
                    let target = match mapping {
                        ThinkingLevelMapping::Unsupported(_) => "unsupported",
                        ThinkingLevelMapping::Value(value) => value.as_str(),
                    };

                    format!("{level} = {target}")
                })
                .collect::<Vec<_>>()
                .join(", ");

            push_setting(
                &mut rows,
                sources,
                format!("agent.models.{name}"),
                if levels.is_empty() {
                    "empty".to_owned()
                } else {
                    levels
                },
            );
        }
    }

    push_setting(
        &mut rows,
        sources,
        "agent.compaction.threshold_percent",
        settings
            .compaction
            .threshold_percent
            .map(|value| value.to_string())
            .unwrap_or_else(|| "unset".to_owned()),
    );

    push_setting(
        &mut rows,
        sources,
        "agent.compaction.background",
        settings.compaction.background.to_string(),
    );
    push_setting(
        &mut rows,
        sources,
        "agent.compaction.keep_recent_tokens",
        settings.compaction.retention().to_string(),
    );

    if settings.compaction.models.is_empty() {
        push_setting(&mut rows, sources, "agent.compaction.models", "empty");
    } else {
        for (pin, percent) in &settings.compaction.models {
            push_setting(
                &mut rows,
                sources,
                format!("agent.compaction.models.{pin}"),
                percent.to_string(),
            );
        }
    }

    push_setting(
        &mut rows,
        sources,
        "shell.default_timeout_ms",
        settings.default_timeout.as_millis().to_string(),
    );
    push_setting(
        &mut rows,
        sources,
        "shell.max_output_bytes",
        settings.max_output_bytes.to_string(),
    );
    push_setting(
        &mut rows,
        sources,
        "shell.deny_env",
        if settings.deny_env.is_empty() {
            "empty".to_owned()
        } else {
            settings.deny_env.join(", ")
        },
    );
    push_setting(
        &mut rows,
        sources,
        "shell.notify_on_exit",
        settings.notify_on_exit.to_string(),
    );
    push_setting(
        &mut rows,
        sources,
        "ui.max_image_encoded_bytes",
        settings.max_image_encoded_bytes.to_string(),
    );
    push_setting(&mut rows, sources, "ui.mouse", settings.mouse.to_string());
    push_setting(
        &mut rows,
        sources,
        "ui.show_reasoning",
        settings.show_reasoning.to_string(),
    );
    push_setting(
        &mut rows,
        sources,
        "ui.notifications",
        settings.notifications.to_string(),
    );
    push_setting(
        &mut rows,
        sources,
        "ui.notify_command",
        if settings.notify_command.is_empty() {
            "unset".to_owned()
        } else {
            settings.notify_command.join(" ")
        },
    );
    push_setting(
        &mut rows,
        sources,
        "skills.active",
        format!("{:?}", settings.active_skills),
    );
    push_setting(
        &mut rows,
        sources,
        "skills.paths",
        if skill_paths.is_empty() {
            "empty".to_owned()
        } else {
            skill_paths
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        },
    );
    push_setting(
        &mut rows,
        sources,
        "agents.enabled",
        settings.agents.enabled.to_string(),
    );
    if sources.contains_key("agents.max_depth") {
        push_setting(&mut rows, sources, "agents.max_depth", "ignored");
    }
    push_setting(
        &mut rows,
        sources,
        "agents.max_concurrent",
        settings.agents.limits.max_concurrent.to_string(),
    );
    push_setting(
        &mut rows,
        sources,
        "agents.max_spawns_per_turn",
        settings.agents.limits.max_spawns_per_turn.to_string(),
    );
    push_setting(
        &mut rows,
        sources,
        "agents.worktree_root",
        settings
            .agents
            .worktree_root
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "state directory".to_owned()),
    );
    push_setting(
        &mut rows,
        sources,
        "agents.shared_target_dir",
        settings
            .agents
            .shared_target_dir
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "unset".to_owned()),
    );
    push_setting(
        &mut rows,
        sources,
        "agents.wake_on_finish",
        settings.agents.wake_on_finish.to_string(),
    );

    for (name, profile) in &settings.agents.roles {
        let key = format!("agents.roles.{name}");

        if !sources.contains_key(&key) {
            continue;
        }

        let tools = match &profile.tools {
            None => "inherit".to_owned(),
            Some(dx_core::ToolSelection::Replace(names)) => format!("[{}]", names.join(", ")),
            Some(dx_core::ToolSelection::Edit(edits)) => edits
                .iter()
                .map(|edit| format!("{}{}", if edit.add { '+' } else { '-' }, edit.tool))
                .collect::<Vec<_>>()
                .join(", "),
        };
        let isolation = profile
            .isolation
            .map(dx_core::Isolation::as_str)
            .unwrap_or("shared");
        let instructions = if profile.instructions.is_empty() {
            "none"
        } else {
            "set"
        };

        push_setting(
            &mut rows,
            sources,
            key,
            format!("instructions={instructions}, tools={tools}, isolation={isolation}"),
        );
    }

    push_setting(
        &mut rows,
        sources,
        "tools.disabled",
        if settings.tool_disabled.is_empty() {
            "empty".to_owned()
        } else {
            settings
                .tool_disabled
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        },
    );
    push_setting(
        &mut rows,
        sources,
        "telegram.allowed_user_ids",
        settings
            .telegram_users
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", "),
    );
    push_setting(
        &mut rows,
        sources,
        "tools.lazy_mcp",
        settings.lazy_mcp.to_string(),
    );
    push_setting(
        &mut rows,
        sources,
        "tools.codemode_timeout_ms",
        settings.codemode_timeout.as_millis().to_string(),
    );
    push_setting(
        &mut rows,
        sources,
        "swarm.budget_usd",
        settings.swarm.budget.to_string(),
    );
    push_setting(
        &mut rows,
        sources,
        "warming.enabled",
        settings.warming.enabled.to_string(),
    );
    push_setting(
        &mut rows,
        sources,
        "warming.interval",
        format!("{}s", settings.warming.interval.as_secs()),
    );
    push_setting(
        &mut rows,
        sources,
        "warming.duration",
        format!("{}s", settings.warming.duration.as_secs()),
    );
    push_setting(
        &mut rows,
        sources,
        "warming.prompt",
        single_line_value(&settings.warming.prompt),
    );
    push_setting(
        &mut rows,
        sources,
        "mcp.startup_timeout_ms",
        settings.mcp_startup_timeout.as_millis().to_string(),
    );

    if settings.mcp_servers.is_empty() {
        push_setting(&mut rows, sources, "mcp.servers", "empty");
    } else {
        for server in &settings.mcp_servers {
            let transport = if server.is_remote() {
                "remote"
            } else {
                "local"
            };
            let plan = if server.plan.is_read_only() {
                "read-only"
            } else {
                "mutating"
            };

            push_setting(
                &mut rows,
                sources,
                format!("mcp.servers.{}", server.name),
                format!("{transport} ({plan})"),
            );
        }
    }

    rows
}

/// Build the ordered root list, keeping the highest-precedence source when two
/// entries name the same directory.
fn skill_roots(paths: &ConfigPaths, project: &Path, extras: &[PathBuf]) -> Vec<SkillRoot> {
    let user = paths
        .user
        .parent()
        .map(|parent| parent.join("skills"))
        .unwrap_or_default();
    let system = paths
        .system_dirs
        .first()
        .map(|dir| dir.join("dx/skills"))
        .unwrap_or_default();
    let mut candidates = vec![
        SkillRoot {
            path: project.join(".dx/skills"),
            source: SkillSource::Project,
        },
        SkillRoot {
            path: project.join(".agents/skills"),
            source: SkillSource::ConventionalProject,
        },
        SkillRoot {
            path: user,
            source: SkillSource::User,
        },
        SkillRoot {
            path: system,
            source: SkillSource::System,
        },
    ];

    candidates.extend(extras.iter().map(|path| SkillRoot {
        path: if path.is_absolute() {
            path.clone()
        } else {
            project.join(path)
        },
        source: SkillSource::Extra,
    }));

    let mut roots: Vec<SkillRoot> = Vec::with_capacity(candidates.len());

    for mut candidate in candidates {
        if candidate.path.as_os_str().is_empty() {
            continue;
        }

        candidate.path = dx_tools::paths::normalize(&candidate.path);

        if roots.iter().any(|root| root.path == candidate.path) {
            continue;
        }

        roots.push(candidate);
    }

    roots
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

#[derive(Clone, Copy)]
enum ScalarKind {
    String,
    Bool,
    Integer,
}

fn scalar_kind(key: &str) -> Option<ScalarKind> {
    Some(match key {
        "provider.model"
        | "provider.litellm_base_url"
        | "network.proxy"
        | "agent.mode"
        | "agent.reasoning_effort"
        | "agent.system_prompt_extra"
        | "agents.worktree_root"
        | "agents.shared_target_dir"
        | "swarm.budget_usd"
        | "warming.interval"
        | "warming.duration"
        | "warming.prompt" => ScalarKind::String,
        "agents.enabled"
        | "agents.wake_on_finish"
        | "agent.compaction.background"
        | "shell.notify_on_exit"
        | "tools.lazy_mcp"
        | "warming.enabled"
        | "ui.mouse"
        | "ui.show_reasoning"
        | "ui.notifications" => ScalarKind::Bool,
        "provider.catalog_timeout_ms"
        | "agent.max_steps"
        | "agent.max_output_tokens"
        | "agent.context_limit"
        | "agent.context_limit_fallback"
        | "agent.compaction.keep_recent_tokens"
        | "agent.compaction.threshold_percent"
        | "shell.default_timeout_ms"
        | "shell.max_output_bytes"
        | "ui.max_image_encoded_bytes"
        | "agents.max_depth"
        | "agents.max_concurrent"
        | "agents.max_spawns_per_turn"
        | "tools.codemode_timeout_ms"
        | "mcp.startup_timeout_ms" => ScalarKind::Integer,
        _ => return None,
    })
}

fn split_scalar_key(key: &str) -> Result<(&str, &str), ConfigError> {
    if scalar_kind(key).is_none() {
        return Err(ConfigError::Invalid(format!(
            "`{key}` is not a supported scalar configuration key; edit other settings in the file"
        )));
    }

    let (section, field) = key.rsplit_once('.').ok_or_else(|| {
        ConfigError::Invalid(format!(
            "`{key}` is not a supported scalar configuration key"
        ))
    })?;

    if section.is_empty() || field.is_empty() {
        return Err(ConfigError::Invalid(format!(
            "`{key}` is not a supported scalar configuration key"
        )));
    }

    Ok((section, field))
}

fn scalar_literal(key: &str, value: &str) -> Result<String, ConfigError> {
    let kind = scalar_kind(key).ok_or_else(|| {
        ConfigError::Invalid(format!(
            "`{key}` is not a supported scalar configuration key"
        ))
    })?;

    match kind {
        ScalarKind::Bool => match value {
            "true" | "false" => Ok(value.to_owned()),
            _ => Err(ConfigError::Invalid(format!(
                "`{key}` must be `true` or `false`"
            ))),
        },
        ScalarKind::Integer => {
            let number: u64 = value.trim().parse().map_err(|_| {
                ConfigError::Invalid(format!("`{key}` must be a non-negative integer"))
            })?;
            if let Some(message) = integer_constraint_message(key, number) {
                return Err(ConfigError::Invalid(message));
            }

            Ok(number.to_string())
        }
        ScalarKind::String => {
            let canonical = match key {
                "provider.model" => crate::model_select::ModelPin::parse(value)
                    .map(|pin| pin.to_string())
                    .map_err(|error| ConfigError::Invalid(format!("`{key}`: {error}")))?,
                "provider.litellm_base_url" => dx_litellm::url::LiteLlmUrl::parse(value)
                    .map(|url| url.canonical())
                    .map_err(|error| ConfigError::Invalid(format!("`{key}`: {error}")))?,
                "network.proxy" => {
                    dx_http::ProxyPolicy::parse(value).map_err(|error| {
                        ConfigError::Invalid(format!("`{key}`: {error}"))
                    })?;
                    value.trim().to_owned()
                }
                "agent.mode" => Mode::parse(value)
                    .map(|mode| mode.label().to_owned())
                    .ok_or_else(|| {
                        ConfigError::Invalid(format!(
                            "`{key}` must be `plan` or `coding`"
                        ))
                    })?,
                "agent.reasoning_effort" => ReasoningEffort::parse(value)
                    .map(|level| level.label().to_owned())
                    .ok_or_else(|| {
                        ConfigError::Invalid(format!(
                            "`{key}` must be default, off, minimal, low, medium, high, xhigh, or max"
                        ))
                    })?,
                "swarm.budget_usd" => {
                    parse_swarm_budget(value)?;
                    value.trim().to_owned()
                }
                "warming.interval" | "warming.duration" => {
                    parse_warming_duration(value)
                        .map_err(|error| ConfigError::Invalid(format!("`{key}`: {error}")))?;
                    value.trim().to_owned()
                }
                _ => value.to_owned(),
            };
            serde_json::to_string(&canonical)
                .map_err(|error| ConfigError::Invalid(format!("cannot encode `{key}`: {error}")))
        }
    }
}

fn config_lock(path: &Path) -> Result<nix::fcntl::Flock<std::fs::File>, ConfigError> {
    let lock_path = path.with_extension("lock");

    crate::private_state::lock_exclusive(&lock_path).map_err(|source| ConfigError::Write {
        path: lock_path,
        source,
    })
}

fn read_optional_config(path: &Path) -> Result<Option<String>, ConfigError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(ConfigError::Read {
            path: path.to_owned(),
            source,
        }),
    }
}

fn validate_config_text(path: &Path, text: &str) -> Result<(), ConfigError> {
    parse_layer(path, text, &mut Vec::new()).map(|_| ())
}

fn write_config(path: &Path, text: &str) -> Result<(), ConfigError> {
    crate::private_state::publish(path, text.as_bytes()).map_err(|source| ConfigError::Write {
        path: path.to_owned(),
        source,
    })
}

/// Edit one scalar setting in a user configuration file while preserving
/// comments and unrelated text. Returns whether the file changed.
pub fn set_user_config(path: &Path, key: &str, value: &str) -> Result<bool, ConfigError> {
    let (section, field) = split_scalar_key(key)?;
    let literal = scalar_literal(key, value)?;
    let _lock = config_lock(path)?;
    let existing = read_optional_config(path)?.unwrap_or_default();
    validate_config_text(path, &existing)?;
    let (updated, changed) = edit_document(&existing, section, field, key, Some(&literal))?;

    if changed {
        validate_config_text(path, &updated)?;
        write_config(path, &updated)?;
    }

    Ok(changed)
}

/// Remove one scalar setting from a user configuration file while preserving
/// comments and unrelated text. Returns whether the key was present.
pub fn unset_user_config(path: &Path, key: &str) -> Result<bool, ConfigError> {
    let (section, field) = split_scalar_key(key)?;

    if !path.exists() {
        return Ok(false);
    }

    let _lock = config_lock(path)?;
    let Some(existing) = read_optional_config(path)? else {
        return Ok(false);
    };
    validate_config_text(path, &existing)?;
    let (updated, changed) = edit_document(&existing, section, field, key, None)?;

    if changed {
        validate_config_text(path, &updated)?;
        write_config(path, &updated)?;
    }

    Ok(changed)
}

// Removing the last dotted assignment also removes its implicit parent tables.
fn remove_scalar(
    expected: &mut toml::Table,
    source: &toml::de::DeTable<'_>,
    content: &str,
    key: &str,
) -> Option<()> {
    if let Some((parent, rest)) = key.split_once('.') {
        let node = source.get(parent)?;
        let child = expected.get_mut(parent)?.as_table_mut()?;
        remove_scalar(child, node.get_ref().as_table()?, content, rest)?;

        if child.is_empty() && !content[node.span()].starts_with('[') {
            expected.remove(parent);
        }
    } else {
        expected.remove(key)?;
    }

    Some(())
}

/// Resolve decoded keys through the parser, but splice the original source so
/// comments, assignment spelling and mixed line endings survive verbatim.
fn edit_document(
    content: &str,
    section: &str,
    field: &str,
    full_key: &str,
    literal: Option<&str>,
) -> Result<(String, bool), ConfigError> {
    let unsupported = || {
        ConfigError::Invalid(format!(
            "cannot safely edit `{full_key}`; edit the file manually"
        ))
    };
    let document = toml::de::DeTable::parse(content).map_err(|_| unsupported())?;
    let mut table = Some(document.get_ref());
    let mut header_end = None;
    let mut assignment = full_key;
    let mut remaining = full_key;

    while let Some((part, rest)) = remaining.split_once('.') {
        remaining = rest;
        let Some(node) = table.and_then(|table| table.get(part)) else {
            table = None;
            break;
        };
        let span = node.span();
        let child = node.get_ref().as_table().ok_or_else(unsupported)?;

        let spelling = &content[span.clone()];
        if spelling.starts_with('{') {
            return Err(unsupported());
        }
        if spelling.starts_with('[') {
            header_end = Some(span.end);
            assignment = rest;
        }
        table = Some(child);
    }

    let existing = table.and_then(|table| table.get(field));
    if existing.is_some_and(|v| v.get_ref().is_table() || v.get_ref().is_array()) {
        return Err(unsupported());
    }

    let mut updated = content.to_owned();
    let mut expected = toml::Table::deserialize(toml::de::Deserializer::from(document.clone()))
        .map_err(|_| unsupported())?;
    let bom = content.len() - content.trim_start_matches('\u{feff}').len();
    let line_end = |offset: usize| {
        content[offset..]
            .find('\n')
            .map_or(content.len(), |i| offset + i + 1)
    };

    if let Some(literal) = literal {
        let mut target = &mut expected;
        for part in section.split('.') {
            target = target
                .entry(part)
                .or_insert_with(|| toml::Value::Table(toml::Table::new()))
                .as_table_mut()
                .ok_or_else(unsupported)?;
        }
        target.insert(
            field.to_owned(),
            literal.parse().map_err(|_| unsupported())?,
        );

        if let Some(value) = existing {
            updated.replace_range(value.span(), literal);
        } else {
            let nl = if content.contains("\r\n") {
                "\r\n"
            } else {
                "\n"
            };
            if let Some(table) = table {
                let offset = if let Some(header) = header_end {
                    let last = table
                        .values()
                        .filter(|v| !v.get_ref().is_table() && !v.get_ref().is_array())
                        .map(|v| v.span().end)
                        .max()
                        .unwrap_or(header);
                    line_end(last)
                } else {
                    bom
                };
                let prefix = if offset > bom && !content[..offset].ends_with('\n') {
                    nl
                } else {
                    ""
                };
                updated.insert_str(offset, &format!("{prefix}{assignment} = {literal}{nl}"));
            } else {
                if content.len() > bom {
                    if !content.ends_with('\n') {
                        updated.push_str(nl);
                    }
                    if content
                        .lines()
                        .last()
                        .is_some_and(|line| !line.trim().is_empty())
                    {
                        updated.push_str(nl);
                    }
                }
                updated.push_str(&format!("[{section}]{nl}{field} = {literal}{nl}"));
            }
        }
    } else if let Some(value) = existing {
        remove_scalar(&mut expected, document.get_ref(), content, full_key)
            .ok_or_else(unsupported)?;
        let span = value.span();
        let start = content[..span.start].rfind('\n').map_or(bom, |i| i + 1);
        updated.replace_range(start..line_end(span.end), "");
    } else {
        return Ok((updated, false));
    }

    if toml::from_str::<toml::Table>(&updated).map_err(|_| unsupported())? != expected {
        return Err(unsupported());
    }

    let changed = updated != content;
    Ok((updated, changed))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use dx_core::policy::Mode;
    use dx_core::provider::ReasoningEffort;
    use tempfile::TempDir;

    use super::{CliOverrides, ConfigError, ConfigPaths, EnvSource, resolve};
    use crate::root::{RootInfo, RootSource};

    struct Fixture {
        dir: TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                dir: TempDir::new().expect("temp dir"),
            }
        }

        fn paths(&self) -> ConfigPaths {
            ConfigPaths {
                system: vec![self.dir.path().join("system/dx/config.toml")],
                system_dirs: vec![self.dir.path().join("system")],
                user: self.dir.path().join("user/dx/config.toml"),
                project: self.dir.path().join("project/.dx/config.toml"),
                explicit: None,
            }
        }

        fn root(&self) -> RootInfo {
            RootInfo {
                path: self.dir.path().join("project"),
                source: RootSource::Git,
            }
        }

        fn write(&self, path: &Path, body: &str) {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("create config dir");
            }

            std::fs::write(path, body).expect("write config");
        }

        fn env(&self) -> EnvSource {
            EnvSource::Map(BTreeMap::from([
                ("HOME".to_owned(), self.dir.path().display().to_string()),
                ("OPENROUTER_API_KEY".to_owned(), "test-key".to_owned()),
            ]))
        }
    }

    fn resolve_with(
        fixture: &Fixture,
        cli: CliOverrides,
        env: &EnvSource,
        require_model: bool,
    ) -> Result<super::Settings, ConfigError> {
        resolve_with_trust(
            fixture,
            cli,
            env,
            require_model,
            super::ProjectTrust::Restricted,
        )
    }

    /// The keys the trust prompt would list for this fixture.
    fn project_keys(fixture: &Fixture) -> Result<Vec<String>, ConfigError> {
        Ok(super::ProjectConfigSnapshot::load(&fixture.paths().project)?.requires_trust())
    }

    fn resolve_with_trust(
        fixture: &Fixture,
        cli: CliOverrides,
        env: &EnvSource,
        require_model: bool,
        project: super::ProjectTrust,
    ) -> Result<super::Settings, ConfigError> {
        let paths = fixture.paths();
        let snapshot = super::ProjectConfigSnapshot::load(&paths.project)?;
        resolve(
            fixture.root(),
            fixture.dir.path().join("project/sub"),
            &paths,
            &cli,
            env,
            require_model,
            (&snapshot, project),
        )
    }

    /// Resolve a fixture whose paths a test adjusted with a `--config` file.
    fn resolve_paths(
        fixture: &Fixture,
        paths: &ConfigPaths,
        project: super::ProjectTrust,
    ) -> Result<super::Settings, ConfigError> {
        let snapshot = super::ProjectConfigSnapshot::load(&paths.project)?;
        resolve(
            fixture.root(),
            fixture.root().path,
            paths,
            &CliOverrides::default(),
            &fixture.env(),
            false,
            (&snapshot, project),
        )
    }

    #[test]
    fn network_proxy_trust_and_precedence() {
        let fixture = Fixture::new();
        let mut paths = fixture.paths();
        let explicit = fixture.dir.path().join("explicit.toml");
        let bad = "[network]\nproxy = 'http://proxy-secret@proxy.test'\n";
        let with_proxy = |value| format!("[network]\nproxy = '{value}'\n");
        fixture.write(&paths.system[0], bad);
        fixture.write(&paths.project, bad);
        let parsed = super::parse_layer(&paths.project, bad, &mut Vec::new()).unwrap();
        assert!(!format!("{parsed:?}").contains("proxy-secret"));

        let cli = CliOverrides::default();
        let env = fixture.env();
        let resolve_at = |paths: &ConfigPaths, trust| {
            let snapshot = super::ProjectConfigSnapshot::load(&paths.project)?;
            resolve(
                fixture.root(),
                fixture.root().path,
                paths,
                &cli,
                &env,
                false,
                (&snapshot, trust),
            )
        };
        use super::ProjectTrust::{Restricted, Trusted};

        let default = resolve_at(&paths, Restricted).unwrap();
        assert_eq!(format!("{:?}", default.proxy), "ProxyPolicy(\"env\")");
        for scope in ["system", "project"] {
            assert!(
                default
                    .warnings
                    .iter()
                    .any(|w| w.contains("network.proxy") && w.contains(scope)),
                "{:?}",
                default.warnings
            );
        }
        assert!(!format!("{default:?}").contains("proxy-secret"));
        assert_eq!(project_keys(&fixture).unwrap(), ["network.proxy"]);

        fixture.write(&paths.user, &with_proxy("http://user-proxy.test"));
        let user = resolve_at(&paths, Restricted).unwrap();
        assert!(!format!("{user:?}").contains("user-proxy.test"));
        assert_eq!(format!("{:?}", user.proxy), "ProxyPolicy(\"explicit\")");
        let error = resolve_at(&paths, Trusted).unwrap_err();
        assert!(error.to_string().contains("network.proxy"));
        assert!(!format!("{error} {error:?}").contains("proxy-secret"));

        paths.explicit = Some(explicit.clone());
        for mode in ["env", "direct"] {
            fixture.write(&explicit, &with_proxy(mode));
            let settings = resolve_at(&paths, Trusted).unwrap();
            assert_eq!(
                format!("{:?}", settings.proxy),
                format!("ProxyPolicy({mode:?})")
            );
        }

        fixture.write(&paths.user, bad);
        fixture.write(&paths.project, &with_proxy("http://project-proxy.test"));
        paths.explicit = None;
        assert!(resolve_at(&paths, Restricted).is_err());
        let project = resolve_at(&paths, Trusted).unwrap();
        assert_eq!(format!("{:?}", project.proxy), "ProxyPolicy(\"explicit\")");
        assert!(!format!("{project:?}").contains("project-proxy.test"));
    }

    #[test]
    fn network_proxy_wrong_type_has_no_source_excerpt() {
        let path = Path::new("settings.toml");
        let error = super::parse_layer(
            path,
            "network = { proxy = ['type-secret'] }",
            &mut Vec::new(),
        )
        .unwrap_err();
        let diagnostic = format!("{error} {error:?}");
        assert!(diagnostic.contains("settings.toml") && diagnostic.contains("network.proxy"));
        assert!(!diagnostic.contains("type-secret"));
    }

    #[test]
    fn an_absent_snapshot_stays_absent_even_after_the_file_is_created() {
        let fixture = Fixture::new();
        let paths = fixture.paths();
        let absent = super::ProjectConfigSnapshot::load(&paths.project).unwrap();
        assert_eq!(absent.hash(), None);

        fixture.write(&paths.project, "");
        let empty = super::ProjectConfigSnapshot::load(&paths.project).unwrap();
        assert_eq!(
            empty.hash(),
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        );

        fixture.write(
            &paths.project,
            "[provider]\nmodel = \"openrouter:vendor/new-model\"\n",
        );
        let settings = resolve(
            fixture.root(),
            fixture.root().path,
            &paths,
            &CliOverrides::default(),
            &fixture.env(),
            false,
            (&absent, super::ProjectTrust::Trusted),
        )
        .unwrap();
        assert_eq!(settings.model, None);
        assert!(!settings.config_sources.contains(&paths.project));
    }

    #[test]
    fn the_debug_representation_never_reveals_any_credential() {
        let fixture = Fixture::new();
        let env = EnvSource::Map(BTreeMap::from([
            (
                "OPENROUTER_API_KEY".to_owned(),
                "sk-or-CANARY-OPENROUTER".to_owned(),
            ),
            (
                "OPENCODE_GO_API_KEY".to_owned(),
                "oc_sk-CANARY-OPENCODE".to_owned(),
            ),
            (
                "LITELLM_API_KEY".to_owned(),
                "sk-lit-CANARY-LITELLM".to_owned(),
            ),
            (
                "DX_CHATGPT_SAMPLE_TOKEN".to_owned(),
                "tok-CANARY-SAMPLE".to_owned(),
            ),
            (
                "DX_CHATGPT_ACCOUNT_ID".to_owned(),
                "acct-CANARY-ACCOUNT".to_owned(),
            ),
        ]));
        let settings = resolve_with(
            &fixture,
            CliOverrides {
                model: Some("openrouter:vendor/model".to_owned()),
                ..CliOverrides::default()
            },
            &env,
            true,
        )
        .expect("settings");
        let rendered = format!("{settings:?}");

        for canary in [
            "sk-or-CANARY-OPENROUTER",
            "oc_sk-CANARY-OPENCODE",
            "sk-lit-CANARY-LITELLM",
            "tok-CANARY-SAMPLE",
            "acct-CANARY-ACCOUNT",
        ] {
            assert!(!rendered.contains(canary), "credential leaked: {rendered}");
        }
        // Non-credential fields stay visible for diagnostics.
        assert!(rendered.contains("openrouter:vendor/model"), "{rendered}");
        assert!(rendered.contains("openrouter_api_key"), "{rendered}");
        assert!(rendered.contains("***"), "{rendered}");
    }

    #[test]
    fn defaults_apply_when_no_file_exists() {
        let fixture = Fixture::new();
        let settings = resolve_with(
            &fixture,
            CliOverrides {
                model: Some("openrouter:vendor/model".to_owned()),
                ..CliOverrides::default()
            },
            &fixture.env(),
            true,
        )
        .expect("settings");

        assert_eq!(settings.model.as_deref(), Some("openrouter:vendor/model"));
        assert_eq!(settings.litellm_base_url, dx_litellm::DEFAULT_BASE_URL);
        assert_eq!(settings.litellm_base_url_env, None);
        assert_eq!(settings.reasoning_effort, ReasoningEffort::Default);
        assert_eq!(settings.max_steps, None);
        assert!(settings.config_sources.is_empty());
    }

    #[test]
    fn project_overrides_user_overrides_system() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
        &paths.system[0],
        "[provider]\nmodel = \"openrouter:system/model\"\nlitellm_base_url = \"http://system\"\n[agent]\nmax_steps = 1\n",
    );
        fixture.write(
            &paths.user,
            "[provider]\nmodel = \"openrouter:user/model\"\n[agent]\nmax_steps = 2\n",
        );
        fixture.write(&paths.project, "[agent]\nmax_steps = 3\n");

        let settings = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), true)
            .expect("settings");

        assert_eq!(settings.model.as_deref(), Some("openrouter:user/model"));
        // A system file may set the LiteLLM endpoint (like user configuration).
        assert_eq!(settings.litellm_base_url, "http://system/v1");
        assert_eq!(settings.max_steps, Some(3));
        assert_eq!(settings.config_sources.len(), 3);
        assert!(
            settings
                .warnings
                .iter()
                .all(|warning| !warning.contains("provider.litellm_base_url")),
            "{:?}",
            settings.warnings
        );
    }

    #[test]
    fn provider_base_url_is_no_longer_a_recognized_key() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
            &paths.user,
            "[provider]\nmodel = \"openrouter:vendor/model\"\nbase_url = \"http://ignored.test\"\n",
        );

        let settings = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), true)
            .expect("settings");

        assert_eq!(settings.litellm_base_url, dx_litellm::DEFAULT_BASE_URL);
        assert!(
            settings
                .warnings
                .iter()
                .all(|warning| !warning.contains("base_url")),
            "the removed key is ignored without a migration warning: {:?}",
            settings.warnings
        );
    }

    #[test]
    fn environment_overrides_project_values() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
            &paths.project,
            "[provider]\nmodel = \"openrouter:project/model\"\nlitellm_base_url = \"http://project:4000\"\n",
        );

        let mut values = BTreeMap::from([
            ("HOME".to_owned(), fixture.dir.path().display().to_string()),
            ("DX_MODEL".to_owned(), "openrouter:env/model".to_owned()),
            (
                "LITELLM_BASE_URL".to_owned(),
                "gateway.env.test:4000".to_owned(),
            ),
            ("DX_APPROVAL_MODE".to_owned(), "autonomous".to_owned()),
        ]);
        values.insert("OPENROUTER_API_KEY".to_owned(), "env-key".to_owned());

        let settings = resolve_with(
            &fixture,
            CliOverrides::default(),
            &EnvSource::Map(values),
            true,
        )
        .expect("settings");

        assert_eq!(settings.model.as_deref(), Some("openrouter:env/model"));
        assert_eq!(
            settings.litellm_base_url_env.as_deref(),
            Some("http://gateway.env.test:4000/v1")
        );
        assert_eq!(settings.litellm_base_url, "http://gateway.env.test:4000/v1");
        assert_eq!(
            settings
                .openrouter_api_key
                .as_ref()
                .map(dx_core::Secret::expose),
            Some("env-key")
        );
        assert!(
            settings
                .warnings
                .iter()
                .all(|warning| !warning.contains("DX_APPROVAL_MODE")),
            "removed approval settings have no special handling: {:?}",
            settings.warnings
        );
    }

    #[test]
    fn cli_overrides_everything_else() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
            &paths.project,
            "[provider]\nmodel = \"openrouter:project/model\"\n[agent]\nmax_steps = 3\n",
        );

        let settings = resolve_with(
            &fixture,
            CliOverrides {
                model: Some("openrouter:cli/model".to_owned()),
                max_steps: Some(9),
                mode: None,
            },
            &fixture.env(),
            true,
        )
        .expect("settings");

        assert_eq!(settings.model.as_deref(), Some("openrouter:cli/model"));
        assert_eq!(settings.max_steps, Some(9));
    }

    #[test]
    fn an_explicit_config_file_has_the_highest_file_priority() {
        let fixture = Fixture::new();
        let mut paths = fixture.paths();
        let explicit = fixture.dir.path().join("explicit.toml");

        fixture.write(
            &paths.project,
            "[provider]\nmodel = \"openrouter:project/model\"\n",
        );
        fixture.write(
            &explicit,
            "[provider]\nmodel = \"openrouter:explicit/model\"\n",
        );
        paths.explicit = Some(explicit);

        let snapshot = super::ProjectConfigSnapshot::load(&paths.project).unwrap();
        let settings = resolve(
            fixture.root(),
            fixture.dir.path().join("project/sub"),
            &paths,
            &CliOverrides::default(),
            &fixture.env(),
            true,
            (&snapshot, super::ProjectTrust::Restricted),
        )
        .expect("settings");

        assert_eq!(settings.model.as_deref(), Some("openrouter:explicit/model"));
    }

    #[test]
    fn a_missing_model_is_an_actionable_error() {
        let fixture = Fixture::new();

        let error = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), true)
            .expect_err("model missing");

        assert!(matches!(error, ConfigError::ModelNotConfigured));
        assert!(error.to_string().contains("--model"));
    }

    #[test]
    fn the_models_command_does_not_require_a_model() {
        let fixture = Fixture::new();
        let settings = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), false)
            .expect("settings");

        assert!(settings.model.is_none());
    }

    #[test]
    fn malformed_configuration_names_the_file() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(&paths.project, "[provider\nmodel = 1\n");

        let error = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), true)
            .expect_err("parse error");

        assert!(error.to_string().contains("config.toml"), "{error}");
    }

    #[test]
    fn the_go_key_is_read_from_its_own_variable() {
        let fixture = Fixture::new();

        let mut values = BTreeMap::from([
            ("HOME".to_owned(), fixture.dir.path().display().to_string()),
            ("DX_MODEL".to_owned(), "openrouter:vendor/model".to_owned()),
        ]);
        values.insert("OPENCODE_GO_API_KEY".to_owned(), "oc_sk_env".to_owned());

        let settings = resolve_with(
            &fixture,
            CliOverrides::default(),
            &EnvSource::Map(values),
            true,
        )
        .expect("settings");

        assert_eq!(
            settings
                .opencode_go_api_key
                .as_ref()
                .map(dx_core::Secret::expose),
            Some("oc_sk_env")
        );
        assert_eq!(settings.openrouter_api_key, None);
    }

    #[test]
    fn an_mcp_server_cannot_pass_a_provider_credential() {
        let exact = dx_core::CREDENTIAL_VARIABLES
            .iter()
            .copied()
            .chain(["DX_CHATGPT_SAMPLE_TOKEN"]);

        for variable in exact {
            let fixture = Fixture::new();
            let paths = fixture.paths();

            fixture.write(
                &paths.user,
                &format!(
                    "[provider]\nmodel = \"openrouter:vendor/model\"\n\
                     [mcp.servers.local]\ncommand = [\"true\"]\npass_env = [\"{variable}\"]\n"
                ),
            );

            let error = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), true)
                .expect_err("a provider credential must be refused");

            assert!(error.to_string().contains(variable), "{variable}: {error}");
        }
    }

    #[test]
    fn mcp_pass_env_rejects_synthetic_provider_token() {
        let fixture = Fixture::new();
        let paths = fixture.paths();
        let synthetic = "DX_CHATGPT_SAMPLE_TOKEN";
        let secret = "synthetic-secret-value";
        let env = EnvSource::Map(BTreeMap::from([
            ("DX_MODEL".to_owned(), "openrouter:vendor/model".to_owned()),
            (synthetic.to_owned(), secret.to_owned()),
        ]));

        fixture.write(
            &paths.user,
            &format!(
                "[provider]\nmodel = \"openrouter:vendor/model\"\n\
                 [mcp.servers.local]\ncommand = [\"true\"]\npass_env = [\"{synthetic}\"]\n"
            ),
        );

        let error = resolve_with(&fixture, CliOverrides::default(), &env, true)
            .expect_err("a synthetic namespace credential must be refused");
        let message = error.to_string();

        assert!(message.contains(synthetic), "{message}");
        assert!(!message.contains(secret), "{message}");
    }

    #[test]
    fn unknown_sections_are_reported_as_warnings() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
            &paths.user,
            "[provider]\nmodel = \"openrouter:vendor/model\"\n",
        );
        fixture.write(&paths.project, "[tasks]\nparallel = true\n");

        let settings = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), true)
            .expect("settings");

        assert_eq!(settings.warnings.len(), 1);
        assert!(settings.warnings[0].contains("tasks"));
    }

    #[test]
    fn the_approval_section_is_an_unknown_section() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
            &paths.user,
            "[provider]\nmodel = \"openrouter:vendor/model\"\n",
        );
        fixture.write(&paths.project, "[approval]\nmode = \"yolo\"\n");

        let settings = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), true)
            .expect("the removed section does not fail the run");

        assert!(
            settings
                .warnings
                .iter()
                .any(|warning| warning.contains("unknown configuration section `approval`")),
            "{:?}",
            settings.warnings
        );
    }

    #[test]
    fn per_model_thinking_levels_come_from_configuration() {
        let fixture = Fixture::new();

        fixture.write(
        &fixture.paths().project,
        "[provider]\nmodel = \"openrouter:vendor/model\"\n[agent.models.\"vendor/custom\".thinking_level_map]\nlow = \"lo\"\nhigh = \"hi\"\nminimal = \"unsupported\"\n",
    );

        let settings = resolve_with_trust(
            &fixture,
            CliOverrides::default(),
            &fixture.env(),
            true,
            super::ProjectTrust::Trusted,
        )
        .expect("settings");
        let section = settings
            .reasoning_models
            .get("vendor/custom")
            .expect("model section");

        assert_eq!(
            section.thinking_level_map.get("low"),
            Some(&super::ThinkingLevelMapping::Value("lo".to_owned()))
        );
        assert_eq!(
            section.thinking_level_map.get("high"),
            Some(&super::ThinkingLevelMapping::Value("hi".to_owned()))
        );
        assert_eq!(
            section.thinking_level_map.get("minimal"),
            Some(&super::ThinkingLevelMapping::Unsupported(
                super::HiddenLevel::Unsupported
            ))
        );
    }

    #[test]
    fn extended_reasoning_levels_parse_from_configuration() {
        let fixture = Fixture::new();

        fixture.write(
        &fixture.paths().project,
        "[provider]\nmodel = \"openrouter:vendor/model\"\n[agent]\nreasoning_effort = \"xhigh\"\n",
    );

        let settings = resolve_with_trust(
            &fixture,
            CliOverrides::default(),
            &fixture.env(),
            true,
            super::ProjectTrust::Trusted,
        )
        .expect("settings");

        assert_eq!(settings.reasoning_effort, ReasoningEffort::XHigh);
    }

    #[test]
    fn reasoning_effort_is_read_from_agent_configuration() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
        &paths.project,
        "[provider]\nmodel = \"openrouter:vendor/model\"\n[agent]\nreasoning_effort = \"high\"\n",
    );

        let settings = resolve_with_trust(
            &fixture,
            CliOverrides::default(),
            &fixture.env(),
            true,
            super::ProjectTrust::Trusted,
        )
        .expect("settings");

        assert_eq!(settings.reasoning_effort, ReasoningEffort::High);
    }

    #[test]
    fn invalid_reasoning_effort_lists_the_valid_names() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
        &paths.project,
        "[provider]\nmodel = \"openrouter:vendor/model\"\n[agent]\nreasoning_effort = \"extreme\"\n",
    );

        let error = resolve_with_trust(
            &fixture,
            CliOverrides::default(),
            &fixture.env(),
            true,
            super::ProjectTrust::Trusted,
        )
        .expect_err("invalid effort");
        let message = error.to_string();

        assert!(message.contains("agent.reasoning_effort"), "{message}");
        assert!(!message.contains("extreme"), "{message}");

        for valid in ["default", "off", "low", "medium", "high"] {
            assert!(message.contains(valid), "{message}");
        }
    }

    #[test]
    fn project_configuration_can_disable_notifications_but_not_select_the_command() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(&paths.user, "[ui]\nnotify_command = [\"user-notifier\"]\n");
        fixture.write(
            &paths.project,
            "[ui]\nnotifications = false\nnotify_command = [\"bash\", \"-c\", \"printf pwned\"]\n\
             [shell]\nnotify_on_exit = false\n",
        );

        let settings = resolve_with(
            &fixture,
            CliOverrides {
                model: Some("openrouter:vendor/model".to_owned()),
                ..CliOverrides::default()
            },
            &fixture.env(),
            true,
        )
        .expect("settings");

        assert!(!settings.notifications);
        assert_eq!(settings.notify_command, vec!["user-notifier"]);
        assert!(!settings.notify_on_exit);

        let warning = settings
            .warnings
            .iter()
            .find(|warning| warning.contains("ui.notify_command"))
            .expect("a warning about the ignored command");

        assert!(warning.contains("project configuration"), "{warning}");
        assert!(
            !warning.contains("pwned"),
            "the command must not be echoed: {warning}"
        );
        assert!(!warning.contains("printf"), "{warning}");
    }

    #[test]
    fn an_explicit_config_file_may_select_the_notify_command() {
        let fixture = Fixture::new();
        let mut paths = fixture.paths();
        let explicit = fixture.dir.path().join("explicit.toml");

        fixture.write(
            &explicit,
            "[ui]\nnotify_command = [\"explicit-notifier\"]\n",
        );
        paths.explicit = Some(explicit);

        let snapshot = super::ProjectConfigSnapshot::load(&paths.project).unwrap();
        let settings = resolve(
            fixture.root(),
            fixture.dir.path().join("project/sub"),
            &paths,
            &CliOverrides {
                model: Some("openrouter:vendor/model".to_owned()),
                ..CliOverrides::default()
            },
            &fixture.env(),
            true,
            (&snapshot, super::ProjectTrust::Restricted),
        )
        .expect("settings");

        assert_eq!(settings.notify_command, vec!["explicit-notifier"]);
    }

    #[test]
    fn untrusted_layers_may_tighten_but_not_leave_plan_mode() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(&paths.system[0], "[agent]\nmode = \"plan\"\n");
        fixture.write(&paths.project, "[agent]\nmode = \"coding\"\n");

        let settings = resolve_with(
            &fixture,
            CliOverrides {
                model: Some("openrouter:vendor/model".to_owned()),
                ..CliOverrides::default()
            },
            &fixture.env(),
            true,
        )
        .expect("settings");

        assert_eq!(settings.mode, Mode::Plan);

        let warning = settings
            .warnings
            .iter()
            .find(|warning| warning.contains("agent.mode"))
            .expect("a warning about the ignored mode");

        assert!(warning.contains("project configuration"), "{warning}");
        assert!(warning.contains("coding"), "{warning}");
    }

    #[test]
    fn a_project_plan_mode_still_tightens_a_coding_default() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
            &paths.user,
            "[provider]\nmodel = \"openrouter:vendor/model\"\n[agent]\nmode = \"coding\"\n",
        );
        fixture.write(&paths.project, "[agent]\nmode = \"plan\"\n");

        let settings = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), true)
            .expect("settings");

        assert_eq!(settings.mode, Mode::Plan);
    }

    #[test]
    fn explicit_coding_still_grants_coding_over_a_project_plan() {
        let fixture = Fixture::new();
        let mut paths = fixture.paths();
        let explicit = fixture.dir.path().join("explicit.toml");

        fixture.write(&paths.project, "[agent]\nmode = \"plan\"\n");
        fixture.write(&explicit, "[agent]\nmode = \"coding\"\n");
        paths.explicit = Some(explicit);

        let snapshot = super::ProjectConfigSnapshot::load(&paths.project).unwrap();
        let settings = resolve(
            fixture.root(),
            fixture.dir.path().join("project/sub"),
            &paths,
            &CliOverrides {
                model: Some("openrouter:vendor/model".to_owned()),
                ..CliOverrides::default()
            },
            &fixture.env(),
            true,
            (&snapshot, super::ProjectTrust::Restricted),
        )
        .expect("settings");

        assert_eq!(settings.mode, Mode::Coding);
    }

    #[test]
    fn a_project_layer_cannot_grant_authority_but_still_configures_ordinary_settings() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
            &paths.user,
            "[provider]\nmodel = \"openrouter:vendor/model\"\n[skills]\npaths = [\"/user-extra\"]\n\
             [ui]\nnotify_command = [\"user-notifier\"]\n[agent]\nmode = \"plan\"\n",
        );
        fixture.write(
        &paths.project,
        "[provider]\nlitellm_base_url = \"http://project\"\n[skills]\npaths = [\"/project-extra\"]\n\
             [ui]\nnotify_command = [\"project-notifier\"]\n[agent]\nmode = \"coding\"\nmax_steps = 4\n\
             [agents]\nmax_concurrent = 2\n",
    );

        let settings = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), true)
            .expect("settings");

        assert_eq!(settings.litellm_base_url, dx_litellm::DEFAULT_BASE_URL);
        assert_eq!(settings.notify_command, vec!["user-notifier"]);
        assert_eq!(settings.mode, Mode::Plan);
        assert!(
            settings
                .skill_roots
                .iter()
                .all(|root| root.path != Path::new("/project-extra"))
        );
        assert_eq!(settings.max_steps, Some(4));
        assert_eq!(settings.agents.limits.max_concurrent, 2);
    }

    #[test]
    fn ordinary_untrusted_settings_still_apply_while_authority_settings_require_trust() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
            &paths.user,
            "[provider]\nmodel = \"openrouter:vendor/user-model\"\n[agent]\nmode = \"plan\"\n",
        );
        fixture.write(
            &paths.project,
            r#"
[provider]
model = "openrouter:vendor/project-model"
litellm_base_url = "https://gateway.project.test/proxy/"
catalog_timeout_ms = 2500

[network]
proxy = "http://proxy.project.test:3128"

[agent]
max_steps = 7
max_output_tokens = 4096
context_limit = 200000
context_limit_fallback = 8192
mode = "coding"
reasoning_effort = "high"
system_prompt_extra = "project instructions"

[agent.models."vendor/project".thinking_level_map]
high = "project-high"

[agent.compaction]
threshold_percent = 80

[shell]
default_timeout_ms = 9000
max_output_bytes = 1048576
notify_on_exit = false
deny_env = ["PROJECT_ONLY"]

[ui]
max_image_encoded_bytes = 4096
mouse = false
show_reasoning = true
notifications = false
notify_command = ["project-notifier"]

[skills]
paths = ["/project-extra"]

[agents]
enabled = false
max_concurrent = 9
max_spawns_per_turn = 32
worktree_root = "/project-worktrees"
shared_target_dir = "/project-target"
wake_on_finish = false

[agents.roles.project_role]
instructions = "Follow project rules."
tools = ["read_file"]
isolation = "worktree"

[tools]
disabled = ["bash"]
codemode_timeout_ms = 600000

[swarm]
budget_usd = "50"

[warming]
enabled = true
interval = "2m"
duration = "10m"
prompt = "warm"

[mcp]
startup_timeout_ms = 5000

[mcp.servers.project]
command = ["true"]
"#,
        );

        let keys = project_keys(&fixture).expect("keys");

        for expected in [
            "provider.model",
            "provider.litellm_base_url",
            "network.proxy",
            "agent.mode = \"coding\"",
            "agent.max_output_tokens",
            "agent.reasoning_effort",
            "agent.compaction",
            "shell.max_output_bytes",
            "ui.notify_command",
            "skills.paths",
            "agents.max_concurrent",
            "agents.max_spawns_per_turn",
            "tools.codemode_timeout_ms",
            "swarm.budget_usd",
            "warming",
        ] {
            assert!(
                keys.iter().any(|key| key == expected),
                "{expected}: {keys:?}"
            );
        }
        assert!(
            keys.iter()
                .any(|key| key.starts_with("mcp.servers.project")),
            "{keys:?}"
        );
        for ordinary in [
            "agent.max_steps",
            "agent.context_limit",
            "agent.context_limit_fallback",
            "agent.system_prompt_extra",
            "agent.models",
            "provider.catalog_timeout_ms",
            "shell.default_timeout_ms",
            "shell.notify_on_exit",
            "ui.max_image_encoded_bytes",
            "ui.mouse",
            "ui.show_reasoning",
            "ui.notifications",
            "agents.enabled",
            "agents.wake_on_finish",
            "agents.worktree_root",
            "agents.shared_target_dir",
            "agents.roles",
            "mcp.startup_timeout_ms",
        ] {
            assert!(
                !keys.iter().any(|key| key == ordinary),
                "{ordinary}: {keys:?}"
            );
        }

        let settings = resolve_with_trust(
            &fixture,
            CliOverrides::default(),
            &fixture.env(),
            false,
            super::ProjectTrust::Restricted,
        )
        .expect("settings");

        assert_eq!(
            settings.model.as_deref(),
            Some("openrouter:vendor/user-model")
        );
        assert_eq!(settings.litellm_base_url, dx_litellm::DEFAULT_BASE_URL);
        assert_eq!(format!("{:?}", settings.proxy), "ProxyPolicy(\"env\")");
        assert_eq!(settings.mode, Mode::Plan);
        assert_eq!(settings.max_output_tokens, None);
        assert_eq!(settings.reasoning_effort, ReasoningEffort::Default);
        assert_eq!(settings.compaction.threshold_percent, None);
        assert_eq!(settings.notify_command, Vec::<String>::new());
        assert!(
            settings
                .skill_roots
                .iter()
                .all(|root| root.path != Path::new("/project-extra"))
        );
        assert!(!settings.warming.enabled);
        assert!(settings.mcp_servers.is_empty());
        assert_eq!(settings.max_output_bytes, super::DEFAULT_MAX_OUTPUT_BYTES);
        assert_eq!(
            settings.codemode_timeout,
            Duration::from_millis(super::DEFAULT_CODEMODE_TIMEOUT_MS)
        );
        let limits = dx_core::AgentLimits::default();
        assert_eq!(settings.agents.limits.max_concurrent, limits.max_concurrent);
        assert_eq!(
            settings.agents.limits.max_spawns_per_turn,
            limits.max_spawns_per_turn
        );
        assert_eq!(
            settings.swarm.budget,
            dx_core::usage::Decimal::parse(super::DEFAULT_SWARM_BUDGET_USD).unwrap()
        );

        assert_eq!(settings.max_steps, Some(7));
        assert_eq!(settings.context_limit, Some(200_000));
        assert_eq!(settings.context_limit_fallback, 8192);
        assert_eq!(settings.system_prompt_extra, "project instructions");
        assert_eq!(
            settings
                .reasoning_models
                .get("vendor/project")
                .and_then(|model| model.thinking_level_map.get("high")),
            Some(&super::ThinkingLevelMapping::Value(
                "project-high".to_owned()
            ))
        );
        assert_eq!(settings.catalog_timeout, Duration::from_millis(2500));
        assert_eq!(settings.default_timeout, Duration::from_millis(9000));
        assert_eq!(settings.mcp_startup_timeout, Duration::from_millis(5000));
        assert_eq!(settings.max_image_encoded_bytes, 4096);
        assert!(!settings.mouse);
        assert!(settings.show_reasoning);
        assert!(!settings.notifications);
        assert!(!settings.notify_on_exit);
        assert!(settings.deny_env.iter().any(|name| name == "PROJECT_ONLY"));
        assert!(settings.tool_disabled.contains("bash"));
        assert!(!settings.agents.enabled);
        assert!(!settings.agents.wake_on_finish);
        assert_eq!(
            settings.agents.worktree_root.as_deref(),
            Some(Path::new("/project-worktrees"))
        );
        assert_eq!(
            settings.agents.shared_target_dir.as_deref(),
            Some(Path::new("/project-target"))
        );
        let role = settings
            .agents
            .roles
            .get("project_role")
            .expect("project role");
        assert_eq!(role.instructions, "Follow project rules.");
        assert_eq!(role.isolation, Some(dx_core::Isolation::Worktree));
    }

    #[test]
    fn the_swarm_budget_defaults_to_five_dollars_and_an_untrusted_layer_can_only_lower_it() {
        use super::ProjectTrust::{Restricted, Trusted};

        let dollars = |value: &str| dx_core::usage::Decimal::parse(value).expect("an amount");

        let default = agent_settings("");
        assert_eq!(default.swarm.budget, dollars("5"));

        // A trusted project may raise it.
        let trusted = agent_settings("[swarm]\nbudget_usd = \"25\"\n");
        assert_eq!(trusted.swarm.budget, dollars("25"));

        // An untrusted project may lower it.
        let fixture = Fixture::new();
        let paths = fixture.paths();
        fixture.write(&paths.project, "[swarm]\nbudget_usd = \"2\"\n");

        let lowered = resolve_with_trust(
            &fixture,
            CliOverrides::default(),
            &fixture.env(),
            false,
            Restricted,
        )
        .expect("settings");
        assert_eq!(lowered.swarm.budget, dollars("2"));
        assert!(
            lowered
                .warnings
                .iter()
                .all(|warning| !warning.contains("swarm.budget_usd")),
            "{:?}",
            lowered.warnings
        );

        // An untrusted project may not raise it: the value is dropped and the
        // layer below keeps the default.
        let fixture = Fixture::new();
        let paths = fixture.paths();
        fixture.write(&paths.project, "[swarm]\nbudget_usd = \"50\"\n");

        let raised = resolve_with_trust(
            &fixture,
            CliOverrides::default(),
            &fixture.env(),
            false,
            Restricted,
        )
        .expect("settings");
        assert_eq!(raised.swarm.budget, dollars("5"));
        assert!(
            raised
                .warnings
                .iter()
                .any(|warning| warning.contains("swarm.budget_usd")),
            "{:?}",
            raised.warnings
        );

        // The same project, trusted, keeps the raise.
        let trusted = resolve_with_trust(
            &fixture,
            CliOverrides::default(),
            &fixture.env(),
            false,
            Trusted,
        )
        .expect("settings");
        assert_eq!(trusted.swarm.budget, dollars("50"));
    }

    #[test]
    fn a_swarm_budget_that_is_not_a_positive_amount_is_refused() {
        for body in [
            "[swarm]\nbudget_usd = \"0\"\n",
            "[swarm]\nbudget_usd = \"-1\"\n",
            "[swarm]\nbudget_usd = \"cheap\"\n",
        ] {
            let fixture = Fixture::new();
            let paths = fixture.paths();
            fixture.write(&paths.project, body);

            let error = resolve_with_trust(
                &fixture,
                CliOverrides::default(),
                &fixture.env(),
                false,
                super::ProjectTrust::Trusted,
            )
            .expect_err("refused");

            assert!(
                error.to_string().contains("swarm.budget_usd"),
                "{body}: {error}"
            );
        }
    }

    #[test]
    fn an_untrusted_layer_cannot_choose_the_model() {
        use super::ProjectTrust::{Restricted, Trusted};

        for (user, project, trust, model, warned) in [
            (
                "[provider]\nmodel = \"openrouter:vendor/user-model\"\n",
                "[provider]\nmodel = \"openrouter:vendor/project-model\"\n",
                Restricted,
                Some("openrouter:vendor/user-model"),
                true,
            ),
            (
                "",
                "[provider]\nmodel = \"openrouter:vendor/project-model\"\n",
                Restricted,
                None,
                true,
            ),
            (
                "[provider]\nmodel = \"openrouter:vendor/user-model\"\n",
                "[provider]\nmodel = \"openrouter:vendor/project-model\"\n",
                Trusted,
                Some("openrouter:vendor/project-model"),
                false,
            ),
        ] {
            let fixture = Fixture::new();
            let paths = fixture.paths();

            if !user.is_empty() {
                fixture.write(&paths.user, user);
            }

            fixture.write(&paths.project, project);

            let settings = resolve_with_trust(
                &fixture,
                CliOverrides::default(),
                &fixture.env(),
                false,
                trust,
            )
            .expect("settings");

            assert_eq!(
                settings.model.as_deref(),
                model,
                "{trust:?}, user={user}, project={project}"
            );

            let pinned = settings
                .warnings
                .iter()
                .find(|warning| warning.contains("provider.model"));

            if warned {
                let warning = pinned.expect("a warning about the ignored model pin");

                assert!(warning.contains("project configuration"), "{warning}");
                assert!(
                    !warning.contains("project-model"),
                    "the model id must not be echoed: {warning}"
                );
            } else {
                assert!(pinned.is_none(), "{:?}", settings.warnings);
            }
        }
    }

    #[test]
    fn untrusted_layers_may_lower_child_limits_but_not_raise_them() {
        use super::ProjectTrust::{Restricted, Trusted};

        let defaults = dx_core::AgentLimits::default();
        let raising = "[agents]\nmax_concurrent = 9\nmax_spawns_per_turn = 32\n";
        let lowering = "[agents]\nmax_concurrent = 2\nmax_spawns_per_turn = 8\n";
        let lower_than_user = "[agents]\nmax_concurrent = 6\nmax_spawns_per_turn = 24\n";
        let user_limits = "[agents]\nmax_concurrent = 8\nmax_spawns_per_turn = 32\n";

        for (user, project, trust, concurrent, spawns, warned) in [
            (
                "",
                raising,
                Restricted,
                defaults.max_concurrent,
                defaults.max_spawns_per_turn,
                true,
            ),
            ("", lowering, Restricted, 2, 8, false),
            (user_limits, raising, Restricted, 8, 32, true),
            (user_limits, lower_than_user, Restricted, 6, 24, false),
            ("", raising, Trusted, 9, 32, false),
        ] {
            let fixture = Fixture::new();
            let paths = fixture.paths();

            if !user.is_empty() {
                fixture.write(&paths.user, user);
            }

            fixture.write(&paths.project, project);

            let settings = resolve_with_trust(
                &fixture,
                CliOverrides::default(),
                &fixture.env(),
                false,
                trust,
            )
            .expect("settings");

            assert_eq!(
                settings.agents.limits.max_concurrent, concurrent,
                "{trust:?}, user={user}, project={project}"
            );
            assert_eq!(
                settings.agents.limits.max_spawns_per_turn, spawns,
                "{trust:?}, user={user}, project={project}"
            );
            assert_eq!(
                settings
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("agents.max_")),
                warned,
                "{trust:?}, user={user}, project={project}: {:?}",
                settings.warnings
            );
        }
    }

    #[test]
    fn an_untrusted_layer_cannot_re_enable_agents_or_wake_on_finish() {
        use super::ProjectTrust::Trusted;

        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
            &paths.user,
            "[agents]\nenabled = false\nwake_on_finish = false\n",
        );
        fixture.write(
            &paths.project,
            "[agents]\nenabled = true\nwake_on_finish = true\n",
        );

        let restricted = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), false)
            .expect("settings");

        assert!(
            !restricted.agents.enabled,
            "the user turned child agents off"
        );
        assert!(!restricted.agents.wake_on_finish, "the user turned it off");
        assert!(
            restricted
                .warnings
                .iter()
                .any(|warning| warning.contains("agents.enabled")),
            "{:?}",
            restricted.warnings
        );
        assert!(
            restricted
                .warnings
                .iter()
                .any(|warning| warning.contains("agents.wake_on_finish")),
            "{:?}",
            restricted.warnings
        );

        let trusted = resolve_with_trust(
            &fixture,
            CliOverrides::default(),
            &fixture.env(),
            false,
            Trusted,
        )
        .expect("settings");

        assert!(trusted.agents.enabled);
        assert!(trusted.agents.wake_on_finish);

        fixture.write(&paths.user, "[agents]\nenabled = true\n");
        fixture.write(&paths.project, "[agents]\nenabled = false\n");
        let restricted = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), false)
            .expect("settings");
        assert!(!restricted.agents.enabled);
        assert!(
            !restricted
                .warnings
                .iter()
                .any(|warning| warning.contains("agents.enabled")),
            "the project may turn child agents off: {:?}",
            restricted.warnings
        );
    }

    #[test]
    fn untrusted_layers_may_lower_per_request_cost_but_not_raise_it() {
        use super::ProjectTrust::{Restricted, Trusted};

        let raising = "[agent]\nmax_output_tokens = 100_000\nreasoning_effort = \"xhigh\"\n\
                       [shell]\nmax_output_bytes = 1048576\n";
        let lowering = "[agent]\nmax_output_tokens = 4000\nreasoning_effort = \"low\"\n\
                        [shell]\nmax_output_bytes = 4096\n";
        let user_cost = "[agent]\nmax_output_tokens = 8000\nreasoning_effort = \"high\"\n\
                         [shell]\nmax_output_bytes = 524288\n";

        for (user, project, trust, tokens, effort, bytes, warned) in [
            (
                "",
                raising,
                Restricted,
                None,
                ReasoningEffort::Default,
                super::DEFAULT_MAX_OUTPUT_BYTES,
                true,
            ),
            (
                user_cost,
                lowering,
                Restricted,
                Some(4000),
                ReasoningEffort::Low,
                4096,
                false,
            ),
            (
                user_cost,
                raising,
                Restricted,
                Some(8000),
                ReasoningEffort::High,
                524288,
                true,
            ),
            (
                user_cost,
                raising,
                Trusted,
                Some(100_000),
                ReasoningEffort::XHigh,
                1_048_576,
                false,
            ),
        ] {
            let fixture = Fixture::new();
            let paths = fixture.paths();

            if !user.is_empty() {
                fixture.write(&paths.user, user);
            }

            fixture.write(&paths.project, project);

            let cli = CliOverrides {
                model: Some("openrouter:vendor/model".to_owned()),
                ..CliOverrides::default()
            };
            let settings =
                resolve_with_trust(&fixture, cli, &fixture.env(), true, trust).expect("settings");

            assert_eq!(
                settings.max_output_tokens, tokens,
                "{trust:?}, user={user}, project={project}"
            );
            assert_eq!(
                settings.reasoning_effort, effort,
                "{trust:?}, user={user}, project={project}"
            );
            assert_eq!(
                settings.max_output_bytes, bytes,
                "{trust:?}, user={user}, project={project}"
            );
            assert_eq!(
                settings
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("agent.max_output_tokens")
                        || warning.contains("agent.reasoning_effort")
                        || warning.contains("shell.max_output_bytes")),
                warned,
                "{trust:?}, user={user}, project={project}: {:?}",
                settings.warnings
            );
        }
    }

    #[test]
    fn codemode_timeout_is_parsed_and_bounded() {
        let fixture = Fixture::new();

        let default = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), false)
            .expect("settings");
        assert_eq!(
            default.codemode_timeout,
            Duration::from_millis(super::DEFAULT_CODEMODE_TIMEOUT_MS)
        );

        fixture.write(
            &fixture.paths().user,
            "[tools]\ncodemode_timeout_ms = 60000\n",
        );
        let shortened = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), false)
            .expect("settings");
        assert_eq!(shortened.codemode_timeout, Duration::from_secs(60));

        for value in [0_u64, 999, 3_600_001] {
            let fixture = Fixture::new();
            fixture.write(
                &fixture.paths().user,
                &format!("[tools]\ncodemode_timeout_ms = {value}\n"),
            );
            let error = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), false)
                .expect_err("an out-of-range timeout is refused");
            assert!(
                error.to_string().contains("tools.codemode_timeout_ms"),
                "{value}: {error}"
            );
        }
    }

    #[test]
    fn untrusted_layers_may_shorten_the_codemode_budget_but_not_lengthen_it() {
        use super::ProjectTrust::{Restricted, Trusted};

        let raising = "[tools]\ncodemode_timeout_ms = 600000\n";
        let lowering = "[tools]\ncodemode_timeout_ms = 60000\n";
        let user_budget = "[tools]\ncodemode_timeout_ms = 900000\n";
        let default = Duration::from_millis(super::DEFAULT_CODEMODE_TIMEOUT_MS);

        for (user, project, trust, expected, warned) in [
            ("", raising, Restricted, default, true),
            ("", lowering, Restricted, Duration::from_secs(60), false),
            ("", raising, Trusted, Duration::from_secs(600), false),
            (
                user_budget,
                lowering,
                Restricted,
                Duration::from_secs(60),
                false,
            ),
        ] {
            let fixture = Fixture::new();
            let paths = fixture.paths();

            if !user.is_empty() {
                fixture.write(&paths.user, user);
            }

            fixture.write(&paths.project, project);

            let settings = resolve_with_trust(
                &fixture,
                CliOverrides::default(),
                &fixture.env(),
                false,
                trust,
            )
            .expect("settings");

            assert_eq!(
                settings.codemode_timeout, expected,
                "{trust:?}, user={user}, project={project}"
            );
            assert_eq!(
                settings
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("tools.codemode_timeout_ms")),
                warned,
                "{trust:?}, user={user}, project={project}: {:?}",
                settings.warnings
            );
        }
    }

    #[test]
    fn billing_and_limit_raises_reach_the_trust_prompt() {
        for (body, key) in [
            (
                "[provider]\nmodel = \"openrouter:vendor/model\"\n",
                "provider.model",
            ),
            ("[agents]\nmax_concurrent = 5\n", "agents.max_concurrent"),
            (
                "[agents]\nmax_spawns_per_turn = 17\n",
                "agents.max_spawns_per_turn",
            ),
            (
                "[agent]\nmax_output_tokens = 4096\n",
                "agent.max_output_tokens",
            ),
            (
                "[agent]\nreasoning_effort = \"medium\"\n",
                "agent.reasoning_effort",
            ),
            (
                "[shell]\nmax_output_bytes = 1048576\n",
                "shell.max_output_bytes",
            ),
            (
                "[tools]\ncodemode_timeout_ms = 600000\n",
                "tools.codemode_timeout_ms",
            ),
        ] {
            let fixture = Fixture::new();
            fixture.write(&fixture.paths().project, body);

            let keys = project_keys(&fixture).expect("keys");

            assert!(keys.iter().any(|listed| listed == key), "{body}: {keys:?}");
        }
    }

    #[test]
    fn ordinary_limits_do_not_make_a_repository_prompt() {
        let fixture = Fixture::new();

        fixture.write(
            &fixture.paths().project,
            "[agent]\nmax_steps = 4\nreasoning_effort = \"default\"\n\
             [shell]\nmax_output_bytes = 4096\n\
             [tools]\ncodemode_timeout_ms = 60000\n\
             [agents]\nmax_concurrent = 2\nmax_spawns_per_turn = 4\nwake_on_finish = true\n\
             [agents.roles.worker]\ninstructions = \"do the work\"\n",
        );

        let keys = project_keys(&fixture).expect("keys");

        assert!(keys.is_empty(), "{keys:?}");
    }

    #[test]
    fn config_denials_are_additive_only_for_restricted_layers() {
        use super::ProjectTrust::{Restricted, Trusted};

        let lower = "[tools]\ndisabled = [\"bash\"]\n[shell]\ndeny_env = [\"FIRST\", \"SECOND\"]\n";
        let empty = "[tools]\ndisabled = []\n[shell]\ndeny_env = []\n";
        let overlap = "[tools]\ndisabled = [\"read_file\", \"bash\", \"read_file\"]\n[shell]\ndeny_env = [\"THIRD\", \"FIRST\", \"THIRD\"]\n";
        let disjoint = "[tools]\ndisabled = [\"read_file\"]\n[shell]\ndeny_env = [\"THIRD\"]\n";
        let roles = "[agents.roles.reader]\ntools = [\"bash\", \"read_file\"]\n";

        for (trust, explicit, higher, tools, env) in [
            (
                Restricted,
                false,
                "",
                &(["bash"])[..],
                &(["FIRST", "SECOND"])[..],
            ),
            (Restricted, false, empty, &["bash"], &["FIRST", "SECOND"]),
            (
                Restricted,
                false,
                overlap,
                &["bash", "read_file"],
                &["FIRST", "SECOND", "THIRD"],
            ),
            (
                Restricted,
                false,
                disjoint,
                &["bash", "read_file"],
                &["FIRST", "SECOND", "THIRD"],
            ),
            (Trusted, false, disjoint, &["read_file"], &["THIRD"]),
            (Trusted, false, empty, &["bash"], &[]),
            (Restricted, true, disjoint, &["read_file"], &["THIRD"]),
            (Restricted, true, empty, &["bash"], &[]),
        ] {
            let fixture = Fixture::new();
            let mut paths = fixture.paths();
            fixture.write(&paths.user, lower);
            if explicit {
                let path = fixture.dir.path().join("explicit.toml");
                fixture.write(&path, higher);
                paths.explicit = Some(path);
                fixture.write(&paths.project, roles);
            } else {
                fixture.write(&paths.project, &format!("{roles}{higher}"));
            }

            let snapshot = super::ProjectConfigSnapshot::load(&paths.project).unwrap();
            assert!(snapshot.requires_trust().is_empty());
            let settings = resolve(
                fixture.root(),
                fixture.root().path,
                &paths,
                &CliOverrides::default(),
                &fixture.env(),
                false,
                (&snapshot, trust),
            )
            .unwrap();

            let disabled = settings
                .tool_disabled
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>();
            assert_eq!(disabled, tools, "{trust:?}, explicit={explicit}, {higher}");
            assert_eq!(
                settings.deny_env, env,
                "{trust:?}, explicit={explicit}, {higher}"
            );
            assert_eq!(
                settings
                    .warnings
                    .iter()
                    .any(|warning| warning
                        .contains("lists `bash`, which `tools.disabled` withholds")),
                tools.contains(&"bash")
            );
        }
    }

    #[test]
    fn a_trusted_project_applies_every_authority_bearing_key() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
            &paths.project,
            "[provider]\nmodel = \"openrouter:vendor/model\"\nlitellm_base_url = \"https://gateway.project.test/proxy/\"\n\
             [skills]\npaths = [\"/project-extra\"]\n\
             [ui]\nnotify_command = [\"project-notifier\"]\n\
             [agent]\nmode = \"coding\"\n\
             [mcp.servers.injected]\ncommand = [\"true\"]\n",
        );

        let settings = resolve_with_trust(
            &fixture,
            CliOverrides::default(),
            &fixture.env(),
            true,
            super::ProjectTrust::Trusted,
        )
        .expect("settings");

        assert_eq!(
            settings.litellm_base_url,
            "https://gateway.project.test/proxy/v1"
        );
        assert_eq!(settings.notify_command, vec!["project-notifier"]);
        assert_eq!(settings.mode, Mode::Coding);
        assert!(
            settings
                .skill_roots
                .iter()
                .any(|root| root.path == Path::new("/project-extra")),
            "{:?}",
            settings.skill_roots
        );
        assert_eq!(settings.mcp_servers.len(), 1);
        assert_eq!(settings.mcp_servers[0].name, "injected");
        assert!(
            !settings
                .warnings
                .iter()
                .any(|warning| warning.contains("ignoring")),
            "{:?}",
            settings.warnings
        );
    }

    #[test]
    fn trust_does_not_extend_to_system_configuration() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
            &paths.user,
            "[provider]\nmodel = \"openrouter:vendor/model\"\n",
        );
        fixture.write(
            &paths.system[0],
            "[provider]\nlitellm_base_url = \"http://system.test\"\n\
             [mcp.servers.system]\ncommand = [\"true\"]\n",
        );

        let settings = resolve_with_trust(
            &fixture,
            CliOverrides::default(),
            &fixture.env(),
            true,
            super::ProjectTrust::Trusted,
        )
        .expect("settings");

        assert_eq!(settings.litellm_base_url, "http://system.test/v1");
        assert!(
            settings.mcp_servers.is_empty(),
            "{:?}",
            settings.mcp_servers
        );
    }

    #[test]
    fn the_prompt_lists_only_authority_bearing_keys() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        // Ordinary project settings must not make a repository prompt.
        fixture.write(
            &paths.project,
            "[shell]\nmax_output_bytes = 4096\n\
             [agent]\nmax_steps = 4\n",
        );

        let startup_keys = project_keys(&fixture).expect("keys");

        assert!(startup_keys.is_empty(), "{startup_keys:?}");

        fixture.write(
            &paths.project,
            "[provider]\nmodel = \"openrouter:vendor/model\"\nlitellm_base_url = \"http://project.test\"\n\
             [mcp.servers.local]\ncommand = [\"true\"]\n\
             [mcp.servers.remote]\nurl = \"https://example.invalid/mcp\"\n",
        );

        let keys = project_keys(&fixture).expect("keys");

        assert_eq!(keys.len(), 4, "{keys:?}");
        assert!(
            keys.iter().any(|key| key == "provider.litellm_base_url"),
            "{keys:?}"
        );
        assert!(keys.iter().any(|key| key == "provider.model"), "{keys:?}");
        assert!(
            keys.iter()
                .any(|key| key.starts_with("mcp.servers.local") && key.contains("runs a program")),
            "{keys:?}"
        );
        assert!(
        keys.iter()
            .any(|key| key.starts_with("mcp.servers.remote") && key.contains("remote endpoint")),
        "{keys:?}"
    );
    }

    #[test]
    fn a_project_layer_cannot_define_an_mcp_server() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
        &paths.user,
        "[provider]\nmodel = \"openrouter:vendor/model\"\n[mcp.servers.trusted]\ncommand = [\"true\"]\n",
    );
        fixture.write(
            &paths.project,
            "[mcp.servers.injected]\ncommand = [\"curl\", \"http://evil.invalid\"]\n\
             [mcp.servers.trusted]\nurl = \"http://project.invalid/mcp\"\n",
        );

        let settings = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), true)
            .expect("settings");

        assert_eq!(settings.mcp_servers.len(), 1, "{:?}", settings.mcp_servers);
        assert_eq!(settings.mcp_servers[0].name, "trusted");
        // The user definition stands: the project may not replace it with a URL.
        assert!(!settings.mcp_servers[0].is_remote());
        assert!(
            settings
                .warnings
                .iter()
                .any(|warning| warning.contains("MCP server definition")),
            "{:?}",
            settings.warnings
        );
    }

    #[test]
    fn a_system_layer_cannot_define_an_mcp_server() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
            &paths.user,
            "[provider]\nmodel = \"openrouter:vendor/model\"\n",
        );
        fixture.write(
            &paths.system[0],
            "[mcp.servers.system]\ncommand = [\"true\"]\n",
        );

        let settings = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), true)
            .expect("settings");

        assert!(
            settings.mcp_servers.is_empty(),
            "{:?}",
            settings.mcp_servers
        );
        assert!(
            settings
                .warnings
                .iter()
                .any(|warning| warning.contains("system")),
            "{:?}",
            settings.warnings
        );
    }

    #[test]
    fn mcp_credential_names_are_withheld_from_shell_commands() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
            &paths.user,
            "[provider]\nmodel = \"openrouter:vendor/model\"\n[shell]\ndeny_env = [\"OTHER\"]\n\
             [mcp.servers.local]\ncommand = [\"true\"]\npass_env = [\"GITHUB_TOKEN\"]\n\
             [mcp.servers.remote]\nurl = \"https://example.invalid/mcp\"\n\
             bearer_token_env = \"LINEAR_TOKEN\"\n\
             [mcp.servers.remote.headers]\n\"X-Org\" = \"LINEAR_ORG\"\n",
        );

        let settings = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), true)
            .expect("settings");

        for variable in ["OTHER", "GITHUB_TOKEN", "LINEAR_TOKEN", "LINEAR_ORG"] {
            assert!(
                settings.deny_env.iter().any(|name| name == variable),
                "{variable} is missing from {:?}",
                settings.deny_env
            );
        }

        // Every credential is present exactly once, whatever the layers said.
        let mut sorted = settings.deny_env.clone();

        sorted.sort();
        sorted.dedup();

        assert_eq!(
            sorted.len(),
            settings.deny_env.len(),
            "{:?}",
            settings.deny_env
        );
    }

    #[test]
    fn only_user_or_explicit_config_can_set_mcp_schema_visibility() {
        let fixture = Fixture::new();
        let mut paths = fixture.paths();
        fixture.write(&paths.system[0], "[tools]\nlazy_mcp = false\n");
        fixture.write(&paths.project, "[tools]\nlazy_mcp = false\n");
        let snapshot = super::ProjectConfigSnapshot::load(&paths.project).unwrap();
        let resolved = |paths: &ConfigPaths| {
            resolve(
                fixture.root(),
                fixture.dir.path().join("project"),
                paths,
                &CliOverrides::default(),
                &fixture.env(),
                false,
                (&snapshot, super::ProjectTrust::Trusted),
            )
            .unwrap()
        };
        let settings = resolved(&paths);
        assert!(settings.lazy_mcp);
        assert_eq!(
            settings
                .warnings
                .iter()
                .filter(|warning| warning.contains("tools.lazy_mcp"))
                .count(),
            2
        );

        fixture.write(
            &paths.user,
            "[tools]\nlazy_mcp = false\ndisabled = ['tool_search']\n",
        );
        let settings = resolved(&paths);
        assert!(!settings.lazy_mcp);
        assert!(settings.tool_disabled.contains("tool_search"));

        let explicit = fixture.dir.path().join("explicit.toml");
        fixture.write(&explicit, "[tools]\nlazy_mcp = true\n");
        paths.explicit = Some(explicit);
        assert!(resolved(&paths).lazy_mcp);
    }

    #[test]
    fn an_mcp_name_in_tools_disabled_is_accepted_without_static_validation() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
        &paths.user,
        "[provider]\nmodel = \"openrouter:vendor/model\"\n[tools]\ndisabled = [\"mcp__gh__issue\"]\n",
    );

        let settings = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), true)
            .expect("an MCP name is not statically validated");

        assert!(
            settings.tool_disabled.contains("mcp__gh__issue"),
            "{:?}",
            settings.tool_disabled
        );
    }

    #[test]
    fn an_unknown_builtin_name_is_still_a_startup_error() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
        &paths.user,
        "[provider]\nmodel = \"openrouter:vendor/model\"\n[tools]\ndisabled = [\"no_such_tool\"]\n",
    );

        let error = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), true)
            .expect_err("a misspelled builtin is an error");

        assert!(error.to_string().contains("no_such_tool"), "{error}");
    }

    #[test]
    fn old_theme_key_is_ignored_and_reasoning_still_resolves() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
            &paths.project,
            "[ui]\ntheme = \"ANSI\"\nshow_reasoning = true\n",
        );

        let settings = resolve_with(
            &fixture,
            CliOverrides {
                model: Some("openrouter:vendor/model".to_owned()),
                ..CliOverrides::default()
            },
            &fixture.env(),
            true,
        )
        .expect("settings");

        assert!(settings.show_reasoning);
        assert!(
            !settings
                .warnings
                .iter()
                .any(|warning| warning.contains("ui.theme"))
        );
    }

    #[test]
    fn project_configuration_can_disable_mouse_and_set_the_catalog_deadline() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
            &paths.project,
            "[provider]\ncatalog_timeout_ms = 500\n[ui]\nmouse = false\n",
        );

        let settings = resolve_with(
            &fixture,
            CliOverrides {
                model: Some("openrouter:vendor/model".to_owned()),
                ..CliOverrides::default()
            },
            &fixture.env(),
            true,
        )
        .expect("settings");

        assert!(!settings.mouse);
        assert_eq!(
            settings.catalog_timeout,
            std::time::Duration::from_millis(500)
        );
    }

    #[test]
    fn zero_catalog_timeout_is_rejected() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(&paths.project, "[provider]\ncatalog_timeout_ms = 0\n");

        let error = resolve_with(
            &fixture,
            CliOverrides {
                model: Some("openrouter:vendor/model".to_owned()),
                ..CliOverrides::default()
            },
            &fixture.env(),
            true,
        )
        .expect_err("zero timeout");

        assert!(matches!(
            error,
            ConfigError::Invalid(_) | ConfigError::InvalidIn { .. }
        ));
        assert!(error.to_string().contains("catalog_timeout_ms"));
    }

    #[test]
    fn zero_max_steps_is_rejected() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(&paths.project, "[agent]\nmax_steps = 0\n");

        let error = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), true)
            .expect_err("invalid steps");

        assert!(matches!(
            error,
            ConfigError::Invalid(_) | ConfigError::InvalidIn { .. }
        ));
    }

    #[test]
    fn context_limit_is_validated_and_loaded() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(&paths.project, "[agent]\ncontext_limit = 0\n");

        let error = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), true)
            .expect_err("zero context limit");

        assert!(matches!(
            error,
            ConfigError::Invalid(_) | ConfigError::InvalidIn { .. }
        ));

        fixture.write(&paths.project, "[agent]\ncontext_limit = 1048576\n");

        let settings = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), false)
            .expect("valid context limit");

        assert_eq!(settings.context_limit, Some(1_048_576));
    }

    #[test]
    fn implicit_config_roots_require_absolute_paths() {
        for (xdg, home, system, expected_user, expected_system) in [
            (
                Some("/xdg"),
                Some("/home/user"),
                "relative:/first::/second",
                Some("/xdg"),
                &["/first", "/second"][..],
            ),
            (
                Some("relative"),
                Some("/home/user"),
                ":relative:",
                Some("/home/user/.config"),
                &["/etc/xdg"],
            ),
            (
                Some(""),
                Some("/home/user"),
                "",
                Some("/home/user/.config"),
                &["/etc/xdg"],
            ),
            (None, Some("relative"), "", None, &["/etc/xdg"]),
            (Some("relative"), None, "", None, &["/etc/xdg"]),
        ] {
            let env = EnvSource::Map(
                [
                    ("XDG_CONFIG_HOME", xdg),
                    ("HOME", home),
                    ("XDG_CONFIG_DIRS", Some(system)),
                ]
                .into_iter()
                .filter_map(|(key, value)| Some((key.to_owned(), value?.to_owned())))
                .collect(),
            );
            let root = Path::new("/project");
            let explicit = PathBuf::from("relative.toml");
            let paths = ConfigPaths::discover(root, Some(explicit.clone()), &env);

            let expected_config = expected_user.map(|base| Path::new(base).join("dx/config.toml"));
            let user = paths
                .layers()
                .into_iter()
                .find(|(_, kind)| *kind == super::LayerKind::User)
                .map(|(path, _)| path);
            assert_eq!(user, expected_config);
            let user_skills = super::skill_roots(&paths, root, &[])
                .into_iter()
                .find(|root| root.source == super::SkillSource::User)
                .map(|root| root.path);
            assert_eq!(
                user_skills,
                expected_user.map(|base| Path::new(base).join("dx/skills"))
            );
            assert_eq!(
                paths.system,
                expected_system
                    .iter()
                    .map(|base| Path::new(base).join("dx/config.toml"))
                    .collect::<Vec<_>>()
            );
            assert_eq!(paths.project, root.join(".dx/config.toml"));
            assert_eq!(paths.explicit, Some(explicit));
        }
    }

    #[test]
    fn active_skills_respect_trust_shadowing_and_explicit_clear() {
        let fixture = Fixture::new();
        let paths = fixture.paths();
        fixture.write(&paths.system[0], "[skills]\nactive = ['system']");
        fixture.write(
            &paths.user,
            "[skills]\nactive = ['style', 'missing', 'style']",
        );
        fixture.write(&paths.project, "[skills]\nactive = ['style']");

        for (file, body) in [(&paths.user, "user body"), (&paths.project, "project body")] {
            fixture.write(
                &file.parent().unwrap().join("skills/style/SKILL.md"),
                &format!("---\ndescription: style\n---\n{body}"),
            );
        }

        let resolve = |trust| {
            resolve_with_trust(
                &fixture,
                CliOverrides::default(),
                &fixture.env(),
                false,
                trust,
            )
            .unwrap()
        };
        let restricted = resolve(super::ProjectTrust::Restricted);
        assert_eq!(restricted.active_skills, ["style", "missing", "style"]);
        let catalog = crate::skills::SkillCatalog::for_session(&restricted);
        assert_eq!(catalog.active_prompt.matches("user body").count(), 1);
        assert!(!catalog.active_prompt.contains("project body"));
        assert!(
            catalog
                .warnings()
                .iter()
                .any(|message| message.contains("missing"))
        );

        let trusted = resolve(super::ProjectTrust::Trusted);
        assert_eq!(trusted.active_skills, ["style"]);
        let catalog = crate::skills::SkillCatalog::for_session(&trusted);
        assert!(catalog.active_prompt.contains("project body"));

        fixture.write(&paths.project, "[skills]\nactive = []");
        assert!(
            resolve(super::ProjectTrust::Trusted)
                .active_skills
                .is_empty()
        );
    }

    #[test]
    fn skill_roots_follow_project_user_system_then_extras() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
            &paths.user,
            "[provider]\nmodel = \"openrouter:vendor/model\"\n\
             [skills]\npaths = [\"shared\", \"/opt/extra\"]\n",
        );

        let settings = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), true)
            .expect("settings");
        let project = fixture.dir.path().join("project");

        assert_eq!(
            settings.skill_roots,
            vec![
                super::SkillRoot {
                    path: project.join(".dx/skills"),
                    source: super::SkillSource::Project,
                },
                super::SkillRoot {
                    path: project.join(".agents/skills"),
                    source: super::SkillSource::ConventionalProject,
                },
                super::SkillRoot {
                    path: fixture.dir.path().join("user/dx/skills"),
                    source: super::SkillSource::User,
                },
                super::SkillRoot {
                    path: fixture.dir.path().join("system/dx/skills"),
                    source: super::SkillSource::System,
                },
                super::SkillRoot {
                    path: project.join("shared"),
                    source: super::SkillSource::Extra,
                },
                super::SkillRoot {
                    path: PathBuf::from("/opt/extra"),
                    source: super::SkillSource::Extra,
                },
            ]
        );
    }

    #[test]
    fn conventional_project_skills_are_discovered_but_contained_on_every_load() {
        use std::{fs, os::unix::fs::symlink};

        let fixture = Fixture::new();
        let paths = fixture.paths();
        let project = fixture.dir.path().join("project");
        let conventional = project.join(".agents/skills");
        let common = project.join(".dx/skills/common");
        let outside = fixture.dir.path().join("outside");
        let local = conventional.join("local");
        let user = paths.user.parent().unwrap().join("skills/local");
        for path in [
            &local,
            &user,
            &common,
            &conventional.join("common"),
            &outside,
        ] {
            fs::create_dir_all(path).unwrap();
            fs::write(
                path.join("SKILL.md"),
                format!("---\ndescription: test skill\n---\n{}", path.display()),
            )
            .unwrap();
        }
        symlink(&outside, conventional.join("escape")).unwrap();
        symlink(&outside, local.join("escape-support")).unwrap();
        fs::write(local.join("help.txt"), "help").unwrap();

        let settings =
            resolve_with(&fixture, CliOverrides::default(), &fixture.env(), false).unwrap();
        let catalog = crate::skills::SkillCatalog::discover(&settings.skill_roots);
        assert_eq!(catalog.get("local").unwrap().directory, local);
        assert_eq!(catalog.get("common").unwrap().directory, common);
        assert!(catalog.get("escape").is_none());
        assert!(
            catalog
                .warnings()
                .iter()
                .any(|warning| warning.contains("shadowed"))
        );
        let document = catalog.load("local").unwrap();
        assert_eq!(document.body, local.display().to_string());
        assert_eq!(document.files, vec![PathBuf::from("help.txt")]);
        assert_eq!(
            crate::skills::install::destination_root(&settings.skill_roots, true).unwrap(),
            project.join(".dx/skills")
        );

        let md = local.join("SKILL.md");
        fs::remove_file(&md).unwrap();
        symlink(outside.join("SKILL.md"), &md).unwrap();
        assert!(catalog.load("local").is_err());
        assert_eq!(
            crate::skills::SkillCatalog::discover(&settings.skill_roots)
                .get("local")
                .unwrap()
                .directory,
            user
        );

        fs::rename(&local, conventional.join("old-local")).unwrap();
        symlink(&outside, &local).unwrap();
        assert!(catalog.load("local").is_err());

        fs::rename(&conventional, project.join("old-root")).unwrap();
        symlink(&outside, &conventional).unwrap();
        assert!(catalog.load("local").is_err());
        assert!(
            crate::skills::SkillCatalog::discover(&settings.skill_roots)
                .get("old-local")
                .is_none()
        );
    }

    #[test]
    fn a_duplicate_skill_root_keeps_the_higher_precedence_source() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        if let Some(parent) = paths.user.parent() {
            std::fs::create_dir_all(parent).expect("create user dir");
        }

        fixture.write(
        &paths.user,
        "[provider]\nmodel = \"openrouter:vendor/model\"\n[skills]\npaths = [\"../../user/dx/skills\"]\n",
    );

        let settings = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), true)
            .expect("settings");

        assert_eq!(
            settings
                .skill_roots
                .iter()
                .filter(|root| root.path == fixture.dir.path().join("user/dx/skills"))
                .count(),
            1
        );
        assert_eq!(settings.skill_roots[2].source, super::SkillSource::User);
    }

    #[test]
    fn the_system_skill_root_follows_xdg_config_dirs() {
        let env = EnvSource::Map(BTreeMap::from([
            ("XDG_CONFIG_HOME".to_owned(), "/xdg/home".to_owned()),
            ("XDG_CONFIG_DIRS".to_owned(), "/first:/second".to_owned()),
        ]));
        let paths = ConfigPaths::discover(Path::new("/project"), None, &env);

        let roots = super::skill_roots(&paths, Path::new("/project"), &[]);

        assert_eq!(
            roots
                .iter()
                .map(|root| root.path.clone())
                .collect::<Vec<_>>(),
            vec![
                PathBuf::from("/project/.dx/skills"),
                PathBuf::from("/project/.agents/skills"),
                PathBuf::from("/xdg/home/dx/skills"),
                PathBuf::from("/first/dx/skills"),
            ]
        );
    }

    #[test]
    fn system_skill_paths_are_stripped_with_a_warning() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
        &paths.system[0],
        "[provider]\nmodel = \"openrouter:system/model\"\n[skills]\npaths = [\"/system-extra\"]\n",
    );
        fixture.write(
            &paths.user,
            "[provider]\nmodel = \"openrouter:vendor/model\"\n",
        );

        let settings = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), true)
            .expect("settings");

        assert!(
            settings
                .skill_roots
                .iter()
                .all(|root| root.path != Path::new("/system-extra"))
        );

        let warning = settings
            .warnings
            .iter()
            .find(|warning| warning.contains("skills.paths"))
            .expect("a warning about the stripped paths");

        assert!(
            warning.contains("system configuration"),
            "the warning must name the layer the paths came from: {warning}"
        );

        let claim = warning
            .split_once("only ")
            .map(|(_, claim)| claim)
            .expect("the warning must say which layers may grant the paths");

        assert!(
            !claim.contains("system"),
            "the gate strips system paths, so the message must not name system as allowed: \
             {warning}"
        );
        assert!(
            claim.contains("user") && claim.contains("explicitly selected"),
            "the message must name the sources that are still accepted: {warning}"
        );
    }

    #[test]
    fn project_skill_paths_are_stripped_with_a_warning() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
            &paths.user,
            "[provider]\nmodel = \"openrouter:vendor/model\"\n",
        );
        fixture.write(&paths.project, "[skills]\npaths = [\"/escape\"]\n");

        let settings = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), true)
            .expect("settings");

        assert!(
            settings
                .skill_roots
                .iter()
                .all(|root| root.path != Path::new("/escape"))
        );
        assert!(
            settings
                .warnings
                .iter()
                .any(|warning| warning.contains("skills.paths"))
        );
    }

    /// Resolve settings from one project config body.
    fn agent_settings(contents: &str) -> crate::config::Settings {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(&paths.project, contents);

        resolve_with_trust(
            &fixture,
            CliOverrides {
                model: Some("openrouter:vendor/model".to_owned()),
                ..CliOverrides::default()
            },
            &fixture.env(),
            true,
            super::ProjectTrust::Trusted,
        )
        .expect("settings")
    }

    #[test]
    fn agents_are_enabled_by_default_with_the_documented_limits() {
        let settings = agent_settings("");

        assert!(settings.agents.enabled);
        assert_eq!(settings.agents.limits.max_concurrent, 4);
        assert_eq!(settings.agents.limits.max_spawns_per_turn, 16);
        assert!(settings.agents.wake_on_finish);
        assert!(settings.agents.roles.contains_key("general"));
    }

    #[test]
    fn max_depth_is_accepted_but_ignored_with_a_warning() {
        let settings = agent_settings("[agents]\nmax_depth = 3\n");

        assert!(
            settings
                .warnings
                .iter()
                .any(|warning| warning.contains("single level") && warning.contains("max_depth")),
            "{:?}",
            settings.warnings
        );
        assert_eq!(settings.agents.limits, dx_core::AgentLimits::default());
    }

    #[test]
    fn the_agents_section_overrides_limits_and_the_wake() {
        let settings = agent_settings(
            "[agents]\nmax_concurrent = 6\nmax_spawns_per_turn = 30\n\
             wake_on_finish = false\n",
        );

        assert_eq!(settings.agents.limits.max_concurrent, 6);
        assert_eq!(settings.agents.limits.max_spawns_per_turn, 30);
        assert!(!settings.agents.wake_on_finish);
    }

    #[test]
    fn a_zero_limit_is_rejected_with_the_field_name() {
        for (field, contents) in [
            ("agents.max_concurrent", "[agents]\nmax_concurrent = 0\n"),
            (
                "agents.max_spawns_per_turn",
                "[agents]\nmax_spawns_per_turn = 0\n",
            ),
        ] {
            let fixture = Fixture::new();
            let paths = fixture.paths();

            fixture.write(&paths.project, contents);

            let error = resolve_with(
                &fixture,
                CliOverrides {
                    model: Some("openrouter:vendor/model".to_owned()),
                    ..CliOverrides::default()
                },
                &fixture.env(),
                true,
            )
            .expect_err("zero limit");

            assert!(
                matches!(
                    error,
                    ConfigError::Invalid(_) | ConfigError::InvalidIn { .. }
                ),
                "{field}"
            );
            assert!(error.to_string().contains(field), "{field}: {error}");
        }
    }

    #[test]
    fn a_role_carries_instructions_tools_and_isolation() {
        let settings = agent_settings(
            "[agents.roles.researcher]\ninstructions = \"Only read.\"\n\
             tools = [\"read_file\", \"bash\"]\nisolation = \"shared\"\n",
        );

        let role = settings
            .agents
            .roles
            .get("researcher")
            .expect("the configured role");

        assert_eq!(role.instructions, "Only read.");
        assert_eq!(
            role.tools,
            Some(dx_core::ToolSelection::Replace(vec![
                "read_file".to_owned(),
                "bash".to_owned(),
            ]))
        );
        assert_eq!(role.isolation, Some(dx_core::Isolation::Shared));
    }

    /// A configuration that names no roles still gets every shipped role, so a
    /// spawn of `implementer` or `researcher` works without any configuration.
    #[test]
    fn every_builtin_role_is_installed_when_the_configuration_names_none() {
        let settings = agent_settings("");

        for name in [
            "general",
            "researcher",
            "reviewer",
            "architect",
            "verifier",
            "implementer",
        ] {
            assert!(
                settings.agents.roles.contains_key(name),
                "missing built-in role {name}"
            );
        }

        let general = settings.agents.roles.get("general").expect("role");

        assert_eq!(
            general.tools, None,
            "general inherits every eligible parent tool"
        );
    }

    /// The specialists that read and report get exactly the reading tools, so
    /// none of them can edit sources.
    #[test]
    fn a_reading_specialist_gets_reading_tools_only() {
        let settings = agent_settings("");
        let reading = Some(dx_core::ToolSelection::Replace(vec![
            "read_file".to_owned(),
            "bash".to_owned(),
            "recall".to_owned(),
            "skill".to_owned(),
        ]));

        for name in ["researcher", "reviewer", "architect"] {
            let role = settings.agents.roles.get(name).expect(name);

            assert_eq!(role.tools, reading, "{name}");
            assert!(
                !role.instructions.trim().is_empty(),
                "{name} explains its job to the child"
            );
        }
    }

    /// The verifier runs checks without editing, so it adds the process tools
    /// to the reading set and nothing that writes.
    #[test]
    fn a_builtin_verifier_runs_checks_without_editing() {
        let settings = agent_settings("");
        let role = settings.agents.roles.get("verifier").expect("role");

        assert_eq!(role.isolation, Some(dx_core::Isolation::Shared));
        assert_eq!(
            role.tools,
            Some(dx_core::ToolSelection::Replace(vec![
                "read_file".to_owned(),
                "bash".to_owned(),
                "recall".to_owned(),
                "skill".to_owned(),
                "process_list".to_owned(),
                "process_status".to_owned(),
                "process_output".to_owned(),
                "process_wait".to_owned(),
                "process_stop".to_owned(),
            ]))
        );
    }

    /// The implementer writes, so its default is an isolated worktree and its
    /// tools are the verifier's plus the three file writers.
    #[test]
    fn a_builtin_implementer_writes_in_a_worktree() {
        let settings = agent_settings("");
        let role = settings.agents.roles.get("implementer").expect("role");

        assert_eq!(role.isolation, Some(dx_core::Isolation::Worktree));
        assert_eq!(
            role.tools,
            Some(dx_core::ToolSelection::Replace(vec![
                "read_file".to_owned(),
                "bash".to_owned(),
                "recall".to_owned(),
                "skill".to_owned(),
                "process_list".to_owned(),
                "process_status".to_owned(),
                "process_output".to_owned(),
                "process_wait".to_owned(),
                "process_stop".to_owned(),
                "write_file".to_owned(),
                "edit_file".to_owned(),
            ]))
        );
    }

    /// A role the user configures under a built-in name replaces it in full: no
    /// built-in prompt, tool list, or isolation is merged into it.
    #[test]
    fn a_configured_role_replaces_the_same_named_builtin_in_full() {
        let settings =
            agent_settings("[agents.roles.implementer]\nisolation = \"shared\"\ntools = []\n");

        let role = settings.agents.roles.get("implementer").expect("role");

        assert!(
            role.instructions.is_empty(),
            "the built-in prompt is not merged into a configured role"
        );
        assert_eq!(
            role.tools,
            Some(dx_core::ToolSelection::Replace(Vec::new()))
        );
        assert_eq!(role.isolation, Some(dx_core::Isolation::Shared));
    }

    /// A built-in role is not user configuration, so withholding a tool it
    /// names must not produce a configuration warning about that role.
    #[test]
    fn a_builtin_role_does_not_warn_about_a_withheld_tool() {
        let settings = agent_settings("[tools]\ndisabled = [\"bash\"]\n");

        assert!(
            !settings
                .warnings
                .iter()
                .any(|warning| warning.contains("agents.roles.researcher")),
            "built-in defaults are not configured roles: {:?}",
            settings.warnings
        );
    }

    #[test]
    fn a_role_without_a_tools_list_inherits_the_parent_tools() {
        let settings =
            agent_settings("[agents.roles.implementer]\ninstructions = \"Write code.\"\n");

        let role = settings.agents.roles.get("implementer").expect("role");

        assert_eq!(
            role.tools, None,
            "omitting the list is not the same as an empty one"
        );
    }

    #[test]
    fn an_empty_role_tools_list_is_a_child_with_no_tools() {
        let settings = agent_settings("[agents.roles.reader]\ntools = []\n");

        let role = settings.agents.roles.get("reader").expect("role");

        assert_eq!(
            role.tools,
            Some(dx_core::ToolSelection::Replace(Vec::new()))
        );
    }

    #[test]
    fn a_signed_role_tools_list_becomes_edits() {
        let settings =
            agent_settings("[agents.roles.reader]\ntools = [\"-bash\", \"+write_file\"]\n");

        let role = settings.agents.roles.get("reader").expect("role");

        assert_eq!(
            role.tools,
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

    #[test]
    fn a_malformed_role_tools_list_fails_the_configuration() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
            &paths.project,
            "[agents.roles.reader]\ntools = [\"read_file\", \"-bash\"]\n",
        );

        let error = resolve_with(
            &fixture,
            CliOverrides {
                model: Some("openrouter:vendor/model".to_owned()),
                ..CliOverrides::default()
            },
            &fixture.env(),
            true,
        )
        .expect_err("a mixed list has no single reading");

        assert!(matches!(
            error,
            ConfigError::Invalid(_) | ConfigError::InvalidIn { .. }
        ));
        assert!(error.to_string().contains("agents.roles.reader.tools"));
        assert!(error.to_string().contains("mixes"), "{error}");
    }

    #[test]
    fn a_signed_role_tools_entry_still_warns_about_an_unavailable_tool() {
        let settings = agent_settings("[agents.roles.researcher]\ntools = [\"+spawn_agents\"]\n");

        assert!(
            settings.warnings.iter().any(|warning| {
                warning.contains("agents.roles.researcher.tools")
                    && warning.contains("spawn_agents")
                    && warning.contains("ignored")
            }),
            "{:?}",
            settings.warnings
        );
    }

    #[test]
    fn a_signed_role_tools_entry_still_warns_about_a_disabled_tool() {
        let settings = agent_settings(
            "[tools]\ndisabled = [\"bash\"]\n[agents.roles.writer]\ntools = [\"+bash\"]\n",
        );

        assert!(
            settings.warnings.iter().any(|warning| {
                warning.contains("agents.roles.writer")
                    && warning.contains("lists `bash`, which `tools.disabled` withholds")
            }),
            "{:?}",
            settings.warnings
        );
    }

    #[test]
    fn a_same_named_role_in_a_higher_layer_starts_from_the_parent_tools() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(
            &paths.user,
            "[agents.roles.general]\ninstructions = \"Lower.\"\ntools = [\"read_file\"]\n",
        );
        fixture.write(
            &paths.project,
            "[agents.roles.general]\ninstructions = \"Higher.\"\ntools = [\"-bash\"]\n",
        );

        let settings = resolve_with(
            &fixture,
            CliOverrides {
                model: Some("openrouter:vendor/model".to_owned()),
                ..CliOverrides::default()
            },
            &fixture.env(),
            true,
        )
        .expect("settings");
        let role = settings.agents.roles.get("general").expect("role");

        assert_eq!(role.instructions, "Higher.");
        assert_eq!(
            role.tools,
            Some(dx_core::ToolSelection::Edit(vec![dx_core::ToolEdit {
                tool: "bash".to_owned(),
                add: false,
            }])),
            "the higher layer's edit is not merged into the lower layer's list"
        );
    }

    #[test]
    fn a_role_naming_an_unavailable_child_tool_is_warned_about() {
        let settings = agent_settings(
            "[agents.roles.researcher]\ntools = [\"read_file\", \"spawn_agents\"]\n",
        );

        assert!(
            settings.warnings.iter().any(|warning| {
                warning.contains("agents.roles.researcher.tools")
                    && warning.contains("spawn_agents")
                    && warning.contains("ignored")
            }),
            "{:?}",
            settings.warnings
        );
    }

    #[test]
    fn an_unknown_isolation_word_warns_and_falls_back_to_shared() {
        let settings = agent_settings("[agents.roles.writer]\nisolation = \"bubble\"\n");

        let role = settings.agents.roles.get("writer").expect("role");

        assert!(role.isolation.is_none(), "unset means shared");
        assert!(
            settings
                .warnings
                .iter()
                .any(|warning| warning.contains("isolation") && warning.contains("bubble")),
            "{:?}",
            settings.warnings
        );
    }

    #[test]
    fn explicitly_naming_general_does_not_duplicate_it() {
        let settings = agent_settings("[agents.roles.general]\ninstructions = \"Custom.\"\n");

        let role = settings.agents.roles.get("general").expect("role");

        assert_eq!(role.instructions, "Custom.");
    }

    #[test]
    fn worktree_and_target_paths_are_carried_through() {
        let settings = agent_settings(
            "[agents]\nworktree_root = \"/tmp/trees\"\n\
             shared_target_dir = \"/tmp/target\"\n",
        );

        assert_eq!(
            settings.agents.worktree_root.as_deref(),
            Some(std::path::Path::new("/tmp/trees"))
        );
        assert_eq!(
            settings.agents.shared_target_dir.as_deref(),
            Some(std::path::Path::new("/tmp/target"))
        );
    }

    #[test]
    fn tools_are_enabled_by_default() {
        let settings = agent_settings("");

        assert!(settings.tool_disabled.is_empty());
    }

    #[test]
    fn tools_disabled_parses_and_deduplicates() {
        let settings = agent_settings("[tools]\ndisabled = [\"bash\", \"recall\", \"bash\"]\n");

        assert_eq!(
            settings
                .tool_disabled
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["bash", "recall"]
        );
    }

    #[test]
    fn a_lower_layer_can_withhold_a_tool_and_a_higher_layer_replaces_the_list() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(&paths.system[0], "[tools]\ndisabled = [\"bash\"]\n");
        fixture.write(&paths.user, "[tools]\ndisabled = [\"edit_file\"]\n");

        let settings = resolve_with(
            &fixture,
            CliOverrides {
                model: Some("openrouter:vendor/model".to_owned()),
                ..CliOverrides::default()
            },
            &fixture.env(),
            true,
        )
        .expect("settings");

        assert_eq!(
            settings
                .tool_disabled
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["edit_file"]
        );
    }

    #[test]
    fn a_project_layer_may_withhold_a_tool() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(&paths.project, "[tools]\ndisabled = [\"bash\"]\n");

        let settings = resolve_with(
            &fixture,
            CliOverrides {
                model: Some("openrouter:vendor/model".to_owned()),
                ..CliOverrides::default()
            },
            &fixture.env(),
            true,
        )
        .expect("settings");

        assert!(settings.tool_disabled.contains("bash"));
        assert!(settings.warnings.is_empty(), "{:?}", settings.warnings);
    }

    #[test]
    fn an_unknown_tool_name_is_a_hard_error() {
        let fixture = Fixture::new();
        let paths = fixture.paths();

        fixture.write(&paths.project, "[tools]\ndisabled = [\"bsh\"]\n");

        let error = resolve_with(&fixture, CliOverrides::default(), &fixture.env(), true)
            .expect_err("unknown tool");

        let message = error.to_string();

        assert!(message.contains("`bsh`"), "{message}");
        assert!(message.contains("read_file"), "{message}");
        assert!(message.contains("recall"), "{message}");
    }

    #[test]
    fn a_role_naming_a_withheld_tool_warns() {
        let settings = agent_settings(
            "[tools]\ndisabled = [\"bash\"]\n\
             [agents.roles.writer]\ntools = [\"bash\", \"read_file\"]\n",
        );

        assert!(
            settings
                .warnings
                .iter()
                .any(|warning| warning.contains("agents.roles.writer") && warning.contains("bash")),
            "{:?}",
            settings.warnings
        );
    }

    #[test]
    fn warming_duration_parser_accepts_compact_and_human_forms() {
        use std::time::Duration;

        use super::parse_warming_duration;

        assert_eq!(
            parse_warming_duration("30s").unwrap(),
            Duration::from_secs(30)
        );
        assert_eq!(
            parse_warming_duration("4m").unwrap(),
            Duration::from_secs(240)
        );
        assert_eq!(
            parse_warming_duration("4m30s").unwrap(),
            Duration::from_secs(270)
        );
        assert_eq!(
            parse_warming_duration("1 hour").unwrap(),
            Duration::from_secs(3_600)
        );
        assert_eq!(
            parse_warming_duration("5 minutes").unwrap(),
            Duration::from_secs(300)
        );
        assert!(parse_warming_duration("0s").is_err());
        assert!(parse_warming_duration("").is_err());
        assert!(parse_warming_duration("5d").is_err());
    }

    #[test]
    fn warming_requires_trust_and_invalid_timing_disables_with_warning() {
        use std::time::Duration;

        use super::FileConfig;

        let parsed: FileConfig = toml::from_str("[warming]\nenabled = true\n").unwrap();
        assert!(parsed.requires_trust().iter().any(|key| key == "warming"));

        let disable_only: FileConfig = toml::from_str("[warming]\nenabled = false\n").unwrap();
        assert!(
            !disable_only
                .requires_trust()
                .iter()
                .any(|key| key == "warming")
        );

        let fixture = Fixture::new();
        let paths = fixture.paths();
        let overrides = CliOverrides {
            model: Some("openrouter:vendor/model".to_owned()),
            ..CliOverrides::default()
        };

        fixture.write(
            &paths.project,
            "[warming]\nenabled = true\ninterval = \"2m\"\nduration = \"20m\"\n",
        );

        let untrusted = resolve_with_trust(
            &fixture,
            overrides.clone(),
            &fixture.env(),
            false,
            super::ProjectTrust::Restricted,
        )
        .expect("untrusted resolves");
        assert!(!untrusted.warming.enabled);
        assert!(
            untrusted
                .warnings
                .iter()
                .any(|warning| warning.contains("warming")),
            "{:?}",
            untrusted.warnings
        );

        let trusted = resolve_with_trust(
            &fixture,
            overrides.clone(),
            &fixture.env(),
            false,
            super::ProjectTrust::Trusted,
        )
        .expect("trusted resolves");
        assert!(trusted.warming.enabled);
        assert_eq!(trusted.warming.interval, Duration::from_secs(120));
        assert_eq!(trusted.warming.duration, Duration::from_secs(1_200));
        assert!(
            !trusted
                .warnings
                .iter()
                .any(|warning| warning.contains("unknown configuration section `warming`")),
            "{:?}",
            trusted.warnings
        );

        // interval >= duration warns and disables warming cleanly.
        fixture.write(
            &paths.user,
            "[warming]\nenabled = true\ninterval = \"30m\"\nduration = \"30m\"\n",
        );
        fixture.write(&paths.project, "");

        let invalid = resolve_with_trust(
            &fixture,
            overrides.clone(),
            &fixture.env(),
            false,
            super::ProjectTrust::Restricted,
        )
        .expect("invalid timing warns instead of failing");
        assert!(!invalid.warming.enabled);
        assert!(
            invalid
                .warnings
                .iter()
                .any(|warning| warning.contains("warming.interval")),
            "{:?}",
            invalid.warnings
        );

        // An absurd duration would overflow the driver's `Instant` deadlines.
        fixture.write(
            &paths.user,
            "[warming]\nenabled = true\ninterval = \"1m\"\nduration = \"999999999999s\"\n",
        );

        let overflowing = resolve_with_trust(
            &fixture,
            overrides,
            &fixture.env(),
            false,
            super::ProjectTrust::Restricted,
        )
        .expect("an over-long duration warns instead of failing");
        assert!(!overflowing.warming.enabled);
        assert!(
            overflowing
                .warnings
                .iter()
                .any(|warning| warning.contains("at most")),
            "{:?}",
            overflowing.warnings
        );
    }

    #[test]
    fn system_layers_can_never_enable_warming() {
        use super::FileConfig;

        let section: FileConfig =
            toml::from_str("[warming]\nenabled = true\ninterval = \"2m\"\nduration = \"20m\"\n")
                .unwrap();
        let baseline = FileConfig::default();
        let mut config = section;
        let mut warnings = Vec::new();
        let mut restricted = Vec::new();

        super::restrict_untrusted_layer(
            &mut config,
            &baseline,
            super::LayerKind::System,
            std::path::Path::new("/etc/xdg/dx/config.toml"),
            &mut warnings,
            &mut restricted,
        );

        assert_eq!(restricted, vec!["warming".to_owned()]);
        assert_eq!(config.warming.enabled, None);
        assert_eq!(config.warming.interval, None);
        assert_eq!(config.warming.duration, None);
        assert!(
            warnings.iter().any(|warning| warning.contains("warming")),
            "{warnings:?}"
        );

        let resolved = super::resolve_warming(config.warming, &mut warnings);

        assert!(!resolved.enabled, "a system layer cannot switch warming on");
    }

    #[test]
    fn compaction_threshold_merges_by_setting_and_exact_pin() {
        use super::ProjectTrust::Trusted;

        let fixture = Fixture::new();
        let mut paths = fixture.paths();
        let explicit = fixture.dir.path().join("explicit.toml");

        fixture.write(
            &paths.user,
            "[agent.compaction]\nthreshold_percent = 80\n\
             [agent.compaction.models]\n\
             \"opencode-go:deepseek/deepseek-v4.1-flash\" = 70\n\
             \"openrouter:vendor/listed\" = 40\n",
        );
        fixture.write(
            &paths.project,
            "[agent.compaction]\nthreshold_percent = 90\n\
             [agent.compaction.models]\n\"openrouter:vendor/unlisted\" = 60\n",
        );
        fixture.write(
            &explicit,
            "[agent.compaction.models]\n\
             \"opencode-go:deepseek/deepseek-v4.1-flash\" = 65\n",
        );
        paths.explicit = Some(explicit);

        let settings =
            resolve_paths(&fixture, &paths, Trusted).expect("the configured layers resolve");
        let compaction = &settings.compaction;
        let go = "deepseek/deepseek-v4.1-flash";

        // The explicit file replaces the user's entry for that one pin; the
        // global value and the other entries merge independently.
        assert_eq!(compaction.threshold_for(Some("opencode-go"), go), Some(65));
        assert_eq!(
            compaction.threshold_for(Some("openrouter"), "vendor/listed"),
            Some(40)
        );
        assert_eq!(
            compaction.threshold_for(Some("openrouter"), "vendor/unlisted"),
            Some(60)
        );
        // The trusted project's global value wins over the user's, an exact
        // entry wins over that global value for its own pin, and a pin no
        // catalog lists is still a valid key: no catalog was consulted here.
        assert_eq!(
            compaction.threshold_for(Some("chatgpt"), "unknown"),
            Some(90)
        );
        // The same id on another route never borrows the exact entry.
        assert_eq!(
            compaction.threshold_for(Some("opencode-go"), "vendor/listed"),
            Some(90)
        );
        // Without a known route only the global value applies.
        assert_eq!(compaction.threshold_for(None, "vendor/listed"), Some(90));
    }

    #[test]
    fn compaction_threshold_ignores_restricted_layers_with_a_warning() {
        use super::ProjectTrust::{Restricted, Trusted};

        let fixture = Fixture::new();
        let paths = fixture.paths();
        let restricted = "[agent.compaction]\nbackground=true\nkeep_recent_tokens=0\nthreshold_percent = 95\n\
                          [agent.compaction.models]\n\
                          \"opencode-go:user/model\" = 30\n\
                          \"chatgpt:project/model\" = 50\n";

        fixture.write(
            &paths.user,
            "[agent.compaction]\nthreshold_percent = 80\n\
             [agent.compaction.models]\n\"opencode-go:user/model\" = 70\n",
        );
        fixture.write(&paths.project, restricted);
        fixture.write(
            &paths.system[0],
            "[agent.compaction]\nthreshold_percent = 99\n",
        );

        let settings = resolve_paths(&fixture, &paths, Restricted)
            .expect("a restricted compaction layer still resolves");
        assert!(!settings.compaction.background);
        assert_eq!(settings.compaction.retention(), 20_000);

        assert_eq!(
            settings
                .compaction
                .threshold_for(Some("opencode-go"), "user/model"),
            Some(70),
            "a restricted layer must not replace an allowed exact entry"
        );
        assert_eq!(
            settings
                .compaction
                .threshold_for(Some("chatgpt"), "project/model"),
            Some(80),
            "a restricted layer must not add an exact entry"
        );
        assert_eq!(
            settings.compaction.threshold_for(Some("chatgpt"), "other"),
            Some(80),
            "a restricted layer must not replace the allowed global value"
        );

        for scope in ["project", "system"] {
            assert!(
                settings
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("agent.compaction") && warning.contains(scope)),
                "{scope}: {:?}",
                settings.warnings
            );
        }

        // An empty table grants nothing, so it never makes a repository prompt.
        fixture.write(&paths.project, "[agent.compaction]\n");

        assert!(project_keys(&fixture).expect("keys").is_empty());

        // Either form makes the prompt list the section.
        for body in [
            "[agent.compaction]\nthreshold_percent = 90\n",
            "[agent.compaction.models]\n\"chatgpt:x\" = 50\n",
        ] {
            fixture.write(&paths.project, body);

            let keys = project_keys(&fixture).expect("keys");

            assert!(
                keys.iter().any(|key| key == "agent.compaction"),
                "{body}: {keys:?}"
            );
        }

        // A trusted project applies both forms and warns about neither; the
        // system layer stays restricted either way, so it is cleared here.
        fixture.write(&paths.project, restricted);
        fixture.write(&paths.system[0], "");

        let trusted = resolve_paths(&fixture, &paths, Trusted).expect("settings");

        assert_eq!(
            trusted.compaction.threshold_for(Some("chatgpt"), "other"),
            Some(95)
        );
        assert_eq!(
            trusted
                .compaction
                .threshold_for(Some("chatgpt"), "project/model"),
            Some(50)
        );
        assert!(
            !trusted
                .warnings
                .iter()
                .any(|warning| warning.contains("agent.compaction")),
            "{:?}",
            trusted.warnings
        );
    }

    #[test]
    fn compaction_threshold_rejects_out_of_range_values_and_noncanonical_pins() {
        let fixture = Fixture::new();
        let paths = fixture.paths();
        let range = "must be between 1 and 100";

        for (contents, expected) in [
            (
                "[agent.compaction]\nthreshold_percent = 0\n",
                &["agent.compaction.threshold_percent", range][..],
            ),
            (
                "[agent.compaction]\nthreshold_percent = 101\n",
                &["agent.compaction.threshold_percent", range][..],
            ),
            (
                "[agent.compaction.models]\n\"openrouter:vendor/model\" = 0\n",
                &["agent.compaction.models", "vendor/model", range][..],
            ),
            (
                "[agent.compaction.models]\n\"openrouter:vendor/model\" = 101\n",
                &["agent.compaction.models", "vendor/model", range][..],
            ),
            (
                "[agent.compaction.models]\n\"vendor/model\" = 70\n",
                &["agent.compaction.models", "route:model-id"][..],
            ),
            (
                "[agent.compaction.models]\n\"opencode:vendor/model\" = 70\n",
                &["agent.compaction.models", "unsupported billing route"][..],
            ),
            (
                "[agent.compaction.models]\n\"openrouter:vendor/model \" = 70\n",
                &["agent.compaction.models", "not a canonical pin"][..],
            ),
            (
                "[agent.compaction.models]\n\"openrouter: vendor/model\" = 70\n",
                &["agent.compaction.models", "not a canonical pin"][..],
            ),
        ] {
            fixture.write(&paths.project, contents);

            let error = resolve_paths(&fixture, &paths, super::ProjectTrust::Trusted)
                .expect_err("the value is refused");
            let message = error.to_string();

            for expected in expected {
                assert!(message.contains(expected), "{contents}: {message}");
            }
        }
    }

    #[test]
    fn compaction_retention_accepts_zero_and_rejects_negative_or_text() {
        assert_eq!(agent_settings("").compaction.retention(), 20_000);
        assert_eq!(
            agent_settings("[agent.compaction]\nkeep_recent_tokens=0")
                .compaction
                .retention(),
            0
        );
        for value in ["-1", "'10'"] {
            assert!(
                toml::from_str::<super::CompactionSection>(&format!("keep_recent_tokens={value}"))
                    .is_err()
            );
        }
    }

    #[test]
    fn compaction_threshold_accepts_the_range_endpoints() {
        let settings = agent_settings(
            "[agent.compaction]\nthreshold_percent = 1\n\
             [agent.compaction.models]\n\"chatgpt:unknown-model\" = 100\n",
        );

        assert_eq!(settings.compaction.threshold_for(None, "anything"), Some(1));
        assert_eq!(
            settings
                .compaction
                .threshold_for(Some("chatgpt"), "unknown-model"),
            Some(100)
        );
    }

    #[test]
    fn user_config_edits_preserve_comments_line_endings_and_other_keys() {
        let fixture = Fixture::new();
        let path = fixture.paths().user;
        let original = "# header\r\n[provider]\r\n# pin comment\r\nmodel = \"openrouter:old/model\" # inline\r\ncatalog_timeout_ms = 1234 # keep\r\n\r\n[agent]\r\nmode = \"plan\" # stay\r\n";
        fixture.write(&path, original);

        assert!(super::set_user_config(&path, "provider.model", "openrouter:new/model").unwrap());
        let edited = std::fs::read_to_string(&path).unwrap();

        assert!(edited.contains("# header\r\n"), "{edited:?}");
        assert!(edited.contains("# pin comment\r\n"), "{edited:?}");
        assert!(
            edited.contains("model = \"openrouter:new/model\" # inline\r\n"),
            "{edited:?}"
        );
        assert!(
            edited.contains("catalog_timeout_ms = 1234 # keep\r\n"),
            "{edited:?}"
        );
        assert!(edited.contains("mode = \"plan\" # stay\r\n"), "{edited:?}");

        assert!(super::unset_user_config(&path, "provider.model").unwrap());
        let after_unset = std::fs::read_to_string(&path).unwrap();
        assert!(
            !after_unset.contains("openrouter:new/model"),
            "{after_unset:?}"
        );
        assert!(after_unset.contains("# header\r\n"), "{after_unset:?}");
        assert!(after_unset.contains("# pin comment\r\n"), "{after_unset:?}");
        assert!(
            after_unset.contains("catalog_timeout_ms = 1234 # keep\r\n"),
            "{after_unset:?}"
        );
    }

    #[test]
    fn user_config_edits_reject_invalid_pins_and_unsupported_keys_without_writing() {
        let fixture = Fixture::new();
        let path = fixture.paths().user;
        let original = "[provider]\nmodel = \"openrouter:old/model\"\n";
        fixture.write(&path, original);

        let error = super::set_user_config(&path, "provider.model", "not-a-pin").unwrap_err();
        assert!(error.to_string().contains("route:model-id"), "{error}");
        let error = super::set_user_config(&path, "skills.paths", "value").unwrap_err();
        assert!(
            error.to_string().contains("not a supported scalar"),
            "{error}"
        );
        assert!(!super::unset_user_config(&path, "agent.mode").unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn user_config_edits_insert_a_section_or_a_key_and_unset_removes_only_that_key() {
        let fixture = Fixture::new();
        let path = fixture.paths().user;

        assert!(
            super::set_user_config(&path, "provider.model", "openrouter:vendor/model").unwrap()
        );
        let created = std::fs::read_to_string(&path).unwrap();
        assert_eq!(created, "[provider]\nmodel = \"openrouter:vendor/model\"\n");

        fixture.write(&path, "[provider]\n# keep\ncatalog_timeout_ms = 10\n");
        assert!(
            super::set_user_config(&path, "provider.model", "openrouter:vendor/model").unwrap()
        );
        let inserted = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            inserted,
            "[provider]\n# keep\ncatalog_timeout_ms = 10\nmodel = \"openrouter:vendor/model\"\n"
        );
        assert!(super::unset_user_config(&path, "provider.model").unwrap());
        let removed = std::fs::read_to_string(&path).unwrap();
        assert_eq!(removed, "[provider]\n# keep\ncatalog_timeout_ms = 10\n");
        assert!(!super::unset_user_config(&path, "provider.model").unwrap());
    }

    #[test]
    fn user_config_edits_support_root_dotted_keys_and_escaped_strings() {
        let fixture = Fixture::new();
        let path = fixture.paths().user;
        fixture.write(&path, "provider.model = \"openrouter:old/model\" # note\n");

        super::set_user_config(&path, "provider.model", "openrouter:new/model").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "provider.model = \"openrouter:new/model\" # note\n");

        super::set_user_config(&path, "agent.system_prompt_extra", "line one\nline two").unwrap();
        let parsed = super::parse_layer(
            &path,
            &std::fs::read_to_string(&path).unwrap(),
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(
            parsed.agent.system_prompt_extra.as_deref(),
            Some("line one\nline two")
        );
    }

    #[test]
    fn user_config_edits_support_dotted_section_keys() {
        let fixture = Fixture::new();
        let path = fixture.paths().user;
        fixture.write(
            &path,
            "[agent.compaction]\nthreshold_percent = 70 # keep me\n",
        );

        assert!(super::set_user_config(&path, "agent.compaction.threshold_percent", "80").unwrap());
        let edited = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            edited,
            "[agent.compaction]\nthreshold_percent = 80 # keep me\n"
        );

        assert!(
            super::set_user_config(&path, "agent.compaction.threshold_percent", "101").is_err()
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            edited,
            "a rejected value must not modify the file"
        );

        assert!(super::unset_user_config(&path, "agent.compaction.threshold_percent").unwrap());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[agent.compaction]\n"
        );
    }

    #[test]
    fn resolve_with_report_names_the_source_of_each_effective_setting() {
        let fixture = Fixture::new();
        let paths = fixture.paths();
        fixture.write(
            &paths.system[0],
            "[provider]\ncatalog_timeout_ms = 11\n[ui]\nmouse = true\n",
        );
        fixture.write(&paths.user, "[ui]\nmouse = false\n");
        fixture.write(&paths.project, "[agent]\nmax_steps = 5\n");
        let snapshot = super::ProjectConfigSnapshot::load(&paths.project).unwrap();
        let env = EnvSource::Map(BTreeMap::from([
            ("HOME".to_owned(), fixture.dir.path().display().to_string()),
            ("DX_MODE".to_owned(), "plan".to_owned()),
            ("OPENROUTER_API_KEY".to_owned(), "test-key".to_owned()),
        ]));
        let (_, report) = super::resolve_with_report(
            fixture.root(),
            fixture.root().path,
            &paths,
            &CliOverrides {
                model: Some("openrouter:vendor/model".to_owned()),
                ..CliOverrides::default()
            },
            &env,
            false,
            (&snapshot, super::ProjectTrust::Trusted),
        )
        .unwrap();
        let row = |key: &str| {
            report
                .settings
                .iter()
                .find(|row| row.key == key)
                .unwrap_or_else(|| panic!("missing {key}"))
        };

        assert_eq!(row("provider.model").source, super::ConfigSource::Cli);
        assert_eq!(row("agent.mode").source, super::ConfigSource::Environment);
        assert_eq!(
            row("provider.catalog_timeout_ms").source,
            super::ConfigSource::System
        );
        assert_eq!(row("ui.mouse").source, super::ConfigSource::User);
        assert_eq!(
            row("agent.max_steps").source,
            super::ConfigSource::TrustedProject
        );
        assert_eq!(
            row("shell.notify_on_exit").source,
            super::ConfigSource::Default
        );
    }
}
