//! Actor-level behavior: admission, completion and switches through one owner.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use dx_core::agent::{TurnFinish, TurnOutcome};
use dx_core::event::AgentEvent;
use dx_core::message::Role;
use dx_core::policy::Mode;
use dx_openai::test_support::{FakeServer, Reply, RequestRecord, sse_frame};
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::handle::{Prompt, SessionEvents, TurnTicket, open};
use super::open::{
    Capabilities, IdleWake, OpenOptions, OpenTarget, ResumeRestrictions, Services, SessionError,
};
use super::stream::{EventKind, SessionEvent, SessionTransition};
use crate::config::{ConfigPaths, EnvSource, ProjectConfigSnapshot, Settings};
use crate::instructions::Instructions;
use crate::root::{RootInfo, RootSource};
use crate::session::{JournalRecord, SessionId, SessionJournal, load_read_only};
use crate::state::StatePaths;
use crate::trust::ProjectTrust;
use crate::usage::UsageLedger;

const MODEL: &str = "openrouter:vendor/model-a";

/// A scripted server whose chat requests are what tests count and index.
///
/// Runtime startup now owns model discovery, so every server answers the
/// catalog request first and the scripted replies stay chat replies.
struct TestServer {
    inner: FakeServer,
}

impl TestServer {
    async fn start(replies: Vec<Reply>) -> Self {
        let mut scripted = Vec::with_capacity(replies.len() + 1);
        scripted.push(Reply::json(r#"{"data":[{"id":"vendor/model-a"}]}"#));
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
            .filter(|request| !request.path.ends_with("/models"))
            .collect()
    }

    async fn wait_for_requests(&self, count: usize) {
        self.inner.wait_for_requests(count + 1).await;
    }
}

struct Fixture {
    temp: tempfile::TempDir,
    project: PathBuf,
    other_project: PathBuf,
    paths: StatePaths,
    ledger: Arc<UsageLedger>,
}

impl Fixture {
    fn new() -> Self {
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

    fn settings(&self, base_url: String, mode: Mode) -> Settings {
        let env = EnvSource::Map(BTreeMap::from([
            ("OPENROUTER_API_KEY".to_owned(), "test-key".to_owned()),
            ("DX_BASE_URL".to_owned(), base_url),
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
        settings.model = Some(MODEL.to_owned());
        settings.mode = mode;
        settings
    }

    fn options(&self, settings: &Settings, target: OpenTarget) -> OpenOptions {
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
            capabilities,
            services: Services {
                auth_sources: crate::AuthSources::default(),
                ledger: Arc::clone(&self.ledger),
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
    assert_eq!(before_context.route.as_deref(), Some("openrouter"));
    let before_state = handle.observe_state().await.expect("state observed");

    handle
        .fail_next_journal_write()
        .await
        .expect("failure injected");
    let pin = crate::model_select::ModelPin::parse("openrouter:vendor/model-b").unwrap();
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
        while transitions.len() < 2 {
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
    let pin = crate::model_select::ModelPin::parse("openrouter:vendor/model-b").unwrap();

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
        SessionTransition::ModelChanged { ref model, .. } if model == "vendor/model-b"
    ));
    assert!(matches!(
        transitions[2],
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
        "data": [{ "id": "vendor/model-a", "context_length": 123456 }]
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
    let models = json!({ "data": [{ "id": "vendor/model-a" }] }).to_string();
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
        .filter(|request| !request.path.ends_with("/models"))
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
    let models = json!({ "data": [{ "id": "vendor/model-a" }] }).to_string();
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
        .filter(|request| !request.path.ends_with("/models"))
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
            .filter(|request| !request.path.ends_with("/models"))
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
        .filter(|request| !request.path.ends_with("/models"))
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
    let models = json!({ "data": [{ "id": "vendor/model-a" }] }).to_string();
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
        .filter(|request| !request.path.ends_with("/models"))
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
    let models = json!({ "data": [{ "id": "vendor/model-a" }] }).to_string();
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

// One transition fills the stream; 27 more and the queue update leave
// four free slots, one short of the queued turn's reservation.
async fn fill_before_queue(handle: &super::handle::SessionHandle) {
    for mode in [Mode::Plan, Mode::Coding].into_iter().cycle().take(28) {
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
            "id": "vendor/model-a",
            "context_length": 123456,
            "top_provider": { "max_completion_tokens": 4321 }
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
        requests[0].path.ends_with("/models"),
        "the first request is catalog discovery: {:?}",
        requests[0].path
    );

    catalog_gate.notify_one();
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(2))
        .await
        .expect("chat request follows discovery");
    let requests = server.requests();
    assert!(
        !requests[1].path.ends_with("/models"),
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
    let models = json!({ "data": [{ "id": "vendor/model-a" }] }).to_string();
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
        .filter(|request| !request.path.ends_with("/models"))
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
