//! Subagent identity, limits, registry, and the notice queue.
//!
//! A child agent is an ordinary [`crate::agent::Agent`] with its own model
//! context, its own conversation, and its own journal. Nothing here changes how
//! a turn runs; this module only decides who may be spawned, hands out ids,
//! tracks what is running, and delivers a completion notice to the parent.
//!
//! Two properties matter and are deliberately structural rather than
//! documented-only:
//!
//! * **Spawning is non-blocking.** [`AgentRegistry::register`] records a child
//!   the moment it starts so the parent's `spawn` tool can return immediately.
//!   No caller holds a concurrency slot while awaiting a child, so the root's
//!   own work can never be starved by its children.
//! * **A completion never interrupts.** Notices travel on their own queue, not
//!   through steering. Steering never cancels an in-flight tool call either;
//!   it is delivered only after the parent's current step finishes, so a child
//!   finishing must never disturb that work.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::journal::AgentJournal;
use crate::message::Conversation;
use crate::policy::Mode;
use crate::provider::{ReasoningEffort, ReasoningProfile};
use crate::task::TaskId;
use crate::usage::Usage;

/// Identifier of one agent in a session tree.
///
/// The root is always `root`; children are `a1`, `a2`, … numbered per session so
/// a resumed session keeps referring to the same agents.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AgentId(String);

impl AgentId {
    pub fn root() -> Self {
        Self("root".to_owned())
    }

    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_root(&self) -> bool {
        self.0 == "root"
    }

    /// The allocation number of a child id such as `a7`, or `None` for any id
    /// the registry did not allocate.
    pub fn sequence(&self) -> Option<u64> {
        let digits = self.0.strip_prefix('a')?;

        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }

        digits.parse().ok()
    }
}

impl Default for AgentId {
    fn default() -> Self {
        Self::root()
    }
}

impl fmt::Display for AgentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for AgentId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl From<String> for AgentId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

/// Whether a child shares the parent's working tree or gets its own worktree.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Isolation {
    /// Edit the real tree. The default: a read-only child gains nothing from a
    /// worktree and loses the warm build cache.
    #[default]
    Shared,
    /// A Git worktree based on `HEAD`, so concurrent writers cannot corrupt the
    /// parent's tree.
    Worktree,
}

impl Isolation {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "shared" | "none" => Some(Self::Shared),
            "worktree" | "isolated" => Some(Self::Worktree),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Worktree => "worktree",
        }
    }
}

/// A Git worktree handed to an isolated child.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Worktree {
    /// Absolute path of the working tree.
    pub path: std::path::PathBuf,
    /// Branch created for this child, or `None` for a detached checkout.
    #[serde(default)]
    pub branch: Option<String>,
    /// Commit the worktree started from.
    #[serde(default)]
    pub base_commit: Option<String>,
    /// Parent paths Git ignores, such as build output, that this worktree does
    /// not contain either. Reported, never a reason to refuse the spawn.
    #[serde(default)]
    pub ignored_paths: Vec<String>,
}

impl Worktree {
    /// The command a person or the model can run to see the work.
    pub fn inspect_command(&self) -> String {
        format!("git -C {} diff", self.path.display())
    }
}

/// One `+name` or `-name` directive in a [`ToolSelection::Edit`] list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolEdit {
    /// The tool name the directive names, without its sign.
    pub tool: String,
    /// `true` for `+name`, `false` for `-name`.
    pub add: bool,
}

/// A configured `tools` list, parsed into the two ways it can combine.
///
/// A plain list replaces the list it is applied to; a signed list edits it.
/// One parser serves both role configuration and a `spawn_agents` entry, so the
/// same text can never be read two different ways.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolSelection {
    /// Exactly these tools, and nothing else.
    Replace(Vec<String>),
    /// The entries applied in order: `+name` adds to the list, `-name` removes
    /// from it.
    Edit(Vec<ToolEdit>),
}

impl ToolSelection {
    /// Read one configured list.
    ///
    /// All-plain entries replace the base; all-signed entries edit it. Mixing
    /// the two, a bare sign, an empty name, or directives that both add and
    /// remove the same name is refused instead of guessed: any reading of that
    /// list would silently pick one half and drop the other.
    pub fn parse(entries: &[String]) -> Result<Self, ToolSelectionError> {
        let trimmed = entries.iter().map(|entry| entry.trim()).collect::<Vec<_>>();
        let signed = trimmed
            .iter()
            .filter(|entry| sign_of(entry).is_some())
            .count();

        if signed > 0 && signed < trimmed.len() {
            return Err(ToolSelectionError::new(
                "a tools list mixes plain names and +/- edits; list either names or edits, not both",
            ));
        }

        if trimmed.iter().any(|entry| entry.is_empty()) {
            return Err(ToolSelectionError::new(
                "a tools list has an empty tool name; name a tool or leave `tools` out",
            ));
        }

        if signed == 0 {
            return Ok(Self::Replace(distinct(trimmed.iter().copied())));
        }

        let mut edits: Vec<ToolEdit> = Vec::new();

        for entry in &trimmed {
            let add = sign_of(entry).expect("every entry carries a sign here");
            let tool = entry[1..].trim();

            if tool.is_empty() {
                return Err(ToolSelectionError::new(format!(
                    "`{entry}` is a tools edit with no tool name"
                )));
            }

            if let Some(seen) = edits.iter().find(|edit| edit.tool == tool) {
                if seen.add != add {
                    return Err(ToolSelectionError::new(format!(
                        "a tools list names both `+{tool}` and `-{tool}`, so it contradicts itself"
                    )));
                }

                // A repeated directive says the same thing twice; keeping one
                // copy is the same list.
                continue;
            }

            edits.push(ToolEdit {
                tool: tool.to_owned(),
                add,
            });
        }

        Ok(Self::Edit(edits))
    }

    /// The names a child gets when this selection is applied to `base`.
    ///
    /// The result follows `eligible` order and contains nothing outside it, so
    /// a list can name a tool the parent lacks or the product always excludes
    /// without producing a child tool the parent never had. Removing a name
    /// that is not in `base` is a no-op.
    pub fn resolve(&self, base: &[String], eligible: &[String]) -> Vec<String> {
        let allowed = match self {
            Self::Replace(names) => names.iter().cloned().collect::<BTreeSet<_>>(),
            Self::Edit(edits) => {
                let mut allowed = base.iter().cloned().collect::<BTreeSet<_>>();

                for edit in edits {
                    if edit.add {
                        allowed.insert(edit.tool.clone());
                    } else {
                        allowed.remove(&edit.tool);
                    }
                }

                allowed
            }
        };

        eligible
            .iter()
            .filter(|name| allowed.contains(*name))
            .cloned()
            .collect()
    }

    /// The names this selection asks for, without their signs.
    ///
    /// Configuration diagnostics read this instead of the raw text, so a `+`
    /// entry is checked for a disabled or always-excluded tool exactly like a
    /// plain one. A removal adds nothing and is not listed.
    pub fn additions(&self) -> Vec<&str> {
        match self {
            Self::Replace(names) => names.iter().map(String::as_str).collect(),
            Self::Edit(edits) => edits
                .iter()
                .filter(|edit| edit.add)
                .map(|edit| edit.tool.as_str())
                .collect(),
        }
    }
}

/// Why a configured `tools` list could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ToolSelectionError {
    message: String,
}

