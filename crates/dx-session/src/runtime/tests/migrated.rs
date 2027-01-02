//! Coverage migrated from the retired terminal driver to neutral runtime tests.

use std::sync::Arc;

use dx_core::content::{Content, ImageInput};
use dx_core::event::{AgentEvent, HistoryEntry, HistoryRole};
use dx_core::message::Message;
use dx_core::policy::Mode;
use dx_core::usage::Usage;
use dx_openai::test_support::{FakeServer, Reply, RequestRecord};
use serde_json::json;
use tokio::sync::Notify;

use super::*;
use crate::runtime::actor::ActorCommand;
use crate::runtime::requests::AttachmentInput;
use crate::session::{JournalRecord, SessionId, SessionJournal};

pub(crate) async fn create_journal(fixture: &Fixture, records: Vec<JournalRecord>) -> SessionId {
    let journal = SessionJournal::create(
        &fixture.paths,
        &fixture.project,
        Some(MODEL.to_owned()),
        Mode::Coding,
        Default::default(),
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("journal created");
    let id = journal.id().clone();
    for record in records {
        match record {
            JournalRecord::Attachment { attachment } => {
                journal
                    .record_attachment(attachment)
                    .await
                    .expect("attachment");
            }
            other => journal.append(other).await.expect("record appended"),
        }
    }
    journal.sync().await.expect("journal synced");
    drop(journal);
    id
}

fn user_record(text: &str) -> JournalRecord {
    JournalRecord::Message {
        queue_id: None,
        message: Message::user_text(text),
    }
}

fn assistant_record(text: &str) -> JournalRecord {
    JournalRecord::Message {
        queue_id: None,
        message: Message::assistant(vec![Content::text(text)]),
    }
}

fn large_turn_records(turns: usize) -> Vec<JournalRecord> {
    let mut records = Vec::with_capacity(turns * 2);

    for index in 0..turns {
        records.push(user_record(&format!("turn {index}\n{}", "x".repeat(5_000))));
        records.push(assistant_record(&"y".repeat(5_000)));
    }

    records
}

fn reasoning_record(text: &str) -> JournalRecord {
    JournalRecord::Reasoning(dx_core::ReasoningRecord {
        text: text.to_owned(),
        block: 0,
    })
}

fn history_rows(entries: &[HistoryEntry]) -> Vec<(HistoryRole, String)> {
    entries
        .iter()
        .map(|entry| (entry.role, entry.text.clone()))
        .collect()
}

fn conversation_texts(conversation: &dx_core::message::Conversation) -> Vec<String> {
    conversation.messages().iter().map(Message::text).collect()
}

fn request_texts(request: &RequestRecord) -> Vec<String> {
    request.body["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .filter(|message| matches!(message["role"].as_str(), Some("user" | "assistant")))
        .filter_map(|message| match &message["content"] {
            serde_json::Value::String(text) => Some(text.clone()),
            serde_json::Value::Array(parts) => {
                let text = parts
                    .iter()
                    .filter_map(|part| part["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("");
                (!text.is_empty()).then_some(text)
            }
            _ => None,
        })
        .collect()
}

async fn next_transition(events: &mut SessionEvents) -> SessionTransition {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let record = events.recv().await.expect("event stream stays open");
            if let EventKind::Transition(transition) = record.kind {
                return transition;
            }
        }
    })
    .await
    .expect("a transition arrived")
}

async fn until_history(events: &mut SessionEvents) -> Vec<HistoryEntry> {
    loop {
        if let SessionTransition::HistoryRestored { entries } = next_transition(events).await {
            return entries;
        }
    }
}

async fn until_rewound(events: &mut SessionEvents) -> (Vec<HistoryEntry>, String) {
    loop {
        if let SessionTransition::Rewound { entries, prompt } = next_transition(events).await {
            return (entries, prompt);
        }
    }
}

async fn until_warning(events: &mut SessionEvents, needle: &str) -> String {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let record = events.recv().await.expect("event stream stays open");
            if let EventKind::Agent { event, .. } = record.kind
                && let AgentEvent::Warning { message } = event.as_ref()
                && message.contains(needle)
            {
                return message.clone();
            }
        }
    })
    .await
    .expect("warning arrived")
}

async fn until_compaction_finished(events: &mut SessionEvents) -> Vec<AgentEvent> {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut observed = Vec::new();

        loop {
            let record = events.recv().await.expect("event stream stays open");

            if let EventKind::Agent { event, .. } = record.kind {
                let event = (*event).clone();
                let finished = matches!(event, AgentEvent::CompactionFinished { .. });

                observed.push(event);

                if finished {
                    return observed;
                }
            }
        }
    })
    .await
    .expect("compaction finished")
}

async fn wait_for_turn_started(events: &mut SessionEvents) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let record = events.recv().await.expect("event stream stays open");
            if let EventKind::Agent { event, .. } = record.kind
                && matches!(event.as_ref(), AgentEvent::TurnStarted { .. })
            {
                return;
            }
        }
    })
    .await
    .expect("turn started");
}

async fn open_resumed(
    fixture: &Fixture,
    id: &SessionId,
    server_base_url: String,
) -> (SessionHandle, SessionEvents) {
    let settings = fixture.settings(server_base_url, Mode::Coding);
    let (handle, events) = open(fixture.options(&settings, OpenTarget::Resume(id.clone())))
        .await
        .expect("resumed runtime opens");
    wait_for_discovery_settled(&handle).await;
    (handle, events)
}

#[tokio::test]
async fn rewind_truncates_and_the_next_request_sees_only_the_retained_prefix() {
    let server = TestServer::start(vec![text_reply("reply three")]).await;
    let fixture = Fixture::new();
    let id = create_journal(
        &fixture,
        vec![
            user_record("first"),
            assistant_record("reply one"),
            user_record("second"),
            assistant_record("reply two"),
            JournalRecord::Usage {
                record: dx_core::journal::UsageRecord {
                    request_id: "request-1".to_owned(),
                    model: "test/model".to_owned(),
                    agent: "root".to_owned(),
                    kind: "turn".to_owned(),
                    usage: Usage::default(),
                },
            },
        ],
    )
    .await;
    let (handle, mut events) = open_resumed(&fixture, &id, server.base_url()).await;
    let initial = until_history(&mut events).await;
    assert_eq!(
        history_rows(&initial),
        vec![
            (HistoryRole::User, "first".to_owned()),
            (HistoryRole::Assistant, "reply one".to_owned()),
            (HistoryRole::User, "second".to_owned()),
            (HistoryRole::Assistant, "reply two".to_owned()),
        ]
    );

    handle.rewind(1).await.expect("rewind accepted");
    let (entries, prompt) = until_rewound(&mut events).await;
    assert_eq!(prompt, "second");
    assert_eq!(
        history_rows(&entries),
        vec![
            (HistoryRole::User, "first".to_owned()),
            (HistoryRole::Assistant, "reply one".to_owned()),
        ]
    );

    let now = load_read_only(&fixture.paths, &id).expect("journal loads");
    assert_eq!(
        conversation_texts(&now.conversation),
        vec!["first", "reply one"]
    );
    assert_eq!(now.usage.len(), 1, "usage history survives a rewind");
    let text = String::from_utf8(fixture.journal_bytes(&id)).unwrap();
    assert!(text.contains("\"kind\":\"rewind\""), "{text}");
    assert!(text.contains("reply two"), "the journal stays append-only");

    let ticket = handle.submit(Prompt::new("third")).await.expect("submit");
    let mut received = Vec::new();
    collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("turn completes");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        request_texts(&requests[0]),
        vec!["first", "reply one", "third"]
    );

    handle.shutdown().await.expect("shutdown");
    let loaded = load_read_only(&fixture.paths, &id).expect("journal loads");
    assert_eq!(
        conversation_texts(&loaded.conversation),
        vec!["first", "reply one", "third", "reply three"]
    );
    assert!(
        loaded
            .usage
            .iter()
            .any(|record| record.request_id == "request-1"),
        "the usage recorded before the rewind was dropped"
    );
}

#[tokio::test]
async fn rewind_to_oldest_leaves_an_empty_conversation() {
    let server = TestServer::start(vec![text_reply("again reply")]).await;
    let fixture = Fixture::new();
    let id = create_journal(
        &fixture,
        vec![user_record("first"), assistant_record("one")],
    )
    .await;
    let (handle, mut events) = open_resumed(&fixture, &id, server.base_url()).await;
    let _ = until_history(&mut events).await;

    handle.rewind(0).await.expect("rewind accepted");
    let (entries, prompt) = until_rewound(&mut events).await;
    assert!(entries.is_empty(), "{entries:?}");
    assert_eq!(prompt, "first");

    let now = load_read_only(&fixture.paths, &id).expect("journal loads");
    assert!(now.conversation.is_empty());

    let ticket = handle.submit(Prompt::new("again")).await.expect("submit");
    let mut received = Vec::new();
    collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("turn completes");
    let requests = server.requests();
    assert_eq!(request_texts(&requests[0]), vec!["again"]);

    handle.shutdown().await.expect("shutdown");
    let loaded = load_read_only(&fixture.paths, &id).expect("journal loads");
    assert_eq!(
        conversation_texts(&loaded.conversation),
        vec!["again", "again reply"]
    );
}

#[tokio::test]
async fn multiple_rewinds_share_the_same_prefix_and_survive_resume() {
    let server = TestServer::start(vec![text_reply("unused")]).await;
    let fixture = Fixture::new();
    let id = create_journal(
        &fixture,
        vec![
            user_record("first"),
            assistant_record("one"),
            user_record("second"),
            assistant_record("two"),
            user_record("third"),
            assistant_record("three"),
        ],
    )
    .await;
    let (handle, mut events) = open_resumed(&fixture, &id, server.base_url()).await;
    let _ = until_history(&mut events).await;

    handle.rewind(2).await.expect("first rewind");
    let (first_entries, first_prompt) = until_rewound(&mut events).await;
    assert_eq!(first_prompt, "third");
    assert_eq!(
        history_rows(&first_entries),
        vec![
            (HistoryRole::User, "first".to_owned()),
            (HistoryRole::Assistant, "one".to_owned()),
            (HistoryRole::User, "second".to_owned()),
            (HistoryRole::Assistant, "two".to_owned()),
        ]
    );

    handle.rewind(1).await.expect("second rewind");
    let (entries, prompt) = until_rewound(&mut events).await;
    assert_eq!(prompt, "second");
    assert_eq!(
        history_rows(&entries),
        vec![
            (HistoryRole::User, "first".to_owned()),
            (HistoryRole::Assistant, "one".to_owned()),
        ]
    );
    handle.shutdown().await.expect("shutdown");

    let loaded = load_read_only(&fixture.paths, &id).expect("journal loads");
    assert_eq!(
        history_rows(&crate::runtime::requests::history_entries(
            &loaded.conversation
        )),
        history_rows(&entries)
    );

    let (handle, mut events) = open_resumed(&fixture, &id, server.base_url()).await;
    let restored = until_history(&mut events).await;
    assert_eq!(history_rows(&restored), history_rows(&entries));

    handle.rewind(0).await.expect("third rewind");
    let (empty_entries, empty_prompt) = until_rewound(&mut events).await;
    assert!(empty_entries.is_empty());
    assert_eq!(empty_prompt, "first");
    handle.shutdown().await.expect("shutdown");
    let loaded = load_read_only(&fixture.paths, &id).expect("journal loads");
    assert!(loaded.conversation.is_empty());
}

#[tokio::test]
async fn rewind_counts_only_ordinary_user_prompts() {
    let server = TestServer::start(vec![text_reply("unused")]).await;
    let fixture = Fixture::new();
    let image = ImageInput::new("image/png", fixture.temp.path().join("shot.png"), 1, 1, 10);
    let id = create_journal(
        &fixture,
        vec![
            JournalRecord::Message {
                queue_id: None,
                message: Message::user_text("Start swarm \"audit\" for: check")
                    .with_source(dx_core::message::MessageSource::Swarm),
            },
            JournalRecord::Message {
                queue_id: None,
                message: Message::user_text(
                    "<agent_notice agent=\"a1\" status=\"completed\">\nreport\n</agent_notice>",
                ),
            },
            JournalRecord::Message {
                queue_id: None,
                message: Message::user_with_images(None, vec![image.clone()]),
            },
            user_record("first"),
            assistant_record("one"),
            user_record("second"),
        ],
    )
    .await;
    let (handle, mut events) = open_resumed(&fixture, &id, server.base_url()).await;
    let initial = until_history(&mut events).await;
    assert_eq!(initial[0].role, HistoryRole::Swarm);
    assert_eq!(initial[0].text, HistoryRole::SWARM_STARTED);
    assert!(!initial[0].text.contains("audit"));
    assert_eq!(initial[1].role, HistoryRole::Info);
    assert_eq!(initial[2].role, HistoryRole::User);
    assert!(initial[2].text.is_empty());
    assert_eq!(initial[2].images, vec![image.clone()]);

    handle.rewind(0).await.expect("rewind accepted");
    let (entries, prompt) = until_rewound(&mut events).await;
    assert_eq!(prompt, "first");
    assert_eq!(entries.len(), 3, "{entries:?}");
    assert_eq!(entries[0].role, HistoryRole::Swarm);
    assert_eq!(entries[0].text, HistoryRole::SWARM_STARTED);
    assert_eq!(entries[1].role, HistoryRole::Info);
    assert_eq!(entries[2].images, vec![image]);
    assert!(
        entries
            .iter()
            .all(|entry| entry.text != "first" && entry.text != "second")
    );
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn rewind_drops_selected_images_but_not_draft_attachments() {
    let server = TestServer::start(vec![text_reply("unused")]).await;
    let fixture = Fixture::new();
    let first = ImageInput::new("image/png", fixture.temp.path().join("one.png"), 1, 1, 2);
    let second = ImageInput::new("image/png", fixture.temp.path().join("two.png"), 1, 1, 3);
    let draft = ImageInput::new("image/png", fixture.temp.path().join("draft.png"), 1, 1, 4);
    let id = create_journal(
        &fixture,
        vec![
            JournalRecord::Attachment {
                attachment: first.clone(),
            },
            JournalRecord::Message {
                queue_id: None,
                message: Message::user_with_images(Some("first".to_owned()), vec![first.clone()]),
            },
            assistant_record("reply one"),
            JournalRecord::Attachment {
                attachment: second.clone(),
            },
            JournalRecord::Message {
                queue_id: None,
                message: Message::user_with_images(Some("second".to_owned()), vec![second.clone()]),
            },
            JournalRecord::Attachment {
                attachment: draft.clone(),
            },
        ],
    )
    .await;
    let (handle, mut events) = open_resumed(&fixture, &id, server.base_url()).await;
    let initial = until_history(&mut events).await;
    assert_eq!(initial[0].images, vec![first.clone()]);
    assert_eq!(initial[2].images, vec![second.clone()]);

    handle.rewind(1).await.expect("rewind accepted");
    let (entries, prompt) = until_rewound(&mut events).await;
    assert_eq!(prompt, "second");
    assert_eq!(history_rows(&entries)[0].1, "first");
    assert_eq!(entries[0].images, vec![first]);
    assert!(
        entries
            .iter()
            .all(|entry| entry.images != vec![second.clone()])
    );
    handle.shutdown().await.expect("shutdown");

    let loaded = load_read_only(&fixture.paths, &id).expect("journal loads");
    assert_eq!(
        conversation_texts(&loaded.conversation),
        vec!["first", "reply one"]
    );
    assert_eq!(loaded.attachments, vec![draft]);
    assert!(
        !loaded
            .conversation
            .messages()
            .iter()
            .flat_map(Message::images)
            .any(|image| image.path == second.path)
    );
}

#[tokio::test]
async fn rewind_keeps_retained_reasoning_and_drops_dropped_reasoning() {
    let server = TestServer::start(vec![text_reply("unused")]).await;
    let fixture = Fixture::new();
    let id = create_journal(
        &fixture,
        vec![
            user_record("first"),
            reasoning_record("kept thought"),
            assistant_record("one"),
            user_record("second"),
            reasoning_record("dropped thought"),
            assistant_record("two"),
        ],
    )
    .await;
    let (handle, mut events) = open_resumed(&fixture, &id, server.base_url()).await;
    let initial = until_history(&mut events).await;
    assert_eq!(
        history_rows(&initial),
        vec![
            (HistoryRole::User, "first".to_owned()),
            (HistoryRole::Reasoning, "kept thought".to_owned()),
            (HistoryRole::Assistant, "one".to_owned()),
            (HistoryRole::User, "second".to_owned()),
            (HistoryRole::Reasoning, "dropped thought".to_owned()),
            (HistoryRole::Assistant, "two".to_owned()),
        ]
    );

    handle.rewind(1).await.expect("rewind accepted");
    let (entries, prompt) = until_rewound(&mut events).await;
    assert_eq!(prompt, "second");
    assert_eq!(
        history_rows(&entries),
        vec![
            (HistoryRole::User, "first".to_owned()),
            (HistoryRole::Reasoning, "kept thought".to_owned()),
            (HistoryRole::Assistant, "one".to_owned()),
        ]
    );
    handle.shutdown().await.expect("shutdown");
    let loaded = load_read_only(&fixture.paths, &id).expect("journal loads");
    assert_eq!(
        loaded.reasoning_history,
        vec![dx_core::event::HistoryReasoning {
            before_message: 1,
            text: "kept thought".to_owned(),
            occurrence: dx_core::event::OccurrenceId::new(
                0,
                dx_core::event::HistoryRole::Reasoning,
                1
            ),
        }]
    );
}

#[tokio::test]
async fn rewind_keeps_reasoning_from_a_live_turn() {
    let server = TestServer::start(vec![
        reasoning_reply("live kept thought", "reply one"),
        reasoning_reply("live dropped thought", "reply two"),
    ])
    .await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: false }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;

    for prompt in ["first", "second"] {
        let ticket = handle
            .submit(Prompt::new(prompt))
            .await
            .expect("prompt admitted");
        let mut received = Vec::new();
        collect_turn(ticket, &mut events, &mut received)
            .await
            .expect("turn completes");
    }

    handle.rewind(1).await.expect("rewind accepted");
    let (entries, prompt) = until_rewound(&mut events).await;
    assert_eq!(prompt, "second");
    assert_eq!(
        history_rows(&entries),
        vec![
            (HistoryRole::User, "first".to_owned()),
            (HistoryRole::Reasoning, "live kept thought".to_owned()),
            (HistoryRole::Assistant, "reply one".to_owned()),
        ]
    );
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn rewind_refuses_an_ordinal_out_of_range_without_changing_anything() {
    let server = TestServer::start(vec![text_reply("unused")]).await;
    let fixture = Fixture::new();
    let id = create_journal(
        &fixture,
        vec![user_record("first"), assistant_record("one")],
    )
    .await;
    let (handle, mut events) = open_resumed(&fixture, &id, server.base_url()).await;
    let _ = until_history(&mut events).await;
    let before = fixture.journal_bytes(&id);

    let error = handle.rewind(5).await.expect_err("out of range");
    assert!(
        error.to_string().contains("no user message at index 5"),
        "{error}"
    );
    handle.shutdown().await.expect("shutdown");
    assert_eq!(fixture.journal_bytes(&id), before);
}

#[tokio::test]
async fn rewind_refuses_while_a_turn_is_running() {
    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![text_reply("done").with_gate(Arc::clone(&gate))]).await;
    let fixture = Fixture::new();
    let id = create_journal(
        &fixture,
        vec![user_record("first"), assistant_record("one")],
    )
    .await;
    let (handle, mut events) = open_resumed(&fixture, &id, server.base_url()).await;
    let _ = until_history(&mut events).await;

    let ticket = handle.submit(Prompt::new("running")).await.expect("submit");
    wait_for_turn_started(&mut events).await;
    handle.rewind(0).await.expect("active rewind is warned");
    until_warning(&mut events, "finish the current turn before rewinding").await;

    handle.cancel().await.expect("cancel accepted");
    gate.notify_one();
    let _ = tokio::time::timeout(Duration::from_secs(5), ticket.finish())
        .await
        .expect("cancelled turn settles");
    handle.shutdown().await.expect("shutdown");

    let raw = String::from_utf8(fixture.journal_bytes(&id)).unwrap();
    assert!(!raw.contains("\"kind\":\"rewind\""), "{raw}");
    let loaded = load_read_only(&fixture.paths, &id).expect("journal loads");
    assert_eq!(
        conversation_texts(&loaded.conversation),
        vec!["first", "one", "running"]
    );
}

