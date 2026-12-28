//! User-facing inspection, export, deletion, and pruning of saved sessions.
//!
//! Every operation validates the session identifier and refuses a symlinked or
//! non-regular session directory or journal. Destructive operations take the
//! session writer lock non-blockingly so an active conversation is never removed
//! underneath its owner.

use std::fmt::Write as _;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use dx_core::message::Message;
use dx_core::policy::Mode;
use serde_json::json;

use crate::listing::{SessionRow, scan_session_rows};
use crate::private_state;
use crate::session::{self, LoadedSession, SessionError, SessionId};
use crate::state::StatePaths;

/// What a session export can contain beyond the prompt and reply.
pub const SENSITIVE_EXPORT_WARNING: &str = "session exports contain the full transcript: prompts, assistant replies, displayed \
     reasoning, tool arguments, tool output, file contents, attachment paths, and provider \
     continuation state; they can include secrets and other sensitive data. Store and share \
     them carefully.";

/// Output format for [`export_session`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionExportFormat {
    Markdown,
    Json,
}

/// One display-only reasoning block placed before a message index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportedReasoning {
    pub before_message: usize,
    pub text: String,
}

/// A saved session decoded for display and export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDetail {
    pub id: SessionId,
    pub title: String,
    pub created_at: u64,
    pub last_message_at: u64,
    pub project_root: PathBuf,
    pub model: Option<String>,
    pub mode: Mode,
    pub message_count: usize,
    pub records: u64,
    pub messages: Vec<Message>,
    pub reasoning: Vec<ExportedReasoning>,
}

impl SessionDetail {
    fn from_loaded(loaded: LoadedSession) -> Self {
        let LoadedSession {
            header,
            conversation,
            model,
            mode,
            reasoning_history,
            last_message_at,
            records,
            ..
        } = loaded;
        let messages = conversation.messages().to_vec();
        let title = session::title_from_prompt(&conversation);
        let reasoning = reasoning_history
            .into_iter()
            .filter(|block| !block.text.trim().is_empty())
            .map(|block| ExportedReasoning {
                before_message: block.before_message,
                text: block.text,
            })
            .collect();

        Self {
            id: header.id,
            title,
            created_at: header.created_at,
            last_message_at: last_message_at.max(header.created_at),
            project_root: header.project_root,
            model,
            mode,
            message_count: messages.len(),
            records,
            messages,
            reasoning,
        }
    }
}

/// Decode one saved session without modifying its journal.
pub fn load_session_detail(
    paths: &StatePaths,
    id: &SessionId,
) -> Result<SessionDetail, SessionError> {
    let loaded = session::load_read_only(paths, id)?;

    Ok(SessionDetail::from_loaded(loaded))
}

/// Export one saved session as Markdown or pretty JSON.
pub fn export_session(
    paths: &StatePaths,
    id: &SessionId,
    format: SessionExportFormat,
) -> Result<String, SessionError> {
    let detail = load_session_detail(paths, id)?;

    match format {
        SessionExportFormat::Markdown => Ok(render_markdown(&detail)),
        SessionExportFormat::Json => render_json(&detail),
    }
}

/// Render a saved session and its transcript as Markdown.
pub fn render_markdown(detail: &SessionDetail) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# {}", detail.title);
    let _ = writeln!(out);
    let _ = writeln!(out, "- Session: `{}`", detail.id);
    let _ = writeln!(out, "- Project: `{}`", detail.project_root.display());
    let _ = writeln!(out, "- Model: {}", detail.model.as_deref().unwrap_or("-"));
    let _ = writeln!(out, "- Mode: {}", detail.mode.label());
    let _ = writeln!(out, "- Created: {}", detail.created_at);
    let _ = writeln!(out, "- Last message: {}", detail.last_message_at);
    let _ = writeln!(out, "- Messages: {}", detail.message_count);
    let _ = writeln!(out, "- Records: {}", detail.records);
    let _ = writeln!(out);

    let mut reasoning = 0usize;
    for (index, message) in detail.messages.iter().enumerate() {
        write_reasoning(&mut out, detail, &mut reasoning, index);
        write_message(&mut out, message);
    }
    write_reasoning(&mut out, detail, &mut reasoning, usize::MAX);

    out
}