impl ToolSelectionError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// The direction of one tools entry, or `None` for a plain name.
fn sign_of(entry: &str) -> Option<bool> {
    match entry.as_bytes().first() {
        Some(b'+') => Some(true),
        Some(b'-') => Some(false),
        _ => None,
    }
}

/// Keep the first occurrence of each name, in listed order.
fn distinct<'a>(names: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();

    for name in names {
        if !kept.iter().any(|existing| existing == name) {
            kept.push(name.to_owned());
        }
    }

    kept
}

/// Tools a child never receives, whatever its role or spawn entry asks for.
///
/// A child is single level by product decision and has no user channel, so these
/// are structurally absent. One list serves both the registry filter that
/// excludes them and the configuration warning that names them, so a tool can
/// never be warned about without being excluded, or the other way round.
pub const ALWAYS_EXCLUDED_CHILD_TOOLS: [&str; 5] = [
    "spawn_agents",
    "agent_wait",
    "agent_status",
    "ask_user_question",
    "present_plan",
];

/// One role dx ships when the resolved configuration does not define it.
///
/// The catalog is one source for the name, the one-line purpose the
/// `spawn_agents` schema and the documentation show, and the profile the
/// configuration installs, so an advertised built-in role is always a role that
/// exists.
pub struct BuiltinRole {
    /// Role name used in configuration and in `spawn_agents`.
    pub name: &'static str,
    /// One-line purpose for the tool schema and the documentation.
    pub purpose: &'static str,
    /// The role section of the child's system prompt.
    pub instructions: &'static str,
    /// Tools the role may use; `None` inherits every eligible parent tool.
    pub tools: Option<&'static [&'static str]>,
    /// Default isolation for the role.
    pub isolation: Isolation,
}

impl BuiltinRole {
    /// The profile a configuration gets for this name when it defines none.
    pub fn profile(&self) -> RoleProfile {
        RoleProfile {
            instructions: self.instructions.to_owned(),
            tools: self.tools.map(|names| {
                ToolSelection::Replace(names.iter().map(|name| (*name).to_owned()).collect())
            }),
            isolation: Some(self.isolation),
        }
    }
}

/// The roles dx ships, in the order the tool schema and the docs list them.
///
/// A role configured under the same name replaces the built-in in full; nothing
/// from here is merged into it. `implementer` defaults to a worktree because it
/// writes, and every specialist lists its tools explicitly so it cannot inherit
/// a writer's registry by accident.
pub const BUILTIN_ROLES: [BuiltinRole; 6] = [
    BuiltinRole {
        name: "general",
        purpose: "any task, with every tool you have",
        instructions: "",
        tools: None,
        isolation: Isolation::Shared,
    },
    BuiltinRole {
        name: "researcher",
        purpose: "explores the repository without editing it and reports paths, evidence, and uncertainties",
        instructions: "You explore the repository to answer a question. Do not modify sources: do \
                       not write files, edit files, or apply patches. Report the file paths you \
                       used, the evidence you found, and what you could not establish.",
        tools: Some(&["read_file", "bash", "recall", "skill"]),
        isolation: Isolation::Shared,
    },
    BuiltinRole {
        name: "reviewer",
        purpose: "reviews work without editing it and reports prioritized findings",
        instructions: "You review work without editing it. Report findings ordered by importance; \
                       for each one, give the file path and line, why it matters, and what coverage \
                       is missing.",
        tools: Some(&["read_file", "bash", "recall", "skill"]),
        isolation: Isolation::Shared,
    },
    BuiltinRole {
        name: "architect",
        purpose: "compares design options and recommends one without implementing it",
        instructions: "You compare design options and recommend one. Give the interfaces it \
                       needs, its tradeoffs, its risks, and how to roll it out. Do not implement \
                       it.",
        tools: Some(&["read_file", "bash", "recall", "skill"]),
        isolation: Isolation::Shared,
    },
    BuiltinRole {
        name: "verifier",
        purpose: "runs checks without editing sources and reports commands, results, and blockers",
        instructions: "You run the checks you were asked for without editing sources. Report each \
                       command, its result, and anything that blocked it.",
        tools: Some(&[
            "read_file",
            "bash",
            "recall",
            "skill",
            "process_list",
            "process_status",
            "process_output",
            "process_wait",
            "process_stop",
        ]),
        isolation: Isolation::Shared,
    },
    BuiltinRole {
        name: "implementer",
        purpose: "makes scoped edits in its own worktree and runs focused checks",
        instructions: "You make the scoped code changes you were asked for and run focused checks. \
                       Report what you changed and how it went. Do not commit unless you are asked \
                       to.",
        tools: Some(&[
            "read_file",
            "bash",
            "recall",
            "skill",
            "process_list",
            "process_status",
            "process_output",
            "process_wait",
            "process_stop",
            "write_file",
            "edit_file",
            "apply_patch",
        ]),
        isolation: Isolation::Worktree,
    },
];

/// A reusable description of a kind of child.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleProfile {
    /// Prepended to the child's system prompt.
    #[serde(default)]
    pub instructions: String,
    /// How this role's tools combine with the eligible parent tools.
    ///
    /// `None` inherits every eligible parent tool; `Some(Replace(vec![]))` is a
    /// child with no tools at all. The two are deliberately different values.
    #[serde(default)]
    pub tools: Option<ToolSelection>,
    /// Default isolation for this role.
    #[serde(default)]
    pub isolation: Option<Isolation>,
}

/// The model a child runs on, resolved before the child starts.
///
/// Every entry of a batch is resolved before the batch allocates an id, creates
/// a task or worktree, journals a spawn, or starts a child, so a selection that
/// cannot run leaves nothing behind. The values are pinned: switching the
/// parent's model later never rewrites a child that is already running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildProfile {
    /// Canonical route id the child's requests are billed to, or `None` when it
    /// inherits the parent's live route.
    pub route: Option<String>,
    /// The model id on that route, resolved from a pin or inherited.
    pub model: String,
    /// The context window this model runs with.
    pub context_limit: u64,
    /// The output budget that goes with that window.
    pub max_output_tokens: Option<u32>,
    pub supports_images: Option<bool>,
    pub supports_reasoning: Option<bool>,
    /// The reasoning level the child sends, already validated against
    /// [`Self::reasoning_profile`].
    pub reasoning_effort: ReasoningEffort,
    /// The levels the resolved model offers, so the child's own effort is read
    /// against the model it actually runs on.
    pub reasoning_profile: ReasoningProfile,
}

/// Everything needed to start one child, after validation.
///
/// The mode and the model profile are the values resolved at the moment the
/// spawn was requested, not the values the session started with. A child
/// snapshots them at launch: switching the parent's mode or model later never
/// rewrites a child already running, and a child started after a switch gets
/// the new settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnRequest {
    pub id: AgentId,
    pub role: String,
    /// The child's complete initial user message.
    pub prompt: String,
    /// An extra system-prompt section, appended after every inherited part.
    ///
    /// `None`, and a whitespace-only section, leave the system prompt exactly
    /// as the parent's mode prompt, the child identity, the role instructions,
    /// and the worktree notice built it.
    pub system_prompt: Option<String>,
    pub task: Option<TaskId>,
    pub isolation: Isolation,
    /// How this spawn's tools combine with the role's effective list.
    ///
    /// `None` keeps the role's list unchanged; `Some(Replace(vec![]))` starts a
    /// child with no tools at all.
    pub tools: Option<ToolSelection>,
    /// The model selection pinned for this child before it started.
    pub profile: ChildProfile,
    /// The parent's mode, which bounds the child whatever its role says.
    pub mode: Mode,
    /// The session whose journal, task graph, and child directory this spawn
    /// belongs to. Pinned by the spawner before the child task starts, so a
    /// session switch cannot split the spawn record from the child's own journal.
    pub session_id: String,
    /// Set when the child runs in its own worktree.
    pub worktree: Option<Worktree>,
}