#[tokio::test]
async fn rewind_refuses_while_discovery_is_pending() {
    let catalog_gate = Arc::new(Notify::new());
    let models = json!({ "data": [{ "model_group": "vendor/model-a" }] }).to_string();
    let server = FakeServer::start(vec![
        Reply::json(models).with_gate(Arc::clone(&catalog_gate)),
        Reply::json("{}"),
    ])
    .await;
    let fixture = Fixture::new();
    let id = create_journal(&fixture, vec![user_record("first")]).await;
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::Resume(id.clone())))
        .await
        .expect("open succeeds");
    let _ = until_history(&mut events).await;

    let error = handle.rewind(0).await.expect_err("discovery blocks rewind");
    assert!(
        error
            .to_string()
            .contains("cannot rewind: waiting for model"),
        "{error}"
    );
    catalog_gate.notify_one();
    handle.shutdown().await.expect("shutdown");
    let loaded = load_read_only(&fixture.paths, &id).expect("journal loads");
    assert_eq!(conversation_texts(&loaded.conversation), vec!["first"]);
}

#[tokio::test]
async fn rewind_refuses_while_the_follow_up_queue_is_held() {
    let server = TestServer::start(vec![text_reply("unused")]).await;
    let fixture = Fixture::new();
    let held = crate::session::QueuedInput {
        id: uuid::Uuid::new_v4().to_string(),
        text: "held".to_owned(),
        skill: None,
    };
    let id = create_journal(
        &fixture,
        vec![
            user_record("first"),
            assistant_record("one"),
            JournalRecord::QueueAdded {
                id: held.id.clone(),
                text: held.text.clone(),
                skill: None,
            },
        ],
    )
    .await;
    let (handle, mut events) = open_resumed(&fixture, &id, server.base_url()).await;
    let _ = until_history(&mut events).await;
    let before = fixture.journal_bytes(&id);

    let error = handle
        .rewind(0)
        .await
        .expect_err("queued follow-up blocks rewind");
    assert!(
        error
            .to_string()
            .contains("cannot rewind while follow-up messages are queued"),
        "{error}"
    );
    handle.shutdown().await.expect("shutdown");
    assert_eq!(fixture.journal_bytes(&id), before);
    let loaded = load_read_only(&fixture.paths, &id).expect("journal loads");
    assert_eq!(loaded.queued, vec![held]);
    assert_eq!(
        conversation_texts(&loaded.conversation),
        vec!["first", "one"]
    );
}

#[tokio::test]
async fn rewind_refuses_when_its_journal_write_fails() {
    let server = TestServer::start(vec![text_reply("unused")]).await;
    let fixture = Fixture::new();
    let id = create_journal(
        &fixture,
        vec![user_record("first"), assistant_record("one")],
    )
    .await;
    let (handle, mut events) = open_resumed(&fixture, &id, server.base_url()).await;
    let _ = until_history(&mut events).await;
    let before = fixture.journal_bytes(&id);

    handle
        .fail_next_journal_write()
        .await
        .expect("failure injected");
    let error = handle.rewind(0).await.expect_err("rewind write fails");
    assert!(
        error.to_string().contains("injected journal write failure"),
        "{error}"
    );
    let shutdown = handle
        .shutdown()
        .await
        .expect_err("failed journal reports on shutdown");
    assert!(
        shutdown
            .to_string()
            .contains("injected journal write failure"),
        "{shutdown}"
    );
    assert_eq!(fixture.journal_bytes(&id), before);
    let loaded = load_read_only(&fixture.paths, &id).expect("journal loads");
    assert_eq!(
        conversation_texts(&loaded.conversation),
        vec!["first", "one"]
    );
}

#[tokio::test]
async fn rewind_refuses_after_the_journal_has_failed() {
    let server = TestServer::start(vec![text_reply("unused")]).await;
    let fixture = Fixture::new();
    let id = create_journal(
        &fixture,
        vec![user_record("first"), assistant_record("one")],
    )
    .await;
    let (handle, mut events) = open_resumed(&fixture, &id, server.base_url()).await;
    let _ = until_history(&mut events).await;
    let before = fixture.journal_bytes(&id);

    handle
        .fail_next_journal_write()
        .await
        .expect("failure injected");
    let queue_error = handle
        .queue("trigger".to_owned())
        .await
        .expect_err("queue write fails");
    assert!(
        queue_error
            .to_string()
            .contains("could not record the queued follow-up")
            && queue_error
                .to_string()
                .contains("injected journal write failure"),
        "{queue_error}"
    );

    let error = handle
        .rewind(0)
        .await
        .expect_err("failed journal blocks rewind");
    assert!(
        error.to_string().contains("Session writes are blocked"),
        "{error}"
    );
    let shutdown = handle
        .shutdown()
        .await
        .expect_err("failed journal reports on shutdown");
    assert!(
        shutdown
            .to_string()
            .contains("injected journal write failure"),
        "{shutdown}"
    );
    assert_eq!(fixture.journal_bytes(&id), before);
    let loaded = load_read_only(&fixture.paths, &id).expect("journal loads");
    assert_eq!(
        conversation_texts(&loaded.conversation),
        vec!["first", "one"]
    );
}

pub(crate) fn fork_png() -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend_from_slice(&13_u32.to_be_bytes());
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&4_u32.to_be_bytes());
    bytes.extend_from_slice(&4_u32.to_be_bytes());
    bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
    bytes.extend_from_slice(&[0, 0, 0, 0]);
    bytes.extend_from_slice(b"IEND");
    bytes
}

async fn until_session_changed(events: &mut SessionEvents, from: &str) -> String {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let SessionTransition::SessionChanged { session_id } = next_transition(events).await
                && session_id != from
            {
                return session_id;
            }
        }
    })
    .await
    .expect("session changed")
}

fn journal_kinds(path: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .expect("journal reads")
        .lines()
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line).expect("journal line")["kind"]
                .as_str()
                .expect("kind")
                .to_owned()
        })
        .collect()
}

