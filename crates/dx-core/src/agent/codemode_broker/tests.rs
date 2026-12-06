use std::collections::VecDeque;

use async_trait::async_trait;
use serde_json::json;

use super::*;
use crate::codemode::{self, Reply, Request, Runner, Worker, WorkerEvent};
use crate::tool::{Tool, ToolEffect, ToolOutput};

struct NoProvider;

#[async_trait]
impl Provider for NoProvider {
    async fn list_models(&self) -> Result<Vec<crate::provider::ModelInfo>, ProviderError> {
        unreachable!()
    }

    fn stream(&self, _: ProviderRequest) -> crate::provider::ProviderStream {
        unreachable!()
    }
}

struct Script {
    requests: Mutex<Option<VecDeque<WorkerEvent>>>,
    n_replies: usize,
    replies: Arc<Mutex<Vec<Reply>>>,
}

struct ScriptInstance {
    requests: VecDeque<WorkerEvent>,
    n_replies: usize,
    replies: Arc<Mutex<Vec<Reply>>>,
}

#[async_trait]
impl Runner for Script {
    async fn start(&self, _: tokio::time::Instant) -> Result<Box<dyn Worker>, String> {
        Ok(Box::new(ScriptInstance {
            requests: self.requests.lock().unwrap().take().unwrap(),
            n_replies: self.n_replies,
            replies: Arc::clone(&self.replies),
        }))
    }
}

#[async_trait]
impl Worker for ScriptInstance {
    async fn handshake(&mut self, _: String) -> Result<(), String> {
        Ok(())
    }

    async fn receive(&mut self) -> Result<WorkerEvent, String> {
        if let Some(event) = self.requests.pop_front() {
            return Ok(event);
        }
        if self.replies.lock().unwrap().len() == self.n_replies {
            return Ok(WorkerEvent::Finished(Ok("outer only".into())));
        }
        std::future::pending().await
    }

    fn reply(&mut self, _: u32, reply: Reply) -> Result<(), String> {
        self.replies.lock().unwrap().push(reply);
        Ok(())
    }

    async fn close(self: Box<Self>) {}
}

struct FileTool {
    name: &'static str,
    effect: ToolEffect,
    log: Arc<Mutex<Vec<String>>>,
    controls: Arc<Controls>,
}

#[derive(Default)]
struct Controls {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait]
impl Tool for FileTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "inspect the file".into(),
            parameters: json!({"type":"object"}),
        }
    }

    fn effect(&self) -> ToolEffect {
        self.effect
    }

    async fn execute(&self, call: &ToolCall, _: &ToolContext) -> Result<ToolOutput, ToolError> {
        let token = call.arguments["token"].as_str().unwrap_or("unknown");
        self.log.lock().unwrap().push(format!("start {token}"));
        if token == "hold" {
            self.controls.entered.notify_one();
            self.controls.release.notified().await;
        } else {
            tokio::task::yield_now().await;
        }
        self.log.lock().unwrap().push(format!("end {token}"));
        Ok(
            ToolOutput::text("α".repeat(32768)).with_images(vec![crate::ImageInput::new(
                "image/png",
                "/secret/path".into(),
                1,
                1,
                3,
            )]),
        )
    }
}

struct Fixture {
    agent: Agent,
    replies: Arc<Mutex<Vec<Reply>>>,
    log: Arc<Mutex<Vec<String>>>,
    controls: Arc<Controls>,
}

