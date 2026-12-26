//! Actor-level behavior: admission, completion and switches through one owner.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use dx_core::agent::{TurnFinish, TurnOutcome};
use dx_core::event::AgentEvent;
use dx_core::message::Role;
use dx_core::policy::Mode;
use dx_openai::test_support::{FakeServer, Reply, RequestRecord, sse_frame};
use futures_util::FutureExt as _;
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, oneshot, watch};

use super::handle::{Prompt, SessionEvents, SessionHandle, TurnTicket, open};
use super::open::{
    Capabilities, IdleWake, OpenOptions, OpenTarget, ResumeRestrictions, Services, SessionError,
};
use super::requests::ProcessDetail;
use super::stream::{EventKind, SessionEvent, SessionTransition};
use super::subscriptions::{AgentsSnapshot, ContextSnapshot, Versioned};
use crate::config::{ConfigPaths, EnvSource, ProjectConfigSnapshot, Settings};
use crate::instructions::Instructions;
use crate::root::{RootInfo, RootSource};
use crate::session::{JournalRecord, SessionId, SessionJournal, load_read_only};
use crate::state::StatePaths;
use crate::trust::ProjectTrust;
use crate::usage::UsageLedger;

const MODEL: &str = "litellm:vendor/model-a";

pub(crate) mod migrated;

/// A scripted server whose chat requests are what tests count and index.
///
/// Runtime startup now owns model discovery, so every server answers the
/// catalog request first and the scripted replies stay chat replies.
struct TestServer {
    inner: FakeServer,
}

impl TestServer {
    async fn start(replies: Vec<Reply>) -> Self {
        Self::start_with_models(replies, &["vendor/model-a"]).await
    }

    async fn start_with_models(replies: Vec<Reply>, models: &[&str]) -> Self {
        let mut scripted = Vec::with_capacity(replies.len() + 1);
        let data: Vec<Value> = models
            .iter()
            .map(|id| json!({ "model_group": id }))
            .collect();
        scripted.push(Reply::json(json!({ "data": data }).to_string()));
        scripted.extend(replies);

        Self {
            inner: FakeServer::start(scripted).await,
        }
    }

    fn base_url(&self) -> String {
        self.inner.base_url()
    }

    fn requests(&self) -> Vec<RequestRecord> {
        self.inner
            .requests()
            .into_iter()
            .filter(|request| !request.path.ends_with("/model_group/info"))
            .collect()
    }

    async fn wait_for_requests(&self, count: usize) {
        self.inner.wait_for_requests(count + 1).await;
    }
}

pub(crate) struct Fixture {
    temp: tempfile::TempDir,
    project: PathBuf,
    other_project: PathBuf,
    pub(crate) paths: StatePaths,
    ledger: Arc<UsageLedger>,
}

impl Fixture {
    pub(crate) fn new() -> Self {
        let temp = tempfile::tempdir().expect("temp dir");
        let project = temp.path().join("project");
        let other_project = temp.path().join("other-project");
        std::fs::create_dir_all(&project).expect("project dir");
        std::fs::create_dir_all(&other_project).expect("other project dir");
        let paths = StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let ledger = Arc::new(UsageLedger::open(&paths));

        Self {
            temp,
            project,
            other_project,
            paths,
            ledger,
        }
    }

    pub(crate) fn settings(&self, base_url: String, mode: Mode) -> Settings {
        let env = EnvSource::Map(BTreeMap::from([
            ("LITELLM_API_KEY".to_owned(), "test-key".to_owned()),
            ("LITELLM_BASE_URL".to_owned(), base_url),
        ]));
        let config_paths = ConfigPaths {
            system: vec![],
            system_dirs: vec![],
            user: self.temp.path().join("user.toml"),
            project: self.project.join("project.toml"),
            explicit: None,
        };
        let mut settings = crate::config::resolve(
            RootInfo {
                path: self.project.clone(),
                source: RootSource::LaunchDir,
            },
            self.project.clone(),
            &config_paths,
            &crate::config::CliOverrides::default(),
            &env,
            false,
            (
                &ProjectConfigSnapshot::load(&config_paths.project).unwrap(),
                ProjectTrust::Restricted,
            ),
        )
        .expect("settings resolve");
        settings.model = Some("litellm:vendor/model-a".to_owned());
        settings.mode = mode;
        settings
    }

    pub(crate) fn options(&self, settings: &Settings, target: OpenTarget) -> OpenOptions {
        self.options_with_wake(settings, target, IdleWake::Automatic)
    }

    fn options_with_wake(
        &self,
        settings: &Settings,
        target: OpenTarget,
        idle_wake: IdleWake,
    ) -> OpenOptions {
        self.options_with_capabilities(
            settings,
            target,
            Capabilities {
                questions: None,
                idle_wake,
                resume: ResumeRestrictions::default(),
            },
        )
    }

    fn options_with_capabilities(
        &self,
        settings: &Settings,
        target: OpenTarget,
        capabilities: Capabilities,
    ) -> OpenOptions {
        OpenOptions {
            settings: settings.clone(),
            paths: self.paths.clone(),
            target,
            explicit_model: true,
            explicit_mode: true,
            remember_model: false,
            capabilities,
            services: Services {
                auth_sources: crate::AuthSources::default(),
                catalog: None,
                instructions: Instructions::default(),
            },
        }
    }

    fn journal_bytes(&self, id: &SessionId) -> Vec<u8> {
        std::fs::read(self.paths.journal_path(id.as_str())).expect("journal bytes")
    }

    fn append_torn_tail(&self, id: &SessionId) {
        use std::io::Write as _;

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(self.paths.journal_path(id.as_str()))
            .expect("journal opens for append");
        file.write_all(b"{\"v\":1,\"at\":0,\"record\":{\"kind\":\"mess")
            .expect("torn tail written");
    }

    async fn active_swarm_session(&self, mode: Mode) -> SessionId {
        let journal = SessionJournal::create(
            &self.paths,
            &self.project,
            Some(MODEL.to_owned()),
            mode,
            Default::default(),
            Arc::clone(&self.ledger),
        )
        .await
        .expect("swarm journal");
        let id = journal.id().clone();
        journal
            .append(JournalRecord::SwarmStarted {
                name: "audit".to_owned(),
                task: "audit the parser".to_owned(),
                budget_usd: "5".to_owned(),
                at_ms: 1_000,
            })
            .await
            .unwrap();
        journal.sync().await.unwrap();
        drop(journal);
        id
    }

    fn project_for_wrong_root(&self) -> &Path {
        &self.other_project
    }
}

fn tool_reply(call_id: &str, name: &str, arguments: &Value) -> Reply {
    let call = json!({
        "id": "gen-1",
        "choices": [{ "index": 0, "delta": { "tool_calls": [{
            "index": 0,
            "id": call_id,
            "function": { "name": name, "arguments": arguments.to_string() }
        }] } }]
    });
    let finish = json!({
        "id": "gen-1",
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }]
    });
    let body = format!(
        "{}{}{}",
        sse_frame(&call.to_string()),
        sse_frame(&finish.to_string()),
        sse_frame("[DONE]")
    );

    Reply::sse(vec![body.into_bytes()])
}

fn batch_tool_reply(calls: &[(&str, &str, Value)]) -> Reply {
    let tool_calls: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(index, (id, name, arguments))| {
            json!({
                "index": index,
                "id": id,
                "function": { "name": name, "arguments": arguments.to_string() }
            })
        })
        .collect();
    let call = json!({
        "id": "gen-1",
        "choices": [{ "index": 0, "delta": { "tool_calls": tool_calls } }]
    });
    let finish = json!({
        "id": "gen-1",
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }]
    });
    let body = format!(
        "{}{}{}",
        sse_frame(&call.to_string()),
        sse_frame(&finish.to_string()),
        sse_frame("[DONE]")
    );

    Reply::sse(vec![body.into_bytes()])
}

fn text_reply(text: &str) -> Reply {
    let delta = json!({
        "id": "gen-1",
        "choices": [{ "index": 0, "delta": { "content": text } }]
    });
    let finish = json!({
        "id": "gen-1",
        "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
    });
    let body = format!(
        "{}{}{}",
        sse_frame(&delta.to_string()),
        sse_frame(&finish.to_string()),
        sse_frame("[DONE]")
    );

    Reply::sse(vec![body.into_bytes()])
}

async fn initial_session_id(events: &mut SessionEvents) -> String {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let record = events.recv().await.expect("event stream stays open");

            if let EventKind::Transition(SessionTransition::SessionChanged { session_id }) =
                record.kind
            {
                return session_id;
            }
        }
    })
    .await
    .expect("the actor publishes its initial session")
}

async fn initial_empty_history(events: &mut SessionEvents) {
    let record = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("initial history record arrives")
        .expect("event stream stays open");
    assert!(
        matches!(
            record.kind,
            EventKind::Transition(SessionTransition::HistoryRestored { ref entries })
                if entries.is_empty()
        ),
        "a fresh empty session publishes the same empty history transition as a resume"
    );
}

async fn collect_turn(
    ticket: TurnTicket,
    events: &mut SessionEvents,
    received: &mut Vec<SessionEvent>,
) -> Result<TurnOutcome, SessionError> {
    let id = ticket.id();
    let finish = ticket.finish();
    tokio::pin!(finish);
    let mut result = None;
    let mut finished_event = false;

    tokio::time::timeout(Duration::from_secs(10), async {
        while result.is_none() || !finished_event {
            tokio::select! {
                settled = &mut finish, if result.is_none() => {
                    result = Some(settled);
                }
                record = events.recv(), if !finished_event => {
                    let record = record.expect("event stream stays open");
                    let done = record.turn == Some(id)
                        && matches!(
                            &record.kind,
                            EventKind::Agent { event, .. }
                                if matches!(event.as_ref(), AgentEvent::TurnFinished { .. })
                        );

                    received.push(record);

                    if done {
                        finished_event = true;
                    }
                }
            }
        }
    })
    .await
    .expect("the turn settles");

    result.expect("the ticket settles")
}

fn count_content(body: &Value, text: &str) -> usize {
    body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|message| message["content"] == json!(text))
        .count()
}

fn journal_message_count(path: &Path, text: &str) -> usize {
    let contents = std::fs::read_to_string(path).expect("journal text");
    let mut count = 0;

    for (index, line) in contents.lines().enumerate() {
        let value: Value = serde_json::from_str(line)
            .unwrap_or_else(|error| panic!("journal line {} is malformed: {error}", index + 1));
        let record: JournalRecord = serde_json::from_value(value).unwrap_or_else(|error| {
            panic!("journal line {} is not a known record: {error}", index + 1)
        });

        if let JournalRecord::Message { message, .. } = record
            && message.text() == text
        {
            count += 1;
        }
    }

    count
}

#[tokio::test]
async fn two_turns() {
    let server =
        TestServer::start(vec![text_reply("first reply"), text_reply("second reply")]).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let id = initial_session_id(&mut events).await;

    let first = handle
        .submit(Prompt::new("first prompt"))
        .await
        .expect("first admission");
    let first_id = first.id();
    let mut received = Vec::new();
    let first_outcome = collect_turn(first, &mut events, &mut received)
        .await
        .expect("first turn completes");
    assert_eq!(first_outcome.finish, TurnFinish::Stop);

    let second = handle
        .submit(Prompt::new("second prompt"))
        .await
        .expect("second admission");
    assert_ne!(first_id, second.id(), "tickets carry distinct turn ids");
    assert!(
        second.id().value() > first_id.value(),
        "turn ids increase monotonically"
    );
    let second_outcome = collect_turn(second, &mut events, &mut received)
        .await
        .expect("second turn completes");
    assert_eq!(second_outcome.finish, TurnFinish::Stop);

    let requests = server.requests();
    assert_eq!(
        requests.len(),
        2,
        "one provider request per simple prompt: {requests:?}"
    );
    assert_eq!(count_content(&requests[0].body, "first prompt"), 1);
    assert_eq!(count_content(&requests[0].body, "second prompt"), 0);
    assert_eq!(
        count_content(&requests[1].body, "first prompt"),
        1,
        "prior context is present once"
    );
    assert_eq!(
        count_content(&requests[1].body, "first reply"),
        1,
        "prior reply is present once"
    );
    assert_eq!(count_content(&requests[1].body, "second prompt"), 1);

    let session_id = SessionId::parse(&id).expect("session id");
    let loaded = load_read_only(&fixture.paths, &session_id).expect("journal reads");
    let messages = loaded.conversation.messages();
    assert_eq!(
        messages
            .iter()
            .filter(|message| message.role == Role::User && message.text() == "first prompt")
            .count(),
        1,
        "the first prompt is journaled once"
    );
    assert_eq!(
        messages
            .iter()
            .filter(|message| message.role == Role::Assistant && message.text() == "first reply")
            .count(),
        1,
        "the first reply is journaled once"
    );
    assert_eq!(
        messages
            .iter()
            .filter(|message| message.role == Role::User && message.text() == "second prompt")
            .count(),
        1
    );
    let journal = fixture.paths.journal_path(&id);
    assert_eq!(
        journal_message_count(&journal, "first prompt"),
        1,
        "no double journal append"
    );
    assert_eq!(journal_message_count(&journal, "second prompt"), 1);
}

#[tokio::test]
async fn completion_beats_simultaneous_submit() {
    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        text_reply("first reply").with_gate(Arc::clone(&gate)),
        text_reply("second reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let id = initial_session_id(&mut events).await;

    let first = handle
        .submit(Prompt::new("first prompt"))
        .await
        .expect("first admission");
    let first_id = first.id();
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(1))
        .await
        .expect("first request arrives");

    // Release completion and submit the next prompt in one poll. Whichever the
    // actor observes first, the finished turn wins and the prompt runs once in
    // the next turn.
    let second = handle.submit(Prompt::new("second prompt"));
    let (second_result, ()) = tokio::join!(second, async {
        gate.notify_one();
    });
    let second = second_result.expect("second admission");
    assert_ne!(first_id, second.id());

    let mut received = Vec::new();
    let first_outcome = collect_turn(first, &mut events, &mut received)
        .await
        .expect("first turn completes");
    assert_eq!(
        first_outcome.finish,
        TurnFinish::Stop,
        "the finished turn wins over the simultaneous submission"
    );
    let second_outcome = collect_turn(second, &mut events, &mut received)
        .await
        .expect("second turn completes");
    assert_eq!(second_outcome.finish, TurnFinish::Stop);

    let requests = server.requests();
    assert_eq!(
        requests.len(),
        2,
        "the queued prompt runs exactly once in the next turn: {requests:?}"
    );
    assert_eq!(count_content(&requests[1].body, "first prompt"), 1);
    assert_eq!(count_content(&requests[1].body, "second prompt"), 1);

    let session_id = SessionId::parse(&id).expect("session id");
    let loaded = load_read_only(&fixture.paths, &session_id).expect("journal reads");
    let messages = loaded.conversation.messages();
    assert_eq!(
        messages
            .iter()
            .filter(|message| message.role == Role::User && message.text() == "second prompt")
            .count(),
        1,
        "the queued prompt is committed once"
    );
    let journal = fixture.paths.journal_path(&id);
    assert_eq!(journal_message_count(&journal, "first prompt"), 1);
    assert_eq!(journal_message_count(&journal, "second prompt"), 1);
}

#[tokio::test]
async fn failed_resume_keeps_owner() {
    let server = TestServer::start(vec![text_reply("owner reply")]).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Plan);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let owner_id = initial_session_id(&mut events).await;

    // A coding swarm cannot be resumed into the owner's plan session: its mode
    // is locked, so the switch must fail without mutating either session.
    let (bad_id, before_bad) = {
        let journal = SessionJournal::create(
            &fixture.paths,
            &fixture.project,
            Some(MODEL.to_owned()),
            Mode::Coding,
            Default::default(),
            Arc::clone(&fixture.ledger),
        )
        .await
        .expect("candidate journal");
        let id = journal.id().clone();
        journal
            .append(JournalRecord::SwarmStarted {
                name: "audit".to_owned(),
                task: "audit the parser".to_owned(),
                budget_usd: "5".to_owned(),
                at_ms: 1_000,
            })
            .await
            .unwrap();
        journal.sync().await.unwrap();
        let bytes = fixture.journal_bytes(&id);
        drop(journal);
        (id, bytes)
    };

    let error = handle
        .resume(bad_id.clone())
        .await
        .expect_err("a locked mode refuses the switch");
    assert!(
        matches!(error, SessionError::Locked(_)),
        "unexpected error: {error}"
    );
    assert!(
        error.to_string().contains("mode is locked while swarm")
            && error
                .to_string()
                .contains("cannot resume the session in plan mode"),
        "{error}"
    );
    assert_eq!(
        fixture.journal_bytes(&bad_id),
        before_bad,
        "a failed switch does not mutate the candidate"
    );

    let ticket = handle
        .submit(Prompt::new("owner still works"))
        .await
        .expect("the original session still accepts prompts");
    let mut received = Vec::new();
    let outcome = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("the original session still completes turns");
    assert_eq!(outcome.finish, TurnFinish::Stop);

    let requests = server.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(count_content(&requests[0].body, "owner still works"), 1);
    assert_eq!(
        count_content(&requests[0].body, "audit the parser"),
        0,
        "the failed switch did not leak into the owner"
    );

    let owner = SessionId::parse(&owner_id).expect("owner id");
    let loaded = load_read_only(&fixture.paths, &owner).expect("owner journal reads");
    let messages = loaded.conversation.messages();
    assert_eq!(
        messages
            .iter()
            .filter(|message| message.role == Role::User && message.text() == "owner still works")
            .count(),
        1,
        "the owner prompt is not double-appended"
    );
    assert_eq!(
        fixture.journal_bytes(&bad_id),
        before_bad,
        "the failed candidate remains untouched after the owner keeps working"
    );
}

#[tokio::test]
async fn resume_rejects_locked_or_wrong_root() {
    let server = TestServer::start(vec![text_reply("owner reply")]).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let owner_id = initial_session_id(&mut events).await;

    let locked_id = SessionJournal::create(
        &fixture.paths,
        &fixture.project,
        Some(MODEL.to_owned()),
        Mode::Coding,
        Default::default(),
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("locked candidate")
    .id()
    .clone();

    // Keep the candidate's writer lock alive for the whole attempt.
    let held = SessionJournal::open(
        &fixture.paths,
        &locked_id,
        &fixture.project,
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("the candidate is locked by its current writer")
    .0;
    let error = handle
        .resume(locked_id.clone())
        .await
        .expect_err("a locked journal refuses resume");
    assert!(
        matches!(error, SessionError::Locked(_)),
        "unexpected error: {error}"
    );
    assert!(error.to_string().contains("already open"), "{error}");
    drop(held);

    let wrong_root_id = {
        let journal = SessionJournal::create(
            &fixture.paths,
            fixture.project_for_wrong_root(),
            Some(MODEL.to_owned()),
            Mode::Coding,
            Default::default(),
            Arc::clone(&fixture.ledger),
        )
        .await
        .expect("wrong-root candidate");
        let id = journal.id().clone();
        journal.sync().await.unwrap();
        drop(journal);
        id
    };
    let error = handle
        .resume(wrong_root_id)
        .await
        .expect_err("a journal from another project refuses resume");
    assert!(
        error.to_string().contains("belongs to project"),
        "unexpected error: {error}"
    );
    assert!(
        matches!(
            error,
            SessionError::InvalidInput(_) | SessionError::Storage(_)
        ),
        "unexpected error variant: {error}"
    );

    let ticket = handle
        .submit(Prompt::new("owner still works"))
        .await
        .expect("the original session still accepts prompts");
    let mut received = Vec::new();
    let outcome = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("the original session still completes turns");
    assert_eq!(outcome.finish, TurnFinish::Stop);

    let requests = server.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(count_content(&requests[0].body, "owner still works"), 1);
    let owner = SessionId::parse(&owner_id).expect("owner id");
    let loaded = load_read_only(&fixture.paths, &owner).expect("owner journal reads");
    assert_eq!(
        loaded
            .conversation
            .messages()
            .iter()
            .filter(|message| message.role == Role::User && message.text() == "owner still works")
            .count(),
        1
    );
}

#[tokio::test]
async fn submits_with_capacity_one() {
    let server = TestServer::start(vec![text_reply("capacity reply")]).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 1)
        .await
        .expect("open succeeds");

    // The initial transition fills the capacity-one stream; submission must be
    // acknowledged before any event send requires the caller to drain.
    let ticket = tokio::time::timeout(
        Duration::from_secs(5),
        handle.submit(Prompt::new("capacity prompt")),
    )
    .await
    .expect("admission does not wait on the stream")
    .expect("admission succeeds");
    let mut received = Vec::new();
    let outcome = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("the turn completes once drained");
    assert_eq!(outcome.finish, TurnFinish::Stop);

    let requests = server.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(count_content(&requests[0].body, "capacity prompt"), 1);
}

#[tokio::test]
async fn caller_driven_rejects_active_submit_and_stores_queued_followups() {
    let gate = Arc::new(Notify::new());
    let server =
        TestServer::start(vec![text_reply("first reply").with_gate(Arc::clone(&gate))]).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    ))
    .await
    .expect("open succeeds");
    let session_id = initial_session_id(&mut events).await;

    let first = handle
        .submit(Prompt::new("first prompt"))
        .await
        .expect("first admission");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(1))
        .await
        .expect("first request arrives");

    let error = handle
        .submit(Prompt::new("queued prompt"))
        .await
        .expect_err("caller-driven operation cannot own a queued ticket");
    assert!(
        matches!(&error, SessionError::Busy(message) if message.contains("caller-driven")),
        "unexpected error: {error}"
    );

    handle
        .queue("explicitly queued".to_owned())
        .await
        .expect("queue admission");
    gate.notify_one();

    let mut received = Vec::new();
    let first_outcome = collect_turn(first, &mut events, &mut received)
        .await
        .expect("first turn completes");
    assert_eq!(first_outcome.finish, TurnFinish::Stop);
    assert_eq!(server.requests().len(), 1);
    drop(handle);

    let loaded = load_read_only(&fixture.paths, &SessionId::parse(&session_id).unwrap())
        .expect("journal loads");
    let queued: Vec<_> = loaded
        .queued
        .iter()
        .map(|item| item.text.as_str())
        .collect();
    assert_eq!(
        queued,
        vec!["explicitly queued"],
        "only the deliberate follow-up is durable"
    );
}

#[tokio::test]
async fn watch_subscription_refreshes_and_resume_advances_epoch_once() {
    let server = TestServer::start(vec![text_reply("after resume")]).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _owner_id = initial_session_id(&mut events).await;

    let mut context_rx = handle.watch_context();
    let mut queue_rx = handle.watch_queue();
    let _ = handle.watch_processes();
    let _ = handle.watch_agents();
    let _ = handle.watch_tasks();

    tokio::time::timeout(Duration::from_secs(5), async {
        context_rx
            .wait_for(|snapshot| snapshot.version >= 1)
            .await
            .expect("context snapshot published");
        queue_rx
            .wait_for(|snapshot| snapshot.version >= 1)
            .await
            .expect("queue snapshot published");
    })
    .await
    .expect("first subscription refresh");

    let initial_epoch = context_rx.borrow().epoch;
    let initial_context_version = context_rx.borrow().version;
    assert_eq!(initial_epoch, 1);
    assert_eq!(context_rx.borrow().value.model, "vendor/model-a");
    assert!(queue_rx.borrow().value.items.is_empty());

    let wrong_root_id = {
        let journal = SessionJournal::create(
            &fixture.paths,
            fixture.project_for_wrong_root(),
            Some(MODEL.to_owned()),
            Mode::Coding,
            Default::default(),
            Arc::clone(&fixture.ledger),
        )
        .await
        .expect("wrong-root candidate");
        let id = journal.id().clone();
        journal.sync().await.unwrap();
        drop(journal);
        id
    };
    handle
        .resume(wrong_root_id)
        .await
        .expect_err("wrong root is refused");
    assert_eq!(context_rx.borrow().epoch, initial_epoch);
    assert_eq!(context_rx.borrow().version, initial_context_version);

    let resumed_id = {
        let journal = SessionJournal::create(
            &fixture.paths,
            &fixture.project,
            Some(MODEL.to_owned()),
            Mode::Coding,
            Default::default(),
            Arc::clone(&fixture.ledger),
        )
        .await
        .expect("resume candidate");
        let id = journal.id().clone();
        journal
            .record_user_message("resumed context")
            .await
            .unwrap();
        journal.sync().await.unwrap();
        drop(journal);
        id
    };

    handle
        .resume(resumed_id.clone())
        .await
        .expect("valid resume succeeds");
    tokio::time::timeout(Duration::from_secs(5), async {
        context_rx
            .wait_for(|snapshot| snapshot.epoch == 2)
            .await
            .expect("epoch advances");
        queue_rx
            .wait_for(|snapshot| snapshot.epoch == 2)
            .await
            .expect("queue epoch advances");
    })
    .await
    .expect("resumed snapshots publish");
    assert_eq!(
        context_rx.borrow().value.session_id.as_deref(),
        Some(resumed_id.as_str())
    );
    assert!(context_rx.borrow().version > initial_context_version);

    let mut saw_resumed_event = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !saw_resumed_event {
            let record = events.recv().await.expect("event stream stays open");
            if let EventKind::Transition(SessionTransition::SessionChanged { session_id }) =
                &record.kind
                && session_id == resumed_id.as_str()
            {
                assert_eq!(record.epoch, 2);
                saw_resumed_event = true;
            }
        }
    })
    .await
    .expect("resumed session transition carries epoch two");

    let ticket = handle
        .submit(Prompt::new("after resume"))
        .await
        .expect("prompt after resume");
    let mut received = Vec::new();
    let outcome = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("turn after resume completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);
    let requests = server.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(count_content(&requests[0].body, "resumed context"), 1);
    assert_eq!(count_content(&requests[0].body, "after resume"), 1);
}

#[tokio::test]
async fn startup_resume_mode_refusal_does_not_repair_candidate_tail() {
    let server = TestServer::start(vec![text_reply("unused")]).await;
    let fixture = Fixture::new();
    let candidate = fixture.active_swarm_session(Mode::Coding).await;
    fixture.append_torn_tail(&candidate);
    let before = fixture.journal_bytes(&candidate);

    let settings = fixture.settings(server.base_url(), Mode::Plan);
    let error = open(fixture.options(&settings, OpenTarget::Resume(candidate.clone())))
        .await
        .expect_err("plan startup cannot adopt a coding swarm");
    assert!(
        matches!(error, SessionError::Locked(_)),
        "unexpected error: {error}"
    );
    assert_eq!(
        fixture.journal_bytes(&candidate),
        before,
        "a refused startup resume must not repair the candidate journal"
    );
    assert!(
        server.requests().is_empty(),
        "a refused startup resume must not reach a provider"
    );
}

#[tokio::test]
async fn failed_resume_does_not_repair_candidate_tail() {
    let server = TestServer::start(vec![text_reply("owner still works")]).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Plan);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let candidate = fixture.active_swarm_session(Mode::Coding).await;
    fixture.append_torn_tail(&candidate);
    let before = fixture.journal_bytes(&candidate);

    let error = handle
        .resume(candidate.clone())
        .await
        .expect_err("a locked mode refuses the switch");
    assert!(
        matches!(error, SessionError::Locked(_)),
        "unexpected error: {error}"
    );
    assert_eq!(
        fixture.journal_bytes(&candidate),
        before,
        "a refused switch must not repair the candidate journal"
    );
    assert!(
        server.requests().is_empty(),
        "a refused switch must not reach a provider"
    );
}

#[tokio::test]
async fn refused_active_swarm_startup_resume_is_non_mutating() {
    let server = TestServer::start(Vec::new()).await;
    let fixture = Fixture::new();
    let candidate = fixture.active_swarm_session(Mode::Coding).await;
    fixture.append_torn_tail(&candidate);
    let before = fixture.journal_bytes(&candidate);
    let worktree_root = dx_core::worktree::session_root(&fixture.paths.root, candidate.as_str());

    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let options = fixture.options_with_capabilities(
        &settings,
        OpenTarget::Resume(candidate.clone()),
        Capabilities {
            questions: None,
            idle_wake: IdleWake::Automatic,
            resume: ResumeRestrictions {
                refuse_active_swarm: true,
                refuse_pending_input: false,
            },
        },
    );
    let error = open(options).await.expect_err("active swarm is refused");
    assert!(
        matches!(error, SessionError::Locked(_)),
        "unexpected error: {error}"
    );
    assert!(error.to_string().contains("active swarm"), "{error}");
    assert_eq!(
        fixture.journal_bytes(&candidate),
        before,
        "refusal leaves the repairable journal tail untouched"
    );
    assert!(
        !worktree_root.exists(),
        "refusal must not initialize worktrees for the candidate"
    );
    assert!(
        server.requests().is_empty(),
        "refusal must not make a provider request"
    );
}

#[tokio::test]
async fn refused_active_swarm_handle_resume_leaves_owner_usable() {
    let server = TestServer::start(vec![text_reply("owner still works")]).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options_with_capabilities(
        &settings,
        OpenTarget::New { lazy: true },
        Capabilities {
            questions: None,
            idle_wake: IdleWake::Automatic,
            resume: ResumeRestrictions {
                refuse_active_swarm: true,
                refuse_pending_input: false,
            },
        },
    ))
    .await
    .expect("owner opens");
    let _ = initial_session_id(&mut events).await;

    let candidate = fixture.active_swarm_session(Mode::Coding).await;
    fixture.append_torn_tail(&candidate);
    let before = fixture.journal_bytes(&candidate);
    let worktree_root = dx_core::worktree::session_root(&fixture.paths.root, candidate.as_str());

    let error = handle
        .resume(candidate.clone())
        .await
        .expect_err("active swarm is refused");
    assert!(
        matches!(error, SessionError::Locked(_)),
        "unexpected error: {error}"
    );
    assert!(error.to_string().contains("active swarm"), "{error}");
    assert_eq!(fixture.journal_bytes(&candidate), before);
    assert!(!worktree_root.exists());
    assert!(server.requests().is_empty());

    let ticket = handle
        .submit(Prompt::new("owner still works"))
        .await
        .expect("owner still accepts prompts");
    let mut received = Vec::new();
    let outcome = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("owner turn completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);
    let requests = server.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(count_content(&requests[0].body, "owner still works"), 1);
}

#[tokio::test]
async fn finished_swarm_still_resumes_and_repairs_tail_when_active_swarms_are_refused() {
    let server = TestServer::start(Vec::new()).await;
    let fixture = Fixture::new();
    let candidate = fixture.active_swarm_session(Mode::Coding).await;
    {
        let journal = SessionJournal::open(
            &fixture.paths,
            &candidate,
            &fixture.project,
            Arc::clone(&fixture.ledger),
        )
        .await
        .expect("candidate reopens")
        .0;
        journal
            .append(JournalRecord::SwarmFinished {
                name: "audit".to_owned(),
                spent_usd: "0".to_owned(),
            })
            .await
            .unwrap();
        journal.sync().await.unwrap();
    }
    fixture.append_torn_tail(&candidate);
    let before = fixture.journal_bytes(&candidate);

    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let options = fixture.options_with_capabilities(
        &settings,
        OpenTarget::Resume(candidate.clone()),
        Capabilities {
            questions: None,
            idle_wake: IdleWake::Automatic,
            resume: ResumeRestrictions {
                refuse_active_swarm: true,
                refuse_pending_input: false,
            },
        },
    );
    let (handle, mut events) = open(options).await.expect("finished swarm is resumable");
    assert_eq!(
        initial_session_id(&mut events).await,
        candidate.as_str(),
        "accepted finished swarm opens the resumed session"
    );
    drop(handle);
    let repaired = fixture.journal_bytes(&candidate);
    assert_ne!(repaired, before, "accepted resume repairs the torn tail");
    assert_eq!(repaired.last(), Some(&b'\n'));
    let loaded = load_read_only(&fixture.paths, &candidate).expect("repaired journal loads");
    assert!(
        loaded
            .swarm
            .as_ref()
            .is_some_and(|swarm| !swarm.is_active()),
        "finished swarm remains history"
    );
}

#[tokio::test]
async fn refused_pending_input_resume_is_non_mutating() {
    let server = TestServer::start(Vec::new()).await;
    let fixture = Fixture::new();
    let candidate = {
        let journal = SessionJournal::create(
            &fixture.paths,
            &fixture.project,
            Some(MODEL.to_owned()),
            Mode::Coding,
            Default::default(),
            Arc::clone(&fixture.ledger),
        )
        .await
        .expect("queued candidate");
        let id = journal.id().clone();
        journal
            .queue_add("queued one".to_owned(), "follow up".to_owned())
            .await
            .unwrap();
        journal.sync().await.unwrap();
        drop(journal);
        id
    };
    fixture.append_torn_tail(&candidate);
    let before = fixture.journal_bytes(&candidate);

    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let options = fixture.options_with_capabilities(
        &settings,
        OpenTarget::Resume(candidate.clone()),
        Capabilities {
            questions: None,
            idle_wake: IdleWake::Automatic,
            resume: ResumeRestrictions {
                refuse_active_swarm: false,
                refuse_pending_input: true,
            },
        },
    );
    let error = open(options).await.expect_err("pending input is refused");
    assert!(
        matches!(error, SessionError::Locked(_)),
        "unexpected error: {error}"
    );
    assert!(
        error.to_string().contains("pending queued input"),
        "{error}"
    );
    assert_eq!(fixture.journal_bytes(&candidate), before);
    assert!(server.requests().is_empty());
}

#[test]
fn startup_skill_discovery_does_not_block_a_tokio_worker() {
    use std::sync::mpsc;
    use std::time::Duration;

    let fixture = Fixture::new();
    let root = fixture.temp.path().join("skills");
    let skill = root.join("slow");
    std::fs::create_dir_all(&skill).expect("skill directory");
    std::fs::write(
        skill.join("SKILL.md"),
        "---\ndescription: slow discovery\n---\nuse the slow skill\n",
    )
    .expect("skill document");
    let fifo = skill.join(".dx-skill.toml");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("mkfifo available");
    assert!(status.success(), "mkfifo creates the managed marker");

    let mut settings = fixture.settings("http://127.0.0.1:9".to_owned(), Mode::Coding);
    settings.skill_roots = vec![crate::config::SkillRoot {
        path: root,
        source: crate::config::SkillSource::Extra,
    }];
    let options = fixture.options(&settings, OpenTarget::New { lazy: true });

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("single-worker runtime");

    let (writer_opened, reader_ready) = mpsc::channel();
    let (release_writer, writer_release) = mpsc::channel::<()>();
    let writer = std::thread::spawn(move || {
        use std::fs::OpenOptions;

        let file = OpenOptions::new()
            .write(true)
            .open(&fifo)
            .expect("writer opens the FIFO once a reader arrives");
        let _ = writer_opened.send(());
        let _ = writer_release.recv();
        drop(file);
    });

    let open_task = runtime.spawn(async move { open(options).await });
    tokio::task::block_in_place(|| {
        reader_ready
            .recv_timeout(Duration::from_secs(5))
            .expect("skill discovery opens the FIFO")
    });

    let (pulse_tx, pulse_rx) = mpsc::channel();
    runtime.spawn(async move {
        let _ = pulse_tx.send(());
    });
    let worker_responsive = pulse_rx.recv_timeout(Duration::from_millis(250)).is_ok();

    let _ = release_writer.send(());
    let _ = writer.join();
    let opened = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), open_task)
            .await
            .expect("blocking skill read is released")
            .expect("open task did not panic")
    });

    assert!(
        worker_responsive,
        "skill discovery must run off the Tokio worker thread"
    );
    assert!(
        opened.is_ok(),
        "open succeeds after discovery: {:?}",
        opened.err()
    );
}

