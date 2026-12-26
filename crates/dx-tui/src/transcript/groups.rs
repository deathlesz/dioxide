//! Group consecutive top-level tool calls into one summary row.
//!
//! A group keeps handles to its calls rather than copies of their rendered
//! text. Its summary is rebuilt only when one of its members settles, changes
//! status, or the view's palette changes.

use std::collections::HashSet;

use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::state::{RowKey, ToolRun, ViewKey};
use crate::theme::Theme;
use crate::ui::elide;
use dx_core::event::ScopedCallId;

/// Stable dispatch identity of one top-level call within a view and turn.
///
/// A scoped call uses the dispatch occurrence, not the provider-facing call
/// id, so a renamed replay resolves to the same group. Unscoped rows fall back
/// to their call id or row-local identity.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum DispatchId {
    Scoped(u64),
    CallId(String),
    Local(u64),
    Occurrence(u64),
}

/// Parent identity of a nested call. Top-level calls carry `None`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ParentId {
    Occurrence(u64),
    CallId(String),
}

/// Identity of one call used to form groups and attribute updates.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CallKey {
    pub(crate) view: ViewKey,
    pub(crate) turn: u64,
    pub(crate) parent: Option<ParentId>,
    pub(crate) dispatch: DispatchId,
}

impl CallKey {
    pub(crate) fn scoped(view: &ViewKey, scope: &ScopedCallId) -> Self {
        let parent = match (scope.parent_occurrence, &scope.parent_call_id) {
            (Some(occurrence), _) => Some(ParentId::Occurrence(occurrence)),
            (None, Some(call_id)) => Some(ParentId::CallId(call_id.clone())),
            (None, None) => None,
        };

        Self {
            view: view.clone(),
            turn: scope.turn,
            parent,
            dispatch: DispatchId::Scoped(scope.occurrence),
        }
    }

    pub(crate) fn raw(view: &ViewKey, turn: u64, call_id: &str) -> Self {
        Self {
            view: view.clone(),
            turn,
            parent: None,
            dispatch: DispatchId::CallId(call_id.to_owned()),
        }
    }

    /// The call key of a committed or restored row.
    pub(crate) fn from_row(view: &ViewKey, row: &RowKey) -> Self {
        match row {
            RowKey::Group(group) => group.0.clone(),
            RowKey::Call(scope) => Self::scoped(view, scope),
            RowKey::CallId(id) => Self::raw(view, 0, id),
            RowKey::Message(occurrence) => Self {
                view: view.clone(),
                turn: occurrence.turn,
                parent: None,
                dispatch: DispatchId::Occurrence(occurrence.ordinal),
            },
            RowKey::Source(parent) | RowKey::Nested(parent, _) => Self::from_row(view, parent),
            RowKey::Agent(id) => Self::raw(view, 0, &format!("agent:{id}")),
            RowKey::Skill(occurrence) => Self::raw(
                view,
                occurrence.turn,
                &format!("skill:{}", occurrence.ordinal),
            ),
            RowKey::Local(id) => Self {
                view: view.clone(),
                turn: 0,
                parent: None,
                dispatch: DispatchId::Local(*id),
            },
        }
    }

    /// The call key of a live tool run.
    pub(crate) fn from_run(view: &ViewKey, run: &ToolRun) -> Self {
        match &run.scope {
            Some(scope) => Self::scoped(view, scope),
            None => Self::raw(view, 0, &run.call_id),
        }
    }

    pub(crate) fn is_top_level(&self) -> bool {
        self.parent.is_none()
    }
}

/// Identity of a group: its first call in dispatch order.
///
/// Opaque payload of [`RowKey::Group`] — only the layout constructs and
/// compares it. Its module is crate-private, so no external code can name or
/// build one.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GroupKey(pub(crate) CallKey);

