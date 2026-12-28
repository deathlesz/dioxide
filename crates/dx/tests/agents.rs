//! End-to-end tests for child agents, the task graph, and worktree isolation.
//!
//! These drive the real binary against the loopback SSE server, so a child is a
//! genuine second agent loop with its own context and journal. Nothing here
//! needs the network or a real API key.

mod support;

use assert_cmd::Command;
use serde_json::{Value, json};
use support::{FakeServer, Reply, chunked, text_stream, text_stream_with_usage, tool_stream};
use tempfile::TempDir;

struct Project {
    dir: TempDir,
    home: TempDir,
    base_url: String,
}

impl Project {
    fn new(server: &FakeServer) -> Self {
        Self::with_config(
            server,
            "[provider]\nmodel = \"litellm:vendor/test-model\"\n",
        )
    }

    fn with_config(server: &FakeServer, config: &str) -> Self {
        let dir = TempDir::new().expect("project dir");
        let home = TempDir::new().expect("home dir");

        std::fs::create_dir_all(dir.path().join(".dx")).expect("config dir");
        std::fs::write(dir.path().join(".dx/config.toml"), config).expect("write config");

        Self {
            dir,
            home,
            base_url: server.base_url(),
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::cargo_bin("dx").expect("dx binary");

        // These fixtures describe the project the user is working in, so the
        // project layer applies in full. Nothing here exercises the trust gate.
        command.arg("--trust-project");
        command
            .current_dir(self.dir.path())
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join("config"))
            .env("XDG_STATE_HOME", self.home.path().join("state"))
            .env("XDG_CACHE_HOME", self.home.path().join("cache"))
            .env("XDG_CONFIG_DIRS", self.home.path().join("xdg"))
            .env("LITELLM_API_KEY", "test-key")
            .env_remove("OPENROUTER_API_KEY")
            .env_remove("OPENCODE_GO_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .env("LITELLM_BASE_URL", &self.base_url)
            .env("DX_LOG", "off")
            .env_remove("DX_MODEL")
            .env_remove("DX_MODE")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");

        // The loopback fake server is the only endpoint; a proxy from the
        // developer shell would intercept it.
        for variable in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            command.env_remove(variable);
        }

        command
    }

    /// A plain process command with the same environment, for tests that must
    /// gate the child before reading its output.
    fn raw_command(&self) -> std::process::Command {
        let mut command = std::process::Command::new(assert_cmd::cargo::cargo_bin("dx"));

        command.arg("--trust-project");
        command
            .current_dir(self.dir.path())
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join("config"))
            .env("XDG_STATE_HOME", self.home.path().join("state"))
            .env("XDG_CACHE_HOME", self.home.path().join("cache"))
            .env("XDG_CONFIG_DIRS", self.home.path().join("xdg"))
            .env("LITELLM_API_KEY", "test-key")
            .env_remove("OPENROUTER_API_KEY")
            .env_remove("OPENCODE_GO_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .env("LITELLM_BASE_URL", &self.base_url)
            .env("DX_LOG", "off")
            .env_remove("DX_MODEL")
            .env_remove("DX_MODE")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");

        // The loopback fake server is the only endpoint; a proxy from the
        // developer shell would intercept it.
        for variable in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            command.env_remove(variable);
        }

        command
    }

    fn path(&self, relative: &str) -> std::path::PathBuf {
        self.dir.path().join(relative)
    }

    fn write(&self, relative: &str, contents: &str) {
        std::fs::write(self.path(relative), contents).expect("write file");
    }

    fn state(&self) -> std::path::PathBuf {
        self.home.path().join("state/dx")
    }
}

fn json_lines(stdout: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(stdout)
        .lines()
        .map(|line| {
            serde_json::from_str::<Value>(line)
                .unwrap_or_else(|error| panic!("stdout line is not JSON ({error}): {line}"))
        })
        .collect()
}

fn events_of<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|event| event["event"]["type"] == json!(kind))
        .collect()
}

/// Every request body the model received, for asserting on context isolation.
fn system_prompts(requests: &[support::RequestRecord]) -> Vec<String> {
    requests
        .iter()
        .filter_map(|request| request.body["messages"][0]["content"].as_str())
        .map(str::to_owned)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_agent_runs_and_its_report_reaches_the_parent() {
    // Root: spawn a child, then wait for it. Child: report. Root: summarise.
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "count the files in this project" }] }),
            ),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("I found three files."), 4)).for_child_agent(),
        Reply::sse(chunked(
            tool_stream("call-wait", "agent_wait", &json!({})),
            6,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("The child reported three files."), 5)),
    ])
    .await;

    let project = Project::new(&server);
    project.write("a.txt", "a\n");
    project.write("b.txt", "b\n");

    let output = project
        .command()
        .args(["run", "delegate this", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);

    let spawned = events_of(&events, "agent_spawned");

    assert_eq!(
        spawned.len(),
        1,
        "one child was announced; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(spawned[0]["event"]["agent"], json!("a1"));
    assert_eq!(spawned[0]["event"]["isolation"], json!("shared"));

    let finished = events_of(&events, "agent_finished");

    assert_eq!(finished.len(), 1, "the child's report was published");
    assert_eq!(finished[0]["event"]["status"], json!("sleeping"));
    assert!(
        finished[0]["event"]["summary"]
            .as_str()
            .expect("summary")
            .contains("three files"),
        "the child's own words are the report: {:?}",
        finished[0]["event"]["summary"]
    );

    // The parent's context carries the report, whether it arrived through
    // `agent_wait` or as an injected notice.
    let requests = server.requests();
    let last = requests.last().expect("a final request");
    let context = last.body["messages"].to_string();

    assert!(
        context.contains("I found three files."),
        "the child's report reached the parent's context: {context}"
    );
    assert!(
        context.contains("a1 (general) sleeping"),
        "the report names the agent and its status: {context}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_has_its_own_context_and_is_told_it_is_a_child() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "look at the parser" }] }),
            ),
            5,
        )),
        Reply::sse(chunked(text_stream("nothing notable"), 4)).for_child_agent(),
        Reply::sse(chunked(
            tool_stream("call-wait", "agent_wait", &json!({})),
            6,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("ok"), 5)),
    ])
    .await;

    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "delegate", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = server.requests();
    let prompts = system_prompts(&requests);
    let child_prompt = prompts
        .iter()
        .find(|prompt| prompt.contains("<subagent"))
        .expect("the child got a subagent system prompt");

    assert!(child_prompt.contains("agent=\"a1\""), "{child_prompt}");
    assert!(
        !child_prompt.contains("depth="),
        "children are single level: {child_prompt}"
    );
    assert!(
        child_prompt.contains("only your final message reaches the agent"),
        "the child knows its output is summarised: {child_prompt}"
    );
    assert!(
        child_prompt.contains(
            "When your task is done, report, then end your turn; you may be woken later with more \
             work."
        ),
        "the child knows it reports and may be woken: {child_prompt}"
    );

    // The child's conversation starts from its prompt, not the parent's history.
    let child_request = requests
        .iter()
        .find(|request| {
            request.body["messages"][0]["content"]
                .as_str()
                .is_some_and(|prompt| prompt.contains("<subagent"))
        })
        .expect("a child request");

    let messages = child_request.body["messages"].as_array().expect("messages");

    assert_eq!(messages.len(), 2, "system plus the prompt: {messages:?}");
    assert_eq!(messages[1]["content"], json!("look at the parser"));
    assert!(
        !child_request.body["messages"]
            .to_string()
            .contains("delegate"),
        "the parent's prompt did not leak into the child"
    );
}

/// A catalog with a parent model and a cheaper child model, both offering the
/// same reasoning levels.
fn selection_models() -> String {
    json!({
        "data": [
            {
                "id": "vendor/parent",
                "name": "Parent Model",
                "context_length": 64000,
                "top_provider": { "max_completion_tokens": 8192 },
                "architecture": { "input_modalities": ["text"] },
                "supported_parameters": ["reasoning"],
                "reasoning": { "supported_efforts": ["low", "high"] },
                "pricing": { "prompt": "0", "completion": "0" }
            },
            {
                "id": "vendor/child",
                "name": "Child Model",
                "context_length": 32000,
                "top_provider": { "max_completion_tokens": 4000 },
                "architecture": { "input_modalities": ["text"] },
                "supported_parameters": ["reasoning"],
                "reasoning": { "supported_efforts": ["low", "high"] },
                "pricing": { "prompt": "0", "completion": "0" }
            },
            {
                "id": "vendor/narrow",
                "name": "Narrow Model",
                "context_length": 16000,
                "top_provider": { "max_completion_tokens": 2000 },
                "architecture": { "input_modalities": ["text"] },
                "supported_parameters": ["reasoning"],
                "reasoning": { "supported_efforts": ["low"] },
                "pricing": { "prompt": "0", "completion": "0" }
            }
        ]
    })
    .to_string()
}