#[tokio::test]
async fn mode_journal_failure_leaves_agent_watcher_and_journal_unchanged() {
    let server = TestServer::start(Vec::new()).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: false }))
        .await
        .expect("open succeeds");
    let session_id = SessionId::parse(&initial_session_id(&mut events).await).unwrap();
    let before = fixture.journal_bytes(&session_id);
    let mut context_rx = handle.watch_context();
    tokio::time::timeout(Duration::from_secs(5), async {
        context_rx
            .wait_for(|snapshot| snapshot.version >= 1)
            .await
            .expect("context snapshot");
    })
    .await
    .expect("context publishes");
    assert_eq!(context_rx.borrow().value.mode, Mode::Coding);
    let before_state = handle.observe_state().await.expect("state observed");
    assert_eq!(before_state.session_mode, Mode::Coding);
    assert_eq!(before_state.policy_mode, Mode::Coding);

    handle
        .fail_next_journal_write()
        .await
        .expect("failure injected");
    let word = handle
        .set_mode(Mode::Plan)
        .await
        .expect_err("the journal rejects the mode record");
    assert!(
        word.to_string().contains("cannot record mode"),
        "unexpected error: {word}"
    );

    assert_eq!(fixture.journal_bytes(&session_id), before);
    assert_eq!(
        context_rx.borrow().value.mode,
        Mode::Coding,
        "a failed mode write must not change the watcher"
    );
    let after_state = handle.observe_state().await.expect("state observed");
    assert_eq!(
        after_state, before_state,
        "a failed mode write must not change session or agent policy state"
    );
    let loaded = load_read_only(&fixture.paths, &session_id).expect("journal loads");
    assert_eq!(
        loaded.mode,
        Mode::Coding,
        "reopened journal keeps the old mode"
    );

    // Submit fails on the sealed journal without changing policy; once the
    // owner drops, a fresh actor reading the journal is still in coding mode.
    let _ = handle.submit(Prompt::new("after failed mode")).await;
    assert_eq!(context_rx.borrow().value.mode, Mode::Coding);
    drop(handle);
    drop(events);
    assert_eq!(
        load_read_only(&fixture.paths, &session_id)
            .expect("journal still loads")
            .mode,
        Mode::Coding
    );
}

#[tokio::test]
async fn model_journal_failure_leaves_route_watcher_and_journal_unchanged() {
    let server = TestServer::start(Vec::new()).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: false }))
        .await
        .expect("open succeeds");
    let session_id = SessionId::parse(&initial_session_id(&mut events).await).unwrap();
    let before_bytes = fixture.journal_bytes(&session_id);
    let before_loaded = load_read_only(&fixture.paths, &session_id).expect("journal loads");
    let mut context_rx = handle.watch_context();
    tokio::time::timeout(Duration::from_secs(5), async {
        context_rx
            .wait_for(|snapshot| snapshot.version >= 1)
            .await
            .expect("context snapshot");
    })
    .await
    .expect("context publishes");
    let before_context = context_rx.borrow().value.clone();
    assert_eq!(before_context.model, "vendor/model-a");
    assert_eq!(before_context.route.as_deref(), Some("litellm"));
    let before_state = handle.observe_state().await.expect("state observed");

    handle
        .fail_next_journal_write()
        .await
        .expect("failure injected");
    let pin = crate::model_select::ModelPin::parse("litellm:vendor/model-b").unwrap();
    let error = handle
        .set_model(pin)
        .await
        .expect_err("the journal rejects the model record");
    assert!(
        error.to_string().contains("cannot record model"),
        "unexpected error: {error}"
    );

    assert_eq!(fixture.journal_bytes(&session_id), before_bytes);
    assert_eq!(
        context_rx.borrow().value,
        before_context,
        "a failed model write must not change the selected model, route or effort"
    );
    let after_state = handle.observe_state().await.expect("state observed");
    assert_eq!(
        after_state, before_state,
        "a failed model write must not change the agent route, profile or effort"
    );
    let loaded = load_read_only(&fixture.paths, &session_id).expect("journal loads");
    assert_eq!(loaded.model, before_loaded.model);
    assert_eq!(loaded.provider, before_loaded.provider);
    assert_eq!(loaded.mode, before_loaded.mode);
    assert_eq!(loaded.reasoning_effort, before_loaded.reasoning_effort);
}

#[tokio::test]
async fn late_steering_is_persisted_before_ticket_settles() {
    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        Reply::status(400, r#"{"error":{"message":"bad request"}}"#).with_gate(Arc::clone(&gate)),
    ])
    .await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    ))
    .await
    .expect("open succeeds");
    let session_id = SessionId::parse(&initial_session_id(&mut events).await).unwrap();

    let first = handle
        .submit(Prompt::new("first prompt"))
        .await
        .expect("first admission");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(1))
        .await
        .expect("first request arrives");
    handle
        .steer("late follow-up".to_owned())
        .await
        .expect("late steering accepted");
    gate.notify_one();

    let mut received = Vec::new();
    let outcome = collect_turn(first, &mut events, &mut received)
        .await
        .expect_err("the gated provider reply fails the turn before steering is consumed");
    assert!(outcome.to_string().contains("bad request"), "{outcome}");

    let loaded = load_read_only(&fixture.paths, &session_id).expect("journal reloads");
    assert_eq!(
        loaded
            .queued
            .iter()
            .map(|item| item.text.as_str())
            .collect::<Vec<_>>(),
        vec!["late follow-up"],
        "late steering is durably queued before the ticket resolves"
    );
}

#[tokio::test]
async fn late_steering_write_failure_is_reported_and_pauses_queue() {
    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        Reply::status(400, r#"{"error":{"message":"bad request"}}"#).with_gate(Arc::clone(&gate)),
    ])
    .await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    ))
    .await
    .expect("open succeeds");
    let session_id = SessionId::parse(&initial_session_id(&mut events).await).unwrap();
    let mut queue_rx = handle.watch_queue();

    let first = handle
        .submit(Prompt::new("first prompt"))
        .await
        .expect("first admission");
    let id = first.id();
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(1))
        .await
        .expect("first request arrives");
    handle
        .steer("late follow-up".to_owned())
        .await
        .expect("late steering accepted");
    handle
        .fail_next_journal_write()
        .await
        .expect("failure injected");
    gate.notify_one();

    let finish = first.finish();
    tokio::pin!(finish);
    let mut result = None;
    let mut saw_blocked_error = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while result.is_none() || !saw_blocked_error {
            tokio::select! {
                settled = &mut finish, if result.is_none() => result = Some(settled),
                record = events.recv() => {
                    let record = record.expect("event stream stays open");
                    if record.turn == Some(id)
                        && let EventKind::Agent { event, .. } = &record.kind
                        && matches!(event.as_ref(), AgentEvent::Error { message } if message.contains("Session writes are blocked"))
                    {
                        saw_blocked_error = true;
                    }
                }
            }
        }
    })
    .await
    .expect("settlement failure propagates to the ticket and error stream");

    let error = result
        .expect("ticket settled")
        .expect_err("late-steering settlement failure fails the ticket");
    assert!(
        error.to_string().contains("injected journal write failure"),
        "unexpected error: {error}"
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        queue_rx
            .wait_for(|snapshot| snapshot.value.paused)
            .await
            .expect("queue watcher publishes paused state")
    })
    .await
    .expect("queue pause is published");
    let loaded = load_read_only(&fixture.paths, &session_id).expect("journal loads");
    assert!(
        loaded.queued.is_empty(),
        "a late-steering write that failed is not visible as queued"
    );
}

#[tokio::test]
async fn queue_pause_write_failure_is_reported_on_the_turn_ticket() {
    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        Reply::status(400, r#"{"error":{"message":"bad request"}}"#).with_gate(Arc::clone(&gate)),
    ])
    .await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::Automatic,
    ))
    .await
    .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    let mut queue_rx = handle.watch_queue();

    let first = handle
        .submit(Prompt::new("will fail"))
        .await
        .expect("first admission");
    let id = first.id();
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(1))
        .await
        .expect("request arrives");
    let _queued = handle
        .submit(Prompt::new("queued follow-up"))
        .await
        .expect("queued admission");
    handle
        .fail_next_journal_write()
        .await
        .expect("failure injected");
    gate.notify_one();

    let finish = first.finish();
    tokio::pin!(finish);
    let mut result = None;
    let mut saw_blocked_error = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while result.is_none() || !saw_blocked_error {
            tokio::select! {
                settled = &mut finish, if result.is_none() => result = Some(settled),
                record = events.recv() => {
                    let record = record.expect("event stream stays open");
                    if record.turn == Some(id)
                        && let EventKind::Agent { event, .. } = &record.kind
                        && matches!(event.as_ref(), AgentEvent::Error { message } if message.contains("Session writes are blocked"))
                    {
                        saw_blocked_error = true;
                    }
                }
            }
        }
    })
    .await
    .expect("queue pause failure is reported");

    let error = result
        .expect("ticket settled")
        .expect_err("settlement failure fails the ticket");
    assert!(
        error.to_string().contains("injected journal write failure"),
        "unexpected error: {error}"
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        queue_rx
            .wait_for(|snapshot| snapshot.value.paused)
            .await
            .expect("queue watcher publishes paused state")
    })
    .await
    .expect("queue pause is published");
}

#[tokio::test]
async fn mode_is_acknowledged_with_a_capacity_one_stream() {
    let server = TestServer::start(Vec::new()).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 1)
        .await
        .expect("open succeeds");

    // Do not drain the initial transition: the one-slot stream is full while
    // the mode operation settles.
    tokio::time::timeout(Duration::from_secs(5), handle.set_mode(Mode::Plan))
        .await
        .expect("mode acknowledgement waits only on settlement")
        .expect("mode changes");
    assert_eq!(
        handle.observe_state().await.expect("state").session_mode,
        Mode::Plan
    );

    let mut transitions = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while transitions.len() < 3 {
            let record = events.recv().await.expect("stream stays open");
            if let EventKind::Transition(transition) = record.kind {
                transitions.push(transition);
            }
        }
    })
    .await
    .expect("draining releases queued transitions");
    assert!(matches!(
        transitions[0],
        SessionTransition::SessionChanged { .. }
    ));
    assert!(matches!(
        transitions[1],
        SessionTransition::HistoryRestored { ref entries } if entries.is_empty()
    ));
    assert!(matches!(
        transitions[2],
        SessionTransition::ModeChanged { mode: Mode::Plan }
    ));
}

#[tokio::test]
async fn model_is_acknowledged_with_a_capacity_one_stream() {
    let server = TestServer::start(Vec::new()).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 1)
        .await
        .expect("open succeeds");
    let pin = crate::model_select::ModelPin::parse("litellm:vendor/model-b").unwrap();

    tokio::time::timeout(Duration::from_secs(5), handle.set_model(pin))
        .await
        .expect("model acknowledgement waits only on settlement")
        .expect("model changes");
    assert_eq!(
        handle.observe_state().await.expect("state").model,
        "vendor/model-b"
    );

    let mut transitions = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while transitions.len() < 4 {
            let record = events.recv().await.expect("stream stays open");
            if let EventKind::Transition(transition) = record.kind {
                transitions.push(transition);
            }
        }
    })
    .await
    .expect("draining releases queued transitions");
    assert!(matches!(
        transitions[0],
        SessionTransition::SessionChanged { .. }
    ));
    assert!(matches!(
        transitions[1],
        SessionTransition::HistoryRestored { ref entries } if entries.is_empty()
    ));
    assert!(matches!(
        transitions[2],
        SessionTransition::ModelChanged { ref model, .. } if model == "vendor/model-b"
    ));
    assert!(matches!(
        transitions[3],
        SessionTransition::ReasoningEffortChanged { .. }
    ));
}

#[tokio::test]
async fn resume_is_acknowledged_with_a_capacity_one_stream() {
    let server = TestServer::start(Vec::new()).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Plan);
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 1)
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let candidate = SessionJournal::create(
        &fixture.paths,
        &fixture.project,
        Some(MODEL.to_owned()),
        Mode::Plan,
        Default::default(),
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("candidate")
    .id()
    .clone();
    let candidate_id = candidate.to_string();

    tokio::time::timeout(Duration::from_secs(5), handle.resume(candidate))
        .await
        .expect("resume acknowledgement waits only on settlement")
        .expect("resume succeeds");
    assert_eq!(
        handle.observe_state().await.expect("state").session_mode,
        Mode::Plan
    );

    let mut resumed_epoch = None;
    let mut saw_mode = false;
    let mut saw_model = false;
    let mut saw_effort = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while resumed_epoch.is_none() || !saw_mode || !saw_model || !saw_effort {
            let record = events.recv().await.expect("stream stays open");
            match record.kind {
                EventKind::Transition(SessionTransition::SessionChanged { session_id })
                    if session_id == candidate_id =>
                {
                    assert_eq!(record.epoch, 2);
                    resumed_epoch = Some(record.epoch);
                }
                EventKind::Transition(SessionTransition::ModeChanged { .. })
                    if record.epoch == 2 =>
                {
                    saw_mode = true;
                }
                EventKind::Transition(SessionTransition::ModelChanged { .. })
                    if record.epoch == 2 =>
                {
                    saw_model = true;
                }
                EventKind::Transition(SessionTransition::ReasoningEffortChanged { .. })
                    if record.epoch == 2 =>
                {
                    saw_effort = true;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("draining releases restored transitions");
    assert_eq!(resumed_epoch, Some(2));
}

#[tokio::test]
async fn active_queue_admission_is_acknowledged_with_a_full_capacity_one_stream() {
    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![text_reply("reply").with_gate(Arc::clone(&gate))]).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::Automatic,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 1)
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let first = handle
        .submit(Prompt::new("first prompt"))
        .await
        .expect("first admission");
    // Drain the turn's startup events until the provider request is in flight
    // so that the one-slot stream is empty when queueing begins.
    let requests = server.wait_for_requests(1);
    tokio::pin!(requests);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            tokio::select! {
                () = &mut requests => break,
                record = events.recv() => {
                    record.expect("stream stays open");
                }
            }
        }
    })
    .await
    .expect("request arrives");

    tokio::time::timeout(Duration::from_secs(5), handle.queue("one".to_owned()))
        .await
        .expect("first active queue acknowledged")
        .expect("first active queue admitted");
    // The actor publishes the first queue transition before selecting the
    // next command, filling the one-slot stream again. The second active
    // queue admission must still acknowledge before waiting for capacity, and
    // the turn must still be driven when the server reply is released.
    tokio::time::timeout(Duration::from_secs(5), handle.queue("two".to_owned()))
        .await
        .expect("second active queue acknowledged")
        .expect("second active queue admitted");
    gate.notify_one();

    let mut received = Vec::new();
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        collect_turn(first, &mut events, &mut received),
    )
    .await
    .expect("the active turn still settles while a queue transition is pending")
    .expect("turn completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);
}

#[tokio::test]
async fn dropping_controller_drives_active_tool_cancellation_to_settlement() {
    let fixture = Fixture::new();
    let server = TestServer::start(vec![tool_reply(
        "call-1",
        "bash",
        &json!({ "command": "sleep 30", "timeout_ms": 30_000 }),
    )])
    .await;
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 1)
        .await
        .expect("open succeeds");
    let session_id = initial_session_id(&mut events).await;

    let _ticket = tokio::time::timeout(
        Duration::from_secs(5),
        handle.submit(Prompt::new("run the command")),
    )
    .await
    .expect("prompt acknowledged")
    .expect("prompt admitted");

    // Drain startup records until the tool call is in flight. The actor polls
    // the agent before selecting the next command, so by the time the queue
    // commands below are handled the tool dispatch is waiting to be cancelled.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let record = events.recv().await.expect("event stream stays open");
            if matches!(
                record.kind,
                EventKind::Agent { ref event, .. }
                    if matches!(event.as_ref(), AgentEvent::ToolCallStarted { .. })
            ) {
                break;
            }
        }
    })
    .await
    .expect("tool call starts");
    assert!(!server.requests().is_empty());

    // Fill the one-slot stream with active queue transitions, then lose the
    // controller while one of them still waits for capacity.
    tokio::time::timeout(Duration::from_secs(5), handle.queue("one".to_owned()))
        .await
        .expect("first queue acknowledged")
        .expect("first queue admitted");
    tokio::time::timeout(Duration::from_secs(5), handle.queue("two".to_owned()))
        .await
        .expect("second queue acknowledged")
        .expect("second queue admitted");
    drop(handle);

    // Cleanup closes the event stream after settlement; drain until then.
    tokio::time::timeout(Duration::from_secs(10), async {
        while events.recv().await.is_some() {}
    })
    .await
    .expect("controller loss finishes cleanup");

    let journal =
        std::fs::read_to_string(fixture.paths.journal_path(&session_id)).expect("journal contents");
    assert!(
        journal.contains("cancelled while running"),
        "the cancellation must be journaled through agent settlement: {journal}"
    );
}

#[tokio::test]
async fn resume_with_working_members_is_acknowledged_with_a_capacity_one_stream() {
    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        tool_reply(
            "call-1",
            "spawn_agents",
            &json!({ "agents": [{ "prompt": "child task" }] }),
        ),
        text_reply("child reply").with_gate(Arc::clone(&gate)),
    ])
    .await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 1)
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let ticket = tokio::time::timeout(
        Duration::from_secs(5),
        handle.submit(Prompt::new("spawn a child")),
    )
    .await
    .expect("prompt acknowledged")
    .expect("prompt admitted");
    let mut received = Vec::new();
    let _ = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("parent turn completes");
    assert!(
        received.iter().any(|record| matches!(
            &record.kind,
            EventKind::Agent { event, .. }
                if matches!(event.as_ref(), AgentEvent::AgentSpawned { .. })
        )),
        "the child starts"
    );

    let candidate = SessionJournal::create(
        &fixture.paths,
        &fixture.project,
        Some(MODEL.to_owned()),
        Mode::Coding,
        Default::default(),
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("candidate")
    .id()
    .clone();

    tokio::time::timeout(Duration::from_secs(5), handle.resume(candidate))
        .await
        .expect("resume acknowledgement waits only on settlement")
        .expect("resume succeeds");

    let mut saw_pause = false;
    let mut saw_switch = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !saw_pause || !saw_switch {
            let record = events.recv().await.expect("stream stays open");
            match &record.kind {
                EventKind::Agent { event, .. }
                    if matches!(
                        event.as_ref(),
                        AgentEvent::MemberState {
                            status: dx_core::subagent::ChildStatus::Paused,
                            ..
                        }
                    ) =>
                {
                    assert_eq!(
                        record.epoch, 1,
                        "the old member's pause belongs to the session it left"
                    );
                    saw_pause = true;
                }
                EventKind::Transition(SessionTransition::SessionChanged { .. }) => {
                    assert_eq!(record.epoch, 2, "the switch opens the new epoch");
                    saw_switch = true;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("draining releases pause and restored transitions");
    assert!(saw_pause);
    assert!(saw_switch);
}

#[tokio::test]
async fn deferred_mode_change_keeps_its_committed_epoch_across_resume() {
    let server = TestServer::start(Vec::new()).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 1)
        .await
        .expect("open succeeds");
    let _owner = initial_session_id(&mut events).await;

    handle
        .set_mode(Mode::Plan)
        .await
        .expect("first mode change commits");
    handle
        .set_mode(Mode::Coding)
        .await
        .expect("second mode change is acknowledged while the stream is full");

    let candidate = SessionJournal::create(
        &fixture.paths,
        &fixture.project,
        Some(MODEL.to_owned()),
        Mode::Coding,
        Default::default(),
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("candidate")
    .id()
    .clone();
    let candidate_id = candidate.to_string();
    handle
        .resume(candidate)
        .await
        .expect("resume is acknowledged with old records still queued");

    let mut records = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let record = events.recv().await.expect("event stream stays open");
            let switched = matches!(
                &record.kind,
                EventKind::Transition(SessionTransition::SessionChanged { session_id })
                    if session_id == &candidate_id
            );
            records.push(record);
            if switched {
                break;
            }
        }
    })
    .await
    .expect("draining reaches the switch");

    let deferred = records
        .iter()
        .find(|record| {
            matches!(
                record.kind,
                EventKind::Transition(SessionTransition::ModeChanged { mode: Mode::Coding })
                    if record.epoch == 1
            )
        })
        .expect("the deferred old-session mode change carries epoch one");
    let switched = records
        .iter()
        .find(|record| {
            matches!(
                &record.kind,
                EventKind::Transition(SessionTransition::SessionChanged { session_id })
                    if session_id == &candidate_id
            )
        })
        .expect("switch record present");
    assert_eq!(switched.epoch, 2);
    assert!(
        deferred.seq < switched.seq,
        "old session records publish before the restored session"
    );
    drop(handle);
}

#[tokio::test]
async fn queue_admissions_are_bounded_by_the_publication_budget() {
    let server = TestServer::start(Vec::new()).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 1)
        .await
        .expect("open succeeds");
    let _owner = initial_session_id(&mut events).await;

    // The one-slot stream stays full after the first accepted transition.
    let mut accepted = 0;
    let mut busy = None;
    for index in 0..64 {
        match tokio::time::timeout(
            Duration::from_secs(5),
            handle.queue(format!("queued-{index}")),
        )
        .await
        .expect("queue admission responds with a decision")
        {
            Ok(()) => accepted += 1,
            Err(error @ SessionError::Busy(_)) => {
                busy = Some(error);
                break;
            }
            Err(error) => panic!("unexpected queue admission error: {error}"),
        }
    }
    let error = busy.expect("bounded admission rejects further queue operations");
    assert!(
        error.to_string().contains("drain events")
            || error.to_string().contains("backed up")
            || error.to_string().contains("retry"),
        "the rejection explains the bounded admission: {error}"
    );
    assert!(
        accepted <= 40,
        "the publication budget is small and fixed, accepted {accepted}"
    );

    drop(handle);
}

#[tokio::test]
async fn user_announcement_publishes_before_agent_events_with_an_intervening_command() {
    let models = json!({
        "data": [{ "model_group": "vendor/model-a", "max_input_tokens": 123456 }]
    })
    .to_string();
    let server = FakeServer::start(vec![Reply::json(models), text_reply("ordered reply")]).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 1)
        .await
        .expect("open succeeds");
    let mut context = handle.watch_context();
    tokio::time::timeout(Duration::from_secs(5), async {
        context
            .wait_for(|snapshot| snapshot.value.context_limit == Some(123456))
            .await
            .expect("context watcher stays open")
    })
    .await
    .expect("catalog discovery settles before the turn");
    let _owner = initial_session_id(&mut events).await;

    // Fill the one-slot stream with a committed transition while the actor is
    // idle, then submit the prompt without draining.
    handle
        .set_mode(Mode::Plan)
        .await
        .expect("mode change committed");
    let ticket = handle
        .submit(Prompt::new("ordered prompt"))
        .await
        .expect("prompt admitted with a full stream");
    // This command is ready while the user announcement and the agent's own
    // TurnStarted are both waiting for the one-slot stream.
    handle
        .queue("stored follow-up".to_owned())
        .await
        .expect("intervening command handled before the agent runs");

    let mut received = Vec::new();
    let outcome = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("turn settles once drained");
    assert_eq!(outcome.finish, TurnFinish::Stop);

    let announcement = received
        .iter()
        .position(|record| {
            matches!(
                &record.kind,
                EventKind::Agent { event, .. }
                    if matches!(
                        event.as_ref(),
                        AgentEvent::UserMessage { text, .. } if text == "ordered prompt"
                    )
            )
        })
        .expect("the user announcement is published");
    let agent_start = received
        .iter()
        .position(|record| {
            matches!(
                &record.kind,
                EventKind::Agent { event, .. }
                    if matches!(event.as_ref(), AgentEvent::TurnStarted { .. })
            )
        })
        .expect("the agent turn starts");
    assert!(
        announcement < agent_start,
        "the user message must publish before the agent's first event: {:?}",
        received
            .iter()
            .map(|record| (&record.kind, record.seq))
            .collect::<Vec<_>>()
    );
    drop(handle);
}

#[tokio::test]
async fn caller_driven_ticket_runs_when_discovery_settles_behind_stored_followup() {
    let catalog_gate = Arc::new(Notify::new());
    let models = json!({ "data": [{ "model_group": "vendor/model-a" }] }).to_string();
    let server = FakeServer::start(vec![
        Reply::json(models).with_gate(Arc::clone(&catalog_gate)),
        text_reply("ticketed reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let session_id = initial_session_id(&mut events).await;

    handle
        .queue("stored follow-up".to_owned())
        .await
        .expect("stored follow-up admitted");
    let ticket = handle
        .submit(Prompt::new("ticketed prompt"))
        .await
        .expect("ticketed prompt admitted while discovery is gated");

    catalog_gate.notify_one();
    let outcome = tokio::time::timeout(Duration::from_secs(5), ticket.finish())
        .await
        .expect("the explicit ticket settles after discovery")
        .expect("the explicit ticket runs");
    assert_eq!(outcome.finish, TurnFinish::Stop);

    let requests = server.requests();
    let chats = requests
        .iter()
        .filter(|request| !request.path.ends_with("/model_group/info"))
        .collect::<Vec<_>>();
    assert_eq!(chats.len(), 1, "{requests:?}");
    assert_eq!(count_content(&chats[0].body, "ticketed prompt"), 1);
    assert_eq!(count_content(&chats[0].body, "stored follow-up"), 0);

    drop(handle);
    let loaded = load_read_only(&fixture.paths, &SessionId::parse(&session_id).unwrap())
        .expect("journal loads");
    assert_eq!(
        loaded
            .queued
            .iter()
            .map(|item| item.text.as_str())
            .collect::<Vec<_>>(),
        vec!["stored follow-up"],
        "the caller-driven stored follow-up remains queued"
    );
}

#[tokio::test]
async fn discovery_gated_submit_and_steer_preserve_execution_order() {
    let catalog_gate = Arc::new(Notify::new());
    let models = json!({ "data": [{ "model_group": "vendor/model-a" }] }).to_string();
    let server = FakeServer::start(vec![
        Reply::json(models).with_gate(Arc::clone(&catalog_gate)),
        text_reply("first reply"),
        text_reply("second reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let first = handle
        .submit(Prompt::new("first prompt"))
        .await
        .expect("deferred submission admitted");
    handle
        .steer("second prompt".to_owned())
        .await
        .expect("steering admitted through the same discovery gate");
    let chats_before = server
        .requests()
        .into_iter()
        .filter(|request| !request.path.ends_with("/model_group/info"))
        .count();
    assert_eq!(
        chats_before, 0,
        "idle steering must not bypass catalog readiness"
    );

    catalog_gate.notify_one();
    tokio::time::timeout(Duration::from_secs(10), async {
        while server
            .requests()
            .into_iter()
            .filter(|request| !request.path.ends_with("/model_group/info"))
            .count()
            < 2
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("both turns reach the provider");

    let mut turns = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while turns.len() < 2 {
            let record = events.recv().await.expect("event stream stays open");
            if matches!(
                &record.kind,
                EventKind::Agent { event, .. }
                    if matches!(event.as_ref(), AgentEvent::TurnFinished { .. })
            ) {
                turns.push(record.turn.expect("turn-scoped completion"));
            }
        }
    })
    .await
    .expect("both queued turns finish");
    assert!(
        turns[0] < turns[1],
        "turn ids follow execution order: {turns:?}"
    );
    let _ = tokio::time::timeout(Duration::from_secs(5), first.finish())
        .await
        .expect("first ticket settles")
        .expect("first turn completes");

    let requests = server.requests();
    let chats = requests
        .iter()
        .filter(|request| !request.path.ends_with("/model_group/info"))
        .collect::<Vec<_>>();
    assert_eq!(chats.len(), 2, "{requests:?}");
    assert_eq!(count_content(&chats[0].body, "first prompt"), 1);
    assert_eq!(count_content(&chats[0].body, "second prompt"), 0);
    assert_eq!(count_content(&chats[1].body, "first prompt"), 1);
    assert_eq!(count_content(&chats[1].body, "second prompt"), 1);
    drop(handle);
}

#[tokio::test]
async fn discovery_pending_preserves_attachment_validation_and_images() {
    use dx_core::content::ImageInput;

    let catalog_gate = Arc::new(Notify::new());
    let models = json!({ "data": [{ "model_group": "vendor/model-a" }] }).to_string();
    let server = FakeServer::start(vec![
        Reply::json(models).with_gate(Arc::clone(&catalog_gate)),
        text_reply("image reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let image_path = fixture.temp.path().join("pending.png");
    std::fs::write(&image_path, b"\x89PNG\r\n\x1a\nfake").expect("image bytes");
    let image = ImageInput::new("image/png", image_path.clone(), 1, 1, 12);
    let image_id = image_path.display().to_string();
    let candidate = SessionJournal::create(
        &fixture.paths,
        &fixture.project,
        Some(MODEL.to_owned()),
        Mode::Coding,
        Default::default(),
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("candidate journal");
    candidate
        .record_attachment(image)
        .await
        .expect("attachment journaled");
    candidate.sync().await.expect("attachment durable");
    let candidate_id = candidate.id().clone();
    drop(candidate);

    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::Resume(candidate_id)))
        .await
        .expect("resumed session opens");
    let _ = initial_session_id(&mut events).await;

    let stale = handle
        .submit(Prompt::new("stale").with_attachments(vec!["/missing/pending.png".to_owned()]))
        .await;
    assert!(
        matches!(stale, Err(SessionError::InvalidInput(_))),
        "a stale attachment identity is rejected before admission: {stale:?}"
    );
    let duplicate = handle
        .submit(Prompt::new("duplicate").with_attachments(vec![image_id.clone(), image_id.clone()]))
        .await;
    assert!(
        matches!(duplicate, Err(SessionError::InvalidInput(_))),
        "a duplicated attachment identity is rejected before admission: {duplicate:?}"
    );

    let ticket = handle
        .submit(Prompt::new("with image").with_attachments(vec![image_id]))
        .await
        .expect("valid attachment submission admitted during discovery");
    catalog_gate.notify_one();
    let mut received = Vec::new();
    let outcome = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("image turn completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);

    let requests = server.requests();
    let chats = requests
        .iter()
        .filter(|request| !request.path.ends_with("/model_group/info"))
        .collect::<Vec<_>>();
    assert_eq!(chats.len(), 1, "{requests:?}");
    let body = body_text(&chats[0].body);
    assert!(
        body.contains("image_url"),
        "the image reaches the provider: {body}"
    );
    assert!(
        body.contains("with image"),
        "the prompt reaches the provider: {body}"
    );
    assert!(
        !received.iter().any(|record| matches!(
            &record.kind,
            EventKind::Agent { event, .. }
                if matches!(event.as_ref(), AgentEvent::Warning { message } if message.contains("images are back in the draft"))
        )),
        "the preserved attachment must not emit a dropped-image warning"
    );
    drop(handle);
}

#[tokio::test]
async fn aborted_catalog_task_releases_discovery_gate() {
    let catalog_gate = Arc::new(Notify::new());
    let models = json!({ "data": [{ "model_group": "vendor/model-a" }] }).to_string();
    let server = FakeServer::start(vec![
        Reply::json(models).with_gate(Arc::clone(&catalog_gate)),
        text_reply("after aborted discovery"),
    ])
    .await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let ticket = handle
        .submit(Prompt::new("after aborted discovery"))
        .await
        .expect("prompt admitted while discovery is gated");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(1))
        .await
        .expect("catalog request arrives");
    handle
        .abort_catalog_task_for_test()
        .await
        .expect("test aborts catalog task");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(2))
        .await
        .expect("the turn proceeds when the catalog task closes without a result");

    let mut received = Vec::new();
    let outcome = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("turn completes with fallback catalog metadata");
    assert_eq!(outcome.finish, TurnFinish::Stop);
    drop(handle);
}

#[tokio::test]
async fn notice_delivery_failure_fails_every_accepted_queued_ticket() {
    let child_gate = Arc::new(Notify::new());
    let parent_gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        tool_reply(
            "call-1",
            "spawn_agents",
            &json!({ "agents": [{ "prompt": "child task" }] }),
        ),
        text_reply("child reply").with_gate(Arc::clone(&child_gate)),
        text_reply("active reply").with_gate(Arc::clone(&parent_gate)),
    ])
    .await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    settings.agents.wake_on_finish = true;
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    let mut queue_rx = handle.watch_queue();

    let first = handle
        .submit(Prompt::new("spawn a child"))
        .await
        .expect("first prompt admitted");
    let mut received = Vec::new();
    let _ = collect_turn(first, &mut events, &mut received)
        .await
        .expect("first turn completes");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(2))
        .await
        .expect("child request arrives");

    let active = handle
        .submit(Prompt::new("active prompt"))
        .await
        .expect("active prompt admitted");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(3))
        .await
        .expect("active request arrives");
    let first_queued = handle
        .submit(Prompt::new("queued one"))
        .await
        .expect("first queued ticket admitted");
    let second_queued = handle
        .submit(Prompt::new("queued two"))
        .await
        .expect("second queued ticket admitted");

    handle
        .fail_journal_write_containing_for_test("<agent_notice")
        .await
        .expect("selective journal failure armed");
    child_gate.notify_one();
    wait_for_child_finished(&mut events).await;
    parent_gate.notify_one();
    let _ = collect_turn(active, &mut events, &mut received)
        .await
        .expect("active turn completes");

    let first_result = tokio::time::timeout(Duration::from_secs(5), first_queued.finish())
        .await
        .expect("first accepted queued ticket settles");
    assert!(
        first_result.is_err(),
        "the current queued ticket fails: {first_result:?}"
    );
    let second_result = tokio::time::timeout(Duration::from_secs(5), second_queued.finish())
        .await
        .expect("second accepted queued ticket settles");
    assert!(
        second_result.is_err(),
        "every accepted queued ticket fails: {second_result:?}"
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        queue_rx
            .wait_for(|snapshot| snapshot.value.paused)
            .await
            .expect("queue watcher stays open")
    })
    .await
    .expect("queue pause is published");

    let session_id = SessionId::parse(
        &fixture
            .paths
            .sessions
            .read_dir()
            .expect("sessions directory")
            .next()
            .expect("session directory")
            .expect("directory entry")
            .file_name()
            .to_string_lossy(),
    )
    .expect("session id");
    drop(handle);
    let loaded = load_read_only(&fixture.paths, &session_id).expect("journal loads");
    assert_eq!(
        loaded
            .queued
            .iter()
            .map(|item| item.text.as_str())
            .collect::<Vec<_>>(),
        vec!["queued one", "queued two"],
        "the journaled follow-ups remain for recovery"
    );
}

fn bash_on_path() -> String {
    let path = std::env::var("PATH").expect("PATH must be set");

    std::env::split_paths(&path)
        .map(|directory| directory.join("bash"))
        .find(|candidate| candidate.is_file())
        .expect("bash must be on PATH for the MCP test")
        .display()
        .to_string()
}

fn mcp_server_script() -> PathBuf {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../dx-mcp/tests/support/fake_server.sh");

    assert!(path.is_file(), "missing fake MCP server fixture");
    path
}

fn body_text(body: &Value) -> String {
    serde_json::to_string(body).expect("request body serializes")
}

async fn wait_for_pending_notice(handle: &super::handle::SessionHandle) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if handle
                .observe_state()
                .await
                .expect("state observation")
                .has_pending_notice
            {
                return;
            }

            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the child notice reaches the registry");
}

async fn wait_for_child_finished(events: &mut SessionEvents) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let record = events.recv().await.expect("event stream stays open");
            if matches!(
                record.kind,
                EventKind::Agent { ref event, .. }
                    if matches!(event.as_ref(), AgentEvent::AgentFinished { .. })
            ) {
                return;
            }
        }
    })
    .await
    .expect("child finishes");
}