fn fixture(mode: Mode, requests: Vec<Request>) -> Fixture {
    let mut tools = ToolRegistry::new();
    tools.register(codemode::Codemode);
    let log = Arc::new(Mutex::new(Vec::new()));
    let controls = Arc::new(Controls::default());
    for (name, effect) in [
        ("read_file", ToolEffect::ReadOnly),
        ("edit_file", ToolEffect::Mutating),
        ("bash", ToolEffect::Process),
    ] {
        tools.register(FileTool {
            name,
            effect,
            log: log.clone(),
            controls: controls.clone(),
        });
    }
    let mut agent = Agent::new(
        Arc::new(NoProvider),
        Arc::new(tools),
        Policy::new(mode),
        AgentConfig::new("test/model", "system"),
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    );
    let replies = Arc::new(Mutex::new(Vec::new()));
    agent.set_codemode_runner(Arc::new(Script {
        n_replies: requests.len(),
        requests: Mutex::new(Some(
            requests
                .into_iter()
                .zip(1..)
                .map(|(request, id)| WorkerEvent::Request { id, request })
                .collect(),
        )),
        replies: replies.clone(),
    }));
    Fixture {
        agent,
        replies,
        log,
        controls,
    }
}

fn call(name: &str, token: &str) -> Request {
    Request::Call {
        name: name.into(),
        args: json!({"token":token}),
    }
}

#[tokio::test]
async fn plan_denies_native_writes_and_never_admits_bash() {
    let Fixture {
        agent,
        replies,
        log,
        ..
    } = fixture(
        Mode::Plan,
        vec![
            Request::Search {
                query: "file".into(),
            },
            Request::Schema {
                name: "edit_file".into(),
            },
            call("edit_file", "write"),
            call("bash", "shell"),
            call("read_file", "read"),
        ],
    );
    let (events, _) = EventEmitter::channel();
    let parent = ToolCall::new("outer", codemode::NAME, json!({"code":"return 1"}));
    let result = agent
        .run_codemode(&parent, &events, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        (result.status, result.content.as_str()),
        (ToolStatus::Ok, "outer only")
    );
    assert_eq!(log.lock().unwrap().as_slice(), ["start read", "end read"]);
    let replies = replies.lock().unwrap();
    assert!(
        matches!(&replies[0], Reply::Json(v) if v.as_array().unwrap().len() == 1 && v[0]["name"] == "read_file")
    );
    assert!(matches!(&replies[1], Reply::Json(v) if v.is_null()));
    for reply in &replies[2..4] {
        assert!(matches!(
            reply,
            Reply::Tool {
                status: ToolStatus::Denied,
                ..
            }
        ));
    }
    assert!(
        matches!(&replies[4], Reply::Tool { status: ToolStatus::Ok, content, truncated: true, images } if content.len() <= 32768 && images.len() == 1 && images[0].mime_type == "image/png")
    );
}

#[tokio::test]
async fn read_concurrency_stops_at_exclusive_barriers() {
    let Fixture { agent, log, .. } = fixture(
        Mode::Coding,
        vec![
            call("read_file", "a"),
            call("read_file", "b"),
            call("edit_file", "edit"),
            call("read_file", "c"),
        ],
    );
    let (events, _) = EventEmitter::channel();
    let parent = ToolCall::new("outer", codemode::NAME, json!({"code":"return 1"}));
    assert_eq!(
        agent
            .run_codemode(&parent, &events, &CancellationToken::new())
            .await
            .unwrap()
            .status,
        ToolStatus::Ok
    );
    let log = log.lock().unwrap();
    assert_eq!(&log[..2], ["start a", "start b"]);
    assert!(log[2..4].contains(&"end a".to_owned()) && log[2..4].contains(&"end b".to_owned()));
    assert_eq!(&log[4..], ["start edit", "end edit", "start c", "end c"]);
}

#[tokio::test]
async fn nested_attempts_and_concurrent_reads_are_bounded() {
    for (count, status) in [(9, ToolStatus::Ok), (33, ToolStatus::Error)] {
        let Fixture { agent, log, .. } = fixture(
            Mode::Coding,
            (0..count)
                .map(|id| call("read_file", &id.to_string()))
                .collect(),
        );
        let (events, _) = EventEmitter::channel();
        let result = agent
            .run_codemode(&parent(), &events, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.status, status);
        let log = log.lock().unwrap();
        if count == 9 {
            assert_eq!(log.len(), 18);
            assert_eq!(
                log.iter()
                    .take_while(|line| line.starts_with("start"))
                    .count(),
                8
            );
        } else {
            assert!(
                log.is_empty(),
                "the burst exceeded the budget before dispatch"
            );
            assert!(result.content.contains("32 nested call attempts"));
        }
    }
}

