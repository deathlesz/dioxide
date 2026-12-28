#[cfg(any(feature = "tui", feature = "headless"))]
mod support;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use assert_cmd::Command;
use serde_json::{Value, json};
#[cfg(any(feature = "tui", feature = "headless"))]
use support::{FakeServer, Reply, text_stream};
use tempfile::TempDir;

struct Fixture {
    project: TempDir,
    home: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let project = TempDir::new().expect("project dir");
        let home = TempDir::new().expect("home dir");

        Self { project, home }
    }

    #[cfg(any(feature = "tui", feature = "headless"))]
    fn with_config() -> Self {
        let fixture = Self::new();
        let config = fixture.project.path().join(".dx");

        std::fs::create_dir_all(&config).expect("config dir");
        std::fs::write(
            config.join("config.toml"),
            "[provider]\nmodel = \"litellm:vendor/test-model\"\n[ui]\nnotifications = false\n",
        )
        .expect("write config");

        fixture
    }

    fn state(&self) -> PathBuf {
        self.home.path().join("state/dx")
    }

    fn sessions(&self) -> PathBuf {
        self.state().join("sessions")
    }

    fn session_dir(&self, id: &str) -> PathBuf {
        self.sessions().join(id)
    }

    fn raw_command(&self) -> std::process::Command {
        let mut command = std::process::Command::new(assert_cmd::cargo::cargo_bin("dx"));

        command
            .current_dir(self.project.path())
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join("config"))
            .env("XDG_STATE_HOME", self.home.path().join("state"))
            .env("XDG_CACHE_HOME", self.home.path().join("cache"))
            .env("XDG_CONFIG_DIRS", self.home.path().join("xdg"))
            .env_remove("LITELLM_API_KEY")
            .env_remove("LITELLM_BASE_URL")
            .env_remove("OPENROUTER_API_KEY")
            .env_remove("OPENCODE_GO_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .env_remove("DX_MODEL")
            .env_remove("DX_MODE")
            .env_remove("DX_LIVE_TESTS")
            .env("DX_LOG", "off");

        for variable in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "NO_PROXY",
            "no_proxy",
        ] {
            command.env_remove(variable);
        }

        command
    }

    fn command(&self) -> Command {
        Command::from_std(self.raw_command())
    }

    fn write_session(&self, id: &str, at: u64, messages: &[(&str, &str)]) {
        self.write_journal_at(&self.session_dir(id), id, at, messages);
    }

    fn write_journal_at(&self, dir: &Path, id: &str, at: u64, messages: &[(&str, &str)]) {
        std::fs::create_dir_all(dir).expect("session dir");

        let root = self
            .project
            .path()
            .canonicalize()
            .unwrap_or_else(|_| self.project.path().to_path_buf());
        let mut lines = vec![
            json!({
                "v": 1,
                "at": at,
                "kind": "header",
                "session_id": id,
                "project_root": root.display().to_string(),
                "created_at": at,
                "model": "litellm:vendor/test-model",
                "mode": "coding",
            })
            .to_string(),
        ];

        for (offset, (role, text)) in messages.iter().enumerate() {
            lines.push(
                json!({
                    "v": 1,
                    "at": at + 1 + offset as u64,
                    "kind": "message",
                    "message": {
                        "role": role,
                        "content": [{ "kind": "text", "text": text }],
                    },
                })
                .to_string(),
            );
        }

        std::fs::write(dir.join("journal.jsonl"), format!("{}\n", lines.join("\n")))
            .expect("journal");
    }

    fn session_exists(&self, id: &str) -> bool {
        self.session_dir(id).exists()
    }
}