#[tokio::test]
async fn disabled_wake_folds_child_report_into_the_next_explicit_prompt() {
    let server = TestServer::start(vec![
        tool_reply(
            "call-1",
            "spawn_agents",
            &json!({ "agents": [{ "prompt": "child task" }] }),
        ),
        text_reply("child reply"),
        text_reply("follow up reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    settings.agents.wake_on_finish = false;
    let options = fixture.options(&settings, OpenTarget::New { lazy: true });
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let ticket = handle
        .submit(Prompt::new("spawn a child"))
        .await
        .expect("prompt admitted");
    let mut received = Vec::new();
    let _ = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("parent turn completes");
    wait_for_child_finished(&mut events).await;
    wait_for_pending_notice(&handle).await;

    let ticket = handle
        .submit(Prompt::new("follow up"))
        .await
        .expect("follow-up admitted");
    let _ = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("follow-up turn completes");

    let requests = server.requests();
    assert_eq!(requests.len(), 3, "child completion must not start a turn");
    let last = body_text(&requests[2].body);
    let report = last.find("child reply").expect("report is in the request");
    let prompt = last.find("follow up").expect("prompt is in the request");
    assert!(
        report < prompt,
        "the child report is delivered before the prompt: {last}"
    );
}

#[tokio::test]
async fn enabled_wake_starts_exactly_one_report_turn() {
    let server = TestServer::start(vec![
        tool_reply(
            "call-1",
            "spawn_agents",
            &json!({ "agents": [{ "prompt": "child task" }] }),
        ),
        text_reply("child reply"),
        text_reply("wake reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    settings.agents.wake_on_finish = true;
    let options = fixture.options(&settings, OpenTarget::New { lazy: true });
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let ticket = handle
        .submit(Prompt::new("spawn a child"))
        .await
        .expect("prompt admitted");
    let mut received = Vec::new();
    let _ = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("parent turn completes");

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let record = events.recv().await.expect("event stream stays open");
            if matches!(
                record.kind,
                EventKind::Agent { ref event, .. }
                    if matches!(
                        event.as_ref(),
                        AgentEvent::TurnFinished { turn: 2, .. }
                    )
            ) {
                break;
            }
        }
    })
    .await
    .expect("wake turn finishes");

    let requests = server.requests();
    assert_eq!(requests.len(), 3, "one wake turn follows the child report");
    let last = body_text(&requests[2].body);
    assert!(
        last.contains("child reply"),
        "the wake request carries the child report: {last}"
    );
    drop(handle);
}

#[tokio::test]
async fn queued_prompt_folds_report_completed_during_the_active_turn() {
    let child_gate = Arc::new(Notify::new());
    let parent_gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        tool_reply(
            "call-1",
            "spawn_agents",
            &json!({ "agents": [{ "prompt": "child task" }] }),
        ),
        text_reply("child reply").with_gate(Arc::clone(&child_gate)),
        text_reply("active reply").with_gate(Arc::clone(&parent_gate)),
        text_reply("queued reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    settings.agents.wake_on_finish = true;
    let options = fixture.options(&settings, OpenTarget::New { lazy: true });
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let ticket = handle
        .submit(Prompt::new("spawn a child"))
        .await
        .expect("prompt admitted");
    let mut received = Vec::new();
    let _ = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("first turn completes");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(2))
        .await
        .expect("child request arrives");

    let active = handle
        .submit(Prompt::new("active prompt"))
        .await
        .expect("active prompt admitted");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(3))
        .await
        .expect("active request arrives");
    handle
        .queue("queued prompt".to_owned())
        .await
        .expect("queued follow-up admitted");

    child_gate.notify_one();
    wait_for_child_finished(&mut events).await;
    parent_gate.notify_one();
    let _ = collect_turn(active, &mut events, &mut received)
        .await
        .expect("active turn completes");

    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(4))
        .await
        .expect("queued prompt request arrives");
    let requests = server.requests();
    assert_eq!(requests.len(), 4, "the report must not start another turn");
    let queued = body_text(&requests[3].body);
    let report = queued
        .find("child reply")
        .expect("report is in the request");
    let prompt = queued
        .find("queued prompt")
        .expect("prompt is in the request");
    assert!(
        report < prompt,
        "the child report precedes the queued prompt: {queued}"
    );
    drop(handle);
}

#[tokio::test]
async fn process_exit_without_notify_is_folded_into_the_next_prompt() {
    let server = TestServer::start(vec![
        tool_reply(
            "call-1",
            "bash",
            &json!({ "command": "sleep 0.05; printf bg-done", "background": true }),
        ),
        text_reply("follow up reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    settings.notify_on_exit = false;
    let options = fixture.options(&settings, OpenTarget::New { lazy: true });
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let ticket = handle
        .submit(Prompt::new("start background"))
        .await
        .expect("prompt admitted");
    let mut received = Vec::new();
    let _ = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("first turn completes");

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let record = events.recv().await.expect("event stream stays open");
            if matches!(
                record.kind,
                EventKind::Agent { ref event, .. }
                    if matches!(event.as_ref(), AgentEvent::ProcessStatus { .. })
            ) {
                break;
            }
        }
    })
    .await
    .expect("process exit is reported on the stream");

    let ticket = handle
        .submit(Prompt::new("follow up"))
        .await
        .expect("follow-up admitted");
    let _ = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("follow-up turn completes");

    let requests = server.requests();
    assert_eq!(
        requests.len(),
        2,
        "a process exit with notify disabled must not start a turn"
    );
    let last = body_text(&requests[1].body);
    let notice = last
        .find("bg-done")
        .expect("process output is in the request");
    let prompt = last.find("follow up").expect("prompt is in the request");
    assert!(
        notice < prompt,
        "the process notice precedes the prompt: {last}"
    );
    drop(handle);
}

#[tokio::test]
async fn process_exit_with_notify_starts_exactly_one_notice_turn() {
    let server = TestServer::start(vec![
        tool_reply(
            "call-1",
            "bash",
            &json!({ "command": "sleep 0.05; printf bg-done", "background": true }),
        ),
        text_reply("process wake reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    settings.notify_on_exit = true;
    let options = fixture.options(&settings, OpenTarget::New { lazy: true });
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let ticket = handle
        .submit(Prompt::new("start background"))
        .await
        .expect("prompt admitted");
    let mut received = Vec::new();
    let _ = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("first turn completes");

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let record = events.recv().await.expect("event stream stays open");
            if matches!(
                record.kind,
                EventKind::Agent { ref event, .. }
                    if matches!(
                        event.as_ref(),
                        AgentEvent::TurnFinished { turn: 2, .. }
                    )
            ) {
                break;
            }
        }
    })
    .await
    .expect("process wake turn finishes");

    let requests = server.requests();
    assert_eq!(
        requests.len(),
        2,
        "one notice turn follows the process exit"
    );
    let last = body_text(&requests[1].body);
    assert!(
        last.contains("bg-done"),
        "the notice turn carries the process output: {last}"
    );
    drop(handle);
}

#[tokio::test]
async fn active_submit_while_queue_paused_is_rejected_before_journaling() {
    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        text_reply("explicit reply").with_gate(Arc::clone(&gate)),
    ])
    .await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let journal = SessionJournal::create(
        &fixture.paths,
        &fixture.project,
        Some(MODEL.to_owned()),
        Mode::Coding,
        Default::default(),
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("journal");
    let session_id = journal.id().clone();
    journal
        .append_durable(JournalRecord::QueuePaused { paused: true })
        .await
        .expect("queue paused record");
    drop(journal);

    let options = fixture.options(&settings, OpenTarget::Resume(session_id.clone()));
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let ticket = handle
        .submit(Prompt::new("explicit prompt"))
        .await
        .expect("explicit prompt admitted");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(1))
        .await
        .expect("explicit request arrives");

    let error = handle
        .submit(Prompt::new("rejected while paused"))
        .await
        .expect_err("a paused queue rejects ticketed submissions");
    assert!(
        matches!(&error, SessionError::Busy(message) if message.contains("paused")),
        "unexpected error: {error}"
    );
    gate.notify_one();

    let mut received = Vec::new();
    let _ = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("explicit turn completes");
    assert_eq!(server.requests().len(), 1);
    drop(handle);

    let loaded = load_read_only(&fixture.paths, &session_id).expect("journal loads");
    assert!(
        loaded.queued.is_empty(),
        "the rejected prompt is not durable"
    );
}

#[tokio::test]
async fn queue_pause_fails_already_accepted_queued_ticket() {
    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        Reply::status(400, r#"{"error":{"message":"bad request"}}"#).with_gate(Arc::clone(&gate)),
    ])
    .await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let first = handle
        .submit(Prompt::new("first prompt"))
        .await
        .expect("first prompt admitted");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(1))
        .await
        .expect("first request arrives");
    let queued_ticket = handle
        .submit(Prompt::new("queued ticket"))
        .await
        .expect("active queue admission");

    handle
        .steer("late follow-up".to_owned())
        .await
        .expect("late steering accepted");
    handle
        .fail_next_journal_write()
        .await
        .expect("failure injected");
    gate.notify_one();

    let first_finish = first.finish();
    tokio::pin!(first_finish);
    tokio::time::timeout(Duration::from_secs(5), async {
        let _ = first_finish.await;
    })
    .await
    .expect("first turn settles");

    let queued_result = tokio::time::timeout(Duration::from_secs(5), queued_ticket.finish())
        .await
        .expect("an accepted queued ticket settles when the queue pauses");
    assert!(
        queued_result.is_err(),
        "the queued ticket must not remain permanently unfinishable"
    );
    drop(handle);
}

#[tokio::test]
async fn controller_drop_fails_accepted_queued_ticket() {
    let gate = Arc::new(Notify::new());
    let server =
        TestServer::start(vec![text_reply("first reply").with_gate(Arc::clone(&gate))]).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let first = handle
        .submit(Prompt::new("first prompt"))
        .await
        .expect("first prompt admitted");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(1))
        .await
        .expect("first request arrives");
    let queued_ticket = handle
        .submit(Prompt::new("queued ticket"))
        .await
        .expect("active queue admission");
    drop(handle);

    let queued_result = tokio::time::timeout(Duration::from_secs(5), queued_ticket.finish())
        .await
        .expect("shutdown settles an accepted queued ticket");
    assert!(
        matches!(queued_result, Err(SessionError::Closed)),
        "unexpected result: {queued_result:?}"
    );
    let _ = first.finish().await;
}

// One transition fills the stream; the rest of the effective normal budget
// minus four stays pending, leaving exactly four free slots: enough for a
// four-slot direct admission mutation, one short of the five-slot reservation.
async fn fill_before_queue(handle: &super::handle::SessionHandle) {
    let effective_normal_slots =
        super::actor::PUBLICATION_CAPACITY - super::actor::PAUSE_PUBLICATION_RESERVE;
    let transitions_to_leave_four = effective_normal_slots - 4;
    for mode in [Mode::Plan, Mode::Coding]
        .into_iter()
        .cycle()
        .take(transitions_to_leave_four)
    {
        handle.set_mode(mode).await.expect("mode transition");
    }
    handle.queue("queued first".into()).await.expect("queue");
}

#[tokio::test]
async fn pressured_queue_precedes_direct_and_steered_turns() {
    let fixture = Fixture::new();
    let server = TestServer::start(vec![text_reply("one"), text_reply("two")]).await;
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let options = fixture.options(&settings, OpenTarget::New { lazy: true });
    let (handle, mut events) = super::actor::open_with_capacity(options, 1).await.unwrap();
    initial_session_id(&mut events).await;
    fill_before_queue(&handle).await;

    let later = handle.submit(Prompt::new("direct second")).await;
    assert!(matches!(later, Err(SessionError::Busy(_))), "{later:?}");
    assert!(matches!(
        handle.steer("steer second".into()).await,
        Err(SessionError::Busy(_))
    ));

    let first = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let record = events.recv().await.unwrap();
            if let EventKind::Agent { event, .. } = record.kind
                && matches!(*event, AgentEvent::TurnFinished { .. })
            {
                break record.turn.unwrap();
            }
        }
    })
    .await
    .expect("queued turn completes");
    let ticket = handle.submit(Prompt::new("direct second")).await.unwrap();
    let mut records = Vec::new();
    collect_turn(ticket, &mut events, &mut records)
        .await
        .unwrap();
    // collect_turn stops reading at the ticket's TurnFinished, skipping
    // any trailing queue update tagged with the previous turn.
    let second = records
        .last()
        .and_then(|record| record.turn)
        .expect("second turn finished");
    assert!(first.value() < second.value());
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(body_text(&requests[0].body).contains("queued first"));
    assert!(body_text(&requests[1].body).contains("direct second"));
}

#[tokio::test]
async fn mixed_queue_turn_ids_follow_execution_order() {
    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        text_reply("first reply").with_gate(Arc::clone(&gate)),
        text_reply("A reply"),
        text_reply("B reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let first = handle
        .submit(Prompt::new("turn one"))
        .await
        .expect("first prompt admitted");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(1))
        .await
        .expect("first request arrives");

    handle.queue("A".to_owned()).await.expect("queue admission");
    let second = handle
        .submit(Prompt::new("B"))
        .await
        .expect("active submission");
    let first_id = first.id();
    let second_id = second.id();
    gate.notify_one();

    let mut received = Vec::new();
    let _ = collect_turn(first, &mut events, &mut received)
        .await
        .expect("first turn completes");
    let outcome = collect_turn(second, &mut events, &mut received)
        .await
        .expect("B turn completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);

    let turn_for = |text: &str| {
        received
            .iter()
            .find_map(|record| match &record.kind {
                EventKind::Agent { event, .. } => match event.as_ref() {
                    AgentEvent::UserMessage { text: message, .. } if message == text => record.turn,
                    _ => None,
                },
                _ => None,
            })
            .unwrap_or_else(|| panic!("no user message for {text}"))
    };
    let turn_a = turn_for("A");
    let turn_b = turn_for("B");
    assert_eq!(turn_a.value(), first_id.value() + 1);
    assert_eq!(turn_b.value(), first_id.value() + 2);
    assert_eq!(second_id, turn_b);
    assert!(turn_a < turn_b);
}

#[tokio::test]
async fn watchers_refresh_while_a_turn_is_gated() {
    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![text_reply("reply").with_gate(Arc::clone(&gate))]).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let ticket = handle
        .submit(Prompt::new("active prompt"))
        .await
        .expect("prompt admitted");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(1))
        .await
        .expect("request arrives");

    let mut agents = handle.watch_agents();
    let mut tasks = handle.watch_tasks();
    let mut processes = handle.watch_processes();
    tokio::time::timeout(Duration::from_secs(5), async {
        let (agent_change, task_change, process_change) =
            tokio::join!(agents.changed(), tasks.changed(), processes.changed());
        agent_change.expect("agent watcher refreshes");
        task_change.expect("task watcher refreshes");
        process_change.expect("process watcher refreshes");
    })
    .await
    .expect("first subscriptions refresh during an active turn");
    assert_eq!(agents.borrow_and_update().epoch, 1);
    assert_eq!(tasks.borrow_and_update().epoch, 1);
    assert_eq!(processes.borrow_and_update().epoch, 1);

    gate.notify_one();
    let mut received = Vec::new();
    let _ = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("turn completes");
    drop(handle);
}

#[tokio::test]
async fn task_watcher_tracks_live_changes_during_a_gated_turn() {
    let in_progress_gate = Arc::new(Notify::new());
    let completed_gate = Arc::new(Notify::new());
    let final_gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        tool_reply("call-1", "task_create", &json!({ "title": "live task" })),
        tool_reply(
            "call-2",
            "task_update",
            &json!({ "id": "task-1", "state": "in_progress" }),
        )
        .with_gate(Arc::clone(&in_progress_gate)),
        tool_reply(
            "call-3",
            "task_update",
            &json!({ "id": "task-1", "state": "completed" }),
        )
        .with_gate(Arc::clone(&completed_gate)),
        text_reply("all done").with_gate(Arc::clone(&final_gate)),
    ])
    .await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    let mut tasks = handle.watch_tasks();

    let ticket = handle
        .submit(Prompt::new("track tasks"))
        .await
        .expect("prompt admitted");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(2))
        .await
        .expect("second request arrives");
    tokio::time::timeout(Duration::from_secs(5), async {
        tasks
            .wait_for(|snapshot| {
                snapshot.value.tasks.iter().any(|task| {
                    task.id.as_str() == "task-1" && task.state == dx_core::task::TaskState::Pending
                })
            })
            .await
            .expect("task watcher stays open")
    })
    .await
    .expect("pending task is published during the turn");
    assert_eq!(tasks.borrow().epoch, 1);

    in_progress_gate.notify_one();
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(3))
        .await
        .expect("third request arrives");
    tokio::time::timeout(Duration::from_secs(5), async {
        tasks
            .wait_for(|snapshot| {
                snapshot.value.tasks.iter().any(|task| {
                    task.id.as_str() == "task-1"
                        && task.state == dx_core::task::TaskState::InProgress
                })
            })
            .await
            .expect("task watcher stays open")
    })
    .await
    .expect("in-progress change is published during the turn");

    completed_gate.notify_one();
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(4))
        .await
        .expect("fourth request arrives");
    tokio::time::timeout(Duration::from_secs(5), async {
        tasks
            .wait_for(|snapshot| {
                snapshot.value.tasks.iter().any(|task| {
                    task.id.as_str() == "task-1"
                        && task.state == dx_core::task::TaskState::Completed
                })
            })
            .await
            .expect("task watcher stays open")
    })
    .await
    .expect("completed change is published during the turn");

    final_gate.notify_one();
    let mut received = Vec::new();
    let _ = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("turn completes");
    drop(handle);
}

#[tokio::test]
async fn process_watcher_tracks_start_and_stop_during_a_gated_turn() {
    let stop_gate = Arc::new(Notify::new());
    let final_gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        tool_reply(
            "call-1",
            "bash",
            &json!({ "command": "sleep 30", "background": true }),
        ),
        tool_reply(
            "call-2",
            "process_stop",
            &json!({ "process_id": "process-1" }),
        )
        .with_gate(Arc::clone(&stop_gate)),
        text_reply("stopped").with_gate(Arc::clone(&final_gate)),
    ])
    .await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    let mut processes = handle.watch_processes();

    let ticket = handle
        .submit(Prompt::new("track process"))
        .await
        .expect("prompt admitted");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(2))
        .await
        .expect("second request arrives");
    tokio::time::timeout(Duration::from_secs(5), async {
        processes
            .wait_for(|snapshot| {
                snapshot.value.processes.iter().any(|process| {
                    process.id == "process-1"
                        && process.state == dx_core::event::ProcessState::Running
                })
            })
            .await
            .expect("process watcher stays open")
    })
    .await
    .expect("running process is published during the turn");
    assert_eq!(processes.borrow().epoch, 1);

    stop_gate.notify_one();
    tokio::time::timeout(Duration::from_secs(5), async {
        processes
            .wait_for(|snapshot| {
                snapshot.value.processes.iter().any(|process| {
                    process.id == "process-1"
                        && process.state != dx_core::event::ProcessState::Running
                })
            })
            .await
            .expect("process watcher stays open")
    })
    .await
    .expect("finished process is published during the turn");
    assert_eq!(processes.borrow().epoch, 1);

    final_gate.notify_one();
    let mut received = Vec::new();
    let _ = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("turn completes");
    drop(handle);
}

#[tokio::test]
async fn agent_watcher_tracks_spawn_and_completion() {
    let child_gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        text_reply("first reply"),
        tool_reply(
            "call-1",
            "spawn_agents",
            &json!({ "agents": [{ "prompt": "child task" }] }),
        ),
        text_reply("child reply").with_gate(Arc::clone(&child_gate)),
    ])
    .await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    settings.agents.wake_on_finish = false;
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    let mut agents = handle.watch_agents();

    let first = handle
        .submit(Prompt::new("first prompt"))
        .await
        .expect("first prompt admitted");
    let mut received = Vec::new();
    let _ = collect_turn(first, &mut events, &mut received)
        .await
        .expect("first turn completes");

    let second = handle
        .submit(Prompt::new("spawn a child"))
        .await
        .expect("spawn prompt admitted");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(3))
        .await
        .expect("child request arrives");
    tokio::time::timeout(Duration::from_secs(5), async {
        agents
            .wait_for(|snapshot| {
                snapshot
                    .value
                    .agents
                    .iter()
                    .any(|agent| agent.status == dx_core::subagent::ChildStatus::Working)
            })
            .await
            .expect("agent watcher stays open")
    })
    .await
    .expect("working child is published");
    assert_eq!(agents.borrow().epoch, 1);

    child_gate.notify_one();
    tokio::time::timeout(Duration::from_secs(10), async {
        agents
            .wait_for(|snapshot| {
                snapshot
                    .value
                    .agents
                    .iter()
                    .any(|agent| agent.status == dx_core::subagent::ChildStatus::Sleeping)
            })
            .await
            .expect("agent watcher stays open")
    })
    .await
    .expect("finished child is published");
    assert_eq!(agents.borrow().epoch, 1);

    let _ = collect_turn(second, &mut events, &mut received)
        .await
        .expect("second turn completes");
    drop(handle);
}

#[tokio::test]
async fn catalog_discovery_gates_the_first_turn_and_applies_limits() {
    let catalog_gate = Arc::new(Notify::new());
    let chat_gate = Arc::new(Notify::new());
    let models = json!({
        "data": [{
            "model_group": "vendor/model-a",
            "max_input_tokens": 123456,
            "max_output_tokens": 4321
        }]
    })
    .to_string();
    let server = FakeServer::start(vec![
        Reply::json(models).with_gate(Arc::clone(&catalog_gate)),
        text_reply("after discovery").with_gate(Arc::clone(&chat_gate)),
    ])
    .await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    let mut context = handle.watch_context();

    let ticket = handle
        .submit(Prompt::new("first prompt"))
        .await
        .expect("prompt admitted");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(1))
        .await
        .expect("catalog request arrives");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].path.ends_with("/model_group/info"),
        "the first request is catalog discovery: {:?}",
        requests[0].path
    );

    catalog_gate.notify_one();
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(2))
        .await
        .expect("chat request follows discovery");
    let requests = server.requests();
    assert!(
        !requests[1].path.ends_with("/model_group/info"),
        "the turn runs only after discovery"
    );
    assert_eq!(requests[1].body["max_tokens"], json!(4321));
    tokio::time::timeout(Duration::from_secs(5), async {
        context
            .wait_for(|snapshot| snapshot.value.context_limit == Some(123456))
            .await
            .expect("context watcher stays open")
    })
    .await
    .expect("catalog limits reach the context watcher");

    chat_gate.notify_one();
    let mut received = Vec::new();
    let _ = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("turn completes");
    drop(handle);
}

#[tokio::test]
async fn mcp_discovery_gates_the_first_turn_and_installs_tools() {
    let fixture = Fixture::new();
    let gate = fixture.temp.path().join("mcp-gate");
    let server = TestServer::start(vec![text_reply("after mcp")]).await;
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.lazy_mcp = false;
    settings.mcp_servers = vec![dx_mcp::ServerConfig {
        name: "fake".to_owned(),
        transport: dx_mcp::Transport::Stdio {
            command: vec![
                bash_on_path(),
                mcp_server_script().display().to_string(),
                "slow".to_owned(),
                gate.display().to_string(),
            ],
            cwd: fixture.project.clone(),
        },
        pass_env: Vec::new(),
        plan: dx_mcp::PlanTrust::Mutating,
    }];
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let ticket = handle
        .submit(Prompt::new("first prompt"))
        .await
        .expect("prompt admitted while MCP startup is gated");
    server.inner.wait_for_requests(1).await;
    assert!(
        server.requests().is_empty(),
        "the turn waits for MCP discovery before calling the provider"
    );

    std::fs::write(&gate, b"go").expect("release the MCP handshake");
    tokio::time::timeout(Duration::from_secs(10), server.wait_for_requests(1))
        .await
        .expect("chat request follows MCP discovery");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let body = body_text(&requests[0].body);
    assert!(
        body.contains("mcp__fake__echo"),
        "the settled MCP tool is offered on the first turn: {body}"
    );

    let mut received = Vec::new();
    let _ = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("turn completes");
    drop(handle);
}

fn fake_mcp_config_named(fixture: &Fixture, name: &str, args: &[&str]) -> dx_mcp::ServerConfig {
    let mut command = vec![bash_on_path(), mcp_server_script().display().to_string()];
    command.extend(args.iter().map(|arg| (*arg).to_owned()));

    dx_mcp::ServerConfig {
        name: name.to_owned(),
        transport: dx_mcp::Transport::Stdio {
            command,
            cwd: fixture.project.clone(),
        },
        pass_env: Vec::new(),
        plan: dx_mcp::PlanTrust::Mutating,
    }
}

fn fake_mcp_config(fixture: &Fixture, args: &[&str]) -> dx_mcp::ServerConfig {
    fake_mcp_config_named(fixture, "fake", args)
}

#[tokio::test]
async fn plan_mode_skips_coding_mcp_and_switching_to_coding_starts_a_fresh_generation() {
    let fixture = Fixture::new();
    let server =
        TestServer::start(vec![text_reply("plan reply"), text_reply("coding reply")]).await;
    let mut settings = fixture.settings(server.base_url(), Mode::Plan);
    settings.lazy_mcp = false;
    settings.mcp_servers = vec![fake_mcp_config(&fixture, &["ok"])];
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    let mut received = Vec::new();

    let first = handle
        .submit(Prompt::new("plan prompt"))
        .await
        .expect("plan prompt admitted");
    tokio::time::timeout(Duration::from_secs(10), server.wait_for_requests(1))
        .await
        .expect("plan request arrives");
    let plan_body = body_text(&server.requests()[0].body);
    assert!(
        !plan_body.contains("mcp__fake__echo"),
        "plan mode does not offer the coding-only MCP tool: {plan_body}"
    );
    let _ = collect_turn(first, &mut events, &mut received)
        .await
        .expect("plan turn completes");

    handle
        .set_mode(Mode::Coding)
        .await
        .expect("coding mode switch accepted");

    let second = handle
        .submit(Prompt::new("coding prompt"))
        .await
        .expect("coding prompt admitted");
    tokio::time::timeout(Duration::from_secs(10), server.wait_for_requests(2))
        .await
        .expect("coding request arrives");
    let requests = server.requests();
    let coding_body = body_text(&requests[1].body);
    assert!(
        coding_body.contains("mcp__fake__echo"),
        "the coding generation starts the MCP server: {coding_body}"
    );
    let _ = collect_turn(second, &mut events, &mut received)
        .await
        .expect("coding turn completes");
    drop(handle);
}

#[tokio::test]
async fn in_flight_coding_mcp_startup_does_not_install_after_switching_to_plan() {
    let fixture = Fixture::new();
    let gate = fixture.temp.path().join("mcp-gate");
    let server = TestServer::start(vec![text_reply("plan reply")]).await;
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.lazy_mcp = false;
    settings.mcp_servers = vec![fake_mcp_config(
        &fixture,
        &["slow", gate.to_str().expect("utf-8 gate path")],
    )];
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    tokio::time::timeout(Duration::from_secs(10), handle.set_mode(Mode::Plan))
        .await
        .expect("mode switch finishes")
        .expect("plan switch accepted while coding startup is in flight");

    let ticket = handle
        .submit(Prompt::new("plan prompt"))
        .await
        .expect("plan prompt admitted");
    tokio::time::timeout(Duration::from_secs(10), server.wait_for_requests(1))
        .await
        .expect("plan request arrives");
    let body = body_text(&server.requests()[0].body);
    assert!(
        !body.contains("mcp__fake__echo"),
        "the cancelled coding generation was not installed in plan mode: {body}"
    );
    let mut received = Vec::new();
    let _ = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("plan turn completes");
    drop(handle);
}

#[tokio::test]
async fn working_child_blocks_a_mode_switch_that_replaces_the_mcp_generation() {
    let child_gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        tool_reply(
            "call-1",
            "spawn_agents",
            &json!({ "agents": [{ "prompt": "child task" }] }),
        ),
        text_reply("child reply").with_gate(Arc::clone(&child_gate)),
    ])
    .await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    settings.lazy_mcp = false;
    settings.agents.wake_on_finish = false;
    settings.mcp_servers = vec![fake_mcp_config(&fixture, &["ok"])];
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let first = handle
        .submit(Prompt::new("spawn a child"))
        .await
        .expect("prompt admitted");
    let mut received = Vec::new();
    let _ = collect_turn(first, &mut events, &mut received)
        .await
        .expect("parent turn completes");
    tokio::time::timeout(Duration::from_secs(10), server.wait_for_requests(2))
        .await
        .expect("child request arrives");

    let error = handle
        .set_mode(Mode::Plan)
        .await
        .expect_err("a working child blocks replacing shared MCP servers");
    assert!(
        matches!(&error, SessionError::Locked(message) if message.contains("MCP servers they share")),
        "unexpected refusal: {error}"
    );
    let state = handle.observe_state().await.expect("state observation");
    assert_eq!(state.session_mode, Mode::Coding);
    assert_eq!(state.policy_mode, Mode::Coding);

    child_gate.notify_one();
    wait_for_child_finished(&mut events).await;
    drop(handle);
}