#[tokio::test]
async fn fork_creates_an_independent_copy_and_releases_the_source() {
    let server = TestServer::start(vec![text_reply("unused")]).await;
    let fixture = Fixture::new();
    let id = create_journal(
        &fixture,
        vec![user_record("first prompt"), assistant_record("first reply")],
    )
    .await;
    let source_path = fixture.paths.journal_path(id.as_str());
    let original_bytes = std::fs::read(&source_path).unwrap();
    let expected_entries = crate::runtime::requests::history_entries(
        &load_read_only(&fixture.paths, &id).unwrap().conversation,
    );

    let (handle, mut events) = open_resumed(&fixture, &id, server.base_url()).await;
    let _ = until_history(&mut events).await;

    handle.fork().await.expect("fork accepted");
    let fork_id = until_session_changed(&mut events, id.as_str()).await;
    assert_ne!(fork_id, id.as_str());
    let fork_history = until_history(&mut events).await;
    assert_eq!(fork_history, expected_entries);

    // The source lock is released with the switch while the runtime stays on
    // the fork.
    let (reopened, reopened_loaded) = SessionJournal::open(
        &fixture.paths,
        &id,
        &fixture.project,
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("source journal reopens after fork");
    assert_eq!(
        conversation_texts(&reopened_loaded.conversation),
        vec!["first prompt", "first reply"]
    );
    drop(reopened);

    handle.fork().await.expect("fork of fork accepted");
    let fork2_id = until_session_changed(&mut events, &fork_id).await;
    assert_ne!(fork2_id, fork_id);
    assert_ne!(fork2_id, id.as_str());
    let fork2_history = until_history(&mut events).await;
    assert_eq!(fork2_history, expected_entries);

    let (reopened_fork, fork_loaded) = SessionJournal::open(
        &fixture.paths,
        &crate::session::SessionId::parse(&fork_id).unwrap(),
        &fixture.project,
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("first fork reopens");
    assert_eq!(
        conversation_texts(&fork_loaded.conversation),
        vec!["first prompt", "first reply"]
    );
    assert!(fork_loaded.usage.is_empty());
    assert!(fork_loaded.queued.is_empty());
    assert!(fork_loaded.attachments.is_empty());
    assert!(fork_loaded.tasks.is_empty());
    assert!(fork_loaded.members.is_empty());
    assert!(fork_loaded.swarm.is_none());
    drop(reopened_fork);
    handle.shutdown().await.expect("shutdown");

    assert_eq!(
        std::fs::read(&source_path).unwrap(),
        original_bytes,
        "the source journal bytes stay unchanged"
    );
    let fork2_path = fixture.paths.journal_path(&fork2_id);
    let fork1_path = fixture.paths.journal_path(&fork_id);
    assert_ne!(fork1_path, source_path);
    assert_ne!(fork2_path, source_path);
    assert_ne!(fork2_path, fork1_path);
    assert!(!fork1_path.is_symlink() && !fork2_path.is_symlink());

    for id in [id.as_str(), fork_id.as_str(), fork2_id.as_str()] {
        let (journal, loaded) = SessionJournal::open(
            &fixture.paths,
            &crate::session::SessionId::parse(id).unwrap(),
            &fixture.project,
            Arc::clone(&fixture.ledger),
        )
        .await
        .expect("fork journal reopens");
        assert_eq!(
            conversation_texts(&loaded.conversation),
            vec!["first prompt", "first reply"],
            "{id}"
        );
        drop(journal);
    }

    let wanted = [id.as_str().to_owned(), fork_id.clone(), fork2_id.clone()];
    let mut titles = crate::session::summaries(&fixture.paths)
        .into_iter()
        .filter(|listing| wanted.contains(&listing.id.to_string()))
        .map(|listing| listing.title)
        .collect::<Vec<_>>();
    titles.sort();
    assert_eq!(titles, vec!["first prompt"; 3]);
}

#[tokio::test]
async fn fork_copies_evidence_images_audit_and_projection_without_side_state() {
    use dx_core::Continuation;
    use dx_core::journal::{ModelAttempt, UsageRecord};
    use dx_core::tool::{ToolCall, ToolResult, ToolStatus};

    let server = TestServer::start(vec![text_reply("unused")]).await;
    let fixture = Fixture::new();
    let journal = SessionJournal::create(
        &fixture.paths,
        &fixture.project,
        Some(MODEL.to_owned()),
        Mode::Coding,
        Default::default(),
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("source journal");
    let id = journal.id().clone();
    let source_user_image =
        crate::images::attach_bytes(&fixture.paths, &id, &fork_png(), Some("image/png"), 1024)
            .expect("user image");
    let source_result_image =
        crate::images::attach_bytes(&fixture.paths, &id, &fork_png(), Some("image/png"), 1024)
            .expect("result image");
    let pending_image =
        crate::images::attach_bytes(&fixture.paths, &id, &fork_png(), Some("image/png"), 1024)
            .expect("pending image");
    let outer_call = ToolCall::new("outer-1", "read_file", json!({ "path": "src/lib.rs" }));
    let outer_result = ToolResult::new(&outer_call, ToolStatus::Ok, "file contents", false)
        .with_images(vec![source_result_image.clone()]);
    let nested_call = ToolCall::new("nested-1", "read_file", json!({ "path": "nested.txt" }));
    let nested_result = ToolResult::new(&nested_call, ToolStatus::Ok, "nested contents", false);
    let continuation = Continuation::new(
        "openrouter",
        "vendor/model-a",
        json!({ "opaque": "signature" }),
    );
    let user_message = Message::user_with_images(
        Some("first prompt".to_owned()),
        vec![source_user_image.clone()],
    );

    for record in [
        JournalRecord::Message {
            queue_id: None,
            message: user_message,
        },
        JournalRecord::Message {
            queue_id: None,
            message: Message::assistant(vec![
                Content::text("checking"),
                Content::ToolCall(outer_call.clone()),
                Content::continuation(continuation),
            ]),
        },
        JournalRecord::Dispatch {
            call: outer_call.clone(),
            parent_call_id: None,
        },
        JournalRecord::ToolResult {
            result: outer_result,
            parent_call_id: None,
            arguments: None,
        },
        JournalRecord::Dispatch {
            call: nested_call.clone(),
            parent_call_id: Some(outer_call.id.clone()),
        },
        JournalRecord::ToolResult {
            result: nested_result,
            parent_call_id: Some(outer_call.id.clone()),
            arguments: Some(nested_call.arguments.clone()),
        },
        JournalRecord::Message {
            queue_id: None,
            message: Message::assistant(vec![Content::text("final answer")]),
        },
        JournalRecord::Compaction(dx_core::CompactionRecord {
            checkpoint: None,
            summary: "earlier summary".to_owned(),
            covered_messages: 2,
            model: "vendor/model-a".to_owned(),
            chunks: 1,
        }),
        JournalRecord::Usage {
            record: UsageRecord {
                request_id: "req-1".to_owned(),
                model: "vendor/model-a".to_owned(),
                agent: "root".to_owned(),
                kind: "turn".to_owned(),
                usage: Usage {
                    input_tokens: Some(10),
                    cost_usd: Some("0.50".to_owned()),
                    ..Default::default()
                },
            },
        },
        JournalRecord::ModelAttempt(ModelAttempt {
            request_id: "req-1".to_owned(),
            model: "vendor/model-a".to_owned(),
            agent: "root".to_owned(),
            step: 1,
            max_output_tokens: None,
            message_count: 2,
        }),
        JournalRecord::Attachment {
            attachment: pending_image,
        },
        JournalRecord::Task(dx_core::TaskRecord::Created {
            id: None,
            title: "a task".to_owned(),
            deps: Vec::new(),
        }),
        JournalRecord::SwarmStarted {
            name: "audit".to_owned(),
            task: "audit it".to_owned(),
            budget_usd: "5".to_owned(),
            at_ms: 1_000,
        },
        JournalRecord::SwarmFinished {
            name: "audit".to_owned(),
            spent_usd: "0".to_owned(),
        },
        JournalRecord::AgentFinished {
            agent: "a1".to_owned(),
            status: "paused".to_owned(),
            steps: 1,
            elapsed_ms: 10,
            worktree: None,
            summary: "member report".to_owned(),
        },
    ] {
        journal.append(record).await.expect("source record");
    }
    journal.sync().await.expect("source synced");
    let source_loaded = load_read_only(&fixture.paths, &id).expect("source loads");
    assert_eq!(source_loaded.nested_audit.len(), 1);
    assert!(source_loaded.projection.is_some());
    assert_eq!(source_loaded.attachments.len(), 1);
    assert_eq!(source_loaded.usage.len(), 1);
    drop(journal);

    let (handle, mut events) = open_resumed(&fixture, &id, server.base_url()).await;
    let _ = until_history(&mut events).await;
    handle.fork().await.expect("fork accepted");
    let fork_id = until_session_changed(&mut events, id.as_str()).await;
    let _ = until_history(&mut events).await;
    handle.shutdown().await.expect("shutdown");

    let loaded = load_read_only(
        &fixture.paths,
        &crate::session::SessionId::parse(&fork_id).unwrap(),
    )
    .expect("fork loads");
    assert_eq!(loaded.nested_audit.len(), 1);
    assert!(loaded.projection.is_some());
    assert!(loaded.usage.is_empty());
    assert!(loaded.queued.is_empty());
    assert!(loaded.attachments.is_empty());
    assert!(loaded.tasks.is_empty());
    assert!(loaded.swarm.is_none());
    assert!(loaded.members.is_empty());

    let messages = loaded.conversation.messages();
    let user_image = messages[0].images().next().expect("fork user image");
    let result_image = messages[2]
        .results()
        .next()
        .expect("fork tool result")
        .images
        .first()
        .expect("fork result image");
    assert_ne!(user_image.path, source_user_image.path);
    assert_ne!(result_image.path, source_result_image.path);
    assert!(
        user_image
            .path
            .starts_with(fixture.paths.attachment_dir(&fork_id))
    );
    assert!(
        result_image
            .path
            .starts_with(fixture.paths.attachment_dir(&fork_id))
    );
    assert_eq!(std::fs::read(&user_image.path).unwrap(), fork_png());
    assert_eq!(std::fs::read(&result_image.path).unwrap(), fork_png());
    assert_eq!(
        messages[1].continuation().map(|c| c.payload.clone()),
        Some(json!({ "opaque": "signature" }))
    );
    assert_eq!(
        messages[2].results().next().unwrap().status,
        dx_core::tool::ToolStatus::Ok
    );
    assert!(source_user_image.path.exists());
    assert!(source_result_image.path.exists());
    let kinds = journal_kinds(&fixture.paths.journal_path(&fork_id));
    assert!(kinds.iter().any(|kind| kind == "dispatch"));
    assert!(kinds.iter().any(|kind| kind == "tool_result"));
}

#[tokio::test]
async fn fork_preserves_history_for_the_next_request() {
    let server = TestServer::start(vec![text_reply("forked reply")]).await;
    let fixture = Fixture::new();
    let id = create_journal(
        &fixture,
        vec![user_record("first prompt"), assistant_record("first reply")],
    )
    .await;
    let source_path = fixture.paths.journal_path(id.as_str());
    let source_bytes = std::fs::read(&source_path).unwrap();
    let (handle, mut events) = open_resumed(&fixture, &id, server.base_url()).await;
    let _ = until_history(&mut events).await;

    handle.fork().await.expect("fork accepted");
    let fork_id = until_session_changed(&mut events, id.as_str()).await;
    let _ = until_history(&mut events).await;

    let ticket = handle
        .submit(Prompt::new("next question"))
        .await
        .expect("submit after fork");
    let mut received = Vec::new();
    collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("turn completes");
    handle.shutdown().await.expect("shutdown");

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    // LiteLLM carries no per-session header or session_id field; the fork is
    // visible in its own journal, which the next request's history follows.
    assert_eq!(request.body["model"], json!("vendor/model-a"));
    assert_eq!(
        request_texts(request),
        vec!["first prompt", "first reply", "next question"]
    );
    assert_ne!(fork_id, id.to_string());
    assert_eq!(std::fs::read(&source_path).unwrap(), source_bytes);
    let loaded = load_read_only(
        &fixture.paths,
        &crate::session::SessionId::parse(&fork_id).unwrap(),
    )
    .expect("fork loads");
    assert_eq!(
        conversation_texts(&loaded.conversation),
        vec![
            "first prompt",
            "first reply",
            "next question",
            "forked reply"
        ]
    );
}

#[tokio::test]
async fn fork_refusal_reasons_cover_empty_queue_and_active_swarm() {
    let server = TestServer::start(vec![text_reply("unused")]).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let current = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;

    let empty = create_journal(&fixture, Vec::new()).await;
    handle.resume(empty).await.expect("resume empty");
    let error = handle.fork().await.expect_err("empty fork refused");
    assert!(error.to_string().contains("nothing to fork"), "{error}");

    let queued = create_journal(
        &fixture,
        vec![
            user_record("queued prompt"),
            JournalRecord::QueueAdded {
                id: "queued-1".to_owned(),
                text: "follow up".to_owned(),
                skill: None,
            },
        ],
    )
    .await;
    handle.resume(queued).await.expect("resume queued");
    let error = handle.fork().await.expect_err("queued fork refused");
    assert!(
        error.to_string().contains("follow-up messages are queued"),
        "{error}"
    );

    let swarm = create_journal(
        &fixture,
        vec![
            user_record("swarm prompt"),
            JournalRecord::SwarmStarted {
                name: "audit".to_owned(),
                task: "audit the parser".to_owned(),
                budget_usd: "5".to_owned(),
                at_ms: 1_000,
            },
        ],
    )
    .await;
    handle.resume(swarm).await.expect("resume swarm");
    let error = handle.fork().await.expect_err("active swarm fork refused");
    assert!(
        error
            .to_string()
            .contains("cannot fork while a swarm is active")
            && !error.to_string().contains("audit"),
        "{error}"
    );
    let _ = current;
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn fork_refuses_while_a_turn_is_running() {
    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![text_reply("done").with_gate(Arc::clone(&gate))]).await;
    let fixture = Fixture::new();
    let id = create_journal(&fixture, vec![user_record("first prompt")]).await;
    let (handle, mut events) = open_resumed(&fixture, &id, server.base_url()).await;
    let _ = until_history(&mut events).await;

    let ticket = handle.submit(Prompt::new("work")).await.expect("submit");
    wait_for_turn_started(&mut events).await;
    handle.fork().await.expect("active fork is warned");
    until_warning(&mut events, "finish the current turn before forking").await;
    handle.cancel().await.expect("cancel");
    gate.notify_one();
    let _ = tokio::time::timeout(Duration::from_secs(5), ticket.finish())
        .await
        .expect("cancelled turn settles");
    handle.shutdown().await.expect("shutdown");

    let ids = std::fs::read_dir(&fixture.paths.sessions)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(ids, vec![id.to_string()]);
}

#[tokio::test]
async fn fork_refuses_a_blocked_journal_and_leaves_no_fork() {
    let server = TestServer::start(vec![text_reply("unused")]).await;
    let fixture = Fixture::new();
    let id = create_journal(&fixture, vec![user_record("first prompt")]).await;
    let (handle, mut events) = open_resumed(&fixture, &id, server.base_url()).await;
    let _ = until_history(&mut events).await;

    handle
        .fail_next_journal_write()
        .await
        .expect("failure injected");
    let _ = handle.queue("trigger".to_owned()).await;
    let error = handle
        .fork()
        .await
        .expect_err("blocked journal refuses fork");
    assert!(
        error.to_string().contains("Session writes are blocked"),
        "{error}"
    );
    let _ = handle.shutdown().await;
    let listed = crate::session::summaries(&fixture.paths);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id.to_string(), id.to_string());
}

#[tokio::test]
async fn fork_fails_cleanly_when_an_image_can_not_be_copied() {
    let server = TestServer::start(vec![text_reply("unused")]).await;
    let fixture = Fixture::new();
    let journal = SessionJournal::create(
        &fixture.paths,
        &fixture.project,
        Some(MODEL.to_owned()),
        Mode::Coding,
        Default::default(),
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("source journal");
    let id = journal.id().clone();
    let image =
        crate::images::attach_bytes(&fixture.paths, &id, &fork_png(), Some("image/png"), 1024)
            .expect("image attached");
    journal
        .append(JournalRecord::Message {
            queue_id: None,
            message: Message::user_with_images(
                Some("first prompt".to_owned()),
                vec![image.clone()],
            ),
        })
        .await
        .expect("message appended");
    journal.sync().await.expect("synced");
    drop(journal);
    std::fs::remove_file(&image.path).expect("source image removed");

    let (handle, mut events) = open_resumed(&fixture, &id, server.base_url()).await;
    let _ = until_history(&mut events).await;
    let error = handle.fork().await.expect_err("missing image fails fork");
    assert!(error.to_string().contains("cannot fork session"), "{error}");
    let _ = handle.shutdown().await;
    let listed = crate::session::summaries(&fixture.paths);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id.to_string(), id.to_string());
}

#[tokio::test]
async fn audit_compaction_survives_resume_and_updates_the_checkpoint() {
    let verdict = "Verdict: dangling CNAME";
    let followup = format!(
        "{verdict}; new finding: expired DS. {}",
        "details ".repeat(150)
    );
    let server = TestServer::start(vec![
        text_reply(verdict),
        Reply::json(json!({"data":[{"model_group":"vendor/model-a"}]}).to_string()),
        text_reply(&followup),
        text_reply("dangling CNAME and expired DS"),
    ])
    .await;
    let fixture = Fixture::new();
    let mut records = vec![user_record("Audit DNS")];
    for i in 0..19 {
        let call = dx_core::ToolCall::new(
            format!("audit-{i}"),
            if i == 0 { "skill" } else { "bash" },
            serde_json::json!({}),
        );
        let result =
            dx_core::ToolResult::new(&call, dx_core::ToolStatus::Ok, "noise".repeat(900), false);
        records.push(JournalRecord::Message {
            queue_id: None,
            message: Message::assistant(vec![Content::ToolCall(call.clone())]),
        });
        records.push(JournalRecord::Dispatch {
            call,
            parent_call_id: None,
        });
        records.push(JournalRecord::ToolResult {
            result,
            parent_call_id: None,
            arguments: None,
        });
    }
    records.push(assistant_record(verdict));
    let id = create_journal(&fixture, records).await;
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.context_limit = Some(128_000);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::Resume(id.clone())))
        .await
        .unwrap();
    wait_for_discovery_settled(&handle).await;
    let _ = until_history(&mut events).await;
    handle
        .compact_focused(" preserve the DNS findings ")
        .await
        .unwrap();
    let _ = until_compaction_finished(&mut events).await;
    handle.shutdown().await.unwrap();
    let loaded = load_read_only(&fixture.paths, &id).unwrap();
    assert_eq!(loaded.conversation.messages().len(), 40);
    let projection = loaded.projection.unwrap();
    let meta = projection.checkpoint.as_ref().unwrap();
    assert_eq!((meta.read, meta.replaced, meta.retained), (40, 40, 0));
    assert!(meta.after < meta.before);
    assert_eq!(meta.user_positions, [0]);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::Resume(id.clone())))
        .await
        .unwrap();
    wait_for_discovery_settled(&handle).await;
    let entries = until_history(&mut events).await;
    assert_eq!(
        entries.last().unwrap().compaction.as_deref(),
        Some(&projection)
    );
    eprintln!(
        "Audit: {} -> {} estimated input tokens, {} retained",
        meta.before, meta.after, meta.retained
    );
    let ticket = handle
        .submit(Prompt::new("Which issues did you find?"))
        .await
        .unwrap();
    collect_turn(ticket, &mut events, &mut Vec::new())
        .await
        .unwrap();
    handle.compact().await.unwrap();
    let _ = until_compaction_finished(&mut events).await;
    handle.shutdown().await.unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert!(request_texts(&requests[0]).join("").contains(verdict));
    assert!(
        requests[0]
            .body
            .to_string()
            .contains("preserve the DNS findings")
    );
    assert_eq!(
        request_texts(&requests[1]),
        ["Audit DNS", "Which issues did you find?"]
    );
    assert!(requests[1].body.to_string().contains(verdict));
    for request in &requests[1..] {
        let body = request.body.to_string();
        assert!(!body.contains("noise") && !body.contains("preserve the DNS findings"));
    }
    let second = request_texts(&requests[2]).join("");
    assert_eq!(second.matches("Previous conversation summary:").count(), 1);
    assert!(second.contains("expired DS"));
    let updated = load_read_only(&fixture.paths, &id)
        .unwrap()
        .projection
        .unwrap();
    assert_eq!(updated.covered_messages, 42);
    assert_eq!(updated.read_through(), 42);
    assert_eq!(updated.checkpoint.unwrap().user_positions, [0, 40]);
}

#[tokio::test]
async fn manual_compaction_compacts_and_persists_without_starting_a_turn() {
    let server = TestServer::start(vec![
        text_reply("summary of older work"),
        text_reply("after compact"),
    ])
    .await;
    let fixture = Fixture::new();
    let id = create_journal(&fixture, large_turn_records(10)).await;
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.context_limit = Some(128_000);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::Resume(id.clone())))
        .await
        .expect("resumed runtime opens");
    wait_for_discovery_settled(&handle).await;
    let _ = until_history(&mut events).await;

    handle.compact().await.expect("compaction succeeds");

    let observed = until_compaction_finished(&mut events).await;
    let started = observed
        .iter()
        .find_map(|event| match event {
            AgentEvent::CompactionStarted {
                estimated_tokens,
                context_limit,
            } => Some((*estimated_tokens, *context_limit)),
            _ => None,
        })
        .expect("compaction started");
    let finished = observed
        .iter()
        .find_map(|event| match event {
            AgentEvent::CompactionFinished {
                covered_messages,
                summary_chars,
                ..
            } => Some((*covered_messages, *summary_chars)),
            _ => None,
        })
        .expect("compaction finished");

    assert!(started.0 > 0, "{started:?}");
    assert_eq!(started.1, 128_000);
    assert!(finished.0 > 0, "{finished:?}");
    assert_eq!(finished.1, "summary of older work".chars().count());
    assert!(!observed.iter().any(|event| matches!(
        event,
        AgentEvent::TurnStarted { .. } | AgentEvent::TurnFinished { .. }
    )));
    assert_eq!(server.requests().len(), 1, "only the summary request ran");

    let loaded = load_read_only(&fixture.paths, &id).expect("journal loads");
    let projection = loaded.projection.expect("projection committed");
    assert_eq!(projection.summary, "summary of older work");
    assert_eq!(projection.covered_messages, finished.0);
    assert_eq!(loaded.conversation.messages().len(), 20);
    let raw = String::from_utf8(fixture.journal_bytes(&id)).unwrap();
    assert!(raw.contains("\"kind\":\"compaction\""), "{raw}");

    let ticket = handle
        .submit(Prompt::new("after compact"))
        .await
        .expect("submit");
    let mut received = Vec::new();
    collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("turn completes");

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let system = requests[1].body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .find(|message| message["role"] == "system")
        .and_then(|message| message["content"].as_str())
        .unwrap_or_default();
    assert!(
        system.contains("[earlier conversation summary]"),
        "{system}"
    );
    assert!(
        request_texts(&requests[1])
            .iter()
            .filter(|text| text.starts_with("turn 0\n"))
            .count()
            == 1
    );
    assert!(
        request_texts(&requests[1])
            .iter()
            .any(|text| text == "after compact")
    );
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn manual_compaction_cancels_the_active_turn_before_compacting() {
    let active_gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        text_reply("active reply").with_gate(Arc::clone(&active_gate)),
        text_reply("summary after cancel"),
    ])
    .await;
    let fixture = Fixture::new();
    let id = create_journal(&fixture, large_turn_records(10)).await;
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.context_limit = Some(128_000);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::Resume(id.clone())))
        .await
        .expect("resumed runtime opens");
    wait_for_discovery_settled(&handle).await;
    let _ = until_history(&mut events).await;

    let ticket = handle
        .submit(Prompt::new("active prompt"))
        .await
        .expect("submit");
    wait_for_turn_started(&mut events).await;
    server.wait_for_requests(1).await;

    assert!(handle.compact_focused(&"x".repeat(300_000)).await.is_err());
    handle
        .compact_focused("keep  the audit")
        .await
        .expect("active compaction completes");
    assert!(
        server.requests()[1]
            .body
            .to_string()
            .contains("keep  the audit")
    );
    active_gate.notify_one();
    let finished = tokio::time::timeout(Duration::from_secs(5), ticket.finish())
        .await
        .expect("cancelled turn settles");
    assert!(
        matches!(
            finished,
            Err(SessionError::Agent(dx_core::AgentError::Cancelled))
        ),
        "{finished:?}"
    );

    let observed = until_compaction_finished(&mut events).await;
    let cancelled_at = observed
        .iter()
        .position(|event| {
            matches!(
                event,
                AgentEvent::TurnFinished {
                    reason: dx_core::TurnFinishReason::Cancelled,
                    ..
                }
            )
        })
        .expect("cancelled turn finished");
    let compact_at = observed
        .iter()
        .position(|event| matches!(event, AgentEvent::CompactionStarted { .. }))
        .expect("compaction started");
    assert!(
        cancelled_at < compact_at,
        "compaction started before the cancelled turn finished: {observed:?}"
    );
    assert_eq!(
        server.requests().len(),
        2,
        "active request then summary request"
    );
    handle.shutdown().await.expect("shutdown");

    let loaded = load_read_only(&fixture.paths, &id).expect("journal loads");
    assert_eq!(
        loaded.projection.expect("projection").summary,
        "summary after cancel"
    );
}

