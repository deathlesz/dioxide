//! One table for slash-command display and completion.
//!
//! Dispatch stays in [`crate::run`] because arguments carry command-specific
//! meaning; this module only decides what to show and how to complete it.

use crate::bridge::{SessionSummary, SkillView, SwarmCommand};
use crate::fuzzy;

/// A fixed argument value a command accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValueSpec {
    /// The literal argument text.
    pub value: &'static str,
    /// One-line description shown next to the value.
    pub description: &'static str,
}

/// How a slash command accepts the text after its name.
///
/// Completion and dispatch both read this rule, and both split the command with
/// [`split_slash_input`], so a buffer has one whitespace policy everywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArgumentRule {
    /// No argument at all.
    None,
    /// Zero or one whitespace-delimited token.
    OptionalToken,
    /// Exactly one whitespace-delimited token.
    RequiredToken,
    /// The rest of the line; the handler validates its value.
    Rest,
}

/// A discoverable slash command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    /// Command text, including the leading slash.
    pub name: &'static str,
    /// Short usage line shown in help.
    pub usage: &'static str,
    /// Argument hint shown next to the name in the completion popup.
    pub hint: &'static str,
    /// One-line description shown next to the name.
    pub description: &'static str,
    /// Fixed argument values offered after the command and a space.
    pub values: &'static [ValueSpec],
}

impl CommandSpec {
    pub(crate) fn argument_rule(self) -> ArgumentRule {
        match self.name {
            "/help" | "/show-reasoning" | "/plan" | "/code" | "/latest" | "/sidebar" | "/new"
            | "/fork" | "/sessions" | "/agents" | "/tasks" | "/mcp" | "/usage" | "/handoff"
            | "/quit" => ArgumentRule::None,
            "/model" | "/reasoning" | "/resume" | "/login" => ArgumentRule::OptionalToken,
            "/logout" => ArgumentRule::RequiredToken,
            "/skill" | "/swarm" | "/attach" | "/btw" | "/process" => ArgumentRule::Rest,
            _ => ArgumentRule::Rest,
        }
    }

    pub(crate) fn requires_prefix(self) -> bool {
        matches!(self.name, "/logout" | "/attach" | "/btw")
    }

    pub(crate) fn group(self) -> &'static str {
        match self.name {
            "/model" | "/reasoning" | "/show-reasoning" | "/plan" | "/code" | "/new"
            | "/sessions" | "/resume" | "/fork" => "Session / model",
            "/skill" | "/attach" | "/btw" | "/handoff" | "/latest" => "Prompt",
            "/agents" | "/tasks" | "/process" | "/mcp" | "/usage" | "/swarm" => "Activity",
            _ => "App",
        }
    }

    pub(crate) fn shortcut(self) -> &'static str {
        match self.name {
            "/help" => "?",
            "/reasoning" => "Alt+E",
            "/show-reasoning" => "Ctrl+R",
            "/plan" | "/code" => "Tab",
            "/attach" => "Ctrl+V",
            "/quit" => "Ctrl+D",
            _ => "",
        }
    }
}

pub(crate) fn palette_rows(query: &str) -> impl Iterator<Item = &'static CommandSpec> + '_ {
    let query = query.trim().to_lowercase();
    ["Session / model", "Prompt", "Activity", "App"]
        .into_iter()
        .flat_map(move |group| {
            let query = query.clone();
            COMMANDS.iter().filter(move |spec| {
                spec.group() == group
                    && (spec.name.contains(&query)
                        || spec.description.to_lowercase().contains(&query)
                        || group.to_lowercase().contains(&query))
            })
        })
}