#[tokio::test]
async fn resume_that_changes_mode_replaces_the_mcp_generation() {
    let fixture = Fixture::new();
    let plan_id = SessionJournal::create(
        &fixture.paths,
        &fixture.project,
        Some(MODEL.to_owned()),
        Mode::Plan,
        Default::default(),
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("plan journal")
    .id()
    .clone();
    let server =
        TestServer::start(vec![text_reply("coding reply"), text_reply("plan reply")]).await;
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.lazy_mcp = false;
    settings.mcp_servers = vec![fake_mcp_config(&fixture, &["ok"])];
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    let mut received = Vec::new();

    let first = handle
        .submit(Prompt::new("coding prompt"))
        .await
        .expect("coding prompt admitted");
    tokio::time::timeout(Duration::from_secs(10), server.wait_for_requests(1))
        .await
        .expect("coding request arrives");
    let coding_body = body_text(&server.requests()[0].body);
    assert!(
        coding_body.contains("mcp__fake__echo"),
        "the coding session has its MCP generation: {coding_body}"
    );
    let _ = collect_turn(first, &mut events, &mut received)
        .await
        .expect("coding turn completes");

    tokio::time::timeout(Duration::from_secs(10), handle.resume(plan_id))
        .await
        .expect("resume finishes")
        .expect("plan resume accepted");

    let second = handle
        .submit(Prompt::new("plan prompt"))
        .await
        .expect("plan prompt admitted");
    tokio::time::timeout(Duration::from_secs(10), server.wait_for_requests(2))
        .await
        .expect("plan request arrives");
    let requests = server.requests();
    let plan_body = body_text(&requests[1].body);
    assert!(
        !plan_body.contains("mcp__fake__echo"),
        "adopting plan mode replaces the coding MCP generation: {plan_body}"
    );
    let _ = collect_turn(second, &mut events, &mut received)
        .await
        .expect("plan turn completes");
    drop(handle);
}

async fn paused_queue_journal(fixture: &Fixture) -> SessionId {
    let journal = SessionJournal::create(
        &fixture.paths,
        &fixture.project,
        Some(MODEL.to_owned()),
        Mode::Coding,
        Default::default(),
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("paused queue journal");
    let id = journal.id().clone();
    journal
        .append_durable(JournalRecord::QueueAdded {
            id: "stored-1".to_owned(),
            text: "stored follow-up".to_owned(),
        })
        .await
        .expect("stored queue item");
    journal
        .append_durable(JournalRecord::QueuePaused { paused: true })
        .await
        .expect("queue pause");
    journal.sync().await.expect("journal sync");
    drop(journal);
    id
}

async fn fill_publication_outbox(handle: &super::handle::SessionHandle) -> usize {
    let mut accepted = 0;

    for index in 0..96 {
        match handle.queue(format!("fill-{index}")).await {
            Ok(()) => accepted += 1,
            Err(SessionError::Busy(_)) => return accepted,
            Err(error) => panic!("unexpected fill error: {error}"),
        }
    }

    panic!("publication outbox never filled");
}

fn restored_member_request(id: &str) -> dx_core::subagent::SpawnRequest {
    use dx_core::subagent::{AgentId, ChildProfile, Isolation, SpawnRequest};

    SpawnRequest {
        id: AgentId::new(id),
        role: "worker".to_owned(),
        name: Some(id.to_owned()),
        group: None,
        prompt: "work".to_owned(),
        swarm: None,
        brief: None,
        system_prompt: None,
        isolation: Isolation::Shared,
        tools: None,
        profile: ChildProfile {
            route: None,
            model: "vendor/model-a".to_owned(),
            context_limit: 128_000,
            max_output_tokens: None,
            supports_images: None,
            supports_reasoning: None,
            reasoning_effort: Default::default(),
            reasoning_profile: Default::default(),
        },
        mode: Mode::Coding,
        session_id: "child-session".to_owned(),
        worktree: None,
    }
}

#[tokio::test]
async fn oversized_child_reports_are_folded_before_the_next_prompt() {
    use dx_core::subagent::{AgentId, AgentNotice, AgentReport, ChildStatus};
    let fixture = Fixture::new();
    let server = TestServer::start(vec![text_reply("done")]).await;
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let options = fixture.options(&settings, OpenTarget::New { lazy: true });
    let (handle, mut events) = super::actor::open_with_capacity(options, 1)
        .await
        .expect("open");
    let _ = initial_session_id(&mut events).await;
    let notices = handle.root_notices.as_ref().expect("agents enabled");
    for index in 0..33 {
        notices.push(AgentNotice {
            report: AgentReport {
                agent: AgentId::new(format!("member{index}")),
                role: "worker".into(),
                status: ChildStatus::Sleeping,
                summary: format!("result-{index}"),
                steps: 1,
                usage: Default::default(),
                worktree: None,
                elapsed_ms: 1,
            },
        });
    }
    let ticket = handle
        .submit(Prompt::new("summarize"))
        .await
        .expect("reports must not prevent admission");
    let mut received = Vec::new();
    collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("turn runs");
    let delivered = received
        .iter()
        .filter_map(|record| match &record.kind {
            EventKind::Agent { event, .. } => match event.as_ref() {
                AgentEvent::AgentNoticeDelivered { agent } => Some(agent.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        delivered,
        (0..33).map(|i| format!("member{i}")).collect::<Vec<_>>()
    );
    assert!(body_text(&server.requests()[0].body).contains("result-32"));
}

#[tokio::test]
async fn oversized_discovery_warnings_progress_while_draining() {
    let fixture = Fixture::new();
    let gate = fixture.temp.path().join("mcp-warning-gate");
    let server = TestServer::start(vec![text_reply("after warnings")]).await;
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.lazy_mcp = false;
    settings.mcp_servers = vec![fake_mcp_config(
        &fixture,
        &["slow", gate.to_str().expect("utf-8 gate path")],
    )];
    settings.tool_disabled = (0..33)
        .map(|index| format!("mcp__fake__missing_{index}"))
        .collect();
    let options = fixture.options(&settings, OpenTarget::New { lazy: true });
    let (handle, mut events) = super::actor::open_with_capacity(options, 1)
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let ticket = handle
        .submit(Prompt::new("run after warnings"))
        .await
        .expect("prompt admitted while MCP discovery is gated");
    std::fs::write(&gate, b"go").expect("release MCP startup");

    let mut records = Vec::new();
    collect_turn(ticket, &mut events, &mut records)
        .await
        .expect("prompt completes after discovery warnings");
    let warnings: Vec<_> = records
        .iter()
        .filter_map(|record| {
            if let EventKind::Agent { event, .. } = &record.kind
                && let AgentEvent::Warning { message } = event.as_ref()
                && message.contains("mcp__fake__missing_")
            {
                Some(message)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(warnings.len(), settings.tool_disabled.len());
    for (message, name) in warnings.iter().zip(&settings.tool_disabled) {
        assert!(
            message.contains(&format!("`{name}`")),
            "wrong warning for {name}: {message}"
        );
    }
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let body = body_text(&requests[0].body);
    assert!(body.contains("run after warnings"));
    assert!(body.contains("mcp__fake__echo"));
    drop(handle);
}

#[tokio::test]
async fn oversized_discovery_warnings_stop_on_controller_drop() {
    let fixture = Fixture::new();
    let gate = fixture.temp.path().join("mcp-drop-gate");
    let server = TestServer::start(Vec::new()).await;
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.lazy_mcp = false;
    settings.mcp_servers = vec![fake_mcp_config(
        &fixture,
        &["slow", gate.to_str().expect("utf-8 gate path")],
    )];
    settings.tool_disabled = (0..33)
        .map(|index| format!("mcp__fake__missing_{index}"))
        .collect();
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 1)
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    let mut context_rx = handle.watch_context();

    let ticket = handle
        .submit(Prompt::new("wait across drop"))
        .await
        .expect("prompt admitted while MCP discovery is gated");
    std::fs::write(&gate, b"go").expect("release MCP startup");

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let record = events.recv().await.expect("event stream stays open");
            if let EventKind::Agent { event, .. } = record.kind
                && matches!(
                    event.as_ref(),
                    AgentEvent::Warning { message }
                        if message.contains("mcp__fake__missing_")
                )
            {
                return;
            }
        }
    })
    .await
    .expect("oversized discovery processing starts");

    drop(ticket);
    // Leave the reader open and stalled: only controller drop may unblock shutdown.
    drop(handle);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if context_rx.changed().await.is_err() {
                break;
            }
        }
    })
    .await
    .expect("controller drop cancels oversized discovery processing");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn mode_change_with_seven_settled_mcp_servers_progresses_while_draining() {
    let fixture = Fixture::new();
    let server = TestServer::start(vec![text_reply("coding reply")]).await;
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.lazy_mcp = false;
    settings.mcp_servers = (0..7)
        .map(|index| fake_mcp_config_named(&fixture, &format!("fake-{index}"), &["ok"]))
        .collect();
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 1)
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let ticket = handle
        .submit(Prompt::new("coding prompt"))
        .await
        .expect("coding prompt admitted");
    let mut received = Vec::new();
    let _ = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("coding turn completes after seven servers settle");
    assert_eq!(server.requests().len(), 1);

    tokio::time::timeout(Duration::from_secs(10), async {
        let switch = handle.set_mode(Mode::Plan);
        tokio::pin!(switch);
        let mut mode_ok = false;
        let mut saw_mode = false;
        let mut plan_skips = 0;

        loop {
            tokio::select! {
                result = &mut switch, if !mode_ok => {
                    result.expect("seven-server mode switch is accepted while draining");
                    mode_ok = true;
                }
                record = events.recv() => {
                    let record = record.expect("event stream stays open");
                    match record.kind {
                        EventKind::Transition(SessionTransition::ModeChanged {
                            mode: Mode::Plan,
                        }) => saw_mode = true,
                        EventKind::Agent { event, .. }
                            if matches!(
                                event.as_ref(),
                                AgentEvent::Warning { message }
                                    if message.contains("not trusted for plan mode")
                            ) =>
                        {
                            plan_skips += 1;
                        }
                        _ => {}
                    }
                }
            }

            if mode_ok && saw_mode && plan_skips >= 7 {
                break;
            }
        }
    })
    .await
    .expect("seven-server mode switch progresses while events drain");
    drop(handle);
}

#[tokio::test]
async fn resume_with_oversized_interrupted_members_progresses_while_draining() {
    use dx_core::subagent::ChildStatus;

    let fixture = Fixture::new();
    let server = TestServer::start(Vec::new()).await;
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let candidate = SessionJournal::create(
        &fixture.paths,
        &fixture.project,
        Some(MODEL.to_owned()),
        Mode::Coding,
        Default::default(),
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("candidate journal");
    let candidate_id = candidate.id().clone();

    for index in 0..33 {
        let id = format!("m{index}");
        candidate
            .append(JournalRecord::MemberAdded {
                request: Box::new(restored_member_request(&id)),
            })
            .await
            .expect("member added record");
        candidate
            .append(JournalRecord::MemberState {
                agent: id,
                status: ChildStatus::Paused,
            })
            .await
            .expect("member paused record");
    }
    candidate.sync().await.expect("candidate sync");
    drop(candidate);

    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 1)
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    tokio::time::timeout(Duration::from_secs(10), async {
        let resume = handle.resume(candidate_id.clone());
        tokio::pin!(resume);
        let mut accepted = false;
        let mut saw_switch = false;
        let mut interrupted = 0;

        loop {
            tokio::select! {
                result = &mut resume, if !accepted => {
                    result.expect("resume accepted despite many restored members while draining");
                    accepted = true;
                }
                record = events.recv() => {
                    let record = record.expect("event stream stays open");
                    match record.kind {
                        EventKind::Transition(SessionTransition::SessionChanged {
                            ref session_id,
                        }) if session_id == candidate_id.as_str() => {
                            assert_eq!(record.epoch, 2);
                            saw_switch = true;
                        }
                        EventKind::Agent { event, .. }
                            if matches!(
                                event.as_ref(),
                                AgentEvent::Warning { message }
                                    if message.contains("was interrupted")
                            ) =>
                        {
                            interrupted += 1;
                        }
                        _ => {}
                    }
                }
            }

            if accepted && saw_switch && interrupted >= 33 {
                break;
            }
        }
    })
    .await
    .expect("oversized resume publication progresses while events drain");
    drop(handle);
}

#[tokio::test]
async fn capacity_one_process_wake_survives_publication_pressure() {
    let fixture = Fixture::new();
    let gate = fixture.temp.path().join("process-wake-gate");
    let command = format!(
        "while [ ! -e '{}' ]; do sleep 0.01; done; printf bg-done",
        gate.display()
    );
    let server = TestServer::start(vec![
        tool_reply(
            "call-1",
            "bash",
            &json!({ "command": command, "background": true }),
        ),
        text_reply("process wake reply"),
    ])
    .await;
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    settings.notify_on_exit = true;
    settings.agents.wake_on_finish = false;
    let id = paused_queue_journal(&fixture).await;
    let options = fixture.options(&settings, OpenTarget::Resume(id));
    let (handle, mut events) = super::actor::open_with_capacity(options, 1)
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    let mut processes = handle.watch_processes();

    let parent = handle
        .submit(Prompt::new("start background"))
        .await
        .expect("parent prompt admitted");
    let mut received = Vec::new();
    let _ = collect_turn(parent, &mut events, &mut received)
        .await
        .expect("parent turn completes");
    tokio::time::timeout(Duration::from_secs(5), async {
        processes
            .wait_for(|snapshot| {
                snapshot
                    .value
                    .processes
                    .iter()
                    .any(|process| process.state == dx_core::event::ProcessState::Running)
            })
            .await
            .expect("process watcher stays open")
    })
    .await
    .expect("background process is running");

    let filled = fill_publication_outbox(&handle).await;
    assert!(filled > 0, "filler publications reach the outbox");
    let _ = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("one event drains from the capacity-one stream")
        .expect("stream stays open");
    let _ = handle
        .observe_state()
        .await
        .expect("publication flush completes");
    std::fs::write(&gate, b"go").expect("release the background process");
    tokio::time::timeout(Duration::from_secs(5), handle.wake_observed())
        .await
        .expect("actor receives the exit before draining");

    tokio::time::timeout(Duration::from_secs(10), async {
        let requests = server.wait_for_requests(2);
        tokio::pin!(requests);
        let mut request_arrived = false;
        let mut wake_finished = false;

        while !request_arrived || !wake_finished {
            tokio::select! {
                () = &mut requests, if !request_arrived => request_arrived = true,
                record = events.recv() => {
                    let record = record.expect("event stream stays open");
                    if matches!(
                        record.kind,
                        EventKind::Agent { ref event, .. }
                            if matches!(event.as_ref(), AgentEvent::TurnFinished { .. })
                    ) {
                        wake_finished = true;
                    }
                }
            }
        }
    })
    .await
    .expect("retained process wake runs after draining");

    let requests = server.requests();
    assert_eq!(requests.len(), 2, "exactly one wake turn follows the exit");
    let last = body_text(&requests[1].body);
    assert!(
        last.contains("bg-done"),
        "wake turn carries the process notice: {last}"
    );
    drop(handle);
}

#[tokio::test]
async fn capacity_one_child_wake_survives_publication_pressure() {
    child_wake_under_pressure(false).await;
}

#[tokio::test]
async fn pressured_queue_precedes_child_wake() {
    child_wake_under_pressure(true).await;
}

async fn child_wake_under_pressure(queue_ready: bool) {
    let child_gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        tool_reply(
            "call-1",
            "spawn_agents",
            &json!({ "agents": [{ "prompt": "child task" }] }),
        ),
        text_reply("child reply").with_gate(Arc::clone(&child_gate)),
        text_reply("wake reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    settings.agents.wake_on_finish = true;
    settings.notify_on_exit = false;
    let target = if queue_ready {
        OpenTarget::New { lazy: true }
    } else {
        OpenTarget::Resume(paused_queue_journal(&fixture).await)
    };
    let options = fixture.options(&settings, target);
    let (handle, mut events) = super::actor::open_with_capacity(options, 1)
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let parent = handle
        .submit(Prompt::new("spawn child"))
        .await
        .expect("parent prompt admitted");
    let mut received = Vec::new();
    let _ = collect_turn(parent, &mut events, &mut received)
        .await
        .expect("parent turn completes");
    tokio::time::timeout(Duration::from_secs(5), async {
        let started = server.wait_for_requests(2);
        tokio::pin!(started);
        loop {
            tokio::select! {
                () = &mut started => break,
                record = events.recv() => { record.expect("child starts"); }
            }
        }
        if queue_ready {
            fill_before_queue(&handle).await;
        }
        fill_publication_outbox(&handle).await;
        child_gate.notify_one();
        // The child shares the capacity-one stream. Replenish the outbox
        // after each read until its final status has reached the stream.
        loop {
            tokio::select! {
                biased;
                () = handle.wake_observed() => break,
                record = events.recv() => {
                    record.expect("child finishes");
                    fill_publication_outbox(&handle).await;
                }
            }
        }
    })
    .await
    .expect("child completes under sustained publication pressure");

    tokio::time::timeout(Duration::from_secs(10), async {
        let requests = server.wait_for_requests(3);
        tokio::pin!(requests);
        let mut request_arrived = false;
        let mut wake_finished = false;

        while !request_arrived || !wake_finished {
            tokio::select! {
                () = &mut requests, if !request_arrived => request_arrived = true,
                record = events.recv() => {
                    let record = record.expect("event stream stays open");
                    if matches!(
                        record.kind,
                        EventKind::Agent { ref event, .. }
                            if matches!(event.as_ref(), AgentEvent::TurnFinished { .. })
                    ) {
                        wake_finished = true;
                    }
                }
            }
        }
    })
    .await
    .expect("retained child wake runs after draining");

    let requests = server.requests();
    assert_eq!(
        requests.len(),
        3,
        "exactly one wake turn follows the child report"
    );
    let last = body_text(&requests[2].body);
    assert_eq!(
        last.contains("queued first"),
        queue_ready,
        "wake must fold into ready queued work"
    );
    assert!(
        last.contains("child reply"),
        "wake turn carries the child report: {last}"
    );
    drop(handle);
}

#[tokio::test]
async fn discovery_pending_rejects_overlapping_attachment_claims() {
    use dx_core::content::ImageInput;

    let catalog_gate = Arc::new(Notify::new());
    let models = json!({ "data": [{ "model_group": "vendor/model-a" }] }).to_string();
    let server = FakeServer::start(vec![
        Reply::json(models).with_gate(Arc::clone(&catalog_gate)),
        text_reply("image reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let image_path = fixture.temp.path().join("pending.png");
    std::fs::write(&image_path, b"\x89PNG\r\n\x1a\nfake").expect("image bytes");
    let image = ImageInput::new("image/png", image_path.clone(), 1, 1, 12);
    let image_id = image_path.display().to_string();
    let candidate = SessionJournal::create(
        &fixture.paths,
        &fixture.project,
        Some(MODEL.to_owned()),
        Mode::Coding,
        Default::default(),
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("candidate journal");
    candidate
        .record_attachment(image)
        .await
        .expect("attachment journaled");
    candidate.sync().await.expect("attachment durable");
    let candidate_id = candidate.id().clone();
    drop(candidate);

    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::Resume(candidate_id)))
        .await
        .expect("resumed session opens");
    let _ = initial_session_id(&mut events).await;

    let first = handle
        .submit(Prompt::new("first image").with_attachments(vec![image_id.clone()]))
        .await
        .expect("first attachment claim admitted");
    let second = handle
        .submit(Prompt::new("second image").with_attachments(vec![image_id]))
        .await;
    assert!(
        matches!(second, Err(SessionError::InvalidInput(_))),
        "an overlapping attachment claim is rejected before admission: {second:?}"
    );

    catalog_gate.notify_one();
    let mut received = Vec::new();
    let _ = collect_turn(first, &mut events, &mut received)
        .await
        .expect("first image turn completes");
    let requests = server.requests();
    let chats = requests
        .iter()
        .filter(|request| !request.path.ends_with("/model_group/info"))
        .collect::<Vec<_>>();
    assert_eq!(chats.len(), 1, "the rejected submission sends no request");
    let body = body_text(&chats[0].body);
    assert!(
        body.contains("image_url"),
        "the image reaches the provider: {body}"
    );
    assert!(body.contains("first image"));
    assert!(!body.contains("second image"));
    drop(handle);
}

struct BlockingQuestionRouter {
    entered: Arc<Notify>,
    dropped: Arc<AtomicBool>,
}

struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl dx_core::question::QuestionRouter for BlockingQuestionRouter {
    async fn ask(
        &self,
        _request: dx_core::question::QuestionRequest,
    ) -> dx_core::question::QuestionOutcome {
        let _dropped = DropFlag(Arc::clone(&self.dropped));
        self.entered.notify_one();
        std::future::pending::<dx_core::question::QuestionOutcome>().await
    }
}

struct BusySession {
    fixture: Fixture,
    _server: TestServer,
    handle: Option<SessionHandle>,
    events: Option<SessionEvents>,
    session_id: SessionId,
    pid: u32,
    question_ticket: Option<TurnTicket>,
    question_dropped: Arc<AtomicBool>,
    member_gate: Arc<Notify>,
    watch_agents: watch::Receiver<Versioned<AgentsSnapshot>>,
}

fn process_exists(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let status = std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("kill command");
        status.success()
    }
}

async fn busy_session(capacity: usize) -> BusySession {
    let fixture = Fixture::new();
    let pidfile = fixture.temp.path().join("managed.pid");
    let member_gate = Arc::new(Notify::new());
    let question_entered = Arc::new(Notify::new());
    let question_dropped = Arc::new(AtomicBool::new(false));
    let router = Arc::new(BlockingQuestionRouter {
        entered: Arc::clone(&question_entered),
        dropped: Arc::clone(&question_dropped),
    });
    let question_args = json!({
        "questions": [{
            "header": "Choice",
            "question": "Which option?",
            "options": [{ "label": "one" }, { "label": "two" }]
        }]
    });
    let process_command = format!("echo $$ > '{}'; exec sleep 300", pidfile.display());
    let server = TestServer::start(vec![
        tool_reply(
            "call-spawn",
            "spawn_agents",
            &json!({ "agents": [{ "prompt": "member task" }] }),
        ),
        text_reply("child reply").with_gate(Arc::clone(&member_gate)),
        tool_reply(
            "call-bash",
            "bash",
            &json!({ "command": process_command, "background": true }),
        ),
        tool_reply("call-ask", "ask_user_question", &question_args),
    ])
    .await;
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    settings.agents.wake_on_finish = false;
    settings.notify_on_exit = false;
    let options = fixture.options_with_capabilities(
        &settings,
        OpenTarget::New { lazy: true },
        Capabilities {
            questions: Some(router),
            idle_wake: IdleWake::CallerDriven,
            resume: ResumeRestrictions::default(),
        },
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, capacity)
        .await
        .expect("open succeeds");
    let session_id = SessionId::parse(&initial_session_id(&mut events).await).expect("session id");
    let mut watch_agents = handle.watch_agents();
    let mut watch_processes = handle.watch_processes();

    let spawned = handle
        .submit(Prompt::new("spawn member"))
        .await
        .expect("spawn prompt admitted");
    let mut received = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(10),
        collect_turn(spawned, &mut events, &mut received),
    )
    .await
    .expect("spawn turn settles")
    .expect("spawn turn completes");
    tokio::time::timeout(Duration::from_secs(10), server.wait_for_requests(2))
        .await
        .expect("member provider request is in flight");
    tokio::time::timeout(Duration::from_secs(5), async {
        watch_agents
            .wait_for(|snapshot| {
                snapshot
                    .value
                    .agents
                    .iter()
                    .any(|agent| agent.status == dx_core::subagent::ChildStatus::Working)
            })
            .await
            .expect("agent watcher stays open")
    })
    .await
    .expect("member is working");

    let started = handle
        .submit(Prompt::new("start process"))
        .await
        .expect("process prompt admitted");
    tokio::time::timeout(
        Duration::from_secs(10),
        collect_turn(started, &mut events, &mut received),
    )
    .await
    .expect("process turn settles")
    .expect("process turn completes");
    let pid = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&pidfile)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("managed process writes its pid");
    assert!(
        process_exists(pid),
        "managed process is running before teardown"
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        watch_processes
            .wait_for(|snapshot| {
                snapshot
                    .value
                    .processes
                    .iter()
                    .any(|process| process.state == dx_core::event::ProcessState::Running)
            })
            .await
            .expect("process watcher stays open")
    })
    .await
    .expect("running process is published");

    let question_ticket = handle
        .submit(Prompt::new("ask question"))
        .await
        .expect("question prompt admitted");
    let entered = question_entered.notified();
    tokio::pin!(entered);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            tokio::select! {
                biased;
                () = &mut entered => break,
                record = events.recv() => {
                    record.expect("event stream stays open while the question starts");
                }
            }
        }
    })
    .await
    .expect("question router is entered");

    BusySession {
        fixture,
        _server: server,
        handle: Some(handle),
        events: Some(events),
        session_id,
        pid,
        question_ticket: Some(question_ticket),
        question_dropped,
        member_gate,
        watch_agents,
    }
}

fn assert_cancelled_ticket(result: Result<TurnOutcome, SessionError>) {
    let error = result.expect_err("a cancelled question turn must not report an outcome");
    assert!(
        matches!(error, SessionError::Agent(dx_core::AgentError::Cancelled)),
        "pending question turn settles cancelled: {error:?}"
    );
}

async fn wait_watch_closed(receiver: &mut watch::Receiver<Versioned<AgentsSnapshot>>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if receiver.changed().await.is_err() {
                return;
            }
        }
    })
    .await
    .expect("the watch channel closes when teardown drops its senders");
}

async fn drain_events_until_closed(mut events: SessionEvents) -> Vec<SessionEvent> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut drained = Vec::new();
        while let Some(record) = events.recv().await {
            drained.push(record);
        }
        drained
    })
    .await
    .expect("the event stream closes once teardown finishes")
}

async fn assert_released_and_paused(run: &mut BusySession) {
    assert!(
        run.question_dropped.load(Ordering::SeqCst),
        "the pending question future is dropped, not answered"
    );
    assert!(
        !process_exists(run.pid),
        "the managed process must be gone after teardown"
    );
    let (reopened, loaded) = tokio::time::timeout(
        Duration::from_secs(5),
        SessionJournal::open(
            &run.fixture.paths,
            &run.session_id,
            &run.fixture.project,
            Arc::clone(&run.fixture.ledger),
        ),
    )
    .await
    .expect("reopening the journal must not wait for teardown")
    .expect("the journal lock is released after teardown");

    let member = loaded
        .members
        .first()
        .expect("the working member was journaled");
    assert_eq!(
        member.status,
        dx_core::subagent::ChildStatus::Paused,
        "restored members are paused"
    );
    let result = loaded
        .conversation
        .messages()
        .iter()
        .flat_map(|message| message.results())
        .find(|result| result.call_id.as_str() == "call-ask")
        .expect("the cancelled question tool call is settled in the journal");
    assert_eq!(
        result.status,
        dx_core::tool::ToolStatus::Indeterminate,
        "a cancelled question resolves without a fabricated answer"
    );
    drop(reopened);
    drop(loaded);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShutdownTrigger {
    ExplicitTwice,
    ControllerDrop,
    ControllerDropSaturated,
    ReceiverDrop,
    ClosedCommandChannel,
    PendingQuestion,
    SaturatedOutput,
}

#[tokio::test]
async fn shutdown_matrix() {
    for trigger in [
        ShutdownTrigger::ExplicitTwice,
        ShutdownTrigger::ControllerDrop,
        ShutdownTrigger::ControllerDropSaturated,
        ShutdownTrigger::ReceiverDrop,
        ShutdownTrigger::ClosedCommandChannel,
        ShutdownTrigger::PendingQuestion,
        ShutdownTrigger::SaturatedOutput,
    ] {
        let capacity = if matches!(
            trigger,
            ShutdownTrigger::SaturatedOutput | ShutdownTrigger::ControllerDropSaturated
        ) {
            4
        } else {
            16
        };
        let mut run = busy_session(capacity).await;
        if trigger == ShutdownTrigger::ControllerDropSaturated {
            let filled = fill_publication_outbox(run.handle.as_ref().expect("controller")).await;
            assert!(
                filled > 0,
                "the busy fixture fills the publication outbox before controller drop"
            );
        }

        match trigger {
            ShutdownTrigger::ExplicitTwice => {
                let handle = run.handle.as_ref().expect("controller");
                tokio::time::timeout(Duration::from_secs(10), handle.shutdown())
                    .await
                    .expect("first explicit shutdown returns")
                    .expect("first explicit shutdown succeeds");
                assert!(
                    matches!(
                        handle.submit(Prompt::new("after shutdown")).await,
                        Err(SessionError::Closed)
                    ),
                    "an explicitly shut down session rejects further requests"
                );
                tokio::time::timeout(Duration::from_secs(10), handle.shutdown())
                    .await
                    .expect("second explicit shutdown returns")
                    .expect("second explicit shutdown observes the same success");
                let ticket = run.question_ticket.take().expect("question ticket");
                assert_cancelled_ticket(
                    tokio::time::timeout(Duration::from_secs(5), ticket.finish())
                        .await
                        .expect("question ticket settles on shutdown"),
                );
                wait_watch_closed(&mut run.watch_agents).await;
            }
            ShutdownTrigger::ControllerDrop | ShutdownTrigger::ControllerDropSaturated => {
                drop(run.handle.take());
                let ticket = run.question_ticket.take().expect("question ticket");
                assert_cancelled_ticket(
                    tokio::time::timeout(Duration::from_secs(5), ticket.finish())
                        .await
                        .expect("question ticket settles on controller drop"),
                );
                wait_watch_closed(&mut run.watch_agents).await;
            }
            ShutdownTrigger::ReceiverDrop => {
                drop(run.events.take());
                // Receiver loss must initiate cleanup on its own; do not call
                // shutdown until the watch channel and owner are already gone.
                wait_watch_closed(&mut run.watch_agents).await;
                let ticket = run.question_ticket.take().expect("question ticket");
                assert_cancelled_ticket(
                    tokio::time::timeout(Duration::from_secs(5), ticket.finish())
                        .await
                        .expect("question ticket settles after receiver drop"),
                );
                assert_released_and_paused(&mut run).await;
                let handle = run.handle.as_ref().expect("controller");
                tokio::time::timeout(Duration::from_secs(10), handle.shutdown())
                    .await
                    .expect("shutdown joins completed cleanup after receiver drop")
                    .expect("shutdown succeeds after receiver drop");
            }
            ShutdownTrigger::ClosedCommandChannel => {
                run.handle
                    .as_mut()
                    .expect("controller")
                    .close_command_channel_for_test();
                let ticket = run.question_ticket.take().expect("question ticket");
                assert_cancelled_ticket(
                    tokio::time::timeout(Duration::from_secs(5), ticket.finish())
                        .await
                        .expect("question ticket settles on a closed command channel"),
                );
                wait_watch_closed(&mut run.watch_agents).await;
                let handle = run.handle.as_ref().expect("controller");
                tokio::time::timeout(Duration::from_secs(10), handle.shutdown())
                    .await
                    .expect("shutdown returns after channel close")
                    .expect("shutdown joins the completed cleanup after channel close");
            }
            ShutdownTrigger::PendingQuestion => {
                let handle = run.handle.as_ref().expect("controller");
                tokio::time::timeout(Duration::from_secs(5), handle.cancel())
                    .await
                    .expect("cancel returns while a question is pending")
                    .expect("cancel succeeds");
                let ticket = run.question_ticket.take().expect("question ticket");
                assert_cancelled_ticket(
                    tokio::time::timeout(Duration::from_secs(5), ticket.finish())
                        .await
                        .expect("question ticket settles without reads"),
                );
                assert!(
                    run.question_dropped.load(Ordering::SeqCst),
                    "cancelling drops the pending question without an answer"
                );
                tokio::time::timeout(Duration::from_secs(10), handle.shutdown())
                    .await
                    .expect("shutdown returns after cancel")
                    .expect("shutdown succeeds after cancel");
                wait_watch_closed(&mut run.watch_agents).await;
            }
            ShutdownTrigger::SaturatedOutput => {
                let filled =
                    fill_publication_outbox(run.handle.as_ref().expect("controller")).await;
                assert!(
                    filled > 0,
                    "the blocked stream fills the publication outbox"
                );
                let handle = run.handle.as_ref().expect("controller");
                tokio::time::timeout(Duration::from_secs(5), handle.cancel_all())
                    .await
                    .expect("cancel_all returns while output is saturated")
                    .expect("cancel_all settles pauses while output is saturated");
                tokio::time::timeout(Duration::from_secs(10), handle.shutdown())
                    .await
                    .expect("shutdown returns while output is saturated")
                    .expect("shutdown succeeds while output is saturated");
                let ticket = run.question_ticket.take().expect("question ticket");
                assert_cancelled_ticket(
                    tokio::time::timeout(Duration::from_secs(5), ticket.finish())
                        .await
                        .expect("question ticket settles under saturated output"),
                );
                wait_watch_closed(&mut run.watch_agents).await;
            }
        }

        assert_released_and_paused(&mut run).await;

        if let Some(events) = run.events.take() {
            let drained = drain_events_until_closed(events).await;
            assert!(
                !drained.iter().any(|record| matches!(
                    &record.kind,
                    EventKind::Agent { event, .. }
                        if matches!(event.as_ref(), AgentEvent::UserMessage { text, .. } if text.contains("fabricated"))
                )),
                "teardown does not fabricate a question answer"
            );
        }
        run.member_gate.notify_one();
    }
}

#[tokio::test]
async fn cancel_reuses_session() {
    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        text_reply("stale reply").with_gate(Arc::clone(&gate)),
        text_reply("fresh reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    settings.agents.wake_on_finish = false;
    settings.notify_on_exit = false;
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 1)
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let first = handle
        .submit(Prompt::new("first prompt"))
        .await
        .expect("first prompt admitted");
    let first_id = first.id();
    let requests = server.wait_for_requests(1);
    tokio::pin!(requests);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            tokio::select! {
                biased;
                record = events.recv() => {
                    record.expect("event stream stays open while the provider request starts");
                }
                () = &mut requests => break,
            }
        }
    })
    .await
    .expect("first provider request in flight with the one-slot stream empty");

    // Fill the one-slot stream without reading. The first active queue
    // admission moves into the stream; the second leaves its transition
    // pending in the outbox, so the stream is full when cancellation runs.
    tokio::time::timeout(
        Duration::from_secs(5),
        handle.queue("stream filler-1".to_owned()),
    )
    .await
    .expect("first active queue admission acknowledged")
    .expect("first active queue admission succeeds");
    // The second admission can only be handled after the biased publication
    // arm has moved the first filler into the one-slot stream; its own
    // transition remains pending in the actor's outbox.
    tokio::time::timeout(
        Duration::from_secs(5),
        handle.queue("stream filler-2".to_owned()),
    )
    .await
    .expect("second active queue admission acknowledged")
    .expect("second active queue admission succeeds");

    tokio::time::timeout(Duration::from_secs(5), handle.cancel())
        .await
        .expect("cancel returns without reading events")
        .expect("cancel succeeds");
    assert_cancelled_ticket(
        tokio::time::timeout(Duration::from_secs(5), first.finish())
            .await
            .expect("first ticket settles independently of reads"),
    );

    gate.notify_one();

    // The stale reply must never surface. Drain the old filler and the old
    // turn's settlement record, which is tagged with the cancelled TurnId.
    let mut stale = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let record = events.recv().await.expect("event stream stays open");
            let is_old = record.turn == Some(first_id);
            stale.push(record);
            if is_old {
                break;
            }
        }
    })
    .await
    .expect("draining old events frees capacity for the old turn's settlement record");
    assert!(
        matches!(
            stale.first().map(|record| &record.kind),
            Some(EventKind::Transition(SessionTransition::QueueUpdated {
                items,
                paused: false,
            })) if items == &vec!["stream filler-1".to_owned()]
        ),
        "the filler transition occupied the full stream: {stale:?}"
    );
    assert!(
        stale.iter().any(|record| record.turn == Some(first_id)),
        "the drained records include the old turn's tagged settlement: {stale:?}"
    );
    assert!(
        stale
            .iter()
            .all(|record| record.turn.is_none() || record.turn == Some(first_id)),
        "every old record belongs to the old turn: {stale:?}"
    );

    let second = handle
        .submit(Prompt::new("second prompt"))
        .await
        .expect("second prompt admitted after cancellation");
    let second_id = second.id();
    let mut received = Vec::new();
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        collect_turn(second, &mut events, &mut received),
    )
    .await
    .expect("second turn settles")
    .expect("second turn completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);

    let requests = server.requests();
    assert_eq!(requests.len(), 2, "the second prompt reaches the provider");
    let second_body = body_text(&requests[1].body);
    assert!(
        !second_body.contains("stale reply"),
        "the stale reply from the cancelled turn is never delivered: {second_body}"
    );
    assert!(
        received.iter().any(|record| matches!(
            &record.kind,
            EventKind::Agent { event, .. }
                if matches!(event.as_ref(), AgentEvent::TextDelta { text, .. } if text.contains("fresh reply"))
        )),
        "the second turn receives the fresh reply"
    );
    assert!(
        !received.iter().any(|record| matches!(
            &record.kind,
            EventKind::Agent { event, .. }
                if matches!(event.as_ref(), AgentEvent::TextDelta { text, .. } if text.contains("stale reply"))
        )),
        "the stale reply is never delivered"
    );
    assert!(
        received
            .iter()
            .all(|record| record.turn.is_none() || record.turn == Some(second_id)),
        "subsequent events belong to the second turn: {received:?}"
    );
    tokio::time::timeout(Duration::from_secs(10), handle.shutdown())
        .await
        .expect("shutdown returns")
        .expect("shutdown succeeds");
}

#[tokio::test]
async fn shutdown_reports_persistence_failure_with_output_closed() {
    let server = TestServer::start(Vec::new()).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, events) = super::actor::open_with_capacity(options, 1)
        .await
        .expect("open succeeds");

    handle
        .fail_next_journal_write()
        .await
        .expect("failure injected");
    let rejected = handle
        .queue("will fail".to_owned())
        .await
        .expect_err("the sealed journal rejects the queue record");
    assert!(
        matches!(rejected, SessionError::Storage(_) | SessionError::Failed(_)),
        "unexpected queue error: {rejected:?}"
    );

    // Losing the receiver closes the event stream before teardown, yet the
    // persistence failure must still surface from the shared terminal result.
    drop(events);
    let error = tokio::time::timeout(Duration::from_secs(10), handle.shutdown())
        .await
        .expect("shutdown returns with output closed")
        .expect_err("shutdown reports the sealed journal");
    assert!(
        matches!(error, SessionError::Failed(_) | SessionError::Storage(_)),
        "unexpected shutdown error: {error:?}"
    );
    assert!(
        error.to_string().contains("injected journal write failure"),
        "shutdown preserves the persistence cause: {error}"
    );

    let repeated = tokio::time::timeout(Duration::from_secs(5), handle.shutdown())
        .await
        .expect("repeated shutdown returns")
        .expect_err("repeated shutdown observes the same failure");
    assert_eq!(error.to_string(), repeated.to_string());
}

#[tokio::test]
async fn cancel_is_idle_safe_and_does_not_cancel_a_later_turn() {
    let server = TestServer::start(vec![text_reply("fresh reply")]).await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    settings.agents.wake_on_finish = false;
    settings.notify_on_exit = false;
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 8)
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    tokio::time::timeout(Duration::from_secs(5), handle.cancel())
        .await
        .expect("idle cancel returns")
        .expect("idle cancel succeeds");
    tokio::time::timeout(Duration::from_secs(5), handle.cancel_all())
        .await
        .expect("idle cancel_all returns")
        .expect("idle cancel_all succeeds");

    let ticket = handle
        .submit(Prompt::new("after idle cancel"))
        .await
        .expect("a later turn is admitted");
    let mut received = Vec::new();
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        collect_turn(ticket, &mut events, &mut received),
    )
    .await
    .expect("later turn settles")
    .expect("an older idle cancel does not cancel the later turn");
    assert_eq!(outcome.finish, TurnFinish::Stop);
    assert!(received.iter().any(|record| matches!(
        &record.kind,
        EventKind::Agent { event, .. }
            if matches!(event.as_ref(), AgentEvent::TextDelta { text, .. } if text.contains("fresh reply"))
    )));

    tokio::time::timeout(Duration::from_secs(10), handle.shutdown())
        .await
        .expect("shutdown returns")
        .expect("shutdown succeeds");
}

#[tokio::test]
async fn cancel_all_pauses_working_member_under_saturated_output() {
    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        tool_reply(
            "call-spawn",
            "spawn_agents",
            &json!({ "agents": [{ "prompt": "work" }] }),
        ),
        text_reply("child reply").with_gate(Arc::clone(&gate)),
    ])
    .await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    settings.agents.wake_on_finish = false;
    settings.notify_on_exit = false;
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 8)
        .await
        .expect("open succeeds");
    let session_id = SessionId::parse(&initial_session_id(&mut events).await).expect("session id");
    let mut agents = handle.watch_agents();

    let spawned = handle
        .submit(Prompt::new("spawn member"))
        .await
        .expect("spawn prompt admitted");
    let mut received = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(10),
        collect_turn(spawned, &mut events, &mut received),
    )
    .await
    .expect("spawn turn settles")
    .expect("spawn turn completes");
    tokio::time::timeout(Duration::from_secs(10), server.wait_for_requests(2))
        .await
        .expect("member provider request is in flight");
    tokio::time::timeout(Duration::from_secs(5), async {
        agents
            .wait_for(|snapshot| {
                snapshot
                    .value
                    .agents
                    .iter()
                    .any(|agent| agent.status == dx_core::subagent::ChildStatus::Working)
            })
            .await
            .expect("agent watcher stays open")
    })
    .await
    .expect("member is working");

    // The session is idle while its member works. Fill the stream and
    // publication outbox without reading.
    let filled = fill_publication_outbox(&handle).await;
    assert!(
        filled > 0,
        "the blocked stream fills the publication outbox while idle"
    );

    tokio::time::timeout(Duration::from_secs(5), handle.cancel_all())
        .await
        .expect("idle cancel_all returns under saturated output")
        .expect("cancel_all acknowledges member pause settlement");

    tokio::time::timeout(Duration::from_secs(5), async {
        agents
            .wait_for(|snapshot| {
                snapshot
                    .value
                    .agents
                    .iter()
                    .any(|agent| agent.status == dx_core::subagent::ChildStatus::Paused)
            })
            .await
            .expect("agent watcher stays open")
    })
    .await
    .expect("the paused member is published without draining the event stream");

    gate.notify_one();
    tokio::time::timeout(Duration::from_secs(10), handle.shutdown())
        .await
        .expect("shutdown returns")
        .expect("shutdown succeeds");

    let (reopened, loaded) = tokio::time::timeout(
        Duration::from_secs(5),
        SessionJournal::open(
            &fixture.paths,
            &session_id,
            &fixture.project,
            Arc::clone(&fixture.ledger),
        ),
    )
    .await
    .expect("journal reopen does not block")
    .expect("journal reopens after teardown");
    assert_eq!(
        loaded
            .members
            .first()
            .expect("the member was journaled")
            .status,
        dx_core::subagent::ChildStatus::Paused
    );
    drop(reopened);
    drop(loaded);
    drop(events);
}

