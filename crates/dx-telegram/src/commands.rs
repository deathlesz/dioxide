use dx_core::{Mode, event::SkillInvocation, metrics::UsageScope, provider::ReasoningEffort};
use dx_session::{
    ModelPin,
    interactive::{reasoning_choice, split_slash_input},
    runtime::{
        McpSnapshot, SessionError, SessionHandle, SkillDelivery, Versioned,
        requests::CatalogModel,
        subscriptions::{CatalogSnapshot, ReasoningSnapshot},
    },
    swarm::{SwarmCommand, parse_swarm},
};
use teloxide_core::types::BotCommand;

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

pub const HELP: &str = "🧭 **dx Telegram**

Send text or one image with an optional caption. Text steers active work while a turn is running. Reply to questions directly or tap a choice.

**Session**
• /status — mode, model, reasoning and activity
• /cancel — interrupt work and pause members
• /new — start a fresh conversation when idle
• /plan · /code — switch modes
• /model [route:model-id] — list or choose a model
• /reasoning [level] — list or choose reasoning effort
• /compact [instructions] — summarize the conversation
• /usage — current session usage
• /btw <question> — ask a side question
• /fork · /handoff — branch or continue from a summary
• /skill:<name> [value] — invoke a skill

**Inspect**
• /process · /agents · /tasks · /mcp

**Swarm**
• /swarm [--budget <usd>] <task>
• /swarm board | status | budget <usd> | finish

⚠️ `/code` enables unsandboxed commands on the shared machine.";

fn titled(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

pub(crate) fn reasoning_label(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::Default => "Default",
        ReasoningEffort::Off => "Off",
        ReasoningEffort::Minimal => "Minimal",
        ReasoningEffort::Low => "Low",
        ReasoningEffort::Medium => "Medium",
        ReasoningEffort::High => "High",
        ReasoningEffort::XHigh => "XHigh",
        ReasoningEffort::Max => "Max",
    }
}

fn bullet_list(lines: impl Iterator<Item = String>) -> String {
    let mut result = String::new();
    for line in lines {
        if !result.is_empty() {
            result.push('\n');
        }
        result.push_str("• ");
        result.push_str(&line);
    }
    if result.is_empty() {
        "None.".into()
    } else {
        result
    }
}

fn model_pin(model: &CatalogModel) -> String {
    match &model.provider {
        Some(route) => format!("{route}:{}", model.id),
        None => model.id.clone(),
    }
}

fn model_option(model: &CatalogModel) -> String {
    let pin = model_pin(model);
    let display = model.display_name();
    if display != model.id {
        format!("**{display}** (`{pin}`)")
    } else {
        format!("`{pin}`")
    }
}

fn find_model<'a>(
    models: &'a [CatalogModel],
    model: &str,
    route: Option<&str>,
) -> Option<&'a CatalogModel> {
    models
        .iter()
        .find(|row| {
            row.id == model && route.is_none_or(|route| row.provider.as_deref() == Some(route))
        })
        .or_else(|| models.iter().find(|row| row.id == model))
}

