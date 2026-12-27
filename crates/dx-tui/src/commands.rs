//! One table and one resolution policy for slash-command display, completion
//! and validation.
//!
//! Dispatch stays in [`crate::run`] because arguments carry command-specific
//! meaning; this module decides what a command buffer is allowed to do.

use std::ops::Range;

use dx_core::event::SkillInvocation;
use dx_core::provider::ReasoningEffort;
use dx_core::route;
use dx_session::swarm::SwarmCommand;

use crate::bridge::{ModelRow, ModelRowExt, SessionSummary, SkillView};
use crate::fuzzy;
use crate::state::AppState;

pub use dx_session::swarm::parse_swarm;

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
    /// A non-empty rest of the line; the handler validates its value.
    RequiredRest,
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
            "/help" | "/show-reasoning" | "/plan" | "/code" | "/latest" | "/new" | "/fork"
            | "/compact" | "/agents" | "/tasks" | "/mcp" | "/usage" | "/handoff" | "/quit"
            | "/process" => ArgumentRule::None,
            "/model" | "/reasoning" | "/resume" | "/login" => ArgumentRule::OptionalToken,
            "/onboarding" => ArgumentRule::None,
            "/logout" => ArgumentRule::RequiredToken,
            "/attach" | "/btw" => ArgumentRule::RequiredRest,
            "/swarm" => ArgumentRule::Rest,
            _ => ArgumentRule::Rest,
        }
    }

    pub(crate) fn group(self) -> &'static str {
        match self.name {
            "/model" | "/reasoning" | "/show-reasoning" | "/plan" | "/code" | "/new"
            | "/resume" | "/fork" | "/compact" => "Session / model",
            "/attach" | "/btw" | "/handoff" | "/latest" => "Prompt",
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

/// One owned palette row: a built-in command or one installed skill.
///
/// Skill rows are owned because they come from the session's current skill
/// catalog, scoped to its target and generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PaletteRow {
    Command(&'static CommandSpec),
    Skill {
        target: Option<String>,
        generation: u64,
        name: String,
        description: String,
        accepts_value: bool,
    },
}

impl PaletteRow {
    pub(crate) fn id(&self) -> PaletteRowId {
        match self {
            Self::Command(spec) => PaletteRowId::Command(spec.name),
            Self::Skill {
                target,
                generation,
                name,
                ..
            } => PaletteRowId::Skill {
                target: target.clone(),
                generation: *generation,
                name: name.clone(),
            },
        }
    }

    pub(crate) fn name(&self) -> String {
        match self {
            Self::Command(spec) => spec.name.to_owned(),
            Self::Skill { name, .. } => format!("/skill:{name}"),
        }
    }

    pub(crate) fn description(&self) -> &str {
        match self {
            Self::Command(spec) => spec.description,
            Self::Skill { description, .. } => description,
        }
    }

    pub(crate) fn group(&self) -> &'static str {
        match self {
            Self::Command(spec) => spec.group(),
            Self::Skill { .. } => "Prompt",
        }
    }

    pub(crate) fn shortcut(&self) -> &'static str {
        match self {
            Self::Command(spec) => spec.shortcut(),
            Self::Skill { .. } => "",
        }
    }
}

/// Owned palette rows in display order, filtered by `query`.
pub(crate) fn palette_rows(state: &AppState, query: &str) -> Vec<PaletteRow> {
    let query = query.trim().to_lowercase();
    let mut rows = Vec::new();

    for group in ["Session / model", "Prompt", "Activity", "App"] {
        for spec in COMMANDS.iter().filter(|spec| {
            spec.group() == group
                && (spec.name.contains(&query)
                    || spec.description.to_lowercase().contains(&query)
                    || group.to_lowercase().contains(&query))
        }) {
            rows.push(PaletteRow::Command(spec));
        }

        if group != "Prompt" {
            continue;
        }

        for skill in &state.discovery.skills {
            let name = format!("/skill:{}", skill.name);
            let matches = query.is_empty()
                || name.to_lowercase().contains(&query)
                || skill.name.to_lowercase().contains(&query)
                || skill.description.to_lowercase().contains(&query)
                || "prompt".contains(&query);
            if !matches {
                continue;
            }

            rows.push(PaletteRow::Skill {
                target: state.discovery.skill_target.clone(),
                generation: state.discovery.skill_generation,
                name: skill.name.clone(),
                description: skill.description.clone(),
                accepts_value: skill.accepts_value,
            });
        }
    }

    rows
}

/// Stable identity of one visible palette row.
///
/// Palette rendering, keyboard activation and mouse hit testing pass this
/// identity instead of a filtered-list index, so a changed filter or list can
/// never redirect an activation to a different command.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum PaletteRowId {
    Command(&'static str),
    Skill {
        target: Option<String>,
        generation: u64,
        name: String,
    },
}

impl PaletteRowId {
    pub(crate) fn name(&self) -> String {
        match self {
            Self::Command(name) => (*name).to_owned(),
            Self::Skill { name, .. } => format!("/skill:{name}"),
        }
    }

    /// Whether two row identities select the same logical command across a
    /// catalog refresh. Skill generations may advance while the chosen skill
    /// stays installed; a different target or name is a different row.
    pub(crate) fn matches_selection(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Command(left), Self::Command(right)) => left == right,
            (
                Self::Skill {
                    target: left_target,
                    name: left_name,
                    ..
                },
                Self::Skill {
                    target: right_target,
                    name: right_name,
                    ..
                },
            ) => left_target == right_target && left_name == right_name,
            _ => false,
        }
    }
}

/// Palette rows in display order, each with its typed identity.
pub(crate) fn palette_row_ids(state: &AppState, query: &str) -> Vec<PaletteRowId> {
    palette_rows(state, query)
        .iter()
        .map(PaletteRow::id)
        .collect()
}

/// The palette row selected by the current filter and selection index.
pub(crate) fn palette_selected_row(state: &AppState) -> Option<PaletteRowId> {
    if state.palette_selection_missing {
        return None;
    }
    let rows = palette_row_ids(state, state.palette_filter.as_str());
    let last = rows.len().checked_sub(1)?;

    Some(rows[state.palette_index.min(last)].clone())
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
        name: "/login",
        usage: "/login [provider]",
        hint: "<provider>",
        description: "sign in to a provider",
        values: PROVIDERS,
    },
    CommandSpec {
        name: "/onboarding",
        usage: "/onboarding",
        hint: "",
        description: "set up a provider and default model",
        values: &[],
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
        name: "/compact",
        usage: "/compact",
        hint: "",
        description: "compact older context now",
        values: &[],
    },
    CommandSpec {
        name: "/resume",
        usage: "/resume [session-id]",
        hint: "[session-id]",
        description: "open a saved session",
        values: &[],
    },
    CommandSpec {
        name: "/process",
        usage: "/process",
        hint: "",
        description: "open background processes",
        values: &[],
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

/// What submitting one slash-command buffer should do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandDecision {
    /// Run the resolved, canonical command text.
    Run(String),
    /// Put the canonical command prefix in the composer for a missing argument.
    Prefill(String),
    /// Refuse the buffer without consuming it. `range` is UTF-8 byte offsets
    /// into the submitted buffer for the invalid token.
    Invalid { range: Range<usize>, hint: String },
}