struct MemberSession {
    fixture: Fixture,
    server: TestServer,
    handle: Option<SessionHandle>,
    events: Option<SessionEvents>,
    session_id: SessionId,
    gate: Arc<Notify>,
    watch_agents: watch::Receiver<Versioned<AgentsSnapshot>>,
}

async fn member_session(
    capacity: usize,
    wake_on_finish: bool,
    idle_wake: IdleWake,
    extra_replies: Vec<Reply>,
) -> MemberSession {
    let gate = Arc::new(Notify::new());
    let mut replies = vec![
        tool_reply(
            "call-spawn",
            "spawn_agents",
            &json!({ "agents": [{ "prompt": "member task" }] }),
        ),
        text_reply("child reply").with_gate(Arc::clone(&gate)),
    ];
    replies.extend(extra_replies);
    let server = TestServer::start(replies).await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    settings.agents.wake_on_finish = wake_on_finish;
    settings.notify_on_exit = false;
    let options = fixture.options_with_wake(&settings, OpenTarget::New { lazy: true }, idle_wake);
    let (handle, mut events) = super::actor::open_with_capacity(options, capacity)
        .await
        .expect("open succeeds");
    let session_id = SessionId::parse(&initial_session_id(&mut events).await).expect("session id");
    let mut watch_agents = handle.watch_agents();

    let spawned = handle
        .submit(Prompt::new("spawn member"))
        .await
        .expect("spawn prompt admitted");
    let mut received = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(10),
        collect_turn(spawned, &mut events, &mut received),
    )
    .await
    .expect("spawn turn settles")
    .expect("spawn turn completes");
    tokio::time::timeout(Duration::from_secs(10), async {
        let started = server.wait_for_requests(2);
        tokio::pin!(started);
        loop {
            tokio::select! {
                biased;
                _ = &mut started => break,
                record = events.recv(), if capacity == 1 => assert!(record.is_some()),
            }
        }
    })
    .await
    .expect("member provider request is in flight");
    tokio::time::timeout(Duration::from_secs(5), async {
        watch_agents
            .wait_for(|snapshot| {
                snapshot
                    .value
                    .agents
                    .iter()
                    .any(|agent| agent.status == dx_core::subagent::ChildStatus::Working)
            })
            .await
            .expect("agent watcher stays open")
    })
    .await
    .expect("member is working");

    MemberSession {
        fixture,
        server,
        handle: Some(handle),
        events: Some(events),
        session_id,
        gate,
        watch_agents,
    }
}

async fn wait_for_discovery_settled(handle: &SessionHandle) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let state = handle
                .observe_diagnostics()
                .await
                .expect("idle observation succeeds while discovery settles");
            if !state.discovery_pending {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("model discovery settles");
}

async fn wait_for_pending_report(handle: &SessionHandle) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if !handle
                .root_notices
                .as_ref()
                .expect("agents enabled")
                .is_empty()
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("member report reaches the notice queue");
}

#[tokio::test]
async fn cancel_immediately_after_direct_admission_prevents_provider_entry() {
    let server = TestServer::start(vec![text_reply("fresh reply")]).await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.agents.wake_on_finish = false;
    settings.notify_on_exit = false;
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 8)
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;

    let (parked, release) = handle
        .arm_admission_park_for_test()
        .await
        .expect("admission park armed");
    let ticket = handle
        .submit(Prompt::new("admitted prompt"))
        .await
        .expect("direct admission acknowledged");
    tokio::time::timeout(Duration::from_secs(5), parked)
        .await
        .expect("actor parks after admission")
        .expect("park signal");
    handle.cancel().await.expect("cancel succeeds");
    release.send(()).expect("release park");

    assert_cancelled_ticket(
        tokio::time::timeout(Duration::from_secs(5), ticket.finish())
            .await
            .expect("admitted turn settles without provider entry"),
    );
    assert!(
        server.requests().is_empty(),
        "cancelling immediately after direct admission must not enter the provider"
    );

    let second = handle
        .submit(Prompt::new("fresh prompt"))
        .await
        .expect("a later prompt is admitted");
    let mut received = Vec::new();
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        collect_turn(second, &mut events, &mut received),
    )
    .await
    .expect("fresh turn settles")
    .expect("fresh turn completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);
    let requests = server.requests();
    assert_eq!(
        requests.len(),
        1,
        "only the fresh prompt reaches the provider"
    );
    assert!(body_text(&requests[0].body).contains("fresh prompt"));
    assert!(received.iter().any(|record| matches!(
        &record.kind,
        EventKind::Agent { event, .. }
            if matches!(event.as_ref(), AgentEvent::TextDelta { text, .. } if text.contains("fresh reply"))
    )));

    handle.shutdown().await.expect("shutdown succeeds");
}

#[tokio::test]
async fn cancel_immediately_after_idle_steer_prevents_provider_entry() {
    let server = TestServer::start(vec![text_reply("fresh reply")]).await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.agents.wake_on_finish = false;
    settings.notify_on_exit = false;
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 8)
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;

    let (parked, release) = handle
        .arm_admission_park_for_test()
        .await
        .expect("admission park armed");
    handle
        .steer("admitted steer".into())
        .await
        .expect("idle steer acknowledged");
    tokio::time::timeout(Duration::from_secs(5), parked)
        .await
        .expect("actor parks after steer admission")
        .expect("park signal");
    handle.cancel().await.expect("cancel succeeds");
    release.send(()).expect("release park");

    // The cancelled steer turn must settle before the next explicit prompt is
    // admitted; with caller-driven wake that admission is the actor barrier.
    let second = tokio::time::timeout(
        Duration::from_secs(5),
        handle.submit(Prompt::new("fresh prompt")),
    )
    .await
    .expect("submit does not wait for the cancelled steer")
    .expect("fresh prompt admitted after cancelled steer");
    let mut received = Vec::new();
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        collect_turn(second, &mut events, &mut received),
    )
    .await
    .expect("fresh turn settles")
    .expect("fresh turn completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);
    let requests = server.requests();
    assert_eq!(
        requests.len(),
        1,
        "the cancelled steer does not reach the provider"
    );
    assert!(body_text(&requests[0].body).contains("fresh prompt"));
    assert!(received.iter().any(|record| matches!(
        &record.kind,
        EventKind::Agent { event, .. }
            if matches!(event.as_ref(), AgentEvent::TextDelta { text, .. } if text.contains("fresh reply"))
    )));

    handle.shutdown().await.expect("shutdown succeeds");
}

#[tokio::test]
async fn cancel_during_publication_barrier_never_enters_provider() {
    let server = TestServer::start(vec![text_reply("fresh reply")]).await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.agents.wake_on_finish = false;
    settings.notify_on_exit = false;
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 1)
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;

    for index in 0..5 {
        handle
            .queue(format!("fill-{index}"))
            .await
            .expect("queued filler admitted");
    }
    // One transition fills the one-slot stream; the rest stay pending in the
    // outbox, so the turn must stop at its publication barrier.
    let ticket = handle
        .submit(Prompt::new("barrier prompt"))
        .await
        .expect("barrier prompt admitted");
    handle.cancel().await.expect("cancel succeeds");
    assert_cancelled_ticket(
        tokio::time::timeout(Duration::from_secs(5), ticket.finish())
            .await
            .expect("barrier turn settles"),
    );
    assert!(
        server.requests().is_empty(),
        "cancellation during the publication barrier must not enter the provider"
    );

    let second = handle
        .submit(Prompt::new("fresh prompt"))
        .await
        .expect("a later prompt is admitted");
    let mut received = Vec::new();
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        collect_turn(second, &mut events, &mut received),
    )
    .await
    .expect("fresh turn settles")
    .expect("fresh turn completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert!(body_text(&requests[0].body).contains("fresh prompt"));
    handle.shutdown().await.expect("shutdown succeeds");
}

#[tokio::test]
async fn cancel_all_suppresses_automatic_wake_and_retains_report_for_explicit_prompt() {
    let mut run = member_session(
        8,
        true,
        IdleWake::Automatic,
        vec![text_reply("explicit reply")],
    )
    .await;
    let handle = run.handle.as_ref().expect("controller");

    tokio::time::timeout(Duration::from_secs(5), handle.cancel_all())
        .await
        .expect("cancel_all returns")
        .expect("cancel_all succeeds");
    tokio::time::timeout(Duration::from_secs(5), async {
        run.watch_agents
            .wait_for(|snapshot| {
                snapshot
                    .value
                    .agents
                    .iter()
                    .any(|agent| agent.status == dx_core::subagent::ChildStatus::Paused)
            })
            .await
            .expect("agent watcher stays open")
    })
    .await
    .expect("paused member is observed");
    tokio::time::timeout(Duration::from_secs(5), handle.wake_observed())
        .await
        .expect("member finish wake reaches the idle actor");

    let state = handle
        .observe_diagnostics()
        .await
        .expect("idle observation succeeds after cancellation");
    assert!(
        state.cancelled_by_user,
        "cancel_all latches user cancellation"
    );
    assert!(
        state.has_pending_notice,
        "the cancelled member report is retained"
    );
    assert!(
        state.wake_pending,
        "the wake stays pending for explicit input"
    );
    assert_eq!(
        run.server.requests().len(),
        2,
        "cancelled member reports must not start a paid automatic turn"
    );

    let explicit = handle
        .submit(Prompt::new("explicit prompt"))
        .await
        .expect("explicit prompt admitted");
    let mut received = Vec::new();
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        collect_turn(
            explicit,
            run.events.as_mut().expect("events"),
            &mut received,
        ),
    )
    .await
    .expect("explicit turn settles")
    .expect("explicit turn completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);
    let requests = run.server.requests();
    assert_eq!(
        requests.len(),
        3,
        "exactly one explicit turn reaches the provider"
    );
    let last = body_text(&requests[2].body);
    assert_eq!(
        last.matches("interrupted mid-turn").count(),
        1,
        "the retained report is delivered exactly once: {last}"
    );
    let delivered_notices = received
        .iter()
        .filter(|record| matches!(
            &record.kind,
            EventKind::Agent { event, .. }
                if matches!(event.as_ref(), AgentEvent::AgentNoticeDelivered { agent } if agent == "a1")
        ))
        .count();
    assert_eq!(delivered_notices, 1, "one retained report, delivered once");

    run.gate.notify_one();
    let handle = run.handle.take().expect("controller");
    handle.shutdown().await.expect("shutdown succeeds");
}

#[tokio::test]
async fn pause_settles_ahead_of_continuous_normal_command_traffic() {
    use futures_util::StreamExt;

    let mut run = member_session(8, false, IdleWake::CallerDriven, Vec::new()).await;
    let handle = run.handle.as_ref().expect("controller");
    let filled = fill_publication_outbox(handle).await;
    assert!(filled > 0, "the outbox is saturated before traffic begins");

    {
        let flood = async {
            futures_util::stream::iter(0..usize::MAX)
                .for_each_concurrent(Some(64), |index| async move {
                    let _ = handle.queue(format!("flood-{index}")).await;
                })
                .await;
        };
        tokio::pin!(flood);
        assert!(futures_util::poll!(flood.as_mut()).is_pending());
        assert!(
            handle.commands_full_for_test(),
            "normal channel must be full before cancellation"
        );

        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                biased;
                result = handle.cancel_all() => result,
                () = &mut flood => unreachable!("the endless traffic stream does not finish"),
            }
        })
        .await
        .expect("pause settlement is not starved by a continuously populated command channel")
        .expect("member pause settles under traffic pressure");
    }

    tokio::time::timeout(Duration::from_secs(5), async {
        run.watch_agents
            .wait_for(|snapshot| {
                snapshot
                    .value
                    .agents
                    .iter()
                    .any(|agent| agent.status == dx_core::subagent::ChildStatus::Paused)
            })
            .await
            .expect("agent watcher stays open")
    })
    .await
    .expect("the working member is paused despite normal command pressure");

    let handle = run.handle.take().expect("controller");
    tokio::time::timeout(Duration::from_secs(10), handle.shutdown())
        .await
        .expect("shutdown returns under saturated output")
        .expect("shutdown succeeds");
    run.gate.notify_one();
}

#[tokio::test]
async fn pause_generation_arriving_during_previous_settlement_is_not_lost() {
    let mut run = member_session(8, false, IdleWake::CallerDriven, Vec::new()).await;
    let handle = run.handle.as_ref().expect("controller");
    let hold = handle
        .hold_journal_write_containing_for_test("member_state")
        .await
        .expect("write held");

    let mut first = Box::pin(handle.cancel_all());
    assert!(
        matches!(
            futures_util::poll!(first.as_mut()),
            std::task::Poll::Pending
        ),
        "first cancel_all waits for its pause write"
    );
    tokio::time::timeout(Duration::from_secs(5), hold.entered())
        .await
        .expect("first pause write reaches the hold");

    let mut second = Box::pin(handle.cancel_all());
    assert!(
        matches!(
            futures_util::poll!(second.as_mut()),
            std::task::Poll::Pending
        ),
        "a new generation stays pending while the actor awaits the first write"
    );
    hold.release();

    tokio::time::timeout(Duration::from_secs(5), first)
        .await
        .expect("first cancel_all returns")
        .expect("first pause settles");
    tokio::time::timeout(Duration::from_secs(5), second)
        .await
        .expect("second cancel_all returns")
        .expect("newer generation is captured and settled after the first");

    let state = handle
        .observe_diagnostics()
        .await
        .expect("session remains usable after coalesced settlement");
    assert!(state.cancelled_by_user);
    let requests = run.server.requests();
    assert_eq!(
        requests.len(),
        2,
        "pause settlement does not start an extra provider request"
    );
    let handle = run.handle.take().expect("controller");
    handle.shutdown().await.expect("shutdown succeeds");
    run.gate.notify_one();
}

#[tokio::test]
async fn failed_pause_is_reported_to_all_cancel_all_callers_and_shutdown() {
    let run = member_session(8, false, IdleWake::CallerDriven, Vec::new()).await;
    let handle = run.handle.as_ref().expect("controller");
    handle
        .fail_journal_write_containing_for_test("member_state")
        .await
        .expect("failure injected");
    let hold = handle
        .hold_journal_write_containing_for_test("member_state")
        .await
        .expect("write held");

    let mut first = Box::pin(handle.cancel_all());
    assert!(
        matches!(
            futures_util::poll!(first.as_mut()),
            std::task::Poll::Pending
        ),
        "first cancel_all waits for pause settlement"
    );
    tokio::time::timeout(Duration::from_secs(5), hold.entered())
        .await
        .expect("pause write reaches the hold");
    let mut second = Box::pin(handle.cancel_all());
    assert!(
        matches!(
            futures_util::poll!(second.as_mut()),
            std::task::Poll::Pending
        ),
        "second cancel_all waits for its own pause generation"
    );
    hold.release();

    let first_result = tokio::time::timeout(Duration::from_secs(5), first)
        .await
        .expect("first cancel_all returns");
    let second_result = tokio::time::timeout(Duration::from_secs(5), second)
        .await
        .expect("second cancel_all returns");
    for result in [first_result, second_result] {
        let error = result.expect_err("failed pause write must reach every covered caller");
        assert!(
            error.to_string().contains("injected journal write failure"),
            "pause failure cause is preserved: {error}"
        );
    }

    let shutdown_error = tokio::time::timeout(Duration::from_secs(10), handle.shutdown())
        .await
        .expect("shutdown returns after failed pause")
        .expect_err("shutdown reports the failed pause persistence");
    assert!(
        shutdown_error
            .to_string()
            .contains("injected journal write failure"),
        "shutdown preserves the persistence cause: {shutdown_error}"
    );

    let mut watch_agents = run.watch_agents.clone();
    wait_watch_closed(&mut watch_agents).await;
    let (reopened, loaded) = tokio::time::timeout(
        Duration::from_secs(5),
        SessionJournal::open(
            &run.fixture.paths,
            &run.session_id,
            &run.fixture.project,
            Arc::clone(&run.fixture.ledger),
        ),
    )
    .await
    .expect("journal reopen returns")
    .expect("teardown still releases the journal lock after a failed pause write");
    assert_eq!(
        loaded.members.first().map(|member| member.status),
        Some(dx_core::subagent::ChildStatus::Paused),
        "the interrupted member restores paused"
    );
    drop(reopened);
    drop(loaded);
    run.gate.notify_one();
}

#[tokio::test]
async fn pause_request_during_failed_shutdown_observes_terminal_failure() {
    let mut run = member_session(8, false, IdleWake::CallerDriven, Vec::new()).await;
    let handle = run.handle.as_ref().expect("controller");
    handle
        .fail_journal_write_containing_for_test("member_state")
        .await
        .expect("failure injected");
    let hold = handle
        .hold_journal_write_containing_for_test("member_state")
        .await
        .expect("write held");

    let mut shutdown = Box::pin(handle.shutdown());
    assert!(
        matches!(
            futures_util::poll!(shutdown.as_mut()),
            std::task::Poll::Pending
        ),
        "shutdown waits for its held pause write"
    );
    tokio::time::timeout(Duration::from_secs(5), hold.entered())
        .await
        .expect("cleanup pause write reaches the hold");
    let mut pause = Box::pin(handle.cancel_all());
    assert!(
        matches!(
            futures_util::poll!(pause.as_mut()),
            std::task::Poll::Pending
        ),
        "cancel_all waits while cleanup holds the failed pause write"
    );
    hold.release();

    let shutdown_result = tokio::time::timeout(Duration::from_secs(10), shutdown)
        .await
        .expect("shutdown returns");
    let pause_result = tokio::time::timeout(Duration::from_secs(5), pause)
        .await
        .expect("cancel_all returns");
    let shutdown_error = shutdown_result.expect_err("shutdown reports the failed pause write");
    let pause_error = pause_result.expect_err("cancel_all observes failed terminal teardown");
    for error in [&shutdown_error, &pause_error] {
        assert!(
            error.to_string().contains("injected journal write failure"),
            "failure cause is preserved: {error}"
        );
    }

    let reopened = SessionJournal::open(
        &run.fixture.paths,
        &run.session_id,
        &run.fixture.project,
        Arc::clone(&run.fixture.ledger),
    )
    .await;
    assert!(
        reopened.is_ok(),
        "cleanup releases the journal lock even when terminal teardown fails: {reopened:?}"
    );
    drop(reopened);
    wait_watch_closed(&mut run.watch_agents).await;
    run.gate.notify_one();
    handle
        .shutdown()
        .await
        .expect_err("terminal failure remains shared");
}

#[tokio::test]
async fn pause_settled_during_failed_teardown_observes_terminal_failure() {
    let mut run = member_session(8, false, IdleWake::CallerDriven, Vec::new()).await;
    let handle = run.handle.as_ref().expect("controller");
    handle
        .stop_task_writer_for_test()
        .await
        .expect("task writer stopped");

    // Issue both requests before yielding to the actor: the pause generation
    // is requested, then teardown wins before normal settle_pause runs, so
    // cleanup itself covers that generation while the later task-writer flush
    // is the only failure.
    let mut cancel = Box::pin(handle.cancel_all());
    assert!(
        matches!(
            futures_util::poll!(cancel.as_mut()),
            std::task::Poll::Pending
        ),
        "cancel_all waits for settlement"
    );
    let mut shutdown = Box::pin(handle.shutdown());
    assert!(
        matches!(
            futures_util::poll!(shutdown.as_mut()),
            std::task::Poll::Pending
        ),
        "shutdown waits for teardown"
    );

    let (cancel_result, shutdown_result) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(cancel, shutdown)
    })
    .await
    .expect("failed teardown completes");
    let cancel_error = cancel_result.expect_err("pause waiter observes failed teardown");
    let shutdown_error = shutdown_result.expect_err("shutdown reports task-writer failure");
    for error in [&cancel_error, &shutdown_error] {
        assert!(
            error.to_string().contains("task writer"),
            "task-writer failure reaches both observers: {error}"
        );
    }

    wait_watch_closed(&mut run.watch_agents).await;
    let reopened = SessionJournal::open(
        &run.fixture.paths,
        &run.session_id,
        &run.fixture.project,
        Arc::clone(&run.fixture.ledger),
    )
    .await;
    assert!(
        reopened.is_ok(),
        "journal lock is released despite failed teardown: {reopened:?}"
    );
    drop(reopened);
    run.gate.notify_one();
}

#[tokio::test]
async fn interrupted_shutdown_observer_does_not_disturb_concurrent_terminal_result() {
    let mut run = member_session(8, false, IdleWake::CallerDriven, Vec::new()).await;
    let handle = run.handle.as_ref().expect("controller");
    handle
        .fail_journal_write_containing_for_test("member_state")
        .await
        .expect("failure injected");
    let hold = handle
        .hold_journal_write_containing_for_test("member_state")
        .await
        .expect("write held");

    let mut interrupted = Box::pin(handle.shutdown());
    assert!(
        matches!(
            futures_util::poll!(interrupted.as_mut()),
            std::task::Poll::Pending
        ),
        "first observer waits for the held cleanup write"
    );
    tokio::time::timeout(Duration::from_secs(5), hold.entered())
        .await
        .expect("cleanup pause write reaches the hold");

    let mut first = Box::pin(handle.shutdown());
    let mut second = Box::pin(handle.shutdown());
    assert!(
        matches!(
            futures_util::poll!(first.as_mut()),
            std::task::Poll::Pending
        ) && matches!(
            futures_util::poll!(second.as_mut()),
            std::task::Poll::Pending
        ),
        "concurrent observers all wait for settlement"
    );

    // Dropping one observer future must not cancel or consume the shared
    // terminal result observed by the others.
    drop(interrupted);
    hold.release();

    let (first_result, second_result) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(first, second)
    })
    .await
    .expect("concurrent observers return after cleanup");
    let first_error = first_result.expect_err("failed cleanup reaches first observer");
    let second_error = second_result.expect_err("failed cleanup reaches second observer");
    let repeated = handle
        .shutdown()
        .await
        .expect_err("repeated observer receives the same terminal failure");
    for error in [&first_error, &second_error, &repeated] {
        assert!(
            error.to_string().contains("injected journal write failure"),
            "terminal failure cause is preserved: {error}"
        );
    }
    assert_eq!(
        first_error.to_string(),
        second_error.to_string(),
        "concurrent observers share the one terminal error"
    );
    assert_eq!(first_error.to_string(), repeated.to_string());

    wait_watch_closed(&mut run.watch_agents).await;
    let reopened = SessionJournal::open(
        &run.fixture.paths,
        &run.session_id,
        &run.fixture.project,
        Arc::clone(&run.fixture.ledger),
    )
    .await;
    assert!(
        reopened.is_ok(),
        "journal lock is released regardless of a dropped observer: {reopened:?}"
    );
    drop(reopened);
    run.gate.notify_one();
}

#[tokio::test]
async fn stopped_task_writer_failure_is_reported_while_cleanup_completes() {
    let server = TestServer::start(Vec::new()).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 8)
        .await
        .expect("open succeeds");
    let session_id = SessionId::parse(&initial_session_id(&mut events).await).expect("session id");
    let mut watch_agents = handle.watch_agents();
    handle
        .queue("persist queue".into())
        .await
        .expect("queue persisted to materialize the journal");
    handle
        .stop_task_writer_for_test()
        .await
        .expect("task writer stop sent");

    let error = tokio::time::timeout(Duration::from_secs(10), handle.shutdown())
        .await
        .expect("shutdown returns after task writer stops")
        .expect_err("shutdown reports the stopped task writer");
    assert!(
        error.to_string().contains("task writer"),
        "task-writer barrier failure is propagated: {error}"
    );
    wait_watch_closed(&mut watch_agents).await;
    let (reopened, loaded) = tokio::time::timeout(
        Duration::from_secs(5),
        SessionJournal::open(
            &fixture.paths,
            &session_id,
            &fixture.project,
            Arc::clone(&fixture.ledger),
        ),
    )
    .await
    .expect("journal reopen returns")
    .expect("journal lock is released despite the task-writer failure");
    assert_eq!(
        loaded.queued.len(),
        1,
        "the persisted queue record remains readable"
    );
    drop(reopened);
    drop(loaded);
    drop(events);
}

#[tokio::test]
async fn held_member_addition_write_delays_terminal_completion_and_preserves_late_result() {
    for late_failure in [false, true] {
        let server = TestServer::start(vec![tool_reply(
            "call-spawn",
            "spawn_agents",
            &json!({ "agents": [{ "prompt": "member task" }] }),
        )])
        .await;
        let fixture = Fixture::new();
        let mut settings = fixture.settings(server.base_url(), Mode::Coding);
        settings.max_steps = Some(1);
        settings.agents.wake_on_finish = false;
        settings.notify_on_exit = false;
        let options = fixture.options_with_wake(
            &settings,
            OpenTarget::New { lazy: true },
            IdleWake::CallerDriven,
        );
        let (handle, mut events) = super::actor::open_with_capacity(options, 8)
            .await
            .expect("open succeeds");
        let session_id =
            SessionId::parse(&initial_session_id(&mut events).await).expect("session id");
        initial_empty_history(&mut events).await;
        let mut barrier_observer = handle
            .watch_pending_write_barrier_for_test()
            .await
            .expect("pending-write barrier observer");

        if late_failure {
            handle
                .fail_journal_write_containing_for_test("member_added")
                .await
                .expect("late failure injected");
        }
        let hold = HeldWrite::new(&handle, "member_added").await;
        let ticket = handle
            .submit(Prompt::new("spawn a held member"))
            .await
            .expect("prompt admitted");
        hold.entered().await;

        let shutdown = handle.shutdown();
        tokio::pin!(shutdown);
        assert!(
            matches!(
                futures_util::poll!(shutdown.as_mut()),
                std::task::Poll::Pending
            ),
            "shutdown is pending while the write is held"
        );
        let barrier = barrier_observer.wait_for(|entered| *entered >= 1);
        tokio::pin!(barrier);
        tokio::select! {
            biased;
            reached = &mut barrier => {
                reached.expect("barrier observer stays open");
            }
            result = &mut shutdown => {
                hold.release();
                panic!(
                    "terminal completion must wait for the pending-write barrier \
                     (late_failure={late_failure}): {result:?}"
                );
            }
            () = tokio::time::sleep(Duration::from_secs(10)) => {
                hold.release();
                panic!(
                    "terminal completion waited without reaching the pending-write barrier \
                     (late_failure={late_failure})"
                );
            }
        }
        assert!(
            matches!(
                futures_util::poll!(shutdown.as_mut()),
                std::task::Poll::Pending
            ),
            "terminal completion remains pending while the write is still held"
        );

        hold.release();
        let result = tokio::time::timeout(Duration::from_secs(10), shutdown)
            .await
            .expect("shutdown returns after releasing the write");
        if late_failure {
            let error = result.expect_err("late failed write is reported by shutdown");
            assert!(
                error.to_string().contains("injected journal write failure"),
                "late failure cause preserved: {error}"
            );
        } else {
            result.expect("shutdown completes after the late write succeeds");
        }
        assert_cancelled_ticket(
            tokio::time::timeout(Duration::from_secs(5), ticket.finish())
                .await
                .expect("interrupted spawn ticket settles"),
        );

        let (reopened, loaded) = tokio::time::timeout(
            Duration::from_secs(5),
            SessionJournal::open(
                &fixture.paths,
                &session_id,
                &fixture.project,
                Arc::clone(&fixture.ledger),
            ),
        )
        .await
        .expect("journal reopen returns immediately after terminal completion")
        .expect("journal lock is released before terminal completion is observed");
        if late_failure {
            assert!(
                loaded.members.is_empty(),
                "the failed late member record is not persisted"
            );
        } else {
            assert_eq!(
                loaded
                    .members
                    .first()
                    .map(|member| member.request.id.as_str()),
                Some("a1"),
                "the late member-added record is durable before completion"
            );
        }
        drop(reopened);
        drop(loaded);
    }
}

#[tokio::test]
async fn blocked_member_send_is_interrupted_by_cancel_all_under_saturated_output() {
    let mut run = member_session(8, false, IdleWake::CallerDriven, Vec::new()).await;
    let handle = run.handle.as_ref().expect("controller");
    let filled = fill_publication_outbox(handle).await;
    assert!(filled > 0, "the stream and outbox fill without reading");

    run.gate.notify_one();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if handle.member_send_blocked_for_test() > 0 {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the member task is blocked waiting for stream capacity");

    tokio::time::timeout(Duration::from_secs(5), handle.cancel_all())
        .await
        .expect("cancel_all returns under saturated output with a blocked member send")
        .expect("cancel_all settles the member pause");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if handle.member_send_blocked_for_test() == 0 {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the blocked member publication is interrupted without draining output");
    tokio::time::timeout(Duration::from_secs(5), async {
        run.watch_agents
            .wait_for(|snapshot| {
                snapshot
                    .value
                    .agents
                    .iter()
                    .any(|agent| agent.status == dx_core::subagent::ChildStatus::Paused)
            })
            .await
            .expect("agent watcher stays open")
    })
    .await
    .expect("the interrupted member reaches paused state");

    let handle = run.handle.take().expect("controller");
    tokio::time::timeout(Duration::from_secs(10), handle.shutdown())
        .await
        .expect("shutdown returns under saturated output")
        .expect("shutdown succeeds");
    let (reopened, loaded) = SessionJournal::open(
        &run.fixture.paths,
        &run.session_id,
        &run.fixture.project,
        Arc::clone(&run.fixture.ledger),
    )
    .await
    .expect("journal reopens after teardown");
    assert!(
        loaded
            .members
            .first()
            .is_some_and(|member| member.status != dx_core::subagent::ChildStatus::Working),
        "the interrupted member never restores as working: {:?}",
        loaded.members.first().map(|member| member.status)
    );
    drop(reopened);
    drop(loaded);
}

async fn active_swarm_session_with_sleeping_member(fixture: &Fixture) -> SessionId {
    let journal = SessionJournal::create(
        &fixture.paths,
        &fixture.project,
        Some(MODEL.to_owned()),
        Mode::Coding,
        Default::default(),
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("swarm journal");
    let id = journal.id().clone();
    let mut member = restored_member_request("a1");
    member.name = Some("worker-1".to_owned());
    member.swarm = Some("audit".to_owned());
    member.session_id = id.as_str().to_owned();
    journal
        .append(JournalRecord::SwarmStarted {
            name: "audit".to_owned(),
            task: "audit the parser".to_owned(),
            budget_usd: "5".to_owned(),
            at_ms: 1_000,
        })
        .await
        .expect("swarm record");
    journal
        .append(JournalRecord::MemberAdded {
            request: Box::new(member),
        })
        .await
        .expect("member record");
    journal.sync().await.expect("journal sync");
    drop(journal);
    id
}

#[tokio::test]
async fn cancel_all_holds_swarm_watchdog_and_explicit_member_wake_rearms_it() {
    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        tool_reply(
            "call-spawn",
            "spawn_agents",
            &json!({ "agents": [{ "prompt": "member task" }] }),
        ),
        text_reply("member reply").with_gate(Arc::clone(&gate)),
        tool_reply(
            "call-steer",
            "agent_steer",
            &json!({ "agent": "worker-1", "message": "continue the audit" }),
        ),
        text_reply("a1 done"),
    ])
    .await;
    let fixture = Fixture::new();
    let session_id = active_swarm_session_with_sleeping_member(&fixture).await;
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    settings.agents.wake_on_finish = false;
    settings.notify_on_exit = false;
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::Resume(session_id.clone()),
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 8)
        .await
        .expect("active swarm session opens");
    let _ = initial_session_id(&mut events).await;
    let mut watch_agents = handle.watch_agents();

    let spawned = handle
        .submit(Prompt::new("spawn a worker"))
        .await
        .expect("spawn prompt admitted");
    let mut received = Vec::new();
    let _ = collect_turn(spawned, &mut events, &mut received)
        .await
        .expect("spawn turn completes");
    tokio::time::timeout(Duration::from_secs(10), server.wait_for_requests(2))
        .await
        .expect("new swarm member reaches the provider");
    tokio::time::timeout(Duration::from_secs(5), async {
        watch_agents
            .wait_for(|snapshot| {
                snapshot.value.agents.iter().any(|agent| {
                    agent.id == "a2" && agent.status == dx_core::subagent::ChildStatus::Working
                })
            })
            .await
            .expect("agent watcher stays open")
    })
    .await
    .expect("a2 is working");

    handle
        .cancel_all()
        .await
        .expect("idle cancel_all pauses the working swarm member");
    wait_for_pending_report(&handle).await;
    let paused = handle
        .observe_diagnostics()
        .await
        .expect("observe after cancel_all");
    assert_eq!(
        paused.swarm_user_paused,
        Some(true),
        "cancel_all records the user pause on the swarm hub before reports wake it"
    );
    assert!(paused.cancelled_by_user);
    assert!(paused.has_pending_notice);

    let explicit = handle
        .submit(Prompt::new("steer the sleeping worker"))
        .await
        .expect("explicit prompt admitted");
    let _ = collect_turn(explicit, &mut events, &mut received)
        .await
        .expect("explicit prompt completes");
    let rearmed = handle
        .observe_diagnostics()
        .await
        .expect("observe after explicit member wake");
    assert_eq!(
        rearmed.swarm_user_paused,
        Some(false),
        "steering a member clears the user-pause hold"
    );
    assert!(!rearmed.cancelled_by_user);
    tokio::time::timeout(Duration::from_secs(10), server.wait_for_requests(4))
        .await
        .expect("rearmed worker reaches the provider");
    let requests = server.requests();
    assert_eq!(
        requests.len(),
        4,
        "spawn, gated member, explicit turn and rearmed worker requests only: {requests:?}"
    );
    assert!(body_text(&requests[2].body).contains("interrupted mid-turn"));

    gate.notify_one();
    handle.shutdown().await.expect("shutdown succeeds");
}

async fn create_candidate_journal(fixture: &Fixture) -> SessionId {
    create_candidate_journal_with(fixture, MODEL, Mode::Coding).await
}