/// What one call did, as the group summary describes it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ActionKind {
    Command,
    Search,
    Read,
    Edit,
    Write,
    Script,
    Mcp,
    Spawn,
    TaskCreate,
    TaskUpdate,
    TaskList,
    BoardRead,
    Skill,
    ProcessOutput,
    ProcessStatus,
    ProcessList,
    ProcessWait,
    ProcessStop,
    AgentWait,
    AgentStatus,
    AgentUpdate,
    AgentRemove,
    Unknown(String),
}

/// Whether one tool name belongs in a group at all.
///
/// Explicit user skill invocations are user rows, not model tool calls;
/// delivery cards (`agent_steer`, `board_post`, `swarm_land`), plans and
/// questions keep their own cards. Everything else, including model-invoked
/// skills, groups.
pub(crate) fn tool_is_groupable(name: &str) -> bool {
    !matches!(
        name,
        "agent_steer" | "board_post" | "swarm_land" | "ask_user_question" | "present_plan"
    )
}

/// Classify one call from its tool name only.
///
/// Shell calls stay commands even when their command line runs `rg`, `grep`
/// or `find`; only a dedicated search tool enters the search action.
pub(crate) fn action_kind(tool: &str) -> ActionKind {
    match tool {
        "bash" => ActionKind::Command,
        "read_file" => ActionKind::Read,
        "edit_file" | "apply_patch" => ActionKind::Edit,
        "write_file" => ActionKind::Write,
        dx_core::codemode::NAME => ActionKind::Script,
        "spawn_agents" => ActionKind::Spawn,
        "task_create" => ActionKind::TaskCreate,
        "task_update" => ActionKind::TaskUpdate,
        "task_list" => ActionKind::TaskList,
        "board_read" => ActionKind::BoardRead,
        "skill" => ActionKind::Skill,
        "process_output" => ActionKind::ProcessOutput,
        "process_status" => ActionKind::ProcessStatus,
        "process_list" => ActionKind::ProcessList,
        "process_wait" => ActionKind::ProcessWait,
        "process_stop" => ActionKind::ProcessStop,
        "agent_wait" => ActionKind::AgentWait,
        "agent_status" => ActionKind::AgentStatus,
        "agent_update" => ActionKind::AgentUpdate,
        "agent_remove" => ActionKind::AgentRemove,
        "tool_search" | "recall" | "search" | "search_files" | "file_search" | "code_search"
        | "grep_search" => ActionKind::Search,
        other if dx_core::mcp_name::split_model_name(other).is_some() => ActionKind::Mcp,
        other => ActionKind::Unknown(other.to_owned()),
    }
}

/// The path identities one completed call contributes to its file bucket.
///
/// A missing or empty fact list still counts the call as one attempted file,
/// without inventing a normalized identity from rendered text.
pub(crate) fn file_identities(facts: Option<&dx_core::tool::ToolDisplayFacts>) -> Vec<String> {
    let Some(facts) = facts else {
        return Vec::new();
    };

    facts
        .files
        .iter()
        .filter_map(|file| {
            if !file.identity.is_empty() {
                Some(file.identity.clone())
            } else if !file.path.is_empty() {
                Some(file.path.clone())
            } else {
                None
            }
        })
        .collect()
}

/// How many agents one `spawn_agents` call attempted to launch.
///
/// Only structured arguments are counted; with none, one attempted launch is
/// still counted. The rendered report text is never parsed.
pub(crate) fn spawn_agents_count(arguments: Option<&serde_json::Value>) -> usize {
    let (count, _) = spawn_agents_details(arguments);

    if count > 0 { count } else { 1 }
}