async fn model_display(h: &SessionHandle, model: &str, route: Option<&str>) -> String {
    match h.catalog_snapshot().await {
        Ok(CatalogSnapshot::Loaded { models }) => find_model(&models, model, route)
            .map(|row| row.display_name().to_owned())
            .unwrap_or_else(|| model.to_owned()),
        _ => model.to_owned(),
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

pub async fn reasoning_menu(h: &SessionHandle) -> Result<(String, Vec<(String, String)>), String> {
    let context = fresh(h.watch_context()).await?;
    let ReasoningSnapshot::Loaded { levels } = fresh(h.watch_reasoning()).await?.value else {
        return Err("Model capabilities are pending.".into());
    };
    let current = context.value.reasoning_effort;
    let available = levels
        .iter()
        .map(|level| level.label())
        .collect::<Vec<_>>()
        .join(", ");
    let text = format!(
        "🧠 **Reasoning**\n\n**Current:** {}\n**Available:** {available}\n\nTap a level or send `/reasoning <level>`.",
        reasoning_label(current)
    );
    let options = levels
        .iter()
        .map(|level| {
            let label = level.label();
            let check = if *level == current { "✓ " } else { "" };
            (
                format!("r:{}:{label}", context.epoch),
                format!("{check}{}", reasoning_label(*level)),
            )
        })
        .collect();
    Ok((text, options))
}

pub fn reasoning_callback(data: &str) -> Option<(u64, &str)> {
    let mut parts = data.splitn(3, ':');
    if parts.next()? != "r" {
        return None;
    }
    let epoch = parts.next()?.parse().ok()?;
    let level = parts.next()?;
    Some((epoch, level))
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
        && !matches!(
            cmd,
            "/btw" | "/compact" | "/model" | "/reasoning" | "/swarm"
        )
        && !cmd.starts_with("/skill:")
    {
        return Err("Unexpected argument. See /help.".into());
    }
    let result = match cmd {
        "/help" | "/start" => return Ok(HELP.into()),
        "/status" => {
            let model = model_display(h, &ctx.model, ctx.route.as_deref()).await;
            return Ok(format!(
                "📊 **Status**\n\n**Mode:** {}\n**Model:** {model}\n**Reasoning:** {}\n**Activity:** {}",
                titled(ctx.mode.label()),
                reasoning_label(ctx.reasoning_effort),
                titled(activity)
            ));
        }
        "/fork" | "/handoff" if activity != "idle" => {
            return Err("Wait for the current turn to finish.".into());
        }
        "/new" if activity == "idle" => h.new_session_if_idle().await,
        "/new" => return Err("Use /cancel or wait until idle before /new.".into()),
        "/code" => h.set_mode(Mode::Coding).await,
        "/plan" => h.set_mode(Mode::Plan).await,
        "/compact" => h.compact_focused(arg.trim()).await,
        "/handoff" => h.handoff().await,
        "/fork" => h.fork().await,
        "/model" if arg.is_empty() => {
            let current = model_display(h, &ctx.model, ctx.route.as_deref()).await;
            let list = match &h.catalog_snapshot().await.map_err(error)? {
                CatalogSnapshot::Loaded { models } => bullet_list(models.iter().map(model_option)),
                _ => "Catalog unavailable.".into(),
            };
            return Ok(format!(
                "🤖 **Models**\n\n**Current:** {current}\n\n**Available:**\n{list}"
            ));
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
                "🧠 **Reasoning**\n\n**Current:** {}\n**Available:** {levels}",
                reasoning_label(ctx.reasoning_effort)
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

            return Ok(format!(
                "📈 **Session usage**\n\n**Requests:** {}\n**Input tokens:** {}\n**Output tokens:** {}",
                dx_core::usage::compact_amount(totals.logical_requests.into()),
                dx_core::usage::total_count(&totals.input_tokens),
                dx_core::usage::total_count(&totals.output_tokens)
            ));
        }
        "/process" => {
            let processes = h.processes_snapshot().await.map_err(error)?.processes;
            let mut body = String::new();
            for process in &processes {
                if !body.is_empty() {
                    body.push_str("\n\n");
                }
                body.push_str(&format!(
                    "**{}**\n**Status:** {}",
                    process.id,
                    titled(process.state.as_str())
                ));
                if let Some(exit) = process.exit_code {
                    body.push_str(&format!("\n**Exit code:** {exit}"));
                }
                if let Some(signal) = process.signal {
                    body.push_str(&format!("\n**Signal:** {signal}"));
                }
            }
            let body = if body.is_empty() {
                "No managed processes.".into()
            } else {
                body
            };
            return Ok(format!("⚙️ **Processes**\n\n{body}"));
        }
        "/agents" => {
            let agents = fresh(h.watch_agents()).await?.value.agents;
            let mut body = String::new();
            for agent in &agents {
                if !body.is_empty() {
                    body.push_str("\n\n");
                }
                let heading = match &agent.name {
                    Some(name) => format!("**{name}** (`{}`)", agent.id),
                    None => format!("**{}**", agent.id),
                };
                body.push_str(&format!(
                    "{heading}\n**Role:** {}\n**Status:** {}{}\n**Model:** {}",
                    agent.role,
                    titled(agent.status.as_str()),
                    if agent.queued { " (queued)" } else { "" },
                    agent.model
                ));
            }
            let body = if body.is_empty() {
                "No child agents.".into()
            } else {
                body
            };
            return Ok(format!("🧑‍💻 **Agents**\n\n{body}"));
        }
        "/tasks" => {
            let tasks = fresh(h.watch_tasks()).await?.value.tasks;
            let mut body = String::new();
            for task in &tasks {
                if !body.is_empty() {
                    body.push_str("\n\n");
                }
                body.push_str(&format!(
                    "**{}** — {}\n**Status:** {}{}",
                    task.id,
                    task.title,
                    titled(task.state.as_str()),
                    if task.blocked { " (blocked)" } else { "" }
                ));
                if !task.deps.is_empty() {
                    let deps = task
                        .deps
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    body.push_str(&format!("\n**Depends on:** {deps}"));
                }
            }
            let body = if body.is_empty() {
                "No tasks.".into()
            } else {
                body
            };
            return Ok(format!("🗂️ **Tasks**\n\n{body}"));
        }
        "/mcp" => {
            let body = match &h.mcp_snapshot().await.map_err(error)? {
                McpSnapshot::Pending => "Discovering servers…".into(),
                McpSnapshot::Ready { servers } if servers.is_empty() => {
                    "No MCP servers configured.".into()
                }
                McpSnapshot::Ready { servers } => {
                    let mut body = String::new();
                    for server in servers {
                        if !body.is_empty() {
                            body.push_str("\n\n");
                        }
                        body.push_str(&format!(
                            "**Name:** {}\n**Status:** {}",
                            server.name,
                            titled(&server.state.to_string())
                        ));
                        body.push_str(&format!("\n**Tools:** {}", server.tools.len()));
                        if !server.tools.is_empty() {
                            body.push_str(" — ");
                            body.push_str(
                                &server
                                    .tools
                                    .iter()
                                    .map(|tool| format!("`{tool}`"))
                                    .collect::<Vec<_>>()
                                    .join(", "),
                            );
                        }
                        if !server.detail.is_empty() {
                            body.push_str(&format!("\n**Detail:** {}", server.detail));
                        }
                    }
                    body
                }
            };
            return Ok(format!("🔌 **MCP servers**\n\n{body}"));
        }
        "/swarm" => match parse_swarm(arg)? {
            SwarmCommand::Board | SwarmCommand::Status => {
                let view = h.swarm_view().await.map_err(error)?.ok_or("No swarm.")?;
                let mut summary = format!(
                    "🐝 **Swarm**\n\n**Name:** {}\n**Phase:** {}\n**Spent:** ${}\n**Budget:** ${}",
                    view.name,
                    titled(view.phase.as_str()),
                    view.spent_usd,
                    view.budget_usd
                );
                if let Some(branch) = &view.integration_branch {
                    summary.push_str(&format!("\n**Integration branch:** `{branch}`"));
                }
                if arg == "board" {
                    summary.push_str("\n\n**Posts:**");
                    if view.posts.is_empty() {
                        summary.push_str("\nNo posts yet.");
                    }
                    for post in &view.posts {
                        summary.push_str(&format!(
                            "\n• **#{}** {}: {}{}",
                            post.id,
                            post.from,
                            post.text,
                            if post.done { " ✓" } else { "" }
                        ));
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
    if let Some(skill) = cmd.strip_prefix("/skill:") {
        Ok(format!("✅ Skill `{skill}` requested."))
    } else {
        Ok(format!("✅ **{cmd}** requested."))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_labels_prefer_catalog_display_names() {
        let rows = [
            CatalogModel::new("vendor/model-a", Some("litellm".into()))
                .with_name(Some("Vendor A".into())),
            CatalogModel::new("vendor/model-b", Some("litellm".into())),
        ];
        assert_eq!(
            model_option(&rows[0]),
            "**Vendor A** (`litellm:vendor/model-a`)"
        );
        assert_eq!(model_option(&rows[1]), "`litellm:vendor/model-b`");
        assert_eq!(
            find_model(&rows, "vendor/model-a", Some("litellm"))
                .unwrap()
                .display_name(),
            "Vendor A"
        );
        assert!(find_model(&rows, "missing", None).is_none());
    }

    #[test]
    fn reasoning_callbacks_carry_epoch_and_level() {
        assert_eq!(reasoning_callback("r:4:high"), Some((4, "high")));
        assert_eq!(reasoning_callback("4:high"), None);
        assert_eq!(reasoning_callback("r:x:high"), None);
    }
}