/// The recorded chat request whose initial user message is `prompt`.
fn request_for_prompt<'a>(
    requests: &'a [support::RequestRecord],
    prompt: &str,
) -> &'a support::RequestRecord {
    requests
        .iter()
        .find(|request| request.body["messages"][1]["content"] == json!(prompt))
        .unwrap_or_else(|| panic!("no request carried the prompt {prompt:?}"))
}

/// Every user message in one recorded request, in order.
fn user_texts(request: &support::RequestRecord) -> Vec<String> {
    request.body["messages"]
        .as_array()
        .map(|messages| {
            messages
                .iter()
                .filter(|message| message["role"] == json!("user"))
                .filter_map(|message| message["content"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_runs_on_the_model_effort_and_system_section_its_spec_names() {
    // One child pins a model, a reasoning level, and an extra system section;
    // the other asks for nothing and must inherit the parent's live selection.
    let server = FakeServer::start_with_models(
        vec![
            Reply::sse(chunked(
                tool_stream(
                    "call-spawn",
                    "spawn_agents",
                    &json!({ "agents": [
                        {
                            "prompt": "count the files",
                            "model": "litellm:vendor/child",
                            "reasoning_effort": "low",
                            "system_prompt": "Child rules."
                        },
                        { "prompt": "check the imports" }
                    ] }),
                ),
                5,
            ))
            .for_parent(),
            Reply::sse(chunked(text_stream("child a counted three"), 4)).for_child_agent(),
            Reply::sse(chunked(text_stream("child b checked two"), 4)).for_child_agent(),
            Reply::sse(chunked(
                tool_stream("call-wait", "agent_wait", &json!({})),
                6,
            ))
            .for_parent(),
            Reply::sse(chunked(text_stream("both reported"), 5)).for_parent(),
        ],
        &selection_models(),
    )
    .await;

    let project = Project::with_config(
        &server,
        "[provider]\nmodel = \"litellm:vendor/parent\"\n\n[agent]\nreasoning_effort = \"high\"\n",
    );

    let output = project
        .command()
        .args(["run", "delegate the work", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = server.requests();

    // The pinned child: its own model, its own level, and its extra section last.
    let pinned = request_for_prompt(&requests, "count the files");

    assert_eq!(pinned.body["model"], json!("vendor/child"));
    assert_eq!(pinned.body["reasoning_effort"], json!("low"));
    assert!(pinned.body.get("reasoning").is_none(), "{:?}", pinned.body);
    assert_eq!(
        pinned.body["max_tokens"],
        json!(4000),
        "the child's budget comes from the pinned model's own row, not the parent's"
    );

    let pinned_system = pinned.body["messages"][0]["content"]
        .as_str()
        .expect("child system prompt");

    // The child's own section stays the last part of the composed prompt; the
    // agent loop appends the per-request conditional tool list after it.
    let composed = pinned_system
        .split_once("\n\n<conditional_tools>")
        .map_or(pinned_system, |(before, _)| before);

    assert!(
        composed.trim_end().ends_with("Child rules."),
        "the extra section is the last composed system-prompt part: {pinned_system}"
    );
    assert!(
        user_texts(pinned) == vec!["count the files".to_owned()],
        "the prompt is the whole initial user message: {:?}",
        pinned.body["messages"]
    );

    // The inheriting child keeps the parent's live model and effort.
    let inherited = request_for_prompt(&requests, "check the imports");

    assert_eq!(inherited.body["model"], json!("vendor/parent"));
    assert_eq!(inherited.body["reasoning_effort"], json!("high"));
    assert!(
        inherited.body.get("reasoning").is_none(),
        "{:?}",
        inherited.body
    );
    assert_eq!(
        inherited.body["max_tokens"],
        json!(8192),
        "an inheriting child keeps the parent model's budget"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_journals_to_its_own_file() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "do a small thing" }] }),
            ),
            5,
        )),
        Reply::sse(chunked(text_stream("small thing done"), 4)).for_child_agent(),
        Reply::sse(chunked(
            tool_stream("call-wait", "agent_wait", &json!({})),
            6,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("ok"), 5)),
    ])
    .await;

    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "delegate", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let agents = project.state().join("sessions");
    let mut child_journals = Vec::new();

    if let Ok(entries) = std::fs::read_dir(&agents) {
        for entry in entries.flatten() {
            let path = entry.path().join("agents");

            if let Ok(kids) = std::fs::read_dir(&path) {
                for kid in kids.flatten() {
                    let journal = kid.path().join("journal.jsonl");

                    if journal.exists() {
                        child_journals.push(journal);
                    }
                }
            }
        }
    }

    assert_eq!(
        child_journals.len(),
        1,
        "one child journal: {child_journals:?}"
    );

    let text = std::fs::read_to_string(&child_journals[0]).expect("read child journal");

    assert!(text.contains("\"kind\":\"message\""), "{text}");
    assert!(
        text.contains("small thing done"),
        "the child's work is recorded"
    );
    assert!(
        text.contains("\"agent\":\"a1\""),
        "usage is attributed to the child: {text}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_task_graph_is_recorded_and_visible() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-create",
                "task_create",
                &json!({ "title": "write the parser" }),
            ),
            5,
        )),
        Reply::sse(chunked(
            tool_stream(
                "call-second",
                "task_create",
                &json!({ "title": "test the parser", "deps": ["task-1"] }),
            ),
            5,
        )),
        Reply::sse(chunked(
            tool_stream(
                "call-done",
                "task_update",
                &json!({ "id": "task-1", "state": "completed" }),
            ),
            5,
        )),
        Reply::sse(chunked(text_stream("planned"), 4)),
    ])
    .await;

    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "plan this", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let changes = events_of(&events, "task_changed");

    assert!(changes.len() >= 3, "every change is announced: {changes:?}");
    assert!(
        changes
            .iter()
            .any(|change| change["event"]["id"] == json!("task-2")
                && change["event"]["blocked"] == json!(true)),
        "a dependent task starts blocked: {changes:?}"
    );
    assert!(
        changes
            .iter()
            .any(|change| change["event"]["id"] == json!("task-1")
                && change["event"]["state"] == json!("completed")),
        "{changes:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_dependency_cycle_is_reported_to_the_model() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream("call-a", "task_create", &json!({ "title": "a" })),
            5,
        )),
        Reply::sse(chunked(
            tool_stream(
                "call-b",
                "task_create",
                &json!({ "title": "b", "deps": ["task-1"] }),
            ),
            5,
        )),
        Reply::sse(chunked(
            tool_stream(
                "call-cycle",
                "task_update",
                &json!({ "id": "task-1", "add_deps": ["task-2"] }),
            ),
            5,
        )),
        Reply::sse(chunked(text_stream("understood"), 4)),
    ])
    .await;

    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "make a cycle", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let results = events_of(&events, "tool_result");
    let cycle = results
        .iter()
        .find(|result| result["event"]["call_id"] == json!("call-cycle"))
        .expect("the cycle attempt has a result");

    assert_eq!(cycle["event"]["status"], json!("error"));
    assert!(
        cycle["event"]["content"]
            .as_str()
            .expect("content")
            .contains("cycle"),
        "{:?}",
        cycle["event"]["content"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agents_can_be_disabled_by_configuration() {
    // With agents off the tool is not registered, so the call is denied as
    // unknown rather than starting anything.
    let server_tools = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "x" }] }),
            ),
            5,
        )),
        Reply::sse(chunked(text_stream("understood"), 4)),
    ])
    .await;

    let disabled = Project::with_config(
        &server_tools,
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n\n[agents]\nenabled = false\n",
    );

    let output = disabled
        .command()
        .args(["run", "try to delegate", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);

    assert!(
        events_of(&events, "agent_spawned").is_empty(),
        "nothing was spawned"
    );

    let results = events_of(&events, "tool_result");
    let denied = results
        .iter()
        .find(|result| result["event"]["call_id"] == json!("call-spawn"))
        .expect("the spawn has a result");

    assert_eq!(denied["event"]["status"], json!("denied"));
    assert!(
        denied["event"]["content"]
            .as_str()
            .expect("content")
            .contains("unknown tool"),
        "{:?}",
        denied["event"]["content"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unknown_role_is_refused_with_a_useful_message() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "x", "role": "wizard" }] }),
            ),
            5,
        )),
        Reply::sse(chunked(text_stream("sorry"), 4)),
    ])
    .await;

    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "delegate badly", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let results = events_of(&events, "tool_result");
    let failed = results
        .iter()
        .find(|result| result["event"]["call_id"] == json!("call-spawn"))
        .expect("a result");

    assert_eq!(failed["event"]["status"], json!("error"));
    assert!(
        failed["event"]["content"]
            .as_str()
            .expect("content")
            .contains("agents.roles.wizard"),
        "{:?}",
        failed["event"]["content"]
    );
}