/// The attempted agent count and explicit member names from a spawn batch's
/// structured arguments.
pub(crate) fn spawn_agents_details(arguments: Option<&serde_json::Value>) -> (usize, Vec<String>) {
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

/// The description of a dedicated search action, when the call carries one.
pub(crate) fn search_detail(arguments: Option<&serde_json::Value>, title: &str) -> Option<String> {
    if let Some(arguments) = arguments {
        let query = ["query", "pattern", "q"]
            .into_iter()
            .find_map(|key| arguments.get(key).and_then(serde_json::Value::as_str))
            .map(str::trim)
            .filter(|query| !query.is_empty());
        let path = ["path", "dir", "directory", "root"]
            .into_iter()
            .find_map(|key| arguments.get(key).and_then(serde_json::Value::as_str))
            .map(str::trim)
            .filter(|path| !path.is_empty());

        if let Some(query) = query {
            let mut detail = format!("\"{query}\"");
            if let Some(path) = path {
                detail.push_str(&format!(" in {path}"));
            }

            return Some(detail);
        }

        if let Some(path) = path {
            return Some(format!("in {path}"));
        }
    }

    let title = title.trim();

    (!title.is_empty()).then(|| title.to_owned())
}

/// Keep the search query and path on a committed entry's title.
///
/// A completed search call loses its arguments once it is an entry; its title
/// carries the same safe description the live group used, so a restore or a
/// later result still reads `Searched "pattern" in src/`.
pub(crate) fn retained_title(tool: &str, title: &str, arguments: &serde_json::Value) -> String {
    if matches!(action_kind(tool), ActionKind::Search) {
        search_detail(Some(arguments), title).unwrap_or_else(|| title.to_owned())
    } else {
        title.to_owned()
    }
}

/// Attach the attempted agent count of a spawn batch to its display facts.
///
/// Producer facts stay authoritative; legacy rows without them fill what the
/// structured arguments still carry.
pub(crate) fn attach_spawn_facts(
    tool: &str,
    arguments: Option<&serde_json::Value>,
    facts: Option<dx_core::tool::ToolDisplayFacts>,
) -> Option<dx_core::tool::ToolDisplayFacts> {
    if !matches!(action_kind(tool), ActionKind::Spawn) {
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

/// The MCP output detail for one call, using the shared name splitter.
pub(crate) fn mcp_detail(tool: &str) -> Option<String> {
    dx_core::mcp_name::split_model_name(tool).map(|(server, tool)| format!("{server}.{tool}"))
}

/// The live action wording for an active call.
pub(crate) fn live_action(kind: &ActionKind, title: &str, detail: Option<&str>) -> String {
    let title = title.trim();
    let named = |verb: &str, fallback: &str| {
        if title.is_empty() {
            fallback.to_owned()
        } else {
            format!("{verb} {title}")
        }
    };

    match kind {
        ActionKind::Command => named("Running", "Running a command"),
        ActionKind::Search => detail.map_or_else(
            || "Searching".to_owned(),
            |detail| format!("Searching {detail}"),
        ),
        ActionKind::Read => named("Reading", "Reading a file"),
        ActionKind::Edit => named("Editing", "Editing a file"),
        ActionKind::Write => named("Writing", "Writing a file"),
        ActionKind::Script => "Running a script".to_owned(),
        ActionKind::Mcp => detail.map_or_else(
            || "Calling an MCP tool".to_owned(),
            |detail| format!("Calling {detail}"),
        ),
        ActionKind::Spawn => "Spawning agents".to_owned(),
        ActionKind::TaskCreate => "Creating a task".to_owned(),
        ActionKind::TaskUpdate => "Updating a task".to_owned(),
        ActionKind::TaskList => "Listing tasks".to_owned(),
        ActionKind::BoardRead => "Reading the board".to_owned(),
        ActionKind::Skill => "Loading a skill".to_owned(),
        ActionKind::ProcessOutput => "Reading process output".to_owned(),
        ActionKind::ProcessStatus => "Checking a process".to_owned(),
        ActionKind::ProcessList => "Listing processes".to_owned(),
        ActionKind::ProcessWait => "Waiting for a process".to_owned(),
        ActionKind::ProcessStop => "Stopping a process".to_owned(),
        ActionKind::AgentWait => "Waiting for agents".to_owned(),
        ActionKind::AgentStatus => "Checking agents".to_owned(),
        ActionKind::AgentUpdate => "Updating an agent".to_owned(),
        ActionKind::AgentRemove => "Removing agents".to_owned(),
        ActionKind::Unknown(name) => format!("Running {name}"),
    }
}

/// Short descriptor used for a neutral interrupted action.
pub(crate) fn action_descriptor(kind: &ActionKind, title: &str, tool: &str) -> String {
    let title = title.trim();
    if !title.is_empty() {
        return title.to_owned();
    }

    match kind {
        ActionKind::Unknown(name) => name.clone(),
        _ => tool.to_owned(),
    }
}

/// One call's settled/unsettled state as a group summary counts it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MemberState {
    Running,
    Success,
    Failure,
    Interrupted,
}

/// Transient facts read from one call handle while refreshing its group.
#[derive(Clone, Debug)]
pub(crate) struct MemberReport {
    pub(crate) action: ActionKind,
    pub(crate) state: MemberState,
    pub(crate) paths: Vec<String>,
    pub(crate) spawn: usize,
    pub(crate) detail: Option<String>,
    pub(crate) live_action: String,
    pub(crate) interrupted_action: String,
}

/// How one group is attached to the layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MemberHandle {
    Entry(usize),
    Live(CallKey),
}

/// A handle to one member call, kept in dispatch order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GroupMember {
    pub(crate) call: CallKey,
    pub(crate) handle: MemberHandle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActionBucket {
    kind: ActionKind,
    calls: usize,
    files: HashSet<String>,
    spawn: usize,
    detail: Option<String>,
}

impl ActionBucket {
    fn new(kind: ActionKind) -> Self {
        Self {
            kind,
            calls: 0,
            files: HashSet::new(),
            spawn: 0,
            detail: None,
        }
    }

    fn count(&self) -> usize {
        match self.kind {
            ActionKind::Read | ActionKind::Edit | ActionKind::Write => self.files.len(),
            ActionKind::Spawn => self.spawn.max(self.calls),
            _ => self.calls,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GroupStatus {
    Running,
    Success,
    Failure,
    Interrupted,
}

/// One uninterrupted run of top-level tool calls in a turn.
#[derive(Clone, Debug)]
pub(crate) struct ToolGroup {
    pub(crate) key: GroupKey,
    pub(crate) members: Vec<GroupMember>,
    actions: Vec<ActionBucket>,
    status: GroupStatus,
    active: usize,
    completed: usize,
    interrupted: usize,
    failed: bool,
    live_action: Option<String>,
    interrupted_action: Option<String>,
    theme: Theme,
    spinner_phase: usize,
}

impl ToolGroup {
    pub(crate) fn new(
        key: GroupKey,
        members: Vec<GroupMember>,
        theme: Theme,
        spinner_phase: usize,
    ) -> Self {
        Self {
            key,
            members,
            actions: Vec::new(),
            status: GroupStatus::Interrupted,
            active: 0,
            completed: 0,
            interrupted: 0,
            failed: false,
            live_action: None,
            interrupted_action: None,
            theme,
            spinner_phase,
        }
    }

    /// Rebuild this group's aggregates from its current member handles.
    pub(crate) fn refresh(
        &mut self,
        reports: Vec<MemberReport>,
        theme: Theme,
        spinner_phase: usize,
    ) {
        self.theme = theme;
        self.spinner_phase = spinner_phase;
        self.actions.clear();
        self.active = 0;
        self.completed = 0;
        self.interrupted = 0;
        self.failed = false;
        self.live_action = None;
        self.interrupted_action = None;

        for (index, report) in reports.into_iter().enumerate() {
            let position = self
                .actions
                .iter()
                .position(|bucket| bucket.kind == report.action)
                .unwrap_or_else(|| {
                    self.actions.push(ActionBucket::new(report.action.clone()));
                    self.actions.len() - 1
                });

            match report.state {
                MemberState::Running => {
                    self.active += 1;
                    if self.live_action.is_none() {
                        self.live_action = Some(report.live_action);
                    }
                }
                MemberState::Success | MemberState::Failure => {
                    self.completed += 1;
                    if report.state == MemberState::Failure {
                        self.failed = true;
                    }

                    let bucket = &mut self.actions[position];
                    bucket.calls += 1;

                    match bucket.kind {
                        ActionKind::Read | ActionKind::Edit | ActionKind::Write => {
                            if report.paths.is_empty() {
                                bucket.files.insert(format!("attempt-{index}"));
                            } else {
                                bucket.files.extend(report.paths);
                            }
                        }
                        ActionKind::Spawn => {
                            bucket.spawn += report.spawn.max(1);
                        }
                        ActionKind::Search | ActionKind::Mcp if bucket.detail.is_none() => {
                            bucket.detail = report.detail;
                        }
                        _ => {}
                    }
                }
                MemberState::Interrupted => {
                    self.interrupted += 1;
                    if self.interrupted_action.is_none() {
                        self.interrupted_action = Some(report.interrupted_action);
                    }
                }
            }
        }

        self.status = if self.active > 0 {
            GroupStatus::Running
        } else if self.completed == 0 && self.interrupted > 0 {
            GroupStatus::Interrupted
        } else if self.failed {
            GroupStatus::Failure
        } else if self.completed > 0 {
            GroupStatus::Success
        } else {
            GroupStatus::Interrupted
        };
    }

    fn glyph(&self) -> &'static str {
        match self.status {
            GroupStatus::Running => crate::spinner::frame(self.spinner_phase),
            GroupStatus::Success => "✓",
            GroupStatus::Failure => "✗",
            GroupStatus::Interrupted => "–",
        }
    }

    fn glyph_style(&self) -> Style {
        match self.status {
            GroupStatus::Running => Style::default().fg(self.theme.accent),
            GroupStatus::Success => Style::default().fg(self.theme.success),
            GroupStatus::Failure => Style::default().fg(self.theme.error),
            GroupStatus::Interrupted => Style::default().fg(self.theme.dim),
        }
    }

    fn text_style(&self) -> Style {
        Style::default().fg(self.theme.fg)
    }

    fn phrases(&self) -> Vec<String> {
        self.actions
            .iter()
            .filter_map(|bucket| {
                let count = bucket.count();
                (count > 0).then(|| phrase(&bucket.kind, count, bucket.detail.as_deref()))
            })
            .collect()
    }

    /// The complete one-line summary at `width` terminal cells, glyph included.
    pub(crate) fn summary(&self, width: usize) -> Line<'static> {
        let glyph = self.glyph();
        let glyph_style = self.glyph_style();
        let glyph_width = Span::raw(glyph).width();

        if width == 0 {
            return Line::default();
        }
        if width <= glyph_width {
            return Line::from(Span::styled(elide(glyph, width), glyph_style));
        }

        let available = width - glyph_width - 1;
        let text = match self.status {
            GroupStatus::Running if self.completed == 0 => {
                let raw = self
                    .live_action
                    .clone()
                    .unwrap_or_else(|| "Running".to_owned());

                elide(&raw, available)
            }
            GroupStatus::Interrupted => {
                let raw = self
                    .interrupted_action
                    .clone()
                    .unwrap_or_else(|| "Interrupted".to_owned());

                elide(&raw, available)
            }
            _ => {
                let phrases = self.phrases();
                if phrases.is_empty() {
                    String::new()
                } else {
                    fit_phrases(&capitalized(phrases), available)
                }
            }
        };

        if text.is_empty() {
            return Line::from(Span::styled(glyph, glyph_style));
        }

        Line::from(vec![
            Span::styled(glyph, glyph_style),
            Span::raw(" "),
            Span::styled(text, self.text_style()),
        ])
    }
}

fn capitalized(mut phrases: Vec<String>) -> Vec<String> {
    if let Some(first) = phrases.first_mut() {
        let mut characters = first.chars();
        if let Some(character) = characters.next() {
            *first = character
                .to_uppercase()
                .chain(characters)
                .collect::<String>();
        }
    }

    phrases
}

fn plural(count: usize, one: &str, many: &str) -> String {
    if count == 1 {
        format!("{count} {one}")
    } else {
        format!("{count} {many}")
    }
}

fn phrase(kind: &ActionKind, count: usize, detail: Option<&str>) -> String {
    match kind {
        ActionKind::Command => format!("ran {}", plural(count, "command", "commands")),
        ActionKind::Search => {
            if count == 1 {
                match detail {
                    Some(detail) => format!("searched {detail}"),
                    None => "searched 1 time".to_owned(),
                }
            } else {
                format!("searched {count} times")
            }
        }
        ActionKind::Read => format!("read {}", plural(count, "file", "files")),
        ActionKind::Edit => format!("edited {}", plural(count, "file", "files")),
        ActionKind::Write => format!("wrote {}", plural(count, "file", "files")),
        ActionKind::Script => format!("ran {}", plural(count, "script", "scripts")),
        ActionKind::Mcp => {
            if count == 1
                && let Some(detail) = detail
            {
                format!("called {detail}")
            } else {
                format!("made {count} MCP calls")
            }
        }
        ActionKind::Spawn => format!("spawned {}", plural(count, "agent", "agents")),
        ActionKind::TaskCreate => format!("created {}", plural(count, "task", "tasks")),
        ActionKind::TaskUpdate => format!("updated {}", plural(count, "task", "tasks")),
        ActionKind::TaskList => format!("checked {}", plural(count, "task list", "task lists")),
        ActionKind::BoardRead => {
            format!("checked {}", plural(count, "board update", "board updates"))
        }
        ActionKind::Skill => format!("loaded {}", plural(count, "skill", "skills")),
        ActionKind::ProcessOutput => {
            format!(
                "read {}",
                plural(count, "process output", "process outputs")
            )
        }
        ActionKind::ProcessStatus => format!("checked {}", plural(count, "process", "processes")),
        ActionKind::ProcessList => {
            format!("listed {}", plural(count, "process list", "process lists"))
        }
        ActionKind::ProcessWait => {
            format!("waited for {}", plural(count, "process", "processes"))
        }
        ActionKind::ProcessStop => {
            format!("stopped {}", plural(count, "process", "processes"))
        }
        ActionKind::AgentWait => format!("waited for {}", plural(count, "agent", "agents")),
        ActionKind::AgentStatus => format!("checked {}", plural(count, "agent", "agents")),
        ActionKind::AgentUpdate => format!("updated {}", plural(count, "agent", "agents")),
        ActionKind::AgentRemove => format!("removed {}", plural(count, "agent", "agents")),
        ActionKind::Unknown(name) => format!(
            "called {name} {}",
            if count == 1 {
                "1 time".to_owned()
            } else {
                format!("{count} times")
            }
        ),
    }
}

/// Fit whole action phrases, reserving `+N more` for omitted action types.
fn fit_phrases(phrases: &[String], available: usize) -> String {
    let Some(first) = phrases.first() else {
        return String::new();
    };

    let full = phrases.join(", ");
    if Span::raw(&full).width() <= available {
        return full;
    }

    if phrases.len() > 1 {
        for keep in (1..phrases.len()).rev() {
            let candidate = format!(
                "{}, +{} more",
                phrases[..keep].join(", "),
                phrases.len() - keep
            );
            if Span::raw(&candidate).width() <= available {
                return candidate;
            }
        }

        let omitted = format!("+{} more", phrases.len());
        if Span::raw(&omitted).width() <= available {
            return omitted;
        }

        return elide(&omitted, available);
    }

    elide(first, available)
}