fn write_reasoning(
    out: &mut String,
    detail: &SessionDetail,
    reasoning: &mut usize,
    before_message: usize,
) {
    while let Some(block) = detail.reasoning.get(*reasoning)
        && block.before_message <= before_message
    {
        let _ = writeln!(
            out,
            "## Reasoning (before message {})",
            block.before_message
        );
        let _ = writeln!(out);
        write_fenced(out, "text", &block.text);
        *reasoning += 1;
    }
}

fn write_message(out: &mut String, message: &Message) {
    let role = match message.role {
        dx_core::message::Role::System => "System",
        dx_core::message::Role::User => "User",
        dx_core::message::Role::Assistant => "Assistant",
        dx_core::message::Role::Tool => "Tool",
    };
    let _ = writeln!(out, "## {role}");
    let _ = writeln!(out);

    let text = message.text();

    if !text.trim().is_empty() {
        out.push_str(&text);

        if !text.ends_with('\n') {
            out.push('\n');
        }

        let _ = writeln!(out);
    }

    for content in &message.content {
        match content {
            dx_core::content::Content::Text { .. } | dx_core::content::Content::Continuation(_) => {
            }
            dx_core::content::Content::Image(image) => {
                let _ = writeln!(
                    out,
                    "- Image: `{}` ({}, {}x{}, {} bytes)",
                    image.path.display(),
                    image.media_type,
                    image.width,
                    image.height,
                    image.bytes
                );
                let _ = writeln!(out);
            }
            dx_core::content::Content::ToolCall(call) => {
                let _ = writeln!(out, "### Tool call `{}` (`{}`)", call.name, call.id);
                let _ = writeln!(out);
                let arguments = serde_json::to_string_pretty(&call.arguments)
                    .unwrap_or_else(|_| call.arguments.to_string());
                write_fenced(out, "json", &arguments);
                let _ = writeln!(out);
            }
            dx_core::content::Content::ToolResult(result) => {
                let status = serde_json::to_value(result.status)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_else(|| format!("{:?}", result.status).to_lowercase());
                let _ = writeln!(
                    out,
                    "### Tool result `{}` (`{}`, {})",
                    result.name, result.call_id, status
                );
                let _ = writeln!(out);
                if result.truncated {
                    let _ = writeln!(out, "_Output was truncated when recorded._");
                    let _ = writeln!(out);
                }
                write_fenced(out, "text", &result.content);
                let _ = writeln!(out);
            }
        }
    }
}

fn fence(content: &str) -> String {
    let mut longest = 0usize;
    let mut current = 0usize;
    for character in content.chars() {
        if character == '`' {
            current += 1;
            longest = longest.max(current);
        } else {
            current = 0;
        }
    }

    "`".repeat(longest.saturating_add(1).max(3))
}

fn write_fenced(out: &mut String, language: &str, content: &str) {
    let fence = fence(content);
    let _ = writeln!(out, "{fence}{language}");
    let _ = writeln!(out, "{}", content.trim_end_matches('\n'));
    let _ = writeln!(out, "{fence}");
}

fn render_json(detail: &SessionDetail) -> Result<String, SessionError> {
    let reasoning = detail
        .reasoning
        .iter()
        .map(|block| {
            json!({
                "before_message": block.before_message,
                "text": block.text,
            })
        })
        .collect::<Vec<_>>();
    let payload = json!({
        "schema_version": 1,
        "session": {
            "id": detail.id.as_str(),
            "title": detail.title,
            "created_at": detail.created_at,
            "last_message_at": detail.last_message_at,
            "project_root": detail.project_root.display().to_string(),
            "model": detail.model,
            "mode": detail.mode.label(),
            "messages": detail.message_count,
            "records": detail.records,
        },
        "messages": detail.messages,
        "reasoning": reasoning,
    });
    let mut text = serde_json::to_string_pretty(&payload)
        .map_err(|error| SessionError::Serialize(error.to_string()))?;
    text.push('\n');

    Ok(text)
}