/// Limits that bound the whole tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentLimits {
    /// Children running at once across the session.
    pub max_concurrent: usize,
    /// Children one root turn may start in total.
    pub max_spawns_per_turn: u32,
}

impl Default for AgentLimits {
    fn default() -> Self {
        Self {
            max_concurrent: 4,
            max_spawns_per_turn: 16,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildStatus {
    Running,
    /// The child's turn ended on its own.
    Completed,
    /// The child reported an error, or its turn failed.
    Failed,
    /// The child was cancelled before it finished.
    Cancelled,
}

impl ChildStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// The inverse of [`Self::as_str`]: exactly the word this build writes into
    /// an agent notice.
    ///
    /// Matching is byte for byte, with no trimming or case folding. The text
    /// comes from this renderer's own journal entry, so anything else was
    /// written by a different build: `None` lets the caller keep showing the
    /// word it found instead of relabelling or dropping the notice.
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "running" => Some(Self::Running),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub fn is_running(self) -> bool {
        self == Self::Running
    }
}

#[cfg(test)]
impl ChildStatus {
    /// Every variant, for the tables that have to cover the whole set.
    ///
    /// It is walked out of [`Self::next`] rather than written out by hand,
    /// because a hand-written list can quietly omit a new variant. `next` is an
    /// exhaustive match, so a new variant does not compile until it is placed in
    /// the chain, and the walk then stops building until this table has room
    /// for it.
    pub(crate) const ALL: [Self; 4] = Self::walk();

    /// The next variant in declaration order, or `None` at the end of the
    /// chain.
    ///
    /// Append a new variant before the `None` arm: the walk only reaches what
    /// the chain reaches.
    const fn next(self) -> Option<Self> {
        match self {
            Self::Running => Some(Self::Completed),
            Self::Completed => Some(Self::Failed),
            Self::Failed => Some(Self::Cancelled),
            Self::Cancelled => None,
        }
    }

    const fn walk() -> [Self; 4] {
        let mut all = [Self::Running; 4];
        let mut index = 0;
        let mut cursor = Some(Self::Running);

        while let Some(status) = cursor {
            assert!(
                index < all.len(),
                "ChildStatus::ALL has no room for a new variant"
            );

            all[index] = status;
            index += 1;
            cursor = status.next();
        }

        assert!(
            index == all.len(),
            "ChildStatus::ALL has a slot no variant fills"
        );

        all
    }
}

/// Escape free text so it cannot forge the closing tag of a notice envelope.
pub fn escape_inline(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());

    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            other => escaped.push(other),
        }
    }

    escaped
}

/// Inverse of [`escape_inline`]: turn a rendered notice field back into the
/// text a person should read.
///
/// `&amp;` is expanded last so `&amp;lt;` — an escaped ampersand followed by the
/// letters `lt` — comes back as `&lt;` instead of being read as `<`.
pub fn unescape_inline(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }

    let mut unescaped = String::with_capacity(text.len());
    let mut rest = text;

    while let Some(index) = rest.find('&') {
        unescaped.push_str(&rest[..index]);

        let tail = &rest[index..];

        if let Some(remainder) = tail.strip_prefix("&lt;") {
            unescaped.push('<');
            rest = remainder;
        } else if let Some(remainder) = tail.strip_prefix("&gt;") {
            unescaped.push('>');
            rest = remainder;
        } else if let Some(remainder) = tail.strip_prefix("&amp;") {
            unescaped.push('&');
            rest = remainder;
        } else {
            unescaped.push('&');
            rest = &tail[1..];
        }
    }

    unescaped.push_str(rest);
    unescaped
}

/// Longest child summary carried inside an agent notice, in bytes.
pub const AGENT_NOTICE_SUMMARY_BYTES: usize = 8_000;

/// What a finished child hands back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentReport {
    pub agent: AgentId,
    pub role: String,
    pub status: ChildStatus,
    /// The child's final assistant text, trimmed.
    pub summary: String,
    pub steps: u32,
    pub usage: Usage,
    pub task: Option<TaskId>,
    pub worktree: Option<Worktree>,
    /// Elapsed milliseconds from start to finish.
    pub elapsed_ms: u128,
}

impl AgentReport {
    /// The block a parent or a frontend prints for one finished child.
    pub fn render(&self) -> String {
        let mut lines = vec![format!(
            "{} ({}) {} after {} step{} in {} ms",
            self.agent,
            escape_inline(&self.role),
            self.status.as_str(),
            self.steps,
            if self.steps == 1 { "" } else { "s" },
            self.elapsed_ms,
        )];

        if let Some(task) = &self.task {
            lines.push(format!("task: {}", escape_inline(&task.to_string())));
        }

        if let Some(worktree) = &self.worktree {
            let branch = escape_inline(worktree.branch.as_deref().unwrap_or("(detached)"));

            lines.push(format!(
                "worktree: {} on branch {branch}",
                escape_inline(&worktree.path.display().to_string())
            ));
            lines.push(format!(
                "inspect: {}",
                escape_inline(&worktree.inspect_command())
            ));
        }

        if !self.usage.is_empty() {
            let input = self.usage.input_tokens.unwrap_or(0);
            let output = self.usage.output_tokens.unwrap_or(0);
            let mut line = format!("usage: {input} in / {output} out");

            if let Some(cost) = &self.usage.cost_usd {
                line.push_str(&format!(" • ${cost}"));
            }

            lines.push(line);
        }

        if !self.summary.is_empty() {
            lines.push(String::new());
            lines.push(escape_inline(&self.summary));
        }

        lines.join("\n")
    }
}

/// A notice the parent receives when a child stops.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentNotice {
    pub report: AgentReport,
}

impl AgentNotice {
    /// The conversation text carrying this notice.
    ///
    /// The marker is plain text because it travels through the provider like any
    /// other user message; resume parsing reads it back the same way it reads a
    /// skill load.
    pub fn render(&self) -> String {
        let mut report = self.report.clone();

        if report.summary.len() > AGENT_NOTICE_SUMMARY_BYTES {
            let mut limit = AGENT_NOTICE_SUMMARY_BYTES;

            while limit > 0 && !report.summary.is_char_boundary(limit) {
                limit -= 1;
            }

            report.summary.truncate(limit);
            report
                .summary
                .push_str("\n\n[summary truncated at 8000 bytes]");
        }

        format!(
            "<agent_notice agent=\"{}\" status=\"{}\">\n{}\n</agent_notice>\nThe agent above \
             stopped on its own. Nothing it produced was applied to your working tree.",
            self.report.agent,
            self.report.status.as_str(),
            report.render(),
        )
    }

    /// Whether a conversation message is an agent notice, and which agent it
    /// names.
    pub fn parse(text: &str) -> Option<AgentId> {
        let rest = text.strip_prefix("<agent_notice agent=\"")?;
        let (agent, _) = rest.split_once('"')?;

        Some(AgentId::new(agent))
    }
}