/// Every command the palette and completion popup advertise.
pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "/help",
        usage: "/help",
        hint: "",
        description: "show keys and commands",
        values: &[],
    },
    CommandSpec {
        name: "/model",
        usage: "/model [route:model-id]",
        hint: "[route:model-id]",
        description: "choose or set the model",
        values: &[],
    },
    CommandSpec {
        name: "/reasoning",
        usage: "/reasoning [level]",
        hint: "<level>",
        description: "set reasoning level",
        values: &[],
    },
    CommandSpec {
        name: "/show-reasoning",
        usage: "/show-reasoning",
        hint: "",
        description: "show or hide reasoning text",
        values: &[],
    },
    CommandSpec {
        name: "/plan",
        usage: "/plan",
        hint: "",
        description: "request plan mode",
        values: &[],
    },
    CommandSpec {
        name: "/code",
        usage: "/code",
        hint: "",
        description: "request coding mode",
        values: &[],
    },
    CommandSpec {
        name: "/skill",
        usage: "/skill <skill> [value]",
        hint: "<skill> [value]",
        description: "load a skill's instructions",
        values: &[],
    },
    CommandSpec {
        name: "/swarm",
        usage: "/swarm [--budget <usd>] <task> | /swarm <board|budget <usd>|finish|status>",
        hint: "[--budget <usd>] <task>",
        description: "start, inspect, or finish a swarm of members",
        values: SWARM_ACTIONS,
    },
    CommandSpec {
        name: "/latest",
        usage: "/latest",
        hint: "",
        description: "jump to latest transcript output",
        values: &[],
    },
    CommandSpec {
        name: "/sidebar",
        usage: "/sidebar",
        hint: "",
        description: "toggle the session sidebar",
        values: &[],
    },
    CommandSpec {
        name: "/login",
        usage: "/login [provider]",
        hint: "<provider>",
        description: "sign in to a provider",
        values: PROVIDERS,
    },
    CommandSpec {
        name: "/logout",
        usage: "/logout <provider>",
        hint: "<provider>",
        description: "sign out locally",
        values: PROVIDERS,
    },
    CommandSpec {
        name: "/attach",
        usage: "/attach <path>",
        hint: "<path>",
        description: "attach an image to the next prompt",
        values: &[],
    },
    CommandSpec {
        name: "/new",
        usage: "/new",
        hint: "",
        description: "start a new session",
        values: &[],
    },
    CommandSpec {
        name: "/fork",
        usage: "/fork",
        hint: "",
        description: "fork this session into a new one",
        values: &[],
    },
    CommandSpec {
        name: "/sessions",
        usage: "/sessions",
        hint: "",
        description: "list saved sessions",
        values: &[],
    },
    CommandSpec {
        name: "/resume",
        usage: "/resume <session-id>",
        hint: "<session-id>",
        description: "open a saved session",
        values: &[],
    },
    CommandSpec {
        name: "/process",
        usage: "/process [list|view|stop] [id]",
        hint: "[list|view|stop]",
        description: "inspect or stop background processes",
        values: PROCESS_ACTIONS,
    },
    CommandSpec {
        name: "/agents",
        usage: "/agents",
        hint: "",
        description: "browse subagents",
        values: &[],
    },
    CommandSpec {
        name: "/tasks",
        usage: "/tasks",
        hint: "",
        description: "show the session task graph",
        values: &[],
    },
    CommandSpec {
        name: "/mcp",
        usage: "/mcp",
        hint: "",
        description: "show MCP server status",
        values: &[],
    },
    CommandSpec {
        name: "/usage",
        usage: "/usage",
        hint: "",
        description: "show token, cost, and time usage",
        values: &[],
    },
    CommandSpec {
        name: "/btw",
        usage: "/btw <question>",
        hint: "<question>",
        description: "ask a side question without touching the conversation",
        values: &[],
    },
    CommandSpec {
        name: "/handoff",
        usage: "/handoff",
        hint: "",
        description: "summarize this session and continue it in a new one",
        values: &[],
    },
    CommandSpec {
        name: "/quit",
        usage: "/quit",
        hint: "",
        description: "leave dx",
        values: &[],
    },
];

/// Split typed slash-command text into its command name and argument.
///
/// The argument is `None` when the buffer has no whitespace after the name,
/// which is how completion knows the command itself may still be a prefix.
/// Once there is whitespace, the argument is trimmed so dispatch and
/// completion agree on tabs and repeated spaces.
pub(crate) fn split_slash_input(input: &str) -> (&str, Option<&str>) {
    input
        .split_once(char::is_whitespace)
        .map_or((input, None), |(name, rest)| (name, Some(rest.trim())))
}

/// The command row a typed name names, including the hidden `/coding` alias.
pub(crate) fn canonical_spec(name: &str) -> Option<&'static CommandSpec> {
    let name = if name == "/coding" { "/code" } else { name };

    COMMANDS.iter().find(|spec| spec.name == name)
}

/// Reject an argument that does not match a command's rule with a visible
/// usage error.
pub(crate) fn validate_command_argument(spec: &CommandSpec, argument: &str) -> Result<(), String> {
    let tokens = argument.split_whitespace().count();
    let accepted = match spec.argument_rule() {
        ArgumentRule::None => tokens == 0,
        ArgumentRule::OptionalToken => tokens <= 1,
        ArgumentRule::RequiredToken => tokens == 1,
        ArgumentRule::Rest => true,
    };

    if accepted {
        Ok(())
    } else {
        Err(format!("usage: {}", spec.usage))
    }
}

/// Every level, used by tests that do not model a specific provider.
#[cfg(test)]
const DEFAULT_LEVELS: &[dx_core::provider::ReasoningEffort] =
    &dx_core::provider::ReasoningEffort::ALL;

/// One line of help for a reasoning level, shared by the popup and the picker.
pub fn reasoning_description(effort: dx_core::provider::ReasoningEffort) -> &'static str {
    use dx_core::provider::ReasoningEffort as Level;

    match effort {
        Level::Default => "let the provider decide",
        Level::Off => "no reasoning tokens",
        Level::Minimal => "slightest deliberation",
        Level::Low => "faster, less deliberation",
        Level::Medium => "balanced",
        Level::High => "slower, more deliberation",
        Level::XHigh => "very heavy deliberation",
        Level::Max => "the most deliberation the model offers",
    }
}

const PROVIDERS: &[ValueSpec] = &[
    ValueSpec {
        value: "openrouter",
        description: "OpenRouter API key",
    },
    ValueSpec {
        value: "opencode-go",
        description: "OpenCode Go API key",
    },
    ValueSpec {
        value: "chatgpt",
        description: "ChatGPT (subscription)",
    },
];

const SWARM_ACTIONS: &[ValueSpec] = &[
    ValueSpec {
        value: "start",
        description: "start a swarm for a task",
    },
    ValueSpec {
        value: "board",
        description: "open the swarm board",
    },
    ValueSpec {
        value: "budget",
        description: "raise the swarm's budget",
    },
    ValueSpec {
        value: "finish",
        description: "finish the swarm, keeping its branches",
    },
    ValueSpec {
        value: "status",
        description: "report the swarm's members, spend, and branch",
    },
];

const PROCESS_ACTIONS: &[ValueSpec] = &[
    ValueSpec {
        value: "list",
        description: "list the processes started in this session",
    },
    ValueSpec {
        value: "view",
        description: "print the output collected so far",
    },
    ValueSpec {
        value: "stop",
        description: "stop a running process",
    },
];