/// Delete one saved session unless another process holds its writer lock.
pub fn delete_session(paths: &StatePaths, id: &SessionId) -> Result<(), SessionError> {
    match session::checked_journal_path(paths, id) {
        Ok(_) | Err(SessionError::NotFound(_)) => {}
        Err(error) => return Err(error),
    }

    delete_if(paths, id, || Ok(true))?;

    Ok(())
}

fn delete_if(
    paths: &StatePaths,
    id: &SessionId,
    eligible: impl FnOnce() -> Result<bool, SessionError>,
) -> Result<bool, SessionError> {
    let dir = session::checked_session_dir(paths, id)?;
    let lock_path = dir.join("lock");
    let lock = private_state::try_lock_exclusive(&lock_path).map_err(|error| {
        if error.kind() == ErrorKind::WouldBlock {
            SessionError::Active(id.to_string())
        } else {
            SessionError::open_storage(&lock_path, error)
        }
    })?;

    if !eligible()? {
        return Ok(false);
    }

    std::fs::remove_dir_all(&dir)?;
    drop(lock);

    if let Ok(parent) = std::fs::File::open(&paths.sessions) {
        let _ = parent.sync_all();
    }

    Ok(true)
}

/// What a prune removed, skipped as active, or could not inspect.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PruneReport {
    pub removed: Vec<SessionId>,
    pub active: Vec<SessionId>,
    pub warnings: Vec<String>,
}

/// Delete saved sessions shown by the listing (those with a prompt) whose newest
/// message is older than `cutoff` seconds.
///
/// Active sessions are skipped and reported instead of interrupting another
/// process. A damaged or unsafe journal is reported and left in place.
pub fn prune_sessions(paths: &StatePaths, cutoff: u64) -> Result<PruneReport, SessionError> {
    let (rows, warnings) = match scan_session_rows(paths, prune_row) {
        Ok(found) => found,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(PruneReport::default()),
        Err(error) => return Err(error.into()),
    };
    let mut report = PruneReport {
        warnings,
        ..PruneReport::default()
    };

    for row in rows {
        match prune_candidate(paths, &row, cutoff) {
            Ok(true) => report.removed.push(row.id),
            Ok(false) => {}
            Err(SessionError::Active(_)) => report.active.push(row.id),
            Err(SessionError::NotFound(_)) => {}
            Err(error) => report
                .warnings
                .push(format!("skipping session {}: {error}", row.id)),
        }
    }

    Ok(report)
}

fn prune_row(loaded: LoadedSession) -> Option<SessionRow> {
    if loaded.last_message_at == 0 {
        return None;
    }

    SessionRow::from_loaded(loaded)
}

fn prune_candidate(
    paths: &StatePaths,
    row: &SessionRow,
    cutoff: u64,
) -> Result<bool, SessionError> {
    if row.last_message_at >= cutoff {
        return Ok(false);
    }

    // A writer may have finished since the scan. Only the locked row is authoritative.
    delete_if(paths, &row.id, || {
        let loaded = session::load_read_only(paths, &row.id)?;

        Ok(prune_row(loaded).is_some_and(|current| current.last_message_at < cutoff))
    })
}

/// The newest saved session belonging to `project_root`, for `--continue`.
pub fn latest_session_for_project(paths: &StatePaths, project_root: &Path) -> Option<SessionId> {
    session::root_session_ids(paths)
        .ok()?
        .into_iter()
        .filter_map(|id| {
            let at = session::continuation_time(paths, &id, project_root)?;

            Some((std::cmp::Reverse(at), id))
        })
        .min()
        .map(|(_, id)| id)
}