async fn create_candidate_journal_with(fixture: &Fixture, model: &str, mode: Mode) -> SessionId {
    let journal = SessionJournal::create(
        &fixture.paths,
        &fixture.project,
        Some(model.to_owned()),
        mode,
        Default::default(),
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("candidate journal");
    let id = journal.id().clone();
    journal.sync().await.expect("candidate header materialized");
    drop(journal);
    id
}

async fn fill_pending_publications_for_test(handle: &SessionHandle) -> usize {
    let mut accepted = 0;
    for index in 0..128 {
        match handle
            .inject_pressure_publication_for_test(format!("pressure-{index}"))
            .await
        {
            Ok(()) => accepted += 1,
            Err(SessionError::Busy(_)) => return accepted,
            Err(error) => panic!("unexpected pressure injection error: {error}"),
        }
    }
    panic!("publication pressure never filled");
}

#[tokio::test]
async fn cancel_all_racing_automatic_admission_prevents_provider_and_explicit_rearms_once() {
    let mut run = member_session(
        32,
        true,
        IdleWake::Automatic,
        vec![text_reply("explicit reply")],
    )
    .await;
    let handle = run.handle.as_ref().expect("controller");
    let (parked, release) = handle
        .arm_automatic_admission_park_for_test()
        .await
        .expect("automatic admission park armed");

    run.gate.notify_one();
    tokio::time::timeout(Duration::from_secs(5), parked)
        .await
        .expect("member wake reaches the automatic admission boundary")
        .expect("automatic admission park signal");

    let mut cancel = Box::pin(handle.cancel_all());
    assert!(
        matches!(
            futures_util::poll!(cancel.as_mut()),
            std::task::Poll::Pending
        ),
        "cancel_all waits for pause settlement while automatic admission is parked"
    );
    release.send(()).expect("release automatic admission");
    tokio::time::timeout(Duration::from_secs(5), cancel)
        .await
        .expect("cancel_all returns after automatic admission is released")
        .expect("cancel_all succeeds");

    let state = handle
        .observe_diagnostics()
        .await
        .expect("idle observation succeeds after cancelled automatic admission");
    assert!(
        state.cancelled_by_user,
        "cancel_all keeps the automatic turn suppressed"
    );
    assert_eq!(
        run.server.requests().len(),
        2,
        "cancelled automatic admission must not send a provider request"
    );

    let explicit = handle
        .submit(Prompt::new("explicit prompt"))
        .await
        .expect("explicit prompt is admitted after rearming");
    let mut received = Vec::new();
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        collect_turn(
            explicit,
            run.events.as_mut().expect("events"),
            &mut received,
        ),
    )
    .await
    .expect("explicit turn settles")
    .expect("explicit turn completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);

    let requests = run.server.requests();
    assert_eq!(
        requests.len(),
        3,
        "exactly one explicit provider request follows the cancelled automatic admission"
    );
    let last = body_text(&requests[2].body);
    assert_eq!(
        last.matches("child reply").count(),
        1,
        "the delivered member report is present exactly once: {last}"
    );
    let delivered_notices = received
        .iter()
        .filter(|record| {
            matches!(
                &record.kind,
                EventKind::Agent { event, .. }
                    if matches!(
                        event.as_ref(),
                        AgentEvent::AgentNoticeDelivered { agent } if agent == "a1"
                    )
            )
        })
        .count();
    assert_eq!(
        delivered_notices, 1,
        "the notice delivery event is published exactly once"
    );

    let handle = run.handle.take().expect("controller");
    handle.shutdown().await.expect("shutdown succeeds");
}

#[tokio::test]
async fn parked_cancel_all_does_not_cancel_a_later_explicit_turn() {
    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        text_reply("first reply").with_gate(Arc::clone(&gate)),
        text_reply("fresh reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.agents.wake_on_finish = false;
    settings.notify_on_exit = false;
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 32)
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;

    let first = handle
        .submit(Prompt::new("first prompt"))
        .await
        .expect("first prompt admitted");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(1))
        .await
        .expect("first provider request starts");

    let (parked, release) = handle.arm_cancel_all_signal_park_for_test();
    let mut cancel = Box::pin(handle.cancel_all());
    assert!(
        matches!(
            futures_util::poll!(cancel.as_mut()),
            std::task::Poll::Pending
        ),
        "cancel_all parks after cancelling the original root"
    );
    tokio::time::timeout(Duration::from_secs(5), parked)
        .await
        .expect("cancel_all reaches its signal park")
        .expect("park signal");
    assert_cancelled_ticket(
        tokio::time::timeout(Duration::from_secs(5), first.finish())
            .await
            .expect("first root settles cancelled"),
    );
    gate.notify_one();

    let hold = handle
        .hold_journal_write_containing_for_test("fresh prompt")
        .await
        .expect("fresh prompt commit held");
    let mut fresh_submit = Box::pin(handle.submit(Prompt::new("fresh prompt")));
    assert!(
        matches!(
            futures_util::poll!(fresh_submit.as_mut()),
            std::task::Poll::Pending
        ),
        "fresh submission waits on its held commit"
    );
    tokio::time::timeout(Duration::from_secs(5), hold.entered())
        .await
        .expect("fresh prompt commit reaches the hold");

    release.send(()).expect("resume original cancel_all");
    let cancel_finished = match futures_util::poll!(cancel.as_mut()) {
        std::task::Poll::Ready(result) => {
            result.expect("original cancel_all completes");
            true
        }
        std::task::Poll::Pending => false,
    };
    hold.release();

    let fresh = tokio::time::timeout(Duration::from_secs(5), fresh_submit)
        .await
        .expect("fresh submission returns after its commit is released")
        .expect("fresh submission admitted");
    let outcome = tokio::time::timeout(Duration::from_secs(10), fresh.finish())
        .await
        .expect("fresh turn settles")
        .expect("later explicit turn must not inherit the older cancellation");
    assert_eq!(outcome.finish, TurnFinish::Stop);
    if !cancel_finished {
        tokio::time::timeout(Duration::from_secs(5), cancel)
            .await
            .expect("original cancel_all returns")
            .expect("original cancel_all completes");
    }

    let requests = server.requests();
    assert_eq!(
        requests.len(),
        2,
        "the original cancelled request and the fresh explicit request only"
    );
    assert!(body_text(&requests[1].body).contains("fresh prompt"));

    handle.shutdown().await.expect("shutdown succeeds");
}

#[tokio::test]
async fn failed_pause_observer_survives_resume_with_independent_replacement() {
    let mut run = member_session(
        32,
        false,
        IdleWake::CallerDriven,
        vec![text_reply("replacement reply")],
    )
    .await;
    let replacement = create_candidate_journal(&run.fixture).await;
    let handle = run.handle.as_ref().expect("controller");

    handle
        .fail_journal_write_containing_for_test("member_state")
        .await
        .expect("failure injected");
    let hold = handle
        .hold_journal_write_containing_for_test("member_state")
        .await
        .expect("write held");

    let mut failed_cancel = Box::pin(handle.cancel_all());
    assert!(
        matches!(
            futures_util::poll!(failed_cancel.as_mut()),
            std::task::Poll::Pending
        ),
        "cancel_all waits for the held pause write"
    );
    tokio::time::timeout(Duration::from_secs(5), hold.entered())
        .await
        .expect("pause write reaches the hold");
    hold.release();
    let state = tokio::time::timeout(Duration::from_secs(5), handle.observe_diagnostics())
        .await
        .expect("actor completes the failed pause write")
        .expect("idle observation succeeds after failed pause");
    assert!(state.cancelled_by_user);

    tokio::time::timeout(Duration::from_secs(5), handle.resume(replacement.clone()))
        .await
        .expect("resume returns")
        .expect("resume succeeds onto an independent replacement journal");

    let error = tokio::time::timeout(Duration::from_secs(5), failed_cancel)
        .await
        .expect("delayed failed observer still resolves")
        .expect_err("the old failed pause must remain failed after resume");
    assert!(
        error.to_string().contains("injected journal write failure"),
        "original pause failure preserved: {error}"
    );

    let explicit = handle
        .submit(Prompt::new("replacement prompt"))
        .await
        .expect("replacement journal accepts an explicit prompt");
    let mut received = Vec::new();
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        collect_turn(
            explicit,
            run.events.as_mut().expect("events"),
            &mut received,
        ),
    )
    .await
    .expect("replacement turn settles")
    .expect("replacement turn completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);
    let requests = run.server.requests();
    assert!(
        requests
            .last()
            .is_some_and(|request| body_text(&request.body).contains("replacement prompt")),
        "replacement journal runs its own provider turn"
    );

    run.gate.notify_one();
    let handle = run.handle.take().expect("controller");
    tokio::time::timeout(Duration::from_secs(10), handle.shutdown())
        .await
        .expect("replacement shutdown returns")
        .expect("replacement shutdown succeeds independently of the old sealed journal");

    let reopened_old = SessionJournal::open(
        &run.fixture.paths,
        &run.session_id,
        &run.fixture.project,
        Arc::clone(&run.fixture.ledger),
    )
    .await
    .expect("old journal lock is released after replacement shutdown");
    let reopened_new = SessionJournal::open(
        &run.fixture.paths,
        &replacement,
        &run.fixture.project,
        Arc::clone(&run.fixture.ledger),
    )
    .await
    .expect("replacement journal is usable and released after shutdown");
    drop(reopened_old);
    drop(reopened_new);
}

#[tokio::test]
async fn abandoned_pause_before_failure_survives_replacement() {
    abandoned_pause_failure(false).await;
}

#[tokio::test]
async fn abandoned_pause_after_completion_survives_replacement() {
    abandoned_pause_failure(true).await;
}

async fn abandoned_pause_failure(drop_after_completion: bool) {
    let run = member_session(8, false, IdleWake::CallerDriven, Vec::new()).await;
    let replacement = create_candidate_journal(&run.fixture).await;
    let handle = run.handle.as_ref().expect("controller");
    handle
        .fail_journal_write_containing_for_test("member_state")
        .await
        .expect("inject failure");
    let hold = HeldWrite::new(handle, "member_state").await;
    let mut observer = Box::pin(handle.cancel_all());
    assert!(futures_util::poll!(observer.as_mut()).is_pending());
    hold.entered().await;
    if drop_after_completion {
        hold.release();
        handle
            .observe_diagnostics()
            .await
            .expect("actor completed pause settlement");
        drop(observer);
    } else {
        drop(observer);
        hold.release();
    }
    tokio::time::timeout(Duration::from_secs(10), handle.resume(replacement))
        .await
        .expect("resume settles")
        .expect("independent replacement accepted");
    let error = tokio::time::timeout(Duration::from_secs(10), handle.shutdown())
        .await
        .expect("cleanup settles without reads")
        .expect_err("unobserved pause failure must reach shutdown");
    assert!(
        matches!(&error, SessionError::Failed(cause) if cause.contains("injected journal write failure")),
        "{error}"
    );
}

#[tokio::test]
async fn pause_request_after_failure_waits_for_its_own_settlement() {
    let mut run = member_session(8, false, IdleWake::CallerDriven, Vec::new()).await;
    let handle = run.handle.as_ref().expect("controller");
    handle
        .fail_journal_write_containing_for_test("member_state")
        .await
        .expect("failure injected");
    let hold = handle
        .hold_journal_write_containing_for_test("member_state")
        .await
        .expect("write held");

    let mut first = Box::pin(handle.cancel_all());
    assert!(
        matches!(
            futures_util::poll!(first.as_mut()),
            std::task::Poll::Pending
        ),
        "first cancel_all waits for its failing write"
    );
    tokio::time::timeout(Duration::from_secs(5), hold.entered())
        .await
        .expect("failed write reaches the hold");
    hold.release();
    let first_error = tokio::time::timeout(Duration::from_secs(5), first)
        .await
        .expect("first cancel_all returns")
        .expect_err("first pause write fails");
    assert!(
        first_error
            .to_string()
            .contains("injected journal write failure")
    );

    let mut second = Box::pin(handle.cancel_all());
    assert!(
        matches!(
            futures_util::poll!(second.as_mut()),
            std::task::Poll::Pending
        ),
        "a later pause request must wait for its own actor settlement, not inherit an immediate old failure"
    );
    let second_error = tokio::time::timeout(Duration::from_secs(5), second)
        .await
        .expect("second cancel_all returns after actor settlement")
        .expect_err("the still-sealed journal fails this pause settlement too");
    assert!(
        second_error
            .to_string()
            .contains("injected journal write failure"),
        "failure cause preserved: {second_error}"
    );

    let shutdown_error = tokio::time::timeout(Duration::from_secs(10), handle.shutdown())
        .await
        .expect("shutdown returns")
        .expect_err("failed persistence remains a shutdown failure");
    assert!(
        shutdown_error
            .to_string()
            .contains("injected journal write failure")
    );
    wait_watch_closed(&mut run.watch_agents).await;
    run.gate.notify_one();
}

#[tokio::test]
async fn rejected_commands_do_not_rearm_automatic_wake() {
    let mut run = member_session(
        8,
        true,
        IdleWake::Automatic,
        vec![text_reply("explicit reply")],
    )
    .await;
    let handle = run.handle.as_ref().expect("controller");

    tokio::time::timeout(Duration::from_secs(5), handle.cancel_all())
        .await
        .expect("cancel_all returns")
        .expect("cancel_all succeeds");
    tokio::time::timeout(Duration::from_secs(5), async {
        run.watch_agents
            .wait_for(|snapshot| {
                snapshot
                    .value
                    .agents
                    .iter()
                    .any(|agent| agent.status == dx_core::subagent::ChildStatus::Paused)
            })
            .await
            .expect("agent watcher stays open")
    })
    .await
    .expect("member paused");
    tokio::time::timeout(Duration::from_secs(5), handle.wake_observed())
        .await
        .expect("cancelled member report reaches the idle actor");

    let first = handle.observe_diagnostics().await.expect("diagnostics");
    assert!(first.cancelled_by_user && first.wake_pending && first.has_pending_notice);
    assert_eq!(run.server.requests().len(), 2);

    let filled = fill_pending_publications_for_test(handle).await;
    assert!(filled > 0, "pressure records fill the publication budget");

    assert!(matches!(
        handle.submit(Prompt::new("   ")).await,
        Err(SessionError::InvalidInput(_))
    ));
    assert!(
        handle
            .observe_diagnostics()
            .await
            .expect("diagnostics after invalid submit")
            .cancelled_by_user,
        "rejected empty prompt must not rearm automatic wake"
    );

    let missing = SessionId::parse("missing-replacement").expect("valid missing id");
    assert!(handle.resume(missing).await.is_err());
    assert!(
        handle
            .observe_diagnostics()
            .await
            .expect("diagnostics after failed resume")
            .cancelled_by_user,
        "failed resume must not rearm automatic wake"
    );

    let pressured = handle.submit(Prompt::new("pressured prompt")).await;
    assert!(
        matches!(pressured, Err(SessionError::Busy(_))),
        "the saturated publication budget rejects the pressured prompt: {pressured:?}"
    );
    assert!(
        handle
            .observe_diagnostics()
            .await
            .expect("diagnostics after pressured rejection")
            .cancelled_by_user,
        "pressured rejection must not rearm automatic wake"
    );

    let mut warnings_seen = 0;
    tokio::time::timeout(Duration::from_secs(10), async {
        while warnings_seen < filled {
            let record = run
                .events
                .as_mut()
                .expect("events")
                .recv()
                .await
                .expect("stream open");
            if let EventKind::Agent { event, .. } = record.kind
                && matches!(
                    event.as_ref(),
                    AgentEvent::Warning { message } if message.starts_with("pressure-")
                )
            {
                warnings_seen += 1;
            }
        }
    })
    .await
    .expect("pressure records drain without reads blocking");

    let drained = handle
        .observe_diagnostics()
        .await
        .expect("diagnostics after draining the pressure");
    assert!(
        drained.cancelled_by_user,
        "rejected commands preserve suppression after pressure drains"
    );
    assert!(drained.wake_pending, "retained wake stays pending");
    assert_eq!(
        run.server.requests().len(),
        2,
        "draining the pressure must not start a paid automatic turn"
    );

    let explicit = handle
        .submit(Prompt::new("explicit prompt"))
        .await
        .expect("explicit prompt admitted");
    let mut received = Vec::new();
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        collect_turn(
            explicit,
            run.events.as_mut().expect("events"),
            &mut received,
        ),
    )
    .await
    .expect("explicit turn settles")
    .expect("explicit turn completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);
    let requests = run.server.requests();
    assert_eq!(
        requests.len(),
        3,
        "exactly one explicit turn runs after suppression is properly rearmed"
    );
    let last = body_text(&requests[2].body);
    assert_eq!(
        last.matches("interrupted mid-turn").count(),
        1,
        "retained cancelled-member report is delivered exactly once: {last}"
    );

    let handle = run.handle.take().expect("controller");
    handle.shutdown().await.expect("shutdown succeeds");
    run.gate.notify_one();
}

#[tokio::test]
async fn successful_mode_change_rearms_cancelled_automatic_wake() {
    let mut run = member_session(
        32,
        true,
        IdleWake::Automatic,
        vec![text_reply("auto after mode")],
    )
    .await;
    let handle = run.handle.as_ref().expect("controller");

    tokio::time::timeout(Duration::from_secs(5), handle.cancel_all())
        .await
        .expect("cancel_all returns")
        .expect("cancel_all succeeds");
    tokio::time::timeout(Duration::from_secs(5), async {
        run.watch_agents
            .wait_for(|snapshot| {
                snapshot
                    .value
                    .agents
                    .iter()
                    .any(|agent| agent.status == dx_core::subagent::ChildStatus::Paused)
            })
            .await
            .expect("agent watcher stays open")
    })
    .await
    .expect("member paused");
    tokio::time::timeout(Duration::from_secs(5), handle.wake_observed())
        .await
        .expect("cancelled member report reaches the idle actor");
    let suppressed = handle.observe_diagnostics().await.expect("diagnostics");
    assert!(suppressed.cancelled_by_user);
    assert!(suppressed.wake_pending);
    assert_eq!(run.server.requests().len(), 2);

    handle
        .set_mode(Mode::Plan)
        .await
        .expect("successful mode change re-arms automatic wake");
    tokio::time::timeout(Duration::from_secs(10), run.server.wait_for_requests(3))
        .await
        .expect("re-armed automatic wake reaches the provider");
    let requests = run.server.requests();
    assert_eq!(
        requests.len(),
        3,
        "one automatic notice turn follows the mode change"
    );
    let last = body_text(&requests[2].body);
    assert_eq!(
        last.matches("interrupted mid-turn").count(),
        1,
        "retained report is delivered once with the automatic turn: {last}"
    );

    let handle = run.handle.take().expect("controller");
    handle.shutdown().await.expect("shutdown succeeds");
    run.gate.notify_one();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_preempts_continuous_pause_requests_under_blocked_output() {
    let mut run = member_session(
        8,
        false,
        IdleWake::CallerDriven,
        vec![text_reply("root reply")],
    )
    .await;
    let handle = run.handle.take().expect("controller");

    for index in 0..10 {
        handle
            .queue(format!("blocked-{index}"))
            .await
            .expect("queued filler admitted");
    }

    let pause_hold = HeldWrite::new(&handle, "member_state").await;
    let (admission_parked, admission_release) = handle
        .arm_admission_park_for_test()
        .await
        .expect("admission park armed");

    let admission = Box::pin(handle.submit(Prompt::new("active barrier prompt")));
    let ticket = tokio::time::timeout(Duration::from_secs(5), admission)
        .await
        .expect("root admission returns")
        .expect("root prompt admitted");
    tokio::time::timeout(Duration::from_secs(5), admission_parked)
        .await
        .expect("root admission reaches the park")
        .expect("admission park signal");

    // Publish a pause request while the root turn is admitted and parked. The
    // actor enters its active publication barrier with this pause pending and
    // blocks settling it on the held member write.
    {
        let request = Box::pin(handle.cancel_all());
        let _ = request.now_or_never();
    }
    admission_release.send(()).expect("release admission park");
    tokio::time::timeout(Duration::from_secs(5), pause_hold.entered())
        .await
        .expect("active barrier loop reaches the pause write");

    let shutdown = handle.shutdown();
    tokio::pin!(shutdown);
    assert!(
        matches!(
            futures_util::poll!(shutdown.as_mut()),
            std::task::Poll::Pending
        ),
        "shutdown is pending while the actor is blocked in pause settlement"
    );
    // Model the worst-case interleaving of a producer that keeps pause
    // readiness true across every loop iteration without scheduler timing or
    // spinning threads. Restore the lifetime-priority check to observe the
    // deadlock avoided here.
    handle.force_pause_pending_for_test(true);
    pause_hold.release();

    let result = tokio::time::timeout(Duration::from_secs(10), shutdown).await;
    handle.force_pause_pending_for_test(false);
    result
        .expect("shutdown must preempt continuous pause requests in the publication barrier")
        .expect("shutdown succeeds");
    assert_cancelled_ticket(
        tokio::time::timeout(Duration::from_secs(5), ticket.finish())
            .await
            .expect("active ticket settles"),
    );
    run.gate.notify_one();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_preempts_continuous_pause_requests_while_agent_runs() {
    let root_gate = Arc::new(Notify::new());
    let mut run = member_session(
        8,
        false,
        IdleWake::CallerDriven,
        vec![text_reply("root reply").with_gate(Arc::clone(&root_gate))],
    )
    .await;
    let handle = run.handle.take().expect("controller");
    let root = handle
        .submit(Prompt::new("active running prompt"))
        .await
        .expect("active root prompt admitted");
    tokio::time::timeout(Duration::from_secs(10), run.server.wait_for_requests(3))
        .await
        .expect("root provider request is in flight");

    let pause_hold = HeldWrite::new(&handle, "member_state").await;
    let mut cancel = Box::pin(handle.cancel_all());
    assert!(
        matches!(
            futures_util::poll!(cancel.as_mut()),
            std::task::Poll::Pending
        ),
        "pause request waits for its own settlement"
    );
    tokio::time::timeout(Duration::from_secs(5), pause_hold.entered())
        .await
        .expect("running agent loop reaches the pause write");

    let shutdown = handle.shutdown();
    tokio::pin!(shutdown);
    assert!(
        matches!(
            futures_util::poll!(shutdown.as_mut()),
            std::task::Poll::Pending
        ),
        "shutdown is pending while the running turn's pause settlement is held"
    );
    // Keep pause readiness true across the next loop iteration after the held
    // write releases. Without the lifetime-priority check before the pause
    // fast path, the already-running loop spins without observing shutdown.
    handle.force_pause_pending_for_test(true);
    pause_hold.release();

    let result = tokio::time::timeout(Duration::from_secs(10), shutdown).await;
    handle.force_pause_pending_for_test(false);
    result
        .expect("shutdown must preempt continuous pause requests while the agent runs")
        .expect("shutdown succeeds");
    tokio::time::timeout(Duration::from_secs(5), cancel.as_mut())
        .await
        .expect("pause settlement completes")
        .expect("member pause succeeded");
    assert_cancelled_ticket(
        tokio::time::timeout(Duration::from_secs(5), root.finish())
            .await
            .expect("active root settles"),
    );
    run.gate.notify_one();
    root_gate.notify_one();
}

#[tokio::test]
async fn retired_journal_held_member_write_barriers_replacement_shutdown() {
    for late_failure in [false, true] {
        let server = TestServer::start(vec![tool_reply(
            "call-spawn",
            "spawn_agents",
            &json!({ "agents": [{ "prompt": "member task" }] }),
        )])
        .await;
        let fixture = Fixture::new();
        let mut settings = fixture.settings(server.base_url(), Mode::Coding);
        settings.max_steps = Some(1);
        settings.agents.wake_on_finish = false;
        settings.notify_on_exit = false;
        let options = fixture.options_with_wake(
            &settings,
            OpenTarget::New { lazy: true },
            IdleWake::CallerDriven,
        );
        let (handle, mut events) = super::actor::open_with_capacity(options, 16)
            .await
            .expect("open succeeds");
        let old_session =
            SessionId::parse(&initial_session_id(&mut events).await).expect("old session id");
        let replacement = create_candidate_journal(&fixture).await;

        if late_failure {
            handle
                .fail_journal_write_containing_for_test("member_added")
                .await
                .expect("late failure injected");
        }
        let hold = HeldWrite::new(&handle, "member_added").await;
        let mut barrier_observer = handle
            .watch_pending_write_barrier_for_test()
            .await
            .expect("pending-write barrier observer");

        let ticket = handle
            .submit(Prompt::new("spawn a held member"))
            .await
            .expect("prompt admitted");
        hold.entered().await;
        handle.cancel().await.expect("root cancellation sent");
        assert_cancelled_ticket(
            tokio::time::timeout(Duration::from_secs(5), ticket.finish())
                .await
                .expect("cancelled root settles"),
        );

        tokio::time::timeout(Duration::from_secs(5), handle.resume(replacement.clone()))
            .await
            .expect("resume returns while the old write is still held")
            .expect("replacement session resumes while the old write is still held");

        let shutdown = handle.shutdown();
        tokio::pin!(shutdown);
        assert!(
            matches!(
                futures_util::poll!(shutdown.as_mut()),
                std::task::Poll::Pending
            ),
            "replacement shutdown is pending while the retired journal write is held"
        );
        let barrier = barrier_observer.wait_for(|entered| *entered >= 1);
        tokio::pin!(barrier);
        tokio::select! {
            biased;
            reached = &mut barrier => {
                reached.expect("barrier observer stays open");
            }
            result = &mut shutdown => {
                hold.release();
                panic!(
                    "replacement shutdown completed without reaching the retired journal barrier \
                     (late_failure={late_failure}): {result:?}"
                );
            }
            () = tokio::time::sleep(Duration::from_secs(10)) => {
                hold.release();
                panic!(
                    "replacement shutdown waited without reaching the retired journal barrier \
                     (late_failure={late_failure})"
                );
            }
        }
        assert!(
            matches!(
                futures_util::poll!(shutdown.as_mut()),
                std::task::Poll::Pending
            ),
            "shutdown remains pending after the barrier is reached while the write is held"
        );
        hold.release();

        let result = tokio::time::timeout(Duration::from_secs(10), shutdown)
            .await
            .expect("replacement shutdown returns after release");
        if late_failure {
            let error = result.expect_err("late retired-journal failure is reported");
            assert!(
                error.to_string().contains("injected journal write failure"),
                "late failure cause preserved: {error}"
            );
        } else {
            result.expect("replacement shutdown succeeds after the late write lands");
        }

        let (reopened_old, old_loaded) = tokio::time::timeout(
            Duration::from_secs(5),
            SessionJournal::open(
                &fixture.paths,
                &old_session,
                &fixture.project,
                Arc::clone(&fixture.ledger),
            ),
        )
        .await
        .expect("old journal reopen returns immediately after shutdown")
        .expect("old journal lock released before terminal completion");
        let reopened_new = tokio::time::timeout(
            Duration::from_secs(5),
            SessionJournal::open(
                &fixture.paths,
                &replacement,
                &fixture.project,
                Arc::clone(&fixture.ledger),
            ),
        )
        .await
        .expect("replacement journal reopen returns immediately after shutdown")
        .expect("replacement journal lock released before terminal completion");
        if late_failure {
            assert!(
                old_loaded.members.is_empty(),
                "failed late member record is not persisted"
            );
        } else {
            assert_eq!(
                old_loaded
                    .members
                    .first()
                    .map(|member| member.request.id.as_str()),
                Some("a1"),
                "successful late member-added record is durable before terminal completion"
            );
        }
        drop(reopened_old);
        drop(reopened_new);
        drop(old_loaded);
    }
}

#[tokio::test]
async fn root_cancel_suppresses_automatic_wake_from_an_independently_finishing_member() {
    let root_gate = Arc::new(Notify::new());
    let mut run = member_session(
        32,
        true,
        IdleWake::Automatic,
        vec![
            text_reply("root reply").with_gate(Arc::clone(&root_gate)),
            text_reply("explicit reply"),
        ],
    )
    .await;
    let handle = run.handle.as_ref().expect("controller");

    let active = handle
        .submit(Prompt::new("active root prompt"))
        .await
        .expect("active root prompt admitted");
    tokio::time::timeout(Duration::from_secs(5), run.server.wait_for_requests(3))
        .await
        .expect("active root provider request starts");
    handle.cancel().await.expect("root cancellation sent");
    assert_cancelled_ticket(
        tokio::time::timeout(Duration::from_secs(5), active.finish())
            .await
            .expect("active root settles cancelled"),
    );
    root_gate.notify_one();

    run.gate.notify_one();
    tokio::time::timeout(Duration::from_secs(5), handle.wake_observed())
        .await
        .expect("independently finishing member reaches the idle actor");
    let state = handle
        .observe_diagnostics()
        .await
        .expect("idle diagnostics after root cancel");
    assert!(
        state.cancelled_by_user,
        "root-only cancel latches suppression for the later member report"
    );
    assert!(state.has_pending_notice, "member report stays retained");
    assert_eq!(
        run.server.requests().len(),
        3,
        "the member report must not start a paid automatic turn"
    );

    let explicit = handle
        .submit(Prompt::new("explicit prompt"))
        .await
        .expect("explicit prompt re-arms the session");
    let mut received = Vec::new();
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        collect_turn(
            explicit,
            run.events.as_mut().expect("events"),
            &mut received,
        ),
    )
    .await
    .expect("explicit turn settles")
    .expect("explicit turn completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);
    let requests = run.server.requests();
    assert_eq!(
        requests.len(),
        4,
        "exactly one explicit provider turn follows"
    );
    let last = body_text(&requests[3].body);
    assert_eq!(
        last.matches("child reply").count(),
        1,
        "the independently finished member report is delivered once: {last}"
    );

    let handle = run.handle.take().expect("controller");
    handle.shutdown().await.expect("shutdown succeeds");
}

#[tokio::test]
async fn process_exit_wake_is_suppressed_by_cancel_and_rearms_on_explicit_prompt() {
    let fixture = Fixture::new();
    let pidfile = fixture.temp.path().join("exit-test.pid");
    let gate = Arc::new(Notify::new());
    let command = format!("echo $$ > '{}'; exec sleep 300", pidfile.display());
    let server = TestServer::start(vec![
        tool_reply(
            "call-bash",
            "bash",
            &json!({ "command": command, "background": true }),
        ),
        text_reply("active reply").with_gate(Arc::clone(&gate)),
        text_reply("explicit reply"),
    ])
    .await;
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    settings.agents.wake_on_finish = false;
    settings.notify_on_exit = true;
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::Automatic,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 16)
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;

    let started = handle
        .submit(Prompt::new("start managed process"))
        .await
        .expect("process prompt admitted");
    let mut received = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(10),
        collect_turn(started, &mut events, &mut received),
    )
    .await
    .expect("process turn settles")
    .expect("process turn completes");
    let pid = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&pidfile)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("managed process writes its pid");
    assert!(process_exists(pid), "managed process is running");

    let active = handle
        .submit(Prompt::new("active root"))
        .await
        .expect("active prompt admitted");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(2))
        .await
        .expect("active prompt provider request starts");
    handle.cancel().await.expect("root cancel sent");
    assert_cancelled_ticket(
        tokio::time::timeout(Duration::from_secs(5), active.finish())
            .await
            .expect("active prompt settles cancelled"),
    );
    gate.notify_one();

    let status = std::process::Command::new("kill")
        .arg(pid.to_string())
        .status()
        .expect("kill command");
    assert!(status.success(), "managed process signalled to exit");
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let record = events.recv().await.expect("event stream stays open");
            if let EventKind::Agent { event, .. } = record.kind
                && matches!(
                    event.as_ref(),
                    AgentEvent::ProcessStatus { state, .. }
                        if *state != dx_core::event::ProcessState::Running
                )
            {
                return;
            }
        }
    })
    .await
    .expect("process exit status reaches the stream");

    let state = handle
        .observe_diagnostics()
        .await
        .expect("idle diagnostics after process exit");
    assert!(state.cancelled_by_user);
    assert!(
        !state.wake_pending,
        "process exit during cancellation must not schedule an automatic turn"
    );
    assert_eq!(
        server.requests().len(),
        2,
        "start turn and cancelled active request only; no exit-wake request"
    );

    let explicit = handle
        .submit(Prompt::new("explicit prompt"))
        .await
        .expect("explicit prompt re-arms the session");
    let mut received = Vec::new();
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        collect_turn(explicit, &mut events, &mut received),
    )
    .await
    .expect("explicit turn settles")
    .expect("explicit turn completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);
    let requests = server.requests();
    assert_eq!(
        requests.len(),
        3,
        "only the explicit prompt reaches the provider"
    );
    let delivered = received
        .iter()
        .filter(|record| {
            matches!(
                &record.kind,
                EventKind::Agent { event, .. }
                    if matches!(event.as_ref(), AgentEvent::ProcessNoticeDelivered { .. })
            )
        })
        .count();
    assert_eq!(
        delivered, 1,
        "the retained process exit notice is delivered exactly once on explicit rearm"
    );

    handle.shutdown().await.expect("shutdown succeeds");
}

struct HeldWrite {
    hold: Arc<crate::session::WriteHold>,
}

impl HeldWrite {
    async fn new(handle: &SessionHandle, needle: &str) -> Self {
        let hold = handle
            .hold_journal_write_containing_for_test(needle)
            .await
            .expect("journal write hold");
        Self { hold }
    }

    async fn entered(&self) {
        tokio::time::timeout(Duration::from_secs(10), self.hold.entered())
            .await
            .expect("held journal write reaches its hold");
    }

    fn release(&self) {
        self.hold.release();
    }
}

impl Drop for HeldWrite {
    fn drop(&mut self) {
        self.hold.release();
    }
}