/// One row in the completion popup: a command, a fixed argument value for one,
/// a dynamically generated value such as a saved session, or a project path
/// after `@`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    /// Index into [`COMMANDS`]; `None` for a file mention.
    command: Option<usize>,
    /// Index into the command's [`CommandSpec::values`] for a fixed argument.
    value: Option<usize>,
    label: String,
    hint: String,
    description: String,
    completed: String,
    mention: bool,
}

impl Completion {
    fn command(index: usize) -> Self {
        let spec = &COMMANDS[index];

        Self {
            command: Some(index),
            value: None,
            label: spec.name.to_owned(),
            hint: spec.hint.to_owned(),
            description: spec.description.to_owned(),
            completed: completed_command(spec),
            mention: false,
        }
    }

    fn fixed_value(index: usize, value: usize) -> Self {
        let spec = &COMMANDS[index];
        let argument = &spec.values[value];

        Self {
            command: Some(index),
            value: Some(value),
            label: format!("{} {}", spec.name, argument.value),
            hint: String::new(),
            description: argument.description.to_owned(),
            completed: format!("{} {}", spec.name, argument.value),
            mention: false,
        }
    }

    /// A reasoning level offered as the argument to `/reasoning`.
    fn reasoning(command: usize, effort: dx_core::provider::ReasoningEffort) -> Self {
        Self {
            command: Some(command),
            value: None,
            label: format!("/reasoning {}", effort.label()),
            hint: String::new(),
            description: reasoning_description(effort).to_owned(),
            completed: format!("/reasoning {}", effort.label()),
            mention: false,
        }
    }

    /// A saved session offered as the argument to `/resume`. The age of its
    /// newest message leads the description, so the popup says how recent it is.
    fn session(command: usize, id: &str, title: &str, last_message_at: u64, now: u64) -> Self {
        Self {
            command: Some(command),
            value: None,
            label: id.to_owned(),
            hint: String::new(),
            description: format!(
                "{} · {title}",
                crate::state::format_age(last_message_at, now)
            ),
            completed: format!("/resume {id}"),
            mention: false,
        }
    }

    /// A discovered skill offered as the argument to `/skill`.
    fn skill(command: usize, name: &str, description: &str) -> Self {
        Self {
            command: Some(command),
            value: None,
            label: name.to_owned(),
            hint: String::new(),
            description: description.to_owned(),
            completed: format!("/skill {name}"),
            mention: false,
        }
    }

    /// A project path offered after `@`; `prefix` is the composer text before
    /// the mention token.
    fn file(path: &str, prefix: &str) -> Self {
        let directory = path.ends_with('/');

        Self {
            command: None,
            value: None,
            label: path.to_owned(),
            hint: String::new(),
            description: if directory { "directory" } else { "file" }.to_owned(),
            completed: format!("{prefix}@{path}"),
            mention: true,
        }
    }

    /// The command this row belongs to, when it is a slash-command row.
    pub fn spec(&self) -> Option<&'static CommandSpec> {
        self.command.map(|index| &COMMANDS[index])
    }

    /// The argument value this row stands for, when it is not a bare command.
    pub fn value_spec(&self) -> Option<&'static ValueSpec> {
        let spec = self.spec()?;

        self.value.and_then(|index| spec.values.get(index))
    }

    /// Whether this row is an `@` file mention rather than a command row.
    pub fn is_mention(&self) -> bool {
        self.mention
    }

    /// The name column of the row.
    pub fn label(&self) -> String {
        self.label.clone()
    }

    /// The dim argument hint shown after the label, when the row is a command.
    pub fn hint(&self) -> &str {
        &self.hint
    }

    pub fn description(&self) -> &str {
        &self.description
    }

    /// The composer text after accepting this row.
    pub fn completed_input(&self) -> String {
        self.completed.clone()
    }
}

/// What one `/swarm` argument asks for.
///
/// The grammar is the specification's: `/swarm [--budget <usd>] <task>` starts a
/// swarm, and `board`, `budget <usd>`, `finish`, and `status` are subcommands.
/// A bare task is the common case, so the first word names a subcommand only
/// when it is one; `start` stays an accepted alias. The board and the status
/// report need nothing from the driver, but they are parsed here with the rest
/// so the command has one grammar and one usage line.
pub fn parse_swarm(argument: &str) -> Result<SwarmCommand, String> {
    const USAGE: &str =
        "usage: /swarm [--budget <usd>] <task> | /swarm <board|budget <usd>|finish|status>";

    let argument = argument.trim();

    if argument.is_empty() {
        return Ok(SwarmCommand::Board);
    }

    let (action, rest) = argument
        .split_once(char::is_whitespace)
        .map(|(action, rest)| (action, rest.trim()))
        .unwrap_or((argument, ""));

    let no_argument = || match rest.is_empty() {
        true => Ok(()),
        false => Err(format!("/swarm {action} takes no argument; {USAGE}")),
    };

    match action {
        "board" => no_argument().map(|()| SwarmCommand::Board),
        "budget" if rest.is_empty() => Err("usage: /swarm budget <usd>".to_owned()),
        "budget" => Ok(SwarmCommand::Budget {
            usd: rest.to_owned(),
        }),
        "finish" => no_argument().map(|()| SwarmCommand::Finish),
        "status" => no_argument().map(|()| SwarmCommand::Status),
        "start" => start_command(rest),
        // Anything else is a task: `/swarm audit the parser` is the documented
        // form, and a task is never mistaken for a subcommand.
        _ => start_command(argument),
    }
}