/// Per-agent completion queue, drained by that agent's loop at a safe boundary.
///
/// Cloning shares the queue. The registry holds one clone per parent; the parent
/// agent holds another.
#[derive(Debug, Clone, Default)]
pub struct NoticeQueue {
    inner: Arc<NoticeQueueInner>,
}

#[derive(Debug, Default)]
struct NoticeQueueInner {
    notices: Mutex<Vec<AgentNotice>>,
}

impl NoticeQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, notice: AgentNotice) {
        self.inner
            .notices
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(notice);
    }

    pub fn drain(&self) -> Vec<AgentNotice> {
        std::mem::take(
            &mut *self
                .inner
                .notices
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()),
        )
    }

    pub fn is_empty(&self) -> bool {
        self.inner
            .notices
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .is_empty()
    }
}

/// One running or finished child, as a frontend or a sibling tool sees it.
#[derive(Debug, Clone)]
pub struct ChildSnapshot {
    pub id: AgentId,
    pub role: String,
    pub task: Option<TaskId>,
    pub isolation: Isolation,
    pub worktree: Option<Worktree>,
    pub status: ChildStatus,
    pub elapsed: Duration,
    /// Steps the child has taken so far, from its own turn progress.
    pub steps: u32,
}

impl ChildSnapshot {
    /// One display line, stable enough for a status-line notice.
    pub fn line(&self) -> String {
        let elapsed = self.elapsed.as_secs();

        format!(
            "{} {}{} {}s",
            self.id,
            self.role,
            if self.worktree.is_some() {
                " (worktree)"
            } else {
                ""
            },
            elapsed,
        )
    }
}

#[derive(Debug)]
struct ChildEntry {
    request: SpawnRequest,
    status: ChildStatus,
    started: Instant,
    finished: Option<Instant>,
    steps: u32,
    cancel: CancellationToken,
    report: Option<AgentReport>,
}

#[derive(Debug, Default)]
struct RegistryInner {
    next: u64,
    children: BTreeMap<AgentId, ChildEntry>,
    spawns_this_turn: u32,
}

/// Session-wide tracking of child agents.
///
/// Cheap to clone: every clone shares one registry. The driver keeps one, the
/// spawning tool another, and a frontend reads snapshots from the same place.
#[derive(Debug, Clone)]
pub struct AgentRegistry {
    inner: Arc<Mutex<RegistryInner>>,
    limits: AgentLimits,
    notices: Arc<Mutex<BTreeMap<AgentId, NoticeQueue>>>,
    /// Bumped whenever a child finishes so waiters can wake without polling.
    version_tx: watch::Sender<u64>,
}

impl AgentRegistry {
    pub fn new(limits: AgentLimits) -> Self {
        let (version_tx, _) = watch::channel(0);

        Self {
            inner: Arc::new(Mutex::new(RegistryInner::default())),
            limits,
            notices: Arc::new(Mutex::new(BTreeMap::new())),
            version_tx,
        }
    }

    pub fn limits(&self) -> AgentLimits {
        self.limits
    }

    /// The completion queue for one agent, created on first use.
    pub fn notices_for(&self, agent: &AgentId) -> NoticeQueue {
        let mut notices = self
            .notices
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        notices.entry(agent.clone()).or_default().clone()
    }

    /// Allocate the next child id.
    pub fn allocate(&self) -> AgentId {
        self.allocate_after(&[])
    }

    /// Allocate the next child id, above every id in `taken`.
    ///
    /// `taken` names ids that already exist outside this registry: child
    /// journals and preserved worktrees or branches from an earlier run of the
    /// same session. The registry starts from zero in every process, so without
    /// them a resumed session would hand out `a1` again and append to that
    /// child's transcript. Allocation never moves backwards.
    pub fn allocate_after(&self, taken: &[AgentId]) -> AgentId {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        let highest = taken.iter().filter_map(AgentId::sequence).max();

        inner.next = inner.next.max(highest.unwrap_or(0)) + 1;

        AgentId::new(format!("a{}", inner.next))
    }

    /// Reset the per-turn spawn budget. Called by the driver when a root turn
    /// starts, because the limit is per turn, not per session.
    pub fn begin_turn(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        inner.spawns_this_turn = 0;
    }

    pub fn spawns_this_turn(&self) -> u32 {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .spawns_this_turn
    }

    pub fn running(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .children
            .values()
            .filter(|entry| entry.status.is_running())
            .count()
    }

    /// Why `additional` more children cannot start given the capacity already
    /// visible in `inner`, or `Ok(())` when they can.
    ///
    /// Takes an already-held guard so a caller that must also mutate the
    /// registry can check and act under one lock. Checking and then re-locking
    /// to insert would let two concurrent callers both pass.
    fn capacity_error(
        limits: &AgentLimits,
        inner: &RegistryInner,
        additional: usize,
    ) -> Result<(), String> {
        let running = inner
            .children
            .values()
            .filter(|entry| entry.status.is_running())
            .count();
        let room = limits.max_concurrent.saturating_sub(running);

        if additional > room {
            return Err(format!(
                "{} child agent(s) already running; {} of {} slots are free and {} were requested. \
                 Wait with agent_wait for some to finish",
                running, room, limits.max_concurrent, additional
            ));
        }

        let used = inner.spawns_this_turn;

        if used + additional as u32 > limits.max_spawns_per_turn {
            return Err(format!(
                "this turn has started {used} of {} allowed child agents; {} more were requested. \
                 The budget resets at the next turn",
                limits.max_spawns_per_turn, additional
            ));
        }

        Ok(())
    }

