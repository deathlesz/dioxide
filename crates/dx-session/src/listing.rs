use crate::session::{self, LoadedSession, SessionId};
use crate::state::StatePaths;
use dx_core::policy::Mode;
use std::path::PathBuf;
/// One row of the session listing.
///
/// Listing a session decodes its whole journal, so the row keeps only the
/// columns the listing prints: holding the decoded conversations alive until
/// the table is written cost memory proportional to every session's history.
pub struct SessionRow {
    pub id: SessionId,
    pub created_at: u64,
    /// Unix seconds of the newest message, never earlier than the header's time.
    pub last_message_at: u64,
    pub project_root: PathBuf,
    pub model: Option<String>,
    pub mode: Mode,
    pub messages: usize,
    pub records: u64,
    pub title: String,
}

impl SessionRow {
    /// Reduce a decoded session to the row it lists as, or `None` when it holds
    /// no prompt.
    ///
    /// A session with no prompt has nothing to resume, so it is not listed. Its
    /// journal may still exist: a mode change, an attachment, or a queued
    /// follow-up is recorded before the first prompt.
    pub(crate) fn from_loaded(loaded: LoadedSession) -> Option<Self> {
        let LoadedSession {
            header,
            conversation,
            model,
            mode,
            records,
            last_message_at,
            ..
        } = loaded;

        if !session::has_prompt(&conversation) {
            return None;
        }

        Some(Self {
            id: header.id,
            created_at: header.created_at,
            last_message_at: last_message_at.max(header.created_at),
            project_root: header.project_root,
            model,
            mode,
            messages: conversation.messages().len(),
            records,
            title: session::title_from_prompt(&conversation),
        })
    }
}

/// The compact rows for every listed session, newest message first, plus one
/// warning per journal that could not be read.
///
/// A journal that fails to load is reported and skipped rather than failing the
/// whole listing, so one damaged session cannot hide the others.
pub fn session_rows(paths: &StatePaths) -> std::io::Result<(Vec<SessionRow>, Vec<String>)> {
    let (mut rows, warnings) = scan_session_rows(paths, SessionRow::from_loaded)?;

    rows.sort_by(|left, right| {
        right
            .last_message_at
            .cmp(&left.last_message_at)
            .then_with(|| left.id.cmp(&right.id))
    });

    Ok((rows, warnings))
}

pub(crate) fn scan_session_rows(
    paths: &StatePaths,
    row: fn(LoadedSession) -> Option<SessionRow>,
) -> std::io::Result<(Vec<SessionRow>, Vec<String>)> {
    let entries = std::fs::read_dir(&paths.sessions)?;
    let mut rows = Vec::new();
    let mut warnings = Vec::new();

    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Ok(id) = SessionId::parse(name) else {
            continue;
        };

        match session::load_read_only(paths, &id) {
            // The row takes what it prints and drops the conversation with it.
            Ok(loaded) => rows.extend(row(loaded)),
            Err(error) => warnings.push(format!("skipping session {id}: {error}")),
        }
    }

    Ok((rows, warnings))
}

#[cfg(test)]
mod session_rows_tests {
    use super::*;

    use dx_core::message::Message;
    use tempfile::TempDir;

    use crate::session::JournalRecord;

    fn paths(dir: &TempDir) -> StatePaths {
        StatePaths {
            root: dir.path().join("state"),
            sessions: dir.path().join("state/sessions"),
            usage: dir.path().join("state/usage"),
        }
    }

    /// One journal line, framed exactly as the session writer frames it.
    fn line(at: u64, record: JournalRecord) -> String {
        #[derive(serde::Serialize)]
        struct Line {
            v: u64,
            at: u64,
            #[serde(flatten)]
            record: JournalRecord,
        }

        serde_json::to_string(&Line { v: 1, at, record }).unwrap()
    }

    fn header(id: &str, project: &std::path::Path, created_at: u64) -> JournalRecord {
        JournalRecord::Header {
            session_id: id.to_owned(),
            project_root: project.display().to_string(),
            created_at,
            model: Some("openrouter:vendor/test-model".to_owned()),
            mode: Mode::Plan,
        }
    }

    fn message(text: &str) -> JournalRecord {
        JournalRecord::Message {
            queue_id: None,
            message: Message::user_text(text),
        }
    }

    fn write_journal(paths: &StatePaths, id: &str, lines: Vec<String>) {
        let dir = paths.sessions.join(id);

        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("journal.jsonl"), format!("{}\n", lines.join("\n"))).unwrap();
    }

    #[test]
    fn compact_rows_keep_the_listing_order_and_columns() {
        let dir = TempDir::new().unwrap();
        let paths = paths(&dir);
        let project = dir.path().join("project");

        std::fs::create_dir_all(&project).unwrap();

        // The newest message wins over directory order and over creation time.
        write_journal(
            &paths,
            "session-old",
            vec![
                line(10, header("session-old", &project, 10)),
                line(11, message("teach the picker to sort")),
            ],
        );
        write_journal(
            &paths,
            "session-new",
            vec![
                line(20, header("session-new", &project, 20)),
                line(21, message("keep the rows compact\nand drop the history")),
                line(40, message("now review it")),
            ],
        );
        // No prompt anywhere: nothing to resume, so it is not listed. Its mode
        // change is journaled before the first prompt.
        write_journal(
            &paths,
            "session-empty",
            vec![line(50, header("session-empty", &project, 50))],
        );
        // A journal that cannot be decoded is reported and skipped.
        write_journal(&paths, "session-broken", vec!["{not json".to_owned()]);

        let (rows, warnings) = session_rows(&paths).unwrap();

        assert_eq!(
            rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            vec!["session-new", "session-old"]
        );

        let newest = rows.first().unwrap();

        assert_eq!(newest.created_at, 20);
        assert_eq!(newest.last_message_at, 40);
        assert_eq!(newest.project_root, project);
        assert_eq!(
            newest.model.as_deref(),
            Some("openrouter:vendor/test-model")
        );
        assert_eq!(newest.mode, Mode::Plan);
        assert_eq!(newest.messages, 2);
        assert_eq!(newest.records, 3);
        assert_eq!(newest.title, "keep the rows compact");

        assert_eq!(rows[1].title, "teach the picker to sort");
        assert_eq!(rows[1].last_message_at, 11);

        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with("skipping session session-broken: "),
            "{warnings:?}"
        );
    }
}