/// The `[--budget <usd>] <task>` part of `/swarm`.
fn start_command(argument: &str) -> Result<SwarmCommand, String> {
    const USAGE: &str = "usage: /swarm [--budget <usd>] <task>";

    let (budget_usd, task) = match argument.strip_prefix("--budget") {
        Some(rest) if rest.is_empty() || rest.starts_with(char::is_whitespace) => {
            let rest = rest.trim_start();

            if rest.is_empty() {
                return Err(USAGE.to_owned());
            }

            let (amount, task) = rest
                .split_once(char::is_whitespace)
                .map(|(amount, task)| (amount, task.trim()))
                .unwrap_or((rest, ""));

            (Some(amount.to_owned()), task.to_owned())
        }
        _ => (None, argument.trim().to_owned()),
    };

    match task.is_empty() {
        true => Err(USAGE.to_owned()),
        false => Ok(SwarmCommand::Start { task, budget_usd }),
    }
}

/// Rows matching the composer contents.
///
/// A buffer starting with `/` offers slash commands and their arguments. Any
/// other buffer offers project paths when its final token starts with `@`; the
/// mention may sit anywhere in the text. Completion never mixes the two modes.
pub fn suggestions(
    input: &str,
    sessions: &[&SessionSummary],
    skills: &[SkillView],
    files: &[String],
    reasoning: &[dx_core::provider::ReasoningEffort],
    now: u64,
) -> Vec<Completion> {
    if input.starts_with('/') {
        return slash_suggestions(input, sessions, skills, reasoning, now);
    }

    mention_suggestions(input, files)
}

/// Slash-command and argument rows.
///
/// Completion is only offered while the composer holds a single token: the
/// input starts with `/` and has no further whitespace. A bare command prefix
/// offers commands. Once a command is followed by exactly one space, its fixed
/// argument values are offered instead, filtered by what has been typed so
/// far; `/resume` offers the resumable sessions instead of fixed values.
fn slash_suggestions(
    input: &str,
    sessions: &[&SessionSummary],
    skills: &[SkillView],
    reasoning: &[dx_core::provider::ReasoningEffort],
    now: u64,
) -> Vec<Completion> {
    let (name, argument) = split_slash_input(input);
    let Some(argument) = argument else {
        return COMMANDS
            .iter()
            .enumerate()
            .filter(|(_, spec)| spec.name.starts_with(name))
            .map(|(index, _)| Completion::command(index))
            .collect();
    };

    if argument.chars().any(char::is_whitespace) {
        return Vec::new();
    }

    let Some((index, spec)) = COMMANDS
        .iter()
        .enumerate()
        .find(|(_, spec)| spec.name == name)
    else {
        return Vec::new();
    };

    if spec.name == "/resume" {
        return session_rows(index, argument, sessions, now);
    }

    if spec.name == "/skill" {
        return skill_rows(index, argument, skills);
    }

    // Only the levels the selected model offers, so the popup never suggests
    // a level the provider would reject.
    if spec.name == "/reasoning" {
        return reasoning
            .iter()
            .filter(|effort| effort.label().starts_with(argument))
            .map(|effort| Completion::reasoning(index, *effort))
            .collect();
    }

    spec.values
        .iter()
        .enumerate()
        .filter(|(_, value)| value.value.starts_with(argument))
        .map(|(value, _)| Completion::fixed_value(index, value))
        .collect()
}

/// How many file rows are returned for a mention query. The popup itself shows
/// six, but leaving headroom lets arrow navigation reach more matches.
const MENTION_ROWS: usize = 50;

/// Project-path rows for an `@` token at the end of the composer.
fn mention_suggestions(input: &str, files: &[String]) -> Vec<Completion> {
    let start = input
        .rfind(char::is_whitespace)
        .map(|index| index + input[index..].chars().next().map_or(0, char::len_utf8))
        .unwrap_or(0);
    let Some(query) = input[start..].strip_prefix('@') else {
        return Vec::new();
    };
    let prefix = &input[..start];

    // An empty query lists the root; a trailing slash drills into that
    // directory. Anything else is fuzzy-matched against full paths.
    let mut matches = if query.is_empty() || query.ends_with('/') {
        direct_children(query.trim_end_matches('/'), files)
    } else {
        ranked_files(query, files)
    };

    matches.truncate(MENTION_ROWS);

    matches
        .into_iter()
        .map(|path| Completion::file(path, prefix))
        .collect()
}

/// Direct children of a directory, directories first and then by name.
fn direct_children<'a>(directory: &str, files: &'a [String]) -> Vec<&'a String> {
    let mut rows = files
        .iter()
        .filter(|path| {
            let rest = if directory.is_empty() {
                path.as_str()
            } else {
                let Some(rest) = path.strip_prefix(directory) else {
                    return false;
                };
                let Some(rest) = rest.strip_prefix('/') else {
                    return false;
                };

                rest
            };

            !rest.is_empty() && !rest.trim_end_matches('/').contains('/')
        })
        .collect::<Vec<_>>();

    rows.sort_by(|left, right| {
        right
            .ends_with('/')
            .cmp(&left.ends_with('/'))
            .then_with(|| left.cmp(right))
    });

    rows
}

/// Files fuzzy-matched against the full relative path.
fn ranked_files<'a>(query: &str, files: &'a [String]) -> Vec<&'a String> {
    let mut rows = files
        .iter()
        .filter_map(|path| {
            let score = fuzzy::best(query, [path.as_str()])?;

            Some((score, path))
        })
        .collect::<Vec<_>>();

    // Only the first `MENTION_ROWS` rows are ever shown. Selecting that prefix
    // in linear time and sorting just it keeps a keystroke cheap on a large
    // tree while producing the same order as sorting every match.
    if rows.len() > MENTION_ROWS {
        rows.select_nth_unstable_by(MENTION_ROWS - 1, compare_rows);
        rows.truncate(MENTION_ROWS);
    }

    rows.sort_by(compare_rows);

    rows.into_iter().map(|(_, path)| path).collect()
}