fn parent() -> ToolCall {
    ToolCall::new("outer", codemode::NAME, json!({"code":"return 1"}))
}

#[derive(Default)]
struct AuditJournal {
    intents: Mutex<Vec<ToolCall>>,
    results: Mutex<Vec<AuditCall>>,
    fail_sync: bool,
    fail_result: bool,
}

#[async_trait]
impl AgentJournal for AuditJournal {
    async fn record_message(&self, _: &Message) -> Result<(), crate::journal::JournalError> {
        Ok(())
    }
    async fn record_model_attempt(
        &self,
        _: &crate::journal::ModelAttempt,
    ) -> Result<(), crate::journal::JournalError> {
        Ok(())
    }
    async fn record_dispatch(&self, _: &ToolCall) -> Result<(), crate::journal::JournalError> {
        unreachable!()
    }
    async fn record_tool_result(&self, _: &ToolResult) -> Result<(), crate::journal::JournalError> {
        unreachable!()
    }
    async fn record_usage(
        &self,
        _: &crate::journal::UsageRecord,
    ) -> Result<(), crate::journal::JournalError> {
        Ok(())
    }
    async fn record_compaction(
        &self,
        _: &crate::journal::CompactionRecord,
    ) -> Result<(), crate::journal::JournalError> {
        Ok(())
    }
    async fn record_nested_dispatch(
        &self,
        parent: &CallId,
        call: &ToolCall,
    ) -> Result<(), crate::journal::JournalError> {
        assert_eq!(parent.as_str(), "outer");
        self.intents.lock().unwrap().push(call.clone());
        Ok(())
    }
    async fn record_nested_result(
        &self,
        audit: &AuditCall,
    ) -> Result<(), crate::journal::JournalError> {
        if self.fail_result && audit.result.status == ToolStatus::Ok {
            return Err(crate::journal::JournalError::new(
                "injected result append failure",
            ));
        }
        self.results.lock().unwrap().push(audit.clone());
        Ok(())
    }
    async fn sync(&self) -> Result<(), crate::journal::JournalError> {
        if self.fail_sync {
            Err(crate::journal::JournalError::new("injected sync failure"))
        } else {
            Ok(())
        }
    }
}

struct AwaitingReady {
    ready: Arc<tokio::sync::Notify>,
    closed: Arc<AtomicBool>,
}

#[async_trait]
impl Runner for AwaitingReady {
    async fn start(&self, _: Instant) -> Result<Box<dyn Worker>, String> {
        Ok(Box::new(Self {
            ready: self.ready.clone(),
            closed: self.closed.clone(),
        }))
    }
}