#[tokio::test]
async fn manual_compaction_without_a_model_refuses_without_a_request() {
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
        .compact()
        .await
        .expect_err("a model-less session refuses compaction");
    let message = error.to_string();
    assert!(message.contains("no model is selected"), "{message}");
    assert!(message.contains("/login"), "{message}");
    assert!(message.contains("/model"), "{message}");
    assert!(server.requests().is_empty());
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn manual_compaction_refuses_while_discovery_is_pending() {
    let catalog_gate = Arc::new(Notify::new());
    let models = json!({ "data": [{ "model_group": "vendor/model-a" }] }).to_string();
    let server = FakeServer::start(vec![
        Reply::json(models).with_gate(Arc::clone(&catalog_gate)),
        Reply::json("{}"),
    ])
    .await;
    let fixture = Fixture::new();
    let id = create_journal(&fixture, vec![user_record("first")]).await;
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::Resume(id.clone())))
        .await
        .expect("open succeeds");
    let _ = until_history(&mut events).await;

    let error = handle
        .compact()
        .await
        .expect_err("discovery blocks compaction");
    assert!(
        error
            .to_string()
            .contains("cannot compact: waiting for model"),
        "{error}"
    );
    catalog_gate.notify_one();
    let _ = handle.shutdown().await;
    let loaded = load_read_only(&fixture.paths, &id).expect("journal loads");
    assert!(loaded.projection.is_none());
}

#[tokio::test]
async fn manual_compaction_refuses_a_blocked_journal() {
    let server = TestServer::start(vec![text_reply("unused")]).await;
    let fixture = Fixture::new();
    let id = create_journal(&fixture, vec![user_record("first prompt")]).await;
    let (handle, mut events) = open_resumed(&fixture, &id, server.base_url()).await;
    let _ = until_history(&mut events).await;

    handle
        .fail_next_journal_write()
        .await
        .expect("failure injected");
    let _ = handle.queue("trigger".to_owned()).await;
    let error = handle
        .compact()
        .await
        .expect_err("blocked journal refuses compaction");
    assert!(
        error.to_string().contains("Session writes are blocked"),
        "{error}"
    );
    assert!(server.requests().is_empty());
    let _ = handle.shutdown().await;
    let raw = String::from_utf8(fixture.journal_bytes(&id)).unwrap();
    assert!(!raw.contains("\"kind\":\"compaction\""), "{raw}");
}

#[tokio::test]
async fn manual_compaction_nothing_to_compact_reports_reason() {
    let server = TestServer::start(Vec::new()).await;
    let fixture = Fixture::new();
    let id = create_journal(&fixture, vec![user_record("short")]).await;
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.context_limit = Some(128_000);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::Resume(id.clone())))
        .await
        .expect("resumed runtime opens");
    wait_for_discovery_settled(&handle).await;
    let _ = until_history(&mut events).await;

    let error = handle
        .compact()
        .await
        .expect_err("short history has nothing to compact");
    assert!(matches!(error, SessionError::InvalidInput(_)), "{error}");
    assert!(error.to_string().contains("nothing to compact"), "{error}");
    assert!(server.requests().is_empty());
    handle.shutdown().await.expect("shutdown");

    let loaded = load_read_only(&fixture.paths, &id).expect("journal loads");
    assert!(loaded.projection.is_none());
    assert_eq!(conversation_texts(&loaded.conversation), vec!["short"]);
}

#[tokio::test]
async fn manual_compaction_failure_reports_and_keeps_projection() {
    let server = TestServer::start(vec![Reply::status(
        400,
        r#"{"error":{"message":"summary rejected"}}"#,
    )])
    .await;
    let fixture = Fixture::new();
    let mut records = large_turn_records(10);
    records.push(JournalRecord::Compaction(dx_core::CompactionRecord {
        checkpoint: None,
        summary: "existing summary".to_owned(),
        covered_messages: 2,
        model: "vendor/model-a".to_owned(),
        chunks: 1,
    }));
    let id = create_journal(&fixture, records).await;
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.context_limit = Some(128_000);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::Resume(id.clone())))
        .await
        .expect("resumed runtime opens");
    wait_for_discovery_settled(&handle).await;
    let _ = until_history(&mut events).await;

    let error = handle
        .compact()
        .await
        .expect_err("summary failure surfaces");
    let message = error.to_string();
    assert!(message.contains("context compaction failed"), "{message}");
    assert!(
        message.contains("the original context was retained"),
        "{message}"
    );
    assert_eq!(server.requests().len(), 1);
    handle.shutdown().await.expect("shutdown");

    let loaded = load_read_only(&fixture.paths, &id).expect("journal loads");
    assert_eq!(
        loaded.projection,
        Some(dx_core::Projection {
            checkpoint: None,
            summary: "existing summary".to_owned(),
            covered_messages: 2,
        })
    );
    assert_eq!(loaded.conversation.messages().len(), 20);
    let raw = String::from_utf8(fixture.journal_bytes(&id)).unwrap();
    assert_eq!(
        raw.matches("\"kind\":\"compaction\",\"summary\"").count(),
        1,
        "{raw}"
    );
    assert!(
        raw.contains("\"kind\":\"compaction\",\"summary\":\"existing summary\""),
        "{raw}"
    );
}

#[tokio::test]
async fn manual_compaction_cancellation_keeps_context_and_releases_the_pass() {
    let summary_gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        text_reply("never used").with_gate(Arc::clone(&summary_gate)),
    ])
    .await;
    let fixture = Fixture::new();
    let id = create_journal(&fixture, large_turn_records(10)).await;
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.context_limit = Some(128_000);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::Resume(id.clone())))
        .await
        .expect("resumed runtime opens");
    wait_for_discovery_settled(&handle).await;
    let _ = until_history(&mut events).await;

    let compact = handle.compact();
    tokio::pin!(compact);
    tokio::select! {
        result = &mut compact => panic!("compaction finished before the gate: {result:?}"),
        () = server.wait_for_requests(1) => {}
    }

    handle.cancel().await.expect("cancel the compaction");
    summary_gate.notify_one();
    let error = compact
        .await
        .expect_err("a cancelled compaction reports its failure");
    assert!(
        error.to_string().contains("compaction was cancelled"),
        "{error}"
    );
    handle.shutdown().await.expect("shutdown");

    let loaded = load_read_only(&fixture.paths, &id).expect("journal loads");
    assert!(loaded.projection.is_none());
    assert_eq!(loaded.conversation.messages().len(), 20);
}