    /// Why one more child cannot start now, or `Ok(())` when it can.
    ///
    /// Separate from [`Self::register`] so the tool can refuse a whole batch
    /// before starting any of it. [`Self::register`] re-checks capacity for its
    /// own child while holding the registry lock it inserts under, so a caller
    /// cannot rely on this answer alone to guarantee the next spawn succeeds.
    pub fn check_capacity(&self, additional: usize) -> Result<(), String> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        Self::capacity_error(&self.limits, &inner, additional)
    }

    /// Record a child that is about to run and return its cancel token.
    ///
    /// The capacity check and the insert share one lock, so concurrent spawns
    /// can never both pass the check and overshoot a limit.
    pub fn register(&self, request: SpawnRequest) -> Result<CancellationToken, String> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        Self::capacity_error(&self.limits, &inner, 1)?;

        let cancel = CancellationToken::new();
        let id = request.id.clone();

        inner.spawns_this_turn += 1;
        inner.children.insert(
            id,
            ChildEntry {
                request,
                status: ChildStatus::Running,
                started: Instant::now(),
                finished: None,
                steps: 0,
                cancel: cancel.clone(),
                report: None,
            },
        );

        Ok(cancel)
    }

    /// Cancel every child and forget it.
    ///
    /// Called when the session changes. The registry is shared for the life of
    /// the process, so entries left behind would keep publishing status into the
    /// new session and let a finished child reach its graph.
    pub fn abandon_all(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        for entry in inner.children.values() {
            entry.cancel.cancel();
        }

        inner.children.clear();

        // The notice queues are shared with the abandoned agents, so draining
        // and dropping the registry's clones is the only way to prevent a stale
        // report from being journaled into the next session.
        let mut notices = self
            .notices
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        for queue in notices.values() {
            queue.drain();
        }

        notices.clear();
    }

    /// Note how many steps a child has taken, for status display.
    pub fn set_steps(&self, agent: &AgentId, steps: u32) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        if let Some(entry) = inner.children.get_mut(agent) {
            entry.steps = steps;
        }
    }

    /// The cancel token of one child, for a frontend that stops it directly.
    pub fn cancel_token(&self, agent: &AgentId) -> Option<CancellationToken> {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .children
            .get(agent)
            .map(|entry| entry.cancel.clone())
    }

    /// Cancel every running child.
    ///
    /// The token is cancelled immediately; a status stays `Running` until the
    /// child's own turn observes the cancellation and reports. Returns the
    /// number of children that were still running.
    pub fn cancel_all(&self) -> usize {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut cancelled = 0;

        for entry in inner.children.values() {
            if entry.status.is_running() && !entry.cancel.is_cancelled() {
                entry.cancel.cancel();
                cancelled += 1;
            }
        }

        cancelled
    }

    /// Mark a child finished, publish its report, and notify its parent.
    ///
    /// Returns the rendered notice text so a caller that also journals the
    /// parent's conversation can stay in step with what the loop will deliver.
    pub fn finish(&self, report: AgentReport, parent: &AgentId) -> AgentNotice {
        let notice = AgentNotice {
            report: report.clone(),
        };

        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());

            if let Some(entry) = inner.children.get_mut(&report.agent) {
                if let Some(existing) = &entry.report {
                    return AgentNotice {
                        report: existing.clone(),
                    };
                }

                entry.status = report.status;
                entry.finished = Some(Instant::now());
                entry.steps = report.steps;
                entry.report = Some(report.clone());

                // Published and queued under the same guard: an `agent_wait`
                // that sees the finished report must not be able to drain an
                // empty notice queue and then be handed the same report again
                // by the wake turn. Lock order stays inner -> notices.
                self.notices_for(parent).push(notice.clone());

                // Wake anyone in `agent_wait` without polling. An abandoned
                // child is no longer registered and must not repopulate the
                // queue or wake the new session.
                self.version_tx.send_modify(|version| *version += 1);
            }
        }

        notice
    }

    /// Drop the notices whose reports were returned to the model, keeping the
    /// rest queued for the next turn.
    ///
    /// `agent_wait` calls this after returning reports: the model has the
    /// content, so a notice for the same report must not spend another turn.
    pub fn consume_notices(&self, parent: &AgentId, returned: &[AgentId]) {
        let queue = self.notices_for(parent);
        let notices = queue.drain();
        let mut kept = Vec::new();

        for notice in notices {
            if !returned.contains(&notice.report.agent) {
                kept.push(notice);
            }
        }

        for notice in kept {
            queue.push(notice);
        }
    }

    /// The report of a finished child.
    pub fn report(&self, agent: &AgentId) -> Option<AgentReport> {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .children
            .get(agent)
            .and_then(|entry| entry.report.clone())
    }

    /// Reports for `agents`, or for every finished child when `agents` is empty.
    pub fn reports(&self, agents: &[AgentId]) -> Vec<AgentReport> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        inner
            .children
            .values()
            .filter(|entry| {
                agents.is_empty() || agents.iter().any(|wanted| wanted == &entry.request.id)
            })
            .filter_map(|entry| entry.report.clone())
            .collect()
    }

    /// Ids that are still running, out of `agents` (or all children when empty).
    pub fn still_running(&self, agents: &[AgentId]) -> Vec<AgentId> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        inner
            .children
            .values()
            .filter(|entry| {
                agents.is_empty() || agents.iter().any(|wanted| wanted == &entry.request.id)
            })
            .filter(|entry| entry.status.is_running())
            .map(|entry| entry.request.id.clone())
            .collect()
    }

    pub fn snapshots(&self) -> Vec<ChildSnapshot> {
        self.snapshots_of(&[])
    }

    pub fn snapshots_of(&self, agents: &[AgentId]) -> Vec<ChildSnapshot> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let now = Instant::now();

        inner
            .children
            .values()
            .filter(|entry| {
                agents.is_empty() || agents.iter().any(|wanted| wanted == &entry.request.id)
            })
            .map(|entry| ChildSnapshot {
                id: entry.request.id.clone(),
                role: entry.request.role.clone(),
                task: entry.request.task.clone(),
                isolation: entry.request.isolation,
                worktree: entry.request.worktree.clone(),
                status: entry.status,
                elapsed: entry
                    .finished
                    .unwrap_or(now)
                    .saturating_duration_since(entry.started),
                steps: entry.steps,
            })
            .collect()
    }

    /// Whether no child has ever been started in this session.
    pub fn is_empty(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .children
            .is_empty()
    }

    /// A footer summary such as `2 agents running`, or `None` when idle.
    pub fn summary(&self) -> Option<String> {
        let running = self.running();

        if running == 0 {
            return None;
        }

        Some(format!(
            "{running} agent{} running",
            if running == 1 { "" } else { "s" }
        ))
    }

    /// Wait until one of `agents` finishes, or the timeout elapses.
    ///
    /// Empty `agents` means any child. Returns `true` when nothing in the wanted
    /// set is still running. Uses a watch channel rather than `Notify` so a
    /// finish that lands between the caller's check and its wait is never
    /// missed; a finish outside the wanted set re-checks and keeps waiting.
    pub async fn wait_for_change(&self, agents: &[AgentId], timeout: Option<Duration>) -> bool {
        // Subscribe before checking, so a finish that lands between the check and
        // the wait still marks the receiver as changed instead of being missed.
        let mut version = self.version_tx.subscribe();

        if self.still_running(agents).is_empty() {
            return true;
        }

        let changed = async {
            loop {
                if version.changed().await.is_err() {
                    return;
                }

                if self.still_running(agents).is_empty() {
                    return;
                }
            }
        };

        match timeout {
            Some(limit) => tokio::time::timeout(limit, changed).await.is_ok(),
            None => {
                changed.await;

                true
            }
        }
    }
}

/// A child agent ready to run. Built by a [`ChildFactory`].
pub struct ChildAgent {
    pub agent: crate::agent::Agent,
    pub conversation: Conversation,
    pub journal: Arc<dyn AgentJournal>,
    /// Usage reported by the child's own requests, for its report.
    pub usage: Arc<Mutex<Usage>>,
}

impl fmt::Debug for ChildAgent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChildAgent")
            .field("model", &self.agent.model())
            .field("messages", &self.conversation.len())
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SpawnError {
    #[error("cannot start agent `{agent}`: {message}")]
    Refused { agent: String, message: String },
}

