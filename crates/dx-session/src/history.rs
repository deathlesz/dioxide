//! Prompt history for the composer's ↑/↓ ring.

use std::path::Path;

use crate::session::journal_read::{PromptClass, RecordScan, prompt_class};
use crate::state::StatePaths;

/// How many prompts the cross-session ring holds.
pub const HISTORY_PROMPT_CAP: usize = 200;

/// How many journals the startup scan reads.
pub const HISTORY_JOURNAL_CAP: usize = 50;

/// How much of one journal the scan reads.
const HISTORY_JOURNAL_BYTES: u64 = 2 * 1024 * 1024;

/// Prompts typed in this project's recent sessions, newest first, excluding
/// `current`.
///
/// Read from the raw journal lines rather than through the session model: this
/// runs once at startup off the render loop, and the ring only needs the prompt
/// text of each message record.
pub fn prompt_history(
    paths: &StatePaths,
    project_root: &Path,
    current: Option<&str>,
) -> Vec<String> {
    // The scan compares canonical roots, so the caller's root must be in the
    // same form the headers were written in.
    let project_root = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());

    let mut prompts = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for entry in crate::recall::journals(paths)
        .into_iter()
        .take(HISTORY_JOURNAL_CAP)
    {
        if current == Some(entry.id.as_str()) {
            continue;
        }

        let mut journal_prompts = journal_prompts(&entry.path, &project_root);

        // Newest first within a journal, and journals are already newest first.
        journal_prompts.reverse();

        for prompt in journal_prompts {
            if !seen.insert(prompt.clone()) {
                continue;
            }

            prompts.push(prompt);

            if prompts.len() >= HISTORY_PROMPT_CAP {
                return prompts;
            }
        }
    }

    prompts
}

/// The prompts in one journal, oldest first, or nothing when it belongs to
/// another project.
fn journal_prompts(path: &Path, project_root: &Path) -> Vec<String> {
    let Ok(file) = crate::session::open_regular_nofollow(path) else {
        return Vec::new();
    };

    // A journal over the scan budget is not verifiable from its prefix: a
    // rewind past the cap could already have removed earlier prompts.
    let Ok(metadata) = file.metadata() else {
        return Vec::new();
    };

    if metadata.len() > HISTORY_JOURNAL_BYTES {
        return Vec::new();
    }

    let mut scan = RecordScan::new(file, HISTORY_JOURNAL_BYTES);
    let mut line = Vec::new();
    let mut prompts: Vec<(usize, String)> = Vec::new();
    let mut active_messages = 0usize;
    let mut in_project = false;

    // A record cut by the byte budget, or by a crash, says nothing usable, so
    // the scan stops there.
    while let Ok(true) = scan.read_record(&mut line) {
        let Ok(record) = serde_json::from_slice::<ScannedLine>(&line) else {
            continue;
        };

        match record.kind.as_str() {
            "header" => {
                let Some(stored) = record.project_root else {
                    return Vec::new();
                };

                let stored = Path::new(&stored);
                let stored = stored
                    .canonicalize()
                    .unwrap_or_else(|_| stored.to_path_buf());

                if stored != project_root {
                    return Vec::new();
                }

                in_project = true;
            }
            "message" if in_project => {
                let position = active_messages;
                active_messages += 1;

                let Some(message) = record.message else {
                    continue;
                };

                // The ring offers back only what the user typed, never a
                // journaled notice or a loaded skill body.
                if prompt_class(&message) != Some(PromptClass::Typed) {
                    continue;
                }

                prompts.push((position, message.text().trim().to_owned()));
            }
            "rewind" if in_project => {
                let Some(keep) = record.keep_messages else {
                    continue;
                };

                active_messages = keep.min(active_messages);
                prompts.retain(|(position, _)| *position < keep);
            }
            _ => {}
        }
    }

    prompts.into_iter().map(|(_, text)| text).collect()
}