/// A member beyond the concurrency cap waits for a slot instead of being refused.
///
/// The concurrency cap governs *working* members, so a spawn that would exceed it
/// is queued and shows as `sleeping (queued)`; only the per-turn spawn budget
/// refuses.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_concurrency_limit_queues_a_second_batch() {
    let config =
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n\n[agents]\nmax_concurrent = 1\n";
    // The child is held open so it is still working when the parent asks for a
    // second one. Without the gate the child finishes in microseconds and the
    // slot really is free, which is not the case being tested.
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-first",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "slow work" }] }),
            ),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(
            tool_stream(
                "call-second",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "more work" }] }),
            ),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("the first child finished"), 4))
            .for_child_agent()
            .with_gate(std::sync::Arc::clone(&gate)),
        Reply::sse(chunked(
            tool_stream("call-status", "agent_status", &json!({})),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("all done"), 4)).for_parent(),
        Reply::sse(chunked(text_stream("the queued child finished"), 4)).for_child_agent(),
    ])
    .await;

    let project = Project::with_config(&server, config);

    // Built directly rather than through assert_cmd, which does not expose a
    // spawn that a test can gate on.
    let mut command = project.raw_command();

    command.args(["run", "spawn twice", "--format", "json"]);

    let child = command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("run dx");

    // Keep the first child gated until the parent has observed the queue in
    // agent_status. The third parent request only asks for that tool call;
    // the fourth carries its result.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);

    while server
        .requests()
        .iter()
        .filter(|request| {
            !request.body["messages"][0]["content"]
                .as_str()
                .unwrap_or_default()
                .contains("<subagent")
        })
        .count()
        < 4
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the parent never observed the queue: {} requests",
            server.requests().len()
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    gate.notify_one();

    let output = child.wait_with_output().expect("wait");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let results = events_of(&events, "tool_result");
    let second = results
        .iter()
        .find(|result| result["event"]["call_id"] == json!("call-second"))
        .expect("the second spawn has a result");

    assert_eq!(
        second["event"]["status"],
        json!("ok"),
        "the second batch is accepted and queued, not refused: {:?}",
        second["event"]["content"]
    );

    let status = results
        .iter()
        .find(|result| result["event"]["call_id"] == json!("call-status"))
        .expect("agent_status ran");
    let content = status["event"]["content"].as_str().expect("content");

    assert!(
        content.contains("a2 sleeping (queued)"),
        "the queued member says so: {content}"
    );
    assert!(
        content.contains("a1 working"),
        "the first member still holds the slot: {content}"
    );
}

/// Commit everything currently in the tree, with the developer's global Git
/// configuration ignored.
fn git_commit_all(dir: &std::path::Path) {
    let run = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .status()
            .expect("git runs");

        assert!(status.success(), "git {args:?} failed");
    };

    run(&["add", "-A"]);
    run(&["commit", "-m", "config"]);
}

/// A Git repository with one commit, for the worktree tests.
fn git_repository(dir: &std::path::Path) {
    // The developer's global configuration is ignored: a signed-commit policy or
    // a commit template there would decide whether these tests pass.
    let run = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .status()
            .expect("git runs");

        assert!(status.success(), "git {args:?} failed");
    };

    run(&["init", "--initial-branch=main"]);
    run(&["config", "commit.gpgsign", "false"]);
    std::fs::write(dir.join("README.md"), "hello\n").expect("write");
    run(&["add", "."]);
    run(&["commit", "-m", "initial"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_isolated_child_works_in_a_worktree_without_touching_the_parent() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [{ "role": "builder", "prompt": "create a file" }] }),
            ),
            5,
        )),
        Reply::sse(chunked(
            tool_stream(
                "call-write",
                "write_file",
                &json!({ "path": "child.txt", "content": "from the child\n" }),
            ),
            5,
        ))
        .for_child_agent(),
        Reply::sse(chunked(text_stream("wrote child.txt"), 4)).for_child_agent(),
        Reply::sse(chunked(
            tool_stream("call-wait", "agent_wait", &json!({})),
            6,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("the child wrote a file"), 4)),
    ])
    .await;

    let dir = TempDir::new().expect("project dir");
    let home = TempDir::new().expect("home dir");

    git_repository(dir.path());
    std::fs::create_dir_all(dir.path().join(".dx")).expect("config dir");
    std::fs::write(
        dir.path().join(".dx/config.toml"),
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n\n[agents.roles.builder]\nisolation = \
         \"worktree\"\n",
    )
    .expect("write config");
    // The worktree starts from HEAD, so commit the config for the child to see it.
    git_commit_all(dir.path());

    let project = Project {
        dir,
        home,
        base_url: server.base_url(),
    };

    let output = project
        .command()
        .args(["run", "delegate to a worktree", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let spawned = events_of(&events, "agent_spawned");

    assert_eq!(spawned.len(), 1, "the isolated child started");
    assert_eq!(spawned[0]["event"]["isolation"], json!("worktree"));

    let worktree = spawned[0]["event"]["worktree"]
        .as_str()
        .expect("a worktree path");

    assert!(
        std::path::Path::new(worktree).join("child.txt").exists(),
        "the child wrote into its worktree"
    );
    assert!(
        !project.path("child.txt").exists(),
        "the parent's tree is untouched"
    );

    let finished = events_of(&events, "agent_finished");

    assert_eq!(finished[0]["event"]["status"], json!("sleeping"));
    assert!(
        finished[0]["event"]["branch"]
            .as_str()
            .expect("branch")
            .starts_with("dx/"),
        "{:?}",
        finished[0]["event"]["branch"]
    );

    // The role decided the worktree above; the child's model is the parent's,
    // because the spec named none.
    let child_request = server
        .requests()
        .into_iter()
        .find(|request| {
            request.body["messages"][0]["content"]
                .as_str()
                .is_some_and(|prompt| prompt.contains("<subagent"))
        })
        .expect("a child request");

    assert_eq!(child_request.body["model"], json!("vendor/test-model"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn plan_mode_refuses_a_worktree_spawn_before_creating_one() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "x", "isolation": "worktree" }] }),
            ),
            5,
        )),
        Reply::sse(chunked(text_stream("understood"), 4)),
    ])
    .await;

    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "delegate", "--mode", "plan", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let results = events_of(&events, "tool_result");
    let failed = results
        .iter()
        .find(|result| result["event"]["call_id"] == json!("call-spawn"))
        .expect("a result");
    let content = failed["event"]["content"].as_str().expect("content");

    assert_eq!(
        failed["event"]["status"],
        json!("denied"),
        "the policy gate refuses the call: {failed}"
    );
    assert!(content.contains("plan mode"), "{content}");
    assert!(
        content.contains("isolation \"shared\""),
        "the error is actionable: {content}"
    );
    assert!(
        events_of(&events, "agent_spawned").is_empty(),
        "nothing started"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dirty_working_tree_starts_a_worktree_child_from_head() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "x", "isolation": "worktree" }] }),
            ),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("child done"), 4)).for_child_agent(),
        Reply::sse(chunked(text_stream("understood"), 4)).for_parent(),
    ])
    .await;

    let dir = TempDir::new().expect("project dir");
    let home = TempDir::new().expect("home dir");

    git_repository(dir.path());
    std::fs::write(dir.path().join("README.md"), "uncommitted change\n").expect("dirty");
    std::fs::create_dir_all(dir.path().join(".dx")).expect("config dir");
    std::fs::write(
        dir.path().join(".dx/config.toml"),
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n",
    )
    .expect("write config");

    let project = Project {
        dir,
        home,
        base_url: server.base_url(),
    };

    let output = project
        .command()
        .args(["run", "delegate", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let results = events_of(&events, "tool_result");
    let spawned_result = results
        .iter()
        .find(|result| result["event"]["call_id"] == json!("call-spawn"))
        .expect("a result");
    let content = spawned_result["event"]["content"]
        .as_str()
        .expect("content");

    assert_eq!(spawned_result["event"]["status"], json!("ok"));
    assert!(
        content.contains("parent local changes not copied"),
        "{content}"
    );
    let spawned = events_of(&events, "agent_spawned");
    assert_eq!(spawned.len(), 1, "the isolated child started");
    assert_eq!(spawned[0]["event"]["isolation"], json!("worktree"));

    let worktree = spawned[0]["event"]["worktree"]
        .as_str()
        .expect("a worktree path");

    assert_eq!(
        std::fs::read_to_string(std::path::Path::new(worktree).join("README.md")).expect("read"),
        "hello\n",
        "the child starts from committed HEAD"
    );
    // The parent's uncommitted work is still there and still uncommitted.
    assert_eq!(
        std::fs::read_to_string(project.path("README.md")).expect("read"),
        "uncommitted change\n"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_that_fails_after_starting_reports_the_started_child_and_creates_no_orphan_task() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({
                    "agents": [
                        { "prompt": "shared child" },
                        { "prompt": "isolated child", "isolation": "worktree" }
                    ]
                }),
            ),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("shared child done"), 4)).for_child_agent(),
        Reply::sse(chunked(
            tool_stream("call-list", "task_list", &json!({})),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("ok"), 4)).for_parent(),
    ])
    .await;

    let dir = TempDir::new().expect("project dir");
    let home = TempDir::new().expect("home dir");

    // Without a Git repository the worktree creation for the second spec fails
    // after the first shared child has already started.
    std::fs::create_dir_all(dir.path().join(".dx")).expect("config dir");
    std::fs::write(
        dir.path().join(".dx/config.toml"),
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n",
    )
    .expect("write config");

    let project = Project {
        dir,
        home,
        base_url: server.base_url(),
    };

    let output = project
        .command()
        .args(["run", "spawn a mixed batch", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let results = events_of(&events, "tool_result");
    let spawned = results
        .iter()
        .find(|result| result["event"]["call_id"] == json!("call-spawn"))
        .expect("the batch has a result");
    let content = spawned["event"]["content"].as_str().expect("content");

    assert_eq!(spawned["event"]["status"], json!("ok"));
    assert!(content.contains("a1 started"), "{content}");
    assert!(content.contains("could not start a2"), "{content}");
    assert!(!content.contains("a2 started"), "{content}");

    let listed = results
        .iter()
        .find(|result| result["event"]["call_id"] == json!("call-list"))
        .expect("task_list ran");
    let tasks = listed["event"]["content"].as_str().expect("content");

    assert_eq!(
        tasks, "no tasks",
        "a spawn is an agent, not a task: neither the started child nor the \
         failed one leaves a task behind: {tasks}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_spawn_creates_no_task() {
    // Tasks are the model's own todo list: spawning a child creates no task, so
    // `task_list` still reports an empty list after a spawn.
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "count the files" }] }),
            ),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("three files. done."), 4)).for_child_agent(),
        Reply::sse(chunked(
            tool_stream("call-list", "task_list", &json!({})),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("done"), 4)).for_parent(),
    ])
    .await;

    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "delegate then inspect tasks", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let spawned = events_of(&events, "agent_spawned");

    assert_eq!(spawned.len(), 1, "{spawned:?}");
    assert!(
        spawned[0]["event"].get("task").is_none(),
        "a spawned agent names no task: {:?}",
        spawned[0]
    );

    let results = events_of(&events, "tool_result");
    let spawned_line = results
        .iter()
        .find(|result| result["event"]["call_id"] == json!("call-spawn"))
        .expect("the spawn has a result");
    let content = spawned_line["event"]["content"].as_str().expect("content");

    assert!(content.contains("a1 started"), "{content}");
    assert!(
        !content.contains("task"),
        "the spawn's report line names no task: {content}"
    );

    let listed = results
        .iter()
        .find(|result| result["event"]["call_id"] == json!("call-list"))
        .expect("task_list ran");
    let tasks = listed["event"]["content"].as_str().expect("content");

    assert_eq!(tasks, "no tasks", "a spawn created a task: {tasks}");
    assert!(
        events_of(&events, "task_changed").is_empty(),
        "a spawn announced a task change"
    );
}

