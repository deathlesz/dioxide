//! Protocol-neutral session updates and their v1/v2 schema mappings.

use std::path::{Path, PathBuf};

use agent_client_protocol::v1::schema as v1;
use agent_client_protocol::v2::schema as v2;
use dx_core::agent::TurnFinishReason;
use dx_core::error::ProviderFailure;
use dx_core::tool::{ToolDisplayFacts, ToolStatus};

use crate::config_options::{ConfigOption, to_v1_options, to_v2_options};
use crate::protocol::ConnectionHandle;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OutContent {
    Text(String),
    Image { data: String, media_type: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutToolKind {
    Read,
    Edit,
    Search,
    Execute,
    Think,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutToolStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutStopReason {
    EndTurn,
    MaxTokens,
    MaxTurnRequests,
    Cancelled,
    Error,
}

impl OutStopReason {
    pub(crate) fn from_turn_finish(reason: TurnFinishReason) -> Self {
        match reason {
            TurnFinishReason::Length => Self::MaxTokens,
            TurnFinishReason::MaxSteps => Self::MaxTurnRequests,
            TurnFinishReason::Cancelled => Self::Cancelled,
            TurnFinishReason::Error => Self::Error,
            TurnFinishReason::Stop
            | TurnFinishReason::InputRequired
            | TurnFinishReason::PlanPresented
            | TurnFinishReason::ModeChanged
            | TurnFinishReason::Stopped => Self::EndTurn,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolCallData {
    pub id: String,
    pub title: String,
    pub name: String,
    pub kind: OutToolKind,
    pub status: OutToolStatus,
    pub content: Vec<OutContent>,
    pub locations: Vec<PathBuf>,
    pub raw_input: Option<serde_json::Value>,
    pub raw_output: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ToolCallPatch {
    pub id: String,
    pub title: Option<String>,
    pub name: Option<String>,
    pub kind: Option<OutToolKind>,
    pub status: Option<OutToolStatus>,
    pub content: Option<Vec<OutContent>>,
    pub locations: Option<Vec<PathBuf>>,
    pub raw_input: Option<serde_json::Value>,
    pub raw_output: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OutUpdate {
    UserMessage {
        message_id: String,
        content: Vec<OutContent>,
    },
    UserMessageChunk {
        message_id: String,
        content: OutContent,
    },
    AgentMessageChunk {
        message_id: String,
        content: OutContent,
    },
    AgentThoughtChunk {
        message_id: String,
        content: OutContent,
    },
    ToolCallStart(ToolCallData),
    ToolCallUpdate(ToolCallPatch),
    ToolProgress {
        id: String,
        text: String,
        reset: bool,
    },
    Plan {
        markdown: String,
    },
    CurrentMode {
        mode_id: String,
    },
    ConfigOptions {
        options: Vec<ConfigOption>,
    },
    StateRunning,
    StateIdle {
        stop_reason: Option<OutStopReason>,
        error: Option<String>,
    },
    ReplayComplete,
}

impl OutUpdate {
    pub(crate) fn tool_progress(id: String, chunk: String, truncated: bool, reset: bool) -> Self {
        let text = if truncated {
            format!("{chunk}\n(truncated)")
        } else {
            chunk
        };

        Self::ToolProgress { id, text, reset }
    }
}

pub(crate) fn send_update(
    connection: &ConnectionHandle,
    session_id: &str,
    update: OutUpdate,
) -> Result<(), agent_client_protocol::Error> {
    match connection {
        ConnectionHandle::V1(cx) => {
            for update in to_v1_updates(update) {
                cx.send_notification(v1::SessionNotification::new(session_id.to_owned(), update))?;
            }
            Ok(())
        }
        ConnectionHandle::V2(cx) => {
            for update in to_v2_updates(update) {
                cx.send_notification(v2::UpdateSessionNotification::new(
                    session_id.to_owned(),
                    update,
                ))?;
            }
            Ok(())
        }
    }
}

pub(crate) fn tool_kind(tool: &str) -> OutToolKind {
    match tool {
        "read_file" => OutToolKind::Read,
        "edit_file" | "write_file" => OutToolKind::Edit,
        "bash" => OutToolKind::Execute,
        "recall" | "tool_search" => OutToolKind::Search,
        "ask_user_question" => OutToolKind::Think,
        _ => OutToolKind::Other,
    }
}

pub(crate) fn tool_friendly_name(tool: &str) -> String {
    if let Some(meta) = dx_session::config::builtin_metadata(tool) {
        return meta.label.to_owned();
    }

    match dx_core::mcp_name::split_model_name(tool) {
        Some((server, tool)) => format!("{} · {}", title_case(server), tool),
        None => tool.to_owned(),
    }
}

fn title_case(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut start = true;

    for character in name.chars() {
        if character == '-' || character == '_' {
            out.push(character);
            start = true;
            continue;
        }

        if start {
            out.extend(character.to_uppercase());
            start = false;
        } else {
            out.push(character);
        }
    }

    out
}

pub(crate) fn mapping_status(status: ToolStatus) -> OutToolStatus {
    match status {
        ToolStatus::Ok => OutToolStatus::Completed,
        ToolStatus::Error
        | ToolStatus::Denied
        | ToolStatus::Indeterminate
        | ToolStatus::NotExecuted
        | ToolStatus::InputRequired => OutToolStatus::Failed,
    }
}

pub(crate) fn status_note(status: ToolStatus) -> Option<&'static str> {
    match status {
        ToolStatus::Ok => None,
        ToolStatus::Error => Some("Tool call failed."),
        ToolStatus::Denied => Some("Tool call was denied by policy."),
        ToolStatus::Indeterminate => Some("Tool call outcome is indeterminate; it may have run."),
        ToolStatus::NotExecuted => Some("Tool call was not executed."),
        ToolStatus::InputRequired => Some("Tool call requires user input that was unavailable."),
    }
}

pub(crate) fn resolve_location(base: &Path, raw: &str) -> Option<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() || raw.starts_with('~') {
        return None;
    }

    let path = Path::new(raw);
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else {
        Some(base.join(path))
    }
}

pub(crate) fn tool_locations(
    base: &Path,
    tool: &str,
    arguments: Option<&serde_json::Value>,
    facts: Option<&ToolDisplayFacts>,
) -> Vec<PathBuf> {
    let mut locations = Vec::new();
    let mut seen = std::collections::BTreeSet::new();

    if matches!(tool, "read_file" | "edit_file" | "write_file")
        && let Some(path) = arguments
            .and_then(|arguments| arguments.get("path"))
            .and_then(|path| path.as_str())
            .and_then(|path| resolve_location(base, path))
        && seen.insert(path.clone())
    {
        locations.push(path);
    }

    if let Some(facts) = facts {
        for file in &facts.files {
            if let Some(path) = resolve_location(base, &file.path)
                && seen.insert(path.clone())
            {
                locations.push(path);
            }
        }
    }

    locations
}

pub(crate) fn provider_failure_message(route: &str, category: ProviderFailure) -> String {
    let (headline, explanation, next) = match category {
        ProviderFailure::QuotaExhausted => (
            "Quota exhausted",
            "The provider reported a usage or capacity limit.",
            "Check the route's usage limits.",
        ),
        ProviderFailure::CreditsExhausted => (
            "Credits exhausted",
            "The provider reported that the account is out of credits.",
            "Check the route's credit balance.",
        ),
        ProviderFailure::PolicyBlocked => (
            "Policy blocked",
            "The provider blocked this request under its policy or eligibility rules.",
            "Review the route's policy or account settings.",
        ),
        ProviderFailure::ContextOverflow => (
            "Context overflow",
            "The provider rejected the request because it exceeds the model context window.",
            "Compact or start a new session, or choose a model with a larger window.",
        ),
    };

    format!(
        "{headline} · {}\n{explanation} {next}",
        dx_core::route::display_name(route)
    )
}

fn content_v1(content: OutContent) -> v1::ContentBlock {
    match content {
        OutContent::Text(text) => v1::ContentBlock::Text(v1::TextContent::new(text)),
        OutContent::Image { data, media_type } => {
            v1::ContentBlock::Image(v1::ImageContent::new(data, media_type))
        }
    }
}

fn content_v2(content: OutContent) -> v2::ContentBlock {
    match content {
        OutContent::Text(text) => v2::ContentBlock::Text(v2::TextContent::new(text)),
        OutContent::Image { data, media_type } => {
            v2::ContentBlock::Image(v2::ImageContent::new(data, media_type))
        }
    }
}

fn tool_content_v1(content: OutContent) -> v1::ToolCallContent {
    v1::ToolCallContent::Content(v1::Content::new(content_v1(content)))
}

fn tool_content_v2(content: OutContent) -> v2::ToolCallContent {
    v2::ToolCallContent::Content(Box::new(v2::Content::new(content_v2(content))))
}

fn kind_v1(kind: OutToolKind) -> v1::ToolKind {
    match kind {
        OutToolKind::Read => v1::ToolKind::Read,
        OutToolKind::Edit => v1::ToolKind::Edit,
        OutToolKind::Search => v1::ToolKind::Search,
        OutToolKind::Execute => v1::ToolKind::Execute,
        OutToolKind::Think => v1::ToolKind::Think,
        OutToolKind::Other => v1::ToolKind::Other,
    }
}

fn kind_v2(kind: OutToolKind) -> v2::ToolKind {
    match kind {
        OutToolKind::Read => v2::ToolKind::Read,
        OutToolKind::Edit => v2::ToolKind::Edit,
        OutToolKind::Search => v2::ToolKind::Search,
        OutToolKind::Execute => v2::ToolKind::Execute,
        OutToolKind::Think => v2::ToolKind::Think,
        OutToolKind::Other => v2::ToolKind::Other,
    }
}

fn status_v1(status: OutToolStatus) -> v1::ToolCallStatus {
    match status {
        OutToolStatus::Pending => v1::ToolCallStatus::Pending,
        OutToolStatus::InProgress => v1::ToolCallStatus::InProgress,
        OutToolStatus::Completed => v1::ToolCallStatus::Completed,
        OutToolStatus::Failed => v1::ToolCallStatus::Failed,
    }
}

fn status_v2(status: OutToolStatus) -> v2::ToolCallStatus {
    match status {
        OutToolStatus::Pending => v2::ToolCallStatus::Pending,
        OutToolStatus::InProgress => v2::ToolCallStatus::InProgress,
        OutToolStatus::Completed => v2::ToolCallStatus::Completed,
        OutToolStatus::Failed => v2::ToolCallStatus::Failed,
    }
}

pub(crate) fn stop_reason_v1(reason: OutStopReason) -> v1::StopReason {
    match reason {
        OutStopReason::MaxTokens => v1::StopReason::MaxTokens,
        OutStopReason::MaxTurnRequests => v1::StopReason::MaxTurnRequests,
        OutStopReason::Cancelled => v1::StopReason::Cancelled,
        OutStopReason::EndTurn | OutStopReason::Error => v1::StopReason::EndTurn,
    }
}

fn stop_reason_v2(reason: OutStopReason, error: Option<String>) -> v2::StopReason {
    match reason {
        OutStopReason::EndTurn => v2::StopReason::EndTurn,
        OutStopReason::MaxTokens => v2::StopReason::MaxTokens,
        OutStopReason::MaxTurnRequests => v2::StopReason::MaxTurnRequests,
        OutStopReason::Cancelled => v2::StopReason::Cancelled,
        OutStopReason::Error => {
            v2::StopReason::Error(v2::ErrorStopReason::new().error(v2::Error::new(
                -32603,
                error.unwrap_or_else(|| "the turn failed".to_owned()),
            )))
        }
    }
}

fn plan_entries_v1(markdown: &str) -> Vec<v1::PlanEntry> {
    let entries = markdown
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            v1::PlanEntry::new(
                line.to_owned(),
                v1::PlanEntryPriority::Medium,
                v1::PlanEntryStatus::Pending,
            )
        })
        .collect::<Vec<_>>();

    if entries.is_empty() {
        vec![v1::PlanEntry::new(
            markdown.to_owned(),
            v1::PlanEntryPriority::Medium,
            v1::PlanEntryStatus::Pending,
        )]
    } else {
        entries
    }
}

pub(crate) fn to_v1_updates(update: OutUpdate) -> Vec<v1::SessionUpdate> {
    let mut updates = Vec::new();

    match update {
        OutUpdate::UserMessage {
            message_id,
            content,
        } => {
            for content in content {
                updates.push(v1::SessionUpdate::UserMessageChunk(
                    v1::ContentChunk::new(content_v1(content))
                        .message_id(v1::MessageId::new(message_id.to_owned())),
                ));
            }
        }
        OutUpdate::UserMessageChunk {
            message_id,
            content,
        } => updates.push(v1::SessionUpdate::UserMessageChunk(
            v1::ContentChunk::new(content_v1(content))
                .message_id(v1::MessageId::new(message_id.to_owned())),
        )),
        OutUpdate::AgentMessageChunk {
            message_id,
            content,
        } => updates.push(v1::SessionUpdate::AgentMessageChunk(
            v1::ContentChunk::new(content_v1(content))
                .message_id(v1::MessageId::new(message_id.to_owned())),
        )),
        OutUpdate::AgentThoughtChunk {
            message_id,
            content,
        } => updates.push(v1::SessionUpdate::AgentThoughtChunk(
            v1::ContentChunk::new(content_v1(content))
                .message_id(v1::MessageId::new(message_id.to_owned())),
        )),
        OutUpdate::ToolCallStart(data) => {
            let mut call = v1::ToolCall::new(data.id, data.title)
                .name(data.name)
                .kind(kind_v1(data.kind))
                .status(status_v1(data.status))
                .content(
                    data.content
                        .into_iter()
                        .map(tool_content_v1)
                        .collect::<Vec<_>>(),
                )
                .locations(
                    data.locations
                        .into_iter()
                        .map(v1::ToolCallLocation::new)
                        .collect::<Vec<_>>(),
                );
            if let Some(raw_input) = data.raw_input {
                call = call.raw_input(raw_input);
            }
            if let Some(raw_output) = data.raw_output {
                call = call.raw_output(raw_output);
            }
            updates.push(v1::SessionUpdate::ToolCall(call));
        }
        OutUpdate::ToolCallUpdate(patch) => {
            let mut fields = v1::ToolCallUpdateFields::new();

            if let Some(title) = patch.title {
                fields = fields.title(title);
            }
            if let Some(name) = patch.name {
                fields = fields.name(name);
            }
            if let Some(kind) = patch.kind {
                fields = fields.kind(kind_v1(kind));
            }
            if let Some(status) = patch.status {
                fields = fields.status(status_v1(status));
            }
            if let Some(content) = patch.content {
                fields =
                    fields.content(content.into_iter().map(tool_content_v1).collect::<Vec<_>>());
            }
            if let Some(locations) = patch.locations {
                fields = fields.locations(
                    locations
                        .into_iter()
                        .map(v1::ToolCallLocation::new)
                        .collect::<Vec<_>>(),
                );
            }
            if let Some(raw_input) = patch.raw_input {
                fields = fields.raw_input(raw_input);
            }
            if let Some(raw_output) = patch.raw_output {
                fields = fields.raw_output(raw_output);
            }

            updates.push(v1::SessionUpdate::ToolCallUpdate(v1::ToolCallUpdate::new(
                patch.id, fields,
            )));
        }
        OutUpdate::ToolProgress { id, text, .. } => {
            let fields = v1::ToolCallUpdateFields::new()
                .status(v1::ToolCallStatus::InProgress)
                .content(vec![tool_content_v1(OutContent::Text(text))]);
            updates.push(v1::SessionUpdate::ToolCallUpdate(v1::ToolCallUpdate::new(
                id, fields,
            )));
        }
        OutUpdate::Plan { markdown } => {
            updates.push(v1::SessionUpdate::Plan(v1::Plan::new(plan_entries_v1(
                &markdown,
            ))));
        }
        OutUpdate::CurrentMode { mode_id } => {
            updates.push(v1::SessionUpdate::CurrentModeUpdate(
                v1::CurrentModeUpdate::new(mode_id),
            ));
        }
        OutUpdate::ConfigOptions { options } => {
            updates.push(v1::SessionUpdate::ConfigOptionUpdate(
                v1::ConfigOptionUpdate::new(to_v1_options(&options)),
            ));
        }
        OutUpdate::StateRunning | OutUpdate::StateIdle { .. } | OutUpdate::ReplayComplete => {}
    }

    updates
}

pub(crate) fn to_v2_updates(update: OutUpdate) -> Vec<v2::SessionUpdate> {
    let mut updates = Vec::new();

    match update {
        OutUpdate::UserMessage {
            message_id,
            content,
        } => {
            let content = content.into_iter().map(content_v2).collect::<Vec<_>>();
            updates.push(v2::SessionUpdate::UserMessage(
                v2::UserMessage::new(message_id).content(content),
            ));
        }
        OutUpdate::UserMessageChunk {
            message_id,
            content,
        } => updates.push(v2::SessionUpdate::UserMessageChunk(v2::ContentChunk::new(
            content_v2(content),
            message_id,
        ))),
        OutUpdate::AgentMessageChunk {
            message_id,
            content,
        } => updates.push(v2::SessionUpdate::AgentMessageChunk(v2::ContentChunk::new(
            content_v2(content),
            message_id,
        ))),
        OutUpdate::AgentThoughtChunk {
            message_id,
            content,
        } => updates.push(v2::SessionUpdate::AgentThoughtChunk(v2::ContentChunk::new(
            content_v2(content),
            message_id,
        ))),
        OutUpdate::ToolCallStart(data) => {
            let mut call = v2::ToolCallUpdate::new(data.id)
                .title(data.title)
                .name(data.name)
                .kind(kind_v2(data.kind))
                .status(status_v2(data.status))
                .content(
                    data.content
                        .into_iter()
                        .map(tool_content_v2)
                        .collect::<Vec<_>>(),
                )
                .locations(
                    data.locations
                        .into_iter()
                        .map(|path| v2::ToolCallLocation::new(v2::AbsolutePath::new(path)))
                        .collect::<Vec<_>>(),
                );
            if let Some(raw_input) = data.raw_input {
                call = call.raw_input(raw_input);
            }
            if let Some(raw_output) = data.raw_output {
                call = call.raw_output(raw_output);
            }
            updates.push(v2::SessionUpdate::ToolCallUpdate(call));
        }
        OutUpdate::ToolCallUpdate(patch) => {
            let mut call = v2::ToolCallUpdate::new(patch.id);

            if let Some(title) = patch.title {
                call = call.title(title);
            }
            if let Some(name) = patch.name {
                call = call.name(name);
            }
            if let Some(kind) = patch.kind {
                call = call.kind(kind_v2(kind));
            }
            if let Some(status) = patch.status {
                call = call.status(status_v2(status));
            }
            if let Some(content) = patch.content {
                call = call.content(content.into_iter().map(tool_content_v2).collect::<Vec<_>>());
            }
            if let Some(locations) = patch.locations {
                call = call.locations(
                    locations
                        .into_iter()
                        .map(|path| v2::ToolCallLocation::new(v2::AbsolutePath::new(path)))
                        .collect::<Vec<_>>(),
                );
            }
            if let Some(raw_input) = patch.raw_input {
                call = call.raw_input(raw_input);
            }
            if let Some(raw_output) = patch.raw_output {
                call = call.raw_output(raw_output);
            }

            updates.push(v2::SessionUpdate::ToolCallUpdate(call));
        }
        OutUpdate::ToolProgress { id, text, reset } => {
            let content = tool_content_v2(OutContent::Text(text));

            updates.push(if reset {
                v2::SessionUpdate::ToolCallUpdate(
                    v2::ToolCallUpdate::new(id).content(vec![content]),
                )
            } else {
                v2::SessionUpdate::ToolCallContentChunk(v2::ToolCallContentChunk::new(id, content))
            });
        }
        OutUpdate::Plan { markdown } => {
            updates.push(v2::SessionUpdate::PlanUpdate(v2::PlanUpdate::new(
                v2::PlanUpdateContent::markdown("dx-plan", markdown),
            )));
        }
        OutUpdate::CurrentMode { .. } => {}
        OutUpdate::ConfigOptions { options } => {
            updates.push(v2::SessionUpdate::ConfigOptionUpdate(
                v2::ConfigOptionUpdate::new(to_v2_options(&options)),
            ));
        }
        OutUpdate::StateRunning => {
            updates.push(v2::SessionUpdate::StateUpdate(v2::StateUpdate::Running(
                v2::RunningStateUpdate::new(),
            )));
        }
        OutUpdate::StateIdle { stop_reason, error } => {
            let mut idle = v2::IdleStateUpdate::new();
            if let Some(reason) = stop_reason {
                idle = idle.stop_reason(stop_reason_v2(reason, error));
            }
            updates.push(v2::SessionUpdate::StateUpdate(v2::StateUpdate::Idle(idle)));
        }
        OutUpdate::ReplayComplete => {
            updates.push(v2::SessionUpdate::ReplayComplete(v2::ReplayComplete::new()));
        }
    }

    updates
}

#[cfg(test)]
mod tests {
    use super::*;
    use dx_core::tool::FileFacts;

    #[test]
    fn process_progress_reset_replaces_v2_content_between_deltas() {
        for (snapshot, truncated, expected) in [
            ("abcdef", false, "abcdef"),
            ("def", true, "def\n(truncated)"),
        ] {
            let mut content = Vec::new();
            for (chunk, truncated, reset) in [
                ("abc", false, false),
                (snapshot, truncated, true),
                ("ghi", false, false),
            ] {
                let update =
                    OutUpdate::tool_progress("call".into(), chunk.into(), truncated, reset);
                match to_v2_updates(update).as_slice() {
                    [v2::SessionUpdate::ToolCallContentChunk(delta)] => {
                        content.push(delta.content.clone())
                    }
                    [v2::SessionUpdate::ToolCallUpdate(patch)] => {
                        content.clone_from(patch.content.value().unwrap())
                    }
                    other => panic!("unexpected progress: {other:?}"),
                }
            }

            assert_eq!(
                content,
                [expected, "ghi"].map(|text| tool_content_v2(OutContent::Text(text.into())))
            );
        }
    }

    #[test]
    fn process_progress_always_replaces_v1_content() {
        for (chunk, reset) in [("abc", false), ("abcdef", true), ("ghi", false)] {
            let update = OutUpdate::tool_progress("call".into(), chunk.into(), false, reset);
            let updates = to_v1_updates(update);
            let [v1::SessionUpdate::ToolCallUpdate(patch)] = updates.as_slice() else {
                panic!("expected a replacement");
            };

            assert_eq!(
                patch.fields.content,
                Some(vec![tool_content_v1(OutContent::Text(chunk.into()))])
            );
        }
    }

    #[test]
    fn stop_reasons_map_for_both_protocol_versions() {
        let cases = [
            (TurnFinishReason::Stop, OutStopReason::EndTurn),
            (TurnFinishReason::PlanPresented, OutStopReason::EndTurn),
            (TurnFinishReason::ModeChanged, OutStopReason::EndTurn),
            (TurnFinishReason::Stopped, OutStopReason::EndTurn),
            (TurnFinishReason::InputRequired, OutStopReason::EndTurn),
            (TurnFinishReason::Length, OutStopReason::MaxTokens),
            (TurnFinishReason::MaxSteps, OutStopReason::MaxTurnRequests),
            (TurnFinishReason::Cancelled, OutStopReason::Cancelled),
            (TurnFinishReason::Error, OutStopReason::Error),
        ];

        for (reason, expected) in cases {
            assert_eq!(OutStopReason::from_turn_finish(reason), expected);
            assert_eq!(
                stop_reason_v1(expected),
                match expected {
                    OutStopReason::MaxTokens => v1::StopReason::MaxTokens,
                    OutStopReason::MaxTurnRequests => v1::StopReason::MaxTurnRequests,
                    OutStopReason::Cancelled => v1::StopReason::Cancelled,
                    _ => v1::StopReason::EndTurn,
                }
            );
        }

        assert_eq!(
            stop_reason_v2(OutStopReason::MaxTokens, None),
            v2::StopReason::MaxTokens
        );
        assert_eq!(
            stop_reason_v2(OutStopReason::Cancelled, None),
            v2::StopReason::Cancelled
        );
        let v2::StopReason::Error(error) =
            stop_reason_v2(OutStopReason::Error, Some("safe failure".to_owned()))
        else {
            panic!("expected error stop reason");
        };
        assert_eq!(
            error.error.as_ref().map(|error| error.message.as_str()),
            Some("safe failure")
        );
    }

    #[test]
    fn tool_kind_and_friendly_names_cover_builtins_and_mcp() {
        assert_eq!(tool_kind("read_file"), OutToolKind::Read);
        assert_eq!(tool_kind("edit_file"), OutToolKind::Edit);
        assert_eq!(tool_kind("write_file"), OutToolKind::Edit);
        assert_eq!(tool_kind("bash"), OutToolKind::Execute);
        assert_eq!(tool_kind("recall"), OutToolKind::Search);
        assert_eq!(tool_kind("tool_search"), OutToolKind::Search);
        assert_eq!(tool_kind("custom"), OutToolKind::Other);

        assert_eq!(tool_friendly_name("read_file"), "Read");
        assert_eq!(
            tool_friendly_name("mcp__my-server__read"),
            "My-Server · read"
        );
        assert_eq!(tool_friendly_name("custom"), "custom");
    }

    #[test]
    fn locations_resolve_against_the_launch_directory() {
        let base = Path::new("/work/project");
        assert_eq!(
            resolve_location(base, "src/main.rs"),
            Some(PathBuf::from("/work/project/src/main.rs"))
        );
        assert_eq!(
            resolve_location(base, "/tmp/file"),
            Some(PathBuf::from("/tmp/file"))
        );
        assert_eq!(resolve_location(base, "~/secret"), None);

        let facts = ToolDisplayFacts {
            workdir: None,
            files: vec![FileFacts {
                path: "src/lib.rs".to_owned(),
                identity: "wd:src/lib.rs".to_owned(),
                read_range: None,
                written_lines: None,
                additions: None,
                deletions: None,
            }],
            agents: None,
            agent_names: Box::new([]),
            shell: None,
        };
        let args = serde_json::json!({"path": "src/main.rs"});
        let locations = tool_locations(base, "read_file", Some(&args), Some(&facts));
        assert_eq!(
            locations,
            vec![
                PathBuf::from("/work/project/src/main.rs"),
                PathBuf::from("/work/project/src/lib.rs")
            ]
        );
    }

    #[test]
    fn failure_statuses_are_failed_with_explanatory_notes() {
        for status in [
            ToolStatus::Error,
            ToolStatus::Denied,
            ToolStatus::Indeterminate,
            ToolStatus::NotExecuted,
            ToolStatus::InputRequired,
        ] {
            assert_eq!(mapping_status(status), OutToolStatus::Failed);
            assert!(status_note(status).is_some());
        }
        assert_eq!(mapping_status(ToolStatus::Ok), OutToolStatus::Completed);
        assert!(status_note(ToolStatus::Ok).is_none());
    }

    #[test]
    fn updates_convert_to_both_protocol_schemas() {
        let v1_updates = to_v1_updates(OutUpdate::UserMessage {
            message_id: "m1".to_owned(),
            content: vec![
                OutContent::Text("hi".to_owned()),
                OutContent::Image {
                    data: "AAAA".to_owned(),
                    media_type: "image/png".to_owned(),
                },
            ],
        });
        assert_eq!(v1_updates.len(), 2);
        assert!(matches!(
            v1_updates[0],
            v1::SessionUpdate::UserMessageChunk(_)
        ));

        let v2_updates = to_v2_updates(OutUpdate::UserMessage {
            message_id: "m1".to_owned(),
            content: vec![OutContent::Text("hi".to_owned())],
        });
        assert_eq!(v2_updates.len(), 1);
        assert!(matches!(v2_updates[0], v2::SessionUpdate::UserMessage(_)));

        let v2_state = to_v2_updates(OutUpdate::StateIdle {
            stop_reason: Some(OutStopReason::EndTurn),
            error: None,
        });
        assert!(matches!(v2_state[0], v2::SessionUpdate::StateUpdate(_)));

        let plan = to_v2_updates(OutUpdate::Plan {
            markdown: "# plan".to_owned(),
        });
        assert!(matches!(plan[0], v2::SessionUpdate::PlanUpdate(_)));
    }

    #[test]
    fn provider_failure_wording_names_the_display_route_without_raw_response_text() {
        let message = provider_failure_message("litellm", ProviderFailure::CreditsExhausted);
        assert!(message.contains("Credits exhausted"));
        assert!(message.contains("· LiteLLM"), "{message}");
    }
}
