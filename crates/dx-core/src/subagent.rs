//! Member identity, limits, registry, and the notice queue.
//!
//! A member is an ordinary [`crate::agent::Agent`] with its own model context,
//! its own conversation, and its own journal, kept alive between turns. Nothing
//! here changes how one turn runs: this module decides who may be spawned, hands
//! out ids and names, holds each member's command channel, and queues a wake
//! until a concurrency slot is free.
//!
//! Three properties matter and are deliberately structural rather than
//! documented-only:
//!
//! * **Spawning is non-blocking.** [`AgentRegistry::register`] records a member
//!   the moment it starts so the parent's `spawn` tool can return immediately.
//!   No caller holds a concurrency slot while awaiting a member, so the root's
//!   own work can never be starved by its children.
//! * **A report never interrupts.** Reports travel on their own notice queue,
//!   not through steering. Steering never cancels an in-flight tool call
//!   either; it is delivered only after the parent's current step finishes, so
//!   a member ending a turn must never disturb that work.
//! * **One lock, then the launcher.** Every state transition happens under the
//!   registry's single mutex, and the [`MemberLauncher`] is invoked only after
//!   that lock is dropped, so a runtime's `launch` may call back into the
//!   registry.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::agent::{CompactionOutcome, SteerInput, Steering};
use crate::error::AgentError;
use crate::event::SkillActivation;
use crate::journal::AgentJournal;
use crate::message::Conversation;
use crate::policy::Mode;
use crate::provider::{ReasoningEffort, ReasoningProfile};
use crate::usage::{Usage, format_usd_str};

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
    /// A swarm member's own worktree, cut from the swarm's integration tip
    /// instead of `HEAD`, so the member builds on what the swarm already landed.
    ///
    /// Only a member of an active swarm may use it: there is no integration
    /// branch to cut from otherwise.
    Integration,
}

impl Isolation {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "shared" | "none" => Some(Self::Shared),
            "worktree" | "isolated" => Some(Self::Worktree),
            "integration" => Some(Self::Integration),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Worktree => "worktree",
            Self::Integration => "integration",
        }
    }

    /// Whether the child runs in a worktree of its own.
    pub fn is_worktree(self) -> bool {
        matches!(self, Self::Worktree | Self::Integration)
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

    /// Whether this selection explicitly removes an otherwise available tool.
    pub fn removes(&self, name: &str) -> bool {
        matches!(self, Self::Edit(edits) if edits.iter().any(|edit| !edit.add && edit.tool == name))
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
pub const ALWAYS_EXCLUDED_CHILD_TOOLS: [&str; 8] = [
    "spawn_agents",
    "agent_wait",
    "agent_status",
    "agent_steer",
    "agent_remove",
    "agent_update",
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
                       not write or edit files. Report the file paths you \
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    #[serde(default)]
    pub supports_parallel_tool_calls: Option<bool>,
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnRequest {
    pub id: AgentId,
    pub role: String,
    /// The member's public name, unique among the members that are not removed.
    ///
    /// `None` for an anonymous spawn: the id (`a3`) is the only way to address
    /// it. A name never looks like an id, so `@a1` is always one member.
    #[serde(default)]
    pub name: Option<String>,
    /// The group a numbered spawn belongs to, addressed through `@group`.
    ///
    /// A single named spawn has a name and no group; a spawn with `count = 3`
    /// produces `worker-1..worker-3`, each with `group = Some("worker")`.
    #[serde(default)]
    pub group: Option<String>,
    /// The member's complete initial user message, and the message of its first
    /// turn.
    pub prompt: String,
    /// The swarm this member joined, when one was active at spawn.
    ///
    /// The name is the address the board knows it by, so membership survives a
    /// resume without a second roster.
    #[serde(default)]
    pub swarm: Option<String>,
    /// The public brief posted to the board when the member joined.
    ///
    /// `None` means the spawn had no brief of its own: the board carries the
    /// first paragraph of `prompt` instead.
    #[serde(default)]
    pub brief: Option<String>,
    /// An extra system-prompt section, appended after every inherited part.
    ///
    /// `None`, and a whitespace-only section, leave the system prompt exactly
    /// as the parent's mode prompt, the child identity, the role instructions,
    /// and the worktree notice built it.
    pub system_prompt: Option<String>,
    pub isolation: Isolation,
    /// How this spawn's tools combine with the role's effective list.
    ///
    /// `None` keeps the role's list unchanged; `Some(Replace(vec![]))` starts a
    /// child with no tools at all.
    pub tools: Option<ToolSelection>,
    /// The model selection pinned for this child before it started.
    pub profile: ChildProfile,
    /// The parent's mode at spawn, which the child keeps for every turn and
    /// every resume after it.
    ///
    /// A child never follows a later switch: its policy, tool context, sandbox,
    /// and prompt are built from this value, and a plan-mode child stays under
    /// the plan boundary for its whole life. A record that predates the field
    /// restores as plan, the stricter mode, so a missing mode can never hand a
    /// restored member more than it may have had.
    #[serde(default = "restored_mode")]
    pub mode: Mode,
    /// The session whose journal, task graph, and child directory this spawn
    /// belongs to. Pinned by the spawner before the child task starts, so a
    /// session switch cannot split the spawn record from the child's own journal.
    pub session_id: String,
    /// Set when the child runs in its own worktree.
    pub worktree: Option<Worktree>,
}

/// The mode a spawn record with no recorded mode restores as.
fn restored_mode() -> Mode {
    Mode::Plan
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

/// Names a member may not take, whatever the spawn asked for.
///
/// They address something other than a member: a whole roster, the person, the
/// coordinator, and dx itself. A spawn that asks for one of them is refused
/// rather than renamed, so `@user` can never reach a worker by accident.
pub const RESERVED_MEMBER_NAMES: [&str; 4] = ["all", "user", "coordinator", "dx"];

/// Longest member name, in bytes.
const MEMBER_NAME_BYTES: usize = 24;

/// Read one member name, or say which rule it breaks.
///
/// The rule is `[a-z][a-z0-9-]{0,23}`, written out rather than matched with a
/// regex so the one grammar has no dependency behind it. A name that is spelled
/// like a child id (`a7`) is refused too: names and ids share one address space,
/// and `@a7` has to mean exactly one member.
pub fn validate_member_name(name: &str) -> Result<(), String> {
    let shape_is_wrong = name.len() > MEMBER_NAME_BYTES
        || !name.starts_with(|first: char| first.is_ascii_lowercase())
        || !name.chars().all(|character| {
            character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-'
        });

    if shape_is_wrong {
        return Err(format!(
            "`{name}` is not a valid member name: use 1 to {MEMBER_NAME_BYTES} characters, \
             starting with a lowercase letter, then lowercase letters, digits, or `-`"
        ));
    }

    if RESERVED_MEMBER_NAMES.contains(&name) {
        return Err(format!(
            "`{name}` is reserved and cannot name a member; choose another name"
        ));
    }

    if AgentId::new(name).sequence().is_some() {
        return Err(format!(
            "`{name}` looks like an agent id; a member name cannot be `a` followed only by digits"
        ));
    }

    Ok(())
}

/// Where a long-lived member is now.
///
/// A member sleeps between turns without spending tokens, so a status is about
/// the member's availability rather than about a single run. `Working` and
/// `Removed` are the two that change what the registry and the tools allow; the
/// rest differ in how the member got there, which is what a person reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildStatus {
    /// Running a turn right now.
    Working,
    /// Idle after a turn, and woken by the next mention or steer.
    Sleeping,
    /// Interrupted: the member's turn was cancelled, so its outcome is unknown
    /// and it is never resumed automatically.
    Paused,
    /// The member's turn ended in an error it cannot continue from.
    Failed,
    /// Terminal: the member was removed and cannot be woken.
    Removed,
}

impl ChildStatus {
    /// The wire word: the status attribute of an agent notice, the status of a
    /// journal record, and the word a snapshot shows.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Sleeping => "sleeping",
            Self::Paused => "paused",
            Self::Failed => "failed",
            Self::Removed => "removed",
        }
    }

    /// The inverse of [`Self::as_str`].
    ///
    /// The match is byte for byte, with no trimming or case folding: anything
    /// else was written by a build this one does not know, and `None` lets the
    /// caller keep showing the word it found instead of relabelling or dropping
    /// the notice.
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "working" => Some(Self::Working),
            "sleeping" => Some(Self::Sleeping),
            "paused" => Some(Self::Paused),
            "failed" => Some(Self::Failed),
            "removed" => Some(Self::Removed),
            _ => None,
        }
    }

    pub fn is_working(self) -> bool {
        self == Self::Working
    }

    pub fn is_removed(self) -> bool {
        self == Self::Removed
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
    pub(crate) const ALL: [Self; 5] = Self::walk();

    /// The next variant in declaration order, or `None` at the end of the
    /// chain.
    ///
    /// Append a new variant before the `None` arm: the walk only reaches what
    /// the chain reaches.
    const fn next(self) -> Option<Self> {
        match self {
            Self::Working => Some(Self::Sleeping),
            Self::Sleeping => Some(Self::Paused),
            Self::Paused => Some(Self::Failed),
            Self::Failed => Some(Self::Removed),
            Self::Removed => None,
        }
    }

    const fn walk() -> [Self; 5] {
        let mut all = [Self::Working; 5];
        let mut index = 0;
        let mut cursor = Some(Self::Working);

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
            let input = crate::usage::uncached_input_tokens(
                self.usage.input_tokens,
                self.usage.cache_read_tokens,
                self.usage.cache_write_tokens,
            )
            .map_or_else(|| "?".to_owned(), |tokens| tokens.to_string());
            let output = self.usage.output_tokens.unwrap_or(0);
            let mut line = format!("usage: {input} in / {output} out");

            if let Some(cost) = &self.usage.cost_usd {
                line.push_str(&format!(" • {}", format_usd_str(cost)));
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
             ended its turn and is now {}. Nothing it produced was applied to your working tree. \
             Wake it with agent_steer if it should continue.",
            self.report.agent,
            self.report.status.as_str(),
            report.render(),
            self.report.status.as_str(),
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

    pub fn len(&self) -> usize {
        self.inner
            .notices
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .len()
    }
}

/// One member, as a frontend or a sibling tool sees it.
#[derive(Debug, Clone)]
pub struct ChildSnapshot {
    pub id: AgentId,
    /// The member's public name, when the spawn gave it one.
    pub name: Option<String>,
    /// The group a numbered spawn belongs to.
    pub group: Option<String>,
    /// The swarm this member is part of, when it joined one at spawn.
    pub swarm: Option<String>,
    pub role: String,
    pub isolation: Isolation,
    pub worktree: Option<Worktree>,
    pub status: ChildStatus,
    /// Waiting for a concurrency slot: `status` is `Sleeping` but the member
    /// already owes a turn.
    pub queued: bool,
    /// The model the member runs on, as pinned when it was spawned or set.
    pub model: String,
    /// Turns the member has completed in this session.
    pub turns: u64,
    pub elapsed: Duration,
    /// Steps the member has taken so far, from its own turn progress.
    pub steps: u32,
}

impl ChildSnapshot {
    /// The status a person reads, which distinguishes a queued turn from an
    /// idle member.
    pub fn status_label(&self) -> &'static str {
        if self.queued && self.status == ChildStatus::Sleeping {
            "sleeping (queued)"
        } else {
            self.status.as_str()
        }
    }

    /// One display line, stable enough for a status-line notice.
    pub fn line(&self) -> String {
        let elapsed = self.elapsed.as_secs();
        let name = match &self.name {
            Some(name) => format!(" ({name})"),
            None => String::new(),
        };

        format!(
            "{}{name} {}{} {}s",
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

/// One command a runtime's member loop acts on.
#[derive(Debug)]
pub enum MemberCommand {
    /// Run one turn whose messages are `notice` and then `input`; `cancel`
    /// cancels only this turn, so cancelling it leaves the member alive.
    ///
    /// `soft_stop` ends the turn at its next step boundary without interrupting
    /// a running tool, which is how a budget stops working members.
    Turn {
        /// The board notice the turn hands over, and the newest post it
        /// carries, when it is a board wake. It is its own message so the
        /// display decodes the envelope instead of reading escaped XML: notice
        /// text followed by steer text in one message parses as neither.
        ///
        /// The runtime journals the member's read cursor with it, so a post
        /// counts as read only once a turn actually starts with it.
        notice: Option<(u64, String)>,
        /// The message that always runs, journaled after the notice.
        input: String,
        /// `input` was delivered to the member by another agent or the user,
        /// so its journal record says so and a rebuilt transcript draws a
        /// received message rather than a prompt the member typed.
        delivered: bool,
        /// The prepared skill this turn's `input` carries, when the user
        /// explicitly activated one for this member.
        skill: Option<SkillActivation>,
        cancel: CancellationToken,
        soft_stop: CancellationToken,
    },
    /// Replace the member's model profile before its next turn, which is why
    /// the registry sends it only while the member is not working.
    SetProfile(Box<ChildProfile>),
    /// Compact the member's own conversation without starting a turn.
    ///
    /// The registry sends this after cancelling any active turn; `hold` keeps
    /// that member's wakes buffered until the loop drops it.
    Compact {
        focus: String,
        cancel: CancellationToken,
        hold: WakeHold,
        reply: oneshot::Sender<Result<CompactionOutcome, AgentError>>,
    },
}

/// What a runtime needs to run one member: its command channel and the token
/// that ends the loop.
#[derive(Debug)]
pub struct MemberHandle {
    pub agent: AgentId,
    pub commands: mpsc::UnboundedReceiver<MemberCommand>,
    /// Cancelled when the member is removed or the registry is abandoned; ends
    /// the member loop.
    pub lifetime: CancellationToken,
    _loops: Option<MemberLoopCount>,
}

/// Counts one live member loop until the handle (or its last field) is
/// dropped. Kept as a field so moving fields out of a handle stays possible.
#[derive(Debug)]
struct MemberLoopCount(Arc<watch::Sender<usize>>);

impl Drop for MemberLoopCount {
    fn drop(&mut self) {
        self.0
            .send_modify(|active| *active = active.saturating_sub(1));
    }
}

/// Keeps one launcher task counted until it has dropped every runtime clone.
///
/// A launcher may await a member loop from an outer task that owns runtime
/// state besides the handle; session teardown waits for both.
pub struct LauncherTaskGuard {
    loops: Arc<watch::Sender<usize>>,
}

impl Drop for LauncherTaskGuard {
    fn drop(&mut self) {
        self.loops
            .send_modify(|active| *active = active.saturating_sub(1));
    }
}

/// Runs member loops for the registry.
///
/// The registry decides who runs and when, and never runs a turn itself. It
/// calls this, with no lock held, whenever a member needs a live loop: at
/// register, and when a restored member without one is first woken.
pub trait MemberLauncher: Send + Sync {
    fn launch(&self, request: SpawnRequest, handle: MemberHandle);
}

/// What a wake did with the input it carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeOutcome {
    /// The member is running a turn with this input now.
    Started,
    /// The member is waiting for a concurrency slot or for its cancelled
    /// turn to finish reporting before this input can run.
    Queued,
    /// The member was working and its turn was handed this input at its next
    /// step boundary, so the member acts on it in the same turn.
    Steered,
    /// The member was working but its turn could not take the input yet, so it
    /// runs after the current turn ends.
    Buffered,
}

/// One member rebuilt from a journal at session load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoredMember {
    pub request: SpawnRequest,
    pub status: ChildStatus,
    pub report: Option<AgentReport>,
    pub turns: u64,
}

/// One input waiting for a member's next turn.
///
/// It carries text that always runs — a steer message, the member's first prompt
/// — and at most one board notice, which is dropped when the member has already
/// read it. The two are separate because a wake that arrives while the member is
/// working is only buffered: the notice must be droppable without taking the
/// message with it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BufferedInput {
    text: String,
    /// A board notice, and the newest post id it carries.
    notice: Option<(u64, String)>,
    /// The text was delivered to the member by another agent or the user.
    delivered: bool,
    /// The prepared skill invocation this text carries, when the user
    /// explicitly activated one for this member.
    skill: Option<SkillActivation>,
}

impl From<SteerInput> for BufferedInput {
    fn from(input: SteerInput) -> Self {
        Self {
            text: input.text,
            notice: input.notice,
            delivered: input.delivered,
            skill: input.skill,
        }
    }
}

impl BufferedInput {
    fn text(text: String) -> Self {
        Self {
            text,
            notice: None,
            delivered: false,
            skill: None,
        }
    }

    /// A message another agent or the user addressed to the member.
    fn message(text: String) -> Self {
        Self {
            text,
            notice: None,
            delivered: true,
            skill: None,
        }
    }

    fn skill(prompt: String, skill: SkillActivation) -> Self {
        Self {
            text: prompt,
            notice: None,
            delivered: false,
            skill: Some(skill),
        }
    }

    fn board(notice: String, upto: u64) -> Self {
        Self {
            text: String::new(),
            notice: Some((upto, notice)),
            delivered: false,
            skill: None,
        }
    }

    fn board_and_text(notice: String, upto: u64, text: String) -> Self {
        Self {
            text,
            notice: Some((upto, notice)),
            delivered: true,
            skill: None,
        }
    }

    /// A prepared skill message that also hands over the board notice it owes.
    fn board_and_skill(notice: String, upto: u64, prompt: String, skill: SkillActivation) -> Self {
        Self {
            text: prompt,
            notice: Some((upto, notice)),
            delivered: false,
            skill: Some(skill),
        }
    }

    /// The messages one turn receives: the notice it hands over, then the
    /// text that always runs, whether that text was delivered, and its skill.
    fn into_parts(self) -> (Option<(u64, String)>, String, bool, Option<SkillActivation>) {
        (self.notice, self.text, self.delivered, self.skill)
    }

    /// Hand this input to a running turn, which takes it at its next step
    /// boundary.
    fn steer(self, steering: &Steering) {
        if let Some(skill) = self.skill {
            steering.push_skill_with(self.notice, self.text, self.delivered, skill);

            return;
        }

        match self.notice {
            Some((upto, notice)) if self.text.is_empty() => steering.push_board(notice, upto),
            Some((upto, notice)) if self.delivered => {
                steering.push_delivered_board_message(notice, upto, self.text)
            }
            Some((upto, notice)) => steering.push_board_message(notice, upto, self.text),
            None if self.delivered => steering.push_delivered(self.text),
            None => steering.push(self.text),
        }
    }
}

/// One member: its request, its live loop, and the work it owes.
#[derive(Debug)]
struct ChildEntry {
    request: SpawnRequest,
    status: ChildStatus,
    /// Waiting to start. Only a `Sleeping` member is queued; the
    /// flag exists so a person can tell waiting work from an idle member.
    queued: bool,
    /// A user-cancelled turn still owns the live steering queue until its
    /// report arrives. A fresh wake waits in the inbox with its own token.
    settling_cancellation: bool,
    /// Inputs that arrived while the member was working or queued, in arrival
    /// order. They run as one turn, joined with a blank line.
    inbox: Vec<BufferedInput>,
    /// The newest board post this member has seen: carried by the turn input it
    /// was given, or handed to it by its own `board_read`.
    board_seen: u64,
    started: Instant,
    finished: Option<Instant>,
    steps: u32,
    /// Turns completed in this session.
    turns: u64,
    report: Option<AgentReport>,
    /// The live member loop's channel. `None` means no loop is running: a
    /// restored member, or one that was never launched.
    commands: Option<mpsc::UnboundedSender<MemberCommand>>,
    /// The running turn's input queue, shared with the member's own agent.
    ///
    /// `None` before the loop builds its agent, so a wake that arrives then is
    /// buffered for the next turn instead of being lost.
    steering: Option<Steering>,
    /// Ends the member loop and every turn it started.
    lifetime: CancellationToken,
    /// Cancels the turn in flight, or the pending turn of a queued member, and
    /// nothing else.
    turn_cancel: Option<CancellationToken>,
    /// Ends the turn in flight at its next step boundary, without interrupting
    /// the tool that is running now.
    turn_stop: Option<CancellationToken>,
    /// True while a manual compaction command is pending or running.
    compacting: bool,
    /// Cancels the pending or running manual compaction for this member.
    compaction_cancel: Option<CancellationToken>,
}

/// What [`AgentRegistry::start_turn`] did with one input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnStart {
    Started,
    Queued,
    /// The member has no live loop to run the turn on.
    Unreachable,
}