/// A member's report changes no task: the model's own todo list is its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_child_leaves_its_makers_task_alone() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-create",
                "task_create",
                &json!({ "title": "delegate the work" }),
            ),
            5,
        )),
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "do the thing" }] }),
            ),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("thing done"), 4)).for_child_agent(),
        Reply::sse(chunked(
            tool_stream("call-wait", "agent_wait", &json!({})),
            6,
        ))
        .for_parent(),
        Reply::sse(chunked(
            tool_stream("call-list", "task_list", &json!({})),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("all done"), 4)).for_parent(),
    ])
    .await;

    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "delegate", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let results = events_of(&events, "tool_result");
    let listed = results
        .iter()
        .find(|result| result["event"]["call_id"] == json!("call-list"))
        .expect("task_list ran");
    let tasks = listed["event"]["content"].as_str().expect("content");

    assert!(
        tasks.contains("task-1 pending delegate the work"),
        "the model's task is still pending after the member reported: {tasks}"
    );
    assert!(
        !events_of(&events, "task_changed")
            .iter()
            .any(|change| change["event"]["state"] == json!("completed")),
        "no member report completes a task"
    );
}

/// The one session directory in a fresh project.
fn session_id(project: &Project) -> String {
    let entries = std::fs::read_dir(project.state().join("sessions")).expect("sessions");
    let mut dirs = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect::<Vec<_>>();

    dirs.sort();

    assert_eq!(dirs.len(), 1, "expected one session: {dirs:?}");

    dirs[0]
        .file_name()
        .and_then(|name| name.to_str())
        .expect("session id")
        .to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tasks_and_dependencies_survive_resume() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream("call-a", "task_create", &json!({ "title": "schema" })),
            5,
        )),
        Reply::sse(chunked(
            tool_stream(
                "call-b",
                "task_create",
                &json!({ "title": "parser", "deps": ["task-1"] }),
            ),
            5,
        )),
        Reply::sse(chunked(text_stream("planned"), 4)),
    ])
    .await;

    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "plan", "--format", "json"])
        .output()
        .expect("first run");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let id = session_id(&project);
    let resumed_server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream("call-list", "task_list", &json!({})),
            5,
        )),
        Reply::sse(chunked(text_stream("listed"), 4)),
    ])
    .await;
    let mut project = project;

    project.base_url = resumed_server.base_url();

    let output = project
        .command()
        .args(["run", "--resume", &id, "what is left", "--format", "json"])
        .output()
        .expect("resume");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let results = events_of(&events, "tool_result");
    let listed = results
        .iter()
        .find(|result| result["event"]["call_id"] == json!("call-list"))
        .expect("task_list ran");
    let content = listed["event"]["content"].as_str().expect("content");

    assert!(content.contains("task-1 pending schema"), "{content}");
    assert!(
        content.contains("task-2 pending parser after task-1 [blocked]"),
        "dependencies survive too: {content}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resumed_session_gives_a_new_child_an_unused_id() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [
                    { "role": "builder", "prompt": "work in a worktree" },
                    { "prompt": "work in the shared tree" }
                ] }),
            ),
            5,
        )),
        Reply::sse(chunked(text_stream("FIRST-RUN-CHILD"), 4)).for_child_agent(),
        Reply::sse(chunked(text_stream("FIRST-RUN-CHILD"), 4)).for_child_agent(),
        Reply::sse(chunked(
            tool_stream("call-wait", "agent_wait", &json!({})),
            6,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("first run done"), 4)),
    ])
    .await;

    let dir = TempDir::new().expect("project dir");
    let home = TempDir::new().expect("home dir");

    git_repository(dir.path());
    std::fs::create_dir_all(dir.path().join(".dx")).expect("config dir");
    std::fs::write(
        dir.path().join(".dx/config.toml"),
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n\n[agents.roles.builder]\nisolation = \
         \"worktree\"\n",
    )
    .expect("write config");
    git_commit_all(dir.path());

    let mut project = Project {
        dir,
        home,
        base_url: server.base_url(),
    };

    let output = project
        .command()
        .args(["run", "delegate twice", "--format", "json"])
        .output()
        .expect("first run");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let first = json_lines(&output.stdout);
    let mut first_ids = events_of(&first, "agent_spawned")
        .iter()
        .map(|event| event["event"]["agent"].as_str().expect("agent").to_owned())
        .collect::<Vec<_>>();

    first_ids.sort();

    assert_eq!(first_ids, ["a1", "a2"]);

    let id = session_id(&project);
    let agents = project.state().join("sessions").join(&id).join("agents");
    let before = ["a1", "a2"].map(|agent| {
        std::fs::read_to_string(agents.join(agent).join("journal.jsonl")).expect("child journal")
    });

    // A fresh process resumes the session; its registry starts from zero while
    // both transcripts and the builder's worktree are still on disk.
    let resumed_server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn-again",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "one more thing" }] }),
            ),
            5,
        )),
        Reply::sse(chunked(text_stream("RESUMED-CHILD"), 4)).for_child_agent(),
        Reply::sse(chunked(
            tool_stream("call-wait-again", "agent_wait", &json!({})),
            6,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("resumed run done"), 4)),
    ])
    .await;

    project.base_url = resumed_server.base_url();

    let output = project
        .command()
        .args(["run", "--resume", &id, "delegate again", "--format", "json"])
        .output()
        .expect("resumed run");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let resumed = json_lines(&output.stdout);
    let spawned = events_of(&resumed, "agent_spawned");

    assert_eq!(spawned.len(), 1, "one child was started after the resume");
    assert_eq!(spawned[0]["event"]["agent"], json!("a3"));

    let fresh = std::fs::read_to_string(agents.join("a3").join("journal.jsonl"))
        .expect("the new child has its own journal");

    assert!(fresh.contains("RESUMED-CHILD"), "{fresh}");

    for (agent, earlier) in ["a1", "a2"].iter().zip(before) {
        let now = std::fs::read_to_string(agents.join(agent).join("journal.jsonl"))
            .expect("child journal");

        assert_eq!(now, earlier, "{agent}'s transcript was appended to");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_childs_usage_is_attributed_and_survives_a_rebuild() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "do a small thing" }] }),
            ),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(
            text_stream_with_usage("child done", 100, 20, "0.5", "gen-child"),
            5,
        ))
        .for_child_agent(),
        Reply::sse(chunked(
            tool_stream("call-wait", "agent_wait", &json!({})),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(
            text_stream_with_usage("parent done", 10, 5, "0.1", "gen-parent"),
            5,
        ))
        .for_parent(),
    ])
    .await;

    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "delegate", "--format", "json"])
        .output()
        .expect("run");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let ledger = project.home.path().join("state/dx/usage/ledger.jsonl");
    let written = std::fs::read_to_string(&ledger).expect("ledger");
    let records = written
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("ledger record"))
        .collect::<Vec<_>>();

    assert!(
        records
            .iter()
            .any(|record| record["agent"] == json!("a1") && record["input_tokens"] == json!(100)),
        "the child's cost is in the ledger: {written}"
    );

    // Rebuild from journals only: the child journal must contribute its usage.
    std::fs::remove_file(&ledger).expect("remove ledger");

    let rebuilt = project
        .command()
        .args(["usage", "--rebuild", "--format", "json"])
        .output()
        .expect("usage rebuild");

    assert!(
        rebuilt.status.success(),
        "{}",
        String::from_utf8_lossy(&rebuilt.stderr)
    );

    let usage: Value = serde_json::from_slice(&rebuilt.stdout).expect("usage json");
    let child = usage["by_agent"]
        .as_array()
        .expect("by_agent")
        .iter()
        .find(|agent| agent["agent"] == json!("a1"))
        .expect("the child is attributed after a rebuild");

    assert_eq!(child["input_tokens"]["value"], json!(100));
    assert_eq!(child["output_tokens"]["value"], json!(20));
    assert_eq!(child["charges"]["reported_usd"]["value"], json!("0.5"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_cannot_use_delegation_or_user_interaction_tools() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "try to delegate" }] }),
            ),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(
            tool_stream(
                "call-nested",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "nested" }] }),
            ),
            5,
        ))
        .for_child_agent(),
        Reply::sse(chunked(text_stream("cannot delegate"), 4)).for_child_agent(),
        Reply::sse(chunked(
            tool_stream("call-wait", "agent_wait", &json!({})),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("the child could not delegate"), 4)).for_parent(),
    ])
    .await;

    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "delegate", "--format", "json"])
        .output()
        .expect("run");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let child_request = server
        .requests()
        .into_iter()
        .find(|request| {
            request.body["messages"][0]["content"]
                .as_str()
                .is_some_and(|prompt| prompt.contains("<subagent"))
        })
        .expect("a child request");
    let tools = child_request.body["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect::<Vec<_>>();

    for denied in [
        "spawn_agents",
        "agent_wait",
        "agent_status",
        "agent_steer",
        "agent_remove",
        "agent_update",
        "ask_user_question",
        "present_plan",
    ] {
        assert!(
            !tools.contains(&denied),
            "child tools contain {denied}: {tools:?}"
        );
    }

    let events = json_lines(&output.stdout);
    // A child's events are nested under `agent_event` so one card is the only
    // root-level trace of it.
    let denied = events
        .iter()
        .find(|event| {
            event["event"]["type"] == json!("agent_event")
                && event["event"]["event"]["type"] == json!("tool_result")
                && event["event"]["event"]["call_id"] == json!("call-nested")
        })
        .expect("the nested spawn has a result");

    assert_eq!(denied["event"]["event"]["status"], json!("denied"));
    assert!(
        denied["event"]["event"]["content"]
            .as_str()
            .expect("content")
            .contains("unknown tool"),
        "{:?}",
        denied["event"]["event"]["content"]
    );
}