#[tokio::test]
async fn resume_returns_to_the_immediately_previous_materialized_session() {
    let server =
        TestServer::start(vec![text_reply("seed reply"), text_reply("returned reply")]).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let owner_id = initial_session_id(&mut events).await;
    let owner = SessionId::parse(&owner_id).expect("owner id");
    wait_for_discovery_settled(&handle).await;

    let seed = handle
        .submit(Prompt::new("seed prompt"))
        .await
        .expect("seed prompt admitted");
    let mut received = Vec::new();
    let outcome = collect_turn(seed, &mut events, &mut received)
        .await
        .expect("seed turn completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);
    assert!(!fixture.journal_bytes(&owner).is_empty());

    let replacement = create_candidate_journal(&fixture).await;
    handle
        .resume(replacement)
        .await
        .expect("first switch to the replacement succeeds");
    handle
        .resume(owner.clone())
        .await
        .expect("returning directly to the immediate predecessor succeeds");

    let ticket = handle
        .submit(Prompt::new("returned prompt"))
        .await
        .expect("returned session accepts prompts");
    let mut received = Vec::new();
    let outcome = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("returned turn completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);
    let requests = server.requests();
    assert_eq!(requests.len(), 2, "seed and returned turn only");
    let last = body_text(&requests[1].body);
    assert_eq!(count_content(&requests[1].body, "seed prompt"), 1);
    assert_eq!(count_content(&requests[1].body, "returned prompt"), 1);
    assert!(last.contains("seed prompt") && last.contains("returned prompt"));

    handle.shutdown().await.expect("shutdown succeeds");
}

#[tokio::test]
async fn quiescent_retired_journal_releases_lock_while_replacement_is_active() {
    let server = TestServer::start(vec![
        text_reply("seed reply"),
        text_reply("replacement reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let owner = SessionId::parse(&initial_session_id(&mut events).await).expect("owner id");
    wait_for_discovery_settled(&handle).await;
    let seed = handle
        .submit(Prompt::new("seed prompt"))
        .await
        .expect("seed prompt admitted");
    let mut received = Vec::new();
    collect_turn(seed, &mut events, &mut received)
        .await
        .expect("seed turn completes");

    let replacement = create_candidate_journal(&fixture).await;
    handle
        .resume(replacement.clone())
        .await
        .expect("replacement resumes");
    let (reopened, loaded) = tokio::time::timeout(
        Duration::from_secs(5),
        SessionJournal::open(
            &fixture.paths,
            &owner,
            &fixture.project,
            Arc::clone(&fixture.ledger),
        ),
    )
    .await
    .expect("quiescent writer lock is already released")
    .expect("retired journal opens while replacement remains active");
    assert!(
        loaded
            .conversation
            .messages()
            .iter()
            .any(|message| message.text() == "seed prompt"),
        "retired journal remains intact"
    );
    let mut context_watch = handle.watch_context();
    let active_context = tokio::time::timeout(
        Duration::from_secs(5),
        context_watch.wait_for(|snapshot| {
            snapshot.value.session_id.as_deref() == Some(replacement.to_string().as_str())
        }),
    )
    .await
    .expect("context snapshot refreshes for an active replacement")
    .expect("context watch stays open")
    .clone();
    assert_eq!(
        active_context.value.session_id.as_deref(),
        Some(replacement.to_string().as_str()),
        "the replacement session is still active"
    );
    let ticket = handle
        .submit(Prompt::new("replacement prompt"))
        .await
        .expect("replacement still accepts prompts");
    let mut received = Vec::new();
    let outcome = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("replacement turn completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(count_content(&requests[1].body, "replacement prompt"), 1);
    assert_eq!(count_content(&requests[1].body, "seed prompt"), 0);
    drop(reopened);
    drop(loaded);
    handle.shutdown().await.expect("shutdown succeeds");
}

#[tokio::test]
async fn held_retired_journal_finishes_before_returning_to_its_session() {
    let server = TestServer::start(vec![
        tool_reply(
            "call-spawn",
            "spawn_agents",
            &json!({ "agents": [{ "prompt": "member task" }] }),
        ),
        text_reply("returned reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    settings.agents.wake_on_finish = false;
    settings.notify_on_exit = false;
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 16)
        .await
        .expect("open succeeds");
    let owner = SessionId::parse(&initial_session_id(&mut events).await).expect("owner id");
    wait_for_discovery_settled(&handle).await;
    let hold = HeldWrite::new(&handle, "member_added").await;
    let mut barrier_observer = handle
        .watch_pending_write_barrier_for_test()
        .await
        .expect("barrier observer");

    let ticket = handle
        .submit(Prompt::new("spawn a held member"))
        .await
        .expect("prompt admitted");
    hold.entered().await;
    handle.cancel().await.expect("root cancellation sent");
    assert_cancelled_ticket(
        tokio::time::timeout(Duration::from_secs(5), ticket.finish())
            .await
            .expect("cancelled root settles"),
    );

    let replacement = create_candidate_journal(&fixture).await;
    handle
        .resume(replacement)
        .await
        .expect("replacement resumes while the old write is held");

    let returning = handle.resume(owner.clone());
    tokio::pin!(returning);
    assert!(
        matches!(
            futures_util::poll!(returning.as_mut()),
            std::task::Poll::Pending
        ),
        "returning to the predecessor waits for its retired journal at the held write"
    );
    tokio::time::timeout(
        Duration::from_secs(5),
        barrier_observer.wait_for(|entered| *entered >= 1),
    )
    .await
    .expect("the retired journal reaches its pending-write barrier")
    .expect("barrier observer stays open");
    assert!(
        matches!(
            futures_util::poll!(returning.as_mut()),
            std::task::Poll::Pending
        ),
        "the lock remains held while the retired write is held"
    );
    hold.release();
    tokio::time::timeout(Duration::from_secs(10), returning)
        .await
        .expect("returning resume completes after release")
        .expect("returning to A succeeds once its retired barrier finishes");

    let ticket = handle
        .submit(Prompt::new("after returning"))
        .await
        .expect("returned session accepts prompts");
    let mut received = Vec::new();
    let outcome = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("returned turn completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(count_content(&requests[1].body, "after returning"), 1);
    handle.shutdown().await.expect("shutdown succeeds");
}

#[tokio::test]
async fn unobserved_late_failure_before_retirement_snapshot_is_not_erased() {
    let server = TestServer::start(vec![tool_reply(
        "call-spawn",
        "spawn_agents",
        &json!({ "agents": [{ "prompt": "member task" }] }),
    )])
    .await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    settings.agents.wake_on_finish = false;
    settings.notify_on_exit = false;
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 16)
        .await
        .expect("open succeeds");
    let old_id = SessionId::parse(&initial_session_id(&mut events).await).expect("old id");
    wait_for_discovery_settled(&handle).await;
    handle
        .fail_journal_write_containing_for_test("member_added")
        .await
        .expect("failure injected");
    let hold = HeldWrite::new(&handle, "member_added").await;

    let ticket = handle
        .submit(Prompt::new("spawn a failed held member"))
        .await
        .expect("prompt admitted");
    hold.entered().await;
    handle.cancel().await.expect("root cancellation sent");
    assert_cancelled_ticket(
        tokio::time::timeout(Duration::from_secs(5), ticket.finish())
            .await
            .expect("cancelled root settles"),
    );
    hold.release();
    drop(hold);
    handle
        .wait_for_journal_idle_for_test()
        .await
        .expect("held append job finishes before retirement snapshot");

    let replacement = create_candidate_journal(&fixture).await;
    tokio::time::timeout(Duration::from_secs(5), handle.resume(replacement.clone()))
        .await
        .expect("replacement resume returns")
        .expect("replacement session resumes");
    let error = tokio::time::timeout(Duration::from_secs(10), handle.shutdown())
        .await
        .expect("replacement shutdown returns")
        .expect_err("the unobserved retired journal failure must not be erased");
    assert!(
        error.to_string().contains("injected journal write failure"),
        "original cause preserved: {error}"
    );
    let (reopened_old, loaded_old) = tokio::time::timeout(
        Duration::from_secs(5),
        SessionJournal::open(
            &fixture.paths,
            &old_id,
            &fixture.project,
            Arc::clone(&fixture.ledger),
        ),
    )
    .await
    .expect("old journal lock released")
    .expect("old journal reopens");
    assert!(
        loaded_old.members.is_empty(),
        "the failed member-added record is not durable"
    );
    let reopened_new = tokio::time::timeout(
        Duration::from_secs(5),
        SessionJournal::open(
            &fixture.paths,
            &replacement,
            &fixture.project,
            Arc::clone(&fixture.ledger),
        ),
    )
    .await
    .expect("replacement journal lock released")
    .expect("replacement journal reopens");
    drop(reopened_old);
    drop(loaded_old);
    drop(reopened_new);
}

#[tokio::test]
async fn reported_retirement_failure_rejects_once_then_recovery_resumes() {
    let server = TestServer::start(vec![
        tool_reply(
            "call-spawn",
            "spawn_agents",
            &json!({ "agents": [{ "prompt": "member task" }] }),
        ),
        text_reply("C reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    settings.agents.wake_on_finish = false;
    settings.notify_on_exit = false;
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 16)
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;
    let mut barrier_observer = handle
        .watch_pending_write_barrier_for_test()
        .await
        .expect("barrier observer");
    handle
        .fail_journal_write_containing_for_test("member_added")
        .await
        .expect("failure injected");
    let hold = HeldWrite::new(&handle, "member_added").await;

    let ticket = handle
        .submit(Prompt::new("spawn a held member"))
        .await
        .expect("prompt admitted");
    hold.entered().await;
    handle.cancel().await.expect("root cancellation sent");
    assert_cancelled_ticket(
        tokio::time::timeout(Duration::from_secs(5), ticket.finish())
            .await
            .expect("cancelled root settles"),
    );
    let middle = create_candidate_journal(&fixture).await;
    handle
        .resume(middle)
        .await
        .expect("middle session resumes while write is held");
    let third = create_candidate_journal(&fixture).await;

    let state_before_failed_attempt = handle
        .observe_state()
        .await
        .expect("middle state before failed retirement resume");
    let first_attempt = handle.resume(third.clone());
    tokio::pin!(first_attempt);
    assert!(
        matches!(
            futures_util::poll!(first_attempt.as_mut()),
            std::task::Poll::Pending
        ),
        "the next resume waits for the retired journal barrier"
    );
    tokio::time::timeout(
        Duration::from_secs(5),
        barrier_observer.wait_for(|entered| *entered >= 1),
    )
    .await
    .expect("retired barrier is reached")
    .expect("barrier observer stays open");
    hold.release();
    drop(hold);
    let error = tokio::time::timeout(Duration::from_secs(10), first_attempt)
        .await
        .expect("failed retirement resume returns")
        .expect_err("new retirement failure rejects the current resume");
    assert!(
        error.to_string().contains("injected journal write failure"),
        "retirement cause preserved: {error}"
    );
    assert_eq!(
        handle
            .observe_state()
            .await
            .expect("middle state after failed retirement resume"),
        state_before_failed_attempt,
        "a rejected retirement resume leaves the active session unchanged"
    );

    tokio::time::timeout(Duration::from_secs(5), handle.resume(third.clone()))
        .await
        .expect("retry resume returns")
        .expect("after reporting the failure once, a healthy replacement resumes");
    let mut context = handle.watch_context();
    tokio::time::timeout(
        Duration::from_secs(5),
        context.wait_for(|snapshot| {
            snapshot.value.session_id.as_deref() == Some(third.to_string().as_str())
        }),
    )
    .await
    .expect("retry activates the requested session")
    .expect("context watcher stays open");

    let ticket = handle
        .submit(Prompt::new("prompt in recovered session"))
        .await
        .expect("recovered session accepts prompts");
    let mut received = Vec::new();
    let outcome = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("recovered turn completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        count_content(&requests[1].body, "prompt in recovered session"),
        1
    );
    let terminal = handle
        .shutdown()
        .await
        .expect_err("the promised terminal error remains observable");
    assert!(
        terminal
            .to_string()
            .contains("injected journal write failure"),
        "terminal cause preserved: {terminal}"
    );
}

#[tokio::test]
async fn watchdog_join_failure_rejects_resume_without_applying_candidate_policy() {
    let server = TestServer::start_with_models(
        vec![text_reply("seed reply"), text_reply("owner reply")],
        &["vendor/model-a", "vendor/model-b"],
    )
    .await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.agents.wake_on_finish = false;
    settings.notify_on_exit = false;
    let options = fixture.options_with_capabilities(
        &settings,
        OpenTarget::New { lazy: true },
        Capabilities {
            questions: None,
            idle_wake: IdleWake::CallerDriven,
            resume: ResumeRestrictions {
                refuse_active_swarm: false,
                refuse_pending_input: true,
            },
        },
    );
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let owner = SessionId::parse(&initial_session_id(&mut events).await).expect("owner id");
    wait_for_discovery_settled(&handle).await;
    let seed = handle
        .submit(Prompt::new("seed owner"))
        .await
        .expect("seed prompt admitted");
    let mut received = Vec::new();
    collect_turn(seed, &mut events, &mut received)
        .await
        .expect("seed turn completes");

    let state_before = handle.observe_state().await.expect("state before");
    let agents_watch = handle.watch_agents();
    let queue_watch = handle.watch_queue();
    let tasks_watch = handle.watch_tasks();
    let processes_watch = handle.watch_processes();
    let mut context_watch = handle.watch_context();
    let context_before = tokio::time::timeout(
        Duration::from_secs(5),
        context_watch.wait_for(|snapshot| {
            snapshot.value.session_id.as_deref() == Some(owner.to_string().as_str())
        }),
    )
    .await
    .expect("context snapshot settles for the owner")
    .expect("context watch stays open")
    .clone();
    let agents_before = agents_watch.borrow().clone();
    let queue_before = queue_watch.borrow().clone();
    let tasks_before = tasks_watch.borrow().clone();
    let processes_before = processes_watch.borrow().clone();
    let owner_bytes_before = fixture.journal_bytes(&owner);

    let candidate =
        create_candidate_journal_with(&fixture, "litellm:vendor/model-b", Mode::Plan).await;
    let candidate_bytes_before = fixture.journal_bytes(&candidate);
    let restricted = create_candidate_journal(&fixture).await;
    {
        let journal = SessionJournal::open(
            &fixture.paths,
            &restricted,
            &fixture.project,
            Arc::clone(&fixture.ledger),
        )
        .await
        .expect("restricted candidate")
        .0;
        journal
            .append_durable(JournalRecord::QueueAdded {
                id: "queued-restricted".to_owned(),
                text: "pending".to_owned(),
            })
            .await
            .expect("queue record");
        journal.sync().await.expect("restricted journal sync");
    }
    let restricted_bytes = fixture.journal_bytes(&restricted);

    handle
        .fail_next_watchdog_stop_for_test()
        .await
        .expect("watchdog failure armed");
    let error = handle
        .resume(candidate.clone())
        .await
        .expect_err("failing watchdog join rejects resume");
    assert!(
        error.to_string().contains("watchdog"),
        "watchdog error preserved: {error}"
    );

    let state_after = handle.observe_state().await.expect("state after");
    assert_eq!(
        state_after, state_before,
        "mode/model/effort remain the owner's"
    );
    assert_eq!(
        *context_watch.borrow(),
        context_before,
        "context watch unchanged"
    );
    assert_eq!(
        *agents_watch.borrow(),
        agents_before,
        "agents watch unchanged"
    );
    assert_eq!(*queue_watch.borrow(), queue_before, "queue watch unchanged");
    assert_eq!(*tasks_watch.borrow(), tasks_before, "tasks watch unchanged");
    assert_eq!(
        *processes_watch.borrow(),
        processes_before,
        "processes watch unchanged"
    );
    assert_eq!(
        fixture.journal_bytes(&owner),
        owner_bytes_before,
        "owner journal bytes unchanged"
    );
    assert_eq!(
        fixture.journal_bytes(&candidate),
        candidate_bytes_before,
        "candidate journal bytes unchanged"
    );
    let restricted_error = handle
        .resume(restricted.clone())
        .await
        .expect_err("resume restrictions still apply to the owner");
    assert!(
        restricted_error
            .to_string()
            .contains("pending queued input"),
        "restrictions preserved: {restricted_error}"
    );
    assert_eq!(
        fixture.journal_bytes(&restricted),
        restricted_bytes,
        "refused restricted candidate untouched"
    );

    let ticket = handle
        .submit(Prompt::new("owner still works"))
        .await
        .expect("owner still accepts prompts");
    let mut received = Vec::new();
    let outcome = collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("owner turn completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(count_content(&requests[1].body, "owner still works"), 1);
    let observed = handle.observe_state().await.expect("observed owner");
    assert_eq!(observed.model, state_before.model);
    assert_eq!(observed.session_mode, Mode::Coding);
    assert_eq!(observed.policy_mode, Mode::Coding);
    handle.shutdown().await.expect("shutdown succeeds");
}

#[tokio::test]
async fn stopped_task_writer_rejects_resume_before_mutation_and_fails_terminal() {
    let server = TestServer::start(vec![text_reply("seed reply"), text_reply("owner reply")]).await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.agents.wake_on_finish = false;
    settings.notify_on_exit = false;
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let owner = SessionId::parse(&initial_session_id(&mut events).await).expect("owner id");
    wait_for_discovery_settled(&handle).await;
    let seed = handle
        .submit(Prompt::new("seed owner"))
        .await
        .expect("seed prompt admitted");
    let mut received = Vec::new();
    collect_turn(seed, &mut events, &mut received)
        .await
        .expect("seed turn completes");
    let state_before = handle.observe_state().await.expect("state before");
    let owner_bytes_before = fixture.journal_bytes(&owner);
    let candidate = create_candidate_journal(&fixture).await;
    let candidate_bytes_before = fixture.journal_bytes(&candidate);

    handle
        .stop_task_writer_for_test()
        .await
        .expect("task writer stopped");
    let error = handle
        .resume(candidate.clone())
        .await
        .expect_err("task writer barrier failure must reject the resume");
    assert!(
        error.to_string().contains("task writer"),
        "task writer barrier error preserved: {error}"
    );
    assert_eq!(
        handle.observe_state().await.expect("state after"),
        state_before,
        "failed resume leaves policy unchanged"
    );
    assert_eq!(
        fixture.journal_bytes(&owner),
        owner_bytes_before,
        "owner journal unchanged"
    );
    assert_eq!(
        fixture.journal_bytes(&candidate),
        candidate_bytes_before,
        "candidate journal unchanged"
    );
    let terminal = handle
        .shutdown()
        .await
        .expect_err("cleanup reports the same stopped writer");
    assert!(
        terminal.to_string().contains("task writer"),
        "cleanup error preserved: {terminal}"
    );
}

#[tokio::test]
async fn task_writer_death_between_resume_barriers_closes_owner() {
    let mut run = member_session(
        8,
        false,
        IdleWake::CallerDriven,
        vec![
            tool_reply("create", "task_create", &json!({"title":"owner task"})),
            tool_reply(
                "unexpected",
                "task_create",
                &json!({"title":"unexpected task"}),
            ),
        ],
    )
    .await;
    let handle = run.handle.as_ref().expect("controller");
    let mut tasks = handle.watch_tasks();
    let seed = handle
        .submit(Prompt::new("create owner task"))
        .await
        .expect("seed admitted");
    collect_turn(seed, run.events.as_mut().expect("events"), &mut Vec::new())
        .await
        .expect("seed completed");
    let graph = tokio::time::timeout(
        Duration::from_secs(5),
        tasks.wait_for(|s| !s.value.tasks.is_empty()),
    )
    .await
    .expect("task visible")
    .expect("watch open")
    .clone();
    let requests = run.server.requests().len();
    let candidate = create_candidate_journal_with(&run.fixture, MODEL, Mode::Plan).await;
    run.fixture.append_torn_tail(&candidate);
    let before = run.fixture.journal_bytes(&candidate);
    let writer = handle.task_writer_for_test().await.expect("writer");
    let hold = HeldWrite::new(handle, "member_state").await;
    // The old member pause cannot start until preflight acknowledges. Hold
    // it until the writer has actually dropped its receiver.
    let (resume, ()) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(handle.resume(candidate.clone()), async {
            hold.entered().await;
            writer
                .send(crate::spawner::TaskWrite::Stop)
                .expect("stop after preflight");
            writer.closed().await;
            hold.release();
        })
    })
    .await
    .expect("replacement settles");
    assert!(
        matches!(&resume, Err(SessionError::Failed(cause)) if cause == "the task writer stopped"),
        "{resume:?}"
    );
    assert!(
        matches!(
            handle.submit(Prompt::new("must not create a task")).await,
            Err(SessionError::Closed)
        ),
        "abandoned owner accepted work"
    );
    let (first, second) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(handle.shutdown(), handle.shutdown())
    })
    .await
    .expect("cleanup settles without reading output");
    for result in [first, second] {
        assert!(
            matches!(&result, Err(SessionError::Failed(cause)) if cause == "the task writer stopped"),
            "{result:?}"
        );
    }
    assert_eq!(run.server.requests().len(), requests);
    assert_eq!(tasks.borrow().value, graph.value);
    assert_eq!(run.fixture.journal_bytes(&candidate), before);
    for id in [&run.session_id, &candidate] {
        SessionJournal::open(
            &run.fixture.paths,
            id,
            &run.fixture.project,
            Arc::clone(&run.fixture.ledger),
        )
        .await
        .expect("journal lock released");
    }
}

#[tokio::test]
async fn pause_announcement_pressured_boundary_survives_release_order_and_epoch() {
    let mut run = member_session(8, false, IdleWake::CallerDriven, Vec::new()).await;
    let handle = run.handle.as_ref().expect("controller");
    let old_epoch = handle.watch_context().borrow().epoch;
    let filled = fill_publication_outbox(handle).await;
    assert!(filled > 0, "stream and outbox fill without reading");
    let events = run.events.as_mut().expect("events");

    tokio::time::timeout(Duration::from_secs(5), handle.cancel_all())
        .await
        .expect("cancel_all returns under saturated output")
        .expect("cancel_all settles the member pause");
    tokio::time::timeout(Duration::from_secs(5), async {
        run.watch_agents
            .wait_for(|snapshot| {
                snapshot
                    .value
                    .agents
                    .iter()
                    .any(|agent| agent.status == dx_core::subagent::ChildStatus::Paused)
            })
            .await
            .expect("agent watcher stays open")
    })
    .await
    .expect("member paused under saturated output");

    let mut paused_sequence = Vec::new();
    let mut warning_seen = false;

    tokio::time::timeout(Duration::from_secs(10), async {
        while paused_sequence.is_empty() {
            let record = events.recv().await.expect("event stream stays open");
            if let EventKind::Agent { event, .. } = &record.kind
                && matches!(
                    event.as_ref(),
                    AgentEvent::MemberState { agent, status, .. }
                        if agent == "a1" && *status == dx_core::subagent::ChildStatus::Paused
                )
            {
                assert_eq!(record.epoch, old_epoch);
                paused_sequence.push((record.seq, record.epoch));
            }
        }
    })
    .await
    .expect("pressured pause announcement is emitted after capacity frees");

    loop {
        match handle
            .inject_pressure_publication_for_test("after-pause ordinary")
            .await
        {
            Ok(()) => break,
            Err(SessionError::Busy(_)) => {
                let record = tokio::time::timeout(Duration::from_secs(5), events.recv())
                    .await
                    .expect("event stream progresses")
                    .expect("event stream stays open");
                if let EventKind::Agent { event, .. } = &record.kind
                    && matches!(
                        event.as_ref(),
                        AgentEvent::MemberState { agent, status, .. }
                            if agent == "a1" && *status == dx_core::subagent::ChildStatus::Paused
                    )
                {
                    assert_eq!(record.epoch, old_epoch);
                    paused_sequence.push((record.seq, record.epoch));
                }
            }
            Err(error) => panic!("unexpected injection error: {error}"),
        }
    }

    let replacement = create_candidate_journal(&run.fixture).await;
    let mut warning_sequence = None;
    let mut resumed_sequence = None;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match handle.resume(replacement.clone()).await {
                Ok(()) => break,
                Err(SessionError::Busy(_)) => {
                    let record = events.recv().await.expect("event stream stays open");
                    if let EventKind::Agent { event, .. } = &record.kind
                        && matches!(
                            event.as_ref(),
                            AgentEvent::MemberState { agent, status, .. }
                                if agent == "a1"
                                    && *status == dx_core::subagent::ChildStatus::Paused
                        )
                    {
                        assert_eq!(record.epoch, old_epoch);
                        paused_sequence.push((record.seq, record.epoch));
                    } else if let EventKind::Agent { event, .. } = &record.kind
                        && matches!(
                            event.as_ref(),
                            AgentEvent::Warning { message }
                                if message == "after-pause ordinary"
                        )
                    {
                        warning_sequence = Some(record.seq);
                        assert_eq!(record.epoch, old_epoch);
                        warning_seen = true;
                    }
                }
                Err(error) => panic!("unexpected resume error while draining: {error}"),
            }
        }
    })
    .await
    .expect("resume completes while capacity drains");

    tokio::time::timeout(Duration::from_secs(10), async {
        while resumed_sequence.is_none() {
            let record = events.recv().await.expect("event stream stays open");
            if let EventKind::Agent { event, .. } = &record.kind {
                if matches!(
                    event.as_ref(),
                    AgentEvent::MemberState { agent, status, .. }
                        if agent == "a1" && *status == dx_core::subagent::ChildStatus::Paused
                ) {
                    paused_sequence.push((record.seq, record.epoch));
                } else if matches!(
                    event.as_ref(),
                    AgentEvent::Warning { message } if message == "after-pause ordinary"
                ) {
                    assert_eq!(record.epoch, old_epoch);
                    warning_seen = true;
                    warning_sequence = Some(record.seq);
                }
            } else if matches!(
                &record.kind,
                EventKind::Transition(SessionTransition::SessionChanged { session_id })
                    if session_id == &replacement.to_string()
            ) {
                assert!(record.epoch > old_epoch, "resume opens the next epoch");
                resumed_sequence = Some(record.seq);
                assert_eq!(record.epoch, old_epoch + 1);
            }
        }
    })
    .await
    .expect("replacement transitions drain under blocked output");

    assert_eq!(
        paused_sequence.len(),
        1,
        "member pause announcement is delivered exactly once: {paused_sequence:?}"
    );
    assert!(warning_seen, "intervening ordinary record delivered");
    let (pause_seq, pause_epoch) = paused_sequence[0];
    assert_eq!(
        pause_epoch, old_epoch,
        "pause announcement stays in the old epoch"
    );
    let warning_seq = warning_sequence.expect("ordinary warning sequence");
    let new_epoch_seq = resumed_sequence.expect("new epoch transition sequence");
    assert!(
        pause_seq < warning_seq && warning_seq < new_epoch_seq,
        "pause precedes the intervening ordinary record and later epoch: {pause_seq} < {warning_seq} < {new_epoch_seq}"
    );

    let handle = run.handle.take().expect("controller");
    handle.shutdown().await.expect("shutdown succeeds");
    run.gate.notify_one();
}

#[tokio::test]
async fn member_wake_is_refused_while_pause_announcement_is_pending() {
    let mut run = member_session(
        8,
        false,
        IdleWake::CallerDriven,
        vec![text_reply("after gate reply")],
    )
    .await;
    let handle = run.handle.as_ref().expect("controller");
    let filled = fill_publication_outbox(handle).await;
    assert!(filled > 0);
    tokio::time::timeout(Duration::from_secs(5), handle.cancel_all())
        .await
        .expect("cancel_all returns")
        .expect("member pause settled");
    let refused = handle
        .steer_member_for_test("a1", "wake while pause announcement pending")
        .await;
    assert!(
        matches!(refused, Err(SessionError::Busy(ref message)) if message.contains("pause announcement")),
        "real member wake source must be refused while its pause announcement is pending: {refused:?}"
    );

    let events = run.events.as_mut().expect("events");
    let mut paused = 0;
    tokio::time::timeout(Duration::from_secs(10), async {
        while paused == 0 {
            let record = events.recv().await.expect("event stream stays open");
            if let EventKind::Agent { event, .. } = &record.kind
                && matches!(
                    event.as_ref(),
                    AgentEvent::MemberState { agent, status, .. }
                        if agent == "a1" && *status == dx_core::subagent::ChildStatus::Paused
                )
            {
                paused += 1;
            }
        }
    })
    .await
    .expect("pause announcement reaches the reader");

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match handle
                .steer_member_for_test("a1", "wake after pause announcement")
                .await
            {
                Ok(()) => break,
                Err(SessionError::Busy(message)) if message.contains("pause announcement") => {
                    tokio::task::yield_now().await;
                }
                Err(error) => panic!("member wake after publication failed: {error}"),
            }
        }
    })
    .await
    .expect("gate clears once the pause announcement is published");
    tokio::time::timeout(Duration::from_secs(10), run.server.wait_for_requests(3))
        .await
        .expect("woken member reaches the provider after the gate clears");

    let handle = run.handle.take().expect("controller");
    handle.shutdown().await.expect("shutdown succeeds");
    run.gate.notify_one();
}

#[tokio::test]
async fn repeated_alternating_resumes_release_locks_and_preserve_history() {
    let server = TestServer::start(vec![
        text_reply("A first"),
        text_reply("B first"),
        text_reply("A second"),
        text_reply("B second"),
    ])
    .await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let owner = SessionId::parse(&initial_session_id(&mut events).await).expect("owner id");
    wait_for_discovery_settled(&handle).await;
    let mut context = handle.watch_context();

    let seed = handle
        .submit(Prompt::new("A one"))
        .await
        .expect("A seed admitted");
    let mut received = Vec::new();
    collect_turn(seed, &mut events, &mut received)
        .await
        .expect("A seed completes");
    let mut last_epoch = context.borrow().epoch;

    let other = create_candidate_journal(&fixture).await;
    let switches = [
        (other.clone(), "B one"),
        (owner.clone(), "A two"),
        (other.clone(), "B two"),
    ];
    for (target, prompt) in &switches {
        handle
            .resume(target.clone())
            .await
            .expect("alternating resume succeeds");
        tokio::time::timeout(
            Duration::from_secs(5),
            context.wait_for(|snapshot| {
                snapshot.value.session_id.as_deref() == Some(target.to_string().as_str())
                    && snapshot.epoch > last_epoch
            }),
        )
        .await
        .expect("context tracks the active session")
        .expect("context watcher stays open");
        last_epoch = context.borrow().epoch;
        assert!(
            matches!(
                SessionJournal::open(
                    &fixture.paths,
                    target,
                    &fixture.project,
                    Arc::clone(&fixture.ledger)
                )
                .await,
                Err(SessionError::InUse(_))
            ),
            "active journal must retain its exclusive lock"
        );
        if target == &owner {
            let (journal, loaded) = tokio::time::timeout(
                Duration::from_secs(5),
                SessionJournal::open(
                    &fixture.paths,
                    &other,
                    &fixture.project,
                    Arc::clone(&fixture.ledger),
                ),
            )
            .await
            .expect("quiescent B lock released while A is active")
            .expect("quiescent B opens while A is active");
            let texts = loaded
                .conversation
                .messages()
                .iter()
                .map(|message| message.text().to_owned())
                .collect::<Vec<_>>();
            assert!(texts.iter().any(|text| text == "B one"), "{texts:?}");
            drop(journal);
            drop(loaded);
        }
        let ticket = handle
            .submit(Prompt::new((*prompt).to_owned()))
            .await
            .expect("alternating prompt admitted");
        let mut received = Vec::new();
        collect_turn(ticket, &mut events, &mut received)
            .await
            .expect("alternating turn completes");
    }

    let (journal, loaded) = tokio::time::timeout(
        Duration::from_secs(5),
        SessionJournal::open(
            &fixture.paths,
            &owner,
            &fixture.project,
            Arc::clone(&fixture.ledger),
        ),
    )
    .await
    .expect("quiescent A lock released while final B is active")
    .expect("quiescent A opens while B is active");
    let texts = loaded
        .conversation
        .messages()
        .iter()
        .map(|message| message.text().to_owned())
        .collect::<Vec<_>>();
    assert!(
        texts.iter().any(|text| text == "A one") && texts.iter().any(|text| text == "A two"),
        "A retains both of its prompts: {texts:?}"
    );
    assert!(
        !texts.iter().any(|text| text == "B one" || text == "B two"),
        "A never receives B prompts: {texts:?}"
    );
    drop(journal);
    drop(loaded);

    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    let last_a = body_text(&requests[2].body);
    assert!(last_a.contains("A one") && last_a.contains("A two") && !last_a.contains("B one"));
    let last_b = body_text(&requests[3].body);
    assert!(last_b.contains("B one") && last_b.contains("B two") && !last_b.contains("A two"));

    handle.shutdown().await.expect("shutdown succeeds");
}

#[tokio::test]
async fn process_exit_during_running_turn_sets_wake_and_respects_cancellation() {
    let fixture = Fixture::new();
    let pidfile = fixture.temp.path().join("exit-running.pid");
    let gate = Arc::new(Notify::new());
    let command = format!("echo $$ > '{}'; exec sleep 300", pidfile.display());
    let server = TestServer::start(vec![
        tool_reply(
            "call-bash",
            "bash",
            &json!({ "command": command, "background": true }),
        ),
        text_reply("active reply").with_gate(Arc::clone(&gate)),
        text_reply("explicit reply"),
    ])
    .await;
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    settings.agents.wake_on_finish = false;
    settings.notify_on_exit = true;
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::Automatic,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 16)
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;

    let started = handle
        .submit(Prompt::new("start managed process"))
        .await
        .expect("process prompt admitted");
    let mut received = Vec::new();
    collect_turn(started, &mut events, &mut received)
        .await
        .expect("process turn completes");
    let pid = wait_for_pid(&pidfile).await;

    let active = handle
        .submit(Prompt::new("active running root"))
        .await
        .expect("active root admitted");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(2))
        .await
        .expect("active root reaches the provider");
    assert!(
        std::process::Command::new("kill")
            .arg(pid.to_string())
            .status()
            .expect("kill")
            .success()
    );

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let record = events.recv().await.expect("event stream stays open");
            if let EventKind::Agent { event, .. } = &record.kind
                && matches!(
                    event.as_ref(),
                    AgentEvent::ProcessStatus { state, .. }
                        if *state != dx_core::event::ProcessState::Running
                )
            {
                return;
            }
        }
    })
    .await
    .expect("running active loop publishes process exit status");

    handle.cancel().await.expect("root cancel sent");
    assert_cancelled_ticket(
        tokio::time::timeout(Duration::from_secs(5), active.finish())
            .await
            .expect("active root settles cancelled"),
    );
    gate.notify_one();
    let state = handle
        .observe_diagnostics()
        .await
        .expect("idle diagnostics");
    assert!(state.cancelled_by_user);
    assert!(
        state.wake_pending,
        "process exit during the running turn queued a pending wake"
    );
    assert_eq!(
        server.requests().len(),
        2,
        "cancellation suppression prevents a paid automatic exit wake"
    );

    let explicit = handle
        .submit(Prompt::new("explicit prompt"))
        .await
        .expect("explicit prompt re-arms");
    let mut received = Vec::new();
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        collect_turn(explicit, &mut events, &mut received),
    )
    .await
    .expect("explicit turn settles")
    .expect("explicit turn completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);
    assert_eq!(server.requests().len(), 3);
    let delivered = received
        .iter()
        .filter(|record| {
            matches!(
                &record.kind,
                EventKind::Agent { event, .. }
                    if matches!(event.as_ref(), AgentEvent::ProcessNoticeDelivered { .. })
            )
        })
        .count();
    assert_eq!(
        delivered, 1,
        "retained process notice delivered exactly once"
    );
    handle.shutdown().await.expect("shutdown succeeds");
}

#[tokio::test]
async fn process_exit_during_publication_barrier_sets_wake_and_respects_cancellation() {
    let fixture = Fixture::new();
    let pidfile = fixture.temp.path().join("exit-barrier.pid");
    let gate = Arc::new(Notify::new());
    let command = format!("echo $$ > '{}'; exec sleep 300", pidfile.display());
    let server = TestServer::start(vec![
        tool_reply(
            "call-bash",
            "bash",
            &json!({ "command": command, "background": true }),
        ),
        text_reply("active reply").with_gate(Arc::clone(&gate)),
        text_reply("explicit reply"),
    ])
    .await;
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    settings.agents.wake_on_finish = false;
    settings.notify_on_exit = true;
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::Automatic,
    );
    let (mut handle, mut events) = super::actor::open_with_capacity(options, 8)
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;

    let started = handle
        .submit(Prompt::new("start managed process"))
        .await
        .expect("process prompt admitted");
    let mut received = Vec::new();
    collect_turn(started, &mut events, &mut received)
        .await
        .expect("process turn completes");
    let pid = wait_for_pid(&pidfile).await;
    for index in 0..12 {
        handle
            .inject_pressure_publication_for_test(format!("filler-{index}"))
            .await
            .expect("filler queued while output fills");
    }

    let (parked, release) = handle
        .arm_admission_park_for_test()
        .await
        .expect("admission park armed");
    let active = handle
        .submit(Prompt::new("active barrier root"))
        .await
        .expect("active root admitted");
    tokio::time::timeout(Duration::from_secs(5), parked)
        .await
        .expect("root admission reaches the park")
        .expect("park signal");
    assert!(
        std::process::Command::new("kill")
            .arg(pid.to_string())
            .status()
            .expect("kill")
            .success()
    );
    tokio::time::timeout(Duration::from_secs(5), handle.process_exits.recv())
        .await
        .expect("exit broadcast before admission is released")
        .expect("managed process exits");
    release.send(()).expect("admission park released");
    let busy = tokio::time::timeout(Duration::from_secs(5), handle.observe_state())
        .await
        .expect("barrier observes the exit before normal command completion")
        .expect_err("active barrier rejects state observation");
    assert!(
        matches!(busy, SessionError::Busy(_)),
        "unexpected barrier observation: {busy}"
    );

    let mut saw_active_message = false;
    let mut saw_process_status = false;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !saw_process_status {
            let record = events.recv().await.expect("event stream stays open");
            if let EventKind::Agent { event, .. } = &record.kind {
                match event.as_ref() {
                    AgentEvent::UserMessage { text, .. } if text == "active barrier root" => {
                        saw_active_message = true;
                    }
                    AgentEvent::ProcessStatus { state, .. }
                        if *state != dx_core::event::ProcessState::Running =>
                    {
                        saw_process_status = true;
                    }
                    _ => {}
                }
            }
        }
    })
    .await
    .expect("barrier publishes process exit after the queued turn records");
    assert!(
        saw_active_message,
        "queued turn records precede the barrier process exit"
    );
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(2))
        .await
        .expect("barrier releases the active turn to the provider");

    handle.cancel().await.expect("root cancel sent");
    assert_cancelled_ticket(
        tokio::time::timeout(Duration::from_secs(5), active.finish())
            .await
            .expect("active root settles cancelled"),
    );
    gate.notify_one();
    let state = handle
        .observe_diagnostics()
        .await
        .expect("idle diagnostics");
    assert!(state.cancelled_by_user);
    assert!(
        state.wake_pending,
        "process exit during the barrier queued a pending wake"
    );
    assert_eq!(server.requests().len(), 2, "no automatic exit wake follows");

    let explicit = handle
        .submit(Prompt::new("explicit barrier prompt"))
        .await
        .expect("explicit prompt re-arms");
    let mut received = Vec::new();
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        collect_turn(explicit, &mut events, &mut received),
    )
    .await
    .expect("explicit turn settles")
    .expect("explicit turn completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);
    assert_eq!(server.requests().len(), 3);
    let delivered = received
        .iter()
        .filter(|record| {
            matches!(
                &record.kind,
                EventKind::Agent { event, .. }
                    if matches!(event.as_ref(), AgentEvent::ProcessNoticeDelivered { .. })
            )
        })
        .count();
    assert_eq!(delivered, 1, "process exit notice delivered exactly once");
    handle.shutdown().await.expect("shutdown succeeds");
}

