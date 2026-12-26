//! Characterization tests for the journal readers.
//!
//! Resume, session listing, recall, and prompt history all read the same JSONL
//! journal, but each keeps its own recovery policy and its own idea of which
//! user messages count as prompts. These tables pin the observable behavior of
//! every reader against one journal body, so shared framing and classification
//! cannot quietly change one consumer while another stays as it was.

use std::path::{Path, PathBuf};

use dx_tools::recall::{RecallReport, RecallRequest, RecallScope, SessionRecall};

use crate::history::prompt_history;
use crate::recall::{JournalRecall, RecallLimits};
use crate::session::{SessionError, SessionId, has_prompt, load_read_only, summaries};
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

    fn project(&self) -> PathBuf {
        let project = self.dir.path().join("project");

        std::fs::create_dir_all(&project).expect("project dir");

        project
    }

    fn write(&self, paths: &StatePaths, id: &str, body: &str) {
        std::fs::create_dir_all(paths.session_dir(id)).expect("session dir");
        std::fs::write(paths.journal_path(id), body).expect("journal");
    }
}

fn header(id: &str, root: &Path) -> String {
    format!(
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
    )
}

fn record(at: u64, role: &str, text: &str) -> String {
    format!(
        "{}\n",
        serde_json::json!({
            "v": 1,
            "at": at,
            "kind": "message",
            "message": {
                "role": role,
                "content": [{ "kind": "text", "text": text }],
            },
        })
    )
}

fn listed_titles(paths: &StatePaths) -> Vec<String> {
    summaries(paths)
        .into_iter()
        .map(|listing| listing.title)
        .collect()
}

fn recall(paths: &StatePaths, project_root: &Path) -> RecallReport {
    JournalRecall::new(paths.clone(), RecallLimits::default())
        .search(&RecallRequest {
            query: "needle".to_owned(),
            scope: RecallScope::Project,
            limit: 6,
            project_root: project_root.to_path_buf(),
            current_session: None,
        })
        .expect("search")
}

struct Case {
    /// Write the journal and return what each reader should make of it.
    fixture: Fixture,
    paths: StatePaths,
    project: PathBuf,
}

impl Case {
    fn new() -> Self {
        let fixture = Fixture::new();
        let paths = fixture.paths();
        let project = fixture.project();

        Self {
            fixture,
            paths,
            project,
        }
    }

    fn id(&self) -> SessionId {
        SessionId::parse("session-a").expect("session id")
    }

    fn write(&self, body: &str) {
        self.fixture.write(&self.paths, self.id().as_str(), body);
    }
}

/// How the readers treat one journaled user message holding `text`.
struct PromptCase {
    name: &'static str,
    role: &'static str,
    text: &'static str,
    /// Whether resume finds a prompt in the loaded conversation.
    resume_prompt: bool,
    /// The title the session listing derives, or `None` when it skips the
    /// session.
    listed_title: Option<&'static str>,
    history: &'static [&'static str],
    recall_hits: usize,
    recall_title: Option<&'static str>,
}

#[test]
fn each_reader_decides_for_itself_whether_a_message_is_a_prompt() {
    let cases = [
        PromptCase {
            name: "typed prompt",
            role: "user",
            text: "find the needle",
            resume_prompt: true,
            listed_title: Some("find the needle"),
            history: &["find the needle"],
            recall_hits: 2,
            recall_title: Some("find the needle"),
        },
        PromptCase {
            name: "loaded skill wrapper",
            role: "user",
            text: "<skill name=\"review\">\ncheck the needle\n</skill>",
            resume_prompt: false,
            listed_title: None,
            history: &[],
            recall_hits: 0,
            recall_title: None,
        },
        PromptCase {
            name: "child agent notice",
            role: "user",
            text: "<agent_notice agent=\"a1\" status=\"completed\">\nfound the needle\n</agent_notice>",
            resume_prompt: true,
            listed_title: Some("<agent_notice agent=\"a1\" status=\"completed\">"),
            history: &[],
            recall_hits: 2,
            recall_title: Some("<agent_notice agent=\"a1\" status=\"completed\">"),
        },
        PromptCase {
            name: "process notice",
            role: "user",
            text: "<process_notice id=\"p1\" state=\"exited\" code=\"0\">\nneedle done\n</process_notice>",
            resume_prompt: true,
            listed_title: Some("<process_notice id=\"p1\" state=\"exited\" code=\"0\">"),
            history: &[],
            recall_hits: 2,
            recall_title: Some("<process_notice id=\"p1\" state=\"exited\" code=\"0\">"),
        },
        PromptCase {
            name: "blank text",
            role: "user",
            text: "   \n\t",
            resume_prompt: false,
            listed_title: None,
            history: &[],
            recall_hits: 0,
            recall_title: None,
        },
        PromptCase {
            name: "system text",
            role: "system",
            text: "find the needle",
            resume_prompt: false,
            listed_title: None,
            history: &[],
            recall_hits: 0,
            recall_title: None,
        },
    ];

    for case in cases {
        let case_fixture = Case::new();
        let user_record = if case.name == "loaded skill wrapper" {
            format!(
                "{}\n",
                serde_json::json!({
                    "v": 1,
                    "at": 1_001,
                    "kind": "message",
                    "message": {
                        "role": case.role,
                        "content": [{ "kind": "text", "text": case.text }],
                        "skill_invocation": { "name": "review", "value": null },
                    },
                })
            )
        } else {
            record(1_001, case.role, case.text)
        };

        case_fixture.write(&format!(
            "{}{}{}",
            header(case_fixture.id().as_str(), &case_fixture.project),
            user_record,
            record(1_002, "assistant", "the needle is fine"),
        ));

        let loaded = load_read_only(&case_fixture.paths, &case_fixture.id())
            .unwrap_or_else(|error| panic!("{}: resume failed: {error}", case.name));

        assert_eq!(
            has_prompt(&loaded.conversation),
            case.resume_prompt,
            "{}: resume",
            case.name
        );

        let listed = listed_titles(&case_fixture.paths);

        match case.listed_title {
            Some(title) => {
                assert_eq!(listed, vec![title.to_owned()], "{}: listing", case.name)
            }
            None => assert!(listed.is_empty(), "{}: listing {listed:?}", case.name),
        }

        assert_eq!(
            prompt_history(&case_fixture.paths, &case_fixture.project, None),
            case.history,
            "{}: history",
            case.name
        );

        let report = recall(&case_fixture.paths, &case_fixture.project);

        assert_eq!(
            report.hits.len(),
            case.recall_hits,
            "{}: recall {report:?}",
            case.name
        );
        assert_eq!(
            report.hits.first().map(|hit| hit.title.as_str()),
            case.recall_title,
            "{}: recall title {report:?}",
            case.name
        );
    }
}