fn stdout(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn pty_builder(
    fixture: &Fixture,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> portable_pty::CommandBuilder {
    use portable_pty::CommandBuilder;

    let mut builder = CommandBuilder::new(assert_cmd::cargo::cargo_bin("dx"));
    for arg in args {
        builder.arg(arg);
    }
    builder.cwd(fixture.project.path());
    for (key, value) in [
        ("HOME", fixture.home.path().display().to_string()),
        (
            "XDG_CONFIG_HOME",
            fixture.home.path().join("config").display().to_string(),
        ),
        (
            "XDG_STATE_HOME",
            fixture.home.path().join("state").display().to_string(),
        ),
        (
            "XDG_CACHE_HOME",
            fixture.home.path().join("cache").display().to_string(),
        ),
        (
            "XDG_CONFIG_DIRS",
            fixture.home.path().join("xdg").display().to_string(),
        ),
        ("DX_LOG", "off".to_owned()),
        ("TERM", "xterm-256color".to_owned()),
        ("DX_IMAGE_PROTOCOL", "halfblocks".to_owned()),
    ] {
        builder.env(key, value);
    }
    for (key, value) in extra_env {
        builder.env(key, *value);
    }
    for key in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
        "DX_MODEL",
        "DX_MODE",
        "LITELLM_API_KEY",
        "LITELLM_BASE_URL",
        "OPENROUTER_API_KEY",
        "OPENCODE_GO_API_KEY",
        "OPENAI_API_KEY",
    ] {
        builder.env_remove(key);
    }

    builder
}

fn run_pty_interaction(
    builder: portable_pty::CommandBuilder,
    until: &str,
    answer: &[u8],
) -> (bool, String) {
    use portable_pty::{PtySize, native_pty_system};
    use std::io::{Read, Write};

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 30,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open pty");
    let mut child = pair
        .slave
        .spawn_command(builder)
        .expect("spawn dx under pty");
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().expect("pty reader");
    let mut writer = pair.master.take_writer().expect("pty writer");
    let (tx, rx) = std::sync::mpsc::channel();

    std::thread::spawn(move || {
        let mut buffer = [0u8; 4096];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    if tx.send(buffer[..read].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut raw = String::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !raw.contains(until) {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("pty never printed {until:?}: {raw}");
        }
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(chunk) => raw.push_str(&String::from_utf8_lossy(&chunk)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    writer.write_all(answer).expect("write to pty");
    writer.flush().expect("flush pty");

    let exit_deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        match child.try_wait().expect("poll child") {
            Some(status) => break status,
            None if Instant::now() < exit_deadline => {
                if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(50)) {
                    raw.push_str(&String::from_utf8_lossy(&chunk));
                }
            }
            None => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("dx did not exit after answering {until:?}: {raw}");
            }
        }
    };
    while let Ok(chunk) = rx.recv_timeout(Duration::from_millis(200)) {
        raw.push_str(&String::from_utf8_lossy(&chunk));
    }

    (status.success(), raw)
}

#[test]
fn sessions_show_and_export_emit_readable_markdown_and_structured_json() {
    let fixture = Fixture::new();
    fixture.write_session(
        "session-one",
        1_700_000_000,
        &[
            ("user", "Explain the parser"),
            ("assistant", "The parser reads records in order."),
        ],
    );

    let show = fixture
        .command()
        .args(["sessions", "show", "session-one"])
        .assert()
        .success();
    let show_out = stdout(&show.get_output().stdout);
    let show_err = stdout(&show.get_output().stderr);
    assert!(show_out.contains("Explain the parser"), "{show_out}");
    assert!(
        show_out.contains("The parser reads records in order."),
        "{show_out}"
    );
    assert!(show_err.contains("sensitive"), "{show_err}");

    let show_json = fixture
        .command()
        .args(["sessions", "show", "session-one", "--json"])
        .assert()
        .success();
    let shown: Value = serde_json::from_slice(&show_json.get_output().stdout).expect("show json");
    let show_json_err = stdout(&show_json.get_output().stderr);
    assert_eq!(shown["session"]["id"], "session-one");
    assert_eq!(shown["session"]["title"], "Explain the parser");
    assert_eq!(shown["messages"][0]["role"], "user");
    assert_eq!(shown["messages"][1]["role"], "assistant");
    assert!(show_json_err.contains("sensitive"), "{show_json_err}");

    let markdown = fixture
        .command()
        .args(["sessions", "export", "session-one"])
        .assert()
        .success();
    let markdown_out = stdout(&markdown.get_output().stdout);
    let markdown_err = stdout(&markdown.get_output().stderr);
    assert!(
        markdown_out.contains("Explain the parser"),
        "{markdown_out}"
    );
    assert!(
        markdown_out.contains("The parser reads records in order."),
        "{markdown_out}"
    );
    assert!(markdown_err.contains("sensitive"), "{markdown_err}");
    assert!(markdown_err.contains("prompts"), "{markdown_err}");
    assert!(markdown_err.contains("tool"), "{markdown_err}");
    assert!(markdown_err.contains("reasoning"), "{markdown_err}");

    for args in [
        vec!["sessions", "export", "session-one", "--format", "json"],
        vec!["sessions", "export", "session-one", "--json"],
    ] {
        let exported = fixture.command().args(&args).assert().success();
        let payload: Value =
            serde_json::from_slice(&exported.get_output().stdout).expect("export json");
        let exported_err = stdout(&exported.get_output().stderr);

        assert_eq!(payload["schema_version"], 1);
        assert_eq!(payload["session"]["id"], "session-one");
        assert_eq!(payload["session"]["model"], "litellm:vendor/test-model");
        assert_eq!(payload["session"]["mode"], "coding");
        assert_eq!(
            payload["messages"][0]["content"][0]["text"],
            "Explain the parser"
        );
        assert!(exported_err.contains("sensitive"), "{exported_err}");
    }

    // Explicit `--format` wins over the global `--json` shorthand.
    for args in [
        vec![
            "sessions",
            "export",
            "session-one",
            "--json",
            "--format",
            "markdown",
        ],
        vec![
            "sessions",
            "export",
            "session-one",
            "--format",
            "markdown",
            "--json",
        ],
    ] {
        let explicit = fixture.command().args(&args).assert().success();
        let out = stdout(&explicit.get_output().stdout);
        assert!(out.contains("## User"), "{out}");
        assert!(out.contains("Explain the parser"), "{out}");
        assert!(serde_json::from_str::<Value>(&out).is_err(), "{out}");
    }
}

#[test]
fn sessions_show_escapes_terminal_control_sequences_in_markdown() {
    let fixture = Fixture::new();
    fixture.write_session(
        "controls",
        1_700_000_000,
        &[
            ("user", "read the file"),
            ("assistant", "before \u{1b}]0;owned\u{7} after"),
        ],
    );

    let show = fixture
        .command()
        .args(["sessions", "show", "controls"])
        .assert()
        .success();
    let bytes = &show.get_output().stdout;

    assert!(!bytes.contains(&0x1b), "raw ESC reached stdout");
    assert!(!bytes.contains(&0x07), "raw BEL reached stdout");
    let out = stdout(bytes);
    assert!(out.contains("\\x1B]0;owned\\x07"), "{out}");
    assert!(out.contains("before") && out.contains("after"), "{out}");
}

#[test]
fn sessions_commands_reject_path_traversal_and_symlinked_session_directories() {
    let fixture = Fixture::new();
    let victim = fixture.home.path().join("victim");

    std::fs::create_dir_all(&victim).expect("victim dir");
    std::fs::write(victim.join("keep.txt"), "keep").expect("victim file");

    for args in [
        vec!["sessions", "show", "../victim"],
        vec!["sessions", "export", "../victim"],
        vec!["sessions", "delete", "../victim", "--yes"],
    ] {
        let outcome = fixture.command().args(&args).assert().failure();
        let stderr = stdout(&outcome.get_output().stderr);
        assert!(stderr.contains("invalid session id"), "{stderr}");
    }

    assert!(victim.join("keep.txt").exists(), "traversal deleted data");

    // A symlinked session directory pointing elsewhere is rejected and never
    // removed by delete.
    std::fs::create_dir_all(fixture.sessions()).expect("sessions dir");
    std::os::unix::fs::symlink(&victim, fixture.session_dir("linked")).expect("symlink dir");
    fixture.write_session("other", 1_700_000_000, &[("user", "hello")]);

    for args in [
        vec!["sessions", "show", "linked"],
        vec!["sessions", "export", "linked"],
        vec!["sessions", "delete", "linked", "--yes"],
    ] {
        fixture.command().args(&args).assert().failure();
    }

    assert!(
        victim.join("keep.txt").exists(),
        "delete followed a symlinked session directory"
    );
}

#[test]
fn sessions_delete_and_prune_require_confirmation_and_remove_only_selected_sessions() {
    let fixture = Fixture::new();
    let fresh_at = now_seconds();

    fixture.write_session("old", 1_000, &[("user", "old prompt")]);
    fixture.write_session("fresh", fresh_at, &[("user", "fresh prompt")]);

    let refused = fixture
        .command()
        .args(["sessions", "delete", "old"])
        .write_stdin("")
        .assert()
        .failure();
    let stderr = stdout(&refused.get_output().stderr);
    assert!(stderr.contains("--yes"), "{stderr}");
    assert!(
        fixture.session_exists("old"),
        "delete ran without confirmation"
    );

    let pruned_refusal = fixture
        .command()
        .args(["sessions", "prune", "--older-than", "1"])
        .write_stdin("")
        .assert()
        .failure();
    let stderr = stdout(&pruned_refusal.get_output().stderr);
    assert!(stderr.contains("--yes"), "{stderr}");
    assert!(
        fixture.session_exists("old"),
        "prune ran without confirmation"
    );

    let deleted = fixture
        .command()
        .args(["sessions", "delete", "old", "--yes"])
        .assert()
        .success();
    assert!(stdout(&deleted.get_output().stdout).contains("deleted session old"));
    assert!(!fixture.session_exists("old"));
    assert!(fixture.session_exists("fresh"));

    // Deleting again reports a missing session and fails.
    let missing = fixture
        .command()
        .args(["sessions", "delete", "old", "--yes"])
        .assert()
        .failure();
    assert!(stdout(&missing.get_output().stderr).contains("does not exist"));

    fixture.write_session("stale", 1_000, &[("user", "stale prompt")]);
    fixture.write_session("empty", 1_000, &[]);
    fixture.write_session("attachments", 1_000, &[]);
    let attachment = fixture
        .session_dir("attachments")
        .join("attachments/image.png");
    std::fs::create_dir_all(attachment.parent().unwrap()).unwrap();
    std::fs::write(&attachment, b"saved image").unwrap();

    let pruned = fixture
        .command()
        .args(["sessions", "prune", "--older-than", "1", "--yes"])
        .assert()
        .success();
    let out = stdout(&pruned.get_output().stdout);
    assert!(out.contains("pruned 1"), "{out}");
    assert!(!fixture.session_exists("stale"));
    assert!(fixture.session_exists("empty"));
    assert!(attachment.exists());
    assert!(fixture.session_exists("fresh"));
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sessions_delete_refuses_active_sessions() {
    let fixture = Fixture::with_config();
    fixture.write_session(
        "active",
        1_000,
        &[("user", "start work"), ("assistant", "working")],
    );

    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let server = FakeServer::start(vec![
        Reply::body(text_stream("finished")).with_gate(std::sync::Arc::clone(&gate)),
    ])
    .await;

    let mut active = fixture.raw_command();
    active
        .env("LITELLM_API_KEY", "test-key")
        .env("LITELLM_BASE_URL", server.base_url())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .args([
            "--resume",
            "active",
            "--model",
            "litellm:vendor/test-model",
            "run",
            "keep working",
        ]);
    let mut child = active.spawn().expect("spawn active headless run");

    let deadline = Instant::now() + Duration::from_secs(20);
    while server.requests().is_empty() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("active run never reached provider");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let delete = fixture
        .command()
        .args(["sessions", "delete", "active", "--yes"])
        .assert()
        .failure();
    let stderr = stdout(&delete.get_output().stderr);
    assert!(stderr.contains("active"), "{stderr}");
    assert!(fixture.session_exists("active"));

    gate.notify_waiters();
    let exit_deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        match child.try_wait().expect("poll active child") {
            Some(status) => break status,
            None if Instant::now() < exit_deadline => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            None => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("active headless run did not exit after release");
            }
        }
    };
    assert!(status.success(), "active headless run failed: {status}");
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_resumes_the_latest_session_and_headless_prints_no_resume_hint() {
    let fixture = Fixture::new();
    fixture.write_session(
        "session-old",
        1_000,
        &[("user", "old prompt text"), ("assistant", "old reply")],
    );
    fixture.write_session(
        "session-new",
        2_000,
        &[
            ("user", "newest prompt text"),
            ("assistant", "newest reply"),
        ],
    );

    let server = FakeServer::start(vec![Reply::body(text_stream("continued reply"))]).await;
    let mut command = fixture.raw_command();
    command
        .env("LITELLM_API_KEY", "test-key")
        .env("LITELLM_BASE_URL", server.base_url())
        .args([
            "--continue",
            "--model",
            "litellm:vendor/test-model",
            "run",
            "follow up",
        ]);
    let output = command.output().expect("run dx --continue");
    let out = stdout(&output.stdout);
    let err = stdout(&output.stderr);

    assert!(output.status.success(), "stderr: {err}\nstdout: {out}");
    assert!(out.contains("continued reply"), "{out}");
    assert!(
        !out.contains("--resume") && !err.contains("--resume"),
        "headless stdout/stderr must stay script-clean: stdout={out} stderr={err}"
    );

    let requests = server.requests();
    assert!(!requests.is_empty(), "no provider request was made");
    let body = requests[0].body.to_string();
    assert!(body.contains("newest prompt text"), "{body}");
    assert!(body.contains("newest reply"), "{body}");
    assert!(
        !body.contains("old prompt text"),
        "resumed the wrong session: {body}"
    );
}

#[cfg(feature = "headless")]
#[test]
fn continue_without_saved_sessions_is_rejected() {
    let fixture = Fixture::new();
    let victim = fixture.home.path().join("linked-victim");
    fixture.write_journal_at(&victim, "linked", 1_000, &[("user", "linked prompt")]);
    std::fs::create_dir_all(fixture.sessions()).expect("sessions dir");
    std::os::unix::fs::symlink(&victim, fixture.session_dir("linked")).expect("symlink dir");

    let no_sessions = fixture
        .command()
        .args([
            "--continue",
            "--model",
            "litellm:vendor/test-model",
            "run",
            "hello",
        ])
        .output()
        .expect("run dx --continue");
    assert_eq!(no_sessions.status.code(), Some(1));
    let stderr = stdout(&no_sessions.stderr);
    assert!(stderr.contains("no saved sessions to continue"), "{stderr}");
}

#[cfg(feature = "headless")]
#[test]
fn continue_conflicts_with_resume_across_run() {
    let fixture = Fixture::new();
    fixture.write_session("recent", 1, &[("user", "prompt")]);

    for args in [
        ["--continue", "run", "--resume", "recent", "hello"],
        ["--resume", "recent", "run", "--continue", "hello"],
        ["--continue", "--resume", "recent", "run", "hello"],
    ] {
        let conflict = fixture.command().args(args).assert().code(2);
        let stderr = stdout(&conflict.get_output().stderr);
        assert!(stderr.contains("cannot be used with"), "{stderr}");
    }
}

#[cfg(feature = "headless")]
#[test]
fn continue_uses_active_messages_beyond_the_picker_preview() {
    use std::io::Write;

    let fixture = Fixture::new();
    fixture.write_session("small", 9, &[("user", "other")]);
    let small = fixture.session_dir("small").join("journal.jsonl");
    let journal = std::fs::read_to_string(&small).unwrap();
    std::fs::write(small, journal.replace("litellm:", "openrouter:")).unwrap();

    fixture.write_session(
        "large",
        0,
        &[("user", "first"), ("assistant", &"x".repeat(4_200_000))],
    );
    let mut large = std::fs::OpenOptions::new()
        .append(true)
        .open(fixture.session_dir("large").join("journal.jsonl"))
        .unwrap();
    let message = json!({
        "v": 1, "at": 30, "kind": "message",
        "message": {"role": "user", "content": [{"kind": "text", "text": "second"}]}
    });
    let rewind = json!({
        "v": 1, "at": 31, "kind": "rewind", "user_index": 1,
        "keep_messages": 2, "keep_conversation": 2, "prompt": "second"
    });

    for (record, route) in [(message, "LiteLLM"), (rewind, "OpenRouter")] {
        writeln!(large, "{record}").unwrap();
        let result = fixture
            .command()
            .args(["--continue", "run", "hello"])
            .assert()
            .code(2);
        let stderr = stdout(&result.get_output().stderr);
        assert!(
            stderr.contains(&format!("{route} credentials are missing")),
            "{stderr}"
        );
    }
}

#[test]
fn sessions_list_show_delete_and_prune_ignore_unsafe_session_storage() {
    let fixture = Fixture::new();
    let linked_dir = fixture.home.path().join("linked-dir-victim");
    fixture.write_journal_at(
        &linked_dir,
        "linked-dir",
        1_000,
        &[("user", "linked dir prompt")],
    );
    let journal_link = fixture.home.path().join("linked-journal-victim");
    fixture.write_journal_at(
        &journal_link,
        "linked-journal",
        1_000,
        &[("user", "linked journal prompt")],
    );

    std::fs::create_dir_all(fixture.sessions()).expect("sessions dir");
    std::os::unix::fs::symlink(&linked_dir, fixture.session_dir("linked-dir"))
        .expect("symlink session dir");
    std::fs::create_dir_all(fixture.session_dir("linked-journal")).expect("session dir");
    std::os::unix::fs::symlink(
        journal_link.join("journal.jsonl"),
        fixture.session_dir("linked-journal").join("journal.jsonl"),
    )
    .expect("symlink journal");
    std::fs::create_dir_all(fixture.session_dir("dir-journal").join("journal.jsonl"))
        .expect("directory journal");
    fixture.write_session("safe", now_seconds(), &[("user", "safe prompt")]);

    let listed = fixture
        .command()
        .args(["sessions", "--json"])
        .assert()
        .success();
    let rows: Value = serde_json::from_slice(&listed.get_output().stdout).expect("listing json");
    let ids: Vec<&str> = rows
        .as_array()
        .expect("listing array")
        .iter()
        .map(|row| row["id"].as_str().expect("id"))
        .collect();
    assert_eq!(ids, vec!["safe"], "{ids:?}");
    let warning = stdout(&listed.get_output().stderr);
    for id in ["linked-dir", "linked-journal", "dir-journal"] {
        assert!(warning.contains(id), "{warning}");
    }

    for id in ["linked-dir", "linked-journal", "dir-journal"] {
        for args in [
            vec!["sessions", "show", id],
            vec!["sessions", "show", id, "--json"],
            vec!["sessions", "export", id],
            vec!["sessions", "export", id, "--format", "json"],
        ] {
            let outcome = fixture.command().args(&args).assert().failure();
            let stderr = stdout(&outcome.get_output().stderr);
            assert!(
                stderr.contains("unsafe session storage path"),
                "{id} {args:?}: {stderr}"
            );
        }
    }

    for id in ["linked-dir", "linked-journal", "dir-journal"] {
        let delete = fixture
            .command()
            .args(["sessions", "delete", id, "--yes"])
            .assert()
            .failure();
        let stderr = stdout(&delete.get_output().stderr);
        assert!(
            stderr.contains("unsafe session storage path"),
            "{id}: {stderr}"
        );
    }
    assert!(linked_dir.join("journal.jsonl").exists());
    assert!(journal_link.join("journal.jsonl").exists());
    assert!(
        fixture
            .session_dir("dir-journal")
            .join("journal.jsonl")
            .is_dir()
    );

    let pruned = fixture
        .command()
        .args(["sessions", "prune", "--older-than", "1", "--yes"])
        .assert()
        .success();
    assert!(stdout(&pruned.get_output().stdout).contains("pruned 0"));
    assert!(linked_dir.join("journal.jsonl").exists());
    assert!(journal_link.join("journal.jsonl").exists());
    assert!(fixture.session_exists("safe"));
}

#[test]
fn sessions_delete_and_prune_prompt_on_a_terminal_and_honor_the_answer() {
    let fixture = Fixture::new();
    fixture.write_session("keep", 1_700_000_000, &[("user", "keep prompt")]);

    let (success, raw) = run_pty_interaction(
        pty_builder(&fixture, &["sessions", "delete", "keep"], &[]),
        "Delete session keep? [y/N]",
        b"n\n",
    );
    assert!(success, "{raw}");
    assert!(raw.contains("cancelled"), "{raw}");
    assert!(fixture.session_exists("keep"));

    let (success, raw) = run_pty_interaction(
        pty_builder(&fixture, &["sessions", "delete", "keep"], &[]),
        "Delete session keep? [y/N]",
        b"yes\n",
    );
    assert!(success, "{raw}");
    assert!(raw.contains("deleted session keep"), "{raw}");
    assert!(!fixture.session_exists("keep"));

    fixture.write_session("old", 1_000, &[("user", "old prompt")]);
    let (success, raw) = run_pty_interaction(
        pty_builder(&fixture, &["sessions", "prune", "--older-than", "1"], &[]),
        "Delete saved sessions older than 1 days? [y/N]",
        b"n\n",
    );
    assert!(success, "{raw}");
    assert!(raw.contains("cancelled"), "{raw}");
    assert!(fixture.session_exists("old"));

    let (success, raw) = run_pty_interaction(
        pty_builder(&fixture, &["sessions", "prune", "--older-than", "1"], &[]),
        "Delete saved sessions older than 1 days? [y/N]",
        b"y\n",
    );
    assert!(success, "{raw}");
    assert!(raw.contains("pruned 1 session"), "{raw}");
    assert!(!fixture.session_exists("old"));
}

#[cfg(feature = "tui")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tui_exit_prints_the_resume_command() {
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};

    let fixture = Fixture::with_config();
    let server = FakeServer::start(vec![Reply::body(text_stream("hello from tui"))]).await;
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 30,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open pty");
    let mut builder = CommandBuilder::new(assert_cmd::cargo::cargo_bin("dx"));
    builder.arg("--trust-project");
    builder.cwd(fixture.project.path());
    for (key, value) in [
        ("HOME", fixture.home.path().display().to_string()),
        (
            "XDG_CONFIG_HOME",
            fixture.home.path().join("config").display().to_string(),
        ),
        (
            "XDG_STATE_HOME",
            fixture.home.path().join("state").display().to_string(),
        ),
        (
            "XDG_CACHE_HOME",
            fixture.home.path().join("cache").display().to_string(),
        ),
        (
            "XDG_CONFIG_DIRS",
            fixture.home.path().join("xdg").display().to_string(),
        ),
        ("LITELLM_API_KEY", "test-key".to_owned()),
        ("LITELLM_BASE_URL", server.base_url()),
        ("DX_LOG", "off".to_owned()),
        ("TERM", "xterm-256color".to_owned()),
        ("DX_IMAGE_PROTOCOL", "halfblocks".to_owned()),
    ] {
        builder.env(key, value);
    }
    for key in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "DX_MODEL",
        "DX_MODE",
        "OPENROUTER_API_KEY",
        "OPENCODE_GO_API_KEY",
        "OPENAI_API_KEY",
    ] {
        builder.env_remove(key);
    }

    let mut child = pair
        .slave
        .spawn_command(builder)
        .expect("spawn dx under pty");
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().expect("pty reader");
    let mut writer = pair.master.take_writer().expect("pty writer");
    let (tx, rx) = std::sync::mpsc::channel();

    std::thread::spawn(move || {
        let mut buffer = [0u8; 4096];
        loop {
            match std::io::Read::read(&mut reader, &mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    if tx.send(buffer[..read].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut raw = String::new();
    let mut visible = String::new();
    let mut parser = vt100::Parser::new(
        std::num::NonZeroU16::new(30).unwrap(),
        std::num::NonZeroU16::new(100).unwrap(),
        0,
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while !visible.contains("Coding ·") {
        assert!(Instant::now() < deadline, "TUI never became ready: {raw}");
        let chunk = rx
            .recv_timeout(Duration::from_millis(100))
            .unwrap_or_default();
        raw.push_str(&String::from_utf8_lossy(&chunk));
        parser.process(&chunk);
        visible = parser.screen().contents();
    }
    std::io::Write::write_all(&mut writer, b"say hello\r").expect("prompt");
    std::io::Write::flush(&mut writer).expect("flush");
    while !raw.contains("hello from tui") && !visible.contains("hello from tui") {
        assert!(Instant::now() < deadline, "TUI never answered: {raw}");
        let chunk = rx
            .recv_timeout(Duration::from_millis(100))
            .unwrap_or_default();
        raw.push_str(&String::from_utf8_lossy(&chunk));
        parser.process(&chunk);
        visible = parser.screen().contents();
    }

    std::io::Write::write_all(&mut writer, b"\x04").expect("quit");
    std::io::Write::flush(&mut writer).expect("flush");
    let exit_deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match child.try_wait().expect("poll child") {
            Some(status) => {
                assert!(status.success(), "dx failed: {raw}");
                break;
            }
            None if Instant::now() < exit_deadline => {
                if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(50)) {
                    raw.push_str(&String::from_utf8_lossy(&chunk));
                }
            }
            None => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("dx did not exit after Ctrl-D: {raw}");
            }
        }
    }
    while let Ok(chunk) = rx.recv_timeout(Duration::from_millis(200)) {
        raw.push_str(&String::from_utf8_lossy(&chunk));
    }

    let ids: Vec<String> = std::fs::read_dir(fixture.sessions())
        .expect("sessions dir")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(ids.len(), 1, "expected one session: {ids:?}");
    assert!(
        raw.contains(&format!("dx --resume {}", ids[0])),
        "exit did not print the resume command for {}: {raw}",
        ids[0]
    );
}

#[test]
fn sessions_reject_a_backup_with_another_sessions_header() {
    let fixture = Fixture::new();
    fixture.write_session("recent", now_seconds(), &[("user", "current prompt")]);
    fixture.write_journal_at(
        &fixture.session_dir("backup"),
        "recent",
        10,
        &[("user", "old prompt")],
    );

    let prune = fixture
        .command()
        .args(["sessions", "prune", "--yes"])
        .assert()
        .success();
    assert!(fixture.session_exists("recent"));
    assert!(fixture.session_exists("backup"));
    assert!(stdout(&prune.get_output().stderr).contains("warning: skipping session backup"));

    let listing = fixture.command().arg("sessions").assert().success();
    assert!(!stdout(&listing.get_output().stdout).contains("old prompt"));
    assert!(stdout(&listing.get_output().stderr).contains("backup"));

    for action in ["show", "export"] {
        let args = ["sessions", action, "backup"];
        let refused = fixture.command().args(args).assert().failure().stdout("");
        let stderr = stdout(&refused.get_output().stderr);
        assert!(stderr.contains("session id"), "{stderr}");
    }

    #[cfg(feature = "headless")]
    {
        // A rejected resume must not repair even a torn final record.
        let journal = fixture.session_dir("backup").join("journal.jsonl");
        let mut bytes = std::fs::read(&journal).unwrap();
        bytes.push(b'{');
        std::fs::write(&journal, &bytes).unwrap();

        let refused = fixture
            .command()
            .args(["--resume", "backup", "run", "hello"])
            .assert()
            .failure()
            .stdout("");
        let stderr = stdout(&refused.get_output().stderr);
        assert!(stderr.contains("session id"), "{stderr}");
        assert_eq!(std::fs::read(journal).unwrap(), bytes);
    }
}

#[test]
fn sessions_resume_refuses_symlinked_journal_and_lock_without_touching_targets() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    for leaf in ["lock", "journal.jsonl"] {
        let fixture = Fixture::new();
        fixture.write_session("linked", 10, &[("user", "saved prompt")]);
        let dir = fixture.session_dir("linked");
        let target = fixture.home.path().join("target");
        let mut bytes = std::fs::read(dir.join("journal.jsonl")).unwrap();
        bytes.pop();
        std::fs::write(&target, &bytes).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        if leaf == "journal.jsonl" {
            std::fs::remove_file(dir.join(leaf)).unwrap();
        }
        symlink(&target, dir.join(leaf)).unwrap();

        #[cfg(feature = "headless")]
        {
            let refused = fixture
                .command()
                .args(["--resume", "linked", "run", "hello"])
                .assert()
                .failure()
                .stdout("");
            assert_eq!(
                std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                0o644
            );
            assert_eq!(std::fs::read(&target).unwrap(), bytes);
            let stderr = stdout(&refused.get_output().stderr);
            assert!(stderr.contains("unsafe session storage"), "{stderr}");
        }

        fixture
            .command()
            .args(["sessions", "delete", "linked", "--yes"])
            .assert()
            .failure();
        assert!(dir.exists());
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o644
        );
        assert_eq!(std::fs::read(target).unwrap(), bytes);
    }
}