/// Whether a saved session holds a prompt and can be resumed.
pub fn is_resumable(paths: &StatePaths, id: &SessionId) -> bool {
    session::load_read_only(paths, id).is_ok_and(|loaded| session::has_prompt(&loaded.conversation))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, StatePaths) {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let paths = StatePaths {
            root: dir.path().join("state"),
            sessions: dir.path().join("state/sessions"),
            usage: dir.path().join("state/usage"),
        };

        (dir, paths)
    }

    fn write_session(paths: &StatePaths, id: &str, at: u64) -> SessionId {
        let id = SessionId::parse(id).expect("session id");
        let dir = paths.session_dir(id.as_str());

        std::fs::create_dir_all(&dir).expect("session dir");
        let header = json!({
            "v": 1,
            "at": at,
            "kind": "header",
            "session_id": id.as_str(),
            "project_root": paths.root.display().to_string(),
            "created_at": at,
            "model": null,
            "mode": "coding",
        });
        let message = json!({
            "v": 1,
            "at": at + 1,
            "kind": "message",
            "message": {
                "role": "user",
                "content": [{ "kind": "text", "text": "saved prompt" }],
            },
        });
        std::fs::write(dir.join("journal.jsonl"), format!("{header}\n{message}\n"))
            .expect("journal");

        id
    }

    #[test]
    fn continuation_inspects_a_torn_tail_but_prune_refuses_it() {
        let (_dir, paths) = fixture();
        let id = write_session(&paths, "torn", 10);
        let path = paths.journal_path(id.as_str());
        let torn = format!("{}{{", std::fs::read_to_string(&path).unwrap());
        std::fs::write(&path, &torn).unwrap();

        assert_eq!(latest_session_for_project(&paths, &paths.root), Some(id));
        let report = prune_sessions(&paths, 20).unwrap();
        assert!(report.removed.is_empty());
        assert_eq!(report.warnings.len(), 1);
        assert_eq!(std::fs::read_to_string(path).unwrap(), torn);
    }

    #[test]
    fn prune_rechecks_a_stale_candidate_after_a_writer_finishes() {
        use std::io::Write;

        let (_dir, paths) = fixture();
        let id = write_session(&paths, "stale", 10);
        let (rows, _) = scan_session_rows(&paths, prune_row).unwrap();
        let dir = paths.session_dir(id.as_str());
        let journal = dir.join("journal.jsonl");

        let lock = private_state::try_lock_exclusive(&dir.join("lock")).unwrap();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&journal)
            .unwrap();
        let message =
            json!({"v": 1, "at": 100, "kind": "message", "message": Message::user_text("new")});

        writeln!(file, "{message}").unwrap();
        drop(file);
        drop(lock);

        assert!(!prune_candidate(&paths, &rows[0], 100).unwrap());
        assert!(journal.exists());

        let contents = std::fs::read_to_string(&journal).unwrap();
        let header = contents.lines().next().unwrap();
        let undated = json!({"v": 1, "kind": "message", "message": Message::user_text("legacy")});
        std::fs::write(&journal, format!("{header}\n{undated}\n")).unwrap();
        assert!(!prune_candidate(&paths, &rows[0], 100).unwrap());

        std::fs::write(&journal, format!("{header}\n")).unwrap();
        assert!(!prune_candidate(&paths, &rows[0], 100).unwrap());

        std::fs::write(&journal, b"invalid header\n").unwrap();
        assert!(prune_candidate(&paths, &rows[0], 100).is_err());

        let attachment = dir.join("image.png");
        std::fs::write(&attachment, b"saved image").unwrap();
        std::fs::remove_file(journal).unwrap();

        assert!(prune_candidate(&paths, &rows[0], 100).is_err());
        assert_eq!(std::fs::read(attachment).unwrap(), b"saved image");

        delete_session(&paths, &id).unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn prune_skips_active_sessions_and_removes_stale_ones() {
        let (_dir, paths) = fixture();
        let active = write_session(&paths, "active", 1_000);
        let stale = write_session(&paths, "stale", 1_000);
        let lock_path = paths.session_dir(active.as_str()).join("lock");
        let _lock = private_state::try_lock_exclusive(&lock_path).expect("hold active lock");

        let report = prune_sessions(&paths, u64::MAX).expect("prune");

        assert_eq!(report.active, vec![active.clone()]);
        assert_eq!(report.removed, vec![stale.clone()]);
        assert!(paths.session_dir(active.as_str()).exists());
        assert!(!paths.session_dir(stale.as_str()).exists());
    }

    #[test]
    fn continuation_and_prune_use_the_maximum_retained_timestamp() {
        let (_dir, paths) = fixture();
        let other = write_session(&paths, "other", 9);
        let id = write_session(&paths, "recent", 1);
        let path = paths.journal_path(id.as_str());
        let original = std::fs::read_to_string(&path).unwrap();
        let header = original.lines().next().unwrap();
        let message = |at| json!({"v": 1, "at": at, "kind": "message", "message": Message::user_text("prompt")});
        let rewind = json!({
            "v": 1, "at": 50, "kind": "rewind", "user_index": 2,
            "keep_messages": 2, "keep_conversation": 2, "prompt": "prompt"
        });
        std::fs::write(
            &path,
            format!(
                "{header}\n{}\n{}\n{}\n{rewind}\n",
                message(30),
                message(2),
                message(40)
            ),
        )
        .unwrap();

        let latest = latest_session_for_project(&paths, &paths.root);
        assert_eq!(prune_sessions(&paths, 20).unwrap().removed, vec![other]);
        assert_eq!(latest, Some(id.clone()));
        assert_eq!(prune_sessions(&paths, 31).unwrap().removed, vec![id]);
    }

    #[test]
    fn continuation_uses_legacy_mtime_but_prune_requires_dated_messages() {
        let (_dir, paths) = fixture();
        let other = write_session(&paths, "other", 9);
        let id = write_session(&paths, "legacy", 1);
        let path = paths.journal_path(id.as_str());
        let original = std::fs::read_to_string(&path).unwrap();
        let header = original.lines().next().unwrap();
        let message = json!({"v": 1, "kind": "message", "message": Message::user_text("legacy")});
        std::fs::write(&path, format!("{header}\n{message}\n")).unwrap();
        std::fs::File::open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(30))
            .unwrap();

        let latest = latest_session_for_project(&paths, &paths.root);
        assert_eq!(prune_sessions(&paths, 40).unwrap().removed, vec![other]);
        assert_eq!(latest, Some(id));
        assert!(path.exists());
    }

    #[test]
    fn delete_refuses_a_symlinked_or_directory_journal_and_keeps_it() {
        let (_dir, paths) = fixture();
        let linked = SessionId::parse("linked-journal").expect("session id");
        let dir = paths.session_dir(linked.as_str());
        let victim = paths.root.join("victim.jsonl");

        std::fs::create_dir_all(&dir).expect("session dir");
        std::fs::create_dir_all(&paths.root).expect("state dir");
        std::fs::write(&victim, "header\n").expect("victim journal");
        std::os::unix::fs::symlink(&victim, dir.join("journal.jsonl")).expect("symlink journal");

        let error = delete_session(&paths, &linked).expect_err("symlink delete must fail");

        assert!(matches!(error, SessionError::Unsafe(_)), "{error}");
        assert!(dir.exists(), "the checked session directory was removed");
        assert!(victim.exists(), "the journal target was removed");

        let directory = SessionId::parse("dir-journal").expect("session id");
        let dir = paths.session_dir(directory.as_str());

        std::fs::create_dir_all(dir.join("journal.jsonl")).expect("directory journal");

        let error = delete_session(&paths, &directory).expect_err("directory delete must fail");

        assert!(matches!(error, SessionError::Unsafe(_)), "{error}");
        assert!(
            dir.join("journal.jsonl").is_dir(),
            "the non-regular journal was removed"
        );
    }

    #[test]
    fn delete_refuses_an_active_session_and_keeps_its_journal() {
        let (_dir, paths) = fixture();
        let active = write_session(&paths, "active", 1_000);
        let lock_path = paths.session_dir(active.as_str()).join("lock");
        let _lock = private_state::try_lock_exclusive(&lock_path).expect("hold active lock");

        let error = delete_session(&paths, &active).expect_err("active delete must fail");

        assert!(matches!(error, SessionError::Active(_)), "{error}");
        assert!(paths.journal_path(active.as_str()).exists());
    }
}