/// The installed launcher, in a shape that can be held in [`RegistryInner`]
/// and printed without a `Debug` bound on the trait object.
#[derive(Clone)]
struct LauncherRef(Arc<dyn MemberLauncher>);

impl fmt::Debug for LauncherRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LauncherRef")
    }
}

#[derive(Debug, Default)]
struct RegistryInner {
    next: u64,
    children: BTreeMap<AgentId, ChildEntry>,
    spawns_this_turn: u32,
    /// Members waiting for a slot or a cancelled report, in wake order.
    wake_queue: VecDeque<AgentId>,
    launcher: Option<LauncherRef>,
    /// Held from an atomic user-pause mutation until its announcement cursor
    /// reaches the session stream. New member work is refused while it is set,
    /// so a second nonempty pause cannot outrun the single reserved publication
    /// obligation before that announcement is published.
    work_admission_paused: bool,
    /// Nonzero while a compaction pass holds member wakes for release after it.
    wake_hold_depth: usize,
    /// Wake requests accepted while held, in arrival order.
    held_wakes: VecDeque<(AgentId, BufferedInput)>,
}

/// Keeps member wakes buffered until a compaction pass finishes.
///
/// A hold scoped to one member also marks that member's manual compaction as
/// active until the member loop drops it.
#[derive(Debug)]
pub struct WakeHold {
    registry: AgentRegistry,
    member: Option<AgentId>,
}

impl Drop for WakeHold {
    fn drop(&mut self) {
        match &self.member {
            Some(id) => self.registry.end_member_compaction_hold(id),
            None => self.registry.end_wake_hold(),
        }
    }
}

/// Session-wide tracking of members.
///
/// Cheap to clone: every clone shares one registry. The driver keeps one, the
/// spawning tool another, and a frontend reads snapshots from the same place.
#[derive(Debug, Clone)]
pub struct AgentRegistry {
    inner: Arc<Mutex<RegistryInner>>,
    limits: AgentLimits,
    notices: Arc<Mutex<BTreeMap<AgentId, NoticeQueue>>>,
    /// Bumped on every state transition so waiters can wake without polling.
    version_tx: watch::Sender<u64>,
    /// Number of live member loop handles; zero after every spawned runtime
    /// has exited and dropped its runtime ownership.
    loops: Arc<watch::Sender<usize>>,
}

impl AgentRegistry {
    pub fn new(limits: AgentLimits) -> Self {
        let (version_tx, _) = watch::channel(0);

        Self {
            inner: Arc::new(Mutex::new(RegistryInner::default())),
            limits,
            notices: Arc::new(Mutex::new(BTreeMap::new())),
            version_tx,
            loops: Arc::new(watch::channel(0).0),
        }
    }

    /// Count an outer launcher task until its returned guard is dropped.
    pub fn track_launcher_task(&self) -> LauncherTaskGuard {
        self.loops.send_modify(|active| *active += 1);
        LauncherTaskGuard {
            loops: Arc::clone(&self.loops),
        }
    }

    /// Wait until every live member loop and tracked launcher task has exited.
    ///
    /// Used by session teardown after abandoning the registry so no member task
    /// still holds the session journal when its owner is dropped.
    pub async fn wait_for_member_loops_stopped(&self) {
        let mut active = self.loops.subscribe();
        let _ = active.wait_for(|count| *count == 0).await;
    }

    pub fn limits(&self) -> AgentLimits {
        self.limits
    }

    /// Subscribe to registry state transitions without polling.
    ///
    /// The current version is considered seen; the receiver changes on every
    /// later membership, status, or turn transition.
    pub fn subscribe_changes(&self) -> watch::Receiver<u64> {
        self.version_tx.subscribe()
    }