struct SlashInput<'a> {
    name: &'a str,
    name_range: Range<usize>,
    argument: &'a str,
    argument_range: Range<usize>,
}

fn parse_slash_input(input: &str) -> Option<SlashInput<'_>> {
    let start = input.find(|character: char| !character.is_whitespace())?;
    if !input[start..].starts_with('/') {
        return None;
    }

    let end = input.trim_end().len();
    let name_end = input[start..end]
        .find(char::is_whitespace)
        .map_or(end, |offset| start + offset);
    let argument_start = input[name_end..end]
        .find(|character: char| !character.is_whitespace())
        .map_or(end, |offset| name_end + offset);

    Some(SlashInput {
        name: &input[start..name_end],
        name_range: start..name_end,
        argument: &input[argument_start..end],
        argument_range: argument_start..end,
    })
}

fn slash_tokens(input: &str, range: Range<usize>) -> Vec<(Range<usize>, &str)> {
    let slice = &input[range.clone()];
    let mut tokens = Vec::new();
    let mut start = None;

    for (offset, character) in slice.char_indices() {
        if character.is_whitespace() {
            if let Some(start) = start.take() {
                tokens.push((
                    range.start + start..range.start + offset,
                    &slice[start..offset],
                ));
            }
        } else if start.is_none() {
            start = Some(offset);
        }
    }

    if let Some(start) = start {
        tokens.push((range.start + start..range.end, &slice[start..]));
    }

    tokens
}

fn usage_hint(spec: &CommandSpec) -> String {
    format!("usage: {}", spec.usage)
}

fn usage_or_error(spec: &CommandSpec, message: String) -> String {
    if message.starts_with("usage:") || message.starts_with("unknown command") {
        return message;
    }

    if let Some((detail, _)) = message.split_once("; usage:") {
        return format!("usage: {} — {detail}", spec.usage);
    }

    format!("usage: {} — {message}", spec.usage)
}

fn selected_argument(spec: &CommandSpec, selected: Option<&Completion>) -> Option<String> {
    let row = selected?;
    if row.mention || row.spec()?.name != spec.name {
        return None;
    }

    let completed = row.completed_input();
    let rest = completed.strip_prefix(spec.name)?.strip_prefix(' ')?;

    (!rest.is_empty()).then(|| rest.to_owned())
}

fn bare_command(state: &AppState, spec: &CommandSpec) -> CommandDecision {
    match spec.argument_rule() {
        ArgumentRule::None | ArgumentRule::OptionalToken => {
            CommandDecision::Run(spec.name.to_owned())
        }
        ArgumentRule::RequiredToken | ArgumentRule::RequiredRest => {
            CommandDecision::Prefill(format!("{} ", spec.name))
        }
        ArgumentRule::Rest => match spec.name {
            "/swarm" => {
                if state.swarm.as_ref().is_some_and(|swarm| swarm.is_active()) {
                    CommandDecision::Run("/swarm".to_owned())
                } else {
                    CommandDecision::Prefill("/swarm ".to_owned())
                }
            }
            _ => CommandDecision::Prefill(format!("{} ", spec.name)),
        },
    }
}

/// Resolve one composer command buffer against the command table.
///
/// An exact registered command wins over an implicit prefix match; a visible
/// selected completion may choose a command or complete a structured argument,
/// but never replaces a free-form value. Invalid forms return the UTF-8 byte
/// range of the offending token in `input` and a short usage hint.
pub fn resolve_command(
    state: &AppState,
    input: &str,
    selected: Option<&Completion>,
) -> CommandDecision {
    let Some(parsed) = parse_slash_input(input) else {
        let trimmed = input.trim();
        let start = input.find(trimmed).unwrap_or(0);
        let name = trimmed.split_whitespace().next().unwrap_or("");

        return CommandDecision::Invalid {
            range: start..start + trimmed.len(),
            hint: format!("unknown command {name}; try /help"),
        };
    };

    if parsed.name == "/skill" || parsed.name.starts_with("/skill:") {
        return resolve_skill_command(state, input, &parsed, selected);
    }

    let Some(spec) = canonical_spec(parsed.name) else {
        return resolve_prefix(state, &parsed, selected);
    };

    resolve_spec(state, input, &parsed, spec, selected)
}

fn resolve_prefix(
    state: &AppState,
    parsed: &SlashInput<'_>,
    selected: Option<&Completion>,
) -> CommandDecision {
    if let Some(row) = selected
        && !row.mention
        && row.value.is_none()
        && let Some(spec) = row.spec()
        && row.label == spec.name
        && spec.name.starts_with(parsed.name)
    {
        return bare_command(state, spec);
    }

    CommandDecision::Invalid {
        range: parsed.name_range.clone(),
        hint: format!("unknown command {}; try /help", parsed.name),
    }
}

fn resolve_spec(
    state: &AppState,
    input: &str,
    parsed: &SlashInput<'_>,
    spec: &CommandSpec,
    selected: Option<&Completion>,
) -> CommandDecision {
    if parsed.argument.is_empty() {
        if matches!(spec.name, "/model" | "/resume")
            && input[parsed.name_range.end..].starts_with(char::is_whitespace)
            && let Some(arg) = selected_argument(spec, selected)
            && !arg.contains(char::is_whitespace)
            && let Some(decision) = valid_token_command(state, spec, &arg)
        {
            return decision;
        }

        return bare_command(state, spec);
    }

    match spec.argument_rule() {
        ArgumentRule::None => {
            let tokens = slash_tokens(input, parsed.argument_range.clone());
            let range = tokens
                .first()
                .map_or(parsed.argument_range.clone(), |(range, _)| range.clone());

            CommandDecision::Invalid {
                range,
                hint: usage_hint(spec),
            }
        }
        ArgumentRule::OptionalToken | ArgumentRule::RequiredToken => {
            resolve_token_command(state, input, parsed, spec, selected)
        }
        ArgumentRule::RequiredRest => {
            CommandDecision::Run(format!("{} {}", spec.name, parsed.argument))
        }
        ArgumentRule::Rest => resolve_rest_command(input, parsed, spec),
    }
}

fn resolve_token_command(
    state: &AppState,
    input: &str,
    parsed: &SlashInput<'_>,
    spec: &CommandSpec,
    selected: Option<&Completion>,
) -> CommandDecision {
    let tokens = slash_tokens(input, parsed.argument_range.clone());

    if tokens.len() > 1 {
        return CommandDecision::Invalid {
            range: tokens[1].0.clone(),
            hint: usage_hint(spec),
        };
    }

    let Some((range, token)) = tokens.first() else {
        return bare_command(state, spec);
    };

    if let Some(arg) = selected_argument(spec, selected)
        && !arg.contains(char::is_whitespace)
        && let Some(decision) = valid_token_command(state, spec, &arg)
    {
        return decision;
    }

    valid_token_command(state, spec, token)
        .unwrap_or_else(|| invalid_token_decision(state, spec, token, range.clone()))
}

fn valid_token_command(
    state: &AppState,
    spec: &CommandSpec,
    token: &str,
) -> Option<CommandDecision> {
    let decision = CommandDecision::Run(format!("{} {}", spec.name, token));

    match spec.name {
        "/login" | "/logout" => route::resolve(token).map(|_| decision),
        "/reasoning" => ReasoningEffort::parse(token)
            .filter(|effort| state.reasoning_options().contains(effort))
            .map(|_| decision),
        _ => Some(decision),
    }
}