#[tokio::test]
async fn notices_wait_for_manual_compaction_and_release_in_order() {
    use dx_core::subagent::{AgentId, AgentNotice, AgentReport, ChildStatus};

    let fixture = Fixture::new();
    let pidfile = fixture.temp.path().join("compact-notice.pid");
    let summary_gate = Arc::new(Notify::new());
    let command = format!(
        "echo $$ > '{}'; printf bg-done; exec sleep 300",
        pidfile.display()
    );
    let server = TestServer::start(vec![
        tool_reply(
            "call-bg",
            "bash",
            &json!({ "command": command, "background": true }),
        ),
        text_reply("summary during notice test").with_gate(Arc::clone(&summary_gate)),
        text_reply("notice reply"),
    ])
    .await;
    let id = create_journal(&fixture, large_turn_records(10)).await;
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.context_limit = Some(128_000);
    settings.max_steps = Some(1);
    settings.agents.wake_on_finish = true;
    settings.notify_on_exit = true;
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::Resume(id.clone())))
        .await
        .expect("resumed runtime opens");
    wait_for_discovery_settled(&handle).await;
    let _ = until_history(&mut events).await;

    let started = handle
        .submit(Prompt::new("start managed process"))
        .await
        .expect("submit");
    let mut received = Vec::new();
    collect_turn(started, &mut events, &mut received)
        .await
        .expect("initial turn completes");
    let pid = wait_for_pid(&pidfile).await;

    let mut process_exits = handle.process_exits.resubscribe();
    let compact = handle.compact();
    tokio::pin!(compact);
    tokio::select! {
        result = &mut compact => panic!("compaction finished before the gate: {result:?}"),
        () = server.wait_for_requests(2) => {}
    }

    handle
        .root_notices
        .as_ref()
        .expect("agents enabled")
        .push(AgentNotice {
            report: AgentReport {
                agent: AgentId::new("worker"),
                role: "worker".to_owned(),
                status: ChildStatus::Sleeping,
                summary: "agent report during compaction".to_owned(),
                steps: 1,
                usage: Default::default(),
                worktree: None,
                elapsed_ms: 1,
            },
        });
    assert!(
        std::process::Command::new("kill")
            .arg(pid.to_string())
            .status()
            .expect("kill")
            .success()
    );
    tokio::time::timeout(Duration::from_secs(5), process_exits.recv())
        .await
        .expect("exit broadcast")
        .expect("managed process exits");
    assert_eq!(
        handle.root_notices.as_ref().expect("agents enabled").len(),
        1,
        "the agent notice stayed queued while compaction ran"
    );

    summary_gate.notify_one();
    compact.await.expect("compaction succeeds");

    let mut observed = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let record = events.recv().await.expect("event stream stays open");

            if let EventKind::Agent { event, .. } = record.kind {
                let event = *event;
                let finished = matches!(event, AgentEvent::TurnFinished { turn: 2, .. });

                observed.push(event);

                if finished {
                    return;
                }
            }
        }
    })
    .await
    .expect("the wake turn finishes after compaction");

    let compact_at = observed
        .iter()
        .position(|event| matches!(event, AgentEvent::CompactionFinished { .. }))
        .expect("compaction finished");
    let agent_at = observed
        .iter()
        .position(|event| matches!(event, AgentEvent::AgentNoticeDelivered { .. }))
        .expect("agent notice delivered");
    let process_at = observed
        .iter()
        .position(|event| matches!(event, AgentEvent::ProcessNoticeDelivered { .. }))
        .expect("process notice delivered");
    let wake_at = observed
        .iter()
        .position(|event| matches!(event, AgentEvent::TurnStarted { turn: 2 }))
        .expect("wake turn started");
    assert!(
        compact_at < agent_at
            && agent_at < process_at
            && agent_at < wake_at
            && compact_at < process_at,
        "notices or wake work escaped before compaction: {observed:?}"
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    let wake = body_text(&requests[2].body);
    assert!(wake.contains("agent report during compaction"), "{wake}");
    assert!(wake.contains("bg-done"), "{wake}");
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn automatic_compaction_defers_queued_followups_until_it_finishes() {
    let summary_gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        text_reply("summary during automatic").with_gate(Arc::clone(&summary_gate)),
        text_reply("turn reply"),
        text_reply("queued reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let id = create_journal(&fixture, large_turn_records(10)).await;
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.context_limit = Some(128_000);
    settings.max_steps = Some(1);
    settings.compaction.threshold_percent = Some(1);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::Resume(id)))
        .await
        .expect("resumed runtime opens");
    wait_for_discovery_settled(&handle).await;
    let _ = until_history(&mut events).await;

    let ticket = handle
        .submit(Prompt::new("active prompt"))
        .await
        .expect("submit");
    wait_for_turn_started(&mut events).await;
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(1))
        .await
        .expect("automatic compaction request arrives");

    let mut queue = Box::pin(handle.queue("queued follow-up".to_owned()));
    assert!(
        futures_util::poll!(queue.as_mut()).is_pending(),
        "queue admission completed during compaction"
    );
    handle
        .processes_snapshot()
        .await
        .expect("snapshot is processed during compaction");
    assert!(
        futures_util::poll!(queue.as_mut()).is_pending(),
        "the queued follow-up was admitted before compaction finished"
    );
    assert_eq!(server.requests().len(), 1);

    summary_gate.notify_one();
    queue
        .await
        .expect("the queued follow-up is accepted after compaction");

    let mut records = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut finished = 0;
        while finished < 2 {
            let record = events.recv().await.expect("event stream stays open");
            if let EventKind::Agent { event, .. } = &record.kind
                && matches!(event.as_ref(), AgentEvent::TurnFinished { .. })
            {
                finished += 1;
            }
            records.push(record);
        }
    })
    .await
    .expect("the active and queued turns finish");

    let compact_at = records
        .iter()
        .position(|record| {
            matches!(
                record.kind,
                EventKind::Agent { ref event, .. }
                    if matches!(event.as_ref(), AgentEvent::CompactionFinished { .. })
            )
        })
        .expect("automatic compaction finished");
    let queue_at = records
        .iter()
        .position(|record| {
            matches!(
                &record.kind,
                EventKind::Transition(SessionTransition::QueueUpdated { items, .. })
                    if items.iter().any(|item| item == "queued follow-up")
            )
        })
        .expect("queued follow-up announced");
    assert!(
        compact_at < queue_at,
        "the queued follow-up was announced before compaction finished"
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert!(body_text(&requests[2].body).contains("queued follow-up"));
    drop(ticket);
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn automatic_compaction_defers_member_wakeups_until_it_finishes() {
    use dx_core::subagent::ChildStatus;

    let summary_gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        text_reply("summary during member wait").with_gate(Arc::clone(&summary_gate)),
        text_reply("active reply"),
        text_reply("member reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let journal = SessionJournal::create(
        &fixture.paths,
        &fixture.project,
        Some(MODEL.to_owned()),
        Mode::Coding,
        Default::default(),
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("journal created");
    let id = journal.id().clone();
    for record in large_turn_records(10) {
        journal.append(record).await.expect("message recorded");
    }
    let mut member = restored_member_request("a1");
    member.session_id = id.as_str().to_owned();
    journal
        .append(JournalRecord::MemberAdded {
            request: Box::new(member),
        })
        .await
        .expect("member restored");
    journal
        .append(JournalRecord::MemberState {
            agent: "a1".to_owned(),
            status: ChildStatus::Sleeping,
        })
        .await
        .expect("member sleeping");
    journal.sync().await.expect("journal synced");
    drop(journal);

    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.context_limit = Some(128_000);
    settings.max_steps = Some(1);
    settings.compaction.threshold_percent = Some(1);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::Resume(id)))
        .await
        .expect("resumed runtime opens");
    wait_for_discovery_settled(&handle).await;
    let _ = until_history(&mut events).await;

    let ticket = handle
        .submit(Prompt::new("active prompt"))
        .await
        .expect("submit");
    wait_for_turn_started(&mut events).await;
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(1))
        .await
        .expect("automatic compaction request arrives");

    let mut wake = Box::pin(handle.message_member("a1".to_owned(), "wake now".to_owned()));
    assert!(futures_util::poll!(wake.as_mut()).is_pending());
    handle
        .processes_snapshot()
        .await
        .expect("snapshot is processed during compaction");
    assert!(
        futures_util::poll!(wake.as_mut()).is_pending(),
        "the member wake completed before compaction finished"
    );
    assert_eq!(server.requests().len(), 1);

    summary_gate.notify_one();
    wake.await
        .expect("member message admitted after compaction");

    let mut observed = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut active_finished = false;
        let mut member_finished = false;
        while !active_finished || !member_finished {
            let record = events.recv().await.expect("event stream stays open");
            if let EventKind::Agent { event, .. } = record.kind {
                let event = *event;
                match &event {
                    AgentEvent::TurnFinished { .. } if !active_finished => {
                        active_finished = true;
                    }
                    AgentEvent::AgentFinished { agent, .. } if agent == "a1" => {
                        member_finished = true;
                    }
                    _ => {}
                }
                observed.push(event);
            }
        }
    })
    .await
    .expect("the active turn and woken member finish");

    let compact_at = observed
        .iter()
        .position(|event| matches!(event, AgentEvent::CompactionFinished { .. }))
        .expect("compaction finished");
    let member_at = observed
        .iter()
        .position(|event| {
            matches!(
                event,
                AgentEvent::AgentEvent { agent, .. } if agent == "a1"
            )
        })
        .expect("member started after release");
    assert!(
        compact_at < member_at,
        "member work started before compaction finished: {observed:?}"
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert!(body_text(&requests[2].body).contains("wake now"));
    drop(ticket);
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn failed_manual_compaction_releases_deferred_followups() {
    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        Reply::status(400, r#"{"error":{"message":"summary rejected"}}"#)
            .with_gate(Arc::clone(&gate)),
        text_reply("follow-up reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let id = create_journal(&fixture, large_turn_records(10)).await;
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.context_limit = Some(128_000);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::Resume(id)))
        .await
        .expect("resumed runtime opens");
    wait_for_discovery_settled(&handle).await;
    let _ = until_history(&mut events).await;

    let compact = handle.compact();
    tokio::pin!(compact);
    tokio::select! {
        result = &mut compact => panic!("compaction finished before the gate: {result:?}"),
        () = server.wait_for_requests(1) => {}
    }
    let mut queue = Box::pin(handle.queue("after failure".to_owned()));
    assert!(futures_util::poll!(queue.as_mut()).is_pending());

    gate.notify_one();
    let error = compact
        .await
        .expect_err("a failed compaction reports its failure");
    assert!(
        error.to_string().contains("context compaction failed"),
        "{error}"
    );
    queue
        .await
        .expect("the queued follow-up is admitted after the failure");

    let mut records = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let record = events.recv().await.expect("event stream stays open");
            let finished = matches!(
                &record.kind,
                EventKind::Agent { event, .. }
                    if matches!(event.as_ref(), AgentEvent::TurnFinished { .. })
            );
            records.push(record);
            if finished {
                return;
            }
        }
    })
    .await
    .expect("the queued follow-up runs after the failed compaction");

    let compact_at = records
        .iter()
        .position(|record| {
            matches!(
                &record.kind,
                EventKind::Agent { event, .. }
                    if matches!(event.as_ref(), AgentEvent::CompactionStarted { .. })
            )
        })
        .expect("compaction started");
    let queue_at = records
        .iter()
        .position(|record| {
            matches!(
                &record.kind,
                EventKind::Transition(SessionTransition::QueueUpdated { items, .. })
                    if items.iter().any(|item| item == "after failure")
            )
        })
        .expect("queued follow-up announced");
    assert!(
        compact_at < queue_at,
        "the follow-up was announced before compaction ended"
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(body_text(&requests[1].body).contains("after failure"));
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn cancelled_manual_compaction_releases_pending_notices_after_cancel() {
    use dx_core::subagent::{AgentId, AgentNotice, AgentReport, ChildStatus};

    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        text_reply("never used").with_gate(Arc::clone(&gate)),
        text_reply("explicit reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let id = create_journal(&fixture, large_turn_records(10)).await;
    let mut settings = fixture.settings(server.base_url(), Mode::Coding);
    settings.context_limit = Some(128_000);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::Resume(id.clone())))
        .await
        .expect("resumed runtime opens");
    wait_for_discovery_settled(&handle).await;
    let _ = until_history(&mut events).await;

    let compact = handle.compact();
    tokio::pin!(compact);
    tokio::select! {
        result = &mut compact => panic!("compaction finished before the gate: {result:?}"),
        () = server.wait_for_requests(1) => {}
    }
    handle
        .root_notices
        .as_ref()
        .expect("agents enabled")
        .push(AgentNotice {
            report: AgentReport {
                agent: AgentId::new("worker"),
                role: "worker".to_owned(),
                status: ChildStatus::Sleeping,
                summary: "pending after cancel".to_owned(),
                steps: 1,
                usage: Default::default(),
                worktree: None,
                elapsed_ms: 1,
            },
        });

    handle.cancel().await.expect("cancel the compaction");
    gate.notify_one();
    let error = compact
        .await
        .expect_err("a cancelled compaction reports its failure");
    assert!(
        error.to_string().contains("compaction was cancelled"),
        "{error}"
    );

    let ticket = handle
        .submit(Prompt::new("explicit prompt"))
        .await
        .expect("submit after cancellation");
    let mut received = Vec::new();
    collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("explicit turn completes");

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let body = body_text(&requests[1].body);
    let notice = body
        .find("pending after cancel")
        .expect("notice delivered after cancellation");
    let prompt = body.find("explicit prompt").expect("prompt in request");
    assert!(
        notice < prompt,
        "notice precedes the explicit prompt: {body}"
    );
    let loaded = load_read_only(&fixture.paths, &id).expect("journal loads");
    assert!(loaded.projection.is_none());
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn resume_republishes_restored_models_levels_and_advances_epoch() {
    use dx_core::provider::ReasoningEffort;

    let models = json!({"data": [
        {
            "model_group": "vendor/model-a",
            "max_input_tokens": 64000,
            "supported_reasoning_efforts": ["low"]
        },
        {
            "model_group": "vendor/model-b",
            "max_input_tokens": 128000,
            "supported_reasoning_efforts": ["medium"]
        }
    ]})
    .to_string();
    let server = FakeServer::start(vec![Reply::json(models)]).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;
    let mut reasoning = handle.watch_reasoning();
    tokio::time::timeout(Duration::from_secs(5), async {
        reasoning
            .wait_for(|snapshot| {
                snapshot.value
                    == crate::runtime::subscriptions::ReasoningSnapshot::Loaded {
                        levels: vec![ReasoningEffort::Default, ReasoningEffort::Low],
                    }
            })
            .await
            .expect("reasoning watcher stays open")
    })
    .await
    .expect("startup catalog publishes model A's levels");
    let startup_epoch = reasoning.borrow().epoch;
    assert_eq!(startup_epoch, 1);

    let saved = SessionJournal::create(
        &fixture.paths,
        &fixture.project,
        Some("litellm:vendor/model-b".to_owned()),
        Mode::Coding,
        ReasoningEffort::Max,
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("saved journal");
    let saved_id = saved.id().clone();
    saved
        .record_user_message("saved on model b")
        .await
        .expect("message");
    saved.sync().await.expect("sync");
    drop(saved);

    handle
        .resume(saved_id.clone())
        .await
        .expect("resume succeeds");
    let mut saw_session = false;
    let mut model = None;
    let mut effort = None;
    let mut queue_after_effort = false;
    let mut warnings = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !saw_session || model.is_none() || effort.is_none() || !queue_after_effort {
            let record = events.recv().await.expect("event stream stays open");
            match record.kind {
                EventKind::Transition(SessionTransition::SessionChanged { session_id })
                    if session_id == saved_id.as_str() =>
                {
                    assert_eq!(record.epoch, startup_epoch + 1);
                    saw_session = true;
                }
                EventKind::Transition(SessionTransition::ModelChanged {
                    model: selected, ..
                }) if saw_session => {
                    model = Some(selected);
                }
                EventKind::Transition(SessionTransition::ReasoningEffortChanged {
                    effort: selected,
                }) if saw_session => {
                    effort = Some(selected);
                }
                EventKind::Transition(SessionTransition::QueueUpdated { .. })
                    if saw_session && effort.is_some() =>
                {
                    queue_after_effort = true;
                }
                EventKind::Agent { event, .. } if saw_session => {
                    if let AgentEvent::Warning { message } = event.as_ref() {
                        warnings.push(message.clone());
                    }
                }
                _ => {}
            }
        }
    })
    .await
    .expect("resume publishes restored model and clamped effort");
    assert_eq!(model.as_deref(), Some("vendor/model-b"));
    assert_eq!(effort, Some(ReasoningEffort::Medium));
    assert!(
        warnings.iter().all(|message| {
            !message.contains("does not advertise reasoning")
                && !message.contains("does not offer reasoning level")
        }),
        "a model switch clamp must not warn: {warnings:?}"
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        reasoning
            .wait_for(|snapshot| {
                snapshot.value
                    == crate::runtime::subscriptions::ReasoningSnapshot::Loaded {
                        levels: vec![ReasoningEffort::Default, ReasoningEffort::Medium],
                    }
            })
            .await
            .expect("reasoning watcher stays open")
    })
    .await
    .expect("resumed model levels republished");
    assert_eq!(reasoning.borrow().epoch, startup_epoch + 1);

    let error = handle
        .resume(crate::session::new_session_id())
        .await
        .expect_err("missing session refused");
    assert!(
        error.to_string().contains("cannot resume session"),
        "{error}"
    );
    assert_eq!(reasoning.borrow().epoch, startup_epoch + 1);
    assert_eq!(
        reasoning.borrow().value,
        crate::runtime::subscriptions::ReasoningSnapshot::Loaded {
            levels: vec![ReasoningEffort::Default, ReasoningEffort::Medium],
        }
    );
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn resume_publishes_restored_swarm_and_usage_after_session_changed() {
    use dx_core::board::Post;
    use dx_core::journal::UsageRecord;

    let server = TestServer::start(vec![text_reply("unused")]).await;
    let fixture = Fixture::new();
    let saved = SessionJournal::create(
        &fixture.paths,
        &fixture.project,
        Some(MODEL.to_owned()),
        Mode::Coding,
        Default::default(),
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("saved journal");
    let saved_id = saved.id().clone();
    for record in [
        JournalRecord::Message {
            queue_id: None,
            message: Message::user_text("swarm prompt"),
        },
        JournalRecord::Usage {
            record: UsageRecord {
                request_id: "saved-usage".to_owned(),
                model: "vendor/model-a".to_owned(),
                agent: "root".to_owned(),
                kind: "turn".to_owned(),
                usage: Usage {
                    input_tokens: Some(42),
                    output_tokens: Some(5),
                    cost_usd: Some("0.25".to_owned()),
                    ..Usage::default()
                },
            },
        },
        JournalRecord::SwarmStarted {
            name: "audit".to_owned(),
            task: "audit the parser".to_owned(),
            budget_usd: "5".to_owned(),
            at_ms: 1_000,
        },
        JournalRecord::BoardPost {
            swarm: "audit".to_owned(),
            post: Post {
                id: 1,
                at_ms: 1_000,
                from: "coordinator".to_owned(),
                to: vec!["all".to_owned()],
                text: "the brief".to_owned(),
                done: false,
            },
        },
        JournalRecord::SwarmIntegration {
            name: "audit".to_owned(),
            branch: Some("dx/session/swarm-audit".to_owned()),
            path: fixture
                .temp
                .path()
                .join("worktrees/swarm-audit")
                .display()
                .to_string(),
            base_commit: Some("abc123".to_owned()),
        },
    ] {
        saved.append(record).await.expect("saved record");
    }
    saved.sync().await.expect("sync");
    drop(saved);

    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;

    handle
        .resume(saved_id.clone())
        .await
        .expect("resume succeeds");
    let mut session_index = None;
    let mut usage_index = None;
    let mut swarm = None;
    let mut history = None;
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut index = 0;
        while session_index.is_none()
            || usage_index.is_none()
            || swarm.is_none()
            || history.is_none()
        {
            let record = events.recv().await.expect("event stream stays open");
            index += 1;
            match record.kind {
                EventKind::Transition(SessionTransition::SessionChanged { session_id })
                    if session_id == saved_id.as_str() =>
                {
                    session_index = Some(index);
                }
                EventKind::Transition(SessionTransition::HistoryRestored { entries })
                    if session_index.is_some() =>
                {
                    history = Some(entries);
                }
                EventKind::Transition(SessionTransition::SwarmSnapshot { view })
                    if session_index.is_some() =>
                {
                    swarm = Some(view);
                }
                EventKind::Agent { event, .. }
                    if session_index.is_some()
                        && matches!(event.as_ref(), AgentEvent::UsageRecorded { request_id, input_tokens, .. } if request_id == "saved-usage" && *input_tokens == Some(42)) =>
                {
                    usage_index = Some(index);
                }
                _ => {}
            }
        }
    })
    .await
    .expect("resume publishes restored state");
    assert!(
        session_index < usage_index,
        "the session switch precedes restored usage: {session_index:?} {usage_index:?}"
    );
    assert!(
        history
            .unwrap()
            .iter()
            .any(|entry| entry.text == "swarm prompt"),
        "history restored"
    );
    let swarm = swarm.expect("swarm snapshot");
    assert_eq!(swarm.name, "audit");
    assert_eq!(swarm.phase, dx_core::swarm::SwarmPhase::Live);
    assert_eq!(swarm.budget_usd, "5");
    assert_eq!(swarm.spent_usd, "0");
    assert_eq!(swarm.posts.len(), 1);
    assert_eq!(swarm.posts[0].text, "the brief");
    assert_eq!(swarm.posts[0].at_ms, 1_000);
    assert_eq!(
        swarm.integration_branch.as_deref(),
        Some("dx/session/swarm-audit")
    );
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn resume_matches_fresh_start_state_and_advances_epoch_once() {
    use dx_core::provider::ReasoningEffort;

    let models = json!({"data": [
        {
            "model_group": "vendor/model-a",
            "max_input_tokens": 64000,
            "supported_reasoning_efforts": ["low"]
        }
    ]})
    .to_string();
    let server = FakeServer::start(vec![Reply::json(models.clone()), Reply::json(models)]).await;
    let fixture = Fixture::new();
    let id = create_journal(&fixture, vec![user_record("saved prompt")]).await;

    let (fresh, mut fresh_events) = open_resumed(&fixture, &id, server.base_url()).await;
    let fresh_history = until_history(&mut fresh_events).await;
    let mut fresh_context_watch = fresh.watch_context();
    let mut fresh_reasoning_watch = fresh.watch_reasoning();
    tokio::time::timeout(Duration::from_secs(5), async {
        fresh_context_watch
            .wait_for(|snapshot| {
                snapshot.value.model == "vendor/model-a"
                    && snapshot.value.session_id.as_deref() == Some(id.as_str())
            })
            .await
            .expect("fresh context watcher stays open");
        fresh_reasoning_watch
            .wait_for(|snapshot| {
                matches!(
                    &snapshot.value,
                    crate::runtime::subscriptions::ReasoningSnapshot::Loaded { levels }
                        if levels.contains(&ReasoningEffort::Low)
                )
            })
            .await
            .expect("fresh reasoning watcher stays open");
    })
    .await
    .expect("fresh state published");
    let fresh_context = fresh_context_watch.borrow().clone();
    let fresh_reasoning = fresh_reasoning_watch.borrow().clone();
    fresh.shutdown().await.expect("fresh shutdown");

    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    let initial_history = until_history(&mut events).await;
    assert!(initial_history.is_empty());
    wait_for_discovery_settled(&handle).await;
    let mut context_watch = handle.watch_context();
    let mut reasoning_watch = handle.watch_reasoning();
    let before = context_watch.borrow().epoch;
    assert_eq!(before, 1);
    handle.resume(id.clone()).await.expect("resume succeeds");
    let resumed_history = until_history(&mut events).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        context_watch
            .wait_for(|snapshot| snapshot.epoch == before + 1)
            .await
            .expect("context watcher stays open");
        reasoning_watch
            .wait_for(|snapshot| snapshot.epoch == before + 1)
            .await
            .expect("reasoning watcher stays open");
    })
    .await
    .expect("resume republishes watched state under the new epoch");
    let resumed_context = context_watch.borrow().clone();
    let resumed_reasoning = reasoning_watch.borrow().clone();

    assert_eq!(resumed_history, fresh_history);
    assert_eq!(resumed_context.epoch, before + 1);
    assert_eq!(
        resumed_context.value.session_id.as_deref(),
        Some(id.as_str())
    );
    assert_eq!(resumed_context.value.model, fresh_context.value.model);
    assert_eq!(resumed_context.value.mode, fresh_context.value.mode);
    assert_eq!(
        resumed_context.value.reasoning_effort,
        fresh_context.value.reasoning_effort
    );
    assert_eq!(
        resumed_context.value.context_limit,
        fresh_context.value.context_limit
    );
    assert_eq!(resumed_reasoning.epoch, before + 1);
    assert_eq!(resumed_reasoning.value, fresh_reasoning.value);
    assert_eq!(fresh_reasoning.epoch, 1);
    assert_eq!(
        fresh_reasoning.value,
        crate::runtime::subscriptions::ReasoningSnapshot::Loaded {
            levels: vec![ReasoningEffort::Default, ReasoningEffort::Low],
        }
    );
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn limits_open_on_current_route_and_invalidate_on_model_change() {
    use crate::runtime::subscriptions::{LimitUnit, LimitsView};

    let key_info = r#"{"info":{"spend":"1.5","max_budget":"10","budget_reset_at":1750000000}}"#;
    let server = TestServer::start_with_models(
        vec![Reply::json(key_info)],
        &["vendor/model-a", "vendor/model-b"],
    )
    .await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;
    let mut limits = handle.watch_limits();

    handle.open_usage_limits(1).await.expect("limits open");
    tokio::time::timeout(Duration::from_secs(5), async {
        limits
            .wait_for(|snapshot| {
                snapshot.value.request_id == 1
                    && matches!(&snapshot.value.view, LimitsView::Available { .. })
            })
            .await
            .expect("limits watcher stays open")
    })
    .await
    .expect("litellm limits publish the key budget");
    assert_eq!(limits.borrow().value.route.as_deref(), Some("litellm"));
    let window = match &limits.borrow().value.view {
        LimitsView::Available { windows } => {
            assert_eq!(windows.len(), 1);
            windows[0].clone()
        }
        other => panic!("expected an available key budget: {other:?}"),
    };
    assert_eq!(window.name, "Budget");
    assert_eq!(window.unit, LimitUnit::Usd);
    assert_eq!(window.used_percent, Some(15));
    assert_eq!(window.amount_used.as_deref(), Some("1.5"));
    assert_eq!(window.amount_limit.as_deref(), Some("10"));
    assert_eq!(window.reset_at, Some(1_750_000_000));
    assert_eq!(
        server.requests().len(),
        1,
        "the key info read reached the gateway"
    );

    let duplicate_version = limits.borrow().version;
    handle.open_usage_limits(1).await.expect("duplicate open");

    assert_eq!(limits.borrow().version, duplicate_version);
    assert_eq!(server.requests().len(), 1);

    let pin = crate::model_select::ModelPin::parse("litellm:vendor/model-b").unwrap();
    handle.set_model(pin).await.expect("model changes");
    tokio::time::timeout(Duration::from_secs(5), async {
        limits
            .wait_for(|snapshot| {
                snapshot.value.request_id == 1
                    && matches!(&snapshot.value.view, LimitsView::Unavailable { reason } if reason.contains("model changed"))
            })
            .await
            .expect("limits watcher stays open")
    })
    .await
    .expect("model change invalidates open limits");
    assert_eq!(limits.borrow().value.route.as_deref(), Some("litellm"));
    assert_eq!(server.requests().len(), 1);
    handle.close_usage_limits(1).await.expect("limits close");
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn usage_snapshot_reads_all_time_and_current_session() {
    use dx_core::journal::{AgentJournal as _, UsageRecord};
    use dx_core::metrics::UsageScope;

    let server = TestServer::start(vec![text_reply("unused")]).await;
    let fixture = Fixture::new();
    let other = SessionJournal::create(
        &fixture.paths,
        &fixture.project,
        Some(MODEL.to_owned()),
        Mode::Coding,
        Default::default(),
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("other journal");
    other
        .record_usage(&UsageRecord {
            request_id: "other-request".to_owned(),
            model: "vendor/model-a".to_owned(),
            agent: "root".to_owned(),
            kind: "turn".to_owned(),
            usage: Usage {
                input_tokens: Some(42),
                output_tokens: Some(5),
                cost_usd: Some("0.25".to_owned()),
                ..Usage::default()
            },
        })
        .await
        .expect("usage recorded");
    drop(other);

    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let current_id = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;

    let all = handle
        .usage_snapshot(UsageScope::AllTime)
        .await
        .expect("all-time request");
    assert_eq!(all.scope, UsageScope::AllTime);
    let all_snapshot = all.result.expect("all-time snapshot loads");
    assert_eq!(all_snapshot.totals.input_tokens.value(), Some(42));

    let session = handle
        .usage_snapshot(UsageScope::Session {
            session_id: "bogus".to_owned(),
        })
        .await
        .expect("session request");
    assert_eq!(
        session.scope,
        UsageScope::Session {
            session_id: current_id.clone()
        },
        "session scope always reads the currently owned session"
    );
    let session_snapshot = session.result.expect("session snapshot loads");
    assert_eq!(session_snapshot.totals.logical_requests, 0);
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn side_answer_watch_finishes_and_cancels() {
    use crate::runtime::requests::SideAnswerUpdate;

    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        text_reply("side answer"),
        text_reply("late answer").with_gate(Arc::clone(&gate)),
    ])
    .await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;
    let mut btw = handle.watch_btw();

    handle
        .btw(7, "what is the side answer?".to_owned())
        .await
        .expect("side question accepted");
    tokio::time::timeout(Duration::from_secs(5), async {
        btw.wait_for(|snapshot| {
            matches!(
                &snapshot.value,
                Some(SideAnswerUpdate::Finished { id: 7, answer }) if answer.contains("side answer")
            )
        })
        .await
        .expect("btw watcher stays open")
    })
    .await
    .expect("side answer finishes");

    handle
        .btw(8, "cancel me".to_owned())
        .await
        .expect("second side question accepted");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(2))
        .await
        .expect("second side request reaches provider");
    handle.btw_cancel(8).await.expect("side cancel accepted");
    gate.notify_one();
    server.inner.wait_for_served(3).await;
    assert!(
        !matches!(
            &btw.borrow().value,
            Some(SideAnswerUpdate::Finished { id: 8, .. })
        ),
        "a cancelled side answer must not finish"
    );
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn member_history_unknown_member_reports_empty_with_warning() {
    let server = TestServer::start(vec![text_reply("unused")]).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;

    let history = handle
        .member_history("ghost".to_owned(), 1, 0)
        .await
        .expect("history reply");
    assert!(history.entries.is_empty());
    assert!(history.usage.is_empty());
    until_warning(&mut events, "@ghost is not a member").await;
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn member_history_replies_carry_epoch_and_generation_for_a_b_a() {
    use crate::child_journal::ChildJournal;
    use dx_core::AgentJournal;
    use dx_core::usage::Usage as CoreUsage;

    let server = TestServer::start(vec![text_reply("unused")]).await;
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
    .expect("session journal");
    let id = journal.id().clone();
    for agent in ["A", "B"] {
        let mut request = super::restored_member_request(agent);
        request.session_id = id.as_str().to_owned();
        journal
            .append(JournalRecord::MemberAdded {
                request: Box::new(request),
            })
            .await
            .expect("member added");
    }
    journal.sync().await.expect("session journal sync");
    drop(journal);

    let session_dir = fixture.paths.session_dir(id.as_str());
    let journal_a = ChildJournal::new(&session_dir, id.as_str(), "A", None);
    journal_a
        .record_message(&Message::user_text("old A"))
        .await
        .expect("old A message");
    journal_a
        .record_usage(&dx_core::journal::UsageRecord {
            request_id: "stale-a".to_owned(),
            model: MODEL.to_owned(),
            agent: "A".to_owned(),
            kind: "turn".to_owned(),
            usage: CoreUsage {
                cost_usd: Some("0.11".to_owned()),
                ..CoreUsage::default()
            },
        })
        .await
        .expect("old A usage");
    let journal_b = ChildJournal::new(&session_dir, id.as_str(), "B", None);
    journal_b
        .record_message(&Message::user_text("member B"))
        .await
        .expect("B message");
    journal_b
        .record_usage(&dx_core::journal::UsageRecord {
            request_id: "req-b".to_owned(),
            model: MODEL.to_owned(),
            agent: "B".to_owned(),
            kind: "turn".to_owned(),
            usage: CoreUsage {
                cost_usd: Some("0.22".to_owned()),
                ..CoreUsage::default()
            },
        })
        .await
        .expect("B usage");

    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::Resume(id.clone()),
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;
    let epoch = handle.startup_info().epoch;
    let handle = Arc::new(handle);

    let (entered, release) =
        crate::runtime::actor::member_history_gate::arm(Some(id.to_string()), "A", 1);
    let oldest_handle = Arc::clone(&handle);
    let oldest =
        tokio::spawn(async move { oldest_handle.member_history("A".to_owned(), epoch, 1).await });
    tokio::task::spawn_blocking(move || entered.recv_timeout(Duration::from_secs(10)))
        .await
        .expect("gate waiter")
        .expect("oldest A read reached its gate");

    // The oldest A read already captured its snapshot and is parked. Rewrite A's
    // journal so the reopened A read sees newer content and usage.
    let path = ChildJournal::path_for(&session_dir, "A");
    std::fs::remove_file(&path).expect("remove old A journal");
    let current_a = ChildJournal::new(&session_dir, id.as_str(), "A", None);
    current_a
        .record_message(&Message::user_text("new A"))
        .await
        .expect("new A message");
    current_a
        .record_usage(&dx_core::journal::UsageRecord {
            request_id: "current-a".to_owned(),
            model: MODEL.to_owned(),
            agent: "A".to_owned(),
            kind: "turn".to_owned(),
            usage: CoreUsage {
                cost_usd: Some("0.33".to_owned()),
                ..CoreUsage::default()
            },
        })
        .await
        .expect("new A usage");

    // A user has already switched B then reopened A while the oldest read is
    // still parked at its gate.
    let b_handle = Arc::clone(&handle);
    let b = tokio::spawn(async move { b_handle.member_history("B".to_owned(), epoch, 2).await });
    let current_handle = Arc::clone(&handle);
    let current = tokio::spawn(async move {
        current_handle
            .member_history("A".to_owned(), epoch, 3)
            .await
    });
    tokio::time::sleep(Duration::from_millis(20)).await;

    release.send(()).expect("release oldest A read");
    let oldest_a = oldest
        .await
        .expect("join oldest A")
        .expect("oldest A reply");
    let b = b.await.expect("join B").expect("B reply");
    let current_a = current
        .await
        .expect("join current A")
        .expect("current A reply");

    assert_eq!(
        (
            oldest_a.agent.as_str(),
            oldest_a.context.epoch,
            oldest_a.context.open_generation
        ),
        ("A", epoch, 1)
    );
    assert!(
        oldest_a.entries.iter().any(|entry| entry.text == "old A"),
        "oldest A did not capture its gated snapshot: {:?}",
        oldest_a.entries
    );
    assert_eq!(
        oldest_a
            .usage
            .iter()
            .map(|record| record.request_id.as_str())
            .collect::<Vec<_>>(),
        vec!["stale-a"]
    );
    assert_eq!(
        (b.agent.as_str(), b.context.epoch, b.context.open_generation),
        ("B", epoch, 2)
    );
    assert!(
        b.entries.iter().any(|entry| entry.text == "member B"),
        "B history missing: {:?}",
        b.entries
    );
    assert_eq!(
        (
            current_a.agent.as_str(),
            current_a.context.epoch,
            current_a.context.open_generation
        ),
        ("A", epoch, 3)
    );
    assert!(
        current_a.entries.iter().any(|entry| entry.text == "new A"),
        "current A did not read its new journal: {:?}",
        current_a.entries
    );
    assert_eq!(
        current_a
            .usage
            .iter()
            .map(|record| record.request_id.as_str())
            .collect::<Vec<_>>(),
        vec!["current-a"]
    );
    assert!(
        current_a.entries.iter().all(|entry| entry.text != "old A"),
        "stale A snapshot leaked into the current A reply: {:?}",
        current_a.entries
    );

    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn swarm_member_message_unknown_target_is_refused() {
    let server = TestServer::start(vec![text_reply("unused")]).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;

    handle
        .message_member("nobody".to_owned(), "hello".to_owned())
        .await
        .expect("unknown member is reported as a warning");
    until_warning(&mut events, "no agent named `nobody`").await;
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn stale_selected_image_is_refused_and_starts_no_turn() {
    let server = TestServer::start(vec![text_reply("unused")]).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let id = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;

    let image_id = handle
        .attach(
            1,
            AttachmentInput::Bytes {
                bytes: fork_png(),
                media_type: Some("image/png".to_owned()),
            },
        )
        .await
        .expect("image attached");
    let error = handle
        .submit(Prompt::new("describe it").with_attachments(vec!["stale-image".to_owned()]))
        .await
        .expect_err("stale selection refused");
    assert!(error.to_string().contains("no longer pending"), "{error}");
    assert!(server.requests().is_empty(), "no turn reached the provider");
    let loaded =
        load_read_only(&fixture.paths, &SessionId::parse(&id).unwrap()).expect("journal loads");
    assert!(loaded.conversation.messages().is_empty());
    assert_eq!(loaded.attachments.len(), 1);
    assert_eq!(loaded.attachments[0].path.display().to_string(), image_id);
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn failed_dequeue_neither_retracts_nor_dispatches_queued_prompt() {
    let server = TestServer::start(vec![text_reply("unused")]).await;
    let fixture = Fixture::new();
    let item = crate::session::QueuedInput {
        id: uuid::Uuid::new_v4().to_string(),
        text: "held prompt".to_owned(),
        skill: None,
    };
    let image = ImageInput::new(
        "image/png",
        fixture.temp.path().join("pending.png"),
        1,
        1,
        20,
    );
    let id = create_journal(
        &fixture,
        vec![
            JournalRecord::QueueAdded {
                id: item.id.clone(),
                text: item.text.clone(),
                skill: None,
            },
            JournalRecord::Attachment {
                attachment: image.clone(),
            },
        ],
    )
    .await;
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let options = fixture.options_with_wake(
        &settings,
        OpenTarget::Resume(id.clone()),
        IdleWake::CallerDriven,
    );
    let (handle, mut events) = open(options).await.expect("open succeeds");
    let _ = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;

    handle
        .fail_next_journal_write()
        .await
        .expect("failure injected");
    let error = handle.dequeue().await.expect_err("dequeue write fails");
    assert!(
        error
            .to_string()
            .contains("could not retract pending input")
            && error.to_string().contains("injected journal write failure"),
        "{error}"
    );
    assert!(server.requests().is_empty(), "no turn reached provider");
    let _ = handle.shutdown().await;
    let loaded = load_read_only(&fixture.paths, &id).expect("journal loads");
    assert!(loaded.conversation.messages().is_empty());
    assert_eq!(loaded.queued, vec![item]);
    assert_eq!(loaded.attachments, vec![image]);
}

#[tokio::test]
async fn a_crash_anywhere_in_queue_consumption_neither_loses_nor_duplicates_the_prompt() {
    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        text_reply("first reply").with_gate(Arc::clone(&gate)),
        text_reply("queued reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let id = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;
    let path = fixture.paths.journal_path(&id);

    let first = handle
        .submit(Prompt::new("first"))
        .await
        .expect("first submit");
    wait_for_turn_started(&mut events).await;
    handle
        .queue("the follow-up a crash must not lose".to_owned())
        .await
        .expect("queued admission acknowledged");
    let before = std::fs::read(&path).expect("journal bytes before consumption");

    gate.notify_one();
    let mut received = Vec::new();
    collect_turn(first, &mut events, &mut received)
        .await
        .expect("first turn completes");
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let record = events.recv().await.expect("event stream stays open");
            if matches!(
                &record.kind,
                EventKind::Agent { event, .. }
                    if matches!(event.as_ref(), AgentEvent::TurnFinished { .. })
            ) {
                return;
            }
        }
    })
    .await
    .expect("queued turn finishes");
    handle.shutdown().await.expect("shutdown");

    let after = std::fs::read(&path).expect("journal bytes");
    assert!(after.len() > before.len(), "consuming wrote records");
    let id = SessionId::parse(&id).expect("session id");
    for end in before.len()..=after.len() {
        std::fs::write(&path, &after[..end]).expect("prefix written");
        let (reopened, restored) = SessionJournal::open(
            &fixture.paths,
            &id,
            &fixture.project,
            Arc::clone(&fixture.ledger),
        )
        .await
        .expect("prefix reopens");
        drop(reopened);
        let sent = restored
            .conversation
            .messages()
            .iter()
            .filter(|message| {
                message.role == dx_core::Role::User
                    && message.text() == "the follow-up a crash must not lose"
            })
            .count();
        let tail = restored
            .queued
            .iter()
            .filter(|entry| entry.text == "the follow-up a crash must not lose")
            .count();
        assert!(
            sent <= 1,
            "a crash at byte {end} sends the prompt {sent} times"
        );
        assert_eq!(
            sent + tail,
            1,
            "a crash at byte {end} of {} leaves the prompt in both places or in neither",
            after.len()
        );
    }
    std::fs::write(&path, &after).expect("full journal restored");
}

#[tokio::test]
async fn session_list_marks_current_project_sessions_resumable() {
    let server = TestServer::start(vec![text_reply("unused")]).await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: false }))
        .await
        .expect("open succeeds");
    let current = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;
    let ticket = handle.submit(Prompt::new("hello")).await.expect("submit");
    let mut received = Vec::new();
    collect_turn(ticket, &mut events, &mut received)
        .await
        .expect("turn completes");

    let other = SessionJournal::create(
        &fixture.paths,
        &fixture.other_project,
        Some(MODEL.to_owned()),
        Mode::Coding,
        Default::default(),
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("other project journal");
    let other_id = other.id().to_string();
    other
        .append(user_record("other prompt"))
        .await
        .expect("other prompt");
    other.sync().await.expect("other synced");
    drop(other);

    let listed = handle.list_sessions().await.expect("sessions listed");
    let current_row = listed
        .iter()
        .find(|row| row.id == current)
        .expect("current session listed");
    assert_eq!(current_row.project, "project");
    assert!(current_row.resumable);

    let other_row = listed
        .iter()
        .find(|row| row.id == other_id)
        .expect("other session listed");
    assert_eq!(other_row.project, "other-project");
    assert!(!other_row.resumable);
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn a_working_child_does_not_block_a_mode_cutover() {
    let mut run = member_session(8, false, IdleWake::CallerDriven, Vec::new()).await;
    let handle = run.handle.as_ref().expect("controller");

    handle
        .set_mode(Mode::Plan)
        .await
        .expect("no MCP generation is replaced, so the working child does not block");
    let state = handle.observe_state().await.expect("state observed");
    assert_eq!(state.session_mode, Mode::Plan);
    assert_eq!(state.policy_mode, Mode::Plan);
    assert!(
        run.watch_agents
            .borrow()
            .value
            .agents
            .iter()
            .any(|agent| agent.status == dx_core::subagent::ChildStatus::Working),
        "the member remains working in the mode it was spawned in"
    );
    let mut context = handle.watch_context();
    tokio::time::timeout(
        Duration::from_secs(5),
        context.wait_for(|snapshot| snapshot.value.mode == Mode::Plan),
    )
    .await
    .expect("context watcher stays open")
    .expect("mode watcher refresh");

    run.gate.notify_one();
    wait_for_child_finished(run.events.as_mut().unwrap()).await;
    let handle = run.handle.take().expect("controller");
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn an_active_swarm_refuses_a_mode_switch_both_ways_and_finishing_lifts_the_lock() {
    use crate::swarm::SwarmCommand;

    for (current, target) in [(Mode::Coding, Mode::Plan), (Mode::Plan, Mode::Coding)] {
        let server = TestServer::start(vec![text_reply("unused")]).await;
        let fixture = Fixture::new();
        let id = fixture.active_swarm_session(current).await;
        let settings = fixture.settings(server.base_url(), current);
        let (handle, _events) = open(fixture.options_with_wake(
            &settings,
            OpenTarget::Resume(id),
            IdleWake::CallerDriven,
        ))
        .await
        .expect("active swarm session opens");
        let _ = handle.watch_context();
        wait_for_discovery_settled(&handle).await;

        let error = handle
            .set_mode(target)
            .await
            .expect_err("active swarm locks the mode");
        assert!(
            error
                .to_string()
                .contains("mode is locked while swarm is active")
                && error.to_string().contains("/swarm finish")
                && !error.to_string().contains("audit"),
            "{error}"
        );
        let state = handle.observe_state().await.expect("state observed");
        assert_eq!(state.session_mode, current);
        assert_eq!(state.policy_mode, current);

        handle
            .swarm(SwarmCommand::Finish)
            .await
            .expect("finish swarm accepted");
        handle
            .set_mode(target)
            .await
            .expect("finished swarm no longer locks the mode");
        let state = handle.observe_state().await.expect("state observed");
        assert_eq!(state.session_mode, target);
        assert_eq!(state.policy_mode, target);

        handle.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn idle_and_queued_mode_switches_refuse_a_live_coding_process() {
    for queued in [false, true] {
        let gate = Arc::new(Notify::new());
        let server = TestServer::start(vec![
            tool_reply(
                "call-bash",
                "bash",
                &json!({ "command": "sleep 300", "background": true }),
            ),
            text_reply("started"),
            text_reply("active reply").with_gate(Arc::clone(&gate)),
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
        wait_for_discovery_settled(&handle).await;

        let started = handle
            .submit(Prompt::new("start managed process"))
            .await
            .expect("process prompt admitted");
        let mut received = Vec::new();
        collect_turn(started, &mut events, &mut received)
            .await
            .expect("process turn completes");

        if queued {
            let active = handle
                .submit(Prompt::new("hold the turn"))
                .await
                .expect("active prompt admitted");
            wait_for_turn_started(&mut events).await;
            handle
                .set_mode(Mode::Plan)
                .await
                .expect("mode request queued during the active turn");
            gate.notify_one();
            collect_turn(active, &mut events, &mut received)
                .await
                .expect("active turn completes");
            let warning = until_warning(&mut events, "stop the managed coding process").await;
            assert!(warning.contains("retry"), "{warning}");
        } else {
            let error = handle
                .set_mode(Mode::Plan)
                .await
                .expect_err("live coding process blocks plan mode");
            assert!(
                error
                    .to_string()
                    .contains("stop the managed coding process"),
                "{error}"
            );
            assert!(error.to_string().contains("retry"), "{error}");
        }

        let state = handle.observe_state().await.expect("state observed");
        assert_eq!(state.session_mode, Mode::Coding, "queued={queued}");
        assert_eq!(state.policy_mode, Mode::Coding, "queued={queued}");
        handle.shutdown().await.expect("shutdown");
    }
}

#[tokio::test]
async fn dequeue_settles_retracted_tickets_before_the_active_turn_ends() {
    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![text_reply("done").with_gate(Arc::clone(&gate))]).await;
    let fixture = Fixture::new();
    let id = create_journal(&fixture, vec![user_record("first")]).await;
    let (handle, mut events) = open_resumed(&fixture, &id, server.base_url()).await;
    let active = handle.submit(Prompt::new("running")).await.unwrap();
    wait_for_turn_started(&mut events).await;
    let queued = handle.submit(Prompt::new("retract me")).await.unwrap();
    handle.dequeue().await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(3), queued.finish())
        .await
        .expect("retraction settles the queued ticket");
    assert!(matches!(
        result,
        Err(SessionError::Agent(dx_core::AgentError::Cancelled))
    ));
    gate.notify_one();
    collect_turn(active, &mut events, &mut Vec::new())
        .await
        .unwrap();
    handle.shutdown().await.unwrap();
    assert_eq!(server.requests().len(), 1);
    assert!(
        load_read_only(&fixture.paths, &id)
            .unwrap()
            .queued
            .is_empty()
    );
}

#[tokio::test]
async fn handoff_acknowledges_admission_before_the_brief_and_cancel_keeps_the_session() {
    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![text_reply("brief").with_gate(Arc::clone(&gate))]).await;
    let fixture = Fixture::new();
    let id = create_journal(&fixture, vec![user_record("first")]).await;
    let (handle, mut events) = open_resumed(&fixture, &id, server.base_url()).await;
    let _ = until_history(&mut events).await;
    tokio::time::timeout(Duration::from_secs(3), handle.handoff())
        .await
        .expect("acceptance does not await the turn")
        .unwrap();
    wait_for_turn_started(&mut events).await;
    handle.cancel().await.unwrap();
    until_warning(&mut events, "the handoff produced no brief").await;
    gate.notify_one();
    handle.shutdown().await.unwrap();
    assert_eq!(
        std::fs::read_dir(&fixture.paths.sessions).unwrap().count(),
        1
    );
}

#[tokio::test]
async fn skill_discovery_never_starts_a_turn_in_an_adopted_session() {
    for resume in [true, false] {
        let gate = Arc::new(Notify::new());
        let server = FakeServer::start(vec![
            Reply::json(json!({"data":[{"model_group":"vendor/model-a"}]}).to_string())
                .with_gate(Arc::clone(&gate)),
            text_reply("only requested"),
            text_reply("extra"),
        ])
        .await;
        let fixture = Fixture::new();
        let root = fixture.temp.path().join("skills");
        std::fs::create_dir_all(root.join("review")).unwrap();
        std::fs::write(
            root.join("review/SKILL.md"),
            "---\ndescription: review\n---\nreview $ARGUMENTS\n",
        )
        .unwrap();
        let mut settings = fixture.settings(server.base_url(), Mode::Coding);
        settings.skill_roots = vec![crate::config::SkillRoot {
            path: root,
            source: crate::config::SkillSource::Extra,
        }];
        let target = create_journal(&fixture, vec![user_record("other conversation")]).await;
        let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
            .await
            .unwrap();
        initial_session_id(&mut events).await;
        server.wait_for_requests(1).await;
        handle
            .activate_skill(
                1,
                None,
                dx_core::event::SkillInvocation::new(
                    "review".to_owned(),
                    Some("source only".to_owned()),
                ),
                crate::runtime::SkillDelivery::Enter,
            )
            .await
            .unwrap();
        if resume {
            handle.resume(target).await.unwrap();
        } else {
            handle.new_session(None, None).await.unwrap();
        }
        gate.notify_one();
        wait_for_discovery_settled(&handle).await;
        let ticket = handle
            .submit(Prompt::new("explicit request"))
            .await
            .unwrap();
        collect_turn(ticket, &mut events, &mut Vec::new())
            .await
            .unwrap();
        assert_eq!(
            server.requests().len(),
            2,
            "only discovery and explicit turn, resume={resume}"
        );
        assert!(
            server.requests()[1]
                .body
                .to_string()
                .contains("explicit request")
        );
        handle.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn limits_resume_invalidates_delayed_supported_route() {
    use crate::runtime::subscriptions::LimitsView;
    let gate = Arc::new(Notify::new());
    let go = FakeServer::start(vec![
        Reply::json(r#"{"usage":{"rolling":{"status":"ok","percent":30}}}"#)
            .with_gate(Arc::clone(&gate)),
    ])
    .await;
    let server = TestServer::start(Vec::new()).await;
    let fixture = Fixture::new();
    let target = create_journal(&fixture, vec![user_record("new route")]).await;
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let mut options = fixture.options(&settings, OpenTarget::New { lazy: true });
    options.explicit_model = false;
    let (handle, mut events) = open(options).await.unwrap();
    initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;
    handle
        .request(|reply| ActorCommand::UseLoopbackGo {
            url: go.base_url(),
            reply,
        })
        .await
        .unwrap();
    let mut limits = handle.watch_limits();
    handle.open_usage_limits(41).await.unwrap();
    go.wait_for_requests(1).await;
    assert!(matches!(
        limits.borrow_and_update().value.view,
        LimitsView::Loading
    ));
    handle.resume(target).await.unwrap();
    assert_eq!(
        handle.observe_state().await.unwrap().route.as_deref(),
        Some("litellm")
    );
    gate.notify_one();
    go.wait_for_served(1).await;
    assert_eq!(limits.borrow().epoch, 2);
    assert_eq!(limits.borrow().value.route.as_deref(), Some("litellm"));
    assert!(
        matches!(&limits.borrow().value.view, LimitsView::Unavailable {reason} if reason.contains("model changed")),
        "{:?}",
        limits.borrow()
    );
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn process_stop_reserves_cleanup_warning_in_both_states() {
    for active in [true, false] {
        let gate = Arc::new(Notify::new());
        let server = TestServer::start(vec![
            tool_reply(
                "start",
                "bash",
                &json!({"command":"sleep 300","background":true}),
            ),
            text_reply("done").with_gate(Arc::clone(&gate)),
        ])
        .await;
        let fixture = Fixture::new();
        let mut settings = fixture.settings(server.base_url(), Mode::Coding);
        settings.max_steps = Some(1);
        let (handle, mut events) = crate::runtime::actor::open_with_capacity(
            fixture.options(&settings, OpenTarget::New { lazy: true }),
            1,
        )
        .await
        .unwrap();
        initial_session_id(&mut events).await;
        wait_for_discovery_settled(&handle).await;
        let ticket = handle.submit(Prompt::new("start process")).await.unwrap();
        collect_turn(ticket, &mut events, &mut Vec::new())
            .await
            .unwrap();
        if active {
            let _ticket = handle.submit(Prompt::new("hold")).await.unwrap();
            wait_for_turn_started(&mut events).await;
        }
        // Fill the capacity-one stream before setting the exact outbox pressure.
        handle
            .request(|reply| ActorCommand::PressureProcessStop { reply })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !events.is_full() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("stream saturated");
        handle
            .request(|reply| ActorCommand::PressureProcessStop { reply })
            .await
            .unwrap();
        let result = handle.stop_process("process-1".to_owned()).await;
        assert!(
            matches!(result, Err(SessionError::Busy(_))),
            "active={active}: {result:?}"
        );
        assert_eq!(
            handle.processes_snapshot().await.unwrap().processes[0].state,
            dx_core::event::ProcessState::Running
        );
        // Drain enough ordered records to retry. The refused stop must not have
        // consumed the cleanup error or marked the process as already reported.
        for _ in 0..4 {
            until_warning(&mut events, "pressure").await;
        }
        handle.stop_process("process-1".to_owned()).await.unwrap();
        until_warning(&mut events, "injected process cleanup failure").await;
        let SessionTransition::Processes { processes } = next_transition(&mut events).await else {
            panic!("missing process snapshot after cleanup warning");
        };
        assert_ne!(processes[0].state, dx_core::event::ProcessState::Running);
        gate.notify_one();
        handle.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn fork_refuses_working_children_and_pending_steering_without_a_journal() {
    for steering in [false, true] {
        let mut run = member_session(64, false, IdleWake::CallerDriven, Vec::new()).await;
        let handle = run.handle.take().unwrap();
        let reason = if steering {
            run.gate.notify_one();
            wait_for_pending_report(&handle).await;
            handle
                .request(|reply| ActorCommand::SeedSteering { reply })
                .await
                .unwrap();
            "pending steering"
        } else {
            "working child"
        };
        let before = std::fs::read_dir(&run.fixture.paths.sessions)
            .unwrap()
            .count();
        let error = handle.fork().await.unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
        assert_eq!(
            std::fs::read_dir(&run.fixture.paths.sessions)
                .unwrap()
                .count(),
            before
        );
        handle.queue("source usable".into()).await.unwrap();
        run.gate.notify_one();
        handle.shutdown().await.unwrap();
        assert!(
            load_read_only(&run.fixture.paths, &run.session_id)
                .unwrap()
                .queued
                .iter()
                .any(|q| q.text == "source usable")
        );
    }
}

#[tokio::test]
async fn gated_member_history_read_does_not_block_streaming_turn_and_stale_reply_is_rejected() {
    let model_gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        text_reply("streamed reply").with_gate(Arc::clone(&model_gate)),
    ])
    .await;
    let fixture = Fixture::new();
    let settings = fixture.settings(server.base_url(), Mode::Coding);
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
        .await
        .expect("open succeeds");
    let session_id = initial_session_id(&mut events).await;
    wait_for_discovery_settled(&handle).await;
    let epoch = handle.startup_info().epoch;
    let handle = Arc::new(handle);

    let ticket = handle
        .submit(Prompt::new("active turn"))
        .await
        .expect("turn admitted");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(1))
        .await
        .expect("turn reaches the model");

    let (entered, release) =
        crate::runtime::actor::member_history_gate::arm(Some(session_id), "ghost", 9);
    let history_handle = Arc::clone(&handle);
    let pending_history = tokio::spawn(async move {
        history_handle
            .member_history("ghost".to_owned(), epoch, 9)
            .await
    });
    tokio::task::spawn_blocking(move || entered.recv_timeout(Duration::from_secs(10)))
        .await
        .expect("gate waiter")
        .expect("member history read reached its gate");

    // The actor must keep polling the streaming turn and publishing its
    // events while the blocking member read stays parked.
    model_gate.notify_one();
    let mut received = Vec::new();
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        collect_turn(ticket, &mut events, &mut received),
    )
    .await
    .expect("the streaming turn settles while the member read is parked")
    .expect("turn completes");
    assert_eq!(outcome.finish, TurnFinish::Stop);
    assert!(
        received.iter().any(|record| matches!(
            &record.kind,
            EventKind::Agent { event, .. }
                if matches!(event.as_ref(), AgentEvent::TextCompleted { .. })
        )),
        "streamed text was not published while the member read was parked"
    );

    // Switch sessions before the old read completes: its reply must be
    // rejected rather than overwriting the new session's state.
    handle.new_session(None, None).await.expect("new session");
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let record = events.recv().await.expect("event stream stays open");
            if record.epoch > epoch
                && matches!(
                    &record.kind,
                    EventKind::Transition(SessionTransition::SessionChanged { .. })
                )
            {
                return;
            }
        }
    })
    .await
    .expect("new session epoch published");

    release.send(()).expect("release parked read");
    let stale = tokio::time::timeout(Duration::from_secs(5), pending_history)
        .await
        .expect("stale member history reply arrives")
        .expect("join member history request");
    assert!(
        matches!(stale, Err(SessionError::Locked(_))),
        "a stale member history reply leaked: {stale:?}"
    );
    handle.shutdown().await.expect("shutdown");
}

async fn open_member_compaction_session(
    fixture: &Fixture,
    base_url: String,
    messages: usize,
) -> (SessionHandle, SessionEvents, SessionId) {
    open_member_compaction_session_with(fixture, base_url, messages, &[], false, false).await
}

async fn open_member_compaction_session_with(
    fixture: &Fixture,
    base_url: String,
    messages: usize,
    extra_members: &[&str],
    auto_compact: bool,
    wake_on_finish: bool,
) -> (SessionHandle, SessionEvents, SessionId) {
    use dx_core::AgentJournal as _;

    let journal = SessionJournal::create(
        &fixture.paths,
        &fixture.project,
        Some(MODEL.to_owned()),
        Mode::Coding,
        Default::default(),
        Arc::clone(&fixture.ledger),
    )
    .await
    .expect("session journal");
    let id = journal.id().clone();
    for agent in std::iter::once("a1").chain(extra_members.iter().copied()) {
        let mut request = restored_member_request(agent);
        request.session_id = id.as_str().to_owned();
        journal
            .append(JournalRecord::MemberAdded {
                request: Box::new(request),
            })
            .await
            .expect("member restored");
        journal
            .append(JournalRecord::MemberState {
                agent: agent.to_owned(),
                status: dx_core::subagent::ChildStatus::Sleeping,
            })
            .await
            .expect("member sleeping");
    }
    journal.sync().await.expect("session journal synced");
    drop(journal);

    let session_dir = fixture.paths.session_dir(id.as_str());
    let child = crate::child_journal::ChildJournal::new(&session_dir, id.as_str(), "a1", None);
    child.materialize().expect("child journal");
    for index in 0..messages {
        child
            .record_message(&Message::user_text(format!(
                "member turn {index}\n{}",
                "x".repeat(5_000)
            )))
            .await
            .expect("member message");
        child
            .record_message(&Message::assistant(vec![Content::text("y".repeat(5_000))]))
            .await
            .expect("member reply");
    }

    let mut settings = fixture.settings(base_url, Mode::Coding);
    settings.context_limit = Some(128_000);
    settings.agents.wake_on_finish = wake_on_finish;
    if auto_compact {
        settings.compaction.threshold_percent = Some(1);
    }
    let (handle, mut events) = open(fixture.options(&settings, OpenTarget::Resume(id.clone())))
        .await
        .expect("resumed runtime opens");
    wait_for_discovery_settled(&handle).await;
    let _ = until_history(&mut events).await;
    (handle, events, id)
}

async fn until_member_compaction_finished(
    events: &mut SessionEvents,
    agent: &str,
) -> Vec<AgentEvent> {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut observed = Vec::new();
        loop {
            let record = events.recv().await.expect("event stream stays open");
            if let EventKind::Agent { event, .. } = record.kind {
                let event = *event;
                if let AgentEvent::AgentEvent {
                    agent: wrapped,
                    event: inner,
                } = event
                    && wrapped == agent
                {
                    let inner = *inner;
                    let finished = matches!(inner, AgentEvent::CompactionFinished { .. });
                    observed.push(inner);
                    if finished {
                        return observed;
                    }
                }
            }
        }
    })
    .await
    .expect("member compaction finished")
}

async fn until_member_finished(events: &mut SessionEvents, agent: &str) -> Vec<AgentEvent> {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut observed = Vec::new();
        loop {
            let record = events.recv().await.expect("event stream stays open");
            if let EventKind::Agent { event, .. } = record.kind {
                let event = *event;
                let finished = matches!(
                    &event,
                    AgentEvent::AgentFinished { agent: finished, .. } if finished == agent
                );
                observed.push(event);
                if finished {
                    return observed;
                }
            }
        }
    })
    .await
    .expect("member turn finished")
}