/// A built-in specialist decides its own isolation: `implementer` writes, so it
/// gets a worktree from its role without the caller asking for one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_builtin_implementer_works_in_a_worktree_on_a_clean_repository() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [{ "role": "implementer", "prompt": "add a file" }] }),
            ),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("added the file"), 4)).for_child_agent(),
        Reply::sse(chunked(
            tool_stream("call-wait", "agent_wait", &json!({})),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("the implementer is done"), 4)).for_parent(),
    ])
    .await;

    let dir = TempDir::new().expect("project dir");
    let home = TempDir::new().expect("home dir");

    git_repository(dir.path());
    std::fs::create_dir_all(dir.path().join(".dx")).expect("config dir");
    std::fs::write(
        dir.path().join(".dx/config.toml"),
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n",
    )
    .expect("write config");
    // The worktree starts from HEAD, so commit the config for the child to see it.
    git_commit_all(dir.path());

    let project = Project {
        dir,
        home,
        base_url: server.base_url(),
    };

    let output = project
        .command()
        .args(["run", "delegate", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let spawned = events_of(&events, "agent_spawned");

    assert_eq!(spawned.len(), 1, "the implementer started");
    assert_eq!(spawned[0]["event"]["isolation"], json!("worktree"));

    let worktree = spawned[0]["event"]["worktree"]
        .as_str()
        .expect("a worktree path");

    assert!(
        std::path::Path::new(worktree).join("README.md").exists(),
        "the child works in a checkout of HEAD: {worktree}"
    );
}

/// The implementer's worktree default starts at committed HEAD and leaves a
/// dirty parent checkout untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_builtin_implementer_starts_from_head_with_a_dirty_working_tree() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [{ "role": "implementer", "prompt": "add a file" }] }),
            ),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("child done"), 4)).for_child_agent(),
        Reply::sse(chunked(text_stream("understood"), 4)).for_parent(),
    ])
    .await;

    let dir = TempDir::new().expect("project dir");
    let home = TempDir::new().expect("home dir");

    git_repository(dir.path());
    std::fs::write(dir.path().join("README.md"), "uncommitted change\n").expect("dirty");
    std::fs::create_dir_all(dir.path().join(".dx")).expect("config dir");
    std::fs::write(
        dir.path().join(".dx/config.toml"),
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n",
    )
    .expect("write config");

    let project = Project {
        dir,
        home,
        base_url: server.base_url(),
    };

    let output = project
        .command()
        .args(["run", "delegate", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let spawned = events_of(&events, "agent_spawned");

    assert_eq!(spawned.len(), 1, "the implementer started");
    assert_eq!(spawned[0]["event"]["isolation"], json!("worktree"));

    let worktree = spawned[0]["event"]["worktree"]
        .as_str()
        .expect("a worktree path");

    assert_eq!(
        std::fs::read_to_string(std::path::Path::new(worktree).join("README.md")).expect("read"),
        "hello\n",
        "the child starts from committed HEAD"
    );
    // The parent's uncommitted work is still there and still uncommitted.
    assert_eq!(
        std::fs::read_to_string(project.path("README.md")).expect("read"),
        "uncommitted change\n"
    );
}

/// The plan-mode gate reads the same isolation the launch would use, so the
/// implementer's own worktree default is refused even when the caller names no
/// isolation.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn plan_mode_refuses_a_builtin_worktree_role_before_creating_one() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [{ "role": "implementer", "prompt": "x" }] }),
            ),
            5,
        )),
        Reply::sse(chunked(text_stream("understood"), 4)),
    ])
    .await;

    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "delegate", "--mode", "plan", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let results = events_of(&events, "tool_result");
    let failed = results
        .iter()
        .find(|result| result["event"]["call_id"] == json!("call-spawn"))
        .expect("a result");
    let content = failed["event"]["content"].as_str().expect("content");

    assert_eq!(failed["event"]["status"], json!("denied"), "{failed}");
    assert!(content.contains("plan mode"), "{content}");
    assert!(content.contains("isolation \"shared\""), "{content}");
    assert!(
        events_of(&events, "agent_spawned").is_empty(),
        "nothing started"
    );
}

/// An explicit isolation wins over the role's default, so `shared` is a way to
/// run a worktree role in plan mode instead of being overridden by it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_explicit_shared_isolation_overrides_the_builtin_worktree_role() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({
                    "agents": [
                        { "role": "implementer", "prompt": "inspect only", "isolation": "shared" }
                    ]
                }),
            ),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("inspected"), 4)).for_child_agent(),
        Reply::sse(chunked(
            tool_stream("call-wait", "agent_wait", &json!({})),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("done"), 4)).for_parent(),
    ])
    .await;

    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "delegate", "--mode", "plan", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let spawned = events_of(&events, "agent_spawned");

    assert_eq!(spawned.len(), 1, "the explicit shared isolation started it");
    assert_eq!(spawned[0]["event"]["isolation"], json!("shared"));
    assert_eq!(spawned[0]["event"]["worktree"], json!(null));
}