/// How the readers recover from a damaged journal.
struct DamageCase {
    name: &'static str,
    body: String,
    /// `Some` when resume accepts the journal, holding whether it finds a
    /// prompt; `None` when resume rejects it as corrupt.
    resume: Option<bool>,
    /// The line resume reports for a corrupt journal.
    corrupt_line: Option<usize>,
    listed: bool,
    history: &'static [&'static str],
    recall_hits: usize,
}

#[test]
fn each_reader_recovers_from_a_damaged_journal_by_its_own_policy() {
    let fixture = Fixture::new();
    let project = fixture.project();
    let id = "session-a";
    let header_line = header(id, &project);
    let prompt = record(1_001, "user", "find the needle");
    let reply = record(1_002, "assistant", "the needle is fine");
    let clean = format!("{header_line}{prompt}{reply}");
    let unterminated_prompt = prompt.trim_end_matches('\n');

    let cases = [
        DamageCase {
            name: "clean journal",
            body: clean.clone(),
            resume: Some(true),
            corrupt_line: None,
            listed: true,
            history: &["find the needle"],
            recall_hits: 2,
        },
        DamageCase {
            name: "blank line between records",
            body: format!("{header_line}\n{prompt}{reply}"),
            resume: Some(true),
            corrupt_line: None,
            listed: false,
            history: &["find the needle"],
            recall_hits: 2,
        },
        DamageCase {
            name: "unparsable record before the prompt",
            body: format!("{header_line}{{not json}}\n{prompt}{reply}"),
            resume: None,
            corrupt_line: Some(2),
            listed: false,
            history: &["find the needle"],
            recall_hits: 2,
        },
        DamageCase {
            name: "unparsable record after the prompt",
            body: format!("{clean}{{not json}}\n"),
            resume: None,
            corrupt_line: Some(4),
            listed: true,
            history: &["find the needle"],
            recall_hits: 2,
        },
        DamageCase {
            name: "torn record at the end",
            body: format!(
                "{header_line}{prompt}{reply}{{\"v\":1,\"kind\":\"message\",\"message\":{{\"role\":\"user\""
            ),
            resume: None,
            corrupt_line: Some(4),
            listed: true,
            history: &["find the needle"],
            recall_hits: 2,
        },
        DamageCase {
            name: "final prompt without a newline",
            body: format!("{header_line}{unterminated_prompt}"),
            resume: Some(true),
            corrupt_line: None,
            listed: false,
            history: &[],
            recall_hits: 0,
        },
    ];

    for case in cases {
        let fixture = Fixture::new();
        let paths = fixture.paths();
        let id = SessionId::parse(id).expect("session id");

        fixture.write(&paths, id.as_str(), &case.body);

        let loaded = load_read_only(&paths, &id);

        match (case.resume, loaded) {
            (None, Err(SessionError::Corrupt { line, .. })) => {
                assert_eq!(Some(line), case.corrupt_line, "{}: corrupt line", case.name)
            }
            (Some(prompt), Ok(loaded)) => {
                assert_eq!(
                    has_prompt(&loaded.conversation),
                    prompt,
                    "{}: resume",
                    case.name
                );
            }
            (expected, actual) => panic!(
                "{}: expected resume {expected:?}, got {:?}",
                case.name,
                actual.map(|_| ()).map_err(|error| error.to_string())
            ),
        }

        let listed = listed_titles(&paths);

        assert_eq!(
            !listed.is_empty(),
            case.listed,
            "{}: listing {listed:?}",
            case.name
        );

        assert_eq!(
            prompt_history(&paths, &project, None),
            case.history,
            "{}: history",
            case.name
        );

        let report = recall(&paths, &project);

        assert_eq!(
            report.hits.len(),
            case.recall_hits,
            "{}: recall {report:?}",
            case.name
        );
    }
}
