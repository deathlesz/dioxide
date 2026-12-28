use dx_core::{Mode, event::SkillInvocation, metrics::UsageScope};
use teloxide_core::types::BotCommand;

use dx_session::{
    ModelPin,
    interactive::{reasoning_choice, split_slash_input},
    runtime::{
        McpSnapshot, SessionError, SessionHandle, SkillDelivery, Versioned,
        subscriptions::{CatalogSnapshot, ReasoningSnapshot},
    },
    swarm::{SwarmCommand, parse_swarm},
};

const COMMANDS: &[(&str, &str)] = &[
    ("start", "Show controls"),
    ("help", "Show controls"),
    ("status", "Show mode, model and activity"),
    ("cancel", "Interrupt work and pause members"),
    ("new", "Start a fresh session when idle"),
    ("plan", "Switch to plan mode"),
    ("code", "Switch to coding mode"),
    ("model", "List or choose a model"),
    ("reasoning", "List or choose reasoning effort"),
    ("compact", "Compact the conversation"),
    ("usage", "Show session usage"),
    ("btw", "Ask a side question"),
    ("fork", "Fork the conversation"),
    ("handoff", "Continue from a summary"),
    ("process", "List managed processes"),
    ("agents", "List agents"),
    ("tasks", "List tasks"),
    ("mcp", "Show MCP servers"),
    ("swarm", "Start, inspect or control a swarm"),
];

pub fn bot_commands() -> Vec<BotCommand> {
    COMMANDS
        .iter()
        .map(|(command, description)| BotCommand::new(*command, *description))
        .collect()
}

pub const HELP:&str="Send text or one image with an optional caption. Text steers active work. Reply directly to questions or tap a choice.

/status · /cancel · /new · /plan · /code
/model [route:model-id] · /reasoning [level]
/compact · /usage · /btw <question> · /fork · /handoff
/skill:<name> [value]
/process · /agents · /tasks · /mcp
/swarm [--budget <usd>] <task>
/swarm board | status | budget <usd> | finish
/help · /start

/code enables unsandboxed commands on the shared machine.";

fn rows(lines: impl Iterator<Item = String>) -> String {
    let result = lines.collect::<Vec<_>>().join("\n");
    if result.is_empty() {
        "No entries.".into()
    } else {
        result
    }
}

pub fn error(error: SessionError) -> String {
    match error {
        SessionError::InvalidInput(message)
        | SessionError::Busy(message)
        | SessionError::Locked(message) => message,
        _ => "Session operation failed. Check local configuration and session state.".into(),
    }
}

// A subscription requests a forced publication. Its initial value may be
// stale even if it is nonempty, so wait for that refresh before reading.
pub async fn fresh<T: Clone>(
    mut watch: tokio::sync::watch::Receiver<Versioned<T>>,
) -> Result<Versioned<T>, String> {
    watch.changed().await.map_err(|_| "Session closed.")?;
    Ok(watch.borrow_and_update().clone())
}