/// A built-in specialist reaches the child as documented: its own prompt block
/// and exactly its reading tools.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_builtin_researcher_reaches_the_child_with_its_prompt_and_tools() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [{ "role": "researcher", "prompt": "map the parser" }] }),
            ),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("mapped it"), 4)).for_child_agent(),
        Reply::sse(chunked(
            tool_stream("call-wait", "agent_wait", &json!({})),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("done"), 4)).for_parent(),
    ])
    .await;

    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "delegate", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let child_request = server
        .requests()
        .into_iter()
        .find(|request| {
            request.body["messages"][0]["content"]
                .as_str()
                .is_some_and(|prompt| prompt.contains("<subagent"))
        })
        .expect("a child request");
    let system = child_request.body["messages"][0]["content"]
        .as_str()
        .expect("the system prompt");
    let role_block = system
        .split_once("<role name=\"researcher\">")
        .and_then(|(_, rest)| rest.split_once("</role>"))
        .map(|(block, _)| block)
        .expect("the child carries the researcher prompt");

    assert!(
        role_block.contains("Do not modify sources"),
        "the built-in prompt reaches the child: {role_block}"
    );

    let mut tools = child_request.body["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .map(str::to_owned)
        .collect::<Vec<_>>();

    tools.sort_unstable();

    assert_eq!(
        tools,
        ["bash", "codemode", "read_file", "recall", "skill"]
            .map(str::to_owned)
            .to_vec(),
        "a researcher reads and runs checks but cannot edit sources"
    );
}