async fn wait_for_pid(pidfile: &Path) -> u32 {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(pidfile)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("managed process writes its pid")
}

/// A question router whose answers the test controls explicitly, so an old
/// question can stay unanswered across a session switch.
struct ChannelQuestionRouter {
    requests: mpsc::Sender<(
        dx_core::question::QuestionRequest,
        oneshot::Sender<Vec<dx_core::question::QuestionAnswer>>,
    )>,
}

#[async_trait::async_trait]
impl dx_core::question::QuestionRouter for ChannelQuestionRouter {
    async fn ask(
        &self,
        request: dx_core::question::QuestionRequest,
    ) -> dx_core::question::QuestionOutcome {
        let (respond, answer) = oneshot::channel();
        if self.requests.send((request, respond)).await.is_err() {
            return dx_core::question::QuestionOutcome::Unavailable(
                "the test router is closed".to_owned(),
            );
        }
        match answer.await {
            Ok(answers) => dx_core::question::QuestionOutcome::Answered(answers),
            Err(_) => dx_core::question::QuestionOutcome::Unavailable(
                "the question was cancelled".to_owned(),
            ),
        }
    }
}

fn question_choice(
    request: &dx_core::question::QuestionRequest,
    option: usize,
) -> Vec<dx_core::question::QuestionAnswer> {
    request
        .questions
        .iter()
        .map(|question| dx_core::question::QuestionAnswer {
            header: question.header.clone(),
            question: question.question.clone(),
            selected: vec![option],
            custom: None,
        })
        .collect()
}

fn question_request(header: &str, question: &str, label: &str) -> serde_json::Value {
    json!({
        "questions": [{
            "header": header,
            "question": question,
            "options": [
                { "label": label },
                { "label": format!("{label}-other") }
            ]
        }]
    })
}

/// A neutral consumer that only applies records and replies from the current
/// session epoch, the way a frontend must.
struct EpochConsumer {
    applied: u64,
    context_limit: Option<u64>,
    process_detail: String,
}

impl EpochConsumer {
    fn new() -> Self {
        Self {
            applied: 0,
            context_limit: None,
            process_detail: String::new(),
        }
    }

    fn observe(&mut self, record: &SessionEvent) {
        if matches!(
            record.kind,
            EventKind::Transition(SessionTransition::SessionChanged { .. })
        ) {
            self.applied = record.epoch;
        }
    }

    fn offer_snapshot(&mut self, snapshot: &Versioned<ContextSnapshot>) -> bool {
        if snapshot.epoch != self.applied {
            return false;
        }
        self.context_limit = snapshot.value.context_limit;
        true
    }

    fn offer_process_detail(&mut self, detail: &ProcessDetail) -> bool {
        if detail.epoch != self.applied {
            return false;
        }
        self.process_detail = detail.text.clone();
        true
    }
}

async fn switch_to_new_session(
    fixture: &Fixture,
    handle: &SessionHandle,
    events: &mut SessionEvents,
    consumer: &mut EpochConsumer,
) -> SessionId {
    let resumed_id = {
        let journal = SessionJournal::create(
            &fixture.paths,
            &fixture.project,
            Some(MODEL.to_owned()),
            Mode::Coding,
            Default::default(),
            Arc::clone(&fixture.ledger),
        )
        .await
        .expect("resume candidate");
        let id = journal.id().clone();
        journal.record_user_message("other session").await.unwrap();
        journal.sync().await.unwrap();
        drop(journal);
        id
    };
    handle
        .resume(resumed_id.clone())
        .await
        .expect("valid resume succeeds");

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let record = events.recv().await.expect("event stream stays open");
            consumer.observe(&record);
            if let EventKind::Transition(SessionTransition::SessionChanged { session_id }) =
                &record.kind
                && session_id == resumed_id.as_str()
            {
                return;
            }
        }
    })
    .await
    .expect("the switch is announced");
    resumed_id
}

#[tokio::test]
async fn stale_epoch_reply_is_ignored_by_the_new_session_consumer() {
    let server = TestServer::start(Vec::new()).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let mut consumer = EpochConsumer::new();
    let record = events.recv().await.expect("initial record");
    consumer.observe(&record);
    assert_eq!(consumer.applied, 1);

    let mut context_rx = handle.watch_context();
    tokio::time::timeout(
        Duration::from_secs(5),
        context_rx.wait_for(|s| s.version >= 1),
    )
    .await
    .expect("context published")
    .expect("watcher stays open");
    let old_snapshot = context_rx.borrow().clone();
    assert_eq!(old_snapshot.epoch, 1);
    assert!(consumer.offer_snapshot(&old_snapshot));
    let old_limit = consumer.context_limit;
    consumer.process_detail = "current detail".to_owned();

    // The detail is produced for the old session and delivered late.
    let old_detail = handle
        .inspect_process("process-1".to_owned())
        .await
        .expect("old detail reply");
    assert_eq!(old_detail.epoch, 1);

    let _resumed = switch_to_new_session(&fixture, &handle, &mut events, &mut consumer).await;
    assert_eq!(consumer.applied, 2);

    // Old snapshot and old reply are rejected at consumption.
    assert!(!consumer.offer_snapshot(&old_snapshot));
    assert_eq!(consumer.context_limit, old_limit);
    assert!(!consumer.offer_process_detail(&old_detail));
    assert_eq!(consumer.process_detail, "current detail");

    // The new session's own snapshot and reply still apply.
    tokio::time::timeout(
        Duration::from_secs(5),
        context_rx.wait_for(|s| s.epoch == 2),
    )
    .await
    .expect("resumed context published")
    .expect("watcher stays open");
    let new_snapshot = context_rx.borrow().clone();
    assert!(consumer.offer_snapshot(&new_snapshot));
    assert_eq!(consumer.context_limit, new_snapshot.value.context_limit);

    let new_detail = handle
        .inspect_process("process-1".to_owned())
        .await
        .expect("new detail reply");
    assert_eq!(new_detail.epoch, 2);
    assert!(consumer.offer_process_detail(&new_detail));
    assert_eq!(consumer.process_detail, new_detail.text);
}

#[tokio::test]
async fn question_cancel_then_resume_needs_a_new_answer() {
    let (requests_tx, mut requests_rx) = mpsc::channel(1);
    let router = Arc::new(ChannelQuestionRouter {
        requests: requests_tx,
    });
    let server = TestServer::start(vec![
        tool_reply(
            "call-old-ask",
            "ask_user_question",
            &question_request("Old", "Old question?", "old-choice-label"),
        ),
        tool_reply(
            "call-new-ask",
            "ask_user_question",
            &question_request("New", "New question?", "new-choice-label"),
        ),
        text_reply("new question answered"),
    ])
    .await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.agents.wake_on_finish = false;
    settings.notify_on_exit = false;
    let options = fixture.options_with_capabilities(
        &settings,
        OpenTarget::New { lazy: true },
        Capabilities {
            questions: Some(router),
            idle_wake: IdleWake::CallerDriven,
            resume: ResumeRestrictions::default(),
        },
    );
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let mut consumer = EpochConsumer::new();
    consumer.observe(&events.recv().await.expect("initial record"));

    let old_ticket = handle
        .submit(Prompt::new("ask old question"))
        .await
        .expect("old prompt admitted");
    let (old_request, old_responder) =
        tokio::time::timeout(Duration::from_secs(10), requests_rx.recv())
            .await
            .expect("old question arrives")
            .expect("router stays open");
    assert_eq!(old_request.questions[0].header, "Old");

    handle.cancel().await.expect("cancel accepted");
    let cancelled = tokio::time::timeout(Duration::from_secs(10), old_ticket.finish())
        .await
        .expect("old turn settles")
        .expect_err("the old turn was cancelled");
    assert!(matches!(
        cancelled,
        SessionError::Agent(dx_core::AgentError::Cancelled)
    ));

    let _resumed = switch_to_new_session(&fixture, &handle, &mut events, &mut consumer).await;
    assert_eq!(consumer.applied, 2);

    let new_ticket = handle
        .submit(Prompt::new("ask new question"))
        .await
        .expect("new prompt admitted");
    let (new_request, new_responder) =
        tokio::time::timeout(Duration::from_secs(10), requests_rx.recv())
            .await
            .expect("new question arrives")
            .expect("router stays open");
    assert_eq!(new_request.questions[0].header, "New");
    // A late answer for the old question cannot reach the old turn or satisfy
    // the question the new session will ask.
    let old_answer = question_choice(&old_request, 0);
    assert!(old_responder.send(old_answer).is_err());

    assert!(
        requests_rx.try_recv().is_err(),
        "the old answer did not satisfy the new question"
    );
    new_responder
        .send(question_choice(&new_request, 0))
        .expect("new answer reaches its own question");

    let mut received = Vec::new();
    let outcome = collect_turn(new_ticket, &mut events, &mut received)
        .await
        .expect("new turn completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);

    let requests = server.requests();
    assert_eq!(
        requests.len(),
        3,
        "old tool request, new tool request, final"
    );
    let final_body = &requests[2].body;
    assert!(
        final_body.to_string().contains("new-choice-label"),
        "the new answer reaches the new turn: {final_body}"
    );
    assert!(
        !final_body.to_string().contains("old-choice-label"),
        "the old answer never reaches the new turn: {final_body}"
    );
}

#[tokio::test]
async fn finish_run_preserves_pause_write_failure_through_shutdown() {
    let run = member_session(64, false, IdleWake::CallerDriven, Vec::new()).await;
    let handle = run.handle.as_ref().expect("controller");
    handle
        .fail_journal_write_containing_for_test("member_state")
        .await
        .expect("inject failure");
    tokio::time::timeout(Duration::from_secs(10), async {
        let finish = handle.finish_run().await.expect_err("pause failed");
        let shutdown = handle
            .shutdown()
            .await
            .expect_err("terminal result preserves failure");
        for error in [finish, shutdown] {
            assert!(
                error.to_string().contains("injected journal write failure"),
                "{error}"
            );
        }
    })
    .await
    .expect("failed finish releases the session");
    run.gate.notify_one();
}

#[tokio::test]
async fn finish_run_interrupted_during_pause_keeps_the_available_tail() {
    let mut run = member_session(64, false, IdleWake::CallerDriven, Vec::new()).await;
    let handle = run.handle.as_ref().expect("controller");
    let hold = HeldWrite::new(handle, "member_state").await;
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut finish = Box::pin(handle.finish_run());
        tokio::select! {
            () = hold.entered() => {}
            result = &mut finish => panic!("premature finish: {result:?}"),
        }
        let mut shutdown = Box::pin(handle.shutdown());
        assert!(futures_util::poll!(shutdown.as_mut()).is_pending());
        hold.release();
        let drain = async {
            let mut tail = Vec::new();
            while let Some(record) = run.events.as_mut().unwrap().recv().await {
                if let EventKind::Agent { event, .. } = record.kind {
                    match *event {
                        AgentEvent::MemberState {
                            status: dx_core::subagent::ChildStatus::Paused,
                            ..
                        } => tail.push("pause"),
                        AgentEvent::Warning { message }
                            if message.starts_with("paused 1 child agent") =>
                        {
                            tail.push("warning")
                        }
                        _ => {}
                    }
                }
            }
            tail
        };
        let (_, _, tail) = tokio::join!(finish, shutdown, drain);
        assert_eq!(tail, ["pause", "warning"]);
    })
    .await
    .expect("interrupted settlement reaches EOF");
    run.gate.notify_one();
}

#[tokio::test]
async fn finish_run_is_interruptible_without_draining_the_final_pause() {
    for drop_reader in [false, true] {
        let mut run = member_session(1, false, IdleWake::CallerDriven, Vec::new()).await;
        let handle = run.handle.as_ref().expect("controller");
        let hold = HeldWrite::new(handle, "member_state").await;
        let mut finish = Box::pin(handle.finish_run());
        // Drain earlier records until the actor is inside the final pause.
        tokio::time::timeout(Duration::from_secs(10), async {
            let entered = hold.entered();
            tokio::pin!(entered);
            loop {
                tokio::select! {
                    () = &mut entered => break,
                    result = &mut finish => panic!("premature finish: {result:?}"),
                    event = run.events.as_mut().unwrap().recv() => assert!(event.is_some()),
                }
            }
        })
        .await
        .expect("pause started");
        if drop_reader {
            drop(run.events.take());
        }
        hold.release();
        // One slot cannot hold both the pause and warning. Neither explicit
        // shutdown nor receiver drop may depend on the missing reader.
        tokio::time::timeout(Duration::from_secs(10), async {
            if !drop_reader {
                while !run.events.as_ref().unwrap().is_full() {
                    tokio::task::yield_now().await;
                }
                assert!(futures_util::poll!(finish.as_mut()).is_pending());
                let _ = handle.shutdown().await;
            }
            assert!(finish.await.is_err());
            let _ = handle.shutdown().await;
            wait_watch_closed(&mut run.watch_agents).await;
        })
        .await
        .expect("cleanup does not wait for a reader");
        run.gate.notify_one();
    }
}

#[tokio::test]
async fn finish_run_returns_plain_summary_and_closes_stream_after_pausing_member() {
    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        tool_reply(
            "call-spawn",
            "spawn_agents",
            &json!({ "agents": [{ "prompt": "member task" }] }),
        ),
        text_reply("member reply").with_gate(Arc::clone(&gate)),
    ])
    .await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    settings.agents.wake_on_finish = false;
    settings.notify_on_exit = false;
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 64)
        .await
        .expect("session opens");
    let _ = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;
    let mut watch_agents = handle.watch_agents();

    let spawned = handle
        .submit(Prompt::new("spawn a worker"))
        .await
        .expect("spawn prompt admitted");
    let mut received = Vec::new();
    let _ = collect_turn(spawned, &mut events, &mut received)
        .await
        .expect("spawn turn completes");
    tokio::time::timeout(Duration::from_secs(10), server.wait_for_requests(2))
        .await
        .expect("member reaches the provider");
    tokio::time::timeout(Duration::from_secs(5), async {
        watch_agents
            .wait_for(|snapshot| {
                snapshot
                    .value
                    .agents
                    .iter()
                    .any(|agent| agent.status == dx_core::subagent::ChildStatus::Working)
            })
            .await
            .expect("member working");
    })
    .await
    .expect("member starts working");

    let summary = tokio::time::timeout(Duration::from_secs(10), handle.finish_run())
        .await
        .expect("finish_run settles")
        .expect("finish_run succeeds");
    assert!(summary.is_none(), "a plain run has no swarm summary");

    let mut tail = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(record) = events.recv().await {
            tail.push(record);
        }
    })
    .await
    .expect("finish_run closes the stream");
    let public: Vec<_> = tail
        .into_iter()
        .filter_map(|record| match record.kind {
            EventKind::Agent { event, .. } => Some(*event),
            EventKind::Transition(_) => None,
        })
        .collect();
    assert!(
        public.iter().any(|event| matches!(
            event,
            AgentEvent::MemberState {
                status: dx_core::subagent::ChildStatus::Paused,
                ..
            }
        )),
        "the working member is paused: {public:?}"
    );
    assert!(
        matches!(
            public.last(),
            Some(AgentEvent::Warning { message })
                if message.contains("paused 1 child agent when the run ended")
        ),
        "the pause warning is the last public record: {public:?}"
    );
    assert!(
        !public
            .iter()
            .any(|event| matches!(event, AgentEvent::RunFinished { .. })),
        "a plain run never synthesizes RunFinished"
    );
    handle.shutdown().await.expect("shutdown");
    gate.notify_one();
}

#[tokio::test]
async fn finish_run_snapshots_a_live_swarm_after_pausing() {
    let server = TestServer::start(vec![text_reply("unused")]).await;
    let fixture = Fixture::new();
    let session_id = active_swarm_session_with_sleeping_member(&fixture).await;
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::Resume(session_id),
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 32)
        .await
        .expect("active swarm opens");
    let _ = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;

    let summary = tokio::time::timeout(Duration::from_secs(10), handle.finish_run())
        .await
        .expect("finish_run settles")
        .expect("finish_run succeeds")
        .expect("the active swarm has a summary");
    assert_eq!(summary.name, "audit");
    assert_eq!(summary.phase, dx_core::swarm::SwarmPhase::Live);
    assert_eq!(summary.budget_usd, "5");
    tokio::time::timeout(Duration::from_secs(5), async {
        while events.recv().await.is_some() {}
    })
    .await
    .expect("the ordered stream drains to EOF");
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn finish_run_quiesces_process_progress_before_final_pause_warning() {
    let child_gate = Arc::new(Notify::new());
    let fixture = Fixture::new();
    let exit_gate = fixture.temp.path().join("process-a-exit");
    let process_a = format!(
        "while [ ! -e '{}' ]; do sleep 0.02; done; printf exit-a",
        exit_gate.display()
    );
    let process_b = "trap '' TERM; exec sleep 30".to_owned();
    let server = TestServer::start(vec![
        batch_tool_reply(&[
            (
                "call-spawn",
                "spawn_agents",
                json!({ "agents": [{ "prompt": "member task" }] }),
            ),
            (
                "call-a",
                "bash",
                json!({ "command": process_a, "background": true }),
            ),
            (
                "call-b",
                "bash",
                json!({ "command": process_b, "background": true }),
            ),
        ]),
        text_reply("child reply").with_gate(Arc::clone(&child_gate)),
    ])
    .await;
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.max_steps = Some(1);
    settings.agents.wake_on_finish = false;
    settings.notify_on_exit = false;
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::New { lazy: true },
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = super::actor::open_with_capacity(options, 64)
        .await
        .expect("session opens");
    let _ = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;
    let mut watch_agents = handle.watch_agents();
    let mut watch_processes = handle.watch_processes();

    let prompt = handle
        .submit(Prompt::new("start background work and a member"))
        .await
        .expect("prompt admitted");
    let mut received = Vec::new();
    let _ = collect_turn(prompt, &mut events, &mut received)
        .await
        .expect("root turn completes");
    tokio::time::timeout(Duration::from_secs(10), server.wait_for_requests(2))
        .await
        .expect("member reaches the provider");
    tokio::time::timeout(Duration::from_secs(5), async {
        watch_agents
            .wait_for(|snapshot| {
                snapshot
                    .value
                    .agents
                    .iter()
                    .any(|agent| agent.status == dx_core::subagent::ChildStatus::Working)
            })
            .await
            .expect("agent watcher stays open");
    })
    .await
    .expect("member is working");
    tokio::time::timeout(Duration::from_secs(5), async {
        watch_processes
            .wait_for(|snapshot| {
                snapshot
                    .value
                    .processes
                    .iter()
                    .filter(|process| process.state == dx_core::event::ProcessState::Running)
                    .count()
                    >= 2
            })
            .await
            .expect("process watcher stays open");
    })
    .await
    .expect("both background processes are running");

    let parked = handle
        .arm_progress_exit_park_for_test()
        .await
        .expect("progress exit park armed");
    std::fs::write(&exit_gate, b"exit").expect("release process a");
    tokio::time::timeout(Duration::from_secs(10), parked)
        .await
        .expect("process exit reaches the progress producer")
        .expect("park signal");

    // The producer stays parked until graceful shutdown requests its drain.
    let mut finish = Box::pin(handle.finish_run());
    let drain = async {
        let mut order = Vec::new();
        while let Some(record) = events.recv().await {
            assert_ne!(
                order.last(),
                Some(&"warning"),
                "event after final pause warning"
            );
            match record.kind {
                EventKind::Transition(SessionTransition::ProcessProgress { chunk, .. })
                    if chunk.contains("exit-a") =>
                {
                    order.push("output")
                }
                EventKind::Agent { event, .. } => match *event {
                    AgentEvent::ProcessStatus {
                        state: dx_core::event::ProcessState::Exited,
                        ..
                    } => order.push("exit"),
                    AgentEvent::Warning { message } if message.contains("paused 1 child agent") => {
                        order.push("warning")
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        assert_eq!(order, ["output", "exit", "warning"]);
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        let (result, ()) = tokio::join!(&mut finish, drain);
        result.expect("finish_run succeeds");
    })
    .await
    .expect("finish_run settles and closes the stream");
    handle.shutdown().await.expect("shutdown");
    child_gate.notify_one();
}

#[tokio::test]
async fn tui_start_uses_the_remembered_model_only_when_its_route_is_authenticated() {
    use crate::last_model;

    let server = TestServer::start(Vec::new()).await;
    let fixture = Fixture::new();
    let pin = crate::model_select::ModelPin::parse("litellm:vendor/model-a").unwrap();
    last_model::remember(&fixture.paths, &pin).expect("remembered pin");

    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.model = None;
    let mut options = fixture.options(&settings, OpenTarget::New { lazy: true });
    options.explicit_model = false;
    options.remember_model = true;
    options.services.auth_sources.litellm = crate::auth::AuthSource::Stored;
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    assert_eq!(
        handle.observe_state().await.expect("state").model,
        "vendor/model-a"
    );
    assert_eq!(
        handle
            .observe_state()
            .await
            .expect("state")
            .route
            .as_deref(),
        Some("litellm")
    );
    handle.shutdown().await.expect("shutdown");

    // Unauthenticated remembered route: the TUI starts model-less.
    let mut options = fixture.options(&settings, OpenTarget::New { lazy: true });
    options.explicit_model = false;
    options.remember_model = true;
    options.services.auth_sources = crate::AuthSources::default();
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let state = handle.observe_state().await.expect("state");
    assert_eq!(state.model, "");
    assert_eq!(state.route, None);
    handle.shutdown().await.expect("shutdown");

    // Headless never reads the remembered file, even with credentials.
    let mut options = fixture.options(&settings, OpenTarget::New { lazy: true });
    options.explicit_model = false;
    options.remember_model = false;
    options.services.auth_sources.litellm = crate::auth::AuthSource::Stored;
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let state = handle.observe_state().await.expect("state");
    assert_eq!(state.model, "");
    assert_eq!(state.route, None);
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn an_explicit_model_outranks_the_remembered_model() {
    use crate::last_model;

    let server = TestServer::start(Vec::new()).await;
    let fixture = Fixture::new();
    let remembered = crate::model_select::ModelPin::parse("litellm:vendor/model-b").unwrap();
    last_model::remember(&fixture.paths, &remembered).expect("remembered pin");

    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.model = Some("litellm:vendor/model-a".to_owned());
    let mut options = fixture.options(&settings, OpenTarget::New { lazy: true });
    options.explicit_model = true;
    options.remember_model = true;
    options.services.auth_sources.litellm = crate::auth::AuthSource::Stored;
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    assert_eq!(
        handle.observe_state().await.expect("state").model,
        "vendor/model-a"
    );
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn applying_a_model_selection_remembers_it_for_the_tui() {
    use crate::last_model;

    let server =
        TestServer::start_with_models(Vec::new(), &["vendor/model-a", "vendor/model-b"]).await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.model = None;
    let mut options = fixture.options(&settings, OpenTarget::New { lazy: true });
    options.explicit_model = false;
    options.remember_model = true;
    options.services.auth_sources.litellm = crate::auth::AuthSource::Stored;
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;
    assert_eq!(last_model::load(&fixture.paths), None);

    let first = crate::model_select::ModelPin::parse("litellm:vendor/model-a").unwrap();
    let second = crate::model_select::ModelPin::parse("litellm:vendor/model-b").unwrap();
    handle.set_model(first).await.expect("first model applied");
    handle
        .set_model(second.clone())
        .await
        .expect("second model applied");

    // An immediate shutdown after two consecutive selections leaves the last
    // pin in place: writes are ordered and awaited, not detached.
    handle.shutdown().await.expect("shutdown");
    assert_eq!(last_model::load(&fixture.paths), Some(second));
}

#[tokio::test]
async fn startup_resume_in_remember_mode_remembers_the_resumed_pin() {
    use crate::last_model;

    let server = TestServer::start(Vec::new()).await;
    let fixture = Fixture::new();
    let journal = SessionJournal::create(
        &fixture.paths,
        &fixture.project,
        Some("litellm:vendor/model-b".to_owned()),
        Mode::Coding,
        Default::default(),
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("journal");
    let id = journal.id().clone();
    journal.sync().await.unwrap();
    drop(journal);
    assert_eq!(last_model::load(&fixture.paths), None);

    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.model = None;
    let mut options = fixture.options(&settings, OpenTarget::Resume(id));
    options.explicit_model = false;
    options.remember_model = true;
    options.services.auth_sources.litellm = crate::auth::AuthSource::Stored;
    let (handle, mut events) = open(options).await.expect("resume opens");
    let _ = initial_session_id(&mut events).await;

    let expected = crate::model_select::ModelPin::parse("litellm:vendor/model-b").unwrap();
    assert_eq!(last_model::load(&fixture.paths), Some(expected.clone()));
    handle.shutdown().await.expect("shutdown");
    // A headless open (remember_model = false) never rewrites the file.
    assert_eq!(last_model::load(&fixture.paths), Some(expected));
}

#[tokio::test]
async fn a_prompt_without_a_model_or_credentials_names_the_next_step() {
    let server = TestServer::start(Vec::new()).await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.model = None;
    settings.litellm_api_key = None;

    let mut options = fixture.options(&settings, OpenTarget::New { lazy: true });
    options.explicit_model = false;
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let error = handle
        .submit(Prompt::new("hello"))
        .await
        .expect_err("a model-less session refuses prompts");
    let message = error.to_string();
    assert!(message.contains("no model is selected"), "{message}");
    assert!(message.contains("/login"), "{message}");
    assert!(message.contains("/model"), "{message}");
    handle.shutdown().await.expect("shutdown");

    // With a credential configured the message points at /model alone.
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.model = None;
    let mut options = fixture.options(&settings, OpenTarget::New { lazy: true });
    options.explicit_model = false;
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let _ = initial_session_id(&mut events).await;

    let error = handle
        .submit(Prompt::new("hello"))
        .await
        .expect_err("a model-less session refuses prompts");
    let message = error.to_string();
    assert!(message.contains("no model is selected"), "{message}");
    assert!(message.contains("/model"), "{message}");
    assert!(!message.contains("/login"), "{message}");
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn saving_litellm_installs_the_normalized_endpoint_and_logout_removes_it() {
    use dx_core::Secret;

    let server = TestServer::start_with_models(Vec::new(), &["vendor/model-a"]).await;
    let fixture = Fixture::new();
    // No LITELLM_BASE_URL override: the saved URL becomes the effective endpoint.
    let config_paths = ConfigPaths {
        system: vec![],
        system_dirs: vec![],
        user: fixture.temp.path().join("user.toml"),
        project: fixture.project.join("project.toml"),
        explicit: None,
    };
    let env = EnvSource::Map(BTreeMap::new());
    let mut settings = crate::config::resolve(
        RootInfo {
            path: fixture.project.clone(),
            source: RootSource::LaunchDir,
        },
        fixture.project.clone(),
        &config_paths,
        &crate::config::CliOverrides::default(),
        &env,
        false,
        (
            &ProjectConfigSnapshot::load(&config_paths.project).unwrap(),
            ProjectTrust::Restricted,
        ),
    )
    .expect("settings resolve");
    settings.model = None;
    let mut options = fixture.options(&settings, OpenTarget::New { lazy: true });
    options.explicit_model = false;
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    let auth_file = crate::auth::path(&fixture.paths);
    let mut auth = handle.watch_auth();
    let initial = auth.borrow_and_update().value.clone();
    assert_eq!(
        initial.litellm,
        crate::runtime::subscriptions::AuthKind::Missing
    );
    assert_eq!(
        initial.litellm_endpoint.as_deref(),
        Some(dx_litellm::DEFAULT_BASE_URL)
    );
    assert!(!initial.litellm_endpoint_from_env);
    assert_eq!(initial.litellm_saved_url, None);

    handle
        .save_litellm(Some("127.0.0.1:9/".to_owned()), Secret::new("lite-key"))
        .await
        .expect("litellm saved");

    assert_eq!(
        crate::auth::stored_key(&auth_file, crate::auth::LITELLM)
            .unwrap()
            .as_ref()
            .map(dx_core::Secret::expose),
        Some("lite-key")
    );
    assert_eq!(
        crate::auth::stored_litellm_base_url(&auth_file)
            .unwrap()
            .as_deref(),
        Some("http://127.0.0.1:9/v1")
    );
    let saved = auth.borrow_and_update().value.clone();
    assert_eq!(
        saved.litellm,
        crate::runtime::subscriptions::AuthKind::Stored
    );
    assert_eq!(
        saved.litellm_endpoint.as_deref(),
        Some("http://127.0.0.1:9/v1")
    );
    assert_eq!(
        saved.litellm_saved_url.as_deref(),
        Some("http://127.0.0.1:9/v1")
    );
    assert!(!saved.litellm_endpoint_from_env);
    handle.shutdown().await.expect("shutdown");

    // Reopening resolves the saved URL into the settings before open.
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.litellm_base_url =
        crate::auth::resolve_litellm_base_url(&fixture.paths, &settings.litellm_base_url).unwrap();
    settings.litellm_api_key = None;
    let mut options = fixture.options(&settings, OpenTarget::New { lazy: true });
    options.explicit_model = false;
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    let mut auth = handle.watch_auth();
    let reopened = auth.borrow_and_update().value.clone();
    assert!(reopened.litellm_endpoint_from_env);
    assert_eq!(
        reopened.litellm_saved_url.as_deref(),
        Some("http://127.0.0.1:9/v1")
    );
    assert_eq!(
        reopened.litellm,
        crate::runtime::subscriptions::AuthKind::Missing
    );

    handle.logout("litellm".to_owned()).await.expect("logout");
    assert_eq!(
        crate::auth::stored_key(&auth_file, crate::auth::LITELLM).unwrap(),
        None
    );
    assert_eq!(
        crate::auth::stored_litellm_base_url(&auth_file).unwrap(),
        None
    );
    let after = auth.borrow_and_update().value.clone();
    assert_eq!(
        after.litellm,
        crate::runtime::subscriptions::AuthKind::Missing
    );
    assert_eq!(after.litellm_saved_url, None);
    let expected_endpoint = format!("{}/v1", server.base_url());
    assert_eq!(
        after.litellm_endpoint.as_deref(),
        Some(expected_endpoint.as_str())
    );
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_model_less_session_applies_a_catalog_without_selecting_a_model() {
    let server = TestServer::start_with_models(Vec::new(), &["vendor/model-a"]).await;
    let fixture = Fixture::new();
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.model = None;
    let mut options = fixture.options(&settings, OpenTarget::New { lazy: true });
    options.explicit_model = false;
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;

    let state = handle.observe_state().await.expect("state");
    assert_eq!(state.model, "");
    assert_eq!(state.route, None);
    let catalog = handle.catalog_snapshot().await.expect("catalog snapshot");
    assert!(
        matches!(
            catalog,
            crate::runtime::subscriptions::CatalogSnapshot::Loaded { ref models }
                if models.iter().any(|model| model.id == "vendor/model-a")
        ),
        "{catalog:?}"
    );
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn litellm_logout_and_blank_url_login_fall_back_to_the_configured_endpoint() {
    use dx_core::Secret;

    let catalog = Reply::json(r#"{"data":[{"model_group":"vendor/model-a"}]}"#);
    let config_server = FakeServer::start(vec![catalog.clone(), catalog.clone()]).await;
    let saved_server = FakeServer::start(vec![catalog]).await;
    let fixture = Fixture::new();

    // Config selects `config_server`; auth.json holds a saved URL pointing at
    // `saved_server`.
    let config_paths = ConfigPaths {
        system: vec![],
        system_dirs: vec![],
        user: fixture.temp.path().join("user.toml"),
        project: fixture.project.join("project.toml"),
        explicit: None,
    };
    std::fs::write(
        &config_paths.user,
        format!(
            "[provider]\nlitellm_base_url = \"{}\"\n",
            config_server.base_url()
        ),
    )
    .unwrap();
    let env = EnvSource::Map(BTreeMap::from([(
        "LITELLM_API_KEY".to_owned(),
        "test-key".to_owned(),
    )]));
    let mut settings = crate::config::resolve(
        RootInfo {
            path: fixture.project.clone(),
            source: RootSource::LaunchDir,
        },
        fixture.project.clone(),
        &config_paths,
        &crate::config::CliOverrides::default(),
        &env,
        false,
        (
            &ProjectConfigSnapshot::load(&config_paths.project).unwrap(),
            ProjectTrust::Restricted,
        ),
    )
    .expect("settings resolve");
    settings.model = Some(MODEL.to_owned());
    settings.mode = Mode::Coding;
    assert_eq!(settings.litellm_base_url, config_server.base_url() + "/v1");
    assert_eq!(
        settings.litellm_base_url_config,
        config_server.base_url() + "/v1"
    );

    let auth_file = crate::auth::path(&fixture.paths);
    crate::auth::save_litellm(&auth_file, "stored-key", Some(&saved_server.base_url()))
        .expect("saved litellm");
    settings.litellm_base_url =
        crate::auth::resolve_litellm_base_url(&fixture.paths, &settings.litellm_base_url).unwrap();
    assert_eq!(settings.litellm_base_url, saved_server.base_url() + "/v1");

    let mut options = fixture.options(&settings, OpenTarget::New { lazy: true });
    options.services.auth_sources.litellm = crate::auth::AuthSource::Stored;
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;
    assert_eq!(
        saved_server.requests().len(),
        1,
        "the saved URL serves the first catalog read"
    );
    assert!(config_server.requests().is_empty());

    // Logging out removes the saved URL and reinstalls the configured endpoint.
    handle.logout("litellm".to_owned()).await.expect("logout");
    assert_eq!(
        crate::auth::stored_litellm_base_url(&auth_file).unwrap(),
        None
    );

    // A blank-URL login with no stored URL keeps the configured endpoint.
    handle
        .save_litellm(None, Secret::new("fresh-key"))
        .await
        .expect("blank-url login");
    assert_eq!(
        crate::auth::stored_litellm_base_url(&auth_file).unwrap(),
        None
    );
    tokio::time::timeout(Duration::from_secs(5), config_server.wait_for_requests(1))
        .await
        .expect("catalog refresh after login reaches the configured endpoint");
    assert_eq!(saved_server.requests().len(), 1);
    let requests = config_server.requests();
    assert_eq!(requests[0].path, "/model_group/info");
    handle.shutdown().await.expect("shutdown");
}