/// Builds the concrete child agent for one [`SpawnRequest`].
///
/// Implemented by the composition root, which owns the provider, the tool
/// registry, and the sandbox. Keeping it a trait means core can run a whole
/// tree of agents in tests without a network or a filesystem.
#[async_trait::async_trait]
pub trait ChildFactory: Send + Sync {
    async fn build(&self, request: &SpawnRequest) -> Result<ChildAgent, SpawnError>;
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};

    use super::{
        AGENT_NOTICE_SUMMARY_BYTES, AgentId, AgentLimits, AgentNotice, AgentRegistry, AgentReport,
        ChildProfile, ChildStatus, Isolation, Mode, NoticeQueue, ReasoningEffort, ReasoningProfile,
        SpawnRequest, ToolEdit, ToolSelection, Worktree, escape_inline, unescape_inline,
    };
    use crate::task::TaskId;
    use crate::usage::Usage;

    fn request(id: &str) -> SpawnRequest {
        SpawnRequest {
            id: AgentId::new(id),
            role: "researcher".to_owned(),
            prompt: "look around".to_owned(),
            system_prompt: None,
            task: Some(TaskId::new("task-1")),
            isolation: Isolation::Shared,
            tools: None,
            profile: ChildProfile {
                route: None,
                model: "test/model".to_owned(),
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
        }
    }

    fn report(id: &str, status: ChildStatus) -> AgentReport {
        AgentReport {
            agent: AgentId::new(id),
            role: "researcher".to_owned(),
            status,
            summary: "found three call sites".to_owned(),
            steps: 4,
            usage: Usage {
                input_tokens: Some(120),
                output_tokens: Some(30),
                ..Usage::default()
            },
            task: Some(TaskId::new("task-1")),
            worktree: None,
            elapsed_ms: 1_500,
        }
    }

    #[test]
    fn ids_are_allocated_in_order_and_never_reused() {
        let registry = AgentRegistry::new(AgentLimits::default());

        assert_eq!(registry.allocate().as_str(), "a1");
        assert_eq!(registry.allocate().as_str(), "a2");
        assert_eq!(registry.allocate().as_str(), "a3");
    }

    #[test]
    fn allocation_skips_every_id_that_already_exists_elsewhere() {
        let registry = AgentRegistry::new(AgentLimits::default());
        let taken = ["a2", "a10", "notes", "a", "a3x", "root"]
            .into_iter()
            .map(AgentId::new)
            .collect::<Vec<_>>();

        // Unrelated names cannot lower or raise the mark; the highest child id
        // does.
        assert_eq!(registry.allocate_after(&taken).as_str(), "a11");
        assert_eq!(registry.allocate().as_str(), "a12");

        // An older, smaller set never moves allocation backwards.
        assert_eq!(
            registry.allocate_after(&[AgentId::new("a1")]).as_str(),
            "a13"
        );
    }

    #[test]
    fn the_root_id_is_distinct_from_every_child() {
        assert!(AgentId::root().is_root());
        assert_ne!(AgentId::root(), AgentId::new("a1"));
        assert!(!AgentId::new("a1").is_root());
    }

    fn entries(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn a_tools_list_is_parsed_as_a_replacement_or_an_edit() {
        let cases = [
            (
                entries(&["read_file", "bash"]),
                ToolSelection::Replace(entries(&["read_file", "bash"])),
            ),
            (entries(&[]), ToolSelection::Replace(Vec::new())),
            (
                entries(&["+bash", "-recall"]),
                ToolSelection::Edit(vec![
                    ToolEdit {
                        tool: "bash".to_owned(),
                        add: true,
                    },
                    ToolEdit {
                        tool: "recall".to_owned(),
                        add: false,
                    },
                ]),
            ),
        ];

        for (entries, want) in cases {
            assert_eq!(ToolSelection::parse(&entries), Ok(want), "{entries:?}");
        }
    }

    #[test]
    fn a_malformed_tools_list_names_what_is_wrong() {
        let cases = [
            (entries(&["read_file", "-bash"]), "mixes"),
            (entries(&[""]), "empty"),
            (entries(&["   "]), "empty"),
            (entries(&["+"]), "no tool name"),
            (entries(&[" - "]), "no tool name"),
            (entries(&["+bash", "-bash"]), "both"),
        ];

        for (entries, fragment) in cases {
            let error = ToolSelection::parse(&entries).expect_err("refused");

            assert!(error.to_string().contains(fragment), "{entries:?}: {error}");
        }
    }

    #[test]
    fn a_repeated_tools_edit_is_idempotent() {
        let once = ToolSelection::parse(&entries(&["+bash", "-recall"])).expect("parsed");
        let twice = ToolSelection::parse(&entries(&["+bash", "-recall", "+bash"])).expect("parsed");
        let eligible = entries(&["bash", "read_file", "recall"]);

        assert_eq!(once, twice);
        assert_eq!(
            once.resolve(&eligible, &eligible),
            twice.resolve(&eligible, &eligible)
        );
    }

    #[test]
    fn a_plain_tools_list_replaces_the_base_and_keeps_only_eligible_names() {
        let eligible = entries(&["bash", "read_file", "write_file"]);
        let replacement =
            ToolSelection::parse(&entries(&["write_file", "web_search", "write_file"]))
                .expect("parsed");

        assert_eq!(
            replacement.resolve(&eligible, &eligible),
            entries(&["write_file"])
        );
    }

    #[test]
    fn a_signed_tools_list_edits_the_base_it_is_applied_to() {
        let eligible = entries(&["bash", "read_file", "write_file"]);
        let edit = ToolSelection::parse(&entries(&["+write_file", "-bash"])).expect("parsed");

        // A role applies its edit to the eligible parent list; a spawn applies
        // the same edit to the role's effective list.
        assert_eq!(
            edit.resolve(&eligible, &eligible),
            entries(&["read_file", "write_file"])
        );
        assert_eq!(
            edit.resolve(&entries(&["read_file"]), &eligible),
            entries(&["read_file", "write_file"])
        );
    }

    #[test]
    fn a_tools_edit_can_never_add_a_name_the_parent_does_not_offer() {
        let eligible = entries(&["bash", "read_file"]);
        let edit =
            ToolSelection::parse(&entries(&["+spawn_agents", "+web_search"])).expect("parsed");
        let removal = ToolSelection::parse(&entries(&["-web_search"])).expect("parsed");

        assert_eq!(edit.resolve(&eligible, &eligible), eligible);
        assert_eq!(
            removal.resolve(&eligible, &eligible),
            eligible,
            "removing a name the child never had changes nothing"
        );
    }

    #[test]
    fn registering_a_child_records_it_as_running() {
        let registry = AgentRegistry::new(AgentLimits::default());

        registry.register(request("a1")).expect("registered");

        assert_eq!(registry.running(), 1);
        assert_eq!(registry.summary().as_deref(), Some("1 agent running"));

        let snapshots = registry.snapshots();

        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].status, ChildStatus::Running);
        assert_eq!(snapshots[0].role, "researcher");
        assert_eq!(
            snapshots[0].task.as_ref().map(TaskId::as_str),
            Some("task-1")
        );
    }

    #[test]
    fn the_concurrency_limit_refuses_a_batch_that_does_not_fit() {
        let registry = AgentRegistry::new(AgentLimits {
            max_concurrent: 2,
            ..AgentLimits::default()
        });

        registry.register(request("a1")).expect("first");

        assert!(registry.check_capacity(1).is_ok());

        let error = registry.check_capacity(2).expect_err("no room");

        assert!(
            error.contains("1 child agent(s) already running"),
            "{error}"
        );
        assert!(error.contains("1 of 2 slots are free"), "{error}");
    }

    #[test]
    fn the_per_turn_budget_refuses_more_spawns_and_resets_at_the_next_turn() {
        let registry = AgentRegistry::new(AgentLimits {
            max_spawns_per_turn: 2,
            max_concurrent: 8,
        });

        for id in ["a1", "a2"] {
            registry.register(request(id)).expect("spawned");
        }

        let error = registry.check_capacity(1).expect_err("budget spent");

        assert!(error.contains("2 of 2 allowed child agents"), "{error}");

        registry.begin_turn();

        assert_eq!(registry.spawns_this_turn(), 0);
        assert!(registry.check_capacity(1).is_ok());
    }

    /// Threads racing on one registry, each asking to register a distinct id.
    ///
    /// Every thread waits on the same barrier, so all of their capacity checks
    /// overlap and a check-then-act window shows up as extra accepted spawns.
    /// Returns how many registrations succeeded.
    fn register_concurrently(registry: &AgentRegistry, threads: usize) -> usize {
        let barrier = Arc::new(Barrier::new(threads));

        let handles = (0..threads)
            .map(|index| {
                let registry = registry.clone();
                let barrier = Arc::clone(&barrier);

                std::thread::spawn(move || {
                    barrier.wait();

                    registry.register(request(&format!("a{index}"))).is_ok()
                })
            })
            .collect::<Vec<_>>();

        handles
            .into_iter()
            .map(|handle| handle.join().expect("thread joined"))
            .filter(|accepted| *accepted)
            .count()
    }

    /// One round of the race can lose by luck, so each limit is exercised on
    /// many fresh registries.
    const RACE_ROUNDS: usize = 50;

    /// Registering checks capacity and inserts under one lock. A burst of
    /// concurrent spawns therefore cannot talk itself past the limit.
    #[test]
    fn concurrent_registrations_cannot_overshoot_the_concurrency_limit() {
        for round in 0..RACE_ROUNDS {
            let registry = AgentRegistry::new(AgentLimits {
                max_concurrent: 1,
                max_spawns_per_turn: 64,
            });

            let accepted = register_concurrently(&registry, 16);

            assert_eq!(
                accepted, 1,
                "round {round}: {accepted} of 16 concurrent spawns were accepted into one slot"
            );
            assert_eq!(
                registry.running(),
                1,
                "round {round}: the registry tracks more running children than the limit"
            );
        }
    }

    #[test]
    fn concurrent_registrations_cannot_overshoot_the_per_turn_budget() {
        for round in 0..RACE_ROUNDS {
            let registry = AgentRegistry::new(AgentLimits {
                max_concurrent: 64,
                max_spawns_per_turn: 1,
            });

            let accepted = register_concurrently(&registry, 16);

            assert_eq!(
                accepted, 1,
                "round {round}: {accepted} of 16 concurrent spawns were accepted with a budget of 1"
            );
            assert_eq!(
                registry.spawns_this_turn(),
                1,
                "round {round}: the per-turn counter passed the budget"
            );
        }
    }

    #[test]
    fn finishing_twice_queues_one_notice_and_keeps_the_first_report() {
        let registry = AgentRegistry::new(AgentLimits::default());
        let parent = AgentId::root();

        registry.register(request("a1")).expect("registered");

        let first = registry.finish(report("a1", ChildStatus::Completed), &parent);
        let second = registry.finish(report("a1", ChildStatus::Cancelled), &parent);

        assert_eq!(second.report.status, ChildStatus::Completed);
        assert_eq!(second.report, first.report);
        assert_eq!(registry.notices_for(&parent).drain().len(), 1);
        assert_eq!(
            registry.report(&AgentId::new("a1")).expect("report").status,
            ChildStatus::Completed
        );
    }

    #[test]
    fn finishing_publishes_a_report_and_a_notice_to_the_parent() {
        let registry = AgentRegistry::new(AgentLimits::default());
        let parent = AgentId::root();

        registry.register(request("a1")).expect("registered");

        let notice = registry.finish(report("a1", ChildStatus::Completed), &parent);

        assert_eq!(registry.running(), 0);
        assert!(!registry.is_empty(), "the entry is kept for its report");

        let published = registry.report(&AgentId::new("a1")).expect("report");

        assert_eq!(published.status, ChildStatus::Completed);
        assert_eq!(published.steps, 4);
        assert!(notice.report.summary.contains("three call sites"));

        let queued = registry.notices_for(&parent).drain();

        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].report.agent, AgentId::new("a1"));
    }

    #[test]
    fn consuming_a_returned_report_keeps_only_the_unread_notices() {
        let registry = AgentRegistry::new(AgentLimits::default());
        let parent = AgentId::root();

        registry.register(request("a1")).expect("first");
        registry.register(request("a2")).expect("second");
        registry.finish(report("a1", ChildStatus::Completed), &parent);
        registry.finish(report("a2", ChildStatus::Completed), &parent);

        registry.consume_notices(&parent, &[AgentId::new("a1")]);

        let queued = registry.notices_for(&parent).drain();

        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].report.agent, AgentId::new("a2"));
    }

    #[test]
    fn reports_and_running_ids_can_be_filtered() {
        let registry = AgentRegistry::new(AgentLimits::default());

        registry.register(request("a1")).expect("first");
        registry.register(request("a2")).expect("second");
        registry.finish(report("a1", ChildStatus::Completed), &AgentId::root());

        let a2 = AgentId::new("a2");

        assert_eq!(registry.still_running(&[]), vec![a2.clone()]);
        assert!(registry.still_running(&[AgentId::new("a1")]).is_empty());

        let only_a1 = registry.reports(&[AgentId::new("a1")]);

        assert_eq!(only_a1.len(), 1);
        assert_eq!(registry.reports(&[]).len(), 1);
    }

    #[test]
    fn cancelling_all_stops_every_running_child_once() {
        let registry = AgentRegistry::new(AgentLimits::default());

        registry.register(request("a1")).expect("first");
        registry.register(request("a2")).expect("second");
        registry.finish(report("a1", ChildStatus::Completed), &AgentId::root());

        let token = registry.cancel_token(&AgentId::new("a2")).expect("token");

        assert!(!token.is_cancelled());
        assert_eq!(registry.cancel_all(), 1, "only the running child counts");
        assert!(token.is_cancelled());
        assert_eq!(registry.cancel_all(), 0, "a second call is a no-op");
    }

    #[test]
    fn steps_are_recorded_for_status_display() {
        let registry = AgentRegistry::new(AgentLimits::default());

        registry.register(request("a1")).expect("registered");
        registry.set_steps(&AgentId::new("a1"), 7);

        assert_eq!(registry.snapshots()[0].steps, 7);

        registry.set_steps(&AgentId::new("nope"), 3);
    }

    #[test]
    fn a_status_word_parses_back_to_the_variant_that_wrote_it() {
        for status in ChildStatus::ALL {
            assert_eq!(ChildStatus::parse(status.as_str()), Some(status));
        }

        // Anything else is a word from another build, not an approximate match.
        for text in ["", "Completed", " completed", "timed_out"] {
            assert_eq!(ChildStatus::parse(text), None, "{text:?}");
        }
    }

    #[test]
    fn a_notice_renders_a_marker_a_frontend_can_find() {
        let notice = AgentNotice {
            report: AgentReport {
                worktree: Some(Worktree {
                    path: "/state/dx/worktrees/s1/a1".into(),
                    branch: Some("dx/s1/a1".to_owned()),
                    base_commit: Some("abc1234".to_owned()),
                    ignored_paths: Vec::new(),
                }),
                ..report("a1", ChildStatus::Completed)
            },
        };

        let text = notice.render();

        assert!(text.starts_with("<agent_notice agent=\"a1\" status=\"completed\">"));
        assert!(text.contains("worktree: /state/dx/worktrees/s1/a1"));
        assert!(text.contains("on branch dx/s1/a1"));
        assert!(text.contains("inspect: git -C /state/dx/worktrees/s1/a1 diff"));
        assert!(
            !text.contains("diff abc1234"),
            "the branch is named separately; inspect does not invent a revision"
        );
        assert!(text.contains("usage: 120 in / 30 out"), "{text}");
        assert!(text.contains("found three call sites"));
        assert!(
            text.contains("nothing it produced was applied")
                || text.contains("Nothing it produced was applied")
        );
        assert!(text.ends_with("</agent_notice>") || text.contains("</agent_notice>"));

        assert_eq!(AgentNotice::parse(&text), Some(AgentId::new("a1")));
        assert!(AgentNotice::parse("just some text").is_none());
    }

    #[test]
    fn a_notice_queue_shares_state_between_clones() {
        let queue = NoticeQueue::new();
        let clone = queue.clone();

        assert!(queue.is_empty());

        clone.push(AgentNotice {
            report: report("a1", ChildStatus::Completed),
        });

        assert!(!queue.is_empty());
        assert_eq!(queue.drain().len(), 1);
        assert!(queue.is_empty(), "draining empties the queue");
    }

    #[tokio::test]
    async fn waiting_on_an_empty_registry_returns_at_once() {
        let registry = AgentRegistry::new(AgentLimits::default());

        assert!(registry.wait_for_change(&[], None).await);
    }

    /// A session switch cancels the children it abandons and forgets them, so
    /// none of them can publish into the next session.
    #[test]
    fn abandoning_a_session_cancels_and_forgets_every_child() {
        let registry = AgentRegistry::new(AgentLimits::default());
        let first = registry.register(request("a1")).expect("registered");
        let second = registry.register(request("a2")).expect("registered");

        assert_eq!(registry.still_running(&[]).len(), 2);

        registry.abandon_all();

        assert!(first.is_cancelled(), "the abandoned child kept its token");
        assert!(second.is_cancelled(), "the abandoned child kept its token");
        assert!(
            registry.still_running(&[]).is_empty(),
            "an abandoned child stayed in the registry: {:?}",
            registry.still_running(&[])
        );
        assert!(
            registry.reports(&[]).is_empty(),
            "an abandoned child kept a report: {:?}",
            registry.reports(&[])
        );
    }

    #[test]
    fn abandoning_a_session_drains_notices_and_a_late_finish_does_not_requeue() {
        let registry = AgentRegistry::new(AgentLimits::default());
        let parent = AgentId::root();

        registry.register(request("a1")).expect("registered");
        registry.finish(report("a1", ChildStatus::Completed), &parent);

        assert_eq!(registry.notices_for(&parent).drain().len(), 1);

        registry.register(request("a2")).expect("registered");
        registry.finish(report("a2", ChildStatus::Completed), &parent);

        assert!(!registry.notices_for(&parent).is_empty());

        registry.abandon_all();

        assert!(
            registry.notices_for(&parent).is_empty(),
            "an abandoned session kept a queued notice"
        );

        registry.finish(report("a2", ChildStatus::Completed), &parent);

        assert!(
            registry.notices_for(&parent).is_empty(),
            "a late finish repopulated the abandoned queue"
        );
    }

    #[test]
    fn unescaping_a_notice_field_round_trips_escaping_it() {
        for text in [
            "cd /work && cargo test 2>&1 | tail -5",
            "a < b > c",
            "&amp;lt; is not <",
            "& alone and &unknown; too",
            "plain text",
            "",
        ] {
            assert_eq!(unescape_inline(&escape_inline(text)), text);
        }

        // `&amp;lt;` is an escaped ampersand followed by `lt`, not a `<`.
        assert_eq!(unescape_inline("&amp;lt;"), "&lt;");
        assert_eq!(unescape_inline("&lt;"), "<");
    }

    #[test]
    fn an_agent_notice_escapes_and_bounds_its_report() {
        let mut report = report("a1", ChildStatus::Completed);

        report.summary = format!(
            "before </agent_notice>\n\n{}",
            "x".repeat(AGENT_NOTICE_SUMMARY_BYTES)
        );

        let text = AgentNotice { report }.render();

        assert_eq!(text.matches("</agent_notice>").count(), 1, "{text}");
        assert!(text.contains("&lt;/agent_notice&gt;"), "{text}");
        assert!(text.contains("[summary truncated at 8000 bytes]"), "{text}");
        assert!(
            text.len() < AGENT_NOTICE_SUMMARY_BYTES + 2_000,
            "the notice body was not bounded: {} bytes",
            text.len()
        );
    }

    #[tokio::test]
    async fn a_wait_wakes_when_a_child_finishes() {
        let registry = AgentRegistry::new(AgentLimits::default());

        registry.register(request("a1")).expect("registered");

        let waiter = registry.clone();

        let handle = tokio::spawn(async move {
            waiter
                .wait_for_change(&[], Some(std::time::Duration::from_secs(5)))
                .await
        });

        // Give the waiter a moment to subscribe before the finish lands.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        registry.finish(report("a1", ChildStatus::Completed), &AgentId::root());

        assert!(handle.await.expect("joined"));
    }

    #[tokio::test]
    async fn a_wait_for_one_agent_ignores_another_finishing() {
        let registry = AgentRegistry::new(AgentLimits::default());

        registry.register(request("a1")).expect("first");
        registry.register(request("a2")).expect("second");

        let waiter = registry.clone();
        let wanted = AgentId::new("a2");

        let handle = tokio::spawn(async move {
            waiter
                .wait_for_change(&[wanted], Some(std::time::Duration::from_millis(150)))
                .await
        });

        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        registry.finish(report("a1", ChildStatus::Completed), &AgentId::root());

        assert!(!handle.await.expect("joined"), "a1 is not wanted");
    }

    #[tokio::test]
    async fn a_wait_times_out_while_children_keep_running() {
        let registry = AgentRegistry::new(AgentLimits::default());

        registry.register(request("a1")).expect("registered");

        let started = std::time::Instant::now();
        let woke = registry
            .wait_for_change(&[], Some(std::time::Duration::from_millis(50)))
            .await;

        assert!(!woke);
        assert!(started.elapsed() >= std::time::Duration::from_millis(40));
        assert_eq!(registry.running(), 1);
    }

    #[test]
    fn isolation_spellings_are_accepted() {
        assert_eq!(Isolation::parse("shared"), Some(Isolation::Shared));
        assert_eq!(Isolation::parse("none"), Some(Isolation::Shared));
        assert_eq!(Isolation::parse("worktree"), Some(Isolation::Worktree));
        assert_eq!(Isolation::parse("isolated"), Some(Isolation::Worktree));
        assert_eq!(Isolation::parse("maybe"), None);
        assert_eq!(Isolation::default(), Isolation::Shared);
    }

    #[test]
    fn a_snapshot_line_names_the_agent_role_and_elapsed_seconds() {
        let snapshot = super::ChildSnapshot {
            id: AgentId::new("a1"),
            role: "tester".to_owned(),
            task: None,
            isolation: Isolation::Worktree,
            worktree: None,
            status: ChildStatus::Running,
            elapsed: std::time::Duration::from_secs(12),
            steps: 3,
        };

        assert_eq!(snapshot.line(), "a1 tester 12s");
    }
}