#[tokio::test]
async fn manual_compaction_targets_a_member_and_persists_without_starting_a_turn() {
    let server = TestServer::start(vec![
        text_reply("member summary"),
        text_reply("after member compact"),
    ])
    .await;
    let fixture = Fixture::new();
    let (handle, mut events, id) =
        open_member_compaction_session(&fixture, server.base_url(), 10).await;

    handle
        .compact_member("a1".to_owned())
        .await
        .expect("member compaction succeeds");

    let observed = until_member_compaction_finished(&mut events, "a1").await;
    let started = observed
        .iter()
        .find_map(|event| match event {
            AgentEvent::CompactionStarted {
                estimated_tokens,
                context_limit,
            } => Some((*estimated_tokens, *context_limit)),
            _ => None,
        })
        .expect("member compaction started");
    let finished = observed
        .iter()
        .find_map(|event| match event {
            AgentEvent::CompactionFinished {
                covered_messages,
                summary_chars,
                ..
            } => Some((*covered_messages, *summary_chars)),
            _ => None,
        })
        .expect("member compaction finished");
    assert!(started.0 > 0, "{started:?}");
    assert_eq!(started.1, 128_000);
    assert!(finished.0 > 0, "{finished:?}");
    assert_eq!(finished.1, "member summary".chars().count());
    assert!(!observed.iter().any(|event| matches!(
        event,
        AgentEvent::TurnStarted { .. } | AgentEvent::TurnFinished { .. }
    )));
    assert_eq!(server.requests().len(), 1, "only the summary request ran");
    assert!(
        server.requests()[0].body["tools"]
            .as_array()
            .is_none_or(|tools| tools.is_empty())
    );

    let session_dir = fixture.paths.session_dir(id.as_str());
    let raw = std::fs::read_to_string(crate::child_journal::ChildJournal::path_for(
        &session_dir,
        "a1",
    ))
    .expect("child journal reads");
    assert!(raw.contains("\"kind\":\"compaction\""), "{raw}");
    let resume = crate::child_journal::ChildJournal::load_resume(&session_dir, "a1")
        .expect("child journal resumes");
    assert_eq!(
        resume.projection.expect("member projection").summary,
        "member summary"
    );
    assert_eq!(resume.conversation.messages().len(), 20);

    handle
        .message_member("a1".to_owned(), "after member compact".to_owned())
        .await
        .expect("member wakes after compaction");
    let _ = until_member_finished(&mut events, "a1").await;
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(body_text(&requests[1].body).contains("after member compact"));
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn member_compaction_cancels_its_active_turn_before_requesting_the_summary() {
    let active_gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        text_reply("active member reply").with_gate(Arc::clone(&active_gate)),
        text_reply("member summary after cancel"),
    ])
    .await;
    let fixture = Fixture::new();
    let (handle, mut events, id) =
        open_member_compaction_session(&fixture, server.base_url(), 10).await;

    handle
        .message_member("a1".to_owned(), "active member prompt".to_owned())
        .await
        .expect("member starts");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(1))
        .await
        .expect("active member request reaches the model");

    handle
        .compact_member_focused("a1", "keep member results")
        .await
        .expect("active member compaction completes");
    assert!(
        server.requests()[1]
            .body
            .to_string()
            .contains("keep member results")
    );
    active_gate.notify_one();

    let observed = until_member_compaction_finished(&mut events, "a1").await;
    let cancelled_at = observed
        .iter()
        .position(|event| {
            matches!(
                event,
                AgentEvent::TurnFinished {
                    reason: dx_core::TurnFinishReason::Cancelled,
                    ..
                }
            )
        })
        .expect("member turn cancelled");
    let compact_at = observed
        .iter()
        .position(|event| matches!(event, AgentEvent::CompactionStarted { .. }))
        .expect("member compaction started");
    assert!(
        cancelled_at < compact_at,
        "member compaction started before the cancelled turn finished: {observed:?}"
    );
    assert_eq!(
        server.requests().len(),
        2,
        "active request then summary request"
    );
    handle.shutdown().await.expect("shutdown");

    let session_dir = fixture.paths.session_dir(id.as_str());
    let resume = crate::child_journal::ChildJournal::load_resume(&session_dir, "a1")
        .expect("child journal resumes");
    assert_eq!(
        resume.projection.expect("member projection").summary,
        "member summary after cancel"
    );
}