/// What a child is offered is its role's tools after the spawn entry's list:
/// an omitted list keeps the role's tools, `[]` removes them all, and a signed
/// entry edits them. Codemode is offered alongside eligible targets.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_spawn_tools_list_resolves_against_the_roles_tools() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [
                    { "prompt": "inherit the role list", "role": "reader" },
                    { "prompt": "hold no tools", "role": "reader", "tools": [] },
                    { "prompt": "edit the role list", "role": "reader", "tools": ["-bash"] }
                ] }),
            ),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(
            tool_stream("call-wait", "agent_wait", &json!({})),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("inherited"), 4)).for_child_agent(),
        Reply::sse(chunked(text_stream("none"), 4)).for_child_agent(),
        Reply::sse(chunked(text_stream("edited"), 4)).for_child_agent(),
        Reply::sse(chunked(text_stream("done"), 4)).for_parent(),
    ])
    .await;

    let project = Project::with_config(
        &server,
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n\n[agents.roles.reader]\ntools = \
         [\"read_file\", \"bash\"]\n",
    );

    let output = project
        .command()
        .args(["run", "delegate to the readers", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The child ids are in the system prompt, so the offered schema of each
    // spawn entry can be attributed to the entry that asked for it.
    let mut offered = std::collections::BTreeMap::new();

    for request in server.requests() {
        let system = request.body["messages"][0]["content"]
            .as_str()
            .unwrap_or_default();

        let Some(agent) = ["a1", "a2", "a3"]
            .into_iter()
            .find(|agent| system.contains(&format!("<subagent agent=\"{agent}\"")))
        else {
            continue;
        };

        let tools = request
            .body
            .get("tools")
            .and_then(serde_json::Value::as_array)
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        offered.insert(agent, tools);
    }

    assert_eq!(
        offered.get("a1"),
        Some(
            &["bash", "codemode", "read_file"]
                .map(str::to_owned)
                .to_vec()
        ),
        "an omitted list keeps the role's tools: {offered:?}"
    );
    assert_eq!(
        offered.get("a2"),
        Some(&Vec::new()),
        "an empty list is a child with no tools: {offered:?}"
    );
    assert_eq!(
        offered.get("a3"),
        Some(&["codemode", "read_file"].map(str::to_owned).to_vec()),
        "a signed entry edits the role's tools: {offered:?}"
    );
}

/// A spawn entry cannot add back a tool the parent's configuration withheld.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_spawn_tools_edit_cannot_readd_a_disabled_tool() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "try to get bash", "tools": ["+bash"] }] }),
            ),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(
            tool_stream("call-wait", "agent_wait", &json!({})),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("no shell for me"), 4)).for_child_agent(),
        Reply::sse(chunked(text_stream("done"), 4)).for_parent(),
    ])
    .await;

    let project = Project::with_config(
        &server,
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n\n[tools]\ndisabled = [\"bash\"]\n",
    );

    let output = project
        .command()
        .args(["run", "delegate", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let child_request = server
        .requests()
        .into_iter()
        .find(|request| {
            request.body["messages"][0]["content"]
                .as_str()
                .is_some_and(|prompt| prompt.contains("<subagent"))
        })
        .expect("a child request");
    let tools = child_request
        .body
        .get("tools")
        .and_then(serde_json::Value::as_array)
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool["function"]["name"].as_str())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    assert!(
        !tools.contains(&"bash"),
        "a tools edit re-added the tool the parent withheld: {tools:?}"
    );
    assert!(
        tools.contains(&"read_file"),
        "the rest of the parent's tools survive: {tools:?}"
    );
}

/// A role that names a task tool must actually receive it.
///
/// The child's tool set is its role list intersected with the parent's registry,
/// so the runtime has to be built after the `task_*` tools are registered; a
/// snapshot taken before them admits the role silently and yields nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_role_that_names_a_task_tool_receives_it() {
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "look at the board", "role": "planner" }] }),
            ),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("the child saw the board"), 4)).for_child_agent(),
        Reply::sse(chunked(text_stream("done"), 4))
            .for_parent()
            .with_gate(gate.clone()),
    ])
    .await;

    let project = Project::with_config(
        &server,
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n\n[agents.roles.planner]\ntools = \
         [\"task_list\"]\n",
    );

    // Hold the parent's final reply until the child has actually sent its
    // request. Without this, a loaded scheduler can let the parent finish and
    // pause the child before the child's first request ever leaves.
    let run = std::thread::spawn(move || {
        project
            .command()
            .args(["run", "delegate to the planner", "--format", "json"])
            .output()
            .expect("run dx")
    });
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut child_request = None;

    while child_request.is_none() && tokio::time::Instant::now() < deadline {
        child_request = server.requests().into_iter().find(|request| {
            request.body["messages"][0]["content"]
                .as_str()
                .is_some_and(|prompt| prompt.contains("<subagent"))
        });

        if child_request.is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    let request_count = server.requests().len();

    gate.notify_one();

    let output = run.join().expect("dx run thread");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let child_request = child_request
        .unwrap_or_else(|| panic!("the child never made a request: {request_count} requests"));

    let tools = child_request.body["tools"]
        .as_array()
        .expect("the child request carries tools");

    assert!(
        tools
            .iter()
            .any(|tool| tool["function"]["name"] == json!("task_list")),
        "the role named task_list but the child did not receive it: {tools:?}"
    );
}

/// A member that was still working when its session ended is paused, recorded,
/// and never replayed.
///
/// The provider reply of the child is gated, so the child cannot finish before
/// the root turn does. The headless end then pauses it: the record lands in the
/// journal the member belonged to, and the resumed run makes no request for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupted_member_resumes_paused_and_is_never_replayed() {
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "run the long job" }] }),
            ),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("CHILD-NEVER-REPORTED"), 4))
            .with_gate(std::sync::Arc::clone(&gate))
            .for_child_agent(),
        Reply::sse(chunked(text_stream("started, and I am not waiting"), 4))
            .with_delay(std::time::Duration::from_millis(300))
            .for_parent(),
    ])
    .await;

    let mut project = Project::new(&server);
    let output = project
        .command()
        .args(["run", "start the job", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The child did start a request; the gate is what keeps it from reporting.
    assert!(
        server
            .requests()
            .iter()
            .any(|request| request.body["messages"][0]["content"]
                .as_str()
                .is_some_and(|prompt| prompt.contains("<subagent"))),
        "the child never sent a request: {:?}",
        server.requests().len()
    );

    let events = json_lines(&output.stdout);

    assert!(
        events_of(&events, "warning")
            .iter()
            .any(|event| event["event"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("paused 1 child agent")),
        "{:?}",
        events_of(&events, "warning")
    );

    let id = session_id(&project);
    let journal_path = project
        .state()
        .join("sessions")
        .join(&id)
        .join("journal.jsonl");
    let journal = std::fs::read_to_string(&journal_path).expect("root journal");

    assert!(
        journal.contains(r#""kind":"member_added""#),
        "the roster does not record the member: {journal}"
    );
    assert!(
        journal.contains(r#""kind":"member_state""#) && journal.contains(r#""status":"paused""#),
        "the interruption is not recorded: {journal}"
    );

    let before = journal.clone();

    // A fresh process resumes the session. Nothing may run on the member's
    // behalf: no request is made for it, and the pause is still the last word.
    let resumed_server = FakeServer::start(vec![Reply::sse(chunked(
        text_stream("resumed without the member"),
        4,
    ))])
    .await;

    project.base_url = resumed_server.base_url();

    let output = project
        .command()
        .args(["run", "--resume", &id, "carry on", "--format", "json"])
        .output()
        .expect("resume");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let child_requests = resumed_server
        .requests()
        .into_iter()
        .filter(|request| {
            request.body["messages"][0]["content"]
                .as_str()
                .is_some_and(|prompt| prompt.contains("<subagent"))
        })
        .count();

    assert_eq!(
        child_requests, 0,
        "the interrupted member's turn was replayed on resume"
    );

    let resumed = json_lines(&output.stdout);

    assert!(
        events_of(&resumed, "warning")
            .iter()
            .any(|event| event["event"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("was interrupted; the outcome of its last turn is unknown")),
        "{:?}",
        events_of(&resumed, "warning")
    );

    let after = std::fs::read_to_string(&journal_path).expect("root journal");
    let resumed_records = &after[before.len()..];

    assert!(
        !resumed_records.contains(r#""kind":"member_state""#),
        "a restored member was started without being woken: {resumed_records}"
    );
    assert!(
        !resumed_records.contains(r#""kind":"agent_finished""#),
        "a restored member reported a turn it never ran: {resumed_records}"
    );
}

/// A member that finished its turn sleeps, reports once, and can be woken.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_member_sleeps_and_reports_once() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "count the files" }] }),
            ),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("TURN-ONE-REPORT"), 4)).for_child_agent(),
        Reply::sse(chunked(
            tool_stream("call-wait", "agent_wait", &json!({})),
            6,
        ))
        .for_parent(),
        Reply::sse(chunked(
            tool_stream("call-status", "agent_status", &json!({})),
            6,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("the child counted the files"), 5)),
    ])
    .await;

    let project = Project::new(&server);
    let output = project
        .command()
        .args(["run", "delegate this", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let states = events_of(&events, "member_state")
        .iter()
        .filter_map(|event| event["event"]["status"].as_str().map(str::to_owned))
        .collect::<Vec<_>>();

    assert_eq!(
        states,
        ["working", "sleeping"],
        "one turn takes the member from working to sleeping"
    );

    let finished = events_of(&events, "agent_finished");

    assert_eq!(finished.len(), 1, "one turn, one report");
    assert_eq!(finished[0]["event"]["status"], json!("sleeping"));
    assert_eq!(finished[0]["event"]["summary"], json!("TURN-ONE-REPORT"));

    // agent_status shows the new state word rather than the old one.
    let status = events_of(&events, "tool_result")
        .into_iter()
        .find(|event| event["event"]["call_id"] == json!("call-status"))
        .expect("agent_status ran");

    assert!(
        status["event"]["content"]
            .as_str()
            .expect("content")
            .contains("a1 sleeping general"),
        "{}",
        status["event"]["content"]
    );

    // The report reaches the parent exactly once: through agent_wait's answer,
    // and not a second time as a notice.
    let last = server
        .requests()
        .into_iter()
        .last()
        .expect("a final request");
    let context = last.body["messages"].to_string();

    assert_eq!(
        context.matches("TURN-ONE-REPORT").count(),
        1,
        "the report was delivered more than once: {context}"
    );
}

/// The `tool_result` event for one scripted call.
fn tool_result<'a>(events: &'a [Value], call_id: &str) -> &'a Value {
    events
        .iter()
        .find(|event| {
            event["event"]["type"] == json!("tool_result")
                && event["event"]["call_id"] == json!(call_id)
        })
        .unwrap_or_else(|| panic!("no tool_result for {call_id}"))
}

/// The recorded request of a child's second turn: two user messages.
fn second_turn(requests: &[support::RequestRecord]) -> &support::RequestRecord {
    requests
        .iter()
        .filter(|request| {
            request.body["messages"][0]["content"]
                .as_str()
                .is_some_and(|prompt| prompt.contains("<subagent"))
        })
        .find(|request| user_texts(request).len() == 2)
        .expect("the member's second turn")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn steering_a_sleeping_member_runs_another_turn_with_its_history() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "count the files" }] }),
            ),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("TURN-ONE-REPORT"), 4)).for_child_agent(),
        Reply::sse(chunked(
            tool_stream("call-wait-one", "agent_wait", &json!({})),
            6,
        ))
        .for_parent(),
        Reply::sse(chunked(
            tool_stream(
                "call-steer",
                "agent_steer",
                &json!({ "agent": "a1", "message": "now count the tests" }),
            ),
            6,
        ))
        .for_parent(),
        Reply::sse(chunked(
            tool_stream("call-wait-two", "agent_wait", &json!({})),
            6,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("TURN-TWO-REPORT"), 4)).for_child_agent(),
        Reply::sse(chunked(text_stream("the member did both"), 5)).for_parent(),
    ])
    .await;

    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "delegate this", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let finishes = events_of(&events, "agent_finished")
        .iter()
        .filter_map(|event| event["event"]["summary"].as_str().map(str::to_owned))
        .collect::<Vec<_>>();

    assert_eq!(
        finishes,
        ["TURN-ONE-REPORT", "TURN-TWO-REPORT"],
        "the steer ran a second turn"
    );

    let steered = tool_result(&events, "call-steer");

    assert_eq!(steered["event"]["status"], json!("ok"));
    assert!(
        steered["event"]["content"]
            .as_str()
            .expect("content")
            .contains("`a1` is working on your message."),
        "{:?}",
        steered["event"]["content"]
    );

    // The second wait returns the second report, not the one it already saw.
    let second = tool_result(&events, "call-wait-two")["event"]["content"]
        .as_str()
        .expect("content")
        .to_owned();

    assert!(second.contains("TURN-TWO-REPORT"), "{second}");
    assert!(
        !second.contains("TURN-ONE-REPORT"),
        "agent_wait returned the report it had already read: {second}"
    );

    // The member kept its conversation: the first turn's input and reply are
    // still in the second request, with the steer message last.
    let requests = server.requests();
    let second = second_turn(&requests);
    let messages = second.body["messages"].as_array().expect("messages");

    assert_eq!(
        user_texts(second),
        ["count the files", "now count the tests"]
    );
    assert!(
        messages
            .iter()
            .any(|message| message["role"] == json!("assistant")
                && message["content"] == json!("TURN-ONE-REPORT")),
        "the member remembered its first turn: {messages:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn steering_a_removed_member_is_refused_and_it_makes_no_further_requests() {
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "count the files" }] }),
            ),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("ONLY-REPORT"), 4)).for_child_agent(),
        Reply::sse(chunked(
            tool_stream("call-wait", "agent_wait", &json!({ "agents": ["a1"] })),
            6,
        ))
        .for_parent(),
        Reply::sse(chunked(
            tool_stream("call-remove", "agent_remove", &json!({ "agents": ["a1"] })),
            6,
        ))
        .for_parent(),
        // A second member keeps the per-member tools offered, so the steer
        // below reaches the registry instead of being denied as unavailable.
        Reply::sse(chunked(
            tool_stream(
                "call-spawn-two",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "other work" }] }),
            ),
            6,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("SECOND-REPORT"), 4))
            .for_child_agent()
            .with_gate(std::sync::Arc::clone(&gate)),
        Reply::sse(chunked(
            tool_stream(
                "call-steer",
                "agent_steer",
                &json!({ "agent": "a1", "message": "more work" }),
            ),
            6,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("the member is gone"), 5)).for_parent(),
    ])
    .await;

    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "delegate this", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let removed = tool_result(&events, "call-remove")["event"]["content"]
        .as_str()
        .expect("content")
        .to_owned();

    assert!(removed.contains("removed a1"), "{removed}");
    assert!(
        removed.contains("Their worktrees and branches were kept."),
        "{removed}"
    );

    let refused = tool_result(&events, "call-steer");

    assert_eq!(refused["event"]["status"], json!("error"));
    assert!(
        refused["event"]["content"]
            .as_str()
            .expect("content")
            .contains("`a1` was removed; it cannot be woken"),
        "{:?}",
        refused["event"]["content"]
    );

    let first_prompt_requests = server
        .requests()
        .into_iter()
        .filter(|request| request.body["messages"][1]["content"] == json!("count the files"))
        .count();

    assert_eq!(
        first_prompt_requests, 1,
        "a removed member makes no further requests"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn setting_a_model_keeps_the_conversation_and_switches_the_next_request() {
    let server = FakeServer::start_with_models(
        vec![
            Reply::sse(chunked(
                tool_stream(
                    "call-spawn",
                    "spawn_agents",
                    &json!({ "agents": [{ "prompt": "count the files" }] }),
                ),
                5,
            ))
            .for_parent(),
            Reply::sse(chunked(text_stream("TURN-ONE-REPORT"), 4)).for_child_agent(),
            Reply::sse(chunked(
                tool_stream("call-wait-one", "agent_wait", &json!({})),
                6,
            ))
            .for_parent(),
            Reply::sse(chunked(
                tool_stream(
                    "call-model",
                    "agent_update",
                    &json!({ "agent": "a1", "model": "litellm:vendor/child" }),
                ),
                6,
            ))
            .for_parent(),
            Reply::sse(chunked(
                tool_stream(
                    "call-steer",
                    "agent_steer",
                    &json!({ "agent": "a1", "message": "count the tests" }),
                ),
                6,
            ))
            .for_parent(),
            Reply::sse(chunked(
                tool_stream("call-wait-two", "agent_wait", &json!({})),
                6,
            ))
            .for_parent(),
            Reply::sse(chunked(text_stream("TURN-TWO-REPORT"), 4)).for_child_agent(),
            Reply::sse(chunked(text_stream("the member changed model"), 5)).for_parent(),
        ],
        &selection_models(),
    )
    .await;

    let project = Project::with_config(
        &server,
        "[provider]\nmodel = \"litellm:vendor/parent\"\n\n[agent]\nreasoning_effort = \"high\"\n",
    );

    let output = project
        .command()
        .args(["run", "delegate this", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let content = tool_result(&events, "call-model")["event"]["content"]
        .as_str()
        .expect("content")
        .to_owned();

    assert!(
        content.contains(
            "will use `litellm:vendor/child` with reasoning effort `high` from its next turn; \
             its conversation is kept."
        ),
        "{content}"
    );

    let requests = server.requests();
    let child = |request: &&support::RequestRecord| {
        request.body["messages"][0]["content"]
            .as_str()
            .is_some_and(|prompt| prompt.contains("<subagent"))
    };
    let second = requests
        .iter()
        .filter(child)
        .find(|request| user_texts(request).len() == 2)
        .expect("the member's second turn");

    assert_eq!(second.body["model"], json!("vendor/child"));
    assert_eq!(second.body["reasoning_effort"], json!("high"));
    assert!(second.body.get("reasoning").is_none(), "{:?}", second.body);
    assert_eq!(user_texts(second), ["count the files", "count the tests"]);
    assert!(
        second.body["messages"]
            .to_string()
            .contains("TURN-ONE-REPORT"),
        "the member kept its conversation: {}",
        second.body["messages"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_model_change_refuses_an_unauthenticated_route_an_unsupported_effort_and_working_member()
{
    let child_gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let server = FakeServer::start_with_models(
        vec![
            Reply::sse(chunked(
                tool_stream(
                    "call-spawn",
                    "spawn_agents",
                    &json!({ "agents": [{ "prompt": "count the files" }] }),
                ),
                5,
            ))
            .for_parent(),
            Reply::sse(chunked(text_stream("LATE-REPORT"), 4))
                .for_child_agent()
                .with_gate(std::sync::Arc::clone(&child_gate)),
            Reply::sse(chunked(
                tool_stream(
                    "call-route",
                    "agent_update",
                    &json!({ "agent": "a1", "model": "opencode-go:vendor/child" }),
                ),
                6,
            ))
            .for_parent(),
            Reply::sse(chunked(
                tool_stream(
                    "call-effort",
                    "agent_update",
                    &json!({ "agent": "a1", "reasoning_effort": "minimal" }),
                ),
                6,
            ))
            .for_parent(),
            Reply::sse(chunked(
                tool_stream(
                    "call-narrow",
                    "agent_update",
                    &json!({ "agent": "a1", "model": "litellm:vendor/narrow" }),
                ),
                6,
            ))
            .for_parent(),
            Reply::sse(chunked(
                tool_stream(
                    "call-working",
                    "agent_update",
                    &json!({ "agent": "a1", "model": "litellm:vendor/child" }),
                ),
                6,
            ))
            .for_parent(),
            Reply::sse(chunked(text_stream("the model was refused"), 5)).for_parent(),
        ],
        &selection_models(),
    )
    .await;

    let project = Project::with_config(
        &server,
        "[provider]\nmodel = \"litellm:vendor/parent\"\n\n[agent]\nreasoning_effort = \"high\"\n",
    );

    let output = project
        .command()
        .args(["run", "delegate this", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    // (call, a fragment of the refusal)
    let cases = [
        (
            "call-route",
            "needs a credential for opencode-go; run `dx login opencode-go` or `/login opencode-go` \
             first",
        ),
        ("call-effort", "does not offer reasoning effort `minimal`"),
        (
            "call-narrow",
            "does not offer reasoning effort `high`; it offers default, low (inherited from the \
             member's current setting; name a reasoning_effort this model offers)",
        ),
        (
            "call-working",
            "is working; its model can change while it is sleeping or paused",
        ),
    ];

    for (call, fragment) in cases {
        let result = tool_result(&events, call);

        assert_eq!(result["event"]["status"], json!("error"), "{call}");
        assert!(
            result["event"]["content"]
                .as_str()
                .expect("content")
                .contains(fragment),
            "{call}: {:?}",
            result["event"]["content"]
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_named_group_spawns_numbered_members_that_queue_and_are_removed_together() {
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "work", "name": "worker", "count": 2 }] }),
            ),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("FIRST-REPORT"), 4))
            .for_child_agent()
            .with_gate(std::sync::Arc::clone(&gate)),
        Reply::sse(chunked(text_stream("SECOND-REPORT"), 4))
            .for_child_agent()
            .with_gate(std::sync::Arc::clone(&gate)),
        Reply::sse(chunked(
            tool_stream("call-status", "agent_status", &json!({})),
            6,
        ))
        .for_parent(),
        Reply::sse(chunked(
            tool_stream(
                "call-remove",
                "agent_remove",
                &json!({ "agents": ["worker"] }),
            ),
            6,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("the group is gone"), 5)).for_parent(),
    ])
    .await;

    let project = Project::with_config(
        &server,
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n\n[agents]\nmax_concurrent = 1\n",
    );

    let output = project
        .command()
        .args(["run", "delegate this", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let spawned = tool_result(&events, "call-spawn")["event"]["content"]
        .as_str()
        .expect("content")
        .to_owned();

    assert!(spawned.contains("a1 @worker-1 started"), "{spawned}");
    assert!(
        spawned.contains("a2 @worker-2 started") && spawned.contains(", queued"),
        "the member beyond the cap says it is queued: {spawned}"
    );

    let status = tool_result(&events, "call-status")["event"]["content"]
        .as_str()
        .expect("content")
        .to_owned();

    assert!(
        status.contains("a2 @worker-2 sleeping (queued) general"),
        "{status}"
    );

    let removed = tool_result(&events, "call-remove")["event"]["content"]
        .as_str()
        .expect("content")
        .to_owned();

    assert!(
        removed.contains("removed a1 (worker-1), a2 (worker-2)"),
        "{removed}"
    );

    let removals = events_of(&events, "member_removed");

    assert_eq!(removals.len(), 2, "the whole group was removed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_taken_member_name_is_refused_before_anything_starts() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-spawn",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "work", "name": "worker", "count": 2 }] }),
            ),
            5,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("FIRST-REPORT"), 4)).for_child_agent(),
        Reply::sse(chunked(text_stream("SECOND-REPORT"), 4)).for_child_agent(),
        Reply::sse(chunked(
            tool_stream(
                "call-duplicate",
                "spawn_agents",
                &json!({ "agents": [{ "prompt": "more work", "name": "worker-1" }] }),
            ),
            6,
        ))
        .for_parent(),
        Reply::sse(chunked(text_stream("the name was refused"), 5)).for_parent(),
    ])
    .await;

    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "delegate this", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let refused = tool_result(&events, "call-duplicate");

    assert_eq!(refused["event"]["status"], json!("error"));
    assert!(
        refused["event"]["content"]
            .as_str()
            .expect("content")
            .contains("`worker-1` is already an address in this session"),
        "{:?}",
        refused["event"]["content"]
    );
    assert_eq!(
        events_of(&events, "agent_spawned").len(),
        2,
        "a refused spawn starts nothing"
    );
}