/// Ranking for file matches: best score, then shortest path, then path order.
fn compare_rows(
    (left_score, left): &(i32, &String),
    (right_score, right): &(i32, &String),
) -> std::cmp::Ordering {
    right_score
        .cmp(left_score)
        .then_with(|| left.len().cmp(&right.len()))
        .then_with(|| left.cmp(right))
}

/// Resumable sessions ranked by the best match of id and title, newest message
/// first when the scores tie.
fn session_rows(
    command: usize,
    query: &str,
    sessions: &[&SessionSummary],
    now: u64,
) -> Vec<Completion> {
    let mut ranked = sessions
        .iter()
        .filter_map(|session| {
            let score = fuzzy::best(query, [session.id.as_str(), session.title.as_str()])?;

            Some((score, session))
        })
        .collect::<Vec<_>>();

    ranked.sort_by(|(left_score, left), (right_score, right)| {
        right_score
            .cmp(left_score)
            .then_with(|| right.last_message_at.cmp(&left.last_message_at))
    });

    ranked
        .into_iter()
        .map(|(_, session)| {
            Completion::session(
                command,
                &session.id,
                &session.title,
                session.last_message_at,
                now,
            )
        })
        .collect()
}

/// Skills ranked by the best match of name and description.
fn skill_rows(command: usize, query: &str, skills: &[SkillView]) -> Vec<Completion> {
    let mut ranked = skills
        .iter()
        .filter_map(|skill| {
            let score = fuzzy::best(query, [skill.name.as_str(), skill.description.as_str()])?;

            Some((score, skill))
        })
        .collect::<Vec<_>>();

    ranked.sort_by(|(left_score, left), (right_score, right)| {
        right_score
            .cmp(left_score)
            .then_with(|| left.name.cmp(&right.name))
    });

    ranked
        .into_iter()
        .map(|(_, skill)| Completion::skill(command, &skill.name, &skill.description))
        .collect()
}