#[async_trait]
impl Worker for AwaitingReady {
    async fn handshake(&mut self, _: String) -> Result<(), String> {
        self.ready.notify_one();
        std::future::pending().await
    }
    async fn receive(&mut self) -> Result<WorkerEvent, String> {
        unreachable!()
    }
    fn reply(&mut self, _: u32, _: Reply) -> Result<(), String> {
        unreachable!()
    }
    async fn close(self: Box<Self>) {
        tokio::task::yield_now().await;
        self.closed.store(true, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn cancellation_during_worker_handshake_waits_for_cleanup() {
    let Fixture { mut agent, log, .. } = fixture(Mode::Coding, Vec::new());
    let ready = Arc::new(tokio::sync::Notify::new());
    let closed = Arc::new(AtomicBool::new(false));
    agent.set_codemode_runner(Arc::new(AwaitingReady {
        ready: ready.clone(),
        closed: closed.clone(),
    }));
    let (events, _) = EventEmitter::channel();
    let cancel = CancellationToken::new();
    let outer = parent();
    let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(agent.run_codemode(&outer, &events, &cancel), async {
            ready.notified().await;
            cancel.cancel();
        })
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap().status, ToolStatus::Indeterminate);
    assert!(closed.load(Ordering::SeqCst));
    assert!(log.lock().unwrap().is_empty());
}

#[tokio::test]
async fn returning_with_pending_calls_closes_without_dispatching_the_queue() {
    let Fixture { mut agent, log, .. } = fixture(Mode::Coding, Vec::new());
    let journal = Arc::new(AuditJournal::default());
    agent.set_journal(journal.clone());
    agent.set_codemode_runner(Arc::new(Script {
        requests: Mutex::new(Some(VecDeque::from([
            WorkerEvent::Request {
                id: 1,
                request: call("edit_file", "queued"),
            },
            WorkerEvent::Finished(Ok("too early".to_owned())),
        ]))),
        n_replies: 0,
        replies: Arc::new(Mutex::new(Vec::new())),
    }));
    let (events, _) = EventEmitter::channel();
    let result = agent
        .run_codemode(&parent(), &events, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(result.status, ToolStatus::Error);
    assert!(!result.content.contains("too early"));
    assert!(log.lock().unwrap().is_empty());
    assert!(journal.intents.lock().unwrap().is_empty());
    let audit = journal.results.lock().unwrap();
    assert_eq!(audit[0].result.status, ToolStatus::NotExecuted);
    assert_eq!(audit[0].call.arguments["token"], "queued");
}

#[tokio::test]
async fn journal_failures_never_release_results_or_start_later_actions() {
    for fail_sync in [true, false] {
        let Fixture {
            mut agent,
            log,
            replies,
            ..
        } = fixture(
            Mode::Coding,
            vec![call("edit_file", "first"), call("edit_file", "second")],
        );
        let journal = Arc::new(AuditJournal {
            fail_sync,
            fail_result: !fail_sync,
            ..AuditJournal::default()
        });
        agent.set_journal(journal.clone());
        let (events, _) = EventEmitter::channel();
        let result = agent
            .run_codemode(&parent(), &events, &CancellationToken::new())
            .await;
        assert!(matches!(result, Err(AgentError::Journal(_))));
        assert_eq!(replies.lock().unwrap().len(), 0);
        let expected = if fail_sync {
            &[][..]
        } else {
            &["start first", "end first"][..]
        };
        assert_eq!(log.lock().unwrap().as_slice(), expected);
        assert_eq!(journal.intents.lock().unwrap().len(), 1);
        assert!(
            journal
                .results
                .lock()
                .unwrap()
                .iter()
                .any(|audit| audit.call.arguments["token"] == "second"
                    && audit.result.status == ToolStatus::NotExecuted)
        );
    }
}

#[tokio::test]
async fn a_mode_request_drains_running_calls_but_cancel_marks_them_indeterminate() {
    for switch in [false, true] {
        let Fixture {
            mut agent,
            log,
            controls,
            ..
        } = fixture(
            Mode::Coding,
            vec![call("edit_file", "hold"), call("edit_file", "must not run")],
        );
        let journal = Arc::new(AuditJournal::default());
        agent.set_journal(journal.clone());
        let (events, _) = EventEmitter::channel();
        let parent = parent();
        let cancel = CancellationToken::new();
        let trigger = async {
            controls.entered.notified().await;
            if switch {
                agent.request_mode(Mode::Plan);
                controls.release.notify_one();
            } else {
                cancel.cancel();
            }
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(agent.run_codemode(&parent, &events, &cancel), trigger)
        })
        .await
        .unwrap();
        let result = result.unwrap();
        let outcomes: Vec<_> = journal
            .results
            .lock()
            .unwrap()
            .iter()
            .map(|audit| audit.result.status)
            .collect();
        let first = if switch {
            ToolStatus::Ok
        } else {
            ToolStatus::Indeterminate
        };
        assert_eq!(outcomes, [first, ToolStatus::NotExecuted]);
        assert_eq!(log.lock().unwrap().len(), if switch { 2 } else { 1 });
        assert_eq!(journal.intents.lock().unwrap().len(), 1);
        assert!(!result.content.contains("must not run"));
    }
}