pub async fn dispatch(
    h: &SessionHandle,
    text: &str,
    id: u64,
    activity: &str,
) -> Result<String, String> {
    let (cmd, arg) = split_slash_input(text.trim());
    let arg = arg.unwrap_or_default();
    if !cmd.starts_with("/skill:")
        && !COMMANDS
            .iter()
            .any(|(name, _)| cmd.strip_prefix('/') == Some(name))
    {
        return Err("Unknown command. See /help.".into());
    }
    let context = fresh(h.watch_context()).await?;
    let ctx = &context.value;
    if !arg.is_empty()
        && !matches!(cmd, "/btw" | "/model" | "/reasoning" | "/swarm")
        && !cmd.starts_with("/skill:")
    {
        return Err("Unexpected argument. See /help.".into());
    }
    let result = match cmd {
        "/help" | "/start" => return Ok(HELP.into()),
        "/status" => return Ok(format!("{} · {} · {activity}", ctx.mode.label(), ctx.model)),
        "/fork" | "/handoff" if activity != "idle" => {
            return Err("Wait for the current turn to finish.".into());
        }
        "/new" if activity == "idle" => h.new_session_if_idle().await,
        "/new" => return Err("Use /cancel or wait until idle before /new.".into()),
        "/code" => h.set_mode(Mode::Coding).await,
        "/plan" => h.set_mode(Mode::Plan).await,
        "/compact" => h.compact().await,
        "/handoff" => h.handoff().await,
        "/fork" => h.fork().await,
        "/model" if arg.is_empty() => {
            let list = match &h.catalog_snapshot().await.map_err(error)? {
                CatalogSnapshot::Loaded { models } => {
                    rows(models.iter().map(|m| match &m.provider {
                        Some(route) => format!("{route}:{}", m.id),
                        None => m.id.clone(),
                    }))
                }
                _ => "Catalog unavailable.".into(),
            };
            return Ok(format!("Current: {}\n{list}", ctx.model));
        }
        "/model" if arg.contains(char::is_whitespace) => {
            return Err("Usage: /model [route:model-id]".into());
        }
        "/model" => h.set_model(ModelPin::parse(arg)?).await,
        "/reasoning" if arg.is_empty() => {
            let levels = match &fresh(h.watch_reasoning()).await?.value {
                ReasoningSnapshot::Loaded { levels } => levels
                    .iter()
                    .map(|level| level.label())
                    .collect::<Vec<_>>()
                    .join(", "),
                _ => "pending".into(),
            };
            return Ok(format!(
                "Current: {}\nLevels: {levels}",
                ctx.reasoning_effort.label()
            ));
        }
        "/reasoning" => {
            let ReasoningSnapshot::Loaded { levels } = fresh(h.watch_reasoning()).await?.value
            else {
                return Err("Model capabilities are pending.".into());
            };
            h.set_reasoning_effort(
                reasoning_choice(arg, &levels)
                    .ok_or("Unsupported effort. Use /reasoning to list levels.")?,
            )
            .await
        }
        "/btw" if arg.is_empty() => return Err("Usage: /btw <question>".into()),
        "/btw" => h.btw(id, arg.into()).await,
        "/usage" => {
            let session_id = ctx.session_id.clone().ok_or("No session usage yet.")?;
            let totals = h
                .usage_snapshot(UsageScope::Session { session_id })
                .await
                .map_err(error)?
                .result
                .map_err(|_| "Session usage unavailable.")?
                .totals;
            let number = |n: Option<u64>| n.map_or_else(|| "unknown".into(), |v| v.to_string());
            return Ok(format!(
                "{} requests · {} input tokens · {} output tokens",
                totals.logical_requests,
                number(totals.input_tokens.value()),
                number(totals.output_tokens.value())
            ));
        }
        "/process" => {
            return Ok(rows(
                h.processes_snapshot()
                    .await
                    .map_err(error)?
                    .processes
                    .iter()
                    .map(|p| format!("{} · {}", p.id, p.state.as_str())),
            ));
        }
        "/agents" => {
            return Ok(rows(
                fresh(h.watch_agents())
                    .await?
                    .value
                    .agents
                    .iter()
                    .map(|a| format!("{} · {} · {:?}", a.id, a.role, a.status)),
            ));
        }
        "/tasks" => {
            return Ok(rows(fresh(h.watch_tasks()).await?.value.tasks.iter().map(
                |t| format!("{} · {} · {}", t.id, t.title, t.state.as_str()),
            )));
        }
        "/mcp" => {
            return Ok(match &h.mcp_snapshot().await.map_err(error)? {
                McpSnapshot::Pending => "Discovering servers…".into(),
                McpSnapshot::Ready { servers } => rows(
                    servers
                        .iter()
                        .map(|s| format!("{} · {:?} · {} tools", s.name, s.state, s.tools.len())),
                ),
            });
        }
        "/swarm" => match parse_swarm(arg)? {
            SwarmCommand::Board | SwarmCommand::Status => {
                let view = h.swarm_view().await.map_err(error)?.ok_or("No swarm.")?;
                let mut summary = format!(
                    "{} · {:?} · ${} / ${}",
                    view.name, view.phase, view.spent_usd, view.budget_usd
                );
                if arg == "board" {
                    for post in &view.posts {
                        summary.push_str(&format!("\n{} · {}: {}", post.id, post.from, post.text));
                    }
                }
                return Ok(summary);
            }
            _ if activity != "idle" => return Err("Wait for the current turn to finish.".into()),
            command => h.swarm(command).await,
        },
        _ if cmd.starts_with("/skill:") && cmd.len() > 7 => {
            h.activate_skill(
                context.epoch,
                None,
                SkillInvocation::new(&cmd[7..], Some(arg.into())),
                SkillDelivery::Enter,
            )
            .await
        }
        _ => return Err("Unknown command. See /help.".into()),
    };
    result.map_err(error)?;
    Ok(format!("{cmd} requested."))
}