/// The composer text after completing a command: names with arguments get a
/// trailing space so typing, or the value popup, can continue immediately.
fn completed_command(spec: &CommandSpec) -> String {
    if spec.usage.split_whitespace().count() > 1 {
        format!("{} ", spec.name)
    } else {
        spec.name.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use crate::bridge::{SessionSummary, SkillView};

    use super::{COMMANDS, PROVIDERS};

    /// The reference time the completions below are rendered against.
    const NOW: u64 = 1_000_000;

    /// Command and fixed-value completion never depends on saved sessions or
    /// skills unless a test supplies them.
    fn suggestions(input: &str) -> Vec<super::Completion> {
        super::suggestions(input, &[], &[], &[], super::DEFAULT_LEVELS, NOW)
    }

    /// Borrowed session rows, as the composer passes them.
    fn refs(sessions: &[SessionSummary]) -> Vec<&SessionSummary> {
        sessions.iter().collect()
    }

    fn session(id: &str, title: &str, last_message_at: u64) -> SessionSummary {
        SessionSummary {
            id: id.to_owned(),
            title: title.to_owned(),
            last_message_at,
            project: "project".to_owned(),
            resumable: true,
        }
    }

    fn labels(input: &str) -> Vec<String> {
        suggestions(input)
            .into_iter()
            .map(|completion| completion.label())
            .collect()
    }

    fn names(input: &str) -> Vec<&'static str> {
        suggestions(input)
            .into_iter()
            .filter_map(|completion| completion.spec().map(|spec| spec.name))
            .collect()
    }

    #[test]
    fn drawer_routes_exclude_activity_from_completion() {
        assert!(!names("/").contains(&"/activity"));
    }

    #[test]
    fn a_bare_slash_lists_every_command() {
        assert_eq!(suggestions("/").len(), COMMANDS.len());
    }

    #[test]
    fn prefixes_match_only_the_first_token() {
        assert_eq!(names("/re"), vec!["/reasoning", "/resume"]);
        assert_eq!(names("/mc"), vec!["/mcp"]);
        assert_eq!(names("hello"), Vec::<&str>::new());
        assert_eq!(names("/missing"), Vec::<&str>::new());
        assert_eq!(names("/reasoning  high"), vec!["/reasoning"]);
        assert_eq!(names("/reasoning\thigh"), vec!["/reasoning"]);
    }

    #[test]
    fn reasoning_rows_cover_the_extended_vocabulary() {
        assert_eq!(
            labels("/reasoning "),
            vec![
                "/reasoning default",
                "/reasoning off",
                "/reasoning minimal",
                "/reasoning low",
                "/reasoning medium",
                "/reasoning high",
                "/reasoning xhigh",
                "/reasoning max",
            ]
        );
        assert_eq!(labels("/reasoning x"), vec!["/reasoning xhigh"]);
    }

    #[test]
    fn reasoning_rows_follow_the_models_own_levels() {
        use dx_core::provider::ReasoningEffort;

        let rows = super::suggestions(
            "/reasoning ",
            &[],
            &[],
            &[],
            &[
                ReasoningEffort::Default,
                ReasoningEffort::Low,
                ReasoningEffort::High,
            ],
            NOW,
        );

        assert_eq!(
            rows.iter()
                .map(|row| row.completed_input())
                .collect::<Vec<_>>(),
            vec!["/reasoning default", "/reasoning low", "/reasoning high"]
        );

        // A level the model does not offer is never suggested.
        assert!(
            super::suggestions(
                "/reasoning max",
                &[],
                &[],
                &[],
                &[ReasoningEffort::Default, ReasoningEffort::Low],
                NOW,
            )
            .is_empty()
        );
    }

    #[test]
    fn a_command_plus_space_offers_its_fixed_values() {
        assert_eq!(labels("/reasoning h"), vec!["/reasoning high"]);
        assert_eq!(
            labels("/login o"),
            vec!["/login openrouter", "/login opencode-go"]
        );
        assert_eq!(labels("/login c"), vec!["/login chatgpt"]);
        assert_eq!(labels("/login x"), Vec::<String>::new());
    }

    #[test]
    fn the_login_values_are_the_shared_route_ids() {
        let values = PROVIDERS.iter().map(|spec| spec.value).collect::<Vec<_>>();

        assert_eq!(values, dx_core::route::ALL);
    }

    #[test]
    fn completion_and_dispatch_share_one_whitespace_split() {
        assert!(suggestions("/plan ").is_empty());
        assert!(suggestions("/model a b").is_empty());
        assert!(suggestions("/resume id extra").is_empty());
        assert_eq!(labels("/reasoning  high"), vec!["/reasoning high"]);
        assert_eq!(labels("/reasoning\thigh"), vec!["/reasoning high"]);
        assert_eq!(
            labels("/login  o"),
            vec!["/login openrouter", "/login opencode-go"]
        );

        let (name, rest) = super::split_slash_input("/reasoning  high");
        assert_eq!((name, rest), ("/reasoning", Some("high")));
        let (name, rest) = super::split_slash_input("/plan");
        assert_eq!((name, rest), ("/plan", None));
    }

    #[test]
    fn command_arguments_are_validated_against_one_table() {
        let cases = [
            ("/plan", "", None),
            ("/plan", "foo", Some("usage: /plan")),
            ("/code", "alias policy", Some("usage: /code")),
            ("/coding", "", None),
            ("/coding", "alias policy", Some("usage: /code")),
            ("/model", "", None),
            ("/model", "a b", Some("usage: /model [route:model-id]")),
            ("/resume", "id extra", Some("usage: /resume <session-id>")),
            (
                "/reasoning",
                "high extra",
                Some("usage: /reasoning [level]"),
            ),
            ("/logout", "", Some("usage: /logout <provider>")),
            ("/login", "openrouter", None),
            ("/process", "list extra", None),
            ("/skill", "review value with spaces", None),
        ];

        for (command, argument, expected) in cases {
            let spec = super::canonical_spec(command).expect("known command");
            let actual = super::validate_command_argument(spec, argument);

            assert_eq!(
                actual,
                expected.map(str::to_owned).map_or(Ok(()), Err),
                "{command} {argument}"
            );
        }

        assert!(super::canonical_spec("/coding").is_some_and(|spec| spec.name == "/code"));
        assert!(super::canonical_spec("/pla").is_none());
    }

    #[test]
    fn accepting_a_value_inserts_the_whole_command() {
        let completion = suggestions("/reasoning h")
            .into_iter()
            .next()
            .expect("value");

        assert_eq!(completion.completed_input(), "/reasoning high");

        let login = suggestions("/login ch").into_iter().next().expect("value");

        assert_eq!(login.completed_input(), "/login chatgpt");
    }

    #[test]
    fn completion_adds_a_space_only_for_arguments() {
        let model = suggestions("/model")
            .into_iter()
            .find(|completion| completion.spec().is_some_and(|spec| spec.name == "/model"))
            .expect("model");
        let plan = suggestions("/plan")
            .into_iter()
            .find(|completion| completion.spec().is_some_and(|spec| spec.name == "/plan"))
            .expect("plan");

        assert_eq!(model.completed_input(), "/model ");
        assert_eq!(plan.completed_input(), "/plan");
    }

    #[test]
    fn the_command_table_advertises_the_expected_commands() {
        let command = suggestions("/re")
            .into_iter()
            .find(|completion| {
                completion
                    .spec()
                    .is_some_and(|spec| spec.name == "/reasoning")
            })
            .expect("command");

        assert_eq!(command.label(), "/reasoning");
        assert_eq!(command.hint(), "<level>");
        assert_eq!(command.description(), "set reasoning level");

        let level = suggestions("/reasoning ")
            .into_iter()
            .next()
            .expect("value");

        assert_eq!(level.hint(), "");
        assert_eq!(level.description(), "let the provider decide");

        assert_eq!(names("/log"), vec!["/login", "/logout"]);

        // `/coding` is a hidden alias; `/queue` and `/paste` were removed.
        for hidden in ["/coding", "/queue", "/paste"] {
            assert!(!COMMANDS.iter().any(|spec| spec.name == hidden), "{hidden}");
            assert!(suggestions(hidden).is_empty(), "{hidden}");
        }
    }

    #[test]
    fn resume_offers_saved_sessions_with_their_titles() {
        let sessions = vec![
            session("session-new", "fix the picker", 30),
            session("session-old", "write the docs", 10),
        ];
        let rows = super::suggestions(
            "/resume ",
            &refs(&sessions),
            &[],
            &[],
            super::DEFAULT_LEVELS,
            NOW,
        );

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].label(), "session-new");
        assert_eq!(rows[0].hint(), "");
        assert_eq!(rows[0].description(), "1w · fix the picker");
        assert_eq!(rows[0].completed_input(), "/resume session-new");
        assert_eq!(rows[0].spec().expect("command").name, "/resume");
        assert!(rows[0].value_spec().is_none());
    }

    #[test]
    fn resume_filtering_matches_ids_and_titles() {
        let sessions = vec![
            session("session-alpha", "fix the picker", 30),
            session("session-beta", "write the docs", 20),
        ];

        assert_eq!(
            super::suggestions(
                "/resume beta",
                &refs(&sessions),
                &[],
                &[],
                super::DEFAULT_LEVELS,
                NOW
            )
            .into_iter()
            .map(|row| row.label())
            .collect::<Vec<_>>(),
            vec!["session-beta"]
        );
        assert_eq!(
            super::suggestions(
                "/resume docs",
                &refs(&sessions),
                &[],
                &[],
                super::DEFAULT_LEVELS,
                NOW
            )
            .into_iter()
            .map(|row| row.label())
            .collect::<Vec<_>>(),
            vec!["session-beta"]
        );
        assert!(
            super::suggestions(
                "/resume zzz",
                &refs(&sessions),
                &[],
                &[],
                super::DEFAULT_LEVELS,
                NOW
            )
            .is_empty()
        );
    }

    fn skill(name: &str, description: &str) -> SkillView {
        SkillView {
            name: name.to_owned(),
            description: description.to_owned(),
            source: "user".to_owned(),
            commit: None,
            accepts_value: false,
        }
    }

    #[test]
    fn skill_offers_discovered_skills_by_name_and_description() {
        let skills = vec![
            skill("review", "Review a change for correctness."),
            skill("release", "Prepare a release."),
        ];
        let rows = super::suggestions("/skill ", &[], &skills, &[], super::DEFAULT_LEVELS, NOW);

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].label(), "release");
        assert_eq!(rows[0].description(), "Prepare a release.");
        assert_eq!(rows[0].completed_input(), "/skill release");
        assert_eq!(rows[0].spec().expect("command").name, "/skill");

        assert_eq!(
            super::suggestions("/skill rev", &[], &skills, &[], super::DEFAULT_LEVELS, NOW)
                .into_iter()
                .map(|row| row.label())
                .collect::<Vec<_>>(),
            vec!["review"]
        );
        assert_eq!(
            super::suggestions(
                "/skill correctness",
                &[],
                &skills,
                &[],
                super::DEFAULT_LEVELS,
                NOW,
            )
            .into_iter()
            .map(|row| row.label())
            .collect::<Vec<_>>(),
            vec!["review"]
        );
        assert!(
            super::suggestions("/skill zzz", &[], &skills, &[], super::DEFAULT_LEVELS, NOW)
                .is_empty()
        );
    }

    #[test]
    fn skill_is_advertised_with_a_hint() {
        let completion = suggestions("/ski").into_iter().next().expect("command row");

        assert_eq!(completion.label(), "/skill");
        assert_eq!(completion.hint(), "<skill> [value]");
        assert_eq!(completion.description(), "load a skill's instructions");
        assert_eq!(completion.completed_input(), "/skill ");
    }

    #[test]
    fn tab_completion_of_a_session_keeps_the_argument_form() {
        let sessions = vec![session("session-alpha", "fix the picker", 30)];
        let completion = super::suggestions(
            "/resume alp",
            &refs(&sessions),
            &[],
            &[],
            super::DEFAULT_LEVELS,
            NOW,
        )
        .into_iter()
        .next()
        .expect("session row");

        assert_eq!(completion.completed_input(), "/resume session-alpha");
    }

    /// The full ranking the top-N selection must reproduce exactly.
    fn reference_ranked<'a>(query: &str, files: &'a [String]) -> Vec<&'a String> {
        let mut rows = files
            .iter()
            .filter_map(|path| super::fuzzy::score(query, path).map(|score| (score, path)))
            .collect::<Vec<_>>();

        rows.sort_by(super::compare_rows);

        rows.into_iter()
            .take(super::MENTION_ROWS)
            .map(|(_, path)| path)
            .collect()
    }

    #[test]
    fn mention_ranking_matches_a_full_sort_on_a_large_tree() {
        let files = (0..50_000)
            .map(|index| match index % 4 {
                0 => format!("src/fuzzy_{index:05}.rs"),
                1 => format!("crates/module{}/src/main_{index:05}.rs", index % 97),
                2 => format!("docs/notes/{index:05}-matching.md"),
                _ => format!("vendor/deep/tree/path_{index:05}/file.rs"),
            })
            .collect::<Vec<_>>();

        for query in ["a", "src/", "@", "fuzzy.rs", "zzzzz"] {
            let rows = super::ranked_files(query, &files);

            assert_eq!(rows, reference_ranked(query, &files), "query {query}");
            assert!(rows.len() <= super::MENTION_ROWS, "query {query}");
        }
    }

    fn project_files() -> Vec<String> {
        vec![
            "src/".to_owned(),
            "src/main.rs".to_owned(),
            "src/tools/".to_owned(),
            "src/tools/read.rs".to_owned(),
            "tests/".to_owned(),
            "tests/agent.rs".to_owned(),
            "README.md".to_owned(),
        ]
    }

    #[test]
    fn a_mention_completes_a_path_inside_the_prompt() {
        let files = project_files();
        let rows = super::suggestions(
            "explain @src/ma",
            &[],
            &[],
            &files,
            super::DEFAULT_LEVELS,
            NOW,
        );

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].label(), "src/main.rs");
        assert_eq!(rows[0].completed_input(), "explain @src/main.rs");
        assert!(rows[0].is_mention());
        assert!(rows[0].spec().is_none());
    }

    #[test]
    fn a_bare_at_lists_root_entries_and_a_slash_drills_down() {
        let files = project_files();
        let root = super::suggestions("@", &[], &[], &files, super::DEFAULT_LEVELS, NOW)
            .into_iter()
            .map(|row| row.label())
            .collect::<Vec<_>>();

        assert_eq!(root, vec!["src/", "tests/", "README.md"]);

        let children = super::suggestions("@src/", &[], &[], &files, super::DEFAULT_LEVELS, NOW)
            .into_iter()
            .map(|row| row.label())
            .collect::<Vec<_>>();

        assert_eq!(children, vec!["src/tools/", "src/main.rs"]);
    }

    #[test]
    fn mention_rows_rank_fuzzy_paths_and_enforce_a_limit() {
        let files = vec!["src/read.rs".to_owned(), "src/reader.rs".to_owned()];
        let rows = super::suggestions("@reader", &[], &[], &files, super::DEFAULT_LEVELS, NOW);

        assert_eq!(rows[0].label(), "src/reader.rs");
        assert_eq!(rows.len(), 1, "{rows:?}");

        let many = (0..80)
            .map(|index| format!("file-{index}.rs"))
            .collect::<Vec<_>>();
        let rows = super::suggestions("@file", &[], &[], &many, super::DEFAULT_LEVELS, NOW);

        assert_eq!(rows.len(), super::MENTION_ROWS);
    }

    #[test]
    fn mentions_only_match_the_final_token_and_never_slash_commands() {
        let files = project_files();

        assert!(
            super::suggestions("mail foo@bar", &[], &[], &files, super::DEFAULT_LEVELS, NOW)
                .is_empty()
        );
        assert!(
            super::suggestions(
                "@src/main.rs done",
                &[],
                &[],
                &files,
                super::DEFAULT_LEVELS,
                NOW
            )
            .is_empty()
        );
        assert!(
            super::suggestions("/attach @src", &[], &[], &files, super::DEFAULT_LEVELS, NOW)
                .is_empty()
        );
    }

    #[test]
    fn the_swarm_command_takes_a_budget_flag_a_task_and_four_subcommands() {
        use crate::bridge::SwarmCommand;

        let start = |task: &str| SwarmCommand::Start {
            task: task.to_owned(),
            budget_usd: None,
        };
        let budgeted = |task: &str, usd: &str| SwarmCommand::Start {
            task: task.to_owned(),
            budget_usd: Some(usd.to_owned()),
        };

        // The specification's grammar: a bare task starts a swarm.
        let cases = [
            ("audit the parser", Ok(start("audit the parser"))),
            ("  audit the parser  ", Ok(start("audit the parser"))),
            ("Fix the Auth Flow", Ok(start("Fix the Auth Flow"))),
            ("start audit the parser", Ok(start("audit the parser"))),
            ("start   spaced   task  ", Ok(start("spaced   task"))),
            ("--budget 2.50 audit it", Ok(budgeted("audit it", "2.50"))),
            (
                "start --budget 2.50 audit it",
                Ok(budgeted("audit it", "2.50")),
            ),
            ("", Ok(SwarmCommand::Board)),
            ("board", Ok(SwarmCommand::Board)),
            (
                "budget 2.50",
                Ok(SwarmCommand::Budget {
                    usd: "2.50".to_owned(),
                }),
            ),
            ("finish", Ok(SwarmCommand::Finish)),
            ("status", Ok(SwarmCommand::Status)),
        ];

        for (argument, expected) in cases {
            assert_eq!(super::parse_swarm(argument), expected, "{argument}");
        }

        for (argument, expected) in [
            ("start", "usage: /swarm [--budget <usd>] <task>"),
            ("--budget", "usage: /swarm [--budget <usd>] <task>"),
            ("--budget 3", "usage: /swarm [--budget <usd>] <task>"),
            ("--budget 3 ", "usage: /swarm [--budget <usd>] <task>"),
            ("budget", "usage: /swarm budget <usd>"),
            ("board now", "takes no argument"),
            ("finish later", "takes no argument"),
            ("status please", "takes no argument"),
        ] {
            let error = super::parse_swarm(argument).expect_err(argument);

            assert!(error.contains(expected), "{argument}: {error}");
        }

        // A first word that is a subcommand is one: a task spelled with it is
        // told which argument the subcommand takes rather than started.
        let error = super::parse_swarm("status of the parsers please").expect_err("not a task");

        assert!(error.contains("takes no argument"), "{error}");
    }

    #[test]
    fn usage_is_advertised_by_completion_and_palette() {
        assert_eq!(names("/us"), vec!["/usage"]);

        let row = suggestions("/usage")
            .into_iter()
            .find(|completion| completion.spec().is_some_and(|spec| spec.name == "/usage"))
            .expect("usage completion");

        assert_eq!(row.hint(), "");
        assert!(row.description().contains("usage"), "{}", row.description());

        let palette = super::palette_rows("usage")
            .map(|spec| spec.name)
            .collect::<Vec<_>>();

        assert_eq!(palette, vec!["/usage"]);
        assert_eq!(
            COMMANDS
                .iter()
                .find(|spec| spec.name == "/usage")
                .expect("usage command")
                .group(),
            "Activity"
        );
    }

    #[test]
    fn fork_is_advertised_by_completion_and_palette() {
        let spec = COMMANDS
            .iter()
            .find(|spec| spec.name == "/fork")
            .expect("fork command");

        assert_eq!(spec.usage, "/fork");
        assert_eq!(spec.hint, "");
        assert!(spec.description.contains("fork"), "{}", spec.description);
        assert_eq!(spec.group(), "Session / model");

        let row = suggestions("/fork")
            .into_iter()
            .find(|completion| completion.spec().is_some_and(|spec| spec.name == "/fork"))
            .expect("fork completion");

        assert_eq!(row.label(), "/fork");
        assert_eq!(row.hint(), "");
        assert!(row.description().contains("fork"), "{}", row.description());
        assert!(super::palette_rows("fork").any(|spec| spec.name == "/fork"));
    }
}