/// The subset of a journal line this scan needs.
///
/// Decoding stops at these fields, so a record written by a newer dx still
/// contributes its prompt instead of failing the line.
#[derive(serde::Deserialize)]
struct ScannedLine {
    kind: String,
    #[serde(default)]
    message: Option<dx_core::Message>,
    #[serde(default)]
    project_root: Option<String>,
    #[serde(default)]
    keep_messages: Option<usize>,
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{HISTORY_PROMPT_CAP, prompt_history};
    use crate::state::StatePaths;

    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                dir: tempfile::TempDir::new().expect("temp dir"),
            }
        }

        fn paths(&self) -> StatePaths {
            StatePaths {
                root: self.dir.path().join("state"),
                sessions: self.dir.path().join("state/sessions"),
                usage: self.dir.path().join("state/usage"),
            }
        }

        fn project(&self, name: &str) -> PathBuf {
            let project = self.dir.path().join(name);
            std::fs::create_dir_all(&project).expect("project dir");

            project
        }

        /// Write a journal of `(role, text)` messages and return its id.
        fn journal(
            &self,
            paths: &StatePaths,
            id: &str,
            root: &Path,
            messages: &[(&str, &str)],
        ) -> String {
            let mut body = format!(
                "{}\n",
                serde_json::json!({
                    "v": 1,
                    "at": 1_000,
                    "kind": "header",
                    "session_id": id,
                    "project_root": root.display().to_string(),
                    "created_at": 1_000,
                    "model": "vendor/model",
                    "mode": "coding",
                })
            );

            for (offset, (role, text)) in messages.iter().enumerate() {
                let mut message = serde_json::json!({
                    "role": role,
                    "content": [{ "kind": "text", "text": text }],
                });
                if *role == "user" && text.starts_with("<skill name=") {
                    message["skill_invocation"] =
                        serde_json::json!({ "name": "review", "value": null });
                }
                body.push_str(&format!(
                    "{}\n",
                    serde_json::json!({
                        "v": 1,
                        "at": 1_000 + offset as u64,
                        "kind": "message",
                        "message": message,
                    })
                ));
            }

            std::fs::create_dir_all(paths.session_dir(id)).expect("session dir");
            std::fs::write(paths.journal_path(id), body).expect("journal");

            id.to_owned()
        }
    }

    #[test]
    fn prompt_history_is_newest_first_and_skips_notices_and_skill_wrappers() {
        let fixture = Fixture::new();
        let paths = fixture.paths();
        let project = fixture.project("mine");

        fixture.journal(
            &paths,
            "session-a",
            &project,
            &[
                ("user", "first prompt"),
                ("assistant", "reply"),
                ("user", "<agent_notice agent=\"a1\">done</agent_notice>"),
                ("user", "<process_notice id=\"p1\">exit 0</process_notice>"),
                ("user", "<skill name=\"review\">body</skill>"),
                ("user", "second prompt"),
            ],
        );

        assert_eq!(
            prompt_history(&paths, &project, None),
            vec!["second prompt".to_owned(), "first prompt".to_owned()]
        );
    }

    #[test]
    fn prompt_history_excludes_other_projects_and_the_current_session() {
        let fixture = Fixture::new();
        let paths = fixture.paths();
        let mine = fixture.project("mine");
        let other = fixture.project("other");

        fixture.journal(&paths, "session-a", &mine, &[("user", "mine one")]);
        fixture.journal(&paths, "session-b", &other, &[("user", "other one")]);
        fixture.journal(&paths, "session-c", &mine, &[("user", "mine two")]);

        let history = prompt_history(&paths, &mine, None);

        assert!(history.contains(&"mine one".to_owned()), "{history:?}");
        assert!(history.contains(&"mine two".to_owned()), "{history:?}");
        assert!(!history.contains(&"other one".to_owned()), "{history:?}");

        let without_current = prompt_history(&paths, &mine, Some("session-a"));

        assert!(
            !without_current.contains(&"mine one".to_owned()),
            "{without_current:?}"
        );
        assert!(
            without_current.contains(&"mine two".to_owned()),
            "{without_current:?}"
        );
    }

    #[test]
    fn prompt_history_counts_distinct_prompts_toward_the_cap() {
        let fixture = Fixture::new();
        let paths = fixture.paths();
        let project = fixture.project("mine");
        let messages = (0..300)
            .map(|index| ("user".to_owned(), format!("prompt {index}")))
            .collect::<Vec<_>>();
        let borrowed = messages
            .iter()
            .map(|(role, text)| (role.as_str(), text.as_str()))
            .collect::<Vec<_>>();

        fixture.journal(&paths, "session-a", &project, &borrowed);

        std::fs::File::open(paths.journal_path("session-a"))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        fixture.journal(
            &paths,
            "session-b",
            &project,
            &[("user", "prompt 298"); HISTORY_PROMPT_CAP],
        );

        let history = prompt_history(&paths, &project, None);

        assert_eq!(history.len(), HISTORY_PROMPT_CAP);
        assert_eq!(&history[..3], &["prompt 298", "prompt 299", "prompt 297"]);
        assert_eq!(
            history
                .iter()
                .filter(|prompt| prompt.as_str() == "prompt 298")
                .count(),
            1
        );
    }

    #[test]
    fn prompt_history_skips_a_malformed_line_without_failing() {
        let fixture = Fixture::new();
        let paths = fixture.paths();
        let project = fixture.project("mine");

        fixture.journal(
            &paths,
            "session-a",
            &project,
            &[("user", "before"), ("user", "after")],
        );

        // Cut a record in half in the middle of the file, as a crash can.
        let path = paths.journal_path("session-a");
        let body = std::fs::read_to_string(&path).expect("journal");
        let lines = body.lines().collect::<Vec<_>>();
        let mut damaged = lines[0].to_owned();
        damaged.push('\n');
        damaged.push_str("{\"v\":1,\"kind\":\"message\",\"messa\n");

        for line in &lines[1..] {
            damaged.push_str(line);
            damaged.push('\n');
        }

        std::fs::write(&path, damaged).expect("damaged journal");

        assert_eq!(
            prompt_history(&paths, &project, None),
            vec!["after".to_owned(), "before".to_owned()]
        );
    }

    #[test]
    fn prompt_history_forgets_prompts_a_rewind_dropped() {
        let fixture = Fixture::new();
        let paths = fixture.paths();
        let project = fixture.project("mine");
        let mut lines = [
            serde_json::json!({
                "v": 1,
                "at": 1,
                "kind": "header",
                "session_id": "session-a",
                "project_root": project.display().to_string(),
                "created_at": 1,
                "model": null,
                "mode": "coding",
            })
            .to_string(),
            serde_json::json!({
                "v": 1,
                "at": 2,
                "kind": "message",
                "message": {
                    "role": "user",
                    "content": [{ "kind": "text", "text": "kept" }],
                },
            })
            .to_string(),
            serde_json::json!({
                "v": 1,
                "at": 3,
                "kind": "message",
                "message": {
                    "role": "assistant",
                    "content": [{ "kind": "text", "text": "reply" }],
                },
            })
            .to_string(),
            serde_json::json!({
                "v": 1,
                "at": 4,
                "kind": "message",
                "message": {
                    "role": "user",
                    "content": [{ "kind": "text", "text": "dropped" }],
                },
            })
            .to_string(),
            serde_json::json!({
                "v": 1,
                "at": 5,
                "kind": "rewind",
                "user_index": 1,
                "keep_messages": 1,
                "keep_conversation": 1,
                "prompt": "dropped",
            })
            .to_string(),
            serde_json::json!({
                "v": 1,
                "at": 6,
                "kind": "message",
                "message": {
                    "role": "user",
                    "content": [{ "kind": "text", "text": "replacement" }],
                },
            })
            .to_string(),
        ];

        std::fs::create_dir_all(paths.session_dir("session-a")).expect("session dir");
        std::fs::write(
            paths.journal_path("session-a"),
            format!("{}\n", lines.join("\n")),
        )
        .expect("journal");

        assert_eq!(
            prompt_history(&paths, &project, None),
            vec!["replacement".to_owned(), "kept".to_owned()]
        );

        // The byte cap falls exactly before the rewind, then inside a record.
        let prefix_len = lines[..4].join("\n").len() + 1;
        lines[3].push_str(&" ".repeat(super::HISTORY_JOURNAL_BYTES as usize - prefix_len));
        for padding in ["", " "] {
            lines[3].push_str(padding);
            std::fs::write(
                paths.journal_path("session-a"),
                format!("{}\n", lines.join("\n")),
            )
            .unwrap();
            assert!(prompt_history(&paths, &project, None).is_empty());
        }
    }
}