#[tokio::test]
async fn member_compaction_defers_messages_until_finished() {
    let summary_gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        text_reply("member summary during defer").with_gate(Arc::clone(&summary_gate)),
        text_reply("wake reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let (handle, mut events, _id) =
        open_member_compaction_session(&fixture, server.base_url(), 10).await;

    let compact = handle.compact_member("a1".to_owned());
    tokio::pin!(compact);
    tokio::select! {
        result = &mut compact => panic!("compaction finished before the gate: {result:?}"),
        () = server.wait_for_requests(1) => {}
    }

    let mut wake =
        Box::pin(handle.message_member("a1".to_owned(), "wake during compact".to_owned()));
    assert!(
        futures_util::poll!(wake.as_mut()).is_pending(),
        "member message admitted before compaction finished"
    );
    handle
        .processes_snapshot()
        .await
        .expect("snapshot is processed during member compaction");
    assert!(
        futures_util::poll!(wake.as_mut()).is_pending(),
        "member message admitted before compaction finished"
    );

    summary_gate.notify_one();
    compact.await.expect("member compaction completes");
    let _ = until_member_compaction_finished(&mut events, "a1").await;
    wake.await.expect("deferred member message releases");
    let observed = until_member_finished(&mut events, "a1").await;
    assert!(
        observed.iter().any(|event| matches!(
            event,
            AgentEvent::AgentEvent { agent, event }
                if agent == "a1" && matches!(**event, AgentEvent::TurnStarted { .. })
        )),
        "the released wake started a member turn: {observed:?}"
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(body_text(&requests[1].body).contains("wake during compact"));
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn cancelled_member_compaction_releases_its_deferred_messages() {
    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        text_reply("never used").with_gate(Arc::clone(&gate)),
        text_reply("wake reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let (handle, mut events, id) =
        open_member_compaction_session(&fixture, server.base_url(), 10).await;

    let compact = handle.compact_member("a1".to_owned());
    tokio::pin!(compact);
    tokio::select! {
        result = &mut compact => panic!("compaction finished before the gate: {result:?}"),
        () = server.wait_for_requests(1) => {}
    }

    let mut wake =
        Box::pin(handle.message_member("a1".to_owned(), "after cancelled compact".to_owned()));
    assert!(futures_util::poll!(wake.as_mut()).is_pending());

    handle
        .cancel_all()
        .await
        .expect("cancel the member compaction");
    gate.notify_one();
    let error = compact
        .await
        .expect_err("a cancelled member compaction reports its failure");
    assert!(
        error.to_string().contains("compaction was cancelled"),
        "{error}"
    );
    wake.await
        .expect("deferred member message releases after cancellation");
    let _ = until_member_finished(&mut events, "a1").await;

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(body_text(&requests[1].body).contains("after cancelled compact"));
    let session_dir = fixture.paths.session_dir(id.as_str());
    let resume = crate::child_journal::ChildJournal::load_resume(&session_dir, "a1")
        .expect("child journal resumes");
    assert!(
        resume.projection.is_none(),
        "a cancelled compaction keeps no summary"
    );
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn failed_member_compaction_releases_its_deferred_messages() {
    let gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        Reply::status(400, r#"{"error":{"message":"member summary rejected"}}"#)
            .with_gate(Arc::clone(&gate)),
        text_reply("wake reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let (handle, mut events, id) =
        open_member_compaction_session(&fixture, server.base_url(), 10).await;

    let compact = handle.compact_member("a1".to_owned());
    tokio::pin!(compact);
    tokio::select! {
        result = &mut compact => panic!("compaction finished before the gate: {result:?}"),
        () = server.wait_for_requests(1) => {}
    }

    let mut wake =
        Box::pin(handle.message_member("a1".to_owned(), "after failed compact".to_owned()));
    assert!(futures_util::poll!(wake.as_mut()).is_pending());

    gate.notify_one();
    let error = compact
        .await
        .expect_err("a failed member compaction reports its error");
    assert!(
        error.to_string().contains("context compaction failed"),
        "{error}"
    );
    wake.await
        .expect("deferred member message releases after failure");
    let _ = until_member_finished(&mut events, "a1").await;

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(body_text(&requests[1].body).contains("after failed compact"));
    let session_dir = fixture.paths.session_dir(id.as_str());
    let resume = crate::child_journal::ChildJournal::load_resume(&session_dir, "a1")
        .expect("child journal resumes");
    assert!(
        resume.projection.is_none(),
        "a failed compaction keeps no summary"
    );
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn member_automatic_compaction_holds_and_releases_wakes_in_order() {
    let summary_gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        text_reply("automatic member summary").with_gate(Arc::clone(&summary_gate)),
        text_reply("a1 reply"),
        text_reply("a2 reply"),
        text_reply("a3 reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let (handle, mut events, id) = open_member_compaction_session_with(
        &fixture,
        server.base_url(),
        10,
        &["a2", "a3"],
        true,
        false,
    )
    .await;

    handle
        .message_member("a1".to_owned(), "auto compact this turn".to_owned())
        .await
        .expect("a1 starts");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(1))
        .await
        .expect("automatic compaction requests a summary");

    let mut wake_a2 = Box::pin(handle.message_member("a2".to_owned(), "first wake".to_owned()));
    let mut wake_a3 = Box::pin(handle.message_member("a3".to_owned(), "second wake".to_owned()));
    assert!(
        futures_util::poll!(wake_a2.as_mut()).is_pending(),
        "a2 wake completed during automatic compaction"
    );
    assert!(
        futures_util::poll!(wake_a3.as_mut()).is_pending(),
        "a3 wake completed during automatic compaction"
    );
    handle
        .processes_snapshot()
        .await
        .expect("snapshot is processed during automatic compaction");
    assert!(futures_util::poll!(wake_a2.as_mut()).is_pending());
    assert!(futures_util::poll!(wake_a3.as_mut()).is_pending());
    assert_eq!(server.requests().len(), 1);

    summary_gate.notify_one();
    wake_a2.await.expect("a2 wake releases after compaction");
    wake_a3.await.expect("a3 wake releases after compaction");

    let mut observed = Vec::new();
    let mut finished = std::collections::BTreeSet::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let record = events.recv().await.expect("event stream stays open");
            if let EventKind::Agent { event, .. } = &record.kind
                && let AgentEvent::AgentFinished { agent, .. } = event.as_ref()
                && matches!(agent.as_str(), "a1" | "a2" | "a3")
            {
                finished.insert(agent.clone());
            }
            observed.push(record.kind);
            if finished.len() == 3 {
                return;
            }
        }
    })
    .await
    .expect("all member turns finish");

    let compact_finished = observed
        .iter()
        .position(|kind| {
            matches!(
                kind,
                EventKind::Agent { event, .. }
                    if matches!(
                        event.as_ref(),
                        AgentEvent::AgentEvent { agent, event }
                            if agent == "a1"
                                && matches!(event.as_ref(), AgentEvent::CompactionFinished { .. })
                    )
            )
        })
        .expect("automatic member compaction finished");
    let transitions = observed
        .iter()
        .enumerate()
        .filter_map(|(index, kind)| match kind {
            EventKind::Transition(SessionTransition::MemberMessage { target, .. })
                if target == "a2" || target == "a3" =>
            {
                Some((index, target.as_str()))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        transitions
            .iter()
            .map(|(_, target)| *target)
            .collect::<Vec<_>>(),
        ["a2", "a3"],
        "released messages kept their order"
    );
    for (index, target) in &transitions {
        assert!(
            compact_finished < *index,
            "{target} message was delivered before compaction finished"
        );
    }
    for agent in ["a2", "a3"] {
        let first = observed
            .iter()
            .position(|kind| {
                matches!(
                    kind,
                    EventKind::Agent { event, .. }
                        if matches!(
                            event.as_ref(),
                            AgentEvent::AgentEvent { agent: wrapped, .. } if wrapped == agent
                        )
                )
            })
            .unwrap_or_else(|| panic!("{agent} started"));
        assert!(
            compact_finished < first,
            "{agent} started before automatic compaction finished"
        );
    }

    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    let bodies = requests
        .iter()
        .map(|request| body_text(&request.body))
        .collect::<Vec<_>>();
    assert!(bodies[0].contains("Conversation history"), "{}", bodies[0]);
    assert!(
        bodies
            .iter()
            .any(|body| body.contains("auto compact this turn"))
    );
    assert!(bodies.iter().any(|body| body.contains("first wake")));
    assert!(bodies.iter().any(|body| body.contains("second wake")));
    let session_dir = fixture.paths.session_dir(id.as_str());
    let resume = crate::child_journal::ChildJournal::load_resume(&session_dir, "a1")
        .expect("child journal resumes");
    assert_eq!(
        resume.projection.expect("automatic projection").summary,
        "automatic member summary"
    );
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn member_compaction_holds_root_notices_and_auto_wake_until_finished() {
    let active_gate = Arc::new(Notify::new());
    let summary_gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        text_reply("active member reply").with_gate(Arc::clone(&active_gate)),
        text_reply("member summary").with_gate(Arc::clone(&summary_gate)),
        text_reply("root auto reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let (handle, mut events, _id) =
        open_member_compaction_session_with(&fixture, server.base_url(), 10, &[], false, true)
            .await;

    handle
        .message_member("a1".to_owned(), "active member prompt".to_owned())
        .await
        .expect("member starts");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(1))
        .await
        .expect("active member request reaches the model");

    let compact = handle.compact_member("a1");
    tokio::pin!(compact);
    tokio::select! {
        result = &mut compact => panic!("compaction finished before the summary gate: {result:?}"),
        () = server.wait_for_requests(2) => {}
    }
    tokio::time::timeout(Duration::from_secs(5), handle.wake_observed())
        .await
        .expect("the paused member report woke the actor");
    handle
        .processes_snapshot()
        .await
        .expect("snapshot is processed during member compaction");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        server.requests().len(),
        2,
        "root auto-woke while the member was still compacting"
    );

    summary_gate.notify_one();
    compact.await.expect("member compaction completes");
    active_gate.notify_one();

    let mut observed = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let record = events.recv().await.expect("event stream stays open");
            let finished = matches!(
                &record.kind,
                EventKind::Agent { event, .. }
                    if matches!(event.as_ref(), AgentEvent::TurnFinished { turn: 1, .. })
            );
            observed.push(record.kind);
            if finished {
                return;
            }
        }
    })
    .await
    .expect("root automatic turn finishes after member compaction");

    let compact_finished = observed
        .iter()
        .position(|kind| {
            matches!(
                kind,
                EventKind::Agent { event, .. }
                    if matches!(
                        event.as_ref(),
                        AgentEvent::AgentEvent { agent, event }
                            if agent == "a1"
                                && matches!(event.as_ref(), AgentEvent::CompactionFinished { .. })
                    )
            )
        })
        .expect("member compaction finished");
    let notice_delivered = observed
        .iter()
        .position(|kind| {
            matches!(
                kind,
                EventKind::Agent { event, .. }
                    if matches!(event.as_ref(), AgentEvent::AgentNoticeDelivered { agent } if agent == "a1")
            )
        })
        .expect("paused notice delivered");
    assert!(
        compact_finished < notice_delivered,
        "root notice was delivered before member compaction finished: {observed:?}"
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    let root_request = body_text(&requests[2].body);
    assert!(
        root_request.contains("agent_notice") && root_request.contains("paused after 1 step"),
        "{root_request}"
    );
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn failed_member_compaction_releases_root_auto_wake_after_it_ends() {
    let active_gate = Arc::new(Notify::new());
    let summary_gate = Arc::new(Notify::new());
    let server = TestServer::start(vec![
        text_reply("active member reply").with_gate(Arc::clone(&active_gate)),
        Reply::status(400, r#"{"error":{"message":"member summary rejected"}}"#)
            .with_gate(Arc::clone(&summary_gate)),
        text_reply("root auto reply"),
    ])
    .await;
    let fixture = Fixture::new();
    let (handle, mut events, _id) =
        open_member_compaction_session_with(&fixture, server.base_url(), 10, &[], false, true)
            .await;

    handle
        .message_member("a1".to_owned(), "active member prompt".to_owned())
        .await
        .expect("member starts");
    tokio::time::timeout(Duration::from_secs(5), server.wait_for_requests(1))
        .await
        .expect("active member request reaches the model");

    let compact = handle.compact_member("a1");
    tokio::pin!(compact);
    tokio::select! {
        result = &mut compact => panic!("compaction finished before the summary gate: {result:?}"),
        () = server.wait_for_requests(2) => {}
    }
    tokio::time::timeout(Duration::from_secs(5), handle.wake_observed())
        .await
        .expect("the paused member report woke the actor");
    handle
        .processes_snapshot()
        .await
        .expect("snapshot is processed during member compaction");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        server.requests().len(),
        2,
        "root auto-woke while the failed member compaction was still running"
    );

    summary_gate.notify_one();
    let error = compact
        .await
        .expect_err("member compaction failure surfaces");
    assert!(
        error.to_string().contains("context compaction failed"),
        "{error}"
    );
    active_gate.notify_one();

    let mut observed = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let record = events.recv().await.expect("event stream stays open");
            let finished = matches!(
                &record.kind,
                EventKind::Agent { event, .. }
                    if matches!(event.as_ref(), AgentEvent::TurnFinished { turn: 1, .. })
            );
            observed.push(record.kind);
            if finished {
                return;
            }
        }
    })
    .await
    .expect("root automatic turn finishes after failed member compaction");

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    let root_request = body_text(&requests[2].body);
    assert!(
        root_request.contains("agent_notice") && root_request.contains("paused after 1 step"),
        "{root_request}"
    );
    assert!(
        !observed.iter().any(|kind| matches!(
            kind,
            EventKind::Agent { event, .. }
                if matches!(
                    event.as_ref(),
                    AgentEvent::AgentEvent { agent, event }
                        if agent == "a1"
                            && matches!(event.as_ref(), AgentEvent::CompactionFinished { .. })
                )
        )),
        "a failed compaction must not report a finished summary"
    );
    handle.shutdown().await.expect("shutdown");
}