    /// Install the runtime that runs member loops.
    ///
    /// Until this is called nothing can be registered, because a member without
    /// a loop could only sit in the registry pretending to work.
    pub fn set_launcher(&self, launcher: Arc<dyn MemberLauncher>) {
        self.lock_inner().launcher = Some(LauncherRef(launcher));
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, RegistryInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Wake anyone in `wait_for_change` without polling.
    fn bump(&self) {
        self.version_tx.send_modify(|version| *version += 1);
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

    /// How many members are running a turn right now.
    pub fn working(&self) -> usize {
        Self::working_count(&self.lock_inner())
    }

    fn working_count(inner: &RegistryInner) -> usize {
        inner
            .children
            .values()
            .filter(|entry| entry.status.is_working())
            .count()
    }

    /// Whether any member is still a member: at least one is not removed.
    pub fn has_members(&self) -> bool {
        self.lock_inner()
            .children
            .values()
            .any(|entry| !entry.status.is_removed())
    }

    /// Why `additional` more members cannot start given the budget already
    /// visible in `inner`, or `Ok(())` when they can.
    ///
    /// Takes an already-held guard so a caller that must also mutate the
    /// registry can check and act under one lock. Checking and then re-locking
    /// to insert would let two concurrent callers both pass.
    ///
    /// The concurrency cap is not checked here: it governs *working* members, so
    /// a spawn beyond it is accepted and its first turn waits in the wake queue
    /// instead of refusing the spawn.
    fn capacity_error(
        limits: &AgentLimits,
        inner: &RegistryInner,
        additional: usize,
    ) -> Result<(), String> {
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

    /// Why `additional` more members cannot start now, or `Ok(())` when they can.
    ///
    /// Separate from [`Self::register`] so the tool can refuse a whole batch
    /// before starting any of it. [`Self::register`] re-checks the budget for
    /// its own member while holding the registry lock it inserts under, so a
    /// caller cannot rely on this answer alone to guarantee the next spawn
    /// succeeds.
    pub fn check_capacity(&self, additional: usize) -> Result<(), String> {
        let inner = self.lock_inner();
        Self::work_admission_error(&inner)?;

        Self::capacity_error(&self.limits, &inner, additional)
    }

    /// Reopen member admission after a cancellation's pause cursor drains.
    pub fn release_work_admission(&self) {
        self.lock_inner().work_admission_paused = false;
        self.flush_held_wakes();
    }

    /// Buffer member wakes until the returned hold is dropped.
    pub fn hold_wakes(&self) -> WakeHold {
        self.lock_inner().wake_hold_depth += 1;
        self.bump();

        WakeHold {
            registry: self.clone(),
            member: None,
        }
    }

    fn end_wake_hold(&self) {
        let remaining = {
            let mut inner = self.lock_inner();
            inner.wake_hold_depth = inner.wake_hold_depth.saturating_sub(1);
            inner.wake_hold_depth
        };

        if remaining == 0 {
            self.flush_held_wakes();
        }
    }

    /// Release held wakes and queued member work once no hold or pause blocks them.
    fn flush_held_wakes(&self) {
        loop {
            let next = {
                let mut inner = self.lock_inner();

                if inner.wake_hold_depth > 0 || inner.work_admission_paused {
                    return;
                }

                Self::drain_wake_queue(&self.limits, &mut inner);
                inner.held_wakes.pop_front()
            };

            let Some((id, input)) = next else {
                break;
            };

            if let Ok((_, true)) = self.wake_with_mode(&id, input, true) {
                break;
            }
        }

        self.bump();
    }

    fn end_member_compaction_hold(&self, id: &AgentId) {
        let remaining = {
            let mut inner = self.lock_inner();
            inner.wake_hold_depth = inner.wake_hold_depth.saturating_sub(1);
            if let Some(entry) = inner.children.get_mut(id) {
                entry.compacting = false;
                entry.compaction_cancel = None;
            }
            inner.wake_hold_depth
        };

        if remaining == 0 {
            self.flush_held_wakes();
        }
        self.bump();
    }

    /// Whether any compaction currently owns member wakes or member turns.
    pub fn compaction_active(&self) -> bool {
        let inner = self.lock_inner();
        inner.wake_hold_depth > 0
            || inner.children.values().any(|entry| {
                entry.compacting
                    && !matches!(entry.status, ChildStatus::Removed | ChildStatus::Failed)
            })
    }

    /// Start a manual compaction for one member, cancelling its active turn.
    ///
    /// The returned receiver resolves after the member loop compacts its own
    /// conversation. Wakes are buffered in arrival order until that pass ends,
    /// including when it fails or is cancelled.
    pub fn compact_member(
        &self,
        id: &AgentId,
    ) -> Result<oneshot::Receiver<Result<CompactionOutcome, AgentError>>, String> {
        self.compact_member_focused(id, String::new())
    }

    pub fn compact_member_focused(
        &self,
        id: &AgentId,
        focus: String,
    ) -> Result<oneshot::Receiver<Result<CompactionOutcome, AgentError>>, String> {
        let (reply, receiver) = oneshot::channel();
        let mut launch = None;
        let failed;

        {
            let mut inner = self.lock_inner();
            let Some(entry) = inner.children.get(id) else {
                return Err(format!("unknown agent `{id}`"));
            };

            match entry.status {
                ChildStatus::Removed => {
                    return Err(format!("`{id}` was removed; it cannot be compacted"));
                }
                ChildStatus::Failed => {
                    return Err(format!("`{id}` failed; it cannot be compacted"));
                }
                _ => {}
            }
            crate::compaction::validate_focus(&focus, entry.request.profile.context_limit)?;
            if entry.compacting {
                return Err(format!("`{id}` is already compacting"));
            }

            if entry.commands.is_none() {
                let Some(launcher) = inner.launcher.clone() else {
                    return Err("no member runtime installed".to_owned());
                };
                let request = inner
                    .children
                    .get(id)
                    .map(|entry| entry.request.clone())
                    .ok_or_else(|| format!("unknown agent `{id}`"))?;
                let (commands, receiver) = mpsc::unbounded_channel();
                let lifetime = CancellationToken::new();
                let entry = inner.children.get_mut(id).expect("checked member");
                entry.commands = Some(commands);
                entry.lifetime = lifetime.clone();
                self.loops.send_modify(|active| *active += 1);
                launch = Some((
                    launcher,
                    request,
                    MemberHandle {
                        agent: id.clone(),
                        commands: receiver,
                        lifetime,
                        _loops: Some(MemberLoopCount(Arc::clone(&self.loops))),
                    },
                ));
            }

            let Some(entry) = inner.children.get_mut(id) else {
                return Err(format!("unknown agent `{id}`"));
            };
            let commands = entry.commands.clone().expect("commands installed");
            let cancel = entry.lifetime.child_token();
            if entry.status.is_working() {
                if let Some(turn_cancel) = &entry.turn_cancel {
                    turn_cancel.cancel();
                }
                entry.turn_stop = None;
            }
            entry.compacting = true;
            entry.compaction_cancel = Some(cancel.clone());
            inner.wake_hold_depth += 1;

            let hold = WakeHold {
                registry: self.clone(),
                member: Some(id.clone()),
            };

            failed = commands
                .send(MemberCommand::Compact {
                    focus,
                    cancel,
                    hold,
                    reply,
                })
                .err()
                .map(|error| error.0);
        }

        if let Some(command) = failed {
            drop(command);
            return Err(format!("`{id}` has no live member loop"));
        }

        if let Some((launcher, request, handle)) = launch {
            launcher.0.launch(request, handle);
        }
        self.bump();

        Ok(receiver)
    }

    /// Cancel one member's pending or running manual compaction.
    ///
    /// Returns whether a compaction token was live. The member loop reports
    /// cancellation through the compaction reply and keeps the old context.
    pub fn cancel_member_compaction(&self, id: &AgentId) -> bool {
        let cancel = self
            .lock_inner()
            .children
            .get(id)
            .and_then(|entry| entry.compaction_cancel.clone());
        let Some(cancel) = cancel else {
            return false;
        };
        cancel.cancel();
        self.bump();
        true
    }

    /// Whether a target id, name, or group includes a member compacting now.
    pub fn target_is_compacting(&self, target: &str) -> bool {
        let inner = self.lock_inner();
        let wanted = AgentId::new(target);

        if let Some(entry) = inner.children.get(&wanted) {
            return entry.compacting;
        }

        inner.children.values().any(|entry| {
            entry.compacting
                && (entry.request.name.as_deref() == Some(target)
                    || entry.request.group.as_deref() == Some(target))
        })
    }

    /// Whether a cancellation pause announcement is still holding new member
    /// work back from the registry.
    pub fn work_admission_paused(&self) -> bool {
        self.lock_inner().work_admission_paused
    }

    fn work_admission_error(inner: &RegistryInner) -> Result<(), String> {
        if inner.work_admission_paused {
            Err(
                "member work is paused while the prior cancellation pause announcement is published"
                    .to_owned(),
            )
        } else {
            Ok(())
        }
    }

    /// Why `request` cannot be registered now, or `Ok(())` when it can.
    ///
    /// Separate from [`Self::register`] so a caller that has to record
    /// something *before* the member exists — the roster entry in the session
    /// journal — can refuse first and leave no record behind for a member that
    /// never started. [`Self::register`] re-checks everything under the lock it
    /// inserts under, so this answer is a pre-check, not a reservation.
    pub fn check_registerable(&self, request: &SpawnRequest) -> Result<(), String> {
        let inner = self.lock_inner();

        Self::registrable_error(&self.limits, &inner, request)
    }

    /// The rules [`Self::register`] refuses on, shared so the pre-check and the
    /// insert can never disagree about what is acceptable.
    fn registrable_error(
        limits: &AgentLimits,
        inner: &RegistryInner,
        request: &SpawnRequest,
    ) -> Result<(), String> {
        Self::work_admission_error(inner)?;

        if inner.launcher.is_none() {
            return Err("no member runtime installed".to_owned());
        }

        if let Some(name) = request.name.as_deref() {
            Self::name_error(inner, name)?;
        }

        Self::capacity_error(limits, inner, 1)
    }

    /// Record a member and hand its loop to the runtime.
    ///
    /// The name check, the budget, and the insert share one lock, so two
    /// concurrent registrations can neither take one name nor overshoot the
    /// budget. The first turn is scheduled exactly like a wake: it starts now
    /// when a slot is free and waits in the wake queue otherwise. The launcher
    /// is called after that lock is dropped, with the first `Turn` already
    /// sitting in the member's channel.
    pub fn register(&self, request: SpawnRequest) -> Result<(), String> {
        let id = request.id.clone();
        let prompt = request.prompt.clone();
        let launch_request = request.clone();

        let (launcher, handle) = {
            let mut inner = self.lock_inner();
            let launcher = inner
                .launcher
                .clone()
                .ok_or_else(|| "no member runtime installed".to_owned())?;

            Self::registrable_error(&self.limits, &inner, &request)?;

            let (commands, receiver) = mpsc::unbounded_channel();
            let lifetime = CancellationToken::new();

            inner.spawns_this_turn += 1;
            inner.children.insert(
                id.clone(),
                ChildEntry {
                    request,
                    status: ChildStatus::Sleeping,
                    queued: false,
                    settling_cancellation: false,
                    inbox: Vec::new(),
                    board_seen: 0,
                    started: Instant::now(),
                    finished: None,
                    steps: 0,
                    turns: 0,
                    report: None,
                    commands: Some(commands),
                    steering: None,
                    lifetime: lifetime.clone(),
                    turn_cancel: None,
                    turn_stop: None,
                    compacting: false,
                    compaction_cancel: None,
                },
            );

            if Self::start_turn(&self.limits, &mut inner, &id, BufferedInput::text(prompt))
                == TurnStart::Unreachable
            {
                return Err(format!("`{id}` has no live member loop"));
            }

            self.loops.send_modify(|active| *active += 1);

            (
                launcher,
                MemberHandle {
                    agent: id,
                    commands: receiver,
                    lifetime,
                    _loops: Some(MemberLoopCount(Arc::clone(&self.loops))),
                },
            )
        };

        launcher.0.launch(launch_request, handle);
        self.bump();

        Ok(())
    }

    /// Refuse a name that is malformed, reserved, id-like, or already taken.
    fn name_error(inner: &RegistryInner, name: &str) -> Result<(), String> {
        validate_member_name(name)?;

        let taken = inner
            .children
            .values()
            .any(|entry| !entry.status.is_removed() && entry.request.name.as_deref() == Some(name));

        if taken {
            return Err(format!(
                "a member named `{name}` already exists in this session; names must be unique \
                 among the members that are not removed"
            ));
        }

        Ok(())
    }

    /// Give a member its next turn, or queue it behind the members already
    /// working.
    ///
    /// The caller owns the state checks: this only decides between running now
    /// and waiting, and both decisions are made under the caller's lock.
    fn start_turn(
        limits: &AgentLimits,
        inner: &mut RegistryInner,
        id: &AgentId,
        input: BufferedInput,
    ) -> TurnStart {
        let full = Self::working_count(inner) >= limits.max_concurrent;

        let Some(entry) = inner.children.get_mut(id) else {
            return TurnStart::Unreachable;
        };

        if full || entry.settling_cancellation {
            entry.inbox.push(input);
            entry.status = ChildStatus::Sleeping;

            if !entry.queued {
                entry.queued = true;
                entry.turn_cancel = Some(entry.lifetime.child_token());
                inner.wake_queue.push_back(id.clone());
            }

            return TurnStart::Queued;
        }

        let Some(commands) = entry.commands.clone() else {
            entry.status = ChildStatus::Failed;
            entry.queued = false;
            entry.inbox.push(input);

            return TurnStart::Unreachable;
        };

        // Promoting a queued turn keeps its pending token: exceptional
        // settlement may already be scoped to it, and pausing the promoted
        // member must cancel that same scope. A genuinely new turn, including
        // a resumed member's, gets a fresh token.
        let pending_cancel = match &entry.turn_cancel {
            Some(cancel) if entry.queued && !cancel.is_cancelled() => Some(cancel.clone()),
            _ => None,
        };
        let cancel = pending_cancel.unwrap_or_else(|| entry.lifetime.child_token());
        let soft_stop = CancellationToken::new();
        let (notice, text, delivered, skill) = input.into_parts();

        // The receiver is the member loop: it is either already reading, or it
        // reads as soon as the runtime has launched it. A closed channel means
        // the loop is gone, so the turn never ran and the member cannot continue;
        // the input goes back to the inbox instead of being lost.
        let sent = commands.send(MemberCommand::Turn {
            notice,
            input: text,
            delivered,
            skill,
            cancel: cancel.clone(),
            soft_stop: soft_stop.clone(),
        });

        if let Err(mpsc::error::SendError(MemberCommand::Turn {
            notice,
            input,
            delivered,
            skill,
            ..
        })) = sent
        {
            entry.inbox.push(BufferedInput {
                text: input,
                notice,
                delivered,
                skill,
            });

            entry.status = ChildStatus::Failed;
            entry.queued = false;
            entry.turn_cancel = None;
            entry.turn_stop = None;
            entry.finished = Some(Instant::now());

            return TurnStart::Unreachable;
        }

        entry.status = ChildStatus::Working;
        entry.queued = false;
        entry.finished = None;
        entry.turn_cancel = Some(cancel);
        entry.turn_stop = Some(soft_stop);

        TurnStart::Started
    }

    /// The member's buffered inputs as one turn's message.
    ///
    /// A board notice the member has already seen is dropped here rather than run
    /// as another turn: the turn it just finished started with those posts, or it
    /// read them off the board itself. Text that always runs — a steer message —
    /// is kept.
    ///
    /// Only the newest notice is kept: every notice is rendered from the cursor
    /// the member has not passed yet, so the newest one already carries every post
    /// the earlier ones carry. A post an earlier notice had and the newest lacks
    /// is one the member read itself in the meantime, so keeping both would only
    /// repeat the same 8 KB post in one turn's input.
    ///
    /// The queued flag stays set until [`Self::start_turn`] starts the promoted
    /// turn (or the caller drops an empty input), so promotion can reuse the
    /// pending turn's cancellation scope.
    fn take_input(entry: &mut ChildEntry) -> Option<BufferedInput> {
        if entry.inbox.is_empty() {
            return None;
        }

        // A prepared skill carries its own typed invocation beside its prompt,
        // so it must stay one message instead of being joined with other
        // buffered text. Preserve arrival order by taking the oldest item alone
        // whenever the inbox holds a skill; later inputs wait for the next turn.
        if entry.inbox.iter().any(|item| item.skill.is_some()) {
            return Some(entry.inbox.remove(0));
        }

        let seen = entry.board_seen;
        let mut notice: Option<(u64, String)> = None;
        let mut texts = Vec::new();
        let mut delivered = false;

        for item in std::mem::take(&mut entry.inbox) {
            if let Some((upto, text)) = item.notice
                && upto > seen
                && notice.as_ref().is_none_or(|(kept, _)| *kept < upto)
            {
                notice = Some((upto, text));
            }

            if !item.text.is_empty() {
                texts.push(item.text);
                delivered |= item.delivered;
            }
        }

        if notice.is_none() && texts.is_empty() {
            return None;
        }

        Some(BufferedInput {
            text: texts.join("\n\n"),
            notice,
            delivered,
            skill: None,
        })
    }

    /// Start eligible members in wake order. A cancelled turn still owns its
    /// steering queue, so leave its next wake in place until the report arrives.
    fn drain_wake_queue(limits: &AgentLimits, inner: &mut RegistryInner) {
        if inner.wake_hold_depth > 0 {
            return;
        }

        while Self::working_count(inner) < limits.max_concurrent {
            let next = inner.wake_queue.iter().position(|id| {
                !inner
                    .children
                    .get(id)
                    .is_some_and(|entry| entry.settling_cancellation)
            });
            let Some(id) = next.and_then(|index| inner.wake_queue.remove(index)) else {
                return;
            };

            let ready = match inner.children.get_mut(&id) {
                Some(entry) if entry.status == ChildStatus::Sleeping && entry.queued => {
                    Self::take_input(entry)
                }
                _ => None,
            };

            let Some(input) = ready else {
                // A member that was paused or removed while it waited is no
                // longer queued, and its stale place in the queue is dropped.
                if let Some(entry) = inner.children.get_mut(&id) {
                    entry.queued = false;
                }

                continue;
            };

            if Self::start_turn(limits, inner, &id, input) == TurnStart::Queued {
                return;
            }
        }
    }

    /// Start a turn for a member, buffering or queueing the input when it cannot
    /// run now.
    ///
    /// A member without a live loop (a restored one) gets its loop here, through
    /// the installed launcher, before the turn is sent.
    pub fn wake(&self, id: &AgentId, input: String) -> Result<WakeOutcome, String> {
        self.wake_with(id, BufferedInput::message(input))
    }

    /// Wake a member with one prepared skill invocation.
    ///
    /// An idle member starts one turn with it; a working member receives it at
    /// its next step boundary through the same steering queue ordinary input
    /// uses.
    pub fn wake_skill(
        &self,
        id: &AgentId,
        prompt: String,
        skill: SkillActivation,
    ) -> Result<WakeOutcome, String> {
        self.wake_with(id, BufferedInput::skill(prompt, skill))
    }

    /// Wake a member with a prepared skill invocation that also hands over the
    /// board notice it still owes, keeping the notice's read watermark intact.
    pub fn wake_board_message_skill(
        &self,
        id: &AgentId,
        notice: String,
        upto: u64,
        prompt: String,
        skill: SkillActivation,
    ) -> Result<WakeOutcome, String> {
        self.wake_with(
            id,
            BufferedInput::board_and_skill(notice, upto, prompt, skill),
        )
    }

    /// Wake a member with a board notice that carries the posts up to `upto`.
    ///
    /// The notice is queued like any other input, and the mark rides along so the
    /// runtime advances the member's read cursor when a turn actually starts with
    /// it: a post buffered behind a turn that is then interrupted stays unread.
    ///
    /// A wake whose posts the member has already seen (a turn that started with
    /// them, or its own `board_read`) is dropped when the turn it was buffered
    /// behind ends, instead of buying one more turn.
    pub fn wake_board(
        &self,
        id: &AgentId,
        input: String,
        upto: u64,
    ) -> Result<WakeOutcome, String> {
        self.wake_with(id, BufferedInput::board(input, upto))
    }

    /// Wake a member with a message that also hands over the board notice it
    /// still owes.
    ///
    /// The message always runs; the notice is dropped when the member turns out
    /// to have read it already, so steering a member never repeats posts its own
    /// turn delivered.
    pub fn wake_board_message(
        &self,
        id: &AgentId,
        notice: String,
        upto: u64,
        message: String,
    ) -> Result<WakeOutcome, String> {
        self.wake_with(id, BufferedInput::board_and_text(notice, upto, message))
    }

    /// Record that a member has seen the board up to `upto`, which is how a
    /// `board_read` tells the registry what it handed the member.
    pub fn board_seen(&self, id: &AgentId, upto: u64) {
        let mut inner = self.lock_inner();

        let Some(entry) = inner.children.get_mut(id) else {
            return;
        };

        entry.board_seen = entry.board_seen.max(upto);

        // The member read those posts itself, so a notice queued for its next
        // step boundary carries nothing new: delivering it would show the same
        // post twice in one turn.
        if let Some(steering) = entry.steering.as_ref() {
            steering.drop_notices_upto(upto);
        }
    }

    /// Give the registry the running turn's input queue.
    ///
    /// The member loop calls this once its agent exists. Until then a wake is
    /// buffered for the next turn; from then on a wake is handed to the turn the
    /// member is running.
    pub fn attach_steering(&self, id: &AgentId, steering: Steering) {
        let mut inner = self.lock_inner();

        if let Some(entry) = inner.children.get_mut(id) {
            entry.steering = Some(steering);
        }
    }

    /// The newest board post a member's running turn was handed mid-turn.
    ///
    /// It is not the persisted read cursor: the member's turn marks the cursor
    /// when it ends. This is what keeps a notice rendered in the meantime from
    /// carrying a post the turn already holds.
    pub fn delivered_board(&self, id: &AgentId) -> u64 {
        self.lock_inner()
            .children
            .get(id)
            .and_then(|entry| entry.steering.as_ref())
            .map_or(0, Steering::delivered_board)
    }

    fn wake_with(&self, id: &AgentId, input: BufferedInput) -> Result<WakeOutcome, String> {
        self.wake_with_mode(id, input, false)
            .map(|(outcome, _)| outcome)
    }

    fn wake_with_mode(
        &self,
        id: &AgentId,
        input: BufferedInput,
        requeue_front: bool,
    ) -> Result<(WakeOutcome, bool), String> {
        let (outcome, launch) = {
            let mut inner = self.lock_inner();

            let Some(entry) = inner.children.get(id) else {
                return Err(format!("unknown agent `{id}`"));
            };

            Self::work_admission_error(&inner)?;

            let (status, queued) = (entry.status, entry.queued);

            match status {
                ChildStatus::Removed => {
                    return Err(format!("`{id}` was removed; it cannot be woken"));
                }
                ChildStatus::Failed => {
                    return Err(format!("`{id}` failed; it cannot be woken"));
                }
                _ if inner.wake_hold_depth > 0 => {
                    if requeue_front {
                        inner.held_wakes.push_front((id.clone(), input));
                    } else {
                        inner.held_wakes.push_back((id.clone(), input));
                    }

                    return Ok((WakeOutcome::Queued, true));
                }
                ChildStatus::Working => {
                    // A working member takes the input mid-turn: the live turn
                    // drains the same steering queue the root's `Ctrl-Q` uses at
                    // its next step boundary, so nothing interrupts a tool. A
                    // member whose loop has not built its agent yet has no
                    // queue to hand it to and keeps it for the next turn.
                    let steering = inner
                        .children
                        .get(id)
                        .and_then(|entry| entry.steering.clone());

                    match steering {
                        Some(steering) => {
                            input.steer(&steering);

                            (WakeOutcome::Steered, None)
                        }
                        None => {
                            if let Some(entry) = inner.children.get_mut(id) {
                                entry.inbox.push(input);
                            }

                            (WakeOutcome::Buffered, None)
                        }
                    }
                }
                ChildStatus::Sleeping | ChildStatus::Paused if queued => {
                    if let Some(entry) = inner.children.get_mut(id) {
                        entry.inbox.push(input);
                    }

                    (WakeOutcome::Queued, None)
                }
                ChildStatus::Sleeping | ChildStatus::Paused => {
                    let launcher = inner.launcher.clone();
                    let mut launch = None;
                    let restored = inner
                        .children
                        .get(id)
                        .is_some_and(|entry| entry.commands.is_none());

                    if restored {
                        let Some(launcher) = launcher else {
                            return Err("no member runtime installed".to_owned());
                        };

                        let (commands, receiver) = mpsc::unbounded_channel();
                        let lifetime = CancellationToken::new();
                        let mut request = None;

                        if let Some(entry) = inner.children.get_mut(id) {
                            entry.commands = Some(commands);
                            entry.lifetime = lifetime.clone();
                            request = Some(entry.request.clone());
                        }

                        if let Some(request) = request {
                            self.loops.send_modify(|active| *active += 1);
                            launch = Some((
                                launcher,
                                request,
                                MemberHandle {
                                    agent: id.clone(),
                                    commands: receiver,
                                    lifetime,
                                    _loops: Some(MemberLoopCount(Arc::clone(&self.loops))),
                                },
                            ));
                        }
                    }

                    match Self::start_turn(&self.limits, &mut inner, id, input) {
                        TurnStart::Started => (WakeOutcome::Started, launch),
                        TurnStart::Queued => (WakeOutcome::Queued, launch),
                        TurnStart::Unreachable => {
                            return Err(format!("`{id}` has no live member loop"));
                        }
                    }
                }
            }
        };

        if let Some((launcher, request, handle)) = launch {
            launcher.0.launch(request, handle);
        }

        self.bump();

        Ok((outcome, false))
    }

    /// Record the end of a member's turn, publish its report, and start whatever
    /// the member owes next: its own buffered input first, then the wake queue.
    ///
    /// `report.status` is the status the runtime chose for the turn that just
    /// ended — `Sleeping` after a normal turn, `Paused` when it was cancelled,
    /// `Failed` when the turn could not continue. A member removed while its
    /// turn was in flight keeps its report readable but queues no notice: the
    /// outcome of that turn is unknown and must not wake the parent.
    pub fn end_turn(&self, report: AgentReport, parent: &AgentId) -> AgentNotice {
        let notice = AgentNotice {
            report: report.clone(),
        };
        let status = report.status;
        let id = report.agent.clone();

        let mut inner = self.lock_inner();

        let removed = match inner.children.get(&id) {
            Some(entry) => entry.status.is_removed(),
            None => return notice,
        };

        if removed {
            // A member removed while its turn was in flight: its report stays
            // readable but is never queued, and the slot it held is free now.
            Self::drain_wake_queue(&self.limits, &mut inner);

            drop(inner);
            self.bump();

            return notice;
        }

        let wake_held = inner.wake_hold_depth > 0;
        let RegistryInner {
            children,
            wake_queue,
            ..
        } = &mut *inner;
        let Some(entry) = children.get_mut(&id) else {
            return notice;
        };

        entry.report = Some(report.clone());
        entry.steps = report.steps;
        entry.turns += 1;

        // Published and queued under the same guard: an `agent_wait` that sees
        // the report must not be able to drain an empty notice queue and then be
        // handed the same report again by a wake turn. Lock order stays
        // inner -> notices.
        self.notices_for(parent).push(notice.clone());

        // A fresh wake accepted after publication belongs to the next turn.
        // Only now can it compete for a slot. Preserve its token and inbox
        // even if the old report says Paused. A failed member loop exits.
        if std::mem::take(&mut entry.settling_cancellation) && entry.queued && !wake_held {
            if status != ChildStatus::Failed {
                Self::drain_wake_queue(&self.limits, &mut inner);
                drop(inner);
                self.bump();
                return notice;
            }

            wake_queue.retain(|queued| queued != &id);
            if let Some(cancel) = &entry.turn_cancel {
                cancel.cancel();
            }
            entry.inbox.clear();
        }

        entry.status = status;
        entry.queued = false;
        entry.turn_cancel = None;
        entry.turn_stop = None;
        entry.finished = Some(Instant::now());

        // What the closing turn never took from its step-boundary queue was
        // queued for a boundary that never came. A turn that ended normally owes
        // it the next turn, exactly as a wake buffered behind it would be; an
        // interrupted or failed turn drops it, like every other input queued
        // behind work that will not continue.
        let steered: Vec<BufferedInput> = entry
            .steering
            .as_ref()
            .map(|steering| {
                steering
                    .drain()
                    .into_iter()
                    .map(BufferedInput::from)
                    .collect()
            })
            .unwrap_or_default();

        if status == ChildStatus::Paused {
            // The turn was interrupted, so the input that was queued behind it
            // was queued against work that will never finish: it is dropped, not
            // run after the next wake.
            entry.inbox.clear();
        } else if status == ChildStatus::Sleeping {
            entry.inbox.extend(steered);
        }

        if !inner.work_admission_paused && wake_held {
            if status == ChildStatus::Sleeping {
                let queued_now = inner.children.get_mut(&id).is_some_and(|entry| {
                    if entry.inbox.is_empty() || entry.queued {
                        return false;
                    }

                    entry.queued = true;
                    entry.turn_cancel = Some(entry.lifetime.child_token());

                    true
                });

                if queued_now {
                    inner.wake_queue.push_front(id.clone());
                }
            }
        } else if !inner.work_admission_paused {
            if status == ChildStatus::Sleeping {
                let buffered = inner.children.get_mut(&id).and_then(Self::take_input);

                if let Some(input) = buffered {
                    let _ = Self::start_turn(&self.limits, &mut inner, &id, input);
                }
            }

            Self::drain_wake_queue(&self.limits, &mut inner);
        }

        drop(inner);
        self.bump();

        notice
    }

    /// Pause every member: cancel the turn in flight and drop the queued work.
    ///
    /// Nothing is replayed. The runtime reports a cancelled turn as `Paused`,
    /// and the inputs that were waiting are discarded rather than run in a later
    /// session. Returns the members this changed, in id order.
    pub fn pause_all(&self) -> Vec<AgentId> {
        self.pause_all_inner(false)
    }

    /// Atomically pause every current member and, when anything changed, hold
    /// new member work until the caller releases the announcement gate. This
    /// makes the single reserved pause-publication slot a real admission
    /// invariant across actual spawn and wake sources.
    pub fn pause_all_for_cancellation(&self) -> Vec<AgentId> {
        self.pause_all_inner(true)
    }

    fn pause_all_inner(&self, hold_admission: bool) -> Vec<AgentId> {
        let mut inner = self.lock_inner();
        let ids = inner.children.keys().cloned().collect::<Vec<_>>();
        let paused = Self::pause_locked(&mut inner, &ids, hold_admission);
        if hold_admission && !paused.is_empty() {
            inner.work_admission_paused = true;
        }

        drop(inner);
        self.bump();

        paused
    }

    /// Pause the named members, and nobody else.
    ///
    /// The same transitions [`Self::pause_all`] makes, so a caller that owns a
    /// subset — `/swarm finish` pausing the swarm's members — leaves the rest of
    /// the roster alone. Members that are already idle are not listed in the
    /// result.
    pub fn pause(&self, ids: &[AgentId]) -> Vec<AgentId> {
        let mut inner = self.lock_inner();
        let paused = Self::pause_locked(&mut inner, ids, false);
        Self::drain_wake_queue(&self.limits, &mut inner);

        drop(inner);
        self.bump();

        paused
    }

    fn pause_locked(
        inner: &mut RegistryInner,
        ids: &[AgentId],
        user_cancellation: bool,
    ) -> Vec<AgentId> {
        let mut paused = Vec::new();

        for id in ids {
            let Some(entry) = inner.children.get_mut(id) else {
                continue;
            };

            if let Some(cancel) = &entry.compaction_cancel {
                cancel.cancel();
            }

            if entry.status.is_working() {
                if let Some(cancel) = &entry.turn_cancel {
                    cancel.cancel();
                }

                entry.turn_stop = None;
                entry.status = ChildStatus::Paused;
                entry.queued = false;
                entry.settling_cancellation = user_cancellation;

                // A successful report may still be in flight. Discard steering
                // here, before a fresh wake can be accepted, not when that
                // report arrives. Draining does not mark board posts delivered.
                if let Some(steering) = &entry.steering {
                    drop(steering.drain());
                }
                entry.inbox.clear();
                entry.finished = Some(Instant::now());
                paused.push(entry.request.id.clone());
            } else if entry.queued {
                if let Some(cancel) = &entry.turn_cancel {
                    cancel.cancel();
                }

                entry.status = ChildStatus::Paused;
                entry.queued = false;
                entry.inbox.clear();
                paused.push(entry.request.id.clone());
            }
        }

        inner.wake_queue.retain(|queued| !paused.contains(queued));

        paused
    }

    /// The cancellation scope of the turn in flight or queued turn for `id`, if
    /// any.
    ///
    /// A queued member gets its token when it enters the queue, so a startup
    /// refusal can observe `pause` before its first turn command arrives. The
    /// token outlives a `pause` until the turn settles, so a settlement path can
    /// still observe that the turn was cancelled while it waits on a blocked
    /// publication. Cancelling a member's lifetime also cancels this child
    /// token.
    pub fn turn_cancel(&self, id: &AgentId) -> Option<CancellationToken> {
        self.lock_inner()
            .children
            .get(id)
            .and_then(|entry| entry.turn_cancel.clone())
    }

    /// End the turn in flight for each listed member at its next step boundary.
    ///
    /// Nothing is interrupted: a running tool finishes, its result is recorded,
    /// and the turn stops before the next model request. A member that is not
    /// working has no turn to stop, so only the members this changed are
    /// returned.
    pub fn soft_stop(&self, ids: &[AgentId]) -> Vec<AgentId> {
        let mut inner = self.lock_inner();
        let mut stopped = Vec::new();

        for id in ids {
            let Some(entry) = inner.children.get_mut(id) else {
                continue;
            };

            if !entry.status.is_working() {
                continue;
            }

            if let Some(stop) = &entry.turn_stop {
                stop.cancel();
                stopped.push(id.clone());
            }
        }

        stopped
    }

    /// Remove members permanently.
    ///
    /// A removed member is cancelled through its lifetime, so any turn in flight
    /// ends with an unknown outcome and is never replayed. Nothing on disk is
    /// touched: its transcript, worktree, and branch stay where they are, and a
    /// snapshot keeps showing it as `removed`. Every id is validated before any
    /// of them changes, so a refusal changes nothing.
    pub fn remove(&self, ids: &[AgentId]) -> Result<Vec<AgentId>, String> {
        let mut inner = self.lock_inner();
        let mut targets: Vec<AgentId> = Vec::new();

        for id in ids {
            let Some(entry) = inner.children.get(id) else {
                return Err(format!("unknown agent `{id}`"));
            };

            if entry.status.is_removed() {
                return Err(format!("`{id}` was already removed"));
            }

            if !targets.contains(id) {
                targets.push(id.clone());
            }
        }

        for id in &targets {
            if let Some(entry) = inner.children.get_mut(id) {
                entry.status = ChildStatus::Removed;
                entry.queued = false;
                entry.inbox.clear();
                entry.turn_cancel = None;
                entry.turn_stop = None;
                entry.finished = Some(Instant::now());
                entry.lifetime.cancel();
                entry.commands = None;
            }
        }

        inner.wake_queue.retain(|queued| !targets.contains(queued));

        // Every removed member freed a slot, so whoever waited longest starts.
        Self::drain_wake_queue(&self.limits, &mut inner);

        drop(inner);
        self.bump();

        Ok(targets)
    }

    /// Change the model a member runs its next turn on.
    ///
    /// Only an idle member may change: a turn already in flight keeps the model
    /// it started with, and the profile is stored on the request as well so a
    /// member restored without a loop launches with the new one.
    pub fn set_profile(&self, id: &AgentId, profile: ChildProfile) -> Result<(), String> {
        let mut inner = self.lock_inner();

        let Some(entry) = inner.children.get_mut(id) else {
            return Err(format!("unknown agent `{id}`"));
        };

        match entry.status {
            ChildStatus::Sleeping if !entry.queued => {}
            ChildStatus::Paused => {}
            ChildStatus::Sleeping => {
                return Err(format!(
                    "`{id}` has a queued turn; its model can change once that turn has ended"
                ));
            }
            ChildStatus::Working => {
                return Err(format!(
                    "`{id}` is working; its model can change while it is sleeping or paused"
                ));
            }
            ChildStatus::Failed => {
                return Err(format!("`{id}` failed; its model cannot be changed"));
            }
            ChildStatus::Removed => {
                return Err(format!("`{id}` was removed; its model cannot be changed"));
            }
        }

        if let Some(commands) = entry.commands.clone() {
            let _ = commands.send(MemberCommand::SetProfile(Box::new(profile.clone())));
        }

        entry.request.profile = profile;

        drop(inner);
        self.bump();

        Ok(())
    }

    /// Rebuild the roster from a journal at session load.
    ///
    /// Restored members have no live loop: one is created when the member is
    /// first woken. A member journaled as `Working` becomes `Paused`, because the
    /// turn it was running died with the process and no turn is ever replayed.
    pub fn restore(&self, members: Vec<RestoredMember>) {
        let mut inner = self.lock_inner();

        for member in members {
            let id = member.request.id.clone();

            if inner.children.contains_key(&id) {
                continue;
            }

            if let Some(sequence) = id.sequence() {
                inner.next = inner.next.max(sequence);
            }

            let status = match member.status {
                ChildStatus::Working => ChildStatus::Paused,
                other => other,
            };

            inner.children.insert(
                id,
                ChildEntry {
                    steps: member.report.as_ref().map_or(0, |report| report.steps),
                    request: member.request,
                    status,
                    queued: false,
                    settling_cancellation: false,
                    inbox: Vec::new(),
                    // A restored member's cursor is the board's own, rebuilt from
                    // the journaled `board_read` records; nothing is buffered, so
                    // there is no unread wake to protect.
                    board_seen: 0,
                    started: Instant::now(),
                    finished: None,
                    turns: member.turns,
                    report: member.report,
                    commands: None,
                    steering: None,
                    lifetime: CancellationToken::new(),
                    turn_cancel: None,
                    turn_stop: None,
                    compacting: false,
                    compaction_cancel: None,
                },
            );
        }

        drop(inner);
        self.bump();
    }

    /// The members an id, a name, or a group addresses, excluding removed ones.
    ///
    /// An exact id wins over a name, and a name over a group, so `@a1` always
    /// means one member.
    pub fn resolve(&self, id_or_name: &str) -> Result<Vec<AgentId>, String> {
        let inner = self.lock_inner();
        let wanted = AgentId::new(id_or_name);

        if let Some(entry) = inner
            .children
            .get(&wanted)
            .filter(|entry| !entry.status.is_removed())
        {
            return Ok(vec![entry.request.id.clone()]);
        }

        let named = inner
            .children
            .values()
            .filter(|entry| !entry.status.is_removed())
            .filter(|entry| entry.request.name.as_deref() == Some(id_or_name))
            .map(|entry| entry.request.id.clone())
            .collect::<Vec<_>>();

        if !named.is_empty() {
            return Ok(named);
        }

        let grouped = inner
            .children
            .values()
            .filter(|entry| !entry.status.is_removed())
            .filter(|entry| entry.request.group.as_deref() == Some(id_or_name))
            .map(|entry| entry.request.id.clone())
            .collect::<Vec<_>>();

        if grouped.is_empty() {
            return Err(format!("no agent named `{id_or_name}`"));
        }

        Ok(grouped)
    }

    /// The one member an id, a name, or a group addresses.
    ///
    /// A group of more than one member is refused rather than guessed: the
    /// caller has to name the member it means.
    pub fn resolve_one(&self, id_or_name: &str) -> Result<AgentId, String> {
        let mut matches = self.resolve(id_or_name)?;

        if matches.len() > 1 {
            let names = matches
                .iter()
                .map(AgentId::as_str)
                .collect::<Vec<_>>()
                .join(", ");

            return Err(format!(
                "`{id_or_name}` names {} agents ({names}); name one of them",
                matches.len()
            ));
        }

        matches
            .pop()
            .ok_or_else(|| format!("no agent named `{id_or_name}`"))
    }

    /// Turns the member has completed in this session.
    pub fn turns(&self, id: &AgentId) -> Option<u64> {
        self.lock_inner().children.get(id).map(|entry| entry.turns)
    }

    /// The model profile the member runs its next turn on.
    pub fn profile(&self, id: &AgentId) -> Option<ChildProfile> {
        self.lock_inner()
            .children
            .get(id)
            .map(|entry| entry.request.profile.clone())
    }

    /// The members of `ids` (or every member when `ids` is empty) that owe
    /// something: a turn in flight, a queued turn, or buffered input that a
    /// future turn will carry.
    ///
    /// A `Paused`, `Failed` or `Removed` member owes nothing more — its buffered
    /// input was dropped with the interrupted turn, or will never run — so it
    /// does not count: whoever waits for it would wait forever.
    pub fn pending(&self, ids: &[AgentId]) -> Vec<AgentId> {
        self.lock_inner()
            .children
            .values()
            .filter(|entry| ids.is_empty() || ids.contains(&entry.request.id))
            .filter(|entry| owes_a_turn(entry))
            .map(|entry| entry.request.id.clone())
            .collect()
    }

    /// Cancel the lifetime of every member and forget all of them.
    ///
    /// Called when the session changes. The registry is shared for the life of
    /// the process, so entries left behind would keep publishing status into the
    /// new session and let a late report reach its graph.
    pub fn abandon_all(&self) {
        let mut inner = self.lock_inner();

        for entry in inner.children.values() {
            entry.lifetime.cancel();
        }

        inner.children.clear();
        inner.wake_queue.clear();

        // The notice queues are shared with the abandoned members, so draining
        // and dropping the registry's clones is the only way to prevent a stale
        // report from being journaled into the next session.
        {
            let mut notices = self
                .notices
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());

            for queue in notices.values() {
                queue.drain();
            }

            notices.clear();
        }

        drop(inner);
        self.bump();
    }

    /// Note how many steps a member has taken, for status display.
    pub fn set_steps(&self, agent: &AgentId, steps: u32) {
        if let Some(entry) = self.lock_inner().children.get_mut(agent) {
            entry.steps = steps;
        }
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
        let mut dropped: Vec<AgentId> = Vec::new();

        // Walk backwards so the notice each returned report came from is the
        // newest one for its agent. An older report the caller never saw is not
        // the one it was handed, so it stays queued and is delivered once.
        for notice in notices.into_iter().rev() {
            let agent = notice.report.agent.clone();

            if returned.contains(&agent) && !dropped.contains(&agent) {
                dropped.push(agent);

                continue;
            }

            kept.push(notice);
        }

        kept.reverse();

        for notice in kept {
            queue.push(notice);
        }
    }

    /// The report of the member's last finished turn.
    pub fn report(&self, agent: &AgentId) -> Option<AgentReport> {
        self.lock_inner()
            .children
            .get(agent)
            .and_then(|entry| entry.report.clone())
    }

    /// Reports for `agents`, or for every member that has reported when `agents`
    /// is empty.
    pub fn reports(&self, agents: &[AgentId]) -> Vec<AgentReport> {
        self.lock_inner()
            .children
            .values()
            .filter(|entry| {
                agents.is_empty() || agents.iter().any(|wanted| wanted == &entry.request.id)
            })
            .filter_map(|entry| entry.report.clone())
            .collect()
    }

    pub fn snapshots(&self) -> Vec<ChildSnapshot> {
        self.snapshots_of(&[])
    }

    /// The request a member was started from, when it is still registered.
    ///
    /// The request is what the member was pinned to at spawn: its role, its
    /// profile, its isolation, and its mode. A resumed session restores it from
    /// the journal, so this is also the mode a restored member runs under.
    pub fn request(&self, id: &AgentId) -> Option<SpawnRequest> {
        self.lock_inner()
            .children
            .get(id)
            .map(|entry| entry.request.clone())
    }

    pub fn snapshots_of(&self, agents: &[AgentId]) -> Vec<ChildSnapshot> {
        let inner = self.lock_inner();
        let now = Instant::now();

        inner
            .children
            .values()
            .filter(|entry| {
                agents.is_empty() || agents.iter().any(|wanted| wanted == &entry.request.id)
            })
            .map(|entry| ChildSnapshot {
                id: entry.request.id.clone(),
                name: entry.request.name.clone(),
                group: entry.request.group.clone(),
                swarm: entry.request.swarm.clone(),
                role: entry.request.role.clone(),
                isolation: entry.request.isolation,
                worktree: entry.request.worktree.clone(),
                status: entry.status,
                queued: entry.queued,
                model: entry.request.profile.model.clone(),
                turns: entry.turns,
                elapsed: entry
                    .finished
                    .unwrap_or(now)
                    .saturating_duration_since(entry.started),
                steps: entry.steps,
            })
            .collect()
    }

    /// Whether no member has ever been started in this session.
    pub fn is_empty(&self) -> bool {
        self.lock_inner().children.is_empty()
    }

    /// A footer summary such as `2 agents working`, or `None` when idle.
    pub fn summary(&self) -> Option<String> {
        let working = self.working();

        if working == 0 {
            return None;
        }

        Some(format!(
            "{working} agent{} working",
            if working == 1 { "" } else { "s" }
        ))
    }

    /// Wait until nothing in `agents` is pending, or the timeout elapses.
    ///
    /// Empty `agents` means any member. Returns `true` when nothing in the
    /// wanted set is working, queued, or holding buffered input. Uses a watch
    /// channel rather than `Notify` so a transition that lands between the
    /// caller's check and its wait is never missed; a transition outside the
    /// wanted set re-checks and keeps waiting.
    pub async fn wait_for_change(&self, agents: &[AgentId], timeout: Option<Duration>) -> bool {
        // Subscribe before checking, so a transition that lands between the
        // check and the wait still marks the receiver as changed instead of
        // being missed.
        let mut version = self.version_tx.subscribe();

        if self.pending(agents).is_empty() {
            return true;
        }

        let changed = async {
            loop {
                if version.changed().await.is_err() {
                    return;
                }

                if self.pending(agents).is_empty() {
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

    /// Wait until one of `seen` has something to return, or the timeout elapses.
    ///
    /// `seen` is each wanted member with the turn count it had when the caller
    /// last looked ([`Self::turns`]). The difference from
    /// [`Self::wait_for_change`] is what a caller waits for: that one waits for
    /// every member in the set to settle, this one for the first one that
    /// reports. `agent_wait` uses it, because a coordinator that blocks until all
    /// of its members are done cannot answer the one that already finished.
    ///
    /// A turn count, not "is it working", is what a report is: `end_turn`
    /// publishes the report and starts the input buffered behind it under the
    /// same lock, so a member that a peer woke mid-turn is `Working` again the
    /// moment its report exists. Returns `true` when a member of the set
    /// reported; `false` when the deadline passed with none of them moving.
    pub async fn wait_for_report(
        &self,
        seen: &[(AgentId, u64)],
        timeout: Option<Duration>,
    ) -> bool {
        // Subscribed before the check for the same reason as the all-members
        // wait: a transition between the check and the wait must not be missed.
        let mut version = self.version_tx.subscribe();

        if self.any_reported(seen) {
            return true;
        }

        let changed = async {
            loop {
                if version.changed().await.is_err() {
                    return;
                }

                if self.any_reported(seen) {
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

    /// Whether any of `seen` has something for the caller: it finished a turn
    /// since that count, or it stopped owing one (paused, failed, removed), in
    /// which case its last report is all it will ever say.
    ///
    /// The predicate behind [`Self::wait_for_report`], public because a caller
    /// that woke on something else (a board post) has to know whether a member
    /// reported as well.
    pub fn any_reported(&self, seen: &[(AgentId, u64)]) -> bool {
        let inner = self.lock_inner();

        seen.iter()
            .any(|(agent, turns)| match inner.children.get(agent) {
                // A member that is gone, paused, failed, or removed owes nothing
                // more: waiting for it would wait for ever.
                None => true,
                Some(entry) if !owes_a_turn(entry) => true,
                Some(entry) => entry.turns > *turns,
            })
    }
}

/// Whether this member still owes a turn: one in flight, one queued, or input a
/// future turn will carry.
///
/// The predicate behind [`AgentRegistry::pending`], so "still working" means one
/// thing to every reader.
fn owes_a_turn(entry: &ChildEntry) -> bool {
    match entry.status {
        ChildStatus::Working => true,
        ChildStatus::Sleeping => entry.queued || !entry.inbox.is_empty(),
        ChildStatus::Paused | ChildStatus::Failed | ChildStatus::Removed => false,
    }
}

/// A child agent ready to run. Built by a [`ChildFactory`].
pub struct ChildAgent {
    pub agent: crate::agent::Agent,
    pub conversation: Conversation,
    pub journal: Arc<dyn AgentJournal>,
    /// Usage reported by the child's own requests, for its report.
    pub usage: Arc<Mutex<Usage>>,
    /// Billing route label paired with classified provider failures from this
    /// child, when the runtime resolved one.
    pub failure_route: Option<&'static str>,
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
    use std::collections::BTreeMap;
    use std::sync::{Arc, Barrier, Mutex};

    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use super::{
        AGENT_NOTICE_SUMMARY_BYTES, AgentId, AgentLimits, AgentNotice, AgentRegistry, AgentReport,
        ChildProfile, ChildStatus, Isolation, MemberCommand, MemberHandle, MemberLauncher, Mode,
        NoticeQueue, RESERVED_MEMBER_NAMES, ReasoningEffort, ReasoningProfile, RestoredMember,
        SpawnRequest, ToolEdit, ToolSelection, WakeOutcome, Worktree, escape_inline,
        unescape_inline, validate_member_name,
    };
    use crate::agent::{CompactionOutcome, Steering};
    use crate::usage::Usage;

    /// The member loop a runtime would run, kept inside the test.
    ///
    /// The registry never runs a turn itself: it sends a [`MemberCommand`] and
    /// waits for the runtime to call `end_turn`. Holding the handles lets a test
    /// read the commands the registry sent and answer them.
    #[derive(Clone, Default)]
    struct FakeLauncher {
        members: Arc<Mutex<BTreeMap<AgentId, FakeMember>>>,
    }

    struct FakeMember {
        request: SpawnRequest,
        commands: mpsc::UnboundedReceiver<MemberCommand>,
        lifetime: CancellationToken,
        launches: u32,
    }

    impl MemberLauncher for FakeLauncher {
        fn launch(&self, request: SpawnRequest, handle: MemberHandle) {
            let mut members = self.members.lock().expect("launcher lock");
            let launches = members
                .get(&handle.agent)
                .map_or(0, |member| member.launches);

            members.insert(
                handle.agent,
                FakeMember {
                    request,
                    commands: handle.commands,
                    lifetime: handle.lifetime,
                    launches: launches + 1,
                },
            );
        }
    }

    impl FakeLauncher {
        fn new() -> Self {
            Self::default()
        }

        /// How many times the registry asked for a loop for `id`.
        fn launches(&self, id: &str) -> u32 {
            self.members
                .lock()
                .expect("launcher lock")
                .get(&AgentId::new(id))
                .map_or(0, |member| member.launches)
        }

        fn request(&self, id: &str) -> Option<SpawnRequest> {
            self.members
                .lock()
                .expect("launcher lock")
                .get(&AgentId::new(id))
                .map(|member| member.request.clone())
        }

        fn lifetime(&self, id: &str) -> CancellationToken {
            self.members
                .lock()
                .expect("launcher lock")
                .get(&AgentId::new(id))
                .expect("a launched member")
                .lifetime
                .clone()
        }

        /// The next command the registry sent this member, if any.
        fn next(&self, id: &str) -> Option<MemberCommand> {
            self.members
                .lock()
                .expect("launcher lock")
                .get_mut(&AgentId::new(id))?
                .commands
                .try_recv()
                .ok()
        }

        /// The next turn and the token that cancels only that turn.
        fn turn(&self, id: &str) -> (String, CancellationToken) {
            let (input, cancel, _) = self.turn_with_stop(id);

            (input, cancel)
        }

        /// The next turn, its cancel token, and the token that ends it at its
        /// next step boundary.
        fn turn_with_stop(&self, id: &str) -> (String, CancellationToken, CancellationToken) {
            let (input, cancel, soft_stop, _) = self.turn_with_marks(id);

            (input, cancel, soft_stop)
        }

        /// The next turn and the board posts it carries, or `None` for input that
        /// is not a board wake.
        fn turn_board_upto(&self, id: &str) -> Option<u64> {
            let (_, _, _, board_upto) = self.turn_with_marks(id);

            board_upto
        }

        /// The next turn as one text, and the board posts it carries, or `None`
        /// for input that is not a board wake.
        ///
        /// The runtime journals the notice and the text as separate messages;
        /// these tests judge what the registry sent, so they read them joined.
        fn turn_with_marks(
            &self,
            id: &str,
        ) -> (String, CancellationToken, CancellationToken, Option<u64>) {
            match self.next(id) {
                Some(MemberCommand::Turn {
                    notice,
                    input,
                    cancel,
                    soft_stop,
                    ..
                }) => {
                    let (input, upto) = match notice {
                        Some((upto, notice)) if input.is_empty() => (notice, Some(upto)),
                        Some((upto, notice)) => (format!("{notice}\n\n{input}"), Some(upto)),
                        None => (input, None),
                    };

                    (input, cancel, soft_stop, upto)
                }
                other => panic!("{id} was not sent a turn: {other:?}"),
            }
        }
    }

    fn profile(model: &str) -> ChildProfile {
        ChildProfile {
            route: None,
            model: model.to_owned(),
            context_limit: 128_000,
            max_output_tokens: Some(8_192),
            supports_images: None,
            supports_reasoning: None,
            supports_parallel_tool_calls: None,
            reasoning_effort: ReasoningEffort::Default,
            reasoning_profile: ReasoningProfile::unknown(),
        }
    }

    fn request(id: &str) -> SpawnRequest {
        request_with(id, "look around")
    }

    fn request_with(id: &str, prompt: &str) -> SpawnRequest {
        SpawnRequest {
            id: AgentId::new(id),
            role: "researcher".to_owned(),
            prompt: prompt.to_owned(),
            system_prompt: None,
            isolation: Isolation::Shared,
            tools: None,
            profile: profile("test/model"),
            mode: Mode::Coding,
            session_id: "session-1".to_owned(),
            worktree: None,
            name: None,
            group: None,
            swarm: None,
            brief: None,
        }
    }

    fn named(id: &str, name: &str, group: Option<&str>) -> SpawnRequest {
        SpawnRequest {
            name: Some(name.to_owned()),
            group: group.map(str::to_owned),
            ..request(id)
        }
    }

    fn registry_with(limits: AgentLimits) -> (AgentRegistry, FakeLauncher) {
        let registry = AgentRegistry::new(limits);
        let launcher = FakeLauncher::new();

        registry.set_launcher(Arc::new(launcher.clone()));

        (registry, launcher)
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
            "removing a name a child never had changes nothing"
        );
    }

    #[test]
    fn member_names_are_validated_against_the_rules() {
        for name in ["worker", "a", "z9-x", "worker-1", "verifier-12"] {
            assert_eq!(validate_member_name(name), Ok(()), "{name}");
        }

        // The longest legal name is 24 characters: a letter and 23 more.
        assert_eq!(validate_member_name(&"x".repeat(24)), Ok(()));

        let too_long = "x".repeat(25);

        for (name, fragment) in [
            (too_long.as_str(), "1 to 24"),
            ("Worker", "1 to 24"),
            ("1worker", "1 to 24"),
            ("with space", "1 to 24"),
            ("a_b", "1 to 24"),
            ("-leading", "1 to 24"),
            ("", "1 to 24"),
        ] {
            let error = validate_member_name(name).expect_err("refused");

            assert!(error.contains(fragment), "{name}: {error}");
        }

        for name in RESERVED_MEMBER_NAMES {
            let error = validate_member_name(name).expect_err("reserved");

            assert!(error.contains("reserved"), "{name}: {error}");
        }

        // A name that is spelled like a child id would make `@a7` ambiguous.
        for name in ["a1", "a12"] {
            let error = validate_member_name(name).expect_err("an id");

            assert!(error.contains("agent id"), "{name}: {error}");
        }
    }

    #[test]
    fn a_status_word_parses_back_to_its_status_and_nothing_else_does() {
        for status in ChildStatus::ALL {
            assert_eq!(ChildStatus::parse(status.as_str()), Some(status));

            let written = serde_json::to_string(&status).expect("serialized");

            assert_eq!(written, format!("\"{}\"", status.as_str()));
        }

        for word in ["", "Working", "running", "completed", "cancelled", "queued"] {
            assert_eq!(ChildStatus::parse(word), None, "{word:?}");
        }
    }

    #[test]
    fn a_spawn_request_round_trips_through_json() {
        let mut request = request("a1");

        request.name = Some("worker-1".to_owned());
        request.group = Some("worker".to_owned());
        request.system_prompt = Some("be brief".to_owned());
        request.tools = Some(ToolSelection::Edit(vec![ToolEdit {
            tool: "bash".to_owned(),
            add: true,
        }]));
        request.worktree = Some(Worktree {
            path: "/state/dx/worktrees/s1/a1".into(),
            branch: Some("dx/s1/a1".to_owned()),
            base_commit: Some("abc1234".to_owned()),
            ignored_paths: vec!["target".to_owned()],
        });
        request.profile.reasoning_effort = ReasoningEffort::High;
        request.profile.route = Some("openrouter".to_owned());
        request.mode = Mode::Plan;

        let json = serde_json::to_string(&request).expect("serialized");
        let back: SpawnRequest = serde_json::from_str(&json).expect("deserialized");

        assert_eq!(back, request);

        // A journal line written before names existed still loads.
        let mut value = serde_json::to_value(&request).expect("to a value");

        for key in ["name", "group"] {
            value
                .as_object_mut()
                .expect("an object")
                .remove(key)
                .expect("the key was written");
        }

        let older: SpawnRequest = serde_json::from_value(value).expect("deserialized");

        assert_eq!(older.name, None);
        assert_eq!(older.group, None);
    }

    #[test]
    fn registering_a_member_starts_its_first_turn() {
        let (registry, launcher) = registry_with(AgentLimits::default());

        registry.register(request("a1")).expect("registered");

        assert_eq!(registry.working(), 1);
        assert_eq!(registry.summary().as_deref(), Some("1 agent working"));
        assert_eq!(launcher.launches("a1"), 1);
        assert_eq!(launcher.turn("a1").0, "look around");

        let snapshots = registry.snapshots();

        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].status, ChildStatus::Working);
        assert_eq!(snapshots[0].status_label(), "working");
        assert!(!snapshots[0].queued);
        assert_eq!(snapshots[0].role, "researcher");
        assert_eq!(snapshots[0].model, "test/model");
        assert_eq!(snapshots[0].turns, 0);
        assert_eq!(snapshots[0].name, None);
    }

    #[test]
    fn a_member_cannot_be_registered_without_a_runtime() {
        let registry = AgentRegistry::new(AgentLimits::default());

        let error = registry.register(request("a1")).expect_err("no runtime");

        assert!(error.contains("no member runtime installed"), "{error}");
        assert!(registry.is_empty());
    }

    #[test]
    fn a_registered_name_is_taken_until_its_member_is_removed() {
        let (registry, _launcher) = registry_with(AgentLimits::default());

        let bad = registry
            .register(named("a1", "Worker", None))
            .expect_err("not a lowercase name");

        assert!(bad.contains("1 to 24"), "{bad}");

        registry
            .register(named("a1", "worker", Some("worker")))
            .expect("named");

        let duplicate = registry
            .register(named("a2", "worker", Some("worker")))
            .expect_err("a duplicate name");

        assert!(duplicate.contains("already exists"), "{duplicate}");

        registry.remove(&[AgentId::new("a1")]).expect("removed");
        registry
            .register(named("a2", "worker", Some("worker")))
            .expect("the name is free again");
    }

    #[test]
    fn the_per_turn_budget_refuses_more_spawns_and_resets_at_the_next_turn() {
        let (registry, _launcher) = registry_with(AgentLimits {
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

    #[test]
    fn a_spawn_beyond_the_concurrency_cap_waits_instead_of_refusing() {
        let (registry, launcher) = registry_with(AgentLimits {
            max_concurrent: 1,
            max_spawns_per_turn: 16,
        });

        registry.register(request("a1")).expect("first");
        registry.register(request("a2")).expect("second");

        // The cap governs working members, so the second spawn is accepted and
        // its first turn waits.
        assert!(
            registry.check_capacity(1).is_ok(),
            "the concurrency cap still refuses a spawn"
        );
        assert_eq!(registry.working(), 1);
        assert!(launcher.next("a2").is_none());

        let snapshots = registry.snapshots();

        assert_eq!(snapshots[1].status, ChildStatus::Sleeping);
        assert!(snapshots[1].queued);
        assert_eq!(snapshots[1].status_label(), "sleeping (queued)");
    }

    #[test]
    fn a_soft_stop_cancels_the_turn_of_the_members_that_are_working() {
        let (registry, launcher) = registry_with(AgentLimits::default());

        registry.register(request("a1")).expect("a1");
        registry.register(request("a2")).expect("a2");

        let (_, _, stop) = launcher.turn_with_stop("a1");
        let (_, _, other) = launcher.turn_with_stop("a2");

        // a2 finishes before the stop, so only a1 has a turn left to end.
        registry.end_turn(report("a2", ChildStatus::Sleeping), &AgentId::root());

        let stopped = registry.soft_stop(&[AgentId::new("a1"), AgentId::new("a2")]);

        assert_eq!(stopped, vec![AgentId::new("a1")]);
        assert!(stop.is_cancelled(), "the working member's turn is stopped");
        assert!(
            !other.is_cancelled(),
            "a member with no turn has nothing to stop"
        );
    }

    #[test]
    fn a_wake_beyond_the_concurrency_cap_waits_for_a_slot() {
        let (registry, launcher) = registry_with(AgentLimits {
            max_concurrent: 2,
            max_spawns_per_turn: 16,
        });

        registry.register(request_with("a1", "first")).expect("a1");
        registry.register(request_with("a2", "second")).expect("a2");
        registry.register(request_with("a3", "third")).expect("a3");

        assert_eq!(launcher.turn("a1").0, "first");
        assert_eq!(launcher.turn("a2").0, "second");
        assert!(
            launcher.next("a3").is_none(),
            "the third member has no slot yet"
        );
        assert_eq!(registry.snapshots()[2].status_label(), "sleeping (queued)");
        assert_eq!(registry.working(), 2);

        // The slot a1 frees goes to the member that has waited longest.
        registry.end_turn(report("a1", ChildStatus::Sleeping), &AgentId::root());

        assert_eq!(launcher.turn("a3").0, "third");
        assert_eq!(registry.working(), 2);

        registry.end_turn(report("a2", ChildStatus::Sleeping), &AgentId::root());

        assert!(launcher.next("a3").is_none(), "a3 is the only one left");
        assert_eq!(registry.working(), 1);
    }

    #[test]
    fn promoting_a_queued_turn_keeps_its_pending_cancellation_scope() {
        let (registry, launcher) = registry_with(AgentLimits {
            max_concurrent: 1,
            max_spawns_per_turn: 16,
        });
        let queued = AgentId::new("a2");

        registry.register(request_with("a1", "first")).expect("a1");
        registry.register(request_with("a2", "second")).expect("a2");

        let pending = registry
            .turn_cancel(&queued)
            .expect("the queued turn has a cancellation scope");
        assert!(!pending.is_cancelled());

        registry.end_turn(report("a1", ChildStatus::Sleeping), &AgentId::root());
        let (_, promoted) = launcher.turn("a2");

        registry.pause(std::slice::from_ref(&queued));
        assert!(
            pending.is_cancelled(),
            "pausing the promoted member cancels the queued turn's original scope"
        );
        assert!(promoted.is_cancelled());
    }

    #[test]
    fn a_paused_queued_member_gets_a_fresh_scope_when_woken() {
        let (registry, launcher) = registry_with(AgentLimits {
            max_concurrent: 1,
            max_spawns_per_turn: 16,
        });
        let queued = AgentId::new("a2");

        registry.register(request_with("a1", "first")).expect("a1");
        registry.register(request_with("a2", "second")).expect("a2");

        let pending = registry
            .turn_cancel(&queued)
            .expect("the queued turn has a cancellation scope");

        assert_eq!(
            registry.pause(std::slice::from_ref(&queued)),
            vec![queued.clone()]
        );
        assert!(pending.is_cancelled());

        registry.end_turn(report("a1", ChildStatus::Sleeping), &AgentId::root());
        assert_eq!(
            registry.wake(&queued, "later".to_owned()),
            Ok(WakeOutcome::Started)
        );

        let (input, fresh) = launcher.turn("a2");
        assert_eq!(input, "later");
        assert!(
            !fresh.is_cancelled(),
            "a new turn must not reuse a paused queued turn's cancelled scope"
        );

        registry.pause(std::slice::from_ref(&queued));
        assert!(fresh.is_cancelled());
    }

    #[test]
    fn queued_wakes_start_in_the_order_they_arrived() {
        let (registry, launcher) = registry_with(AgentLimits {
            max_concurrent: 1,
            max_spawns_per_turn: 16,
        });
        let parent = AgentId::root();

        for id in ["a1", "a2", "a3", "a4"] {
            registry.register(request_with(id, "first")).expect(id);
        }

        assert_eq!(launcher.turn("a1").0, "first");

        // Park the whole roster, then wake three members while the fourth holds
        // the only slot.
        registry.pause_all();

        for id in ["a1", "a2", "a3", "a4"] {
            registry.end_turn(report(id, ChildStatus::Paused), &parent);
        }

        let wake = |id: &str, input: &str| registry.wake(&AgentId::new(id), input.to_owned());

        assert_eq!(wake("a4", "hold the slot"), Ok(WakeOutcome::Started));
        assert_eq!(wake("a3", "third"), Ok(WakeOutcome::Queued));
        assert_eq!(wake("a2", "second"), Ok(WakeOutcome::Queued));
        assert_eq!(wake("a1", "first"), Ok(WakeOutcome::Queued));

        assert_eq!(launcher.turn("a4").0, "hold the slot");

        registry.end_turn(report("a4", ChildStatus::Sleeping), &parent);

        assert_eq!(launcher.turn("a3").0, "third");

        registry.end_turn(report("a3", ChildStatus::Sleeping), &parent);

        assert_eq!(launcher.turn("a2").0, "second");

        registry.end_turn(report("a2", ChildStatus::Sleeping), &parent);

        assert_eq!(launcher.turn("a1").0, "first");
    }

    #[test]
    fn held_wakes_wait_for_release_and_keep_their_order() {
        let (registry, launcher) = registry_with(AgentLimits::default());
        let id = AgentId::new("a1");
        let parent = AgentId::root();

        registry.register(request_with("a1", "first")).expect("a1");
        assert_eq!(launcher.turn("a1").0, "first");
        registry.end_turn(report("a1", ChildStatus::Sleeping), &parent);

        let hold = registry.hold_wakes();
        assert_eq!(
            registry.wake(&id, "second".to_owned()),
            Ok(WakeOutcome::Queued)
        );
        assert_eq!(
            registry.wake(&id, "third".to_owned()),
            Ok(WakeOutcome::Queued)
        );
        assert!(
            launcher.next("a1").is_none(),
            "a held wake must not start while the hold is active"
        );

        drop(hold);
        assert_eq!(launcher.turn("a1").0, "second");
        registry.end_turn(report("a1", ChildStatus::Sleeping), &parent);
        assert_eq!(launcher.turn("a1").0, "third");
    }

    #[test]
    fn a_held_wake_requeued_during_flush_keeps_its_arrival_order() {
        let (registry, launcher) = registry_with(AgentLimits::default());
        let id = AgentId::new("a1");
        let parent = AgentId::root();

        registry.register(request_with("a1", "first")).expect("a1");
        assert_eq!(launcher.turn("a1").0, "first");
        registry.end_turn(report("a1", ChildStatus::Sleeping), &parent);

        let hold = registry.hold_wakes();
        assert_eq!(
            registry.wake(&id, "second".to_owned()),
            Ok(WakeOutcome::Queued)
        );
        assert_eq!(
            registry.wake(&id, "third".to_owned()),
            Ok(WakeOutcome::Queued)
        );

        // Simulate a flush that popped the first held wake before another hold
        // arrived: requeueing it must put it back at the front, not the tail.
        let popped = registry
            .lock_inner()
            .held_wakes
            .pop_front()
            .expect("held wake");
        assert_eq!(
            registry.wake_with_mode(&popped.0, popped.1, true),
            Ok((WakeOutcome::Queued, true))
        );

        drop(hold);
        assert_eq!(launcher.turn("a1").0, "second");
        registry.end_turn(report("a1", ChildStatus::Sleeping), &parent);
        assert_eq!(launcher.turn("a1").0, "third");
    }

    #[test]
    fn member_compaction_holds_wakes_until_released_in_order() {
        let (registry, launcher) = registry_with(AgentLimits {
            max_concurrent: 4,
            max_spawns_per_turn: 16,
        });
        let parent = AgentId::root();

        registry.register(request_with("a1", "first")).expect("a1");
        registry.register(request_with("a2", "other")).expect("a2");
        assert_eq!(launcher.turn("a1").0, "first");
        assert_eq!(launcher.turn("a2").0, "other");
        registry.end_turn(report("a1", ChildStatus::Sleeping), &parent);
        registry.end_turn(report("a2", ChildStatus::Sleeping), &parent);

        let a1 = AgentId::new("a1");
        let a2 = AgentId::new("a2");
        let _receiver = registry.compact_member(&a1).expect("a1 compacts");
        let Some(MemberCommand::Compact { hold, reply, .. }) = launcher.next("a1") else {
            panic!("a1 was not sent a compaction");
        };
        assert!(registry.target_is_compacting("a1"));
        assert!(!registry.target_is_compacting("a2"));
        assert_eq!(
            registry.wake(&a1, "held".to_owned()),
            Ok(WakeOutcome::Queued)
        );
        assert!(launcher.next("a1").is_none(), "a1 woke during compaction");
        assert!(launcher.next("a2").is_none(), "a2 woke during compaction");
        assert_eq!(
            registry.wake(&a2, "other wake".to_owned()),
            Ok(WakeOutcome::Queued)
        );
        assert!(launcher.next("a2").is_none(), "a2 woke during compaction");

        drop(hold);
        assert!(!registry.target_is_compacting("a1"));
        let _ = reply.send(Ok(CompactionOutcome::Compacted));
        assert_eq!(launcher.turn("a1").0, "held");
        assert_eq!(launcher.turn("a2").0, "other wake");
    }

    #[test]
    fn member_compaction_cancels_the_active_turn_immediately() {
        let (registry, launcher) = registry_with(AgentLimits::default());
        registry.register(request_with("a1", "first")).expect("a1");
        let (_, running) = launcher.turn("a1");
        let a1 = AgentId::new("a1");

        let _receiver = registry.compact_member(&a1).expect("a1 compacts");
        assert!(
            running.is_cancelled(),
            "the active member turn was not cancelled"
        );
        let Some(MemberCommand::Compact { hold, .. }) = launcher.next("a1") else {
            panic!("a1 was not sent a compaction");
        };
        drop(hold);
    }

    #[test]
    fn held_turn_end_waits_to_start_queued_member_work() {
        let (registry, launcher) = registry_with(AgentLimits {
            max_concurrent: 1,
            max_spawns_per_turn: 16,
        });
        let parent = AgentId::root();

        registry.register(request_with("a1", "first")).expect("a1");
        registry.register(request_with("a2", "second")).expect("a2");
        assert_eq!(launcher.turn("a1").0, "first");

        let hold = registry.hold_wakes();
        registry.end_turn(report("a1", ChildStatus::Sleeping), &parent);
        assert!(
            launcher.next("a2").is_none(),
            "queued member work must wait for the hold"
        );

        drop(hold);
        assert_eq!(launcher.turn("a2").0, "second");
    }

    fn single_slot_during_cancelled_report() -> (AgentRegistry, FakeLauncher) {
        let (registry, launcher) = registry_with(AgentLimits {
            max_concurrent: 1,
            max_spawns_per_turn: 16,
        });
        for id in ["a1", "a2", "a3"] {
            registry.register(request_with(id, "old")).expect(id);
        }
        let (_, old) = launcher.turn("a1");
        registry.pause_all_for_cancellation();
        assert!(old.is_cancelled());
        registry.release_work_admission();

        assert_eq!(
            registry.wake(&AgentId::new("a2"), "hold".into()),
            Ok(WakeOutcome::Started)
        );
        assert_eq!(launcher.turn("a2").0, "hold");
        assert_eq!(
            registry.wake(&AgentId::new("a1"), "fresh".into()),
            Ok(WakeOutcome::Queued)
        );
        (registry, launcher)
    }

    #[test]
    fn deferred_wake_keeps_its_place_when_report_precedes_free_slot() {
        for status in [ChildStatus::Paused, ChildStatus::Sleeping] {
            let (registry, launcher) = single_slot_during_cancelled_report();
            let parent = AgentId::root();
            let id = AgentId::new("a1");
            let queued = registry.turn_cancel(&id).expect("queued scope");
            assert_eq!(
                registry.wake(&AgentId::new("a3"), "later".into()),
                Ok(WakeOutcome::Queued)
            );
            assert_eq!(
                registry.wake(&id, "follow-up".into()),
                Ok(WakeOutcome::Queued)
            );
            assert!(launcher.next("a1").is_none() && launcher.next("a3").is_none());

            registry.end_turn(report("a1", status), &parent);
            assert!(launcher.next("a1").is_none() && launcher.next("a3").is_none());
            registry.end_turn(report("a2", ChildStatus::Sleeping), &parent);
            assert!(
                launcher.next("a3").is_none(),
                "later wake overtook a1 after {status:?}"
            );
            let (input, running) = launcher.turn("a1");
            assert_eq!(input, "fresh\n\nfollow-up");
            assert!(!running.is_cancelled());
            queued.cancel();
            assert!(running.is_cancelled());

            registry.end_turn(report("a1", ChildStatus::Paused), &parent);
            assert_eq!(launcher.turn("a3").0, "later");
            registry.end_turn(report("a3", ChildStatus::Sleeping), &parent);
            assert!(launcher.next("a1").is_none() && launcher.next("a3").is_none());
            assert!(registry.pending(&[]).is_empty());
        }
    }

    #[test]
    fn deferred_wake_does_not_block_a_free_slot_or_start_before_its_report() {
        let (registry, launcher) = single_slot_during_cancelled_report();
        let parent = AgentId::root();
        assert_eq!(
            registry.wake(&AgentId::new("a3"), "ready".into()),
            Ok(WakeOutcome::Queued)
        );
        registry.end_turn(report("a2", ChildStatus::Sleeping), &parent);
        assert_eq!(launcher.turn("a3").0, "ready");
        registry.end_turn(report("a3", ChildStatus::Sleeping), &parent);
        assert!(launcher.next("a1").is_none());
        assert_eq!(registry.pending(&[]), [AgentId::new("a1")]);
        registry.end_turn(report("a1", ChildStatus::Paused), &parent);
        assert_eq!(launcher.turn("a1").0, "fresh");
        registry.end_turn(report("a1", ChildStatus::Sleeping), &parent);
        assert!(registry.pending(&[]).is_empty());
    }

    #[test]
    fn deferred_wake_is_discarded_on_repeated_cancellation_removal_or_failure() {
        for outcome in [
            ChildStatus::Paused,
            ChildStatus::Removed,
            ChildStatus::Failed,
        ] {
            let (registry, launcher) = single_slot_during_cancelled_report();
            let parent = AgentId::root();
            let id = AgentId::new("a1");
            let queued = registry.turn_cancel(&id).expect("queued scope");
            if outcome == ChildStatus::Paused {
                registry.pause_all_for_cancellation();
                assert!(queued.is_cancelled());
                registry.release_work_admission();
            } else if outcome == ChildStatus::Removed {
                registry.remove(std::slice::from_ref(&id)).expect("remove");
                assert!(queued.is_cancelled());
            }
            let status = if outcome == ChildStatus::Failed {
                ChildStatus::Failed
            } else {
                ChildStatus::Paused
            };
            registry.end_turn(report("a1", status), &parent);
            assert!(queued.is_cancelled(), "{outcome:?}");
            assert!(registry.pending(std::slice::from_ref(&id)).is_empty());
            registry.end_turn(report("a2", ChildStatus::Paused), &parent);
            assert!(launcher.next("a1").is_none());
            assert!(registry.pending(&[]).is_empty());
        }
    }

    #[test]
    fn deferred_wake_after_a_second_pause_has_a_new_queue_position() {
        let (registry, launcher) = single_slot_during_cancelled_report();
        let parent = AgentId::root();
        let id = AgentId::new("a1");
        registry.pause_all_for_cancellation();
        registry.release_work_admission();
        registry.end_turn(report("a2", ChildStatus::Paused), &parent);
        assert!(registry.pending(&[]).is_empty());

        // Queue a3 first this time. A stale position for a1 would let its
        // replacement wake overtake a3 when the slot becomes available.
        registry.register(request_with("a4", "hold")).expect("a4");
        assert_eq!(launcher.turn("a4").0, "hold");
        assert_eq!(
            registry.wake(&AgentId::new("a3"), "first".into()),
            Ok(WakeOutcome::Queued)
        );
        assert_eq!(
            registry.wake(&id, "replacement".into()),
            Ok(WakeOutcome::Queued)
        );
        registry.end_turn(report("a1", ChildStatus::Sleeping), &parent);
        registry.end_turn(report("a4", ChildStatus::Sleeping), &parent);
        assert!(launcher.next("a1").is_none());
        assert_eq!(launcher.turn("a3").0, "first");
        registry.end_turn(report("a3", ChildStatus::Sleeping), &parent);
        assert_eq!(launcher.turn("a1").0, "replacement");
        registry.end_turn(report("a1", ChildStatus::Sleeping), &parent);
        assert!(registry.pending(&[]).is_empty());
    }

    #[test]
    fn named_pause_gives_the_slot_to_the_earliest_eligible_wake_before_new_arrivals() {
        let (registry, launcher) = single_slot_during_cancelled_report();
        let parent = AgentId::root();
        assert_eq!(
            registry.wake(&AgentId::new("a3"), "ready".into()),
            Ok(WakeOutcome::Queued)
        );
        registry.pause(&[AgentId::new("a2")]);
        registry.register(request_with("a4", "new")).expect("a4");
        assert!(launcher.next("a4").is_none(), "new arrival stole the slot");
        assert_eq!(launcher.turn("a3").0, "ready");
        registry.end_turn(report("a2", ChildStatus::Paused), &parent);
        registry.end_turn(report("a1", ChildStatus::Sleeping), &parent);
        assert!(launcher.next("a1").is_none() && launcher.next("a3").is_none());
        registry.end_turn(report("a3", ChildStatus::Sleeping), &parent);
        assert_eq!(launcher.turn("a1").0, "fresh");
        registry.end_turn(report("a1", ChildStatus::Sleeping), &parent);
        assert_eq!(launcher.turn("a4").0, "new");
        registry.end_turn(report("a4", ChildStatus::Sleeping), &parent);
        assert!(registry.pending(&[]).is_empty());
    }

    /// A wake that arrives while the member works goes to the running turn's
    /// steering queue, which is the same queue root steering uses, so the member
    /// acts on it in the turn it is about. Nothing is buffered for a later turn.
    #[test]
    fn a_wake_while_working_goes_to_the_running_turns_steering_queue() {
        let (registry, launcher) = registry_with(AgentLimits::default());
        let id = AgentId::new("a1");

        registry.register(request("a1")).expect("registered");
        assert_eq!(launcher.turn("a1").0, "look around");

        // The live loop shares the queue its agent drains at a step boundary.
        let steering = Steering::default();

        registry.attach_steering(&id, steering.clone());

        assert_eq!(
            registry.wake(&id, "and look here".to_owned()),
            Ok(WakeOutcome::Steered)
        );
        assert_eq!(
            registry.wake_board(&id, "<board_notice>#3</board_notice>".to_owned(), 3),
            Ok(WakeOutcome::Steered)
        );
        assert!(
            launcher.next("a1").is_none(),
            "a mid-turn wake does not start a turn"
        );

        let inputs = steering.drain();

        assert_eq!(
            inputs
                .iter()
                .flat_map(|input| input.messages())
                .collect::<Vec<_>>(),
            vec![
                "and look here".to_owned(),
                "<board_notice>#3</board_notice>".to_owned(),
            ],
            "the input is queued for the running turn, in arrival order"
        );
        assert_eq!(
            inputs[1].notice_upto(),
            Some(3),
            "the notice keeps its mark"
        );
        assert!(
            inputs[0].delivered,
            "a direct message keeps its delivery provenance"
        );
        assert!(
            !inputs[1].delivered,
            "a board notice is not a delivered direct message"
        );

        registry.end_turn(report("a1", ChildStatus::Sleeping), &AgentId::root());

        assert!(
            launcher.next("a1").is_none(),
            "a turn that was handed the input owes no second turn"
        );
        assert!(registry.pending(std::slice::from_ref(&id)).is_empty());
    }

    /// A queued notice is dropped when the member reads those posts itself
    /// before its next step boundary: the same post is never handed over twice
    /// in one turn. A steer that rode with the notice still runs.
    #[test]
    fn a_queued_notice_the_member_reads_mid_turn_is_dropped() {
        let (registry, _launcher) = registry_with(AgentLimits::default());
        let id = AgentId::new("a1");

        registry.register(request("a1")).expect("registered");

        let steering = Steering::default();

        registry.attach_steering(&id, steering.clone());

        assert_eq!(
            registry.wake_board(&id, "<board_notice>#8</board_notice>".to_owned(), 8),
            Ok(WakeOutcome::Steered)
        );
        assert_eq!(
            registry.wake_board_message(
                &id,
                "<board_notice>#9</board_notice>".to_owned(),
                9,
                "steer: use the lexer".to_owned(),
            ),
            Ok(WakeOutcome::Steered)
        );

        // The step the member is running reads the board itself, so it has
        // already been shown both posts.
        registry.board_seen(&id, 9);

        let inputs = steering.drain();

        assert_eq!(
            inputs
                .iter()
                .flat_map(|input| input.messages())
                .collect::<Vec<_>>(),
            vec!["steer: use the lexer".to_owned()],
            "a notice the member read itself is not delivered again"
        );
        assert_eq!(inputs[0].notice_upto(), None);
    }

    /// A queued notice survives a partial read: it still carries a post the
    /// member has not seen, and dropping it would lose that post.
    #[test]
    fn a_queued_notice_with_newer_posts_survives_a_partial_read() {
        let (registry, _launcher) = registry_with(AgentLimits::default());
        let id = AgentId::new("a1");

        registry.register(request("a1")).expect("registered");

        let steering = Steering::default();

        registry.attach_steering(&id, steering.clone());

        assert_eq!(
            registry.wake_board(&id, "<board_notice>#8 #9</board_notice>".to_owned(), 9),
            Ok(WakeOutcome::Steered)
        );
        registry.board_seen(&id, 8);

        let inputs = steering.drain();

        assert_eq!(inputs.len(), 1, "the notice still carries post #9");
        assert_eq!(inputs[0].notice_upto(), Some(9));
    }

    /// A wake that is steered as the turn ends reached no step boundary, so the
    /// member still owes it: it becomes the next turn's input instead of sitting
    /// in a queue nobody will drain.
    #[test]
    fn a_wake_steered_as_the_turn_ends_starts_the_next_one() {
        let (registry, launcher) = registry_with(AgentLimits::default());
        let id = AgentId::new("a1");

        registry.register(request("a1")).expect("registered");
        assert_eq!(launcher.turn("a1").0, "look around");

        registry.attach_steering(&id, Steering::default());
        assert_eq!(
            registry.wake(&id, "one more thing".to_owned()),
            Ok(WakeOutcome::Steered)
        );

        // The turn ends without another boundary: the input is still owed.
        registry.end_turn(report("a1", ChildStatus::Sleeping), &AgentId::root());

        assert_eq!(launcher.turn("a1").0, "one more thing");
    }

    #[tokio::test]
    async fn cancelled_steering_is_discarded_before_announcement_release() {
        late_success_after_cancelling_steering(false).await;
    }

    #[tokio::test]
    async fn cancelled_steering_is_discarded_after_announcement_release() {
        late_success_after_cancelling_steering(true).await;
    }

    async fn late_success_after_cancelling_steering(release_first: bool) {
        let (registry, launcher) = registry_with(AgentLimits::default());
        let id = AgentId::new("a1");
        let agents = std::slice::from_ref(&id);
        registry.register(request("a1")).expect("registered");
        let (_, cancel) = launcher.turn("a1");
        registry.attach_steering(&id, Steering::default());
        assert_eq!(
            registry.wake_board_message(&id, "post #4".into(), 4, "obsolete".into()),
            Ok(WakeOutcome::Steered)
        );
        assert_eq!(registry.pause_all_for_cancellation(), agents);
        assert!(cancel.is_cancelled());

        // The agent already finished successfully before the pause, but its
        // final report can race publication of the pause announcement.
        if release_first {
            registry.release_work_admission();
        }
        registry.end_turn(report("a1", ChildStatus::Sleeping), &AgentId::root());
        if !release_first {
            registry.release_work_admission();
        }
        assert!(launcher.next("a1").is_none(), "unsolicited turn");
        assert!(registry.pending(agents).is_empty(), "stranded input");
        assert!(matches!(
            futures_util::poll!(Box::pin(registry.wait_for_change(agents, None))),
            std::task::Poll::Ready(true)
        ));
        assert_eq!(registry.delivered_board(&id), 0);
        assert_eq!(
            registry.wake_board_message(&id, "post #4".into(), 4, "fresh".into()),
            Ok(WakeOutcome::Started)
        );
        let (input, _, _, upto) = launcher.turn_with_marks("a1");
        assert_eq!(upto, Some(4));
        assert_eq!(input, "post #4\n\nfresh");
        registry.end_turn(report("a1", ChildStatus::Sleeping), &AgentId::root());
        assert!(launcher.next("a1").is_none());
        assert!(registry.pending(agents).is_empty());
    }

    #[test]
    fn fresh_wake_during_cancelled_report_survives_and_remains_cancellable() {
        for status in [ChildStatus::Sleeping, ChildStatus::Paused] {
            let (registry, launcher) = registry_with(AgentLimits::default());
            let id = AgentId::new("a1");
            let parent = AgentId::root();
            let agents = std::slice::from_ref(&id);
            registry.register(request("a1")).expect("registered");
            let (_, old) = launcher.turn("a1");
            registry.attach_steering(&id, Steering::default());
            assert_eq!(
                registry.wake_board_message(&id, "post #4".into(), 4, "obsolete".into()),
                Ok(WakeOutcome::Steered)
            );
            assert_eq!(registry.pause_all_for_cancellation(), agents);
            assert!(old.is_cancelled());
            registry.release_work_admission();

            // Explicit input and its follow-up arrive after publication but
            // before the cancelled turn finishes journaling its report.
            assert_eq!(
                registry.wake_board_message(&id, "post #4".into(), 4, "fresh".into()),
                Ok(WakeOutcome::Queued)
            );
            let fresh = registry.turn_cancel(&id).expect("fresh cancellation scope");
            assert_eq!(
                registry.wake(&id, "follow-up".into()),
                Ok(WakeOutcome::Queued)
            );
            assert!(launcher.next("a1").is_none());

            registry.end_turn(report("a1", status), &parent);
            assert_eq!(registry.report(&id).expect("old report").status, status);
            assert_eq!(registry.notices_for(&parent).drain().len(), 1);
            assert_eq!(registry.pending(agents), agents);
            assert_eq!(registry.delivered_board(&id), 0);
            let (input, cancel, _, upto) = launcher.turn_with_marks("a1");
            assert_eq!(input, "post #4\n\nfresh\n\nfollow-up");
            assert_eq!(upto, Some(4));
            assert!(launcher.next("a1").is_none(), "duplicate turn");
            assert!(!fresh.is_cancelled());
            assert_eq!(registry.pause_all_for_cancellation(), agents);
            assert!(fresh.is_cancelled() && cancel.is_cancelled());
            registry.end_turn(report("a1", ChildStatus::Paused), &parent);
            registry.release_work_admission();
            assert!(launcher.next("a1").is_none());
            assert!(registry.pending(agents).is_empty());
        }
    }

    /// A turn that was interrupted drops what it never delivered, exactly as it
    /// drops the input buffered behind it: the posts stay unread and are carried
    /// by the next wake.
    #[test]
    fn a_wake_steered_into_an_interrupted_turn_is_dropped() {
        let (registry, launcher) = registry_with(AgentLimits::default());
        let id = AgentId::new("a1");

        registry.register(request("a1")).expect("registered");
        assert_eq!(launcher.turn("a1").0, "look around");

        registry.attach_steering(&id, Steering::default());
        assert_eq!(
            registry.wake_board(&id, "<board_notice>#4</board_notice>".to_owned(), 4),
            Ok(WakeOutcome::Steered)
        );

        registry.end_turn(report("a1", ChildStatus::Paused), &AgentId::root());

        assert!(
            launcher.next("a1").is_none(),
            "an interrupted turn was rescheduled instead of dropped"
        );
        assert!(
            registry.pending(std::slice::from_ref(&id)).is_empty(),
            "a dropped steer leaves nothing pending"
        );
    }

    /// A member that is working before its loop attached the steering queue has
    /// nowhere to take the input, so it waits for the next turn rather than being
    /// lost or interrupting the turn.
    #[test]
    fn a_wake_while_working_is_buffered_and_runs_as_the_next_turn() {
        let (registry, launcher) = registry_with(AgentLimits::default());
        let id = AgentId::new("a1");

        registry
            .register(request_with("a1", "look around"))
            .expect("registered");

        assert_eq!(launcher.turn("a1").0, "look around");

        assert_eq!(
            registry.wake(&id, "and look here".to_owned()),
            Ok(WakeOutcome::Buffered)
        );
        assert_eq!(
            registry.wake(&id, "also here".to_owned()),
            Ok(WakeOutcome::Buffered)
        );
        assert!(
            launcher.next("a1").is_none(),
            "a buffered input does not interrupt the turn"
        );
        assert_eq!(
            registry.pending(std::slice::from_ref(&id)),
            vec![id.clone()]
        );

        registry.end_turn(report("a1", ChildStatus::Sleeping), &AgentId::root());

        assert_eq!(launcher.turn("a1").0, "and look here\n\nalso here");
        assert_eq!(registry.working(), 1);
        assert_eq!(registry.pending(&[id]), vec![AgentId::new("a1")]);
    }

    #[test]
    fn removed_and_failed_members_cannot_be_woken() {
        let (registry, _launcher) = registry_with(AgentLimits::default());

        registry.register(request("a1")).expect("first");
        registry.register(request("a2")).expect("second");
        registry.end_turn(report("a1", ChildStatus::Failed), &AgentId::root());
        registry.remove(&[AgentId::new("a2")]).expect("removed");

        let failed = registry
            .wake(&AgentId::new("a1"), "again".to_owned())
            .expect_err("failed");

        assert!(failed.contains("failed"), "{failed}");

        let removed = registry
            .wake(&AgentId::new("a2"), "again".to_owned())
            .expect_err("removed");

        assert!(removed.contains("removed"), "{removed}");

        let unknown = registry
            .wake(&AgentId::new("a9"), "hello".to_owned())
            .expect_err("unknown");

        assert!(unknown.contains("unknown agent"), "{unknown}");
    }

    #[test]
    fn removing_is_permanent_and_validates_every_id_first() {
        let (registry, launcher) = registry_with(AgentLimits::default());

        registry.register(request("a1")).expect("first");
        registry.register(request("a2")).expect("second");

        let error = registry
            .remove(&[AgentId::new("a1"), AgentId::new("a9")])
            .expect_err("unknown id");

        assert!(error.contains("unknown agent"), "{error}");
        assert_eq!(
            registry.snapshots()[0].status,
            ChildStatus::Working,
            "a refused removal changed something"
        );
        assert!(!launcher.lifetime("a1").is_cancelled());

        assert_eq!(
            registry.remove(&[AgentId::new("a1")]).expect("removed"),
            vec![AgentId::new("a1")]
        );

        let snapshots = registry.snapshots();

        assert_eq!(snapshots[0].status, ChildStatus::Removed);
        assert_eq!(snapshots[0].status_label(), "removed");
        assert!(launcher.lifetime("a1").is_cancelled());
        assert!(registry.notices_for(&AgentId::root()).is_empty());

        let again = registry
            .remove(&[AgentId::new("a1")])
            .expect_err("removal is permanent");

        assert!(again.contains("already removed"), "{again}");
        assert!(registry.has_members(), "a2 is still a member");
    }

    #[test]
    fn pausing_all_cancels_the_turn_and_drops_the_queue() {
        let (registry, launcher) = registry_with(AgentLimits {
            max_concurrent: 1,
            max_spawns_per_turn: 16,
        });
        let parent = AgentId::root();

        registry.register(request_with("a1", "first")).expect("a1");
        registry.register(request_with("a2", "second")).expect("a2");

        let (_, cancel) = launcher.turn("a1");
        assert!(!cancel.is_cancelled());

        assert_eq!(
            registry.pause_all(),
            vec![AgentId::new("a1"), AgentId::new("a2")]
        );
        assert!(
            cancel.is_cancelled(),
            "the in-flight turn was not cancelled"
        );

        let snapshots = registry.snapshots();

        assert_eq!(snapshots[0].status, ChildStatus::Paused);
        assert_eq!(snapshots[1].status, ChildStatus::Paused);
        assert!(!snapshots[1].queued);
        assert_eq!(registry.working(), 0);
        assert!(registry.pause_all().is_empty(), "nothing is left to pause");

        // The waiting input is dropped, not run on a later turn.
        registry.end_turn(report("a1", ChildStatus::Paused), &parent);
        registry.end_turn(report("a2", ChildStatus::Paused), &parent);

        assert!(
            launcher.next("a1").is_none(),
            "a paused turn was rescheduled instead of dropped"
        );

        // The next wake carries the new input alone: "second" was discarded.
        assert_eq!(
            registry.wake(&AgentId::new("a2"), "new".to_owned()),
            Ok(WakeOutcome::Started)
        );
        assert_eq!(launcher.turn("a2").0, "new");
    }

    #[test]
    fn pausing_named_members_leaves_the_rest_of_the_roster_running() {
        let (registry, launcher) = registry_with(AgentLimits::default());

        registry.register(request_with("a1", "first")).expect("a1");
        registry.register(request_with("a2", "second")).expect("a2");

        assert_eq!(launcher.turn("a1").0, "first");
        assert_eq!(launcher.turn("a2").0, "second");

        assert_eq!(
            registry.pause(&[AgentId::new("a1")]),
            vec![AgentId::new("a1")]
        );

        assert_eq!(
            registry.snapshots()[0].status,
            ChildStatus::Paused,
            "the named member is paused"
        );
        assert_eq!(
            registry.snapshots()[1].status,
            ChildStatus::Working,
            "a member the caller did not name keeps working"
        );
        assert_eq!(registry.working(), 1);

        // An idle member and an unknown id change nothing and report nothing.
        registry.register(request_with("a3", "third")).ok();
        assert_eq!(registry.pause(&[AgentId::new("a9")]), Vec::<AgentId>::new());
    }

    #[test]
    fn removing_a_member_hands_its_slot_to_the_member_waiting_longest() {
        let (registry, launcher) = registry_with(AgentLimits {
            max_concurrent: 2,
            max_spawns_per_turn: 16,
        });

        registry.register(request_with("a1", "first")).expect("a1");
        registry.register(request_with("a2", "second")).expect("a2");
        registry.register(request_with("a3", "third")).expect("a3");

        assert_eq!(launcher.turn("a1").0, "first");
        assert_eq!(launcher.turn("a2").0, "second");
        assert!(launcher.next("a3").is_none(), "a3 waits for a slot");
        assert_eq!(registry.working(), 2);

        registry.remove(&[AgentId::new("a1")]).expect("removed");

        // The removed member's slot goes to the member that has waited longest,
        // so the roster is back to two working members and nothing is stranded.
        assert_eq!(
            launcher.turn("a3").0,
            "third",
            "the slot the removal freed was never handed on"
        );
        assert_eq!(registry.working(), 2);
        assert!(
            registry
                .wake(&AgentId::new("a1"), "again".to_owned())
                .is_err()
        );
    }

    #[test]
    fn a_paused_turn_drops_its_buffered_input() {
        let (registry, launcher) = registry_with(AgentLimits::default());
        let id = AgentId::new("a1");

        registry.register(request("a1")).expect("registered");
        assert_eq!(launcher.turn("a1").0, "look around");
        assert_eq!(
            registry.wake(&id, "later".to_owned()),
            Ok(WakeOutcome::Buffered)
        );
        assert_eq!(
            registry.pending(std::slice::from_ref(&id)),
            vec![id.clone()]
        );

        registry.end_turn(report("a1", ChildStatus::Paused), &AgentId::root());

        // Input queued against a turn that was interrupted never runs, so the
        // member must not look pending either.
        assert!(
            registry.pending(std::slice::from_ref(&id)).is_empty(),
            "a paused member still looks pending"
        );
        assert!(
            launcher.next("a1").is_none(),
            "a paused turn was rescheduled instead of dropped"
        );

        // The next wake starts from the new input alone.
        assert_eq!(
            registry.wake(&id, "new".to_owned()),
            Ok(WakeOutcome::Started)
        );
        assert_eq!(launcher.turn("a1").0, "new");
    }

    /// A runtime that drops the handle behaves like a loop that exited at once.
    #[derive(Clone, Default)]
    struct DroppingLauncher {
        launches: Arc<Mutex<u32>>,
    }

    impl MemberLauncher for DroppingLauncher {
        fn launch(&self, _request: SpawnRequest, _handle: MemberHandle) {
            *self.launches.lock().expect("launcher lock") += 1;
        }
    }

    #[test]
    fn a_member_whose_loop_is_gone_fails_instead_of_swallowing_its_turn() {
        let registry = AgentRegistry::new(AgentLimits::default());
        let launcher = DroppingLauncher::default();

        registry.set_launcher(Arc::new(launcher.clone()));

        // The runtime drops the handle, so nothing ever reads the first turn.
        registry.register(request("a1")).expect("registered");
        registry.end_turn(report("a1", ChildStatus::Sleeping), &AgentId::root());

        let error = registry
            .wake(&AgentId::new("a1"), "again".to_owned())
            .expect_err("the loop is gone");

        assert!(error.contains("no live member loop"), "{error}");

        let snapshots = registry.snapshots();

        assert_eq!(snapshots[0].status, ChildStatus::Failed);
        assert!(!snapshots[0].queued);
        assert!(
            registry.pending(&[]).is_empty(),
            "a member that cannot run still looks pending"
        );
        assert!(
            registry
                .wake(&AgentId::new("a1"), "again".to_owned())
                .is_err()
        );
    }

    /// A member keeps the mode it was spawned in across a resume: the mode is
    /// part of the journaled request, not the session's live setting.
    #[test]
    fn a_restored_member_keeps_the_mode_it_was_spawned_in() {
        let (registry, _launcher) = registry_with(AgentLimits::default());
        let mut plan = request("a1");

        plan.mode = Mode::Plan;

        registry.restore(vec![RestoredMember {
            request: plan,
            status: ChildStatus::Sleeping,
            report: None,
            turns: 1,
        }]);

        assert_eq!(
            registry
                .request(&AgentId::new("a1"))
                .map(|request| request.mode),
            Some(Mode::Plan)
        );
    }

    /// A request written before the mode was journaled has none: it restores as
    /// the stricter mode rather than as coding, so a missing field can never
    /// widen what a restored member may do.
    #[test]
    fn a_request_without_a_recorded_mode_restores_as_plan() {
        let request = request("a1");
        let mut value = serde_json::to_value(&request).expect("serializes");

        value
            .as_object_mut()
            .expect("an object")
            .remove("mode")
            .expect("the key was written");

        let older: SpawnRequest = serde_json::from_value(value).expect("deserialized");

        assert_eq!(older.mode, Mode::Plan);
    }

    #[test]
    fn a_restored_working_member_is_paused_and_launches_once_when_woken() {
        let (registry, launcher) = registry_with(AgentLimits::default());

        registry.restore(vec![
            RestoredMember {
                request: request("a1"),
                status: ChildStatus::Working,
                report: Some(report("a1", ChildStatus::Paused)),
                turns: 2,
            },
            RestoredMember {
                request: named("a2", "worker", None),
                status: ChildStatus::Sleeping,
                report: None,
                turns: 0,
            },
        ]);

        let snapshots = registry.snapshots();

        assert_eq!(
            snapshots[0].status,
            ChildStatus::Paused,
            "a restored working member was not interrupted"
        );
        assert_eq!(snapshots[1].status, ChildStatus::Sleeping);
        assert_eq!(registry.turns(&AgentId::new("a1")), Some(2));
        assert_eq!(launcher.launches("a1"), 0, "restoring ran a turn");
        assert_eq!(registry.working(), 0);
        assert_eq!(registry.allocate().as_str(), "a3");

        // The first wake gives the restored member its live loop, once.
        assert_eq!(
            registry.wake(&AgentId::new("a1"), "continue".to_owned()),
            Ok(WakeOutcome::Started)
        );
        assert_eq!(launcher.launches("a1"), 1);
        assert_eq!(launcher.turn("a1").0, "continue");
        assert_eq!(
            registry.wake(&AgentId::new("a1"), "later".to_owned()),
            Ok(WakeOutcome::Buffered)
        );
        assert_eq!(
            launcher.launches("a1"),
            1,
            "a live member is not relaunched"
        );
        assert_eq!(
            launcher.request("a1").expect("launched request").prompt,
            "look around",
            "the loop is launched with the stored request"
        );
    }

    #[test]
    fn the_model_of_a_member_changes_only_while_it_is_idle() {
        let (registry, launcher) = registry_with(AgentLimits {
            max_concurrent: 1,
            max_spawns_per_turn: 16,
        });
        let id = AgentId::new("a1");

        registry.register(request("a1")).expect("a1");
        registry.register(request("a2")).expect("a2");

        assert_eq!(launcher.turn("a1").0, "look around");

        let working = registry
            .set_profile(&id, profile("other/model"))
            .expect_err("working");

        assert!(working.contains("working"), "{working}");

        let queued = registry
            .set_profile(&AgentId::new("a2"), profile("other/model"))
            .expect_err("queued");

        assert!(queued.contains("queued"), "{queued}");

        registry.end_turn(report("a1", ChildStatus::Sleeping), &AgentId::root());

        // a2 took the slot, so a1 is the idle one.
        registry
            .set_profile(&id, profile("other/model"))
            .expect("sleeping");

        assert_eq!(
            registry.profile(&id).expect("a profile").model,
            "other/model"
        );
        assert!(matches!(
            launcher.next("a1"),
            Some(MemberCommand::SetProfile(_))
        ));
    }

    #[test]
    fn a_member_resolves_by_id_name_or_group() {
        let (registry, _launcher) = registry_with(AgentLimits::default());

        registry.register(request("a1")).expect("a1");
        registry
            .register(named("a2", "worker-1", Some("worker")))
            .expect("a2");
        registry
            .register(named("a3", "worker-2", Some("worker")))
            .expect("a3");
        registry.register(request("a4")).expect("a4");

        let a1 = AgentId::new("a1");
        let a2 = AgentId::new("a2");
        let a3 = AgentId::new("a3");

        assert_eq!(registry.resolve("a1"), Ok(vec![a1.clone()]));
        assert_eq!(registry.resolve("worker-1"), Ok(vec![a2.clone()]));
        assert_eq!(registry.resolve("worker"), Ok(vec![a2.clone(), a3.clone()]));
        assert_eq!(registry.resolve_one("worker-2"), Ok(a3.clone()));

        let group = registry
            .resolve_one("worker")
            .expect_err("a group of two names two members");

        assert!(group.contains("2 agents"), "{group}");
        assert!(group.contains("a2, a3"), "{group}");

        registry.remove(&[a2]).expect("removed");

        assert_eq!(registry.resolve("worker"), Ok(vec![a3.clone()]));
        assert!(
            registry.resolve("worker-1").is_err(),
            "removed members are gone"
        );
        assert!(registry.resolve("a2").is_err());

        registry.remove(&[a3]).expect("removed");

        assert!(registry.resolve("worker").is_err(), "an empty group");
        assert!(registry.resolve("nobody").is_err());
    }

    #[test]
    fn every_turn_queues_one_notice_for_the_parent() {
        let (registry, _launcher) = registry_with(AgentLimits::default());
        let parent = AgentId::root();
        let id = AgentId::new("a1");

        registry.register(request("a1")).expect("registered");

        let notice = registry.end_turn(report("a1", ChildStatus::Sleeping), &parent);

        assert_eq!(notice.report.status, ChildStatus::Sleeping);
        assert_eq!(notice.report.agent, id);
        assert_eq!(registry.notices_for(&parent).drain().len(), 1);
        assert_eq!(registry.turns(&id), Some(1));

        // A member removed while its turn was in flight reports nothing: the
        // outcome of that turn is unknown and must not wake the parent.
        registry.remove(std::slice::from_ref(&id)).expect("removed");

        let late = registry.end_turn(report("a1", ChildStatus::Sleeping), &parent);

        assert_eq!(late.report.agent, id);
        assert!(
            registry.notices_for(&parent).is_empty(),
            "a removed member's late report was queued"
        );
        assert_eq!(
            registry.turns(&id),
            Some(1),
            "a removed member took another turn"
        );
    }

    #[test]
    fn a_board_wake_the_member_has_seen_does_not_start_another_turn() {
        let (registry, launcher) = registry_with(AgentLimits::default());
        let parent = AgentId::root();
        let id = AgentId::new("a1");

        registry.register(request("a1")).expect("registered");
        assert_eq!(
            launcher.turn_board_upto("a1"),
            None,
            "the prompt is no wake"
        );

        // The member is working, so the post waits in its inbox.
        assert_eq!(
            registry.wake_board(&id, "<board_notice>#8</board_notice>".to_owned(), 8),
            Ok(WakeOutcome::Buffered)
        );
        registry.board_seen(&id, 8);
        registry.end_turn(report("a1", ChildStatus::Sleeping), &parent);

        assert!(
            launcher.next("a1").is_none(),
            "a post the member already read bought another turn"
        );
        assert_eq!(
            registry.pending(std::slice::from_ref(&id)),
            Vec::<AgentId>::new(),
            "a dropped wake leaves nothing pending"
        );
    }

    #[test]
    fn unseen_posts_and_steering_still_start_the_next_turn() {
        let (registry, launcher) = registry_with(AgentLimits::default());
        let parent = AgentId::root();
        let id = AgentId::new("a1");

        registry.register(request("a1")).expect("registered");
        assert_eq!(
            launcher.turn("a1").0,
            "look around",
            "the first turn is the prompt"
        );
        registry
            .wake_board(&id, "first post".to_owned(), 8)
            .expect("buffered");
        registry
            .wake(&id, "steer: use the lexer".to_owned())
            .expect("buffered");
        registry
            .wake_board(&id, "newer post".to_owned(), 9)
            .expect("buffered");
        registry.board_seen(&id, 8);
        registry.end_turn(report("a1", ChildStatus::Sleeping), &parent);

        let (input, _, _, upto) = launcher.turn_with_marks("a1");

        assert!(
            !input.contains("first post"),
            "an already-read post was run again: {input}"
        );
        assert!(input.contains("steer: use the lexer"), "{input}");
        assert!(input.contains("newer post"), "{input}");
        assert_eq!(
            upto,
            Some(9),
            "the turn carries the newest post it was given"
        );
    }

    #[test]
    fn buffered_wakes_do_not_repeat_the_posts_they_share() {
        let (registry, launcher) = registry_with(AgentLimits::default());
        let parent = AgentId::root();
        let id = AgentId::new("a1");

        registry.register(request("a1")).expect("registered");
        assert_eq!(
            launcher.turn("a1").0,
            "look around",
            "the first turn is the prompt"
        );

        // Three posts arrive during one turn, and every notice renders every
        // post the member has not read yet.
        for (notice, upto) in [
            ("<post>#5</post>", 5),
            ("<post>#5</post>\n\n<post>#6</post>", 6),
            ("<post>#5</post>\n\n<post>#6</post>\n\n<post>#8</post>", 8),
        ] {
            registry
                .wake_board(&id, notice.to_owned(), upto)
                .expect("buffered");
        }

        registry
            .wake(&id, "steer: use the lexer".to_owned())
            .expect("buffered");
        registry.end_turn(report("a1", ChildStatus::Sleeping), &parent);

        let (input, _, _, upto) = launcher.turn_with_marks("a1");

        assert_eq!(upto, Some(8), "the turn carries the newest post");
        assert!(input.contains("steer: use the lexer"), "{input}");
        assert!(input.contains("#8</post>"), "{input}");

        for post in ["#5</post>", "#6</post>", "#8</post>"] {
            assert_eq!(
                input.matches(post).count(),
                1,
                "{post} is handed over once: {input}"
            );
        }
    }

    #[test]
    fn a_steer_survives_a_notice_the_member_already_read() {
        let (registry, launcher) = registry_with(AgentLimits::default());
        let parent = AgentId::root();
        let id = AgentId::new("a1");

        registry.register(request("a1")).expect("registered");
        assert_eq!(
            launcher.turn("a1").0,
            "look around",
            "the first turn is the prompt"
        );

        // The steer arrives while the member is working, and the member reads the
        // board itself before the turn ends: the notice is redundant, the message
        // is not.
        registry
            .wake_board_message(
                &id,
                "<post>#8</post>".to_owned(),
                8,
                "steer: use the lexer".to_owned(),
            )
            .expect("buffered");
        registry.board_seen(&id, 8);
        registry.end_turn(report("a1", ChildStatus::Sleeping), &parent);

        let (input, _, _, upto) = launcher.turn_with_marks("a1");

        assert!(
            !input.contains("#8</post>"),
            "a notice the member already read is not repeated: {input}"
        );
        assert!(
            input.contains("steer: use the lexer"),
            "the message always runs: {input}"
        );
        assert_eq!(upto, None, "the turn hands over no post");
    }

    #[test]
    fn a_pause_leaves_the_buffered_posts_unread() {
        let (registry, launcher) = registry_with(AgentLimits::default());
        let id = AgentId::new("a1");

        registry.register(request("a1")).expect("registered");
        assert_eq!(
            launcher.turn("a1").0,
            "look around",
            "the first turn is the prompt"
        );
        registry
            .wake_board(&id, "the parser first".to_owned(), 3)
            .expect("buffered");

        assert_eq!(registry.pause(std::slice::from_ref(&id)).len(), 1);

        // The notice was dropped with the turn, so it must be wakeable again: a
        // post buffered behind an interrupted turn has not been handed over.
        assert_eq!(
            registry.wake_board(&id, "the lexer next".to_owned(), 4),
            Ok(WakeOutcome::Started)
        );

        let (input, _, _, upto) = launcher.turn_with_marks("a1");

        assert_eq!(upto, Some(4));
        assert!(input.contains("the lexer next"), "{input}");
    }

    #[test]
    fn consuming_a_returned_report_keeps_only_the_unread_notices() {
        let (registry, _launcher) = registry_with(AgentLimits::default());
        let parent = AgentId::root();

        registry.register(request("a1")).expect("first");
        registry.register(request("a2")).expect("second");
        registry.end_turn(report("a1", ChildStatus::Sleeping), &parent);
        registry.end_turn(report("a2", ChildStatus::Sleeping), &parent);

        registry.consume_notices(&parent, &[AgentId::new("a1")]);

        let queued = registry.notices_for(&parent).drain();

        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].report.agent, AgentId::new("a2"));
    }

    /// A member that reported twice while the parent was busy queues two
    /// notices. `agent_wait` returns the newest report and consumes exactly that
    /// notice: the older report was never handed over, so it is still delivered.
    #[test]
    fn consuming_a_returned_report_keeps_an_older_report_it_did_not_return() {
        let (registry, _launcher) = registry_with(AgentLimits::default());
        let parent = AgentId::root();
        let id = AgentId::new("a1");

        registry.register(request("a1")).expect("registered");

        let mut first = report("a1", ChildStatus::Sleeping);

        first.summary = "the first report".to_owned();

        registry.end_turn(first, &parent);
        registry.wake(&id, "one more".to_owned()).expect("woken");

        let mut second = report("a1", ChildStatus::Sleeping);

        second.summary = "the second report".to_owned();

        registry.end_turn(second, &parent);
        registry.consume_notices(&parent, &[id]);

        let queued = registry.notices_for(&parent).drain();

        assert_eq!(queued.len(), 1, "{}", queued.len());
        assert_eq!(
            queued[0].report.summary, "the first report",
            "the report the caller never saw is still queued"
        );
    }

    #[test]
    fn a_terminal_member_never_looks_pending_again() {
        let (registry, _launcher) = registry_with(AgentLimits::default());
        let id = AgentId::new("a1");

        registry.register(request("a1")).expect("registered");

        // Input that arrived mid-turn is still buffered when the turn fails.
        assert_eq!(
            registry.wake(&id, "later".to_owned()),
            Ok(WakeOutcome::Buffered)
        );
        registry.end_turn(report("a1", ChildStatus::Failed), &AgentId::root());

        assert!(
            registry.pending(std::slice::from_ref(&id)).is_empty(),
            "a failed member would keep a waiter waiting forever"
        );

        // A member that is merely idle between turns is not pending either.
        let (registry, _launcher) = registry_with(AgentLimits::default());

        registry.register(request("a1")).expect("registered");
        registry.end_turn(report("a1", ChildStatus::Sleeping), &AgentId::root());

        assert!(registry.pending(std::slice::from_ref(&id)).is_empty());
    }

    #[test]
    fn reports_and_pending_ids_can_be_filtered() {
        let (registry, _launcher) = registry_with(AgentLimits::default());

        registry.register(request("a1")).expect("first");
        registry.register(request("a2")).expect("second");
        registry.end_turn(report("a1", ChildStatus::Sleeping), &AgentId::root());

        let a2 = AgentId::new("a2");

        assert_eq!(registry.pending(&[]), vec![a2.clone()]);
        assert!(registry.pending(&[AgentId::new("a1")]).is_empty());
        assert_eq!(registry.reports(&[AgentId::new("a1")]).len(), 1);
        assert_eq!(registry.reports(&[]).len(), 1);
    }

    #[test]
    fn steps_are_recorded_for_status_display() {
        let (registry, _launcher) = registry_with(AgentLimits::default());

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
        for text in ["", "Working", " working", "timed_out"] {
            assert_eq!(ChildStatus::parse(text), None, "{text:?}");
        }
    }

    #[test]
    fn agent_report_excludes_cache_reads_and_writes_from_input() {
        let mut report = report("a1", ChildStatus::Sleeping);
        report.usage.cache_read_tokens = Some(64);
        report.usage.cache_write_tokens = Some(16);
        assert!(report.render().contains("usage: 40 in / 30 out"));
        assert_eq!(report.usage.context_tokens(), Some(150));
    }

    #[test]
    fn agent_report_formats_cost_with_shared_usd() {
        let mut report = report("a1", ChildStatus::Sleeping);
        report.usage.cost_usd = Some("2.17543351".to_owned());

        let text = report.render();

        assert!(text.contains("usage: 120 in / 30 out • $2.18"), "{text}");
        assert_eq!(report.usage.cost_usd.as_deref(), Some("2.17543351"));

        report.usage.cost_usd = Some("n/a".to_owned());
        let malformed = report.render();

        assert!(
            malformed.contains("usage: 120 in / 30 out • $n/a"),
            "{malformed}"
        );
        assert!(!malformed.contains("$$n/a"), "{malformed}");
        assert_eq!(report.usage.cost_usd.as_deref(), Some("n/a"));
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
                ..report("a1", ChildStatus::Sleeping)
            },
        };

        let text = notice.render();

        assert!(text.starts_with("<agent_notice agent=\"a1\" status=\"sleeping\">"));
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
            text.ends_with(
                "</agent_notice>\nThe agent above ended its turn and is now sleeping. Nothing it \
                 produced was applied to your working tree. Wake it with agent_steer if it should \
                 continue."
            ),
            "{text}"
        );

        assert_eq!(AgentNotice::parse(&text), Some(AgentId::new("a1")));
        assert!(AgentNotice::parse("just some text").is_none());
    }

    #[test]
    fn a_notice_queue_shares_state_between_clones() {
        let queue = NoticeQueue::new();
        let clone = queue.clone();

        assert!(queue.is_empty());

        clone.push(AgentNotice {
            report: report("a1", ChildStatus::Sleeping),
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

    /// A session switch cancels the members it abandons and forgets them, so
    /// none of them can publish into the next session.
    #[test]
    fn abandoning_a_session_cancels_and_forgets_every_member() {
        let (registry, launcher) = registry_with(AgentLimits::default());

        registry.register(request("a1")).expect("registered");
        registry.register(request("a2")).expect("registered");

        let first = launcher.lifetime("a1");
        let second = launcher.lifetime("a2");

        assert_eq!(registry.pending(&[]).len(), 2);

        registry.abandon_all();

        assert!(
            first.is_cancelled(),
            "the abandoned member kept its lifetime"
        );
        assert!(
            second.is_cancelled(),
            "the abandoned member kept its lifetime"
        );
        assert!(
            registry.pending(&[]).is_empty(),
            "an abandoned member stayed in the registry: {:?}",
            registry.pending(&[])
        );
        assert!(
            registry.reports(&[]).is_empty(),
            "an abandoned member kept a report: {:?}",
            registry.reports(&[])
        );
        assert!(registry.is_empty());
    }

    #[test]
    fn abandoning_a_session_drains_notices_and_a_late_report_does_not_requeue() {
        let (registry, _launcher) = registry_with(AgentLimits::default());
        let parent = AgentId::root();

        registry.register(request("a1")).expect("registered");
        registry.end_turn(report("a1", ChildStatus::Sleeping), &parent);

        assert_eq!(registry.notices_for(&parent).drain().len(), 1);

        registry.register(request("a2")).expect("registered");
        registry.end_turn(report("a2", ChildStatus::Sleeping), &parent);

        assert!(!registry.notices_for(&parent).is_empty());

        registry.abandon_all();

        assert!(
            registry.notices_for(&parent).is_empty(),
            "an abandoned session kept a queued notice"
        );

        registry.end_turn(report("a2", ChildStatus::Sleeping), &parent);

        assert!(
            registry.notices_for(&parent).is_empty(),
            "a late report repopulated the abandoned queue"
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
        let mut report = report("a1", ChildStatus::Sleeping);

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
    async fn a_wait_wakes_when_a_member_reports() {
        let (registry, _launcher) = registry_with(AgentLimits::default());

        registry.register(request("a1")).expect("registered");

        let waiter = registry.clone();

        let handle = tokio::spawn(async move {
            waiter
                .wait_for_change(&[], Some(std::time::Duration::from_secs(5)))
                .await
        });

        // Give the waiter a moment to subscribe before the report lands.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        registry.end_turn(report("a1", ChildStatus::Sleeping), &AgentId::root());

        assert!(handle.await.expect("joined"));
    }

    #[tokio::test]
    async fn a_wait_for_one_agent_ignores_another_reporting() {
        let (registry, _launcher) = registry_with(AgentLimits::default());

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
        registry.end_turn(report("a1", ChildStatus::Sleeping), &AgentId::root());

        assert!(!handle.await.expect("joined"), "a1 is not wanted");
    }

    #[tokio::test]
    async fn a_wait_times_out_while_members_keep_working() {
        let (registry, _launcher) = registry_with(AgentLimits::default());

        registry.register(request("a1")).expect("registered");

        let started = std::time::Instant::now();
        let woke = registry
            .wait_for_change(&[], Some(std::time::Duration::from_millis(50)))
            .await;

        assert!(!woke);
        assert!(started.elapsed() >= std::time::Duration::from_millis(40));
        assert_eq!(registry.working(), 1);
    }

    /// The turn counts a caller records before it waits, as `agent_wait` does.
    fn seen(registry: &AgentRegistry, agents: &[AgentId]) -> Vec<(AgentId, u64)> {
        agents
            .iter()
            .map(|agent| (agent.clone(), registry.turns(agent).unwrap_or_default()))
            .collect()
    }

    /// A coordinator waiting on several members acts on the first answer: the
    /// wait ends with the one that reported, not with the slowest.
    #[tokio::test]
    async fn waiting_for_the_first_report_ends_with_the_member_that_finished() {
        let (registry, _launcher) = registry_with(AgentLimits::default());

        registry.register(request("a1")).expect("first");
        registry.register(request("a2")).expect("second");
        registry.register(request("a3")).expect("third");

        let waiter = registry.clone();
        let wanted = [AgentId::new("a1"), AgentId::new("a2"), AgentId::new("a3")];
        let counted = seen(&registry, &wanted);

        let handle = tokio::spawn(async move { waiter.wait_for_report(&counted, None).await });

        // Give the waiter a moment to subscribe before the report lands.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        registry.end_turn(report("a2", ChildStatus::Sleeping), &AgentId::root());

        assert!(
            handle.await.expect("joined"),
            "the wait ignored the one member that reported"
        );
        assert_eq!(
            registry.working(),
            2,
            "the other members were still working, and the wait ended anyway"
        );
    }

    /// A report is a finished turn, not an idle member. A member that a peer
    /// woke mid-turn publishes its report and starts the buffered input under
    /// the same lock, so it is `Working` again the moment its report exists: a
    /// wait keyed on "is it still working" would never see it.
    #[tokio::test]
    async fn a_report_that_starts_another_turn_still_ends_the_wait() {
        let (registry, _launcher) = registry_with(AgentLimits::default());

        registry.register(request("a1")).expect("registered");

        let agent = AgentId::new("a1");
        let counted = seen(&registry, std::slice::from_ref(&agent));

        // A post from a peer is buffered behind the running turn, so ending the
        // turn publishes the report and starts the buffered input at once.
        registry
            .wake(&agent, "check the loader".to_owned())
            .expect("the message is buffered");
        registry.end_turn(report("a1", ChildStatus::Sleeping), &AgentId::root());

        assert_eq!(
            registry.pending(&[]),
            vec![agent.clone()],
            "the member is working again, which is what hid its report"
        );

        assert!(
            registry
                .wait_for_report(&counted, Some(std::time::Duration::from_millis(50)))
                .await,
            "the report the member just produced did not end the wait"
        );
        assert_eq!(registry.turns(&agent), Some(1));
        assert!(
            registry
                .report(&agent)
                .is_some_and(|report| report.summary == "found three call sites"),
            "the report that ended the wait is the one to return"
        );
    }

    /// A member that owes nothing at call time ends the wait at once, and the
    /// deadline still applies while every member keeps working.
    #[tokio::test]
    async fn waiting_for_a_report_is_immediate_when_one_owes_nothing_and_bounded_by_the_deadline() {
        let (registry, _launcher) = registry_with(AgentLimits::default());

        registry.register(request("a1")).expect("first");
        registry.register(request("a2")).expect("second");
        registry.end_turn(report("a2", ChildStatus::Sleeping), &AgentId::root());

        let wanted = [AgentId::new("a1"), AgentId::new("a2")];

        assert!(
            registry
                .wait_for_report(&seen(&registry, &wanted), None)
                .await,
            "a member that already reported ends the wait"
        );

        let working = [AgentId::new("a1")];
        let counted = seen(&registry, &working);
        let started = std::time::Instant::now();

        assert!(
            !registry
                .wait_for_report(&counted, Some(std::time::Duration::from_millis(50)))
                .await,
            "a deadline with everyone still working reports nothing"
        );
        assert!(started.elapsed() >= std::time::Duration::from_millis(40));
    }

    #[test]
    fn isolation_spellings_are_accepted() {
        assert_eq!(Isolation::parse("shared"), Some(Isolation::Shared));
        assert_eq!(Isolation::parse("none"), Some(Isolation::Shared));
        assert_eq!(Isolation::parse("worktree"), Some(Isolation::Worktree));
        assert_eq!(Isolation::parse("isolated"), Some(Isolation::Worktree));
        assert_eq!(
            Isolation::parse(" Integration "),
            Some(Isolation::Integration)
        );
        assert_eq!(Isolation::parse("maybe"), None);
        assert_eq!(Isolation::default(), Isolation::Shared);
    }

    /// The word a spawn journals and an event publishes is the word that reads
    /// back, so a resumed session restores the isolation the member ran in.
    #[test]
    fn every_isolation_mode_reads_back_from_the_word_it_prints() {
        for isolation in [
            Isolation::Shared,
            Isolation::Worktree,
            Isolation::Integration,
        ] {
            assert_eq!(Isolation::parse(isolation.as_str()), Some(isolation));
        }

        assert!(Isolation::Worktree.is_worktree());
        assert!(Isolation::Integration.is_worktree());
        assert!(!Isolation::Shared.is_worktree());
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

    /// Registering checks the budget and inserts under one lock, so a burst of
    /// concurrent spawns cannot talk itself past the per-turn limit.
    #[test]
    fn concurrent_registrations_cannot_overshoot_the_per_turn_budget() {
        for round in 0..RACE_ROUNDS {
            let (registry, _launcher) = registry_with(AgentLimits {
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

    /// The concurrency cap governs working members rather than spawns, and the
    /// working count is decided under the same lock that inserts, so a burst of
    /// concurrent spawns still starts exactly as many as the cap allows.
    #[test]
    fn concurrent_registrations_never_start_more_than_the_concurrency_limit() {
        for round in 0..RACE_ROUNDS {
            let (registry, _launcher) = registry_with(AgentLimits {
                max_concurrent: 1,
                max_spawns_per_turn: 64,
            });

            let accepted = register_concurrently(&registry, 16);

            assert_eq!(
                accepted, 16,
                "round {round}: a spawn is refused by the concurrency cap again"
            );
            assert_eq!(
                registry.working(),
                1,
                "round {round}: {} members work in one slot",
                registry.working()
            );
        }
    }

    #[test]
    fn a_snapshot_line_names_the_agent_role_and_elapsed_seconds() {
        let snapshot = super::ChildSnapshot {
            id: AgentId::new("a1"),
            name: None,
            group: None,
            swarm: None,
            role: "tester".to_owned(),
            isolation: Isolation::Worktree,
            worktree: None,
            status: ChildStatus::Working,
            queued: false,
            model: "test/model".to_owned(),
            turns: 0,
            elapsed: std::time::Duration::from_secs(12),
            steps: 3,
        };

        assert_eq!(snapshot.line(), "a1 tester 12s");

        let named = super::ChildSnapshot {
            name: Some("worker-1".to_owned()),
            ..snapshot
        };

        assert_eq!(named.line(), "a1 (worker-1) tester 12s");
    }

    #[test]
    fn cancellation_pause_gate_refuses_member_spawn_and_wake_until_released() {
        let (registry, launcher) = registry_with(AgentLimits::default());
        let parent = AgentId::root();
        registry.register(request_with("a1", "first")).expect("a1");
        assert_eq!(launcher.turn("a1").0, "first");

        assert_eq!(
            registry.pause_all_for_cancellation(),
            vec![AgentId::new("a1")]
        );
        assert!(registry.work_admission_paused());
        registry.end_turn(report("a1", ChildStatus::Paused), &parent);

        let capacity_error = registry
            .check_capacity(1)
            .expect_err("paused work admission refuses spawn capacity");
        assert!(
            capacity_error.contains("pause announcement"),
            "{capacity_error}"
        );
        let register_error = registry
            .register(request_with("a2", "second"))
            .expect_err("paused work admission refuses a real registration");
        assert!(
            register_error.contains("pause announcement"),
            "{register_error}"
        );
        let wake_error = registry
            .wake(&AgentId::new("a1"), "wake while gated".to_owned())
            .expect_err("paused work admission refuses a real wake");
        assert!(wake_error.contains("pause announcement"), "{wake_error}");
        assert_eq!(launcher.launches("a1"), 1);
        assert_eq!(launcher.launches("a2"), 0);

        registry.release_work_admission();
        assert!(!registry.work_admission_paused());
        assert!(registry.check_capacity(1).is_ok());
        assert!(registry.register(request_with("a2", "second")).is_ok());
        assert_eq!(
            registry.wake(&AgentId::new("a1"), "wake after release".to_owned()),
            Ok(WakeOutcome::Started)
        );
        assert_eq!(launcher.turn("a1").0, "wake after release");
    }
}