fn invalid_token_decision(
    state: &AppState,
    spec: &CommandSpec,
    token: &str,
    range: Range<usize>,
) -> CommandDecision {
    let hint = match spec.name {
        "/reasoning" => {
            let offered = state
                .reasoning_options()
                .iter()
                .map(|level| level.label())
                .collect::<Vec<_>>()
                .join(", ");

            match ReasoningEffort::parse(token) {
                None => format!(
                    "usage: {} — invalid reasoning level; choose one of {offered}",
                    spec.usage
                ),
                Some(effort) => format!(
                    "usage: {} — this model does not offer `{}`; choose one of {offered}",
                    spec.usage,
                    effort.label()
                ),
            }
        }
        "/logout" => format!("usage: {} (litellm removes its saved URL too)", spec.usage),
        _ => usage_hint(spec),
    };

    CommandDecision::Invalid { range, hint }
}

fn resolve_rest_command(
    input: &str,
    parsed: &SlashInput<'_>,
    spec: &CommandSpec,
) -> CommandDecision {
    match spec.name {
        "/swarm" => resolve_swarm(input, parsed, spec),
        _ => CommandDecision::Run(format!("{} {}", spec.name, parsed.argument)),
    }
}

/// What a `/skill:<name> [value]` buffer failed to parse as.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SkillParseError {
    hint: String,
    range: Range<usize>,
}

impl SkillParseError {
    fn usage(range: Range<usize>) -> Self {
        Self {
            hint: "usage: /skill:<name> [value]".to_owned(),
            range,
        }
    }
}

/// Split one `/skill:<name> [value]` buffer into its raw skill name, optional
/// value, and the buffer range the value occupies for inline validation.
///
/// A bare `/skill` or `/skill:` leaves an empty name and no value; callers
/// resolve that against suggestions or reject it when none is visible. The old
/// spaced `/skill review` form is rejected before validation.
fn parse_skill_buffer(input: &str) -> Result<(&str, Option<&str>, Range<usize>), SkillParseError> {
    let Some(parsed) = parse_slash_input(input) else {
        return Err(SkillParseError::usage(0..input.len()));
    };

    if parsed.name == "/skill" {
        if !parsed.argument.is_empty() {
            return Err(SkillParseError {
                hint: "unknown command /skill; use /skill:<name>".to_owned(),
                range: parsed.name_range,
            });
        }

        return Ok(("", None, parsed.argument_range));
    }

    let Some(name) = parsed.name.strip_prefix("/skill:") else {
        return Err(SkillParseError::usage(parsed.name_range));
    };

    if name.is_empty() && !parsed.argument.is_empty() {
        return Err(SkillParseError::usage(parsed.argument_range));
    }

    let value = (!parsed.argument.is_empty()).then_some(parsed.argument);

    Ok((name, value, parsed.argument_range))
}

/// Validate that a resolved skill accepts the value its invocation carries.
fn validate_skill_value(
    name: &str,
    accepts_value: bool,
    value: Option<&str>,
) -> Result<(), String> {
    if value.is_some() && !accepts_value {
        return Err(format!(
            "usage: /skill:{name} [value] — skill `{name}` takes no value (no $ARGUMENTS placeholder)"
        ));
    }

    Ok(())
}

/// Parse a canonical `/skill:<name> [value]` invocation against the current
/// catalog. Values are free text, but only a skill with a placeholder accepts
/// one.
pub(crate) fn parse_skill_invocation(
    state: &AppState,
    text: &str,
) -> Result<SkillInvocation, String> {
    let (name, value, _) = parse_skill_buffer(text).map_err(|error| error.hint)?;

    if name.is_empty() {
        return Err("usage: /skill:<name> [value]".to_owned());
    }

    let Some(skill) = state
        .discovery
        .skills
        .iter()
        .find(|skill| skill.name == name)
    else {
        return Err(format!(
            "usage: /skill:<name> [value] — unknown skill {name}"
        ));
    };

    validate_skill_value(&skill.name, skill.accepts_value, value)?;

    Ok(SkillInvocation::new(
        skill.name.clone(),
        value.map(str::to_owned),
    ))
}

/// Resolve a deferred `/skill:<name> [value]` buffer against the catalog it was
/// submitted for. An exact installed name wins; otherwise the first visible
/// suggestion for a partial command name resolves the invocation, never the
/// free-form value.
pub(crate) fn resolve_deferred_skill(
    skills: &[SkillView],
    input: &str,
) -> Result<SkillInvocation, String> {
    let (name, value, _) = parse_skill_buffer(input).map_err(|error| error.hint)?;

    let chosen = if !name.is_empty()
        && let Some(skill) = skills.iter().find(|skill| skill.name == name)
    {
        skill
    } else {
        let suggestion = skill_command_suggestions(&format!("/skill:{name}"), skills)
            .into_iter()
            .next();
        let Some(suggested_name) = suggestion.as_ref().and_then(Completion::skill_name) else {
            return Err(if name.is_empty() {
                "usage: /skill:<name> [value]".to_owned()
            } else {
                format!("usage: /skill:<name> [value] — unknown skill {name}")
            });
        };
        skills
            .iter()
            .find(|skill| skill.name == suggested_name)
            .ok_or_else(|| {
                format!("usage: /skill:<name> [value] — unknown skill {suggested_name}")
            })?
    };

    validate_skill_value(&chosen.name, chosen.accepts_value, value)?;

    Ok(SkillInvocation::new(
        chosen.name.clone(),
        value.map(str::to_owned),
    ))
}

fn resolve_skill_command(
    state: &AppState,
    input: &str,
    parsed: &SlashInput<'_>,
    selected: Option<&Completion>,
) -> CommandDecision {
    let (suffix, value, argument_range) = match parse_skill_buffer(input) {
        Ok(parsed) => parsed,
        Err(error) => {
            return CommandDecision::Invalid {
                range: error.range,
                hint: error.hint,
            };
        }
    };
    let loaded = state.skills_loaded();

    if loaded {
        if !suffix.is_empty()
            && let Some(skill) = state
                .discovery
                .skills
                .iter()
                .find(|skill| skill.name == suffix)
        {
            return skill_invocation_decision(
                &skill.name,
                skill.accepts_value,
                value,
                &argument_range,
            );
        }

        if let Some(row) = selected.filter(|row| !row.mention)
            && let Some(name) = row.skill_name()
        {
            let Some(skill) = state
                .discovery
                .skills
                .iter()
                .find(|skill| skill.name == name)
            else {
                return CommandDecision::Invalid {
                    range: parsed.name_range.clone(),
                    hint: format!("usage: /skill:<name> [value] — unknown skill {name}"),
                };
            };
            let command = format!("/skill:{name}");
            if command.starts_with(parsed.name) {
                return skill_invocation_decision(
                    &skill.name,
                    skill.accepts_value,
                    value,
                    &argument_range,
                );
            }
        }

        if suffix.is_empty() {
            return CommandDecision::Invalid {
                range: parsed.name_range.clone(),
                hint: "usage: /skill:<name> [value]".to_owned(),
            };
        }

        return CommandDecision::Invalid {
            range: parsed.name_range.clone(),
            hint: format!("usage: /skill:<name> [value] — unknown skill {suffix}"),
        };
    }

    if !suffix.is_empty() {
        let invocation = SkillInvocation::new(suffix.to_owned(), value.map(str::to_owned));

        return CommandDecision::Run(invocation.label());
    }

    CommandDecision::Invalid {
        range: parsed.name_range.clone(),
        hint: "loading skills…; usage: /skill:<name> [value]".to_owned(),
    }
}