/// Every tool the model is offered reads as a label, not as its raw id.
///
/// The labels are a hand-written table in the terminal frontend, so nothing
/// else fails when a tool joins the registry without one. This checks the tool
/// metadata the binary actually sends to a provider.
#[cfg(feature = "tui")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_tool_offered_to_the_model_has_a_human_label() {
    let server = FakeServer::start(vec![Reply::sse(chunked(text_stream("done"), 4))]).await;
    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "hello", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let request = server
        .requests()
        .into_iter()
        .find(|request| request.body.get("tools").is_some())
        .expect("a provider request with tool metadata");
    let tools = request.body["tools"]
        .as_array()
        .expect("tools array in request body");
    let offered = tools
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    assert!(
        !offered.is_empty(),
        "the provider request carried tool metadata"
    );

    // Availability hides process, member, board, and land tools until a run
    // uses them; the tool metadata constants cover those catalogued names too.
    let mut names = offered;
    names.extend(
        dx_tools::BUILTIN_TOOL_NAMES
            .iter()
            .map(|name| (*name).to_owned()),
    );
    names.extend(
        dx_core::ALWAYS_EXCLUDED_CHILD_TOOLS
            .iter()
            .map(|name| (*name).to_owned()),
    );
    names.extend(
        [
            "recall",
            "task_create",
            "task_update",
            "task_list",
            "board_post",
            "board_read",
            "swarm_land",
        ]
        .into_iter()
        .map(str::to_owned),
    );
    names.sort_unstable();
    names.dedup();

    assert!(names.len() >= 24, "the registry lost tools: {names:?}");

    for name in &names {
        assert!(
            dx_tui::state::friendly_tool_name(name) != name.as_str(),
            "{name} renders as its raw id in a card header"
        );
    }
}