fn skill_invocation_decision(
    name: &str,
    accepts_value: bool,
    value: Option<&str>,
    argument_range: &Range<usize>,
) -> CommandDecision {
    if let Err(hint) = validate_skill_value(name, accepts_value, value) {
        return CommandDecision::Invalid {
            range: argument_range.clone(),
            hint,
        };
    }

    CommandDecision::Run(SkillInvocation::new(name.to_owned(), value.map(str::to_owned)).label())
}

fn resolve_swarm(input: &str, parsed: &SlashInput<'_>, spec: &CommandSpec) -> CommandDecision {
    let argument = parsed.argument;
    let command = match parse_swarm(argument) {
        Ok(command) => command,
        Err(message) => {
            let tokens = slash_tokens(input, parsed.argument_range.clone());
            let range = if let Some((action, rest)) = tokens.split_first()
                && matches!(action.1, "board" | "finish" | "status")
                && let Some((extra, _)) = rest.first()
            {
                extra.clone()
            } else {
                parsed.argument_range.end..parsed.argument_range.end
            };

            return CommandDecision::Invalid {
                range,
                hint: usage_or_error(spec, message),
            };
        }
    };

    match command {
        SwarmCommand::Budget { usd } => {
            let tokens = slash_tokens(input, parsed.argument_range.clone());
            if tokens.len() > 2 {
                return CommandDecision::Invalid {
                    range: tokens[2].0.clone(),
                    hint: "usage: /swarm budget <usd>".to_owned(),
                };
            }

            let Some((range, _)) = tokens.get(1) else {
                return CommandDecision::Invalid {
                    range: parsed.argument_range.end..parsed.argument_range.end,
                    hint: "usage: /swarm budget <usd>".to_owned(),
                };
            };

            if let Err(error) = dx_core::swarm::parse_usd(&usd) {
                return CommandDecision::Invalid {
                    range: range.clone(),
                    hint: format!("usage: /swarm budget <usd> ({error})"),
                };
            }

            CommandDecision::Run(format!("/swarm budget {usd}"))
        }
        SwarmCommand::Start { budget_usd, .. } => {
            if let Some(budget) = budget_usd.as_deref() {
                let tokens = slash_tokens(input, parsed.argument_range.clone());
                let amount = tokens
                    .windows(2)
                    .find(|pair| pair[0].1 == "--budget")
                    .map(|pair| pair[1].clone());

                if let Some((range, _)) = amount {
                    if let Err(error) = dx_core::swarm::parse_usd(budget) {
                        return CommandDecision::Invalid {
                            range,
                            hint: format!("usage: /swarm --budget <usd> <task> ({error})"),
                        };
                    }
                } else if let Err(error) = dx_core::swarm::parse_usd(budget) {
                    return CommandDecision::Invalid {
                        range: parsed.argument_range.clone(),
                        hint: format!("usage: /swarm --budget <usd> <task> ({error})"),
                    };
                }
            }

            CommandDecision::Run(format!("/swarm {argument}"))
        }
        SwarmCommand::Board | SwarmCommand::Status | SwarmCommand::Finish => {
            CommandDecision::Run(format!("/swarm {argument}"))
        }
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
    ValueSpec {
        value: "litellm",
        description: "LiteLLM gateway URL and API key",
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

/// Stable identity of one visible completion row.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum CompletionId {
    Command(&'static str),
    Argument {
        command: &'static str,
        completed: String,
    },
    Skill {
        name: String,
    },
    Mention {
        completed: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SkillCompletion {
    name: String,
    accepts_value: bool,
}

/// One row in the completion popup: a command, a fixed argument value for one,
/// a dynamically generated value such as a saved session, an installed skill,
/// or a project path after `@`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    /// Index into [`COMMANDS`]; `None` for a file mention or skill row.
    command: Option<usize>,
    /// Index into the command's [`CommandSpec::values`] for a fixed argument.
    value: Option<usize>,
    id: CompletionId,
    label: String,
    hint: String,
    description: String,
    completed: String,
    mention: bool,
    skill: Option<SkillCompletion>,
}

impl Completion {
    fn command(index: usize) -> Self {
        let spec = &COMMANDS[index];

        Self {
            command: Some(index),
            value: None,
            id: CompletionId::Command(spec.name),
            label: spec.name.to_owned(),
            hint: spec.hint.to_owned(),
            description: spec.description.to_owned(),
            completed: completed_command(spec),
            mention: false,
            skill: None,
        }
    }

    fn fixed_value(index: usize, value: usize) -> Self {
        let spec = &COMMANDS[index];
        let argument = &spec.values[value];

        let completed = format!("{} {}", spec.name, argument.value);

        Self {
            command: Some(index),
            value: Some(value),
            id: CompletionId::Argument {
                command: spec.name,
                completed: completed.clone(),
            },
            label: format!("{} {}", spec.name, argument.value),
            hint: String::new(),
            description: argument.description.to_owned(),
            completed,
            mention: false,
            skill: None,
        }
    }

    /// A reasoning level offered as the argument to `/reasoning`.
    fn reasoning(command: usize, effort: dx_core::provider::ReasoningEffort) -> Self {
        let spec = &COMMANDS[command];
        let completed = format!("{} {}", spec.name, effort.label());

        Self {
            command: Some(command),
            value: None,
            id: CompletionId::Argument {
                command: spec.name,
                completed: completed.clone(),
            },
            label: completed.clone(),
            hint: String::new(),
            description: reasoning_description(effort).to_owned(),
            completed,
            mention: false,
            skill: None,
        }
    }

    /// A saved session offered as the argument to `/resume`. The row shows
    /// only human fields; the session id stays in the completed invocation.
    fn session(command: usize, id: &str, title: &str, last_message_at: u64, now: u64) -> Self {
        let spec = &COMMANDS[command];
        let completed = format!("{} {id}", spec.name);
        let title = title.trim();
        let label = if title.is_empty() {
            "untitled session".to_owned()
        } else {
            title.to_owned()
        };

        Self {
            command: Some(command),
            value: None,
            id: CompletionId::Argument {
                command: spec.name,
                completed: completed.clone(),
            },
            label,
            hint: String::new(),
            description: crate::state::format_age(last_message_at, now),
            completed,
            mention: false,
            skill: None,
        }
    }

    /// A discovered model offered as the argument to `/model`.
    fn model(command: usize, model: &ModelRow) -> Self {
        let spec = &COMMANDS[command];
        let completed = format!("{} {}", spec.name, model.id);
        let display = model.display_name();
        let provider = model.provider_label().unwrap_or_default();
        let description = match (provider.is_empty(), display == model.id) {
            (false, true) => provider,
            (false, false) => format!("{display} · {provider}"),
            (true, true) => String::new(),
            (true, false) => display.to_owned(),
        };

        Self {
            command: Some(command),
            value: None,
            id: CompletionId::Argument {
                command: spec.name,
                completed: completed.clone(),
            },
            label: model.id.clone(),
            hint: String::new(),
            description,
            completed,
            mention: false,
            skill: None,
        }
    }

    /// A discovered skill offered as its own dynamic command.
    fn skill(name: &str, description: &str, accepts_value: bool) -> Self {
        let label = format!("/skill:{name}");
        let completed = if accepts_value {
            format!("{label} ")
        } else {
            label.clone()
        };

        Self {
            command: None,
            value: None,
            id: CompletionId::Skill {
                name: name.to_owned(),
            },
            label,
            hint: if accepts_value {
                "[value]".to_owned()
            } else {
                String::new()
            },
            description: description.to_owned(),
            completed,
            mention: false,
            skill: Some(SkillCompletion {
                name: name.to_owned(),
                accepts_value,
            }),
        }
    }

    /// A project path offered after `@`; `prefix` is the composer text before
    /// the mention token.
    fn file(path: &str, prefix: &str) -> Self {
        let directory = path.ends_with('/');
        let completed = format!("{prefix}@{path}");

        Self {
            command: None,
            value: None,
            id: CompletionId::Mention {
                completed: completed.clone(),
            },
            label: path.to_owned(),
            hint: String::new(),
            description: if directory { "directory" } else { "file" }.to_owned(),
            completed,
            mention: true,
            skill: None,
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

    /// Stable identity of this row across list refreshes.
    pub(crate) fn id(&self) -> CompletionId {
        self.id.clone()
    }

    /// The skill name this row offers, when it is an installed skill row.
    pub(crate) fn skill_name(&self) -> Option<&str> {
        self.skill.as_ref().map(|skill| skill.name.as_str())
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
    suggestions_with_models(SuggestionQuery {
        input,
        sessions,
        skills,
        files,
        models: &[],
        models_ready: false,
        reasoning,
        now,
    })
}

/// One completion scan's inputs, including the discovered model catalog.
pub(crate) struct SuggestionQuery<'a> {
    pub(crate) input: &'a str,
    pub(crate) sessions: &'a [&'a SessionSummary],
    pub(crate) skills: &'a [SkillView],
    pub(crate) files: &'a [String],
    pub(crate) models: &'a [ModelRow],
    pub(crate) models_ready: bool,
    pub(crate) reasoning: &'a [dx_core::provider::ReasoningEffort],
    pub(crate) now: u64,
}

/// Rows matching the composer contents, with the discovered model catalog
/// available to `/model`.
pub(crate) fn suggestions_with_models(query: SuggestionQuery<'_>) -> Vec<Completion> {
    if query.input.starts_with('/') {
        return slash_suggestions(&query);
    }

    mention_suggestions(query.input, query.files)
}

/// Slash-command and argument rows.
///
/// Completion is only offered while the composer holds a single token: the
/// input starts with `/` and has no further whitespace. A bare command prefix
/// offers commands. Once a command is followed by exactly one space, its fixed
/// argument values are offered instead, filtered by what has been typed so
/// far; `/resume` offers the resumable sessions instead of fixed values.
fn slash_suggestions(query: &SuggestionQuery<'_>) -> Vec<Completion> {
    let (name, argument) = split_slash_input(query.input);
    let Some(argument) = argument else {
        let mut rows = COMMANDS
            .iter()
            .enumerate()
            .filter(|(_, spec)| spec.name.starts_with(name))
            .map(|(index, _)| Completion::command(index))
            .collect::<Vec<_>>();

        rows.extend(skill_command_suggestions(name, query.skills));

        return rows;
    };

    if (name == "/skill" || name == "/skill:") && argument.is_empty() {
        return skill_command_suggestions(name, query.skills);
    }

    if argument.chars().any(char::is_whitespace) || name.starts_with("/skill:") {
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
        return session_rows(index, argument, query.sessions, query.now);
    }

    if spec.name == "/model" {
        return model_rows(index, argument, query.models, query.models_ready);
    }

    // Only the levels the selected model offers, so the popup never suggests
    // a level the provider would reject.
    if spec.name == "/reasoning" {
        return query
            .reasoning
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

/// Discovered models ranked by prefix match over id, display name and provider.
///
/// No rows are offered until the catalog is ready; `/model` keeps its plain
/// argument grammar and extra tokens are rejected before reaching here.
fn model_rows(
    command: usize,
    query: &str,
    models: &[ModelRow],
    models_ready: bool,
) -> Vec<Completion> {
    if !models_ready || models.is_empty() {
        return Vec::new();
    }

    let query = query.to_lowercase();
    models
        .iter()
        .filter(|model| {
            if query.is_empty() {
                return true;
            }

            let display = model.display_name().to_lowercase();
            let provider = model.provider.as_deref().unwrap_or_default().to_lowercase();
            let provider_label = model.provider_label().unwrap_or_default().to_lowercase();

            model.id.to_lowercase().starts_with(&query)
                || display.starts_with(&query)
                || provider.starts_with(&query)
                || provider_label.starts_with(&query)
        })
        .map(|model| Completion::model(command, model))
        .collect()
}

/// Installed skills as dynamic `/skill:<name>` rows.
fn skill_command_suggestions(input: &str, skills: &[SkillView]) -> Vec<Completion> {
    if let Some(query) = input.strip_prefix("/skill:") {
        if query.is_empty() {
            return skills
                .iter()
                .map(|skill| {
                    Completion::skill(&skill.name, &skill.description, skill.accepts_value)
                })
                .collect();
        }

        let mut ranked = skills
            .iter()
            .filter_map(|skill| {
                let full = format!("/skill:{}", skill.name);
                if full.starts_with(input) {
                    Some((i32::MAX, skill))
                } else {
                    fuzzy::best(query, [skill.name.as_str(), skill.description.as_str()])
                        .map(|score| (score, skill))
                }
            })
            .collect::<Vec<_>>();

        ranked.sort_by(|(left_score, left), (right_score, right)| {
            right_score
                .cmp(left_score)
                .then_with(|| left.name.cmp(&right.name))
        });

        return ranked
            .into_iter()
            .map(|(_, skill)| {
                Completion::skill(&skill.name, &skill.description, skill.accepts_value)
            })
            .collect();
    }

    if "/skill:".starts_with(input) {
        return skills
            .iter()
            .filter(|skill| format!("/skill:{}", skill.name).starts_with(input))
            .map(|skill| Completion::skill(&skill.name, &skill.description, skill.accepts_value))
            .collect();
    }

    Vec::new()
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
    use std::path::PathBuf;

    use dx_core::policy::Mode;

    use super::{COMMANDS, CommandDecision, Completion, PROVIDERS, resolve_command};
    use crate::bridge::{SessionSummary, SkillView, SkillsSnapshot};
    use crate::state::{AppState, Header, SwarmView};

    /// The reference time the completions below are rendered against.
    const NOW: u64 = 1_000_000;

    /// Command and fixed-value completion never depends on saved sessions or
    /// skills unless a test supplies them.
    fn suggestions(input: &str) -> Vec<Completion> {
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

    fn state() -> AppState {
        AppState::new(Header {
            model: "vendor/model".to_owned(),
            mode: Mode::Coding,
            session_id: "session-1".to_owned(),
            project_root: PathBuf::from("/work/project"),
            launch_dir: PathBuf::from("/work/project"),
            version: "0.1.0".to_owned(),
            branch: None,
        })
    }

    fn load_skills(state: &mut AppState, skills: Vec<SkillView>) {
        state.apply_skills(SkillsSnapshot {
            loaded: true,
            epoch: state.session_epoch(),
            target: None,
            generation: 1,
            skills,
        });
    }

    fn value_skill(name: &str, description: &str) -> SkillView {
        SkillView {
            name: name.to_owned(),
            description: description.to_owned(),
            source: "user".to_owned(),
            commit: None,
            accepts_value: true,
        }
    }

    fn live_swarm(state: &mut AppState) {
        state.swarm = Some(SwarmView {
            name: "audit".to_owned(),
            phase: dx_core::swarm::SwarmPhase::Live,
            budget_usd: "5.00".to_owned(),
            spent_usd: "0".to_owned(),
            posts: Vec::new(),
            integration_branch: None,
        });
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
        assert_eq!(labels("/login l"), vec!["/login litellm"]);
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

    fn run(command: &str) -> CommandDecision {
        CommandDecision::Run(command.to_owned())
    }

    fn prefill(prefix: &str) -> CommandDecision {
        CommandDecision::Prefill(prefix.to_owned())
    }

    fn expect_invalid(
        decision: CommandDecision,
        range: std::ops::Range<usize>,
        hint: &str,
        label: &str,
    ) {
        match decision {
            CommandDecision::Invalid {
                range: actual,
                hint: actual_hint,
            } => {
                assert_eq!(actual, range, "{label}: range");
                assert!(
                    actual_hint.starts_with("usage:") || actual_hint.starts_with("unknown command"),
                    "{label}: hint is not a visible usage error: {actual_hint}"
                );
                assert!(
                    actual_hint.contains(hint),
                    "{label}: {actual_hint:?} does not contain {hint:?}"
                );
            }
            other => panic!("{label}: expected Invalid, got {other:?}"),
        }
    }

    #[test]
    fn command_registry_arity_matches_handlers() {
        let plain = state();
        let mut with_skills = plain.clone();
        load_skills(
            &mut with_skills,
            vec![
                skill("review", "Review a change."),
                value_skill("explain", "Explain a file."),
            ],
        );
        let mut active_swarm = plain.clone();
        live_swarm(&mut active_swarm);
        let mut limited = plain.clone();
        limited.reasoning.levels = vec![
            dx_core::provider::ReasoningEffort::Default,
            dx_core::provider::ReasoningEffort::Off,
        ];

        // Every registry entry has one bare decision matching its handler.
        for spec in COMMANDS {
            let expected = match spec.name {
                "/logout" | "/attach" | "/btw" => prefill(&format!("{} ", spec.name)),
                "/swarm" => prefill("/swarm "),
                name => run(name),
            };

            assert_eq!(
                resolve_command(&plain, spec.name, None),
                expected,
                "bare {}",
                spec.name
            );
        }
        assert_eq!(
            COMMANDS.iter().filter(|spec| spec.name == "/swarm").count(),
            1
        );
        assert_eq!(
            COMMANDS
                .iter()
                .find(|spec| spec.name == "/resume")
                .expect("resume")
                .usage,
            "/resume [session-id]"
        );
        assert_eq!(
            COMMANDS
                .iter()
                .find(|spec| spec.name == "/resume")
                .expect("resume")
                .hint,
            "[session-id]"
        );
        assert!(
            !COMMANDS.iter().any(|spec| spec.name == "/sessions"),
            "removed /sessions is still registered"
        );
        assert!(super::palette_rows(&plain, "sessions").is_empty());
        assert!(suggestions("/sess").is_empty());
        assert!(suggestions("/process ").is_empty());

        // Argument forms the handlers accept.
        let valid = [
            ("/model", run("/model")),
            ("/model vendor/other", run("/model vendor/other")),
            ("/reasoning", run("/reasoning")),
            ("/reasoning high", run("/reasoning high")),
            ("/login", run("/login")),
            ("/login opencode", run("/login opencode")),
            ("/login opencode_go", run("/login opencode_go")),
            ("/login chatgpt", run("/login chatgpt")),
            ("/login openrouter", run("/login openrouter")),
            ("/login litellm", run("/login litellm")),
            ("/logout chatgpt", run("/logout chatgpt")),
            ("/attach /tmp/image.png", run("/attach /tmp/image.png")),
            (
                "/attach path with spaces.png",
                run("/attach path with spaces.png"),
            ),
            (
                "/btw is the sandbox still on?",
                run("/btw is the sandbox still on?"),
            ),
            ("/resume", run("/resume")),
            ("/resume session-1", run("/resume session-1")),
            ("/process", run("/process")),
            ("/coding", run("/code")),
            ("/swarm audit the parser", run("/swarm audit the parser")),
            (
                "/swarm start audit the parser",
                run("/swarm start audit the parser"),
            ),
            (
                "/swarm --budget 2.50 audit it",
                run("/swarm --budget 2.50 audit it"),
            ),
            ("/swarm budget 2.50", run("/swarm budget 2.50")),
            ("/swarm board", run("/swarm board")),
            ("/swarm finish", run("/swarm finish")),
            ("/swarm status", run("/swarm status")),
            ("/swarm   audit   spaced  ", run("/swarm audit   spaced")),
        ];

        for (input, expected) in valid {
            assert_eq!(resolve_command(&plain, input, None), expected, "{input}");
        }

        // Missing required arguments prefill their canonical prefix.
        for input in ["/btw", "/btw   "] {
            assert_eq!(
                resolve_command(&plain, input, None),
                prefill("/btw "),
                "{input}"
            );
        }
        for (input, prefix) in [
            ("/attach", "/attach "),
            ("/attach   ", "/attach "),
            ("/logout", "/logout "),
        ] {
            assert_eq!(
                resolve_command(&plain, input, None),
                prefill(prefix),
                "{input}"
            );
        }

        // `/swarm` bare opens the board only while one is active.
        for input in ["/swarm", "/swarm   "] {
            assert_eq!(
                resolve_command(&plain, input, None),
                prefill("/swarm "),
                "inactive {input}"
            );
            assert_eq!(
                resolve_command(&active_swarm, input, None),
                run("/swarm"),
                "active {input}"
            );
        }

        // A visible selected command or structured argument wins; a free-form
        // swarm task is never replaced by a suggestion.
        let model = suggestions("/mo").into_iter().next().expect("model row");
        assert_eq!(resolve_command(&plain, "/mo", Some(&model)), run("/model"));
        let log_rows = suggestions("/log");
        assert_eq!(
            resolve_command(&plain, "/log", Some(&log_rows[0])),
            run("/login")
        );
        assert_eq!(
            resolve_command(&plain, "/log", Some(&log_rows[1])),
            prefill("/logout ")
        );
        let login = suggestions("/login ch")
            .into_iter()
            .next()
            .expect("login provider");
        assert_eq!(
            resolve_command(&plain, "/login ch", Some(&login)),
            run("/login chatgpt")
        );
        let logout = suggestions("/logout ch")
            .into_iter()
            .next()
            .expect("logout provider");
        assert_eq!(
            resolve_command(&plain, "/logout ch", Some(&logout)),
            run("/logout chatgpt")
        );
        let reasoning =
            super::suggestions("/reasoning h", &[], &[], &[], &plain.reasoning.levels, NOW)
                .into_iter()
                .next()
                .expect("reasoning level");
        assert_eq!(
            resolve_command(&plain, "/reasoning h", Some(&reasoning)),
            run("/reasoning high")
        );
        let sessions = vec![session("session-alpha", "fix the picker", 30)];
        let resume = super::suggestions(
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
        assert_eq!(
            resolve_command(&plain, "/resume alp", Some(&resume)),
            run("/resume session-alpha")
        );
        let skill_row = super::suggestions(
            "/skill:rev",
            &[],
            &with_skills.discovery.skills,
            &[],
            super::DEFAULT_LEVELS,
            NOW,
        )
        .into_iter()
        .next()
        .expect("skill row");
        assert_eq!(skill_row.label(), "/skill:review");
        assert_eq!(
            resolve_command(&with_skills, "/skill:rev", Some(&skill_row)),
            run("/skill:review")
        );
        let explain_row = super::suggestions(
            "/skill:expl",
            &[],
            &with_skills.discovery.skills,
            &[],
            super::DEFAULT_LEVELS,
            NOW,
        )
        .into_iter()
        .find(|row| row.label() == "/skill:explain")
        .expect("explain row");
        assert_eq!(
            resolve_command(&with_skills, "/skill:expl why it works", Some(&explain_row),),
            run("/skill:explain why it works"),
            "a selected skill row dropped its typed value"
        );
        expect_invalid(
            resolve_command(&with_skills, "/skill:rev value", Some(&skill_row)),
            11..16,
            "takes no value",
            "a selected skill row dropped an invalid value",
        );
        let code = suggestions("/co").into_iter().next().expect("code row");
        assert_eq!(resolve_command(&plain, "/co", Some(&code)), run("/code"));
        let swarm_start = suggestions("/swarm st")
            .into_iter()
            .next()
            .expect("swarm action row");
        assert_eq!(
            resolve_command(&plain, "/swarm st", Some(&swarm_start)),
            run("/swarm st"),
            "a free-form task was replaced by a suggestion"
        );

        // Dismissed or inconsistent suggestions cannot dispatch.
        expect_invalid(
            resolve_command(&plain, "/mo", None),
            0..3,
            "unknown command /mo",
            "/mo without selection",
        );
        expect_invalid(
            resolve_command(&with_skills, "/mo", Some(&log_rows[0])),
            0..3,
            "unknown command /mo",
            "/mo with an unrelated selection",
        );

        let invalid_cases = [
            ("/sessions", 0..9, "unknown command /sessions"),
            ("/bogus", 0..6, "unknown command /bogus"),
            ("/process list", 9..13, "usage: /process"),
            ("/process view p1", 9..13, "usage: /process"),
            ("/process stop p1", 9..13, "usage: /process"),
            ("/plan extra", 6..11, "usage: /plan"),
            ("/coding alias policy", 8..13, "usage: /code"),
            ("/help extra", 6..11, "usage: /help"),
            ("/usage extra", 7..12, "usage: /usage"),
            ("/model a b", 9..10, "usage: /model [route:model-id]"),
            ("/resume id extra", 11..16, "usage: /resume [session-id]"),
            ("/reasoning high extra", 16..21, "usage: /reasoning [level]"),
            ("/reasoning loud", 11..15, "invalid reasoning level"),
            ("/login nope", 7..11, "usage: /login [provider]"),
            ("/logout nope", 8..12, "usage: /logout <provider>"),
            ("/swarm budget", 13..13, "usage: /swarm budget <usd>"),
            (
                "/swarm start",
                12..12,
                "usage: /swarm [--budget <usd>] <task>",
            ),
            (
                "/swarm --budget",
                15..15,
                "usage: /swarm [--budget <usd>] <task>",
            ),
            (
                "/swarm --budget 3",
                17..17,
                "usage: /swarm [--budget <usd>] <task>",
            ),
            ("/swarm board now", 13..16, "/swarm board takes no argument"),
            (
                "/swarm finish later",
                14..19,
                "/swarm finish takes no argument",
            ),
            (
                "/swarm status please",
                14..20,
                "/swarm status takes no argument",
            ),
            ("/swarm budget free", 14..18, "not a dollar amount"),
            ("/swarm budget 2 3", 16..17, "usage: /swarm budget <usd>"),
            (
                "/swarm --budget free audit it",
                16..20,
                "not a dollar amount",
            ),
        ];

        for (input, range, hint) in invalid_cases {
            expect_invalid(resolve_command(&plain, input, None), range, hint, input);
        }

        // A malformed swarm subcommand states its usage once.
        let CommandDecision::Invalid { hint, .. } =
            resolve_command(&plain, "/swarm board now", None)
        else {
            panic!("expected an invalid swarm subcommand");
        };
        assert_eq!(hint.matches("usage:").count(), 1, "{hint}");
        assert!(hint.starts_with("usage: /swarm"), "{hint}");
        assert!(hint.contains("/swarm board takes no argument"), "{hint}");

        // Structured reasoning levels respect the selected model.
        expect_invalid(
            resolve_command(&limited, "/reasoning high", None),
            11..15,
            "does not offer `high`",
            "unsupported reasoning level",
        );

        // Skill names use the dynamic `/skill:<name>` command; the old spaced
        // form and a bare prefix without a choice are rejected.
        assert_eq!(
            resolve_command(&plain, "/skill:missing", None),
            run("/skill:missing"),
            "still-loading discovery must not reject a name"
        );
        expect_invalid(
            resolve_command(&with_skills, "/skill:missing", None),
            0..14,
            "unknown skill missing",
            "unknown skill",
        );
        expect_invalid(
            resolve_command(&with_skills, "/skill:review value", None),
            14..19,
            "takes no value",
            "skill without a value placeholder",
        );
        expect_invalid(
            resolve_command(&with_skills, "/skill review", None),
            0..6,
            "unknown command /skill",
            "old spaced form",
        );
        assert_eq!(
            resolve_command(&with_skills, "/skill:explain why it works", None),
            run("/skill:explain why it works")
        );
        expect_invalid(
            resolve_command(&with_skills, "/skill", None),
            0..6,
            "usage: /skill:<name>",
            "bare prefix without a visible choice",
        );
        expect_invalid(
            resolve_command(&with_skills, "/skill:", None),
            0..7,
            "usage: /skill:<name>",
            "colon prefix without a visible choice",
        );

        // Removed command suggestions and aliases stay out of the table.
        assert!(!COMMANDS.iter().any(|spec| spec.name == "/sessions"));
        assert!(!COMMANDS.iter().any(|spec| spec.name == "/queue"));
        assert!(!COMMANDS.iter().any(|spec| spec.name == "/paste"));
        assert!(
            !COMMANDS
                .iter()
                .any(|spec| spec.name == "/process" && !spec.values.is_empty())
        );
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
        for hidden in ["/coding", "/queue", "/paste", "/sessions"] {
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
        assert_eq!(rows[0].label(), "fix the picker");
        assert_eq!(rows[0].hint(), "");
        assert_eq!(rows[0].description(), "1w");
        assert!(!rows[0].label().contains("session-new"));
        assert!(!rows[0].description().contains("session-new"));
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
            vec!["write the docs"]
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
            vec!["write the docs"]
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
    fn skill_offers_discovered_skills_as_dynamic_commands() {
        let skills = vec![
            skill("review", "Review a change for correctness."),
            skill("release", "Prepare a release."),
        ];
        let rows = super::suggestions("/skill:", &[], &skills, &[], super::DEFAULT_LEVELS, NOW);

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].label(), "/skill:review");
        assert_eq!(rows[0].description(), "Review a change for correctness.");
        assert_eq!(rows[0].completed_input(), "/skill:review");
        assert_eq!(rows[0].skill_name(), Some("review"));
        assert!(rows[0].spec().is_none());

        assert_eq!(
            super::suggestions("/skill:rev", &[], &skills, &[], super::DEFAULT_LEVELS, NOW)
                .into_iter()
                .map(|row| row.label())
                .collect::<Vec<_>>(),
            vec!["/skill:review"]
        );
        assert_eq!(
            super::suggestions(
                "/skill:correctness",
                &[],
                &skills,
                &[],
                super::DEFAULT_LEVELS,
                NOW,
            )
            .into_iter()
            .map(|row| row.label())
            .collect::<Vec<_>>(),
            vec!["/skill:review"]
        );
        assert!(
            super::suggestions("/skill:zzz", &[], &skills, &[], super::DEFAULT_LEVELS, NOW)
                .is_empty()
        );
        assert!(
            super::suggestions("/skill rev", &[], &skills, &[], super::DEFAULT_LEVELS, NOW)
                .is_empty(),
            "the old spaced form must not complete"
        );
    }

    #[test]
    fn skill_is_advertised_as_its_own_command() {
        let mut review = skill("review", "Review a change.");
        let mut explain = skill("explain", "Explain a file.");
        explain.accepts_value = true;
        review.accepts_value = false;
        let skills = vec![explain, review];

        let completion = super::suggestions("/ski", &[], &skills, &[], super::DEFAULT_LEVELS, NOW)
            .into_iter()
            .next()
            .expect("skill row");
        assert_eq!(completion.label(), "/skill:explain");
        assert_eq!(completion.hint(), "[value]");
        assert_eq!(completion.description(), "Explain a file.");
        assert_eq!(completion.completed_input(), "/skill:explain ");

        let review =
            super::suggestions("/skill:rev", &[], &skills, &[], super::DEFAULT_LEVELS, NOW)
                .into_iter()
                .next()
                .expect("review row");
        assert_eq!(review.label(), "/skill:review");
        assert_eq!(review.hint(), "");
        assert_eq!(review.completed_input(), "/skill:review");
    }

    fn suggestions_for_models(
        input: &str,
        models_ready: bool,
        models: &[crate::bridge::ModelRow],
    ) -> Vec<Completion> {
        super::suggestions_with_models(super::SuggestionQuery {
            input,
            sessions: &[],
            skills: &[],
            files: &[],
            models,
            models_ready,
            reasoning: super::DEFAULT_LEVELS,
            now: NOW,
        })
    }

    #[test]
    fn model_suggestions_filter_and_keep_ids_only_for_completion() {
        let models = vec![
            crate::bridge::ModelRow::new("vendor/alpha", Some("litellm".to_owned()))
                .with_name(Some("Alpha Model".to_owned())),
            crate::bridge::ModelRow::new("vendor/beta", Some("openrouter".to_owned())),
            crate::bridge::ModelRow::new("other/gamma", Some("openrouter".to_owned()))
                .with_name(Some("Gamma Pro".to_owned())),
        ];

        let rows = suggestions_for_models("/model ", true, &models);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].label(), "vendor/alpha");
        assert_eq!(rows[0].completed_input(), "/model vendor/alpha");
        assert_eq!(rows[0].hint(), "");
        assert!(
            rows[0].description().contains("Alpha Model")
                && rows[0].description().contains("LiteLLM"),
            "{}",
            rows[0].description()
        );

        let by_id = suggestions_for_models("/model vend", true, &models);
        assert_eq!(
            by_id.iter().map(|row| row.label()).collect::<Vec<_>>(),
            vec!["vendor/alpha", "vendor/beta"]
        );

        let by_name = suggestions_for_models("/model gamma", true, &models);
        assert_eq!(
            by_name.iter().map(|row| row.label()).collect::<Vec<_>>(),
            vec!["other/gamma"]
        );

        let by_provider = suggestions_for_models("/model openrouter", true, &models);
        assert_eq!(
            by_provider
                .iter()
                .map(|row| row.label())
                .collect::<Vec<_>>(),
            vec!["vendor/beta", "other/gamma"]
        );

        for (input, models_ready, models) in [
            ("/model ", false, models.as_slice()),
            ("/model ", true, &[][..]),
            ("/model zzz", true, models.as_slice()),
            ("/model a b", true, models.as_slice()),
        ] {
            assert!(
                suggestions_for_models(input, models_ready, models).is_empty(),
                "{input} ready={models_ready}"
            );
        }

        let selected = rows.first().expect("model row").clone();
        let plain = state();
        assert_eq!(
            resolve_command(&plain, "/model ", Some(&selected)),
            run("/model vendor/alpha")
        );
        assert_eq!(
            resolve_command(&plain, "/model", Some(&selected)),
            run("/model")
        );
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
    fn usage_is_advertised_by_completion_and_palette() {
        assert_eq!(names("/us"), vec!["/usage"]);

        let row = suggestions("/usage")
            .into_iter()
            .find(|completion| completion.spec().is_some_and(|spec| spec.name == "/usage"))
            .expect("usage completion");

        assert_eq!(row.hint(), "");
        assert!(row.description().contains("usage"), "{}", row.description());

        let plain = state();
        let palette = super::palette_rows(&plain, "usage")
            .iter()
            .map(super::PaletteRow::name)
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
    fn compact_is_advertised_by_completion_and_palette() {
        let spec = COMMANDS
            .iter()
            .find(|spec| spec.name == "/compact")
            .expect("compact command");

        assert_eq!(spec.usage, "/compact");
        assert_eq!(spec.hint, "");
        assert!(spec.description.contains("compact"), "{}", spec.description);
        assert_eq!(spec.group(), "Session / model");

        let row = suggestions("/compact")
            .into_iter()
            .find(|completion| {
                completion
                    .spec()
                    .is_some_and(|spec| spec.name == "/compact")
            })
            .expect("compact completion");

        assert_eq!(row.label(), "/compact");
        assert_eq!(row.hint(), "");
        assert!(
            row.description().contains("compact"),
            "{}",
            row.description()
        );
        let plain = state();

        assert!(
            super::palette_rows(&plain, "compact")
                .iter()
                .any(|row| row.name() == "/compact")
        );
        assert!(suggestions("/com").iter().any(|completion| {
            completion
                .spec()
                .is_some_and(|spec| spec.name == "/compact")
        }));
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
        let plain = state();
        assert!(
            super::palette_rows(&plain, "fork")
                .iter()
                .any(|row| row.name() == "/fork")
        );
    }
}
