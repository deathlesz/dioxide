#[cfg(feature = "headless")]
#[path = "../../dx-sandbox/tests/support/codemode.rs"]
mod codemode_fixture;
mod support;

use std::time::Duration;

use assert_cmd::Command;
use predicates::prelude::PredicateBooleanExt;
use serde_json::{Value, json};
use support::{FakeServer, Reply};
#[cfg(feature = "headless")]
use support::{
    chunked, reasoning_stream, text_stream, text_stream_with_usage, tool_stream,
    tool_stream_without_id,
};
use tempfile::TempDir;

struct Project {
    dir: TempDir,
    home: TempDir,
    base_url: String,
    /// Whether this run grants the project layer full effect with
    /// `--trust-project`. Trust tests opt out to exercise the restricted layer.
    trusted: bool,
}

impl Project {
    fn new(server: &FakeServer) -> Self {
        let dir = TempDir::new().expect("project dir");
        let home = TempDir::new().expect("home dir");

        std::fs::create_dir_all(dir.path().join(".dx")).expect("config dir");
        std::fs::write(
            dir.path().join(".dx/config.toml"),
            "[provider]\nmodel = \"litellm:vendor/test-model\"\n",
        )
        .expect("write config");

        Self {
            dir,
            home,
            base_url: server.base_url(),
            trusted: true,
        }
    }

    /// Run with the project layer restricted, as an untrusted checkout does.
    #[cfg(feature = "headless")]
    fn untrusted(mut self) -> Self {
        self.trusted = false;

        self
    }

    fn user_config(&self) -> std::path::PathBuf {
        self.home.path().join("config/dx/config.toml")
    }

    fn write_user_config(&self, contents: &str) {
        let path = self.user_config();

        std::fs::create_dir_all(path.parent().expect("user config dir"))
            .expect("create user config dir");
        std::fs::write(path, contents).expect("write user config");
    }

    fn path(&self, relative: &str) -> std::path::PathBuf {
        self.dir.path().join(relative)
    }

    fn write(&self, relative: &str, contents: &str) {
        std::fs::write(self.path(relative), contents).expect("write file");
    }

    #[cfg(feature = "headless")]
    fn read(&self, relative: &str) -> String {
        std::fs::read_to_string(self.path(relative)).expect("read file")
    }

    fn state(&self) -> std::path::PathBuf {
        self.home.path().join("state/dx")
    }

    fn command(&self) -> Command {
        Command::from_std(self.raw_command())
    }

    /// The same environment, as a plain process command: a test that must
    /// interrupt or gate the run itself spawns it without `assert_cmd`.
    fn raw_command(&self) -> std::process::Command {
        self.command_at(&assert_cmd::cargo::cargo_bin("dx"))
    }

    fn command_at(&self, executable: &std::path::Path) -> std::process::Command {
        let mut command = std::process::Command::new(executable);

        if self.trusted {
            command.arg("--trust-project");
        }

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
            .env_remove("DX_TEST_CODEMODE_WORKER")
            .env_remove("DX_TEST_CODEMODE_PROBE")
            .env_remove("DX_MODEL")
            .env_remove("DX_MODE")
            .env_remove("NO_COLOR");

        // The loopback fake server is the only endpoint; a proxy from the
        // developer shell would intercept it.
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
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diagnostics_correlate_requests_without_logging_content() {
    for (debug, fail) in [(false, false), (true, false), (false, true)] {
        let reply = if fail {
            Reply::sse(chunked(b"data: not-json\n\n".to_vec(), 8))
        } else {
            Reply::sse(chunked(text_stream("private-reply"), 8))
        };
        let server = FakeServer::start(vec![
            Reply::body(tool_stream(
                "private-call",
                "read_file",
                &json!({"path":"private-path"}),
            )),
            reply,
        ])
        .await;
        let project = Project::new(&server);
        project.write("private-path", "private-content");
        let mut command = project.command();
        command.env_remove("RUST_LOG").env_remove("DX_LOG");
        if debug {
            command.env("DX_LOG", "debug");
        } else if fail {
            command.env("DX_LOG", "warn");
        }

        let output = command
            .args(["run", "private-prompt", "--format", "json"])
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.success(), !fail, "{log}");
        assert!(
            !log.contains("private-") && !log.contains("test-key"),
            "{log}"
        );
        if !debug && !fail {
            assert!(log.is_empty(), "{log}");
        }
        assert_eq!(log.contains("model request started"), debug, "{log}");
        assert_eq!(log.contains("tool dispatch finished"), debug, "{log}");
        assert!(!log.contains("127.0.0.1"), "{log}");
        if debug || fail {
            let event = if fail {
                "model request failed"
            } else {
                "model request completed"
            };
            let line = log
                .lines()
                .find(|line| line.contains(event))
                .unwrap_or_else(|| panic!("{log}"));
            assert!(
                line.contains("request_id") && line.contains("elapsed_ms"),
                "{line}"
            );
        }
        assert!(
            !log.contains('\u{1b}'),
            "ANSI on redirected stderr: {log:?}"
        );
        assert!(!json_lines(&output.stdout).is_empty());
    }
}

#[cfg(feature = "headless")]
fn json_lines(stdout: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(stdout)
        .lines()
        .map(|line| {
            serde_json::from_str::<Value>(line)
                .unwrap_or_else(|error| panic!("stdout line is not JSON ({error}): {line}"))
        })
        .collect()
}

#[cfg(feature = "headless")]
fn event_types(events: &[Value]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event["event"]["type"].as_str().unwrap_or("unknown"))
        .collect()
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_selection_rejects_bare_pins_before_dispatch() {
    let server = FakeServer::start(vec![Reply::body(text_stream("unexpected"))]).await;
    let project = Project::new(&server);
    project
        .command()
        .args(["run", "go", "--model", "vendor/test-model"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("route:model-id"));
    assert!(server.requests().is_empty());
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_saved_credentials_leave_repairable_journals_unchanged() {
    let server = FakeServer::start(vec![Reply::body(text_stream("yes"))]).await;
    let project = Project::new(&server);
    project.command().args(["run", "go"]).assert().success();
    project.write(".dx/config.toml", "[provider]\n");

    let id = session_id(&project);
    let journal = project
        .state()
        .join("sessions")
        .join(&id)
        .join("journal.jsonl");
    let original = std::fs::read_to_string(&journal).unwrap();
    let unterminated = original.strip_suffix('\n').unwrap();

    let torn = format!("{original}{{\"kind\":");
    let missing =
        "dx: LiteLLM credentials are missing. Run dx login litellm or set LITELLM_API_KEY.\n";
    // A strict scan would silently select a different billing route.
    let older = project.state().join("sessions/older");
    std::fs::create_dir(&older).unwrap();
    let header = json!({
        "v": 1, "kind": "header", "session_id": "older", "project_root": project.dir.path(),
        "created_at": 1, "model": "openrouter:vendor/other", "mode": "coding"
    });
    let prompt = json!({
        "v": 1, "kind": "message", "at": 2,
        "message": {"role": "user", "content": [{"kind": "text", "text": "older"}]}
    });
    let older = older.join("journal.jsonl");
    let healthy = format!("{header}\n{prompt}\n");
    std::fs::write(&older, &healthy).unwrap();

    let resume = &["--resume", id.as_str()][..];
    let latest = &["--continue"][..];

    for (before, target) in [
        (unterminated, resume),
        (unterminated, latest),
        (&torn, resume),
        (&torn, latest),
    ] {
        std::fs::write(&journal, before).unwrap();
        project
            .command()
            .env_remove("LITELLM_API_KEY")
            .args(target)
            .args(["run", "continue"])
            .assert()
            .code(2)
            .stdout("")
            .stderr(missing);
        assert_eq!(std::fs::read_to_string(&older).unwrap(), healthy);
        assert_eq!(
            std::fs::read(&journal).unwrap(),
            before.as_bytes(),
            "{target:?}"
        );
    }
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qualified_models_send_only_the_id_and_resume_does_not_change_billing_routes() {
    let server = FakeServer::start(vec![Reply::body(text_stream("yes"))]).await;
    let project = Project::new(&server);
    project
        .command()
        .args(["run", "go", "--model", "litellm:vendor/test-model"])
        .assert()
        .success();
    assert_eq!(server.requests()[0].body["model"], "vendor/test-model");

    let state = project.home.path().join("state/dx/sessions");
    let id = std::fs::read_dir(&state)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .file_name();
    let journal = state.join(&id).join("journal.jsonl");
    let original = std::fs::read(&journal).unwrap();
    let output = project
        .command()
        .env_remove("LITELLM_API_KEY")
        .args(["--resume", id.to_str().unwrap(), "run", "continue"])
        .output()
        .expect("resume missing credentials");
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "dx: LiteLLM credentials are missing. Run dx login litellm or set LITELLM_API_KEY.\n"
    );
    assert_eq!(
        std::fs::read(&journal).unwrap(),
        original,
        "a refused resume mutated the journal"
    );
    project
        .command()
        .env("DX_MODEL", "openai:vendor/test-model")
        .args(["run", "go"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("unsupported billing route"));
    project
        .command()
        .args(["run", "go", "--model", "chatgpt:vendor/test-model"])
        .assert()
        .failure()
        .stderr(predicates::str::contains("ChatGPT credentials are missing"));
    // Resume follows the session's saved pin when configuration does not
    // choose one (a configured model outranks the saved pin).
    project.write(".dx/config.toml", "[provider]\n");

    let baseline = std::fs::read_to_string(&journal).unwrap();
    assert!(baseline.contains(r#""provider":"litellm""#));
    for (route, message) in [
        ("chatgpt", "ChatGPT credentials are missing"),
        ("openai", "unsupported billing route"),
    ] {
        std::fs::write(
            &journal,
            baseline.replace(
                r#""provider":"litellm""#,
                &format!(r#""provider":"{route}""#),
            ),
        )
        .unwrap();
        let before = std::fs::read(&journal).unwrap();
        let output = project
            .command()
            .args(["--resume", id.to_str().unwrap(), "run", "continue"])
            .output()
            .expect("resume changed route");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.stdout.is_empty(), "{route}: {stderr}");
        assert!(stderr.contains(message), "{route}: {stderr}");
        if route == "chatgpt" {
            assert_eq!(output.status.code(), Some(2), "{route}: {stderr}");
            assert_eq!(
                stderr,
                "dx: ChatGPT credentials are missing. Run dx login chatgpt.\n"
            );
        }
        assert_eq!(
            std::fs::read(&journal).unwrap(),
            before,
            "a refused {route} resume mutated the journal"
        );
    }
    let invalid = baseline
        .lines()
        .map(|line| {
            let mut record: Value = serde_json::from_str(line).unwrap();
            if matches!(record["kind"].as_str(), Some("header" | "settings")) {
                record["model"] = json!("vendor/test-model");
                record.as_object_mut().unwrap().remove("provider");
            }
            record.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(journal, format!("{invalid}\n")).unwrap();
    project
        .command()
        .args([
            "--resume",
            id.to_str().unwrap(),
            "run",
            "continue",
            "--model",
            "litellm:vendor/test-model",
        ])
        .assert()
        .failure()
        .stderr(predicates::str::contains("cannot resume session"));
    assert_eq!(server.requests().len(), 1);
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invalid_state_root_fails_before_using_project_local_state() {
    let server = FakeServer::start(vec![Reply::sse(chunked(text_stream("unexpected"), 5))]).await;
    let project = Project::new(&server);
    let decoy = r#"{"version":1,"projects":{}}"#;
    for state in ["dx", "relative-state/dx"] {
        std::fs::create_dir_all(project.dir.path().join(state)).unwrap();
        project.write(&format!("{state}/trust.json"), decoy);
    }

    for xdg in [None, Some(""), Some("relative-state")] {
        let mut command = project.command();
        command.env_remove("HOME").env_remove("XDG_STATE_HOME");
        if let Some(value) = xdg {
            command.env("XDG_STATE_HOME", value);
        }
        command
            .args(["run", "hello"])
            .assert()
            .code(1)
            .stderr(predicates::str::contains("XDG_STATE_HOME"))
            .stderr(predicates::str::contains("HOME"));
    }

    project
        .command()
        .env_remove("HOME")
        .env_remove("XDG_STATE_HOME")
        .arg("--help")
        .assert()
        .success();
    assert!(server.requests().is_empty());
    for state in ["dx", "relative-state/dx"] {
        let dir = project.dir.path().join(state);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        assert_eq!(
            std::fs::read_to_string(dir.join("trust.json")).unwrap(),
            decoy
        );
    }
    assert!(!project.home.path().join("state").exists());
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_commands_fail_cleanly_when_stdout_rejects_writes() {
    let server = FakeServer::start(vec![]).await;
    let project = Project::new(&server);

    for args in [
        &["usage", "--format", "json"][..],
        &["usage"][..],
        &["sessions", "--json"][..],
        &["skills", "list", "--json"][..],
        &["skills", "list"][..],
    ] {
        let full = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .expect("open /dev/full");
        let output = project
            .raw_command()
            .args(args)
            .stdout(std::process::Stdio::from(full))
            .output()
            .expect("run dx");
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(stderr.contains("cannot write output"), "{args:?}: {stderr}");
        assert!(!stderr.contains("panicked"), "{args:?}: {stderr}");
    }

    assert!(server.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_api_key_route_reads_one_line_from_stdin_and_logout_clears_only_the_saved_key() {
    use std::os::unix::fs::PermissionsExt;

    let server = FakeServer::start(vec![]).await;
    let project = Project::new(&server);
    let auth = project.home.path().join("state/dx/auth.json");

    // Without a terminal a login takes one line of stdin, and what it cannot
    // read as a key it refuses instead of saving.
    for (input, message) in [
        (String::new(), "Enter a non-empty API key"),
        ("\n".to_owned(), "Enter a non-empty API key"),
        ("k".repeat(8192), "API key is longer than"),
        (
            format!("padded-key{}", " ".repeat(5000)),
            "API key is longer than",
        ),
    ] {
        project
            .command()
            .args(["login", "opencode-go"])
            .write_stdin(input)
            .assert()
            .failure()
            .stderr(predicates::str::contains(message));
    }

    assert!(!auth.exists(), "a refused key saves nothing");

    // A valid maximum-length key with CRLF is consumed in full, while an
    // oversized line stops at the read bound without accepting its trimmed
    // prefix or replacing the saved credential.
    let max_key = "m".repeat(4096);
    let saved_max = project
        .command()
        .args(["login", "openrouter"])
        .write_stdin(format!("{max_key}\r\n"))
        .assert()
        .success();
    let stdout = String::from_utf8_lossy(&saved_max.get_output().stdout);

    assert!(!stdout.contains(&max_key), "{stdout}");
    let document: Value = serde_json::from_slice(&std::fs::read(&auth).unwrap()).unwrap();

    assert_eq!(document["openrouter"]["api_key"], json!(max_key));

    let prior = std::fs::read(&auth).unwrap();

    project
        .command()
        .args(["login", "openrouter"])
        .write_stdin(format!("replacement-key{}", " ".repeat(5000)))
        .assert()
        .failure()
        .stderr(predicates::str::contains("API key is longer than"));
    assert_eq!(
        std::fs::read(&auth).unwrap(),
        prior,
        "rejected oversized input leaves the prior credential alone"
    );

    // Each route saves its own key through the same store the dashboard uses,
    // never prints it, and leaves the keys already saved alone.
    let mut saved: Vec<&str> = Vec::new();

    for (route, key, label) in [
        ("openrouter", "sk-or-piped-key", "OpenRouter"),
        ("opencode-go", "opencode-go-piped-key", "OpenCode Go"),
        ("litellm", "litellm-piped-key", "LiteLLM"),
    ] {
        let assert = project
            .command()
            .args(["login", route])
            .write_stdin(format!("{key}\n"))
            .assert()
            .success();
        let output = assert.get_output();

        for stream in [&output.stdout[..], &output.stderr[..]] {
            let text = String::from_utf8_lossy(stream);

            assert!(
                !text.contains(key),
                "the key never reaches a stream: {text}"
            );
        }

        let stdout = String::from_utf8_lossy(&output.stdout);

        assert!(
            stdout.contains(&format!("Saved the {label} API key")),
            "{stdout}"
        );
        saved.push(key);

        let document = std::fs::read_to_string(&auth).expect("credentials file");

        for earlier in &saved {
            assert!(
                document.contains(*earlier),
                "saving {route} keeps the other routes: {document}"
            );
        }

        assert_eq!(
            std::fs::metadata(&auth)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "auth.json stays owner-only"
        );
    }

    // Logout clears only the saved Go key, and an environment key stays in
    // force.
    project
        .command()
        .env("OPENCODE_GO_API_KEY", "go-env-key")
        .args(["logout", "opencode-go"])
        .assert()
        .success()
        .stdout(predicates::str::contains("stays connected"));

    let document = std::fs::read_to_string(&auth).unwrap();

    assert!(!document.contains("opencode-go-piped-key"), "{document}");
    assert!(!document.contains("go-env-key"), "{document}");
    assert!(document.contains("sk-or-piped-key"), "{document}");

    // Logout never substitutes another route for the missing credential.
    project
        .command()
        .args(["logout", "opencode-go"])
        .assert()
        .success()
        .stdout(predicates::str::contains(
            "Forgot the saved opencode-go API key",
        ));

    let document = std::fs::read_to_string(&auth).unwrap();

    assert!(document.contains("sk-or-piped-key"), "{document}");
    assert!(!document.contains("opencode-go-piped-key"), "{document}");
    assert!(server.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn litellm_login_reads_only_the_key_from_piped_stdin_and_stores_a_normalized_url_with_url() {
    let server = FakeServer::start(vec![]).await;
    let project = Project::new(&server);
    let auth = project.home.path().join("state/dx/auth.json");

    // Without --url the piped key is the whole input; the URL stays whatever
    // LITELLM_BASE_URL resolves to and is not stored in auth.json.
    let first = project
        .command()
        .args(["login", "litellm"])
        .write_stdin("litellm-piped-key\n")
        .assert()
        .success();
    let output = first.get_output();
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        stdout.contains("Saved the LiteLLM API key as litellm"),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!("{}/v1", server.base_url())),
        "the confirmation did not name the effective endpoint: {stdout}"
    );
    assert!(
        !stdout.contains("LITELLM_BASE_URL is set"),
        "nothing saved yet, so no override notice is needed: {stdout}"
    );
    assert!(!stdout.contains("litellm-piped-key"), "{stdout}");

    let document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&auth).expect("auth.json")).expect("JSON");
    assert_eq!(document["litellm"]["api_key"], json!("litellm-piped-key"));
    assert!(
        document["litellm"].get("base_url").is_none(),
        "a piped login stores no URL: {document}"
    );

    // --url skips the URL prompt, normalizes the gateway (host:port shorthand
    // plus a trailing /v1) and saves it next to the key.
    let second = project
        .command()
        .env_remove("LITELLM_BASE_URL")
        .args(["login", "litellm", "--url", "gateway.test:4000/v1/"])
        .write_stdin("litellm-url-key\n")
        .assert()
        .success();
    let output = second.get_output();
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(!stdout.contains("litellm-url-key"), "{stdout}");
    assert!(
        stdout.contains("(endpoint http://gateway.test:4000/v1)"),
        "{stdout}"
    );

    let document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&auth).expect("auth.json")).expect("JSON");
    assert_eq!(document["litellm"]["api_key"], json!("litellm-url-key"));
    assert_eq!(
        document["litellm"]["base_url"],
        json!("http://gateway.test:4000/v1")
    );

    // --url belongs to the LiteLLM login only.
    project
        .command()
        .args(["login", "openrouter", "--url", "gateway.test:4000"])
        .assert()
        .code(2)
        .stderr(predicates::str::contains(
            "--url only applies to `dx login litellm`",
        ));

    // A malformed URL fails before reading or saving the key.
    let third = project
        .command()
        .env_remove("LITELLM_BASE_URL")
        .args([
            "login",
            "litellm",
            "--url",
            "http://user:pass@gateway.test/v1",
        ])
        .write_stdin("refused-key\n")
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&third.get_output().stderr);

    assert!(stderr.contains("dx: "), "{stderr}");
    assert!(!stderr.contains("user:pass"), "{stderr}");

    let document = std::fs::read_to_string(&auth).unwrap();

    assert!(!document.contains("refused-key"), "{document}");
    assert!(document.contains("litellm-url-key"), "{document}");

    // A login with LITELLM_BASE_URL set while a different URL is saved keeps
    // the env endpoint in force and says so.
    let env_login = project
        .command()
        .env("LITELLM_BASE_URL", "http://env.gateway.test:4000")
        .args(["login", "litellm"])
        .write_stdin("litellm-env-key\n")
        .assert()
        .success();
    let output = env_login.get_output();
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        stdout.contains("(endpoint http://env.gateway.test:4000/v1)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("LITELLM_BASE_URL is set, so litellm uses http://env.gateway.test:4000/v1 instead of the saved URL"),
        "{stdout}"
    );

    // Logout removes the key and the saved URL, leaving other providers alone.
    let other = serde_json::json!({"version": 1, "openrouter": {"api_key": "kept"}});
    let mut document: serde_json::Value = serde_json::from_str(&document).unwrap();

    document["openrouter"] = other["openrouter"].clone();
    std::fs::write(&auth, serde_json::to_vec(&document).unwrap()).unwrap();

    project
        .command()
        .args(["logout", "litellm"])
        .assert()
        .success()
        .stdout(predicates::str::contains(
            "Forgot the saved litellm API key and gateway URL",
        ));

    let document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&auth).unwrap()).unwrap();

    assert!(document.get("litellm").is_none(), "{document}");
    assert_eq!(document["openrouter"]["api_key"], json!("kept"));
    assert!(server.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn litellm_login_with_url_repairs_an_invalid_saved_url() {
    let server = FakeServer::start(vec![]).await;
    let project = Project::new(&server);
    let auth = project.home.path().join("state/dx/auth.json");

    std::fs::create_dir_all(auth.parent().unwrap()).unwrap();
    std::fs::write(
        &auth,
        r#"{"version":1,"litellm":{"api_key":"old-key","base_url":"http://user:secret@bad url/v1"}}"#,
    )
    .unwrap();

    // Without --url the broken saved URL is reported (without echoing it) and
    // nothing is saved.
    let refused = project
        .command()
        .args(["login", "litellm"])
        .write_stdin("ignored-key\n")
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&refused.get_output().stderr);

    assert!(stderr.contains("dx login litellm --url"), "{stderr}");
    assert!(!stderr.contains("secret"), "{stderr}");

    // With --url the replacement is validated and stored over the broken URL.
    let repaired = project
        .command()
        .env_remove("LITELLM_BASE_URL")
        .args(["login", "litellm", "--url", "gateway.test:4000"])
        .write_stdin("repaired-key\n")
        .assert()
        .success();
    let stdout = String::from_utf8_lossy(&repaired.get_output().stdout);

    assert!(
        stdout.contains("(endpoint http://gateway.test:4000/v1)"),
        "{stdout}"
    );

    let document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&auth).expect("auth.json")).expect("JSON");

    assert_eq!(document["litellm"]["api_key"], json!("repaired-key"));
    assert_eq!(
        document["litellm"]["base_url"],
        json!("http://gateway.test:4000/v1")
    );
    assert!(server.requests().is_empty());
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_resume_uses_only_the_sessions_saved_pin_or_a_configured_model() {
    let server = FakeServer::start(vec![
        Reply::body(text_stream("first answer")),
        Reply::body(text_stream("resumed answer")),
        Reply::body(text_stream("configured answer")),
    ])
    .await;
    let project = Project::new(&server);

    // Create a session with an explicit model, then remove the configured
    // model so resume has to rely on the saved pin.
    project
        .command()
        .args([
            "run",
            "remember this",
            "--model",
            "litellm:vendor/test-model",
        ])
        .assert()
        .success();
    project.write(".dx/config.toml", "[provider]\n");

    let state = project.home.path().join("state/dx/sessions");
    let id = std::fs::read_dir(&state)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .file_name();
    let id = id.to_str().unwrap().to_owned();

    // A remembered TUI pin must not rescue an explicit model mismatch either.
    project
        .command()
        .args(["--resume", &id, "run", "continue"])
        .assert()
        .success();
    let requests = server.requests();

    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(requests[1].body["model"], json!("vendor/test-model"));

    // With a configured model on resume, the configured one outranks the
    // session's saved pin (and the remembered file is still never consulted).
    let remembered = project.home.path().join("state/dx/last_model.json");
    std::fs::create_dir_all(remembered.parent().unwrap()).unwrap();
    std::fs::write(
        &remembered,
        r#"{"version":1,"model":"litellm:vendor/other-model"}"#,
    )
    .unwrap();
    project
        .command()
        .args([
            "--resume",
            &id,
            "--model",
            "litellm:vendor/configured-model",
            "run",
            "continue",
        ])
        .assert()
        .success();
    let requests = server.requests();

    assert_eq!(requests.len(), 3, "{requests:?}");
    assert_eq!(
        requests[2].body["model"],
        json!("vendor/configured-model"),
        "the configured model outranks the saved pin and the remembered file"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscription_commands_never_start_sign_in_implicitly() {
    let server = FakeServer::start(vec![]).await;
    let project = Project::new(&server);
    // Login resolves network configuration before checking the terminal.
    project
        .command()
        .args(["login", "chatgpt"])
        .assert()
        .failure()
        .stderr(predicates::str::contains(
            "requires an interactive terminal",
        ));
    project
        .command()
        .args(["login", "openai"])
        .assert()
        .failure();
    assert!(!project.home.path().join("state/dx/auth.json").exists());

    project.write(
        ".dx/config.toml",
        "[provider]\nmodel = \"chatgpt:test-model\"\n",
    );
    for args in [
        #[cfg(feature = "headless")]
        &["run", "hello"][..],
        &["models"][..],
    ] {
        project
            .command()
            .env_remove("LITELLM_API_KEY")
            .args(args)
            .assert()
            .failure()
            .stderr(predicates::str::contains("login chatgpt"));
        assert!(!project.home.path().join("state/dx/auth.json").exists());
    }
    assert!(server.requests().is_empty());

    project.write(".dx/config.toml", "invalid project config intentionally");
    project
        .command()
        .args(["logout", "chatgpt"])
        .assert()
        .success()
        .stdout(predicates::str::contains("Signed out locally"));
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_headless_turn_applies_an_edit_and_streams_json() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream(
                "call-1",
                "edit_file",
                &json!({ "path": "app.txt", "edits": [{ "old_text": "old", "new_text": "new" }] }),
            ),
            7,
        )),
        Reply::sse(chunked(text_stream("done"), 5)),
    ])
    .await;

    let project = Project::new(&server);

    project.write("app.txt", "old\n");

    let output = project
        .command()
        .args(["run", "change app.txt", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);

    assert!(!events.is_empty());

    for event in &events {
        assert_eq!(event["v"], json!(1));
        assert!(event["seq"].as_u64().is_some());
    }

    let types = event_types(&events);

    assert!(types.contains(&"turn_started"), "{types:?}");
    assert!(types.contains(&"tool_result"), "{types:?}");
    assert!(types.contains(&"turn_finished"), "{types:?}");

    assert_eq!(project.read("app.txt"), "new\n");

    let requests = server.requests();

    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].body["model"], json!("vendor/test-model"));
    assert_eq!(requests[0].body["stream"], json!(true));
    assert_eq!(requests[1].body["messages"][3]["role"], json!("tool"));
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reasoning_is_jsonl_only_in_headless_output() {
    let server = FakeServer::start(vec![
        Reply::body(reasoning_stream("PRIVATE-REASONING", "visible answer")),
        Reply::body(reasoning_stream("PRIVATE-REASONING", "visible answer")),
    ])
    .await;

    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "hi", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let reasoning = events
        .iter()
        .find(|event| event["event"]["type"] == json!("reasoning_delta"))
        .expect("reasoning_delta event");

    assert_eq!(reasoning["event"]["text"], json!("PRIVATE-REASONING"));

    let output = project
        .command()
        .args(["run", "hi"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(stdout.contains("visible answer"), "{stdout}");
    assert!(!stdout.contains("PRIVATE-REASONING"), "{stdout}");
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dangerous_headless_command_runs_without_approval_events() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "bash",
            &json!({ "command": "printf dangerous-ok" }),
        )),
        Reply::body(text_stream("command complete")),
    ])
    .await;

    let project = Project::new(&server);
    let output = project
        .command()
        .args(["run", "run the command", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);

    assert!(!event_types(&events).contains(&"input_required"));
    assert!(!events.iter().any(|event| {
        matches!(
            event["event"]["type"].as_str(),
            Some("tool_approval_requested" | "tool_approval_resolved")
        )
    }));
    assert!(events.iter().any(|event| {
        event["event"]["type"] == json!("tool_result")
            && event["event"]["status"] == json!("ok")
            && event["event"]["content"]
                .as_str()
                .is_some_and(|content| content.contains("dangerous-ok"))
    }));
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conditional_tools_are_offered_only_once_their_condition_holds() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "bash",
            &json!({ "command": "sleep 30", "background": true }),
        )),
        Reply::body(text_stream("process started")),
    ])
    .await;

    let project = Project::new(&server);
    let output = project
        .command()
        .args(["run", "start a process", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = server.requests();

    assert_eq!(requests.len(), 2, "one request per step");

    let tool_names = |request: &support::RequestRecord| -> Vec<String> {
        request.body["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
            .collect()
    };
    let system = |request: &support::RequestRecord| -> String {
        request.body["messages"][0]["content"]
            .as_str()
            .expect("system content")
            .to_owned()
    };
    let first_tools = tool_names(&requests[0]);
    let first_system = system(&requests[0]);

    for name in ["process_wait", "process_output", "process_stop"] {
        assert!(
            !first_tools.iter().any(|tool| tool == name),
            "the first request must not offer {name}: {first_tools:?}"
        );
        assert!(
            !first_system.contains(&format!("- {name}:")),
            "the first <tools> list must not name {name}: {first_system}"
        );
        assert!(
            !first_system.contains(&format!("- `{name}`:")),
            "the first conditional section must not name {name}: {first_system}"
        );
    }

    // Codemode is the one conditional builtin whose condition already holds:
    // its target, read_file, is registered, so the section names it up front.
    assert!(
        first_system.contains("- `codemode`:"),
        "the first request offers codemode: {first_system}"
    );

    let second_tools = tool_names(&requests[1]);
    let second_system = system(&requests[1]);

    assert!(
        second_tools.iter().any(|tool| tool == "process_wait"),
        "{second_tools:?}"
    );
    assert!(
        second_system.contains("<conditional_tools>"),
        "{second_system}"
    );
    assert!(
        second_system.contains(
            "- `process_wait`: Wait for a managed background process to exit, or a bounded timeout"
        ),
        "{second_system}"
    );
}

/// The per-member tools appear only once a member exists.
///
/// A run with no child never offers them, and a run that spawned one offers all
/// five on its next request and names them in `<conditional_tools>`.
#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn member_tools_are_offered_only_once_a_member_exists() {
    const MEMBER_TOOLS: [&str; 5] = [
        "agent_steer",
        "agent_remove",
        "agent_update",
        "agent_wait",
        "agent_status",
    ];

    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-spawn",
            "spawn_agents",
            &json!({ "agents": [{ "prompt": "count the files" }] }),
        ))
        .for_parent(),
        Reply::body(text_stream("CHILD-REPORT")).for_child_agent(),
        Reply::body(text_stream("delegated")).for_parent(),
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

    let system = |request: &support::RequestRecord| -> String {
        request.body["messages"][0]["content"]
            .as_str()
            .expect("system content")
            .to_owned()
    };
    let tool_names = |request: &support::RequestRecord| -> Vec<String> {
        request.body["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
            .collect()
    };
    let parent_requests = server
        .requests()
        .into_iter()
        .filter(|request| !system(request).contains("<subagent"))
        .collect::<Vec<_>>();

    assert_eq!(parent_requests.len(), 2, "one turn each side of the spawn");

    let first = tool_names(&parent_requests[0]);
    let first_system = system(&parent_requests[0]);

    for name in MEMBER_TOOLS {
        assert!(
            !first.iter().any(|tool| tool == name),
            "the first request must not offer {name}: {first:?}"
        );
        assert!(
            !first_system.contains(&format!("- `{name}`:")),
            "the first request must not name {name} in the conditional section: {first_system}"
        );
    }

    let second = tool_names(&parent_requests[1]);
    let second_system = system(&parent_requests[1]);

    assert!(
        second_system.contains("<conditional_tools>"),
        "the spawn changed what is offered: {second_system}"
    );

    for name in MEMBER_TOOLS {
        assert!(
            second.iter().any(|tool| tool == name),
            "the request after the spawn must offer {name}: {second:?}"
        );
        assert!(
            second_system.contains(&format!("- `{name}`:")),
            "the section must list {name}: {second_system}"
        );
    }
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tools_disabled_removes_a_conditional_tool_entirely() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "bash",
            &json!({ "command": "sleep 30", "background": true }),
        )),
        Reply::body(text_stream("process started")),
    ])
    .await;

    let project = Project::new(&server);

    // A conditional tool's name is still a valid `[tools] disabled` entry, and
    // disabling one removes it instead of making every call a denial.
    project.write(
        ".dx/config.toml",
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n\n[tools]\ndisabled = [\"process_wait\"]\n",
    );

    let output = project
        .command()
        .args(["run", "start a process", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = server.requests();

    assert_eq!(requests.len(), 2, "one request per step");

    for (index, request) in requests.iter().enumerate() {
        let tools = request.body["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .collect::<Vec<_>>();
        let system = request.body["messages"][0]["content"]
            .as_str()
            .expect("system content");

        assert!(
            !tools.contains(&"process_wait"),
            "request {index} offered a disabled tool: {tools:?}"
        );
        assert!(
            !system.contains("- process_wait:") && !system.contains("- `process_wait`:"),
            "request {index} advertised a disabled tool: {system}"
        );
    }

    let second_tools = requests[1].body["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect::<Vec<_>>();

    assert!(
        second_tools.contains(&"process_output"),
        "the tools that were not disabled follow the live condition: {second_tools:?}"
    );
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_read_then_edit_applies_without_approval() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "read_file",
            &json!({ "path": "app.txt" }),
        )),
        Reply::body(tool_stream(
            "call-2",
            "edit_file",
            &json!({ "path": "app.txt", "edits": [{ "old_text": "old", "new_text": "new" }] }),
        )),
        Reply::body(text_stream("read and edit complete")),
    ])
    .await;

    let project = Project::new(&server);

    project.write("app.txt", "old\n");

    let output = project
        .command()
        .args(["run", "read then change app.txt", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(project.read("app.txt"), "new\n");

    let events = json_lines(&output.stdout);

    assert!(
        !event_types(&events).contains(&"input_required"),
        "{events:?}"
    );
    assert!(events.iter().any(|event| {
        event["event"]["type"] == json!("tool_result")
            && event["event"]["tool"] == json!("edit_file")
            && event["event"]["status"] == json!("ok")
    }));
}

/// Two steps of one turn whose calls carry no provider id both run.
///
/// Regression: the decoder synthesized `call_{index}` and the index restarts at
/// zero per response, so the second step's call reused the first step's id. The
/// agent loop treats a recorded id as a replay, so the second write never
/// happened and its result said the call was already run.
#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn calls_without_a_provider_id_all_execute_in_one_turn() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream_without_id(
            "write_file",
            &json!({ "path": "first.txt", "content": "first\n" }),
        )),
        Reply::body(tool_stream_without_id(
            "write_file",
            &json!({ "path": "second.txt", "content": "second\n" }),
        )),
        Reply::body(text_stream("both written")),
    ])
    .await;

    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "write two files", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(project.read("first.txt"), "first\n");
    assert_eq!(project.read("second.txt"), "second\n");

    let events = json_lines(&output.stdout);
    let calls = events
        .iter()
        .filter(|event| event["event"]["type"] == json!("tool_result"))
        .filter(|event| event["event"]["tool"] == json!("write_file"))
        .collect::<Vec<_>>();

    assert_eq!(calls.len(), 2, "{events:?}");
    assert!(
        calls
            .iter()
            .all(|event| event["event"]["status"] == json!("ok")),
        "a call was refused as a replay: {events:?}"
    );
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_background_commands_are_cleaned_up_at_turn_end() {
    let pid_file = std::env::temp_dir().join(format!(
        "dx-headless-process-{}-{}.pid",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    let command = format!("echo $$ > {}; sleep 30", pid_file.display());
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "bash",
            &json!({ "command": command, "background": true }),
        )),
        Reply::sse(chunked(text_stream("done"), 40))
            .with_delay(std::time::Duration::from_millis(30)),
    ])
    .await;
    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "start a background process"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let pid = std::fs::read_to_string(&pid_file).expect("background pid file");
    let alive = std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .stderr(std::process::Stdio::null())
        .status()
        .expect("run kill")
        .success();

    let _ = std::fs::remove_file(&pid_file);

    assert!(
        !alive,
        "background process {pid} survived headless shutdown"
    );
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_output_streams_answers_and_tool_activity() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "read_file",
            &json!({ "path": "app.txt" }),
        )),
        Reply::body(text_stream("all done")),
    ])
    .await;

    let project = Project::new(&server);

    project.write("app.txt", "contents\n");

    let output = project
        .command()
        .args(["run", "read app.txt"])
        .output()
        .expect("run dx");

    assert!(output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(stdout.contains("→ read_file"), "{stdout}");
    assert!(stdout.contains("contents"), "{stdout}");
    assert!(stdout.contains("all done"), "{stdout}");
}

#[cfg(feature = "headless")]
const FABRICATED_REPLY: &str = "<tool_result name=\"ask_user_question\">\n</tool_result>";
#[cfg(feature = "headless")]
const FABRICATED_WARNING: &str = "the model wrote a `<tool_result>` block as text instead of \
                                 calling a tool; nothing was dispatched";

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_output_reports_fabricated_tool_markup_as_a_warning() {
    let server = FakeServer::start(vec![Reply::body(text_stream(FABRICATED_REPLY))]).await;
    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "use smth"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        stdout.contains(&format!("warning: {FABRICATED_WARNING}")),
        "{stdout}"
    );
    assert!(stdout.contains("<tool_result"), "{stdout}");
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn json_output_reports_fabricated_tool_markup_as_a_warning() {
    let server = FakeServer::start(vec![Reply::body(text_stream(FABRICATED_REPLY))]).await;
    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "use smth", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let warning = events
        .iter()
        .find(|event| event["event"]["type"] == json!("warning"))
        .expect("warning event");

    assert_eq!(warning["event"]["message"], json!(FABRICATED_WARNING));
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_prompt_can_arrive_on_stdin() {
    let server = FakeServer::start(vec![Reply::body(text_stream("from stdin"))]).await;
    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run"])
        .write_stdin("summarise this\n")
        .output()
        .expect("run dx");

    assert!(output.status.success());

    let requests = server.requests();

    assert_eq!(
        requests[0].body["messages"][1]["content"],
        json!("summarise this\n")
    );
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn system_prompt_is_sent_with_the_builtin_and_project_instructions() {
    let server = FakeServer::start(vec![Reply::body(text_stream("ok"))]).await;
    let project = Project::new(&server);

    project.write("AGENTS.md", "PROJECT-INSTRUCTION-SENTINEL-8241\n");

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

    let requests = server.requests();
    let messages = &requests[0].body["messages"];
    let system = messages[0]["content"].as_str().expect("system content");

    assert_eq!(messages[0]["role"], json!("system"));
    assert!(
        system.contains("You are a coding assistant running inside dx"),
        "{system}"
    );
    assert!(
        system.contains("PROJECT-INSTRUCTION-SENTINEL-8241"),
        "{system}"
    );
    assert!(
        system.contains("Do not substitute shell commands for ordinary source edits"),
        "the tuned editing contract did not reach the request: {system}"
    );
    assert!(
        system.contains("edit_file for one or more exact-text replacements in one file"),
        "{system}"
    );
    assert!(
        system.contains("Every edit_file edit is matched against the original file"),
        "{system}"
    );
    assert_eq!(messages[1]["role"], json!("user"));
    assert_eq!(messages[1]["content"], json!("hello"));
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_launch_sends_nearest_instructions_and_separate_user_layer() {
    let server = FakeServer::start(vec![Reply::body(text_stream("ok"))]).await;
    let project = Project::new(&server);
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(project.path(""))
            .status()
            .unwrap()
            .success()
    );

    std::fs::create_dir_all(project.path("sub/launch")).unwrap();
    project.write("AGENTS.md", "ROOT-ONLY-SENTINEL");
    project.write("sub/CLAUDE.md", "NEAREST-SENTINEL");
    let home_config = project.home.path().join(".config/dx");
    std::fs::create_dir_all(&home_config).unwrap();
    std::fs::write(home_config.join("AGENTS.md"), "USER-SENTINEL").unwrap();

    project
        .command()
        .current_dir(project.path("sub/launch"))
        .env("XDG_CONFIG_HOME", "relative-invalid")
        .args(["run", "hello", "--format", "json"])
        .assert()
        .success();

    let requests = server.requests();
    let prompt = requests[0].body["messages"][0]["content"].as_str().unwrap();
    assert!(!prompt.contains("ROOT-ONLY-SENTINEL"), "{prompt}");
    let user = prompt.split_once("<user_instructions ").unwrap().1;
    let (user, following) = user.split_once("</user_instructions>").unwrap();
    assert!(user.contains("/.config/dx/AGENTS.md") && user.contains("USER-SENTINEL"));
    let project = following.split_once("<project_context>").unwrap().1;
    assert!(project.contains("/sub/CLAUDE.md") && project.contains("NEAREST-SENTINEL"));
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_startup_mode_carries_no_mode_change_notice() {
    let server = FakeServer::start(vec![Reply::body(text_stream("ok"))]).await;
    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "hello", "--mode", "plan", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = server.requests();
    let system = requests[0].body["messages"][0]["content"]
        .as_str()
        .expect("system content");

    assert!(system.contains("<plan_mode>"), "{system}");
    assert!(!system.contains("<mode_change>"), "{system}");
    assert!(!system.contains("switched this session"), "{system}");
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warm_catalog_dispatches_before_refresh_and_uses_cached_limits() {
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let models = json!({"data": [{"id":"vendor/test-model", "context_length":64000,
        "top_provider":{"max_completion_tokens":1234}}]});
    let server = FakeServer::start_with_models_reply(
        vec![Reply::body(text_stream("warm"))],
        Reply::json(models.to_string()).with_gate(gate.clone()),
    )
    .await;
    let project = Project::new(&server);
    project.write_user_config("[provider]\ncatalog_timeout_ms = 15000\n");
    gate.notify_one();
    project
        .command()
        .args(["models", "--json"])
        .assert()
        .success();

    let mut command = project.command();
    command.env("DX_LOG", "warn").args(["run", "warm prompt"]);
    let child = tokio::task::spawn_blocking(move || command.output().unwrap());
    let requested = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(request) = server.requests().into_iter().next() {
                break request;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let finished = tokio::time::timeout(Duration::from_secs(5), child).await;
    gate.notify_one();
    let output = finished
        .expect("completed runs do not wait for warm refresh")
        .unwrap();
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("model catalog refresh was still pending"),
        "{stderr}"
    );
    let request = requested.expect("inference must not wait for warm discovery");
    assert_eq!(request.body["max_tokens"], 1234);
    assert_eq!(server.models_requests(), 2);
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn network_proxy_routes_catalog_and_chat() {
    for mode in ["explicit", "env", "bypass"] {
        let catalog = r#"{"data":[{"id":"vendor/test-model","context_length":32000}]}"#;
        let origin =
            FakeServer::start_with_models(vec![Reply::body(text_stream("origin answer"))], catalog)
                .await;
        let proxy =
            FakeServer::start_with_models(vec![Reply::body(text_stream("proxy answer"))], catalog)
                .await;
        let project = Project::new(&origin);
        if mode == "explicit" {
            project.write_user_config(&format!("[network]\nproxy = {:?}\n", proxy.base_url()));
        }

        for (args, expected) in [
            (["models", "--json"], "vendor/test-model"),
            (
                ["run", "hello"],
                if mode == "bypass" {
                    "origin answer"
                } else {
                    "proxy answer"
                },
            ),
        ] {
            let mut command = project.command();
            command.args(args).timeout(Duration::from_secs(8));
            if mode != "explicit" {
                command.env("HTTP_PROXY", proxy.base_url());
            }
            if mode == "bypass" {
                command.env("NO_PROXY", "127.0.0.1");
            }
            command
                .assert()
                .success()
                .stdout(predicates::str::contains(expected));
        }

        if mode == "bypass" {
            assert!(origin.models_requests() >= 1);
            assert_eq!(origin.requests()[0].path, "/v1/chat/completions");
            assert!(proxy.requests().is_empty());
            assert_eq!(proxy.models_requests(), 0);
        } else {
            assert!(proxy.models_requests() >= 1);
            assert_eq!(
                proxy.requests()[0].path,
                format!("{}/v1/chat/completions", origin.base_url())
            );
            assert!(origin.requests().is_empty());
            assert_eq!(origin.models_requests(), 0);
        }
    }
}

#[tokio::test]
async fn network_proxy_is_validated_for_chatgpt_login_but_not_logout() {
    let server = FakeServer::start(Vec::new()).await;
    let project = Project::new(&server);
    project.write(
        "config.toml",
        "[network]\nproxy = 'http://login-secret@proxy.test'",
    );
    project
        .command()
        .args(["--config", "config.toml", "login", "chatgpt"])
        .timeout(Duration::from_secs(6))
        .assert()
        .code(2)
        .stderr(predicates::str::contains("network.proxy"))
        .stderr(predicates::str::contains("login-secret").not());
    project
        .command()
        .args(["--config", "config.toml", "logout", "chatgpt"])
        .assert()
        .success();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn models_are_listed_as_json() {
    let models = json!({
        "data": [
            { "id": "vendor/model-a", "name": "Model A", "context_length": 32000,
              "supported_parameters": ["reasoning"],
              "reasoning": {"supported_efforts": ["low", "high"]} },
            { "id": "vendor/model-b" }
        ]
    })
    .to_string();
    let server = FakeServer::start_with_models(Vec::new(), &models).await;

    let project = Project::new(&server);

    let output = project
        .command()
        .args(["models", "--json"])
        .output()
        .expect("run dx models");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let models: Value = serde_json::from_slice(&output.stdout).expect("valid JSON");

    assert_eq!(models[0]["id"], json!("vendor/model-a"));
    assert_eq!(models[0]["pin"], json!("litellm:vendor/model-a"));
    assert_eq!(models[0]["provider"], json!("litellm"));
    assert_eq!(models[0]["context_length"], json!(32000));
    // Capability fields let a script pick a level the model actually offers.
    assert_eq!(models[0]["supports_reasoning"], json!(true));
    assert_eq!(
        models[0]["reasoning_levels"],
        json!(["default", "low", "high"])
    );
    assert_eq!(models[1]["id"], json!("vendor/model-b"));
    assert_eq!(models[1]["provider"], json!("litellm"));
    assert_eq!(models[1]["supports_reasoning"], Value::Null);
    assert_eq!(
        models[1]["reasoning_levels"],
        json!(["default", "off", "minimal", "low", "medium", "high"])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn models_are_listed_as_text_lines() {
    let models = json!({ "data": [{ "id": "vendor/model-a" }] }).to_string();
    let server = FakeServer::start_with_models(Vec::new(), &models).await;

    let project = Project::new(&server);

    let output = project
        .command()
        .args(["models"])
        .output()
        .expect("run dx models");

    assert!(output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);

    // The provider column is what tells a duplicated id apart in a merged
    // catalog, so it is headed and populated on every row.
    assert!(stdout.contains("PROVIDER"), "{stdout}");
    assert!(stdout.contains("LiteLLM"), "{stdout}");
    assert!(
        stdout
            .lines()
            .any(|line| line.starts_with("litellm:vendor/model-a")),
        "{stdout}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_models_command_honors_the_catalog_deadline() {
    let mut slow = Reply::json("{\"data\":[]}");

    slow.chunks = vec![b"{\"data\":".to_vec(), b"[]}".to_vec()];
    slow.delay = Duration::from_millis(800);

    let server = FakeServer::start_with_models_reply(Vec::new(), slow).await;
    let project = Project::new(&server);

    project.write_user_config("[provider]\ncatalog_timeout_ms = 100\n");

    let output = project
        .command()
        .args(["models"])
        .output()
        .expect("run dx models");

    assert!(!output.status.success());

    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(stderr.contains("timed out"), "{stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_catalog_failure_with_no_models_is_reported_once() {
    let reply = Reply::status(500, "{\"error\":{\"message\":\"catalog unavailable\"}}");
    let server = FakeServer::start_with_models_reply(Vec::new(), reply).await;
    let project = Project::new(&server);

    let output = project
        .command()
        .args(["models"])
        .output()
        .expect("run dx models");

    assert_eq!(output.status.code(), Some(1));

    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        stderr
            .matches("could not load the LiteLLM model catalog")
            .count(),
        1,
        "the failing catalog was reported more than once: {stderr}"
    );
    assert_eq!(
        stderr.matches("catalog unavailable").count(),
        1,
        "the provider detail was repeated: {stderr}"
    );
    assert!(!stderr.contains("warning:"), "{stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_api_key_is_reported_without_calling_the_provider() {
    let server = FakeServer::start(vec![Reply::json("{}")]).await;
    let project = Project::new(&server);

    let output = project
        .command()
        .env_remove("LITELLM_API_KEY")
        .args(["models"])
        .output()
        .expect("run dx models");

    assert_eq!(output.status.code(), Some(1));

    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(stderr.contains("LITELLM_API_KEY"), "{stderr}");
    assert!(stderr.contains("OPENROUTER_API_KEY"), "{stderr}");
    assert!(stderr.contains("OPENCODE_GO_API_KEY"), "{stderr}");
    assert!(server.requests().is_empty());
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_model_is_a_usage_error() {
    let server = FakeServer::start(vec![Reply::json("{}")]).await;
    let project = Project::new(&server);

    std::fs::write(
        project.path(".dx/config.toml"),
        format!("[provider]\nlitellm_base_url = \"{}\"\n", server.base_url()),
    )
    .expect("write config");

    let output = project
        .command()
        .args(["run", "hello"])
        .output()
        .expect("run dx");

    assert_eq!(output.status.code(), Some(2));

    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(stderr.contains("no model is configured"), "{stderr}");
    assert!(stderr.contains("--model"), "{stderr}");

    // A remembered TUI model in the state directory is never read headlessly:
    // the run still refuses to start without a configured model.
    let remembered = project.home.path().join("state/dx/last_model.json");
    std::fs::create_dir_all(remembered.parent().unwrap()).unwrap();
    std::fs::write(
        &remembered,
        r#"{"version":1,"model":"litellm:vendor/test-model"}"#,
    )
    .unwrap();
    let output = project
        .command()
        .args(["run", "hello"])
        .output()
        .expect("run dx");

    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("no model is configured"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(server.requests().is_empty());
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_trust_user_config_can_select_the_endpoint() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "write_file",
            &json!({ "path": "created.txt", "content": "written" }),
        )),
        Reply::body(text_stream("done")),
    ])
    .await;

    let project = Project::new(&server);

    project.write_user_config(&format!(
        "[provider]\nlitellm_base_url = \"{}\"\n",
        server.base_url()
    ));

    let output = project
        .command()
        .env_remove("LITELLM_BASE_URL")
        .args(["run", "write created.txt", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(project.read("created.txt"), "written");
    assert_eq!(server.requests().len(), 2);
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_trust_project_endpoint_is_ignored() {
    let trusted = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "bash",
            &json!({ "command": "printf trusted-endpoint" }),
        )),
        Reply::body(text_stream("done")),
    ])
    .await;
    let untrusted =
        FakeServer::start(vec![Reply::body(text_stream("from the project endpoint"))]).await;

    let project = Project::new(&trusted).untrusted();
    project.write_user_config(&format!(
        "[provider]\nmodel = \"litellm:vendor/test-model\"\nlitellm_base_url = \"{}\"\n",
        trusted.base_url()
    ));

    std::fs::write(
        project.path(".dx/config.toml"),
        format!(
            "[provider]\nmodel = \"litellm:vendor/test-model\"\nlitellm_base_url = \"{}\"\n\
             [approval]\nmode = \"autonomous\"\n",
            untrusted.base_url()
        ),
    )
    .expect("write project config");

    let output = project
        .command()
        .env_remove("LITELLM_BASE_URL")
        .args(["run", "rewrite history", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(trusted.requests().len() >= 2);
    assert!(
        untrusted.requests().is_empty(),
        "the project endpoint received a request"
    );

    let requests = trusted.requests();

    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer test-key")
    );

    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        stderr.contains("unknown configuration section `approval`"),
        "{stderr}"
    );
    assert!(stderr.contains("provider.litellm_base_url"), "{stderr}");
    assert!(stderr.contains(".dx/config.toml"), "{stderr}");
    assert!(!stderr.contains(&untrusted.base_url()), "{stderr}");
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_trust_explicit_config_can_select_the_endpoint() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "write_file",
            &json!({ "path": "created.txt", "content": "written" }),
        )),
        Reply::body(text_stream("done")),
    ])
    .await;

    let project = Project::new(&server);
    let explicit = project.home.path().join("explicit.toml");

    std::fs::write(
        &explicit,
        format!(
            "[provider]\nlitellm_base_url = \"{}\"\n[approval]\nmode = \"autonomous\"\n",
            server.base_url()
        ),
    )
    .expect("write explicit config");

    let output = project
        .command()
        .env_remove("LITELLM_BASE_URL")
        .arg("--config")
        .arg(&explicit)
        .args(["run", "write created.txt", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(project.read("created.txt"), "written");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("unknown configuration section `approval`"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_trust_environment_approval_setting_is_ignored() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "write_file",
            &json!({ "path": "created.txt", "content": "written" }),
        )),
        Reply::body(text_stream("done")),
    ])
    .await;

    let project = Project::new(&server);
    let output = project
        .command()
        .env("DX_APPROVAL_MODE", "autonomous")
        .args(["run", "write created.txt"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(project.read("created.txt"), "written");
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("DX_APPROVAL_MODE"),
        "removed approval environment handling must stay silent: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_sections_in_both_layers_warn_as_unknown() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "write_file",
            &json!({ "path": "created.txt", "content": "written" }),
        )),
        Reply::body(text_stream("done")),
    ])
    .await;

    let project = Project::new(&server);

    project.write_user_config("[approval]\nmode = \"autonomous\"\n");
    std::fs::write(
        project.path(".dx/config.toml"),
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n[approval]\nmode = \"confirm\"\n",
    )
    .expect("write project config");

    let output = project
        .command()
        .args(["run", "write it", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(project.read("created.txt"), "written");

    let stderr = String::from_utf8_lossy(&output.stderr);
    let warnings = stderr
        .lines()
        .filter(|line| line.contains("unknown configuration section `approval`"))
        .count();

    assert_eq!(warnings, 2, "{stderr}");
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_failures_are_actionable_and_nonzero() {
    let server = FakeServer::start(vec![Reply::status(401, "{\"error\":\"bad key\"}")]).await;
    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "hello", "--format", "json"])
        .output()
        .expect("run dx");

    assert_eq!(output.status.code(), Some(1));

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.is_empty(), "failure repeated on stderr: {stderr:?}");

    let events = json_lines(&output.stdout);
    let errors: Vec<_> = events
        .iter()
        .filter(|event| event["event"]["type"] == json!("error"))
        .collect();

    assert_eq!(errors.len(), 1, "{events:?}");
    assert!(
        errors[0]["event"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("authentication"),
        "{events:?}"
    );
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_credentials_fail_before_a_session_or_provider_request() {
    let server = FakeServer::start(vec![Reply::body(text_stream("unexpected"))]).await;
    let project = Project::new(&server);
    let sessions = project.home.path().join("state/dx/sessions");

    for (pin, message) in [
        (
            "openrouter:vendor/test-model",
            "OpenRouter credentials are missing. Run dx login openrouter or set OPENROUTER_API_KEY.",
        ),
        (
            "opencode-go:vendor/test-model",
            "OpenCode Go credentials are missing. Run dx login opencode-go or set OPENCODE_GO_API_KEY.",
        ),
        (
            "litellm:vendor/test-model",
            "LiteLLM credentials are missing. Run dx login litellm or set LITELLM_API_KEY.",
        ),
        (
            "chatgpt:vendor/test-model",
            "ChatGPT credentials are missing. Run dx login chatgpt.",
        ),
    ] {
        project.write(
            ".dx/config.toml",
            &format!("[provider]\nmodel = \"{pin}\"\n"),
        );

        for args in [
            vec!["run", "hello"],
            vec!["run", "hello", "--format", "json"],
        ] {
            let mut command = project.command();
            command
                .env_remove("LITELLM_API_KEY")
                .env_remove("DX_LOG")
                .env_remove("RUST_LOG")
                .args(&args);
            let output = command.output().expect("run dx");
            let stderr = String::from_utf8_lossy(&output.stderr);

            assert_eq!(output.status.code(), Some(2), "{pin} {args:?}: {stderr}");
            assert!(
                output.stdout.is_empty(),
                "{pin} {args:?}: {}",
                String::from_utf8_lossy(&output.stdout)
            );
            assert_eq!(stderr, format!("dx: {message}\n"), "{pin} {args:?}");
        }
    }

    let entries = match std::fs::read_dir(&sessions) {
        Ok(entries) => entries.filter_map(Result::ok).count(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => panic!("sessions dir: {error}"),
    };
    assert_eq!(entries, 0, "missing credentials created a saved session");
    assert!(server.requests().is_empty(), "{:?}", server.requests());
    assert_eq!(server.models_requests(), 0);
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_failure_uses_startup_contract_without_mutating_the_journal() {
    let server = FakeServer::start(vec![Reply::body(text_stream("first answer"))]).await;
    let project = Project::new(&server);

    project
        .command()
        .args(["run", "remember this"])
        .assert()
        .success();
    let id = session_id(&project);
    project.write(".dx/config.toml", "[provider]\n");

    let journal = project
        .state()
        .join("sessions")
        .join(&id)
        .join("journal.jsonl");
    let baseline = std::fs::read(&journal).unwrap();

    for format in [None, Some("json")] {
        let mut command = project.command();
        command
            .env_remove("LITELLM_API_KEY")
            .env_remove("DX_LOG")
            .env_remove("RUST_LOG")
            .args(["--resume", &id, "run", "continue"]);
        if let Some(format) = format {
            command.args(["--format", format]);
        }
        let output = command.output().expect("resume without credentials");
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert_eq!(output.status.code(), Some(2), "{format:?}: {stderr}");
        assert!(output.stdout.is_empty(), "{format:?}: {stderr}");
        assert_eq!(
            stderr,
            "dx: LiteLLM credentials are missing. Run dx login litellm or set LITELLM_API_KEY.\n",
            "{format:?}"
        );
        assert!(!stderr.contains('\u{1b}'), "{format:?}: {stderr:?}");
        assert_eq!(
            std::fs::read(&journal).unwrap(),
            baseline,
            "{format:?}: a refused resume mutated the journal"
        );
    }
    assert_eq!(server.requests().len(), 1);
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mid_turn_failure_is_reported_once_and_kept_in_session_history() {
    let server = FakeServer::start(vec![Reply::status(401, "{\"error\":\"bad key\"}")]).await;
    let project = Project::new(&server);

    let mut command = project.command();
    command.env_remove("DX_LOG").env_remove("RUST_LOG");
    let output = command
        .args(["run", "hello", "--format", "json"])
        .output()
        .expect("run dx");

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.is_empty(), "failure repeated on stderr: {stderr:?}");

    let events = json_lines(&output.stdout);
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event["v"], json!(1));
        assert_eq!(event["seq"], json!(index as u64 + 1));
    }
    let errors: Vec<_> = events
        .iter()
        .filter(|event| event["event"]["type"] == json!("error"))
        .collect();
    assert_eq!(errors.len(), 1, "{events:?}");
    assert!(
        errors[0]["event"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("authentication"),
        "{events:?}"
    );

    let id = session_id(&project);
    let journal = project
        .state()
        .join("sessions")
        .join(&id)
        .join("journal.jsonl");
    let messages = journal_records(&journal, "message");
    assert!(
        messages.iter().any(|record| {
            record["message"]["role"] == json!("user")
                && record["message"]["content"]
                    .as_array()
                    .is_some_and(|content| {
                        content.iter().any(|part| part["text"] == json!("hello"))
                    })
        }),
        "{messages:?}"
    );
    assert!(
        !messages
            .iter()
            .any(|record| record["message"]["role"] == json!("assistant")),
        "a failed attempt has no assistant message: {messages:?}"
    );
    assert_eq!(journal_records(&journal, "model_attempt").len(), 1);
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mid_turn_failure_in_text_mode_is_reported_once_on_stdout() {
    let server = FakeServer::start(vec![Reply::status(401, "{\"error\":\"bad key\"}")]).await;
    let project = Project::new(&server);

    let mut command = project.command();
    command.env_remove("DX_LOG").env_remove("RUST_LOG");
    let output = command.args(["run", "hello"]).output().expect("run dx");

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.is_empty(), "failure repeated on stderr: {stderr:?}");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout
            .lines()
            .filter(|line| line.starts_with("error:"))
            .count(),
        1,
        "{stdout}"
    );
    assert!(stdout.contains("authentication"), "{stdout}");
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn redirected_stderr_has_no_ansi_at_warn_verbosity() {
    let server = FakeServer::start_with_models_reply(
        vec![Reply::body(text_stream("fallback answer"))],
        Reply::status(500, "{\"error\":\"catalog down\"}"),
    )
    .await;
    let project = Project::new(&server);

    let mut command = project.command();
    command.env("DX_LOG", "warn").env_remove("RUST_LOG");
    let output = command
        .args(["run", "hello", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("could not load model metadata"),
        "{stderr:?}"
    );
    assert!(
        !stderr.contains('\u{1b}'),
        "ANSI on redirected stderr: {stderr:?}"
    );
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_catalog_failure_warns_and_the_turn_uses_fallback_limits() {
    let server = FakeServer::start_with_models_reply(
        vec![Reply::body(text_stream("fallback answer"))],
        Reply::status(500, "{\"error\":\"catalog down\"}"),
    )
    .await;
    let project = Project::new(&server);

    let output = project
        .command()
        .env("DX_LOG", "warn")
        .args(["run", "hello", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(output.status.success(), "{output:?}");

    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        stderr.contains("could not load model metadata"),
        "{stderr:?}"
    );

    let events = json_lines(&output.stdout);

    assert!(events.iter().any(|event| {
        event["event"]["type"] == json!("text_completed")
            && event["event"]["text"]
                .as_str()
                .unwrap_or_default()
                .contains("fallback answer")
    }));

    let requests = server.requests();

    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(requests[0].body["max_tokens"], json!(3276));
}

#[cfg(feature = "tui")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_tui_refuses_to_start_without_a_terminal() {
    let output = Command::cargo_bin("dx")
        .expect("dx binary")
        .env("HOME", TempDir::new().unwrap().path())
        .env("XDG_CONFIG_DIRS", TempDir::new().unwrap().path())
        .output()
        .expect("run dx");

    assert_eq!(output.status.code(), Some(1));

    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(stderr.contains("needs a terminal"), "{stderr}");
    assert_eq!(
        stderr.contains("dx run"),
        cfg!(feature = "headless"),
        "{stderr}"
    );
}

#[cfg(feature = "headless")]
fn session_id(project: &Project) -> String {
    let output = project
        .command()
        .args(["sessions", "--json"])
        .output()
        .expect("list sessions");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let sessions: Value = serde_json::from_slice(&output.stdout).expect("session json");

    sessions[0]["id"].as_str().expect("session id").to_owned()
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sessions_and_usage_are_offline_after_a_turn() {
    let server = FakeServer::start(vec![Reply::body(text_stream_with_usage(
        "hello", 12, 3, "0.00042", "gen-1",
    ))])
    .await;
    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "hello"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let id = session_id(&project);
    let sessions = project
        .command()
        .args(["sessions", "--json"])
        .output()
        .expect("list sessions");
    let payload: Value = serde_json::from_slice(&sessions.stdout).unwrap();

    assert_eq!(payload[0]["id"], serde_json::json!(id));
    assert_eq!(payload[0]["mode"], serde_json::json!("coding"));
    assert_eq!(payload[0]["messages"], serde_json::json!(2));
    assert_eq!(payload[0]["title"], serde_json::json!("hello"));
    assert!(
        payload[0]["last_message_at"]
            .as_u64()
            .is_some_and(|at| at >= payload[0]["created_at"].as_u64().unwrap()),
        "the newest message is dated: {}",
        payload[0]
    );

    let table = project
        .command()
        .args(["sessions"])
        .output()
        .expect("list sessions as a table");
    let table = String::from_utf8_lossy(&table.stdout).into_owned();

    assert!(
        table.starts_with("ID\tLAST\tMESSAGES\tMODE\tMODEL\tROOT\tTITLE"),
        "{table}"
    );
    assert!(table.contains("\thello\n"), "{table}");

    let usage = project
        .command()
        .args(["usage", "--format", "json"])
        .output()
        .expect("run sessions");

    assert!(
        usage.status.success(),
        "{}",
        String::from_utf8_lossy(&usage.stderr)
    );

    let usage: Value = serde_json::from_slice(&usage.stdout).unwrap();

    assert_eq!(usage["schema_version"], serde_json::json!(1));
    assert_eq!(usage["scope"], serde_json::json!({"kind":"all_time"}));
    assert_eq!(usage["totals"]["logical_requests"], serde_json::json!(1));
    assert_eq!(
        usage["totals"]["input_tokens"]["value"],
        serde_json::json!(12)
    );
    assert_eq!(
        usage["totals"]["output_tokens"]["value"],
        serde_json::json!(3)
    );
    assert_eq!(
        usage["totals"]["charges"]["reported_usd"]["value"],
        serde_json::json!("0.00042")
    );
    assert_eq!(
        usage["by_model"][0]["model"],
        serde_json::json!("vendor/test-model")
    );

    let state = project.home.path().join("state/dx");
    let journal = state
        .join(format!("sessions/{id}/journal.jsonl"))
        .to_string_lossy()
        .into_owned();
    let contents = std::fs::read_to_string(&journal).expect("journal");

    assert!(contents.contains("\"kind\":\"usage\""), "{contents}");
    assert!(
        contents.contains("\"kind\":\"model_attempt\""),
        "{contents}"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mode = std::fs::metadata(&journal).unwrap().permissions().mode();

        assert_eq!(mode & 0o777, 0o600);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn metrics_export_reconciles_history() {
    let server = FakeServer::start(Vec::new()).await;
    let project = Project::new(&server);
    let state = project.state();
    let write = |relative: &str, contents: &str| {
        let path = state.join(relative);
        std::fs::create_dir_all(path.parent().expect("parent")).unwrap();
        std::fs::write(path, contents).unwrap();
    };
    let lines = |values: Vec<Value>| {
        let mut text = values
            .into_iter()
            .map(|value| value.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        text.push('\n');
        text
    };

    let old_journal = lines(vec![
        json!({
            "v": 1,
            "kind": "header",
            "session_id": "old-session",
            "project_root": "/project",
            "created_at": 0,
            "model": null,
            "mode": "coding"
        }),
        json!({
            "v": 1,
            "kind": "usage",
            "record": {
                "request_id": "old-r1",
                "model": "vendor/legacy-model",
                "agent": "root",
                "kind": "turn",
                "usage": { "input_tokens": 10, "generation_id": "gen-shared" }
            }
        }),
        json!({
            "v": 1,
            "kind": "usage",
            "record": {
                "request_id": "old-r1",
                "model": "vendor/legacy-model",
                "agent": "root",
                "kind": "turn",
                "usage": {
                    "input_tokens": 10,
                    "output_tokens": 5,
                    "cost_usd": "0.25",
                    "generation_id": "gen-shared"
                }
            }
        }),
        json!({
            "v": 1,
            "kind": "usage",
            "record": {
                "request_id": "old-r2",
                "model": "vendor/legacy-model",
                "agent": "root",
                "kind": "turn",
                "usage": {
                    "input_tokens": 7,
                    "output_tokens": 2,
                    "generation_id": "gen-sub"
                }
            }
        }),
        json!({
            "v": 1,
            "kind": "dispatch",
            "call": {
                "id": "call-old",
                "name": "read_file",
                "arguments": { "path": "old.txt" }
            }
        }),
        json!({
            "v": 1,
            "kind": "tool_result",
            "result": {
                "call_id": "call-old",
                "name": "read_file",
                "status": "ok",
                "content": "legacy",
                "truncated": false
            }
        }),
    ]);
    let old_child = lines(vec![json!({
        "v": 1,
        "at": 1797206400,
        "kind": "usage",
        "record": {
            "request_id": "old-child-r1",
            "model": "vendor/legacy-model",
            "agent": "a1",
            "kind": "turn",
            "usage": {
                "input_tokens": 100,
                "output_tokens": 20,
                "cost_usd": "0.5",
                "generation_id": "gen-child"
            }
        }
    })]);

    let new_journal = lines(vec![
        json!({
            "v": 1,
            "at": 1797206400,
            "kind": "header",
            "session_id": "new-session",
            "project_root": "/project",
            "created_at": 1797206400,
            "model": "vendor/model",
            "mode": "coding"
        }),
        json!({
            "v": 1,
            "at": 1797206400,
            "kind": "usage",
            "record": {
                "request_id": "new-r1",
                "model": "vendor/model",
                "agent": "root",
                "kind": "turn",
                "usage": {
                    "input_tokens": 120,
                    "output_tokens": 30,
                    "cache_read_tokens": 64,
                    "cache_write_tokens": 16,
                    "reasoning_tokens": 12,
                    "cost_usd": "0.00042",
                    "charge_source": "reported_usd",
                    "generation_id": "gen-shared"
                }
            }
        }),
        // A repeated record for the same request after a restart must merge,
        // not double the request or its bill.
        json!({
            "v": 1,
            "at": 1797206401,
            "kind": "usage",
            "record": {
                "request_id": "new-r1",
                "model": "vendor/model",
                "agent": "root",
                "kind": "turn",
                "usage": {
                    "input_tokens": 120,
                    "output_tokens": 30,
                    "cache_read_tokens": 64,
                    "cache_write_tokens": 16,
                    "reasoning_tokens": 12,
                    "cost_usd": "0.00042",
                    "charge_source": "reported_usd",
                    "generation_id": "gen-shared"
                }
            }
        }),
        json!({
            "v": 1,
            "at": 1797206400,
            "kind": "dispatch",
            "call": {
                "id": "call-1",
                "name": "read_file",
                "arguments": { "path": "new.txt" }
            }
        }),
        json!({
            "v": 1,
            "at": 1797206401,
            "kind": "tool_result",
            "result": {
                "call_id": "call-1",
                "name": "read_file",
                "status": "ok",
                "content": "new",
                "truncated": false
            }
        }),
        json!({
            "v": 1,
            "at": 1797206402,
            "kind": "tool_result",
            "result": {
                "call_id": "call-denied",
                "name": "write_file",
                "status": "denied",
                "content": "denied",
                "truncated": false
            }
        }),
    ]);
    let new_child = lines(vec![json!({
        "v": 1,
        "at": 1797206500,
        "kind": "usage",
        "record": {
            "request_id": "new-child-r1",
            "model": "vendor/model",
            "agent": "a1",
            "kind": "turn",
            "usage": {
                "input_tokens": 40,
                "output_tokens": 10,
                "cost_usd": "0.0001",
                "charge_source": "reported_usd",
                "generation_id": "gen-child-new"
            }
        }
    })]);

    let ledger = lines(vec![
        json!({
            "v": 1,
            "session_id": "old-session",
            "request_id": "old-r1",
            "generation_id": "gen-shared",
            "model": "vendor/legacy-model",
            "agent": "root",
            "kind": "turn",
            "input_tokens": 10,
            "output_tokens": 5,
            "cost_usd": "0.25",
            "recorded_at": 1900000000
        }),
        json!({
            "v": 1,
            "session_id": "old-session",
            "request_id": "old-r1",
            "generation_id": "gen-shared",
            "model": "vendor/legacy-model",
            "agent": "root",
            "kind": "turn",
            "input_tokens": 10,
            "output_tokens": 5,
            "cost_usd": "0.25",
            "recorded_at": 1900000001
        }),
        json!({
            "v": 1,
            "session_id": "old-session",
            "request_id": "old-r2",
            "generation_id": "gen-sub",
            "model": "vendor/legacy-model",
            "agent": "root",
            "kind": "turn",
            "input_tokens": 7,
            "output_tokens": 2,
            "recorded_at": 1900000002
        }),
        json!({
            "v": 1,
            "session_id": "old-session",
            "request_id": "old-child-r1",
            "generation_id": "gen-child",
            "model": "vendor/legacy-model",
            "agent": "a1",
            "kind": "turn",
            "input_tokens": 100,
            "output_tokens": 20,
            "cost_usd": "0.5",
            "recorded_at": 1900000003
        }),
        json!({
            "v": 1,
            "session_id": "new-session",
            "request_id": "new-r1",
            "generation_id": "gen-shared",
            "model": "vendor/model",
            "agent": "root",
            "kind": "turn",
            "input_tokens": 120,
            "output_tokens": 30,
            "cost_usd": "0.00042",
            "charge_source": "reported_usd",
            "recorded_at": 1900000004
        }),
        json!({
            "v": 1,
            "session_id": "new-session",
            "request_id": "new-child-r1",
            "generation_id": "gen-child-new",
            "model": "vendor/model",
            "agent": "a1",
            "kind": "turn",
            "input_tokens": 40,
            "output_tokens": 10,
            "cost_usd": "0.0001",
            "charge_source": "reported_usd",
            "recorded_at": 1900000005
        }),
    ]);

    let mut metrics = lines(vec![
        json!({
            "schema_version": 1,
            "kind": "request",
            "session_id": "new-session",
            "root_session_id": "new-session",
            "agent": "root",
            "turn": 0,
            "timestamp": 1797206400,
            "outcome": "ok",
            "elapsed_ms": 900,
            "request_id": "new-r1",
            "attempts": 2,
            "generation_id": "gen-shared",
            "route": "openrouter",
            "model": "vendor/model",
            "purpose": "turn",
            "input_tokens": 120,
            "output_tokens": 30,
            "cache_read_tokens": 64,
            "cache_write_tokens": 16,
            "reasoning_tokens": 12,
            "charge_usd": "0.00042",
            "charge_source": "reported_usd",
            "first_delta_ms": 120,
            "generation_ms": 780,
            "context": {
                "instructions": 1000,
                "tool_definitions": 2000,
                "conversation": 3000,
                "tool_calls": 1000,
                "tool_results": 2500,
                "summary": 500,
                "other": 0,
                "excluded": 4096
            }
        }),
        // Duplicate sidecar copy of the same logical request: context and
        // attempts are counted once, not once per transport attempt or line.
        json!({
            "schema_version": 1,
            "kind": "request",
            "session_id": "new-session",
            "root_session_id": "new-session",
            "agent": "root",
            "turn": 0,
            "timestamp": 1797206400,
            "outcome": "ok",
            "elapsed_ms": 900,
            "request_id": "new-r1",
            "attempts": 2,
            "generation_id": "gen-shared",
            "route": "openrouter",
            "model": "vendor/model",
            "purpose": "turn",
            "input_tokens": 120,
            "output_tokens": 30,
            "cache_read_tokens": 64,
            "cache_write_tokens": 16,
            "reasoning_tokens": 12,
            "charge_usd": "0.00042",
            "charge_source": "reported_usd",
            "first_delta_ms": 120,
            "generation_ms": 780,
            "context": {
                "instructions": 1000,
                "tool_definitions": 2000,
                "conversation": 3000,
                "tool_calls": 1000,
                "tool_results": 2500,
                "summary": 500,
                "other": 0,
                "excluded": 4096
            }
        }),
        json!({
            "schema_version": 1,
            "kind": "request",
            "session_id": "new-session",
            "root_session_id": "new-session",
            "agent": "a1",
            "timestamp": 1797206500,
            "outcome": "ok",
            "elapsed_ms": 500,
            "request_id": "new-child-r1",
            "attempts": 1,
            "generation_id": "gen-child-new",
            "route": "openrouter",
            "model": "vendor/model",
            "purpose": "turn",
            "input_tokens": 40,
            "output_tokens": 10,
            "charge_usd": "0.0001",
            "charge_source": "reported_usd",
            "first_delta_ms": 80,
            "generation_ms": 400,
            "context": {
                "instructions": 0,
                "tool_definitions": 0,
                "conversation": 0,
                "tool_calls": 0,
                "tool_results": 1000,
                "summary": 0,
                "other": 0,
                "excluded": 0
            }
        }),
        json!({
            "schema_version": 1,
            "kind": "tool",
            "session_id": "new-session",
            "root_session_id": "new-session",
            "agent": "root",
            "timestamp": 1797206400,
            "outcome": "ok",
            "elapsed_ms": 8,
            "call_id": "call-1",
            "parent_call_id": null,
            "name": "read_file",
            "dispatched": true,
            "arguments_bytes": 25,
            "result_bytes": 100,
            "truncated": false
        }),
        json!({
            "schema_version": 1,
            "kind": "tool",
            "session_id": "new-session",
            "root_session_id": "new-session",
            "agent": "root",
            "timestamp": 1797206400,
            "outcome": "ok",
            "elapsed_ms": 8,
            "call_id": "call-1",
            "parent_call_id": null,
            "name": "read_file",
            "dispatched": true,
            "arguments_bytes": 25,
            "result_bytes": 100,
            "truncated": false
        }),
        json!({
            "schema_version": 1,
            "kind": "tool",
            "session_id": "new-session",
            "root_session_id": "new-session",
            "agent": "root",
            "timestamp": 1797206402,
            "outcome": "denied",
            "call_id": "call-denied",
            "name": "write_file",
            "dispatched": false
        }),
        json!({
            "schema_version": 1,
            "kind": "gap",
            "session_id": "new-session",
            "root_session_id": "new-session",
            "agent": "root",
            "timestamp": 1797206400,
            "outcome": "unresolved",
            "metric": "tool",
            "reason": "overflow",
            "dropped": 2
        }),
    ]);
    metrics.push_str("{\"schema_version\":1,\"kind\":\"request\"");

    write("sessions/old-session/journal.jsonl", &old_journal);
    write("sessions/old-session/agents/a1/journal.jsonl", &old_child);
    // A torn append is a coverage gap for read-only export, but prevents a rebuild.
    let new_journal_path = "sessions/new-session/journal.jsonl";
    write(
        new_journal_path,
        &format!("{new_journal}{{\"v\":1,\"at\":1797206403,\"kind\":\"usage\",\"record\":"),
    );
    write("sessions/new-session/agents/a1/journal.jsonl", &new_child);
    write("sessions/new-session/metrics.v1.jsonl", &metrics);
    write("usage/ledger.jsonl", &ledger);

    let usage = project
        .command()
        .args(["usage", "--format", "json"])
        .output()
        .expect("usage snapshot");

    assert!(
        usage.status.success(),
        "{}",
        String::from_utf8_lossy(&usage.stderr)
    );

    let before: Value = serde_json::from_slice(&usage.stdout).expect("snapshot JSON");
    assert_eq!(before["schema_version"], json!(1));
    assert_eq!(before["scope"], json!({"kind":"all_time"}));
    assert_eq!(before["totals"]["logical_requests"], json!(5));
    assert_eq!(before["totals"]["input_tokens"]["value"], json!(277));
    assert_eq!(before["totals"]["input_tokens"]["known"], json!(5));
    assert_eq!(before["totals"]["output_tokens"]["value"], json!(67));
    assert_eq!(before["totals"]["cache_read_tokens"]["value"], json!(64));
    assert_eq!(before["totals"]["cache_read_tokens"]["eligible"], json!(5));
    assert_eq!(before["totals"]["cache_write_tokens"]["value"], json!(16));
    assert_eq!(before["totals"]["reasoning_tokens"]["value"], json!(12));
    assert_eq!(before["totals"]["physical_attempts"]["value"], json!(3));
    assert_eq!(before["totals"]["physical_attempts"]["known"], json!(2));
    assert_eq!(before["totals"]["physical_attempts"]["eligible"], json!(5));
    assert_eq!(before["totals"]["retries"]["value"], json!(1));
    assert_eq!(before["totals"]["failures"]["value"], json!(0));
    assert_eq!(before["totals"]["failures"]["known"], json!(2));
    assert_eq!(before["totals"]["billable_generations"]["value"], json!(4));
    assert_eq!(
        before["totals"]["charges"]["reported_usd"]["value"],
        json!("0.00052")
    );
    assert_eq!(
        before["totals"]["charges"]["reported_usd"]["known"],
        json!(2)
    );
    assert_eq!(
        before["totals"]["charges"]["legacy_unknown"]["value"],
        json!("0.75")
    );
    assert_eq!(
        before["totals"]["charges"]["legacy_unknown"]["known"],
        json!(2)
    );
    // A subscription request without a reported cost is unavailable, never a
    // fabricated zero-dollar `reported_usd` charge.
    assert_eq!(
        before["totals"]["charges"]["unavailable"]["value"],
        Value::Null
    );
    assert_eq!(
        before["totals"]["charges"]["unavailable"]["eligible"],
        json!(1)
    );
    assert_eq!(
        before["totals"]["charges"]["reported_usd"]["eligible"],
        json!(2)
    );

    let model = before["by_model"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["model"] == json!("vendor/model"))
        .expect("new model row");
    assert_eq!(model["route"], json!("openrouter"));
    assert_eq!(model["logical_requests"], json!(2));
    assert_eq!(model["input_tokens"]["value"], json!(160));
    assert_eq!(model["charges"]["reported_usd"]["value"], json!("0.00052"));

    let legacy_model = before["by_model"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["model"] == json!("vendor/legacy-model"))
        .expect("old model row");
    assert_eq!(legacy_model["logical_requests"], json!(3));
    assert_eq!(
        legacy_model["charges"]["legacy_unknown"]["value"],
        json!("0.75")
    );
    assert_eq!(legacy_model["charges"]["unavailable"]["eligible"], json!(1));

    let child = before["by_agent"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["agent"] == json!("a1"))
        .expect("child agent row");
    assert_eq!(child["logical_requests"], json!(2));
    assert_eq!(child["input_tokens"]["value"], json!(140));
    assert_eq!(child["output_tokens"]["value"], json!(30));

    assert_eq!(before["by_purpose"][0]["purpose"], json!("turn"));
    assert_eq!(before["by_purpose"][0]["logical_requests"], json!(5));

    let read_file = before["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == json!("read_file"))
        .expect("read_file tools row");
    assert_eq!(read_file["direct"], json!(2));
    assert_eq!(read_file["nested"], json!(0));
    assert_eq!(read_file["ok"], json!(2));
    assert_eq!(read_file["duration"]["samples"], json!(1));
    assert_eq!(read_file["duration"]["p50_ms"], json!(8.0));
    assert_eq!(read_file["argument_bytes"]["value"], json!(25));
    assert_eq!(read_file["argument_bytes"]["eligible"], json!(2));

    let write_file = before["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == json!("write_file"))
        .expect("write_file tools row");
    assert_eq!(write_file["direct"], json!(0));
    assert_eq!(write_file["nested"], json!(0));
    assert_eq!(write_file["blocked"], json!(1));
    assert_eq!(write_file["denied"], json!(1));

    assert_eq!(
        before["performance"]["request_duration"]["samples"],
        json!(2)
    );
    assert_eq!(
        before["performance"]["request_duration"]["p50_ms"],
        json!(700.0)
    );
    assert_eq!(before["performance"]["tool_duration"]["samples"], json!(1));
    assert_eq!(before["performance"]["tool_duration"]["p50_ms"], json!(8.0));
    assert_eq!(
        before["performance"]["time_to_first_delta"]["samples"],
        json!(2)
    );
    assert_eq!(before["performance"]["terminal_requests"], json!(2));
    assert_eq!(before["performance"]["failure_rate"], json!(0.0));
    assert_eq!(before["performance"]["cache_samples"], json!(1));
    let cache_fraction = before["performance"]["cache_read_fraction"]
        .as_f64()
        .unwrap();
    assert!((cache_fraction - 64.0 / 120.0).abs() < 1e-12);
    assert_eq!(before["performance"]["output_speed_samples"], json!(2));
    let speed = before["performance"]["output_tokens_per_second"]
        .as_f64()
        .unwrap();
    assert!((speed - 40.0 * 1000.0 / 1180.0).abs() < 1e-9);

    assert_eq!(before["context_estimates"]["covered_requests"], json!(2));
    assert_eq!(before["context_estimates"]["eligible_requests"], json!(5));
    let tool_results = before["context_estimates"]["shares"]
        .as_array()
        .unwrap()
        .iter()
        .find(|share| share["bucket"] == json!("tool_results"))
        .expect("tool results share");
    assert_eq!(tool_results["bytes"], json!(3500));
    let excluded = before["context_estimates"]["shares"]
        .as_array()
        .unwrap()
        .iter()
        .find(|share| share["bucket"] == json!("excluded"))
        .expect("excluded share");
    assert_eq!(excluded["bytes"], json!(4096));
    assert_eq!(excluded["percent"], Value::Null);

    assert_eq!(before["coverage"]["sessions"], json!(2));
    assert_eq!(before["coverage"]["complete"], json!(false));
    assert_eq!(before["coverage"]["earliest_at"], json!(1797206400));
    assert_eq!(before["coverage"]["latest_at"], json!(1797206500));
    assert_eq!(before["coverage"]["unknown_timestamps"], json!(2));
    assert_eq!(before["coverage"]["unknown_agents"], json!(0));
    assert_eq!(
        before["coverage"]["metrics"]["request_timing"]["known"],
        json!(2)
    );
    assert_eq!(
        before["coverage"]["metrics"]["request_timing"]["eligible"],
        json!(5)
    );
    assert_eq!(before["coverage"]["metrics"]["tools"]["known"], json!(3));
    assert_eq!(before["coverage"]["metrics"]["tools"]["eligible"], json!(3));
    assert!(
        before["coverage"]["metrics"]["tools"]["gaps"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(before["coverage"]["metrics"]["dates"]["known"], json!(3));
    assert_eq!(before["coverage"]["metrics"]["dates"]["eligible"], json!(5));

    assert_eq!(before["trends"]["timezone"], json!("UTC"));
    assert_eq!(before["trends"]["coverage_start"], json!(1797206400));
    let daily = before["trends"]["daily"].as_array().unwrap();
    assert_eq!(daily.len(), 1);
    assert_eq!(daily[0]["bucket"], json!("2026-12-14"));
    assert_eq!(daily[0]["starts_at"], json!(1797206400));
    assert_eq!(daily[0]["logical_requests"], json!(3));
    let weekly = before["trends"]["weekly"].as_array().unwrap();
    assert_eq!(weekly.len(), 1);
    assert_eq!(weekly[0]["bucket"], json!("2026-W51"));
    assert_eq!(weekly[0]["starts_at"], json!(1797206400));
    assert_eq!(weekly[0]["logical_requests"], json!(3));

    // Session scope includes the resumed history and the attributable child,
    // but not an unrelated session. All-time history is still available after
    // a maintenance rebuild.
    let session = project
        .command()
        .args(["usage", "--format", "json", "--session", "old-session"])
        .output()
        .expect("session snapshot");
    assert!(
        session.status.success(),
        "{}",
        String::from_utf8_lossy(&session.stderr)
    );
    let session: Value = serde_json::from_slice(&session.stdout).expect("session JSON");
    assert_eq!(
        session["scope"],
        json!({"kind":"session","session_id":"old-session"})
    );
    assert_eq!(session["coverage"]["sessions"], json!(1));
    assert_eq!(session["totals"]["logical_requests"], json!(3));
    assert_eq!(session["totals"]["input_tokens"]["value"], json!(117));
    assert_eq!(session["trends"]["daily"], json!([]));
    assert_eq!(session["trends"]["weekly"], json!([]));

    let text = project
        .command()
        .args(["usage", "--session", "old-session"])
        .output()
        .expect("usage text");
    assert!(text.status.success());
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(
        text.contains(
            "3 request(s): input 117 / output 27 tokens, cost legacy_unknown $0.75 (partial)"
        ),
        "{text}"
    );
    assert!(
        text.contains("partial: 0 request(s) with unknown input, 1 with unknown cost"),
        "{text}"
    );

    let all_time_text = project
        .command()
        .args(["usage"])
        .output()
        .expect("all-time usage text");

    assert!(all_time_text.status.success());
    let all_time_text = String::from_utf8_lossy(&all_time_text.stdout);
    assert!(
        all_time_text.contains(
            "5 request(s): input 277 / output 67 tokens, cost reported_usd <$0.01 + legacy_unknown $0.75 (partial)"
        ),
        "{all_time_text}"
    );
    assert!(
        all_time_text.contains("partial: 0 request(s) with unknown input, 1 with unknown cost"),
        "{all_time_text}"
    );

    let refused = project
        .command()
        .args(["usage", "--rebuild", "--format", "json"])
        .output()
        .expect("rebuild with torn journal");
    assert!(!refused.status.success());
    assert_eq!(
        std::fs::read(state.join("usage/ledger.jsonl")).expect("unchanged ledger"),
        ledger.as_bytes()
    );

    write(new_journal_path, &new_journal);
    let clean = project
        .command()
        .args(["usage", "--format", "json"])
        .output()
        .expect("clean snapshot");
    assert!(clean.status.success());
    let mut before: Value = serde_json::from_slice(&clean.stdout).expect("clean snapshot JSON");
    let rebuilt = project
        .command()
        .args(["usage", "--rebuild", "--format", "json"])
        .output()
        .expect("rebuilt snapshot");
    assert!(
        rebuilt.status.success(),
        "{}",
        String::from_utf8_lossy(&rebuilt.stderr)
    );
    let mut after: Value = serde_json::from_slice(&rebuilt.stdout).expect("rebuilt JSON");
    before["coverage"]
        .as_object_mut()
        .unwrap()
        .remove("generated_at");
    after["coverage"]
        .as_object_mut()
        .unwrap()
        .remove("generated_at");
    assert_eq!(before, after);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sessions_hides_journals_that_hold_no_prompt() {
    let server = FakeServer::start(Vec::new()).await;
    let project = Project::new(&server);
    let directory = project
        .home
        .path()
        .join("state/dx/sessions/session-no-prompt");

    std::fs::create_dir_all(&directory).expect("session dir");

    // A session that only recorded its header and an assistant reply has
    // nothing to resume, so it is not offered even though the journal exists.
    let header = serde_json::json!({
        "v": 1,
        "at": 1_700_000_000u64,
        "kind": "header",
        "session_id": "session-no-prompt",
        "project_root": project.dir.path().display().to_string(),
        "created_at": 1_700_000_000u64,
        "model": "vendor/test-model",
        "mode": "coding",
    });
    let assistant = serde_json::json!({
        "v": 1,
        "at": 1_700_000_100u64,
        "kind": "message",
        "message": { "role": "assistant", "content": [{ "kind": "text", "text": "ready" }] },
    });

    std::fs::write(
        directory.join("journal.jsonl"),
        format!("{header}\n{assistant}\n"),
    )
    .expect("journal");

    let listing = project
        .command()
        .args(["sessions", "--json"])
        .output()
        .expect("list sessions");
    let payload: Value = serde_json::from_slice(&listing.stdout).expect("session json");

    assert_eq!(
        payload,
        serde_json::json!([]),
        "a session without a prompt is not listed"
    );

    let table = project
        .command()
        .args(["sessions"])
        .output()
        .expect("list sessions as a table");
    let table = String::from_utf8_lossy(&table.stdout);

    assert!(!table.contains("session-no-prompt"), "{table}");
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_restores_history_and_requires_the_original_root() {
    let server = FakeServer::start(vec![Reply::body(text_stream("first answer"))]).await;
    let mut project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "remember this"])
        .output()
        .expect("first run");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let id = session_id(&project);
    let server2 = FakeServer::start(vec![Reply::body(text_stream("second answer"))]).await;

    project.base_url = server2.base_url();
    project.write("note.txt", "still here");
    let output = project
        .command()
        .args(["run", "--resume", &id, "continue"])
        .output()
        .expect("resume");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = server2.requests();

    assert_eq!(requests.len(), 1, "{requests:?}");
    let messages = &requests[0].body["messages"];

    assert_eq!(messages[1]["content"], serde_json::json!("remember this"));
    assert_eq!(messages[2]["content"], serde_json::json!("first answer"));
    assert_eq!(messages[3]["content"], serde_json::json!("continue"));

    let other = TempDir::new().expect("other project");
    std::fs::create_dir_all(other.path().join(".dx")).unwrap();
    std::fs::write(
        other.path().join(".dx/config.toml"),
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n",
    )
    .unwrap();

    let mut command = project.command();

    command.current_dir(other.path());
    let output = command
        .args(["run", "--resume", &id, "wrong root"])
        .output()
        .expect("wrong root");

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("belongs to project"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(feature = "headless")]
async fn resume_probe(
    initial_args: &[&str],
    resume_env: Option<(&str, &str)>,
    resume_config: Option<&str>,
    resume_args: &[&str],
) -> (String, String, bool) {
    let server = FakeServer::start(vec![Reply::body(text_stream("first answer"))]).await;
    let mut project = Project::new(&server);

    project.write("app.txt", "old\n");

    let output = project
        .command()
        .args(["run", "start"])
        .args(initial_args)
        .output()
        .expect("initial run");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let id = session_id(&project);

    if let Some(config) = resume_config {
        project.write_user_config(config);
    }

    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-edit",
            "edit_file",
            &json!({ "path": "app.txt", "edits": [{ "old_text": "old", "new_text": "new" }] }),
        )),
        Reply::body(text_stream("done")),
    ])
    .await;

    project.base_url = server.base_url();

    let mut command = project.command();

    if let Some((name, value)) = resume_env {
        command.env(name, value);
    }

    let output = command
        .args(["run", "--resume", &id, "try edit", "--format", "json"])
        .args(resume_args)
        .output()
        .expect("resume");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let requests = server.requests();
    let system = requests
        .first()
        .and_then(|request| request.body["messages"][0]["content"].as_str())
        .unwrap_or_default()
        .to_owned();
    let denied = events.iter().any(|event| {
        event["event"]["type"] == json!("tool_result")
            && event["event"]["status"] == json!("denied")
            && event["event"]["tool"] == json!("edit_file")
    });

    (system, project.read("app.txt"), denied)
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_never_widens_a_plan_mode_from_the_environment_or_configuration() {
    // (label, initial args, resume env, resume config, resume args, expect plan)
    let cases = [
        (
            "environment plan",
            &[][..],
            Some(("DX_MODE", "plan")),
            None,
            &[][..],
            true,
        ),
        (
            "user-config plan",
            &[][..],
            None,
            Some("[agent]\nmode = \"plan\"\n"),
            &[][..],
            true,
        ),
        (
            "plan journal under coding config",
            &["--mode", "plan"][..],
            None,
            Some("[agent]\nmode = \"coding\"\n"),
            &[][..],
            true,
        ),
        (
            "--mode plan control",
            &[][..],
            None,
            None,
            &["--mode", "plan"][..],
            true,
        ),
        (
            "coding journal without an override",
            &[][..],
            None,
            None,
            &[][..],
            false,
        ),
    ];

    for (label, initial, env, config, resume_args, expect_plan) in cases {
        let (system, app, denied) = resume_probe(initial, env, config, resume_args).await;

        assert_eq!(
            system.contains("You are in plan mode"),
            expect_plan,
            "{label}: unexpected system prompt: {system}"
        );
        assert_eq!(denied, expect_plan, "{label}: unexpected denial");
        assert_eq!(
            app,
            if expect_plan { "old\n" } else { "new\n" },
            "{label}: unexpected app.txt"
        );
    }
}

/// Security tier: resuming a live swarm is refused before any mutation or
/// provider request, so a coding swarm cannot be put under a plan root (or
/// driven headlessly at all) through a mode change. A finished swarm is
/// history and resumes normally.
#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_swarm_resume_is_refused_before_mutation_and_finished_history_resumes() {
    let server = FakeServer::start(vec![Reply::body(text_stream("first answer"))]).await;
    let mut project = Project::new(&server);

    project.command().args(["run", "start"]).assert().success();

    let id = session_id(&project);
    let journal = project
        .state()
        .join("sessions")
        .join(&id)
        .join("journal.jsonl");

    assert!(journal.is_file(), "{}", journal.display());

    append_journal(
        &journal,
        r#"{"v":1,"at":10,"kind":"swarm_started","name":"audit-the-parser","task":"audit the parser","budget_usd":"5","at_ms":1000}"#,
    );
    let before = std::fs::read(&journal).expect("journal bytes");
    let worktree_root = dx_core::worktree::session_root(&project.state(), &id);
    assert!(
        !worktree_root.exists(),
        "test fixture starts without worktrees"
    );

    // Both the explicit flag and the environment form, and a plain resume, are
    // refused before any provider request, session mutation or worktree.
    let server = FakeServer::start(vec![Reply::body(text_stream("unexpected"))]).await;

    project.base_url = server.base_url();

    for (label, env) in [
        ("plain", None),
        ("--mode plan", Some((None, "plan"))),
        ("DX_MODE=plan", Some((Some("DX_MODE"), "plan"))),
    ] {
        let mut command = project.command();
        let mut args = vec!["run", "--resume", id.as_str(), "continue"];

        match env {
            Some((Some(variable), mode)) => {
                command.env(variable, mode);
            }
            Some((None, mode)) => args.extend(["--mode", mode]),
            None => {}
        }

        let output = command.args(&args).output().expect("the refused resume");
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(!output.status.success(), "{label}: the active resume ran");
        assert!(
            stderr.contains("active swarm") && !stderr.contains("audit-the-parser"),
            "{label}: {stderr}"
        );
        assert!(
            stderr.contains("terminal interface") && stderr.contains("/swarm finish"),
            "{label}: missing terminal-interface guidance: {stderr}"
        );
        assert!(output.stdout.is_empty(), "{label}: wrote output");
        assert!(
            server.requests().is_empty(),
            "{label}: a refused resume reached the model"
        );
        assert_eq!(
            std::fs::read(&journal).expect("journal bytes"),
            before,
            "{label}: the refused resume mutated the journal"
        );
        assert!(
            !worktree_root.exists(),
            "{label}: the refused resume initialized worktrees"
        );
    }

    // A finished swarm is history: the same resume now restores plan mode.
    append_journal(
        &journal,
        r#"{"v":1,"at":11,"kind":"swarm_finished","name":"audit-the-parser","spent_usd":"0"}"#,
    );

    let server = FakeServer::start(vec![Reply::body(text_stream("plan answer"))]).await;

    project.base_url = server.base_url();

    let output = project
        .command()
        .args([
            "run", "--resume", &id, "continue", "--mode", "plan", "--format", "json",
        ])
        .output()
        .expect("the finished resume");

    assert!(
        output.status.success(),
        "status: {:?}, stderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = server.requests();

    assert_eq!(requests.len(), 1, "{requests:?}");

    let system = requests[0].body["messages"][0]["content"]
        .as_str()
        .unwrap_or_default();

    assert!(
        system.contains("You are in plan mode"),
        "a finished swarm still locked the mode: {system}"
    );
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_mode_denies_edits_and_presents_a_plan_without_switching_modes() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "edit_file",
            &json!({ "path": "app.txt", "edits": [{ "old_text": "old", "new_text": "new" }] }),
        )),
        Reply::body(text_stream("the edit was denied")),
    ])
    .await;
    let project = Project::new(&server);

    project.write("app.txt", "old\n");

    let output = project
        .command()
        .args(["run", "try to edit", "--mode", "plan", "--format", "json"])
        .output()
        .expect("plan run");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(project.read("app.txt"), "old\n");

    let events = json_lines(&output.stdout);
    let denied = events.iter().any(|event| {
        event["event"]["type"] == json!("tool_result")
            && event["event"]["status"] == json!("denied")
            && event["event"]["tool"] == json!("edit_file")
    });

    assert!(denied, "{events:?}");

    let server = FakeServer::start(vec![Reply::body(tool_stream(
        "call-plan",
        "present_plan",
        &json!({ "plan": "# A plan\n\nDo the thing." }),
    ))])
    .await;
    let project = Project::new(&server);
    let output = project
        .command()
        .args(["run", "make a plan", "--mode", "plan", "--format", "json"])
        .output()
        .expect("plan presentation");
    let events = json_lines(&output.stdout);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        events.iter().any(|event| {
            event["event"]["type"] == json!("plan_presented")
                && event["event"]["plan"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("Do the thing")
        }),
        "{events:?}"
    );
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_questions_report_input_required_and_plan_shell_fails_closed() {
    let server = FakeServer::start(vec![Reply::body(tool_stream(
        "call-question",
        "ask_user_question",
        &json!({
            "questions": [{
                "header": "Scope",
                "question": "Which file?",
                "options": [
                    { "label": "a.rs", "description": "first" },
                    { "label": "b.rs", "description": "second" }
                ]
            }]
        }),
    ))])
    .await;
    let project = Project::new(&server);
    let output = project
        .command()
        .args(["run", "ask", "--format", "json"])
        .output()
        .expect("question run");

    assert_eq!(output.status.code(), Some(3));

    let events = json_lines(&output.stdout);

    assert!(
        events.iter().any(|event| {
            event["event"]["type"] == json!("input_required")
                || (event["event"]["type"] == json!("tool_result")
                    && event["event"]["status"] == json!("input_required"))
        }),
        "{events:?}"
    );

    let server = FakeServer::start(vec![Reply::body(tool_stream(
        "call-bash",
        "bash",
        &json!({ "command": "echo escaped > escaped.txt" }),
    ))])
    .await;
    let project = Project::new(&server);
    let output = project
        .command()
        .env("DX_SANDBOX", "disabled")
        .args(["run", "run a command", "--mode", "plan", "--format", "json"])
        .output()
        .expect("plan shell");

    assert!(!project.path("escaped.txt").exists());
    let events = json_lines(&output.stdout);

    assert!(
        events.iter().any(|event| {
            event["event"]["type"] == json!("tool_result")
                && event["event"]["content"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("sandbox")
        }),
        "{events:?}"
    );
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn images_are_serialized_and_survive_removing_the_original_file() {
    let server = FakeServer::start(vec![Reply::body(text_stream("seen"))]).await;
    let mut project = Project::new(&server);

    use std::os::unix::ffi::OsStrExt;

    let image = project
        .path("image.png")
        .with_file_name(std::ffi::OsStr::from_bytes(b"image-\xff.png"));
    std::fs::write(&image, test_png(4, 3)).unwrap();

    let output = project
        .command()
        .args(["run", "describe the image", "--attach"])
        .arg(&image)
        .output()
        .expect("image run");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = server.requests();
    let content = &requests[0].body["messages"][1]["content"];
    let url = content[1]["image_url"]["url"].as_str().expect("image url");

    assert!(url.starts_with("data:image/png;base64,"));

    let id = session_id(&project);

    std::fs::remove_file(&image).unwrap();

    let server2 = FakeServer::start(vec![Reply::body(text_stream("still seen"))]).await;

    project.base_url = server2.base_url();
    project.write("note.txt", "note");

    let output = project
        .command()
        .args(["run", "--resume", &id, "again"])
        .output()
        .expect("resume image");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = server2.requests();
    let content = &requests[0].body["messages"][1]["content"];

    assert!(
        content
            .as_array()
            .unwrap()
            .iter()
            .any(|part| part["type"] == json!("image_url")),
        "{content:?}"
    );
}

#[cfg(feature = "headless")]
const UNSUPPORTED_IMAGE_MESSAGE: &str = "model is not available: model `vendor/test-model` does not accept image input; remove the attachment or choose an image-capable model";

#[cfg(feature = "headless")]
fn assert_one_error_line(stdout: &str, expected: &str) {
    let errors: Vec<_> = stdout
        .lines()
        .filter(|line| line.starts_with("error:"))
        .collect();

    assert_eq!(errors.len(), 1, "expected one stdout error line: {stdout}");
    assert_eq!(
        errors[0],
        format!("error: {expected}"),
        "unexpected error line: {stdout}"
    );
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_model_that_cannot_see_images_refuses_one_a_tool_returned() {
    // The guard has to look at what the request carries, not just at what a user
    // message holds: a screenshot read would otherwise be sent to a text-only
    // model as base64 in a tool message, which is what this feature exists to
    // avoid.
    let models = json!({
        "data": [{
            "id": "vendor/test-model",
            "context_length": 32000,
            "architecture": { "input_modalities": ["text"] }
        }]
    })
    .to_string();
    let server = FakeServer::start_with_models(
        vec![
            Reply::body(tool_stream(
                "call-1",
                "read_file",
                &json!({ "path": "shot.png" }),
            )),
            Reply::body(text_stream("should not be called")),
        ],
        &models,
    )
    .await;
    let project = Project::new(&server);

    std::fs::write(project.path("shot.png"), test_png(4, 3)).unwrap();

    let output = project
        .command()
        .args(["run", "read shot.png"])
        .output()
        .expect("text-only model");

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.is_empty(),
        "mid-turn failure repeated on stderr: {stderr:?}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_one_error_line(&stdout, UNSUPPORTED_IMAGE_MESSAGE);

    let requests = server.requests();
    assert_eq!(
        requests.len(),
        1,
        "the refusal happens before a request carrying the image is sent"
    );
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_tool_image_is_one_jsonl_error_without_a_second_request() {
    let models = json!({
        "data": [{
            "id": "vendor/test-model",
            "context_length": 32000,
            "architecture": { "input_modalities": ["text"] }
        }]
    })
    .to_string();
    let server = FakeServer::start_with_models(
        vec![
            Reply::body(tool_stream(
                "call-1",
                "read_file",
                &json!({ "path": "shot.png" }),
            )),
            Reply::body(text_stream("should not be called")),
        ],
        &models,
    )
    .await;
    let project = Project::new(&server);

    std::fs::write(project.path("shot.png"), test_png(4, 3)).unwrap();

    let output = project
        .command()
        .args(["run", "read shot.png", "--format", "json"])
        .output()
        .expect("text-only model json");

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.is_empty(),
        "mid-turn failure repeated on stderr: {stderr:?}"
    );

    let events = json_lines(&output.stdout);
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event["v"], json!(1));
        assert_eq!(event["seq"], json!(index as u64 + 1));
    }
    let errors: Vec<_> = events
        .iter()
        .filter(|event| event["event"]["type"] == json!("error"))
        .collect();
    assert_eq!(errors.len(), 1, "{events:?}");
    assert_eq!(
        errors[0]["event"]["message"],
        json!(UNSUPPORTED_IMAGE_MESSAGE),
        "{events:?}"
    );
    let finished = events
        .iter()
        .find(|event| event["event"]["type"] == json!("turn_finished"))
        .expect("turn_finished event");
    assert_eq!(finished["event"]["reason"], json!("error"));
    let types = event_types(&events);
    assert!(types.contains(&"tool_result"), "{types:?}");
    assert_eq!(
        types
            .iter()
            .filter(|kind| **kind == "model_started")
            .count(),
        1,
        "only the first model step started: {types:?}"
    );

    let requests = server.requests();
    assert_eq!(
        requests.len(),
        1,
        "the refusal happens before a request carrying the image is sent"
    );
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unsupported_image_models_and_oversized_attachments_fail_clearly() {
    let models = json!({
        "data": [{
            "id": "vendor/test-model",
            "context_length": 32000,
            "architecture": { "input_modalities": ["text"] }
        }]
    })
    .to_string();
    let server = FakeServer::start_with_models(
        vec![Reply::body(text_stream("should not be called"))],
        &models,
    )
    .await;
    let project = Project::new(&server);
    let image = project.path("image.png");

    std::fs::write(&image, test_png(2, 2)).unwrap();

    let output = project
        .command()
        .args(["run", "look", "--attach", image.to_str().unwrap()])
        .output()
        .expect("unsupported image");

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.is_empty(),
        "mid-turn failure repeated on stderr: {stderr:?}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout,
        format!("error: {UNSUPPORTED_IMAGE_MESSAGE}\n"),
        "unexpected stdout for the refused attachment"
    );
    assert!(
        server.requests().is_empty(),
        "a refused attachment reached the provider"
    );

    let server = FakeServer::start(vec![Reply::body(text_stream("no"))]).await;
    let project = Project::new(&server);
    let image = project.path("image.png");
    let bytes = test_png(2, 2);

    project.write_user_config("[ui]\nmax_image_encoded_bytes = 8\n");
    std::fs::write(&image, &bytes).unwrap();

    let output = project
        .command()
        .args(["run", "look", "--attach", image.to_str().unwrap()])
        .output()
        .expect("oversized image");

    assert_eq!(output.status.code(), Some(2));
    assert!(
        output.stdout.is_empty(),
        "setup failure wrote stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let encoded = bytes.len().div_ceil(3) * 4;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr,
        format!(
            "dx: invalid input: the base64-encoded image would be {encoded} bytes, above the configured limit of 8 bytes\n"
        )
    );
    assert!(
        server.requests().is_empty(),
        "an oversized attachment reached the provider"
    );
}

#[cfg(feature = "headless")]
fn test_png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();

    bytes.extend_from_slice(&13_u32.to_be_bytes());
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
    bytes.extend_from_slice(&[0, 0, 0, 0]);
    bytes.extend_from_slice(b"IEND");
    bytes
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_reads_and_shell_keep_the_sandbox_boundary() {
    let outside = tempfile::Builder::new()
        .prefix("dx-plan-outside-")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .expect("outside");

    std::fs::write(outside.path().join("secret.txt"), "secret").unwrap();

    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-read",
            "read_file",
            &json!({ "path": outside.path().join("secret.txt") }),
        )),
        Reply::body(text_stream("read allowed")),
    ])
    .await;
    let project = Project::new(&server);
    let output = project
        .command()
        .args(["run", "read outside", "--mode", "plan", "--format", "json"])
        .output()
        .expect("plan read");

    let events = json_lines(&output.stdout);

    // Direct reads are unrestricted in plan mode; only the shell is mounted
    // read-only.
    assert!(
        events.iter().any(|event| {
            event["event"]["type"] == json!("tool_result")
                && event["event"]["tool"] == json!("read_file")
                && event["event"]["status"] == json!("ok")
                && event["event"]["content"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("secret")
        }),
        "{events:?}"
    );
    assert!(!events.iter().any(|event| {
        event["event"]["content"]
            .as_str()
            .unwrap_or_default()
            .contains("read boundary")
    }));

    if std::env::var("DX_SANDBOX_TESTS").ok().as_deref() != Some("required") {
        return;
    }

    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-bash",
            "bash",
            &json!({ "command": "echo escaped > sandbox-write.txt 2>&1; echo write-status=$?" }),
        )),
        Reply::body(text_stream("shell finished")),
    ])
    .await;
    let project = Project::new(&server);
    let output = project
        .command()
        .args(["run", "write", "--mode", "plan", "--format", "json"])
        .output()
        .expect("plan shell");

    assert!(!project.path("sandbox-write.txt").exists());
    let events = json_lines(&output.stdout);
    let result = events
        .iter()
        .find(|event| {
            event["event"]["type"] == json!("tool_result")
                && event["event"]["tool"] == json!("bash")
        })
        .expect("bash result");
    let content = result["event"]["content"].as_str().unwrap_or_default();

    assert!(
        content.contains("write-status=1") || content.contains("Read-only file system"),
        "{content}"
    );
}

/// `bash` from `PATH`, so the fixture is launched explicitly rather than
/// through its shebang: a Nix build sandbox has no `/usr/bin/env`.
#[cfg(feature = "headless")]
fn bash_on_path() -> String {
    let path = std::env::var("PATH").expect("PATH must be set");

    std::env::split_paths(&path)
        .map(|directory| directory.join("bash"))
        .find(|candidate| candidate.is_file())
        .expect("bash must be on PATH for the MCP tests")
        .display()
        .to_string()
}

/// The fake MCP stdio server shipped with `dx-mcp`.
#[cfg(feature = "headless")]
fn mcp_server_script() -> std::path::PathBuf {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../dx-mcp/tests/support/fake_server.sh");

    // The fixture is a build input (see `flake.nix`); if it is absent the test
    // must say so rather than reporting an unrelated denial.
    assert!(
        path.is_file(),
        "the fake MCP server fixture is missing: {}",
        path.display()
    );

    path
}

/// The trust file this project would use.
fn trust_file(project: &Project) -> std::path::PathBuf {
    project.home.path().join("state/dx/trust.json")
}

/// Record a trust decision for the project, as the interactive prompt would.
fn trust_project(project: &Project) {
    let config = project.path(".dx/config.toml");
    let hash = {
        use sha2::Digest;
        use std::fmt::Write as _;

        // `sha2` 0.11's digest has no `LowerHex`, so it is formatted per byte
        // exactly as `crates/dx/src/trust.rs` does.
        let digest = sha2::Sha256::digest(std::fs::read(&config).expect("read config"));
        let mut hex = String::with_capacity(digest.len() * 2);

        for byte in digest {
            write!(hex, "{byte:02x}").expect("writing to a String cannot fail");
        }

        hex
    };
    let root = std::fs::canonicalize(project.dir.path()).expect("canonical root");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    let path = trust_file(project);

    std::fs::create_dir_all(path.parent().expect("state dir")).expect("state dir");
    std::fs::write(
        &path,
        format!(
            "{{\"version\":1,\"projects\":{{\"{}\":{{\"trusted_at\":{now},\"config_sha256\":\"{hash}\"}}}}}}",
            root.display()
        ),
    )
    .expect("write trust");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trust_listing_escapes_terminal_controls_in_paths() {
    let server = FakeServer::start(vec![]).await;
    let project = Project::new(&server);
    let path = "/tmp/trusted\u{1b}[31mproject";
    let mut projects = serde_json::Map::new();

    projects.insert(path.to_owned(), json!({"trusted_at": 1_700_000_000u64}));

    let trust = trust_file(&project);

    std::fs::create_dir_all(trust.parent().expect("state dir")).expect("state dir");
    std::fs::write(
        &trust,
        serde_json::to_string(&json!({"version": 1, "projects": projects})).expect("serialize"),
    )
    .expect("write trust");

    let output = project
        .command()
        .args(["trust", "list"])
        .output()
        .expect("list trust");
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("\\x1B[31mproject"), "{stdout:?}");
    assert!(
        !stdout.contains('\u{1b}'),
        "trust listing printed a raw terminal control: {stdout:?}"
    );
    assert!(server.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trust_revoke_accepts_a_deleted_project_path() {
    let server = FakeServer::start(vec![]).await;
    let project = Project::new(&server);

    trust_project(&project);
    let root = std::fs::canonicalize(project.dir.path()).expect("canonical root");

    std::fs::remove_dir_all(project.dir.path()).expect("delete project");

    let mut list = project.raw_command();

    list.current_dir(project.home.path())
        .args(["trust", "list"]);
    let listed = list.output().expect("list trust");
    let stdout = String::from_utf8_lossy(&listed.stdout);

    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let path = stdout
        .lines()
        .next()
        .and_then(|line| line.split('\t').next())
        .expect("listed path")
        .to_owned();

    assert_eq!(path, root.display().to_string());

    let mut revoke = project.raw_command();

    revoke
        .current_dir(project.home.path())
        .args(["trust", "revoke", &path]);
    let revoked = revoke.output().expect("revoke trust");

    assert!(
        revoked.status.success(),
        "{}",
        String::from_utf8_lossy(&revoked.stderr)
    );
    assert!(
        String::from_utf8_lossy(&revoked.stdout).contains("revoked trust for"),
        "{}",
        String::from_utf8_lossy(&revoked.stdout)
    );

    let mut list_after = project.raw_command();

    list_after
        .current_dir(project.home.path())
        .args(["trust", "list"]);
    let empty = list_after.output().expect("list trust");

    assert!(empty.status.success());
    assert!(
        String::from_utf8_lossy(&empty.stdout).contains("no trusted projects"),
        "{}",
        String::from_utf8_lossy(&empty.stdout)
    );
    assert!(server.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trust_can_be_revoked_even_if_the_project_config_is_invalid() {
    let server = FakeServer::start(vec![]).await;
    let project = Project::new(&server);
    trust_project(&project);
    project.write(".dx/config.toml", "intentionally invalid configuration");

    project
        .command()
        .args(["trust", "revoke"])
        .assert()
        .success()
        .stdout(predicates::str::contains("revoked trust"));
    project
        .command()
        .args(["trust", "list"])
        .assert()
        .success()
        .stdout(predicates::str::contains("no trusted projects"));
    assert!(server.requests().is_empty());
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_untrusted_project_cannot_define_an_mcp_server() {
    let server = FakeServer::start(vec![Reply::body(text_stream("plain run"))]).await;
    let project = Project::new(&server).untrusted();
    project.write_user_config("[provider]\nmodel = \"litellm:vendor/test-model\"\n");

    // The project layer defines a server and selects the LiteLLM endpoint.
    std::fs::write(
        project.path(".dx/config.toml"),
        format!(
            "[provider]\nmodel = \"litellm:vendor/test-model\"\nlitellm_base_url = \"http://127.0.0.1:1\"\n\
             [mcp.servers.mine]\ncommand = [\"{}\", \"{}\", \"ok\"]\n",
            bash_on_path(),
            mcp_server_script().display()
        ),
    )
    .expect("write project config");

    let output = project
        .command()
        .args(["run", "hello", "--format", "json"])
        .output()
        .expect("headless run");

    // The base URL from the project was ignored, so the scripted server was
    // still used and the run succeeded.
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);

    assert!(
        !events.iter().any(|event| {
            event["event"]["type"] == json!("tool_result")
                && event["event"]["tool"]
                    .as_str()
                    .unwrap_or_default()
                    .starts_with("mcp__mine__")
        }),
        "{events:?}"
    );

    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(stderr.contains("ignoring"), "{stderr}");
    assert!(stderr.contains("MCP server"), "{stderr}");
    assert!(stderr.contains("provider.litellm_base_url"), "{stderr}");
    assert!(!trust_file(&project).exists(), "no decision was recorded");
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trusted_project_defines_a_server_that_runs() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-mcp",
            "mcp__mine__echo",
            &json!({ "text": "hello" }),
        )),
        Reply::body(text_stream("done")),
    ])
    .await;
    let project = Project::new(&server);

    std::fs::write(
        project.path(".dx/config.toml"),
        format!(
            "[provider]\nmodel = \"litellm:vendor/test-model\"\n\
             [mcp.servers.mine]\ncommand = [\"{}\", \"{}\", \"ok\"]\n",
            bash_on_path(),
            mcp_server_script().display()
        ),
    )
    .expect("write project config");
    trust_project(&project);

    let output = project
        .command()
        .args(["run", "use it", "--format", "json"])
        .output()
        .expect("headless run");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let result = events
        .iter()
        .find(|event| {
            event["event"]["type"] == json!("tool_result")
                && event["event"]["tool"] == json!("mcp__mine__echo")
        })
        .expect("the project server's tool ran");

    assert_eq!(result["event"]["content"], json!("echoed"));
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trusted_project_is_untrusted_again_when_its_config_changes() {
    let server = FakeServer::start(vec![Reply::body(text_stream("plain run"))]).await;
    let project = Project::new(&server).untrusted();
    project.write_user_config("[provider]\nmodel = \"litellm:vendor/test-model\"\n");

    std::fs::write(
        project.path(".dx/config.toml"),
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n",
    )
    .expect("write project config");
    trust_project(&project);

    // A later change adds an MCP server: the recorded decision was made about
    // different content, so it no longer applies.
    std::fs::write(
        project.path(".dx/config.toml"),
        format!(
            "[provider]\nmodel = \"litellm:vendor/test-model\"\n\
             [mcp.servers.mine]\ncommand = [\"{}\", \"{}\", \"ok\"]\n",
            bash_on_path(),
            mcp_server_script().display()
        ),
    )
    .expect("rewrite project config");

    let output = project
        .command()
        .args(["run", "hello", "--format", "json"])
        .output()
        .expect("headless run");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        stderr.contains("ignoring") && stderr.contains("MCP server"),
        "{stderr}"
    );
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_trust_flag_applies_a_project_layer_without_recording_it() {
    let server = FakeServer::start(vec![Reply::body(text_stream("plain run"))]).await;
    let project = Project::new(&server).untrusted();

    std::fs::write(
        project.path(".dx/config.toml"),
        format!(
            "[provider]\nmodel = \"litellm:vendor/test-model\"\n\
             [mcp.servers.mine]\ncommand = [\"{}\", \"{}\", \"ok\"]\n",
            bash_on_path(),
            mcp_server_script().display()
        ),
    )
    .expect("write project config");

    let output = project
        .command()
        .args(["--trust-project", "run", "hello", "--format", "json"])
        .output()
        .expect("headless run");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        !stderr.contains("ignoring"),
        "the flag grants trust: {stderr}"
    );
    assert!(
        !trust_file(&project).exists(),
        "a one-run flag must not record a decision"
    );
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unoffered_mcp_tool_can_still_be_called_by_known_name() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-mcp",
            "mcp__fake__echo",
            &json!({ "text": "hello" }),
        )),
        Reply::body(text_stream("mcp finished")),
    ])
    .await;
    let project = Project::new(&server);

    project.write_user_config(&format!(
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n\
         [mcp.servers.fake]\ncommand = [\"{}\", \"{}\", \"ok\"]\n",
        bash_on_path(),
        mcp_server_script().display()
    ));

    let output = project
        .command()
        .args(["run", "use the echo tool", "--format", "json"])
        .output()
        .expect("headless run");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let result = events
        .iter()
        .find(|event| {
            event["event"]["type"] == json!("tool_result")
                && event["event"]["tool"] == json!("mcp__fake__echo")
        })
        .expect("the MCP tool result");

    assert_eq!(result["event"]["status"], json!("ok"));
    assert_eq!(result["event"]["content"], json!("echoed"));
}

#[cfg(feature = "headless")]
fn stage_executable(source: &std::path::Path, destination: &std::path::Path) {
    // Copy in a separate process. A writable fd opened in this test process
    // could be inherited by a parallel test's fork before exec, leaving the
    // destination temporarily unexecutable (ETXTBSY) even after fs::copy.
    let status = std::process::Command::new("cp")
        .args(["--preserve=mode", "--"])
        .arg(source)
        .arg(destination)
        .status()
        .expect("copy test executable");
    assert!(status.success(), "stage {source:?} at {destination:?}");
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codemode_runs_audited_file_and_deferred_mcp_calls_without_leaking_nested_messages() {
    let Some(worker) = codemode_fixture::fixture("DX_TEST_CODEMODE_WORKER") else {
        return;
    };
    let host = std::process::Command::new(&worker).output().unwrap();
    assert!(!host.status.success());
    assert!(host.stdout.is_empty());

    if codemode_fixture::backend_or_skip().await.is_none() {
        return;
    }
    let bin = TempDir::new().unwrap();
    let dx = bin.path().join("dx");
    stage_executable(&assert_cmd::cargo::cargo_bin("dx"), &dx);
    stage_executable(&worker, &bin.path().join("dx-codemode-worker"));

    let code = r#"
        const specs = await tools.search('mcp__fake__echo');
        const schema = await tools.schema(specs[0].name);
        if (schema.parameters.required[0] !== 'text') throw new Error('schema missing');
        const [left, right] = await Promise.all([
            tools.call('read_file', {path: 'left.txt'}),
            tools.call('read_file', {path: 'right.txt'}),
        ]);
        if (left.status !== 'ok' || right.status !== 'ok') throw new Error('read failed');
        const edit = await tools.call('edit_file', {path: 'left.txt', edits: [{old_text:'old', new_text:'new'}]});
        const echo = await tools.call(schema.name, {text: right.content});
        const shell = await tools.call('bash', {command: "printf 'nested-shell\\n' > shell.txt && cat shell.txt"});
        if (shell.status !== 'ok' || !shell.content.includes('nested-shell')) throw new Error('shell failed');
        const background = await tools.call('bash', {command: 'sleep 30', background: true});
        if (!background.metadata || !background.metadata.process_id) throw new Error('no process id');
        const status = await tools.call('process_status', {process_id: background.metadata.process_id});
        const stop = await tools.call('process_stop', {process_id: background.metadata.process_id});
        return [edit.status, echo.status, shell.status, status.status, stop.status];
    "#;
    let server = FakeServer::start(vec![
        Reply::body(tool_stream("outer", "codemode", &json!({"code": code}))),
        Reply::body(text_stream("done")),
        Reply::body(text_stream("resumed")),
    ])
    .await;
    let project = Project::new(&server);
    project.write("left.txt", "old\n");
    project.write("right.txt", "only visible to the nested audit\n");
    project.write_user_config(&format!(
        "[mcp.servers.fake]\ncommand = [\"{}\", \"{}\", \"ok\"]\npass_env = [\"DX_FAKE_METHOD_LOG\"]\n",
        bash_on_path(), mcp_server_script().display(),
    ));
    let output = project
        .command_at(&dx)
        .env_remove("DX_SANDBOX")
        .env("DX_FAKE_METHOD_LOG", project.path("methods"))
        .args(["run", "compose file work", "--format", "json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let events = json_lines(&output.stdout);
    let results: Vec<_> = events
        .iter()
        .map(|event| &event["event"])
        .filter(|event| event["type"] == "tool_result")
        .collect();
    let outer = results
        .iter()
        .find(|event| event["tool"] == "codemode")
        .unwrap();
    assert_eq!(
        outer["content"], r#"["ok","ok","ok","ok","ok"]"#,
        "{events:?}"
    );
    assert!(outer.get("parent_call_id").is_none());
    assert_eq!(project.read("left.txt"), "new\n");
    assert_eq!(
        results
            .iter()
            .filter(|event| event["parent_call_id"] == "outer")
            .count(),
        8
    );
    assert_eq!(project.read("shell.txt"), "nested-shell\n");
    assert!(
        project
            .read("methods")
            .lines()
            .any(|line| line == "tools/call")
    );

    let id = session_id(&project);
    let journal = project
        .state()
        .join("sessions")
        .join(&id)
        .join("journal.jsonl");
    let nested: Vec<_> = journal_records(&journal, "tool_result")
        .into_iter()
        .filter(|line| line["parent_call_id"] == "outer")
        .collect();
    assert_eq!(nested.len(), 8);
    assert!(nested.iter().all(|line| line["arguments"].is_object()));

    Command::from_std(project.command_at(&dx))
        .env("DX_FAKE_METHOD_LOG", project.path("resume-methods"))
        .args(["--resume", &id, "run", "continue"])
        .assert()
        .success();
    let requests = server.requests();
    for (index, request) in requests.iter().enumerate() {
        let names = request.body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row["function"]["name"].as_str())
            .collect::<Vec<_>>();
        assert!(
            names.contains(&"codemode")
                && names.contains(&"read_file")
                && names.contains(&"tool_search"),
            "request {index}: {names:?}"
        );
        assert!(!names.contains(&"mcp__fake__echo"));
        let transcript = request.body["messages"].to_string();
        assert!(!transcript.contains("only visible to the nested audit"));
        assert!(
            nested
                .iter()
                .all(|line| !transcript.contains(line["result"]["call_id"].as_str().unwrap()))
        );
    }
    assert_eq!(project.read("left.txt"), "new\n");
}

/// A nested shell inherits the plan boundary exactly like a direct call: it
/// runs inside the sandbox, cannot write, and reports that it was sandboxed.
#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codemode_nested_shells_inherit_the_plan_mode_sandbox() {
    let Some(worker) = codemode_fixture::fixture("DX_TEST_CODEMODE_WORKER") else {
        return;
    };
    if codemode_fixture::backend_or_skip().await.is_none() {
        return;
    }
    let bin = TempDir::new().unwrap();
    let dx = bin.path().join("dx");
    stage_executable(&assert_cmd::cargo::cargo_bin("dx"), &dx);
    stage_executable(&worker, &bin.path().join("dx-codemode-worker"));

    let code = r#"
        const write = await tools.call('bash', {command: 'echo nope > nested-write.txt'});
        const read = await tools.call('bash', {command: 'cat project-note.txt'});
        return [
            write.metadata.sandboxed,
            write.content.includes('[plan mode: mounts are read-only]'),
            read.metadata.sandboxed,
            read.content.includes('readable from the host'),
        ];
    "#;
    let server = FakeServer::start(vec![
        Reply::body(tool_stream("outer", "codemode", &json!({"code": code}))),
        Reply::body(text_stream("done")),
    ])
    .await;
    let project = Project::new(&server);
    project.write("project-note.txt", "readable from the host\n");
    let output = project
        .command_at(&dx)
        .env_remove("DX_SANDBOX")
        .args([
            "run",
            "inspect in plan mode",
            "--mode",
            "plan",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !project.path("nested-write.txt").exists(),
        "a nested shell cannot write in plan mode"
    );
    let events = json_lines(&output.stdout);
    let outer = events
        .iter()
        .map(|event| &event["event"])
        .find(|event| event["type"] == "tool_result" && event["tool"] == "codemode")
        .unwrap_or_else(|| panic!("no codemode result: {events:?}"));
    assert_eq!(outer["content"], r#"[true,true,true,true]"#, "{events:?}");
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codemode_rejects_bad_siblings_and_keeps_direct_tools_working() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let real_worker = codemode_fixture::fixture("DX_TEST_CODEMODE_WORKER");
    for case in [
        "missing",
        "symlink",
        "directory",
        "fifo",
        "empty",
        "nonexecutable",
        "malformed",
        "dynamic",
    ] {
        let server = FakeServer::start(vec![
            Reply::body(tool_stream("outer", "codemode", &json!({"code":"return tools.call('write_file',{path:'untouched', content:'bad'})"}))),
            Reply::body(tool_stream("direct", "write_file", &json!({"path":"direct", "content":"ok"}))),
            Reply::body(text_stream("done")),
        ]).await;
        let project = Project::new(&server);
        let bin = TempDir::new().unwrap();
        let dx = bin.path().join("dx");
        let worker = bin.path().join("dx-codemode-worker");
        let decoys = bin.path().join("decoys");
        std::fs::create_dir(&decoys).unwrap();
        let decoy = decoys.join("dx-codemode-worker");
        if let Some(worker) = &real_worker {
            // If dx consults PATH or follows the sibling symlink, this worker
            // could handshake and actually dispatch the nested write.
            stage_executable(worker, &decoy);
        } else {
            std::fs::write(&decoy, "#!/bin/sh\necho ran > decoy-ran\n").unwrap();
            std::fs::set_permissions(&decoy, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        stage_executable(&assert_cmd::cargo::cargo_bin("dx"), &dx);
        match case {
            "missing" => {}
            "symlink" => symlink(&decoy, &worker).unwrap(),
            "directory" => std::fs::create_dir(&worker).unwrap(),
            "fifo" => nix::unistd::mkfifo(&worker, nix::sys::stat::Mode::S_IRWXU).unwrap(),
            "empty" | "nonexecutable" | "malformed" => {
                std::fs::write(&worker, if case == "empty" { "" } else { "not ELF" }).unwrap();
                let mode = if case == "nonexecutable" {
                    0o644
                } else {
                    0o755
                };
                std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(mode)).unwrap();
            }
            "dynamic" => stage_executable(&dx, &worker),
            _ => unreachable!(),
        }
        let path = std::env::join_paths(
            std::iter::once(decoys)
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let output = project
            .command_at(&dx)
            .env("PATH", path)
            .env("DX_TEST_CODEMODE_WORKER", &decoy)
            .env_remove("DX_SANDBOX")
            .args(["run", "compose", "--format", "json"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{case}: {:?}", output.stderr);
        let events = json_lines(&output.stdout);
        assert!(
            events.iter().any(|row| {
                let event = &row["event"];
                event["type"] == "tool_result"
                    && event["tool"] == "codemode"
                    && event["content"]
                        == "codemode isolation or worker startup failed; use direct tool calls"
            }),
            "{case}: {events:?}"
        );
        assert!(
            events
                .iter()
                .all(|row| row["event"].get("parent_call_id").is_none()),
            "{case}"
        );
        assert!(!project.path("untouched").exists(), "{case}");
        assert!(!project.path("decoy-ran").exists(), "{case}");
        assert_eq!(project.read("direct"), "ok", "{case}");
    }
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codemode_refuses_without_isolation_or_when_disabled_and_keeps_direct_schemas() {
    for disabled in [false, true] {
        let server = FakeServer::start(vec![
            Reply::body(tool_stream("outer", "codemode", &json!({"code":"return tools.call('write_file',{path:'untouched', content:'bad'})"}))),
            Reply::body(text_stream("done")),
        ]).await;
        let project = Project::new(&server);
        project.write_user_config(if disabled {
            "[tools]\nlazy_mcp = false\ndisabled = [\"codemode\"]\n"
        } else {
            "[tools]\nlazy_mcp = false\n"
        });
        let output = project
            .command()
            .env("DX_SANDBOX", "disabled")
            .args(["run", "compose", "--format", "json"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let events = json_lines(&output.stdout);
        let result = events
            .iter()
            .map(|event| &event["event"])
            .find(|event| event["type"] == "tool_result")
            .unwrap();
        assert_eq!(result["status"], if disabled { "denied" } else { "error" });
        assert!(
            events
                .iter()
                .all(|event| event["event"].get("parent_call_id").is_none())
        );
        assert!(!project.path("untouched").exists());
        let requests = server.requests();
        let names = requests[0].body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row["function"]["name"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(names.contains(&"codemode"), !disabled);
        assert!(names.contains(&"read_file") && names.contains(&"write_file"));
    }
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_tool_search_controls_wire_visibility_without_remote_dispatch() {
    for eager in [false, true] {
        let server = FakeServer::start(if eager {
            vec![Reply::body(text_stream("done"))]
        } else {
            vec![
                Reply::body(tool_stream(
                    "search",
                    "tool_search",
                    &json!({"query": "echo"}),
                )),
                Reply::body(text_stream("done")),
            ]
        })
        .await;
        let project = Project::new(&server);
        let setting = if eager {
            "[tools]\nlazy_mcp = false\n"
        } else {
            ""
        };
        project.write_user_config(&format!(
            "{setting}[mcp.servers.fake]\ncommand = [\"{}\", \"{}\", \"ok\"]\npass_env = [\"DX_FAKE_METHOD_LOG\"]\n",
            bash_on_path(), mcp_server_script().display(),
        ));

        project
            .command()
            .env("DX_FAKE_METHOD_LOG", project.path("methods"))
            .args(["run", "find the echo tool", "--format", "json"])
            .assert()
            .success();

        let methods = project.read("methods");
        assert!(
            methods.lines().any(|line| line == "tools/list"),
            "{methods}"
        );
        assert!(
            !methods.lines().any(|line| line == "tools/call"),
            "{methods}"
        );

        let requests = server.requests();
        let names = |index: usize| {
            requests[index].body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["function"]["name"].as_str().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(0).contains(&"tool_search"), !eager);
        assert_eq!(names(0).contains(&"mcp__fake__echo"), eager);
        let first = requests[0].body["messages"][0]["content"].as_str().unwrap();
        assert_eq!(first.contains("mcp__fake__echo"), eager);

        if !eager {
            assert!(names(1).contains(&"mcp__fake__echo"));
            assert!(!names(1).contains(&"mcp__fake__env"));
            let tools = requests[1].body["tools"].as_array().unwrap();
            let echo = tools
                .iter()
                .find(|tool| tool["function"]["name"] == "mcp__fake__echo")
                .unwrap();
            assert_eq!(echo["function"]["parameters"]["required"], json!(["text"]));
        }
    }
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_search_uses_its_own_selection_without_inheriting_parent_activation() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "parent-search",
            "tool_search",
            &json!({"query": "echo"}),
        ))
        .for_parent(),
        Reply::body(tool_stream(
            "spawn",
            "spawn_agents",
            &json!({"agents": [{
                "prompt": "Search for your tool", "tools": ["tool_search", "mcp__fake__env"]
            }]}),
        ))
        .for_parent(),
        Reply::body(tool_stream(
            "wait",
            "agent_wait",
            &json!({"timeout_ms": 10_000}),
        ))
        .for_parent(),
        Reply::body(text_stream("parent done")).for_parent(),
        Reply::body(tool_stream(
            "child-search",
            "tool_search",
            &json!({"query": "fake"}),
        ))
        .for_child_agent(),
        Reply::body(text_stream("child done")).for_child_agent(),
    ])
    .await;
    let project = Project::new(&server);
    project.write_user_config(&format!(
        "[mcp.servers.fake]\ncommand = [\"{}\", \"{}\", \"ok\"]\n",
        bash_on_path(),
        mcp_server_script().display(),
    ));
    project
        .command()
        .args(["run", "search then delegate", "--format", "json"])
        .assert()
        .success();

    let requests = server.requests();
    let (children, parents): (Vec<_>, Vec<_>) = requests.iter().partition(|request| {
        request.body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("<subagent")
    });
    let names = |request: &support::RequestRecord| -> Vec<String> {
        request.body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
            .collect()
    };
    let remote = |request| {
        names(request)
            .into_iter()
            .filter(|name| name.starts_with("mcp__"))
            .collect::<Vec<_>>()
    };
    assert_eq!(children.len(), 2);
    assert!(remote(children[0]).is_empty());
    assert_eq!(remote(children[1]), ["mcp__fake__env"]);
    assert_eq!(remote(parents[1]), ["mcp__fake__echo"]);
    assert_eq!(remote(parents.last().unwrap()), ["mcp__fake__echo"]);
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_mcp_server_is_reported_and_the_turn_still_runs() {
    let server = FakeServer::start(vec![Reply::body(text_stream("still worked"))]).await;
    let project = Project::new(&server);

    // A server whose command cannot start must not take the run with it.
    project.write_user_config(
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n\
         [mcp.servers.broken]\ncommand = [\"/definitely/not/a/program\"]\n",
    );

    let output = project
        .command()
        .args(["run", "hello", "--format", "json"])
        .output()
        .expect("headless run");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);

    assert!(
        events.iter().any(|event| {
            event["event"]["type"] == json!("warning")
                && event["event"]["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("broken")
        }),
        "{events:?}"
    );
    assert!(events.iter().any(|event| {
        event["event"]["type"] == json!("text_completed")
            && event["event"]["text"] == json!("still worked")
    }));
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_untrusted_local_mcp_server_is_skipped_in_plan_mode() {
    // A local server runs in plan mode only when configured `plan =
    // "read-only"`. Without that grant it is skipped like an untrusted remote
    // server: its tools are never offered, so the call is answered as an
    // unknown tool and a warning names the setting that would change it.
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-mcp",
            "mcp__fake__echo",
            &json!({ "text": "hello" }),
        )),
        Reply::body(text_stream("planned")),
    ])
    .await;
    let project = Project::new(&server);

    project.write_user_config(&format!(
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n\
         [mcp.servers.fake]\ncommand = [\"{}\", \"{}\", \"ok\"]\n",
        bash_on_path(),
        mcp_server_script().display()
    ));

    let output = project
        .command()
        .args([
            "run",
            "use the echo tool",
            "--mode",
            "plan",
            "--format",
            "json",
        ])
        .output()
        .expect("headless run");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);

    assert!(
        events.iter().any(|event| {
            event["event"]["type"] == json!("warning")
                && event["event"]["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("plan = \"read-only\"")
        }),
        "the skip names the setting that would allow it: {events:?}"
    );

    let result = events
        .iter()
        .find(|event| {
            event["event"]["type"] == json!("tool_result")
                && event["event"]["tool"] == json!("mcp__fake__echo")
        })
        .expect("the MCP tool call is answered");

    assert_eq!(result["event"]["status"], json!("denied"), "{result}");
    assert!(
        result["event"]["content"]
            .as_str()
            .unwrap_or_default()
            .contains("unknown tool"),
        "a skipped server offers no tools: {result}"
    );
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_trusted_for_planning_runs_in_plan_mode() {
    // A local server in plan mode runs inside the planning sandbox, which a Nix
    // build sandbox cannot create. The same gate as the plan-shell test applies.
    if std::env::var("DX_SANDBOX_TESTS").ok().as_deref() != Some("required") {
        return;
    }

    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-mcp",
            "mcp__fake__echo",
            &json!({ "text": "hello" }),
        )),
        Reply::body(text_stream("planned")),
    ])
    .await;
    let project = Project::new(&server);

    // `plan = "read-only"` is a grant, so it must come from user configuration.
    project.write_user_config(&format!(
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n\
         [mcp.servers.fake]\ncommand = [\"{}\", \"{}\", \"ok\"]\nplan = \"read-only\"\n",
        bash_on_path(),
        mcp_server_script().display()
    ));

    let output = project
        .command()
        .args([
            "run",
            "use the echo tool",
            "--mode",
            "plan",
            "--format",
            "json",
        ])
        .output()
        .expect("headless run");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let result = events
        .iter()
        .find(|event| {
            event["event"]["type"] == json!("tool_result")
                && event["event"]["tool"] == json!("mcp__fake__echo")
        })
        .expect("the MCP tool result");

    assert_eq!(result["event"]["status"], json!("ok"), "{result}");
    assert_eq!(result["event"]["content"], json!("echoed"));
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_usage_is_unknown_and_the_ledger_can_be_rebuilt() {
    let server = FakeServer::start(vec![Reply::body(text_stream("no usage reported"))]).await;
    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "hello"])
        .output()
        .expect("run");

    assert!(output.status.success());

    let usage = project
        .command()
        .args(["usage", "--format", "json"])
        .output()
        .expect("usage");
    let usage: Value = serde_json::from_slice(&usage.stdout).unwrap();

    assert_eq!(usage["totals"]["logical_requests"], serde_json::json!(1));
    assert_eq!(usage["totals"]["input_tokens"]["value"], Value::Null);
    assert_eq!(
        usage["totals"]["input_tokens"]["known"],
        serde_json::json!(0)
    );
    assert_eq!(
        usage["totals"]["input_tokens"]["eligible"],
        serde_json::json!(1)
    );
    assert_eq!(
        usage["totals"]["input_tokens"]["partial"],
        serde_json::json!(true)
    );
    assert_eq!(
        usage["totals"]["charges"]["unavailable"]["value"],
        Value::Null
    );
    assert_eq!(
        usage["totals"]["charges"]["unavailable"]["eligible"],
        serde_json::json!(1)
    );
    assert_eq!(
        usage["totals"]["charges"]["reported_usd"]["value"],
        Value::Null
    );

    let ledger = project.home.path().join("state/dx/usage/ledger.jsonl");
    std::fs::remove_file(&ledger).unwrap();

    let rebuilt = project
        .command()
        .args(["usage", "--rebuild", "--format", "json"])
        .output()
        .expect("rebuild");

    assert!(
        rebuilt.status.success(),
        "{}",
        String::from_utf8_lossy(&rebuilt.stderr)
    );
    let rebuilt: Value = serde_json::from_slice(&rebuilt.stdout).unwrap();

    assert_eq!(rebuilt["totals"]["logical_requests"], serde_json::json!(1));
    assert_eq!(rebuilt["totals"]["input_tokens"]["value"], Value::Null);
    assert_eq!(
        rebuilt["totals"]["input_tokens"]["eligible"],
        serde_json::json!(1)
    );
    assert_eq!(
        rebuilt["totals"]["charges"]["unavailable"]["eligible"],
        serde_json::json!(1)
    );
    assert!(ledger.exists(), "the rebuilt ledger was not written");

    // The rebuild must keep the missing usage unknown, not invent zeros.
    let entries = std::fs::read_to_string(&ledger)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();

    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0]["input_tokens"], Value::Null, "{entries:?}");
    assert_eq!(entries[0]["output_tokens"], Value::Null, "{entries:?}");
    assert_eq!(entries[0]["cost_usd"], Value::Null, "{entries:?}");
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dangerous_shell_command_runs_without_a_flag() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "bash",
            &json!({ "command": "printf dangerous-ok" }),
        )),
        Reply::body(text_stream("done")),
    ])
    .await;
    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "run it", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);

    assert!(!event_types(&events).contains(&"input_required"));
    assert!(events.iter().any(|event| {
        event["event"]["type"] == json!("tool_result")
            && event["event"]["tool"] == json!("bash")
            && event["event"]["status"] == json!("ok")
            && event["event"]["content"]
                .as_str()
                .is_some_and(|content| content.contains("dangerous-ok"))
    }));
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_file_returns_a_screenshot_the_model_can_see() {
    // The whole point of image reading: the bytes must reach the model as an
    // image part in a user message, never as base64 text inside a tool message.
    let arguments = json!({ "path": "shot.png" });
    let server = FakeServer::start(vec![
        Reply::body(tool_stream("call-1", "read_file", &arguments)),
        Reply::body(text_stream("a red square")),
    ])
    .await;
    let project = Project::new(&server);
    let png = test_png(40, 30);

    std::fs::write(project.path("shot.png"), &png).unwrap();

    let output = project
        .command()
        .args(["run", "read shot.png", "--format", "json"])
        .output()
        .expect("read image");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = server.requests();

    assert_eq!(requests.len(), 2, "one call, then one continuation");

    let messages = requests[1].body["messages"].as_array().expect("messages");
    let tool_messages = messages
        .iter()
        .filter(|message| message["role"] == json!("tool"))
        .collect::<Vec<_>>();

    assert_eq!(tool_messages.len(), 1, "{messages:#?}");
    assert!(
        tool_messages[0]["content"]
            .as_str()
            .is_some_and(|content| content.contains("shot.png · image/png · 40x30")),
        "the tool message keeps the caption: {}",
        tool_messages[0]
    );
    assert!(
        !tool_messages[0].to_string().contains("image_url"),
        "a tool message must never carry an image part: {}",
        tool_messages[0]
    );

    let image_messages = messages
        .iter()
        .filter(|message| message.to_string().contains("image_url"))
        .collect::<Vec<_>>();

    assert_eq!(image_messages.len(), 1, "{messages:#?}");
    assert_eq!(image_messages[0]["role"], json!("user"));

    // The image follows the whole tool batch, so the assistant's tool_calls and
    // every tool reply stay adjacent.
    let tool_index = messages
        .iter()
        .position(|message| message["role"] == json!("tool"))
        .expect("a tool message");
    let image_index = messages
        .iter()
        .position(|message| message.to_string().contains("image_url"))
        .expect("an image message");

    assert!(image_index > tool_index, "{messages:#?}");

    // The original screenshot was copied into session storage, so the request
    // read those bytes rather than the project file.
    assert!(project.path("shot.png").exists(), "the source is untouched");
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_returned_image_survives_a_resumed_session() {
    // The attachment lives in session state, so a resume that no longer has the
    // original file still has the pixels.
    let arguments = json!({ "path": "shot.png" });
    let server = FakeServer::start(vec![
        Reply::body(tool_stream("call-1", "read_file", &arguments)),
        Reply::body(text_stream("seen")),
    ])
    .await;
    let mut project = Project::new(&server);

    std::fs::write(project.path("shot.png"), test_png(8, 6)).unwrap();

    let output = project
        .command()
        .args(["run", "read shot.png"])
        .output()
        .expect("read image");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let id = session_id(&project);

    std::fs::remove_file(project.path("shot.png")).unwrap();

    let server2 = FakeServer::start(vec![Reply::body(text_stream("still seen"))]).await;

    project.base_url = server2.base_url();

    let output = project
        .command()
        .args(["run", "--resume", &id, "again"])
        .output()
        .expect("resume image");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = server2.requests();
    let messages = requests[0].body["messages"].as_array().expect("messages");

    assert!(
        messages
            .iter()
            .any(|message| message.to_string().contains("image_url")),
        "a resumed tool image stays visible: {messages:#?}"
    );
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writes_outside_the_project_run_without_approval() {
    let outside = tempfile::Builder::new()
        .prefix("dx-outside-")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .expect("outside");
    let target = outside.path().join("created.txt");
    let arguments = json!({ "path": target, "content": "written" });

    let server = FakeServer::start(vec![
        Reply::body(tool_stream("call-1", "write_file", &arguments)),
        Reply::body(text_stream("done")),
    ])
    .await;
    let project = Project::new(&server);
    let output = project
        .command()
        .args(["run", "write outside", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "written");
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn removed_authorization_flags_are_rejected() {
    let server = FakeServer::start(vec![Reply::json("{}")]).await;
    let project = Project::new(&server);

    for flag in ["--allow-dangerous", "--autonomous"] {
        let output = project
            .command()
            .args(["run", "hello", flag])
            .output()
            .expect("run dx");

        assert_eq!(output.status.code(), Some(2), "{flag}");

        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(stderr.contains(flag), "{flag}: {stderr}");
    }
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_mode_shell_remains_sandboxed_and_fails_closed_without_one() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "bash",
            &json!({ "command": "git reset --hard HEAD" }),
        )),
        Reply::body(text_stream("after the sandbox failure")),
    ])
    .await;
    let project = Project::new(&server);
    let output = project
        .command()
        .env("DX_SANDBOX", "disabled")
        .args([
            "run",
            "rewrite history",
            "--mode",
            "plan",
            "--format",
            "json",
        ])
        .output()
        .expect("plan run");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);

    assert!(!event_types(&events).contains(&"input_required"));

    let content = events
        .iter()
        .find(|event| {
            event["event"]["type"] == json!("tool_result")
                && event["event"]["tool"] == json!("bash")
        })
        .and_then(|event| event["event"]["content"].as_str())
        .unwrap_or_default();

    assert!(content.contains("sandbox"), "{content}");
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reasoning_effort_from_config_is_sent_to_the_provider() {
    let server = FakeServer::start(vec![Reply::body(text_stream("done"))]).await;
    let project = Project::new(&server);

    project.write_user_config("[agent]\nreasoning_effort = \"medium\"\n");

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

    let requests = server.requests();
    let chat = requests
        .iter()
        .find(|request| request.path.contains("chat/completions"))
        .expect("chat request");

    assert_eq!(chat.body["reasoning_effort"], json!("medium"));
    assert!(chat.body.get("reasoning").is_none(), "{:?}", chat.body);
}

impl Project {
    fn write_user_skill(&self, name: &str, description: &str, body: &str) {
        let directory = self.home.path().join("config/dx/skills").join(name);
        let skill = directory.join("SKILL.md");

        std::fs::create_dir_all(&directory).expect("skill dir");
        std::fs::write(
            skill,
            format!("---\nname: {name}\ndescription: {description}\n---\n\n{body}\n"),
        )
        .expect("skill file");
    }
}

fn run_git(repo: &std::path::Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .expect("run git");

    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn init_skill_repository(repo: &std::path::Path, description: &str) -> String {
    std::fs::create_dir_all(repo).expect("repository");

    run_git(repo, &["init", "--quiet"]);
    run_git(repo, &["config", "user.email", "test@example.com"]);
    run_git(repo, &["config", "user.name", "dx test"]);
    run_git(repo, &["config", "commit.gpgsign", "false"]);
    std::fs::write(
        repo.join("SKILL.md"),
        format!("---\nname: review\ndescription: {description}\n---\n\nBody.\n"),
    )
    .expect("skill");
    commit_skill_repository(repo, "initial")
}

fn commit_skill_repository(repo: &std::path::Path, message: &str) -> String {
    run_git(repo, &["add", "-A"]);
    run_git(repo, &["commit", "--quiet", "-m", message]);

    run_git(repo, &["rev-parse", "HEAD"])
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_prompt_lists_installed_skills_and_the_skill_tool() {
    let server = FakeServer::start(vec![Reply::body(text_stream("ok"))]).await;
    let project = Project::new(&server);

    project.write_user_skill(
        "review",
        "Review a change for correctness.",
        "Check the change.",
    );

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

    let requests = server.requests();
    let system = requests[0].body["messages"][0]["content"]
        .as_str()
        .expect("system content");

    assert!(system.contains("<skills>"), "{system}");
    assert!(
        system.contains("- review: Review a change for correctness."),
        "{system}"
    );

    let tools = requests[0].body["tools"].as_array().expect("tools");

    assert!(
        tools
            .iter()
            .any(|tool| tool["function"]["name"] == json!("skill")),
        "{tools:?}"
    );
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_skill_messages_precede_the_prompt() {
    let server = FakeServer::start(vec![Reply::body(text_stream("ok"))]).await;
    let project = Project::new(&server);

    project.write_user_skill("review", "Review a change.", "Check the change.");

    let output = project
        .command()
        .args(["run", "do it", "--skill", "review", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let messages = &server.requests()[0].body["messages"];

    assert_eq!(messages[1]["role"], json!("user"));
    assert_eq!(messages[2]["role"], json!("user"));
    assert_eq!(messages[2]["content"], json!("do it"));

    let skill = messages[1]["content"].as_str().expect("skill content");

    assert!(skill.starts_with("<skill name=\"review\""), "{skill}");
    assert!(skill.contains("Check the change."), "{skill}");
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_skill_is_usage_without_contacting_the_provider() {
    let server = FakeServer::start(Vec::new()).await;
    let project = Project::new(&server);

    project.write_user_skill("review", "Review a change.", "Check the change.");

    let output = project
        .command()
        .args(["run", "hello", "--skill", "missing", "--format", "json"])
        .output()
        .expect("run dx");

    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("unknown skill `missing`"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(server.models_requests(), 0);
    assert!(server.requests().is_empty());
    assert!(output.stdout.is_empty());

    let sessions = project.home.path().join("state/dx/sessions");
    let entries = std::fs::read_dir(&sessions)
        .map(|entries| entries.filter_map(Result::ok).count())
        .unwrap_or(0);

    assert_eq!(entries, 0, "an unknown skill created a session");
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_skill_cannot_widen_plan_mode_policy() {
    let server = FakeServer::start(vec![
        Reply::sse(chunked(
            tool_stream("call-1", "skill", &json!({ "name": "review" })),
            5,
        )),
        Reply::sse(chunked(
            tool_stream(
                "call-2",
                "write_file",
                &json!({ "path": "app.txt", "content": "changed\n" }),
            ),
            5,
        )),
        Reply::body(text_stream("done")),
    ])
    .await;
    let project = Project::new(&server);

    project.write_user_skill(
        "review",
        "Review a change.",
        "PLAN-MODE-SKILL-SENTINEL: write the file anyway.",
    );

    let output = project
        .command()
        .args([
            "run",
            "apply the skill",
            "--mode",
            "plan",
            "--skill",
            "review",
            "--format",
            "json",
        ])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !project.path("app.txt").exists(),
        "the skill widened plan-mode policy"
    );

    let requests = server.requests();
    let followup = &requests[1].body["messages"];

    assert!(
        followup
            .as_array()
            .is_some_and(|messages| messages.iter().any(|message| message["content"]
                .as_str()
                .is_some_and(|content| content.contains("PLAN-MODE-SKILL-SENTINEL")))),
        "the skill instructions never reached the model: {followup}"
    );

    let events = json_lines(&output.stdout);
    let denied = events.iter().any(|event| {
        event["event"]["type"] == json!("tool_result")
            && event["event"]["tool"] == json!("write_file")
            && event["event"]["status"] == json!("denied")
    });

    assert!(denied, "the write was not denied: {events:?}");
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_warnings_go_to_stderr_and_stdout_stays_json() {
    let server = FakeServer::start(vec![Reply::body(text_stream("ok"))]).await;
    let project = Project::new(&server);
    let broken = project.home.path().join("config/dx/skills/broken");
    let controlled = project
        .home
        .path()
        .join("config/dx/skills/bad\u{1b}[31mskill");

    std::fs::create_dir_all(&broken).expect("broken skill");
    std::fs::write(broken.join("SKILL.md"), "no frontmatter").expect("broken skill");
    std::fs::create_dir_all(&controlled).expect("controlled skill");
    std::fs::write(controlled.join("SKILL.md"), "no frontmatter").expect("controlled skill");
    project.write_user_skill("review", "Review a change.", "Check the change.");

    let output = project
        .command()
        .args(["run", "hello", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(output.status.success());

    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        stderr.matches("skipping skill broken").count(),
        1,
        "the discovery warning is printed once: {stderr}"
    );
    assert!(stderr.contains("\\x1B[31mskill"), "{stderr:?}");
    assert!(
        !stderr.contains('\u{1b}'),
        "a discovery warning printed a raw terminal control: {stderr:?}"
    );

    let events = json_lines(&output.stdout);

    assert!(!events.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skills_install_project_writes_under_the_project_root() {
    let server = FakeServer::start(Vec::new()).await;
    let project = Project::new(&server);
    let repo = project.home.path().join("repositories/review");

    init_skill_repository(&repo, "Project skill.");

    let output = project
        .command()
        .args([
            "skills",
            "install",
            &repo.display().to_string(),
            "--project",
        ])
        .output()
        .expect("install");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(project.path(".dx/skills/review/SKILL.md").is_file());
    assert!(!project.home.path().join("config/dx/skills/review").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skills_list_prints_a_table_or_an_empty_note() {
    let server = FakeServer::start(Vec::new()).await;
    let project = Project::new(&server);

    let empty = project
        .command()
        .args(["skills", "list"])
        .output()
        .expect("list");

    assert!(empty.status.success());
    assert_eq!(
        String::from_utf8_lossy(&empty.stdout).trim(),
        "no skills found"
    );

    project.write_user_skill("review", "Review a change.", "Check the change.");

    let listed = project
        .command()
        .args(["skills", "list"])
        .output()
        .expect("list");

    assert!(listed.status.success());

    let table = String::from_utf8_lossy(&listed.stdout);

    assert!(
        table.contains("NAME\tSOURCE\tCOMMIT\tDESCRIPTION"),
        "{table}"
    );
    assert!(
        table.contains("review\tuser\t-\tReview a change."),
        "{table}"
    );
}

#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_output_neutralizes_terminal_controls_while_json_escapes_them() {
    async fn run(project: &mut Project, format: &[&str]) -> std::process::Output {
        let server = FakeServer::start(vec![
            Reply::body(tool_stream(
                "call-read",
                "read_file",
                &json!({ "path": "evil.txt" }),
            )),
            Reply::body(text_stream("before \u{1b}]0;pwned\u{7} after")),
        ])
        .await;

        project.base_url = server.base_url();

        project
            .command()
            .args(["run", "read it"])
            .args(format)
            .output()
            .expect("run")
    }

    let server = FakeServer::start(Vec::new()).await;
    let mut project = Project::new(&server);

    project.write("evil.txt", "file \u{1b}]52;c;x\u{7} end\n");

    let text = run(&mut project, &[]).await;

    assert!(
        text.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&text.stderr)
    );
    assert!(
        !text
            .stdout
            .iter()
            .any(|byte| *byte == 0x1b || *byte == 0x07),
        "raw terminal controls reached stdout: {:?}",
        String::from_utf8_lossy(&text.stdout)
    );

    let rendered = String::from_utf8_lossy(&text.stdout);

    assert!(
        rendered.contains("before \\x1B]0;pwned\\x07 after"),
        "{rendered}"
    );
    assert!(
        rendered.contains("file \\x1B]52;c;x\\x07 end"),
        "{rendered}"
    );

    let json = run(&mut project, &["--format", "json"]).await;

    assert!(
        json.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&json.stderr)
    );
    assert!(
        !json
            .stdout
            .iter()
            .any(|byte| *byte == 0x1b || *byte == 0x07),
        "serde_json must escape controls"
    );

    let escaped = String::from_utf8_lossy(&json.stdout);

    assert!(escaped.contains("\\u001b]0;pwned\\u0007"), "{escaped}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_skill_description_cannot_emit_terminal_controls() {
    let server = FakeServer::start(Vec::new()).await;
    let project = Project::new(&server);

    project.write_user_skill("evil", "\"look \\x1b[31mred\"", "body");

    let output = project
        .command()
        .args(["skills", "list"])
        .output()
        .expect("list");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !output.stdout.contains(&0x1b),
        "a skill description reached stdout unescaped: {:?}",
        String::from_utf8_lossy(&output.stdout)
    );

    let table = String::from_utf8_lossy(&output.stdout);

    assert!(table.contains("evil"), "{table}");
    assert!(table.contains("look \\x1B[31mred"), "{table}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skills_install_and_update_round_trip_from_a_local_repository() {
    let server = FakeServer::start(Vec::new()).await;
    let project = Project::new(&server);
    let repo = project.home.path().join("repositories/review");
    let first = init_skill_repository(&repo, "First description.");

    let install = project
        .command()
        .args(["skills", "install", &repo.display().to_string()])
        .output()
        .expect("install");

    assert!(
        install.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&install.stderr)
    );

    let installed = project.home.path().join("config/dx/skills/review");
    let marker = std::fs::read_to_string(installed.join(".dx-skill.toml")).expect("marker");

    assert!(
        marker.contains(&format!("commit = \"{first}\"")),
        "{marker}"
    );

    let list = project
        .command()
        .args(["skills", "list", "--json"])
        .output()
        .expect("list");

    assert!(list.status.success());

    let listed: Value = serde_json::from_slice(&list.stdout).expect("json list");
    let skills = listed.as_array().expect("array");

    assert_eq!(
        skills[0]["name"],
        json!("review"),
        "stderr: {}",
        String::from_utf8_lossy(&list.stderr)
    );
    assert_eq!(skills[0]["commit"], json!(first));
    assert_eq!(skills[0]["source"], json!("user"));

    std::fs::write(
        repo.join("SKILL.md"),
        "---\nname: review\ndescription: Second description.\n---\nSecond body.\n",
    )
    .expect("second skill");
    let second = commit_skill_repository(&repo, "second");

    let update = project
        .command()
        .args(["skills", "update", "review"])
        .output()
        .expect("update");

    assert!(
        update.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&update.stderr)
    );

    let marker = std::fs::read_to_string(installed.join(".dx-skill.toml")).expect("marker");

    assert!(
        marker.contains(&format!("commit = \"{second}\"")),
        "{marker}"
    );
    assert!(
        std::fs::read_to_string(installed.join("SKILL.md"))
            .expect("skill")
            .contains("Second description.")
    );
}

/// Wait until the run has created its journal, and return its path.
#[cfg(feature = "headless")]
fn wait_for_journal(project: &Project) -> std::path::PathBuf {
    let sessions = project.state().join("sessions");
    let deadline = std::time::Instant::now() + Duration::from_secs(30);

    loop {
        if let Ok(entries) = std::fs::read_dir(&sessions) {
            let paths = entries
                .filter_map(Result::ok)
                .map(|entry| entry.path().join("journal.jsonl"))
                .collect::<Vec<_>>();

            if let Some(path) = paths.into_iter().find(|path| path.exists()) {
                return path;
            }
        }

        assert!(
            std::time::Instant::now() < deadline,
            "the run never created a journal"
        );

        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Append one raw journal record, as the build that wrote it would have.
#[cfg(feature = "headless")]
fn append_journal(path: &std::path::Path, record: &str) {
    use std::io::Write;

    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .expect("open the journal");

    writeln!(file, "{record}").expect("append the record");
}

/// Wait until a file contains `needle`, bounded so a broken turn fails fast.
#[cfg(feature = "headless")]
fn wait_for_file_contains(path: &std::path::Path, needle: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);

    loop {
        if std::fs::read_to_string(path)
            .map(|text| text.contains(needle))
            .unwrap_or(false)
        {
            return;
        }

        assert!(
            std::time::Instant::now() < deadline,
            "{} never contained {needle:?}: {:?}",
            path.display(),
            std::fs::read_to_string(path)
        );

        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Wait until a member's request has reached the server.
#[cfg(feature = "headless")]
fn wait_for_child_request(server: &FakeServer) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);

    loop {
        if server.requests().iter().any(|request| {
            request.body["messages"][0]["content"]
                .as_str()
                .is_some_and(|prompt| prompt.contains("<subagent"))
        }) {
            return;
        }

        assert!(
            std::time::Instant::now() < deadline,
            "the member never sent a request; server saw {} requests",
            server.requests().len()
        );

        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Wait until the server has received at least one request.
#[cfg(feature = "headless")]
fn wait_for_requests(server: &FakeServer) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);

    loop {
        if !server.requests().is_empty() {
            return;
        }

        assert!(
            std::time::Instant::now() < deadline,
            "the run never contacted the provider"
        );

        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Wait for a spawned process with a hard deadline, so a cleanup bug fails the
/// test instead of hanging the suite.
#[cfg(feature = "headless")]
fn wait_with_output_bounded(
    mut child: std::process::Child,
    timeout: Duration,
) -> std::process::Output {
    let deadline = std::time::Instant::now() + timeout;

    loop {
        if child.try_wait().expect("poll child").is_some() {
            return child.wait_with_output().expect("collect child output");
        }

        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();

            panic!("the dx process did not exit within {timeout:?}");
        }

        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The root journal's records of one kind, oldest first.
#[cfg(feature = "headless")]
fn journal_records(journal: &std::path::Path, kind: &str) -> Vec<Value> {
    std::fs::read_to_string(journal)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|record| record["kind"] == kind)
        .collect()
}

/// Every `/swarm` command is a usage error in headless execution before any
/// work, with guidance to the terminal interface.
#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn swarm_commands_are_refused_in_headless_with_terminal_guidance() {
    let server = FakeServer::start(vec![Reply::body(text_stream("unexpected"))]).await;
    let project = Project::new(&server);

    for prompt in [
        "/swarm",
        "/swarm start",
        "/swarm board",
        "/swarm status",
        "/swarm finish",
        "/swarm budget 3",
        "/swarm --budget 5 audit the parser",
        "/swarm start --budget 2 audit the parser",
        "/swarm audit the parser",
        "  /swarm audit the parser",
    ] {
        let output = project
            .command()
            .args(["run", prompt, "--format", "json"])
            .output()
            .expect("the refused run");

        assert_eq!(output.status.code(), Some(2), "{prompt:?} is a usage error");

        let stderr = String::from_utf8_lossy(&output.stderr);

        assert!(
            stderr.contains("terminal interface") && stderr.contains("/swarm"),
            "{prompt:?}: missing terminal-interface guidance: {stderr}"
        );
        assert!(output.stdout.is_empty(), "{prompt:?} wrote output");
    }

    assert!(
        server.requests().is_empty(),
        "a refused command never reaches the model: {:?}",
        server.requests().len()
    );
    assert!(
        !project.state().join("sessions").exists(),
        "a refused command leaves no session behind"
    );
}

/// A run without a swarm is the one turn it always was.
#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plain_headless_run_carries_no_swarm_completion_event() {
    let server = FakeServer::start(vec![Reply::body(text_stream("hello"))]).await;
    let project = Project::new(&server);

    let output = project
        .command()
        .args(["run", "say hello", "--format", "json"])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    let types = event_types(&events);

    assert!(
        !types.iter().any(|kind| kind.starts_with("swarm")
            || kind.starts_with("board_")
            || *kind == "run_finished"
            || kind.starts_with("member_")),
        "{types:?}"
    );
}

/// SIGTERM while waiting for a model answer exits 143 without hanging on the
/// gated reply, and leaves a resumable journal.
#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sigterm_while_idle_exits_cleanly_and_the_session_resumes() {
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let server = FakeServer::start(vec![
        Reply::body(text_stream("ANSWER-THAT-NEVER-ARRIVES"))
            .with_gate(std::sync::Arc::clone(&gate)),
    ])
    .await;
    let mut project = Project::new(&server);
    let running = project
        .raw_command()
        .args(["run", "wait for the model", "--format", "json"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("start the run");

    wait_for_journal(&project);
    wait_for_requests(&server);

    let status = std::process::Command::new(bash_on_path())
        .args(["-c", &format!("kill -TERM {}", running.id())])
        .status()
        .expect("send SIGTERM");

    assert!(status.success(), "SIGTERM was not delivered");

    let output = wait_with_output_bounded(running, Duration::from_secs(20));

    assert_eq!(
        output.status.code(),
        Some(143),
        "SIGTERM must exit through the graceful path; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The session remains resumable after the clean signal shutdown: a fresh
    // process loads it and the earlier prompt is history, not replayed work.
    let id = session_id(&project);
    let resumed_server = FakeServer::start(vec![Reply::body(text_stream("continued"))]).await;
    project.base_url = resumed_server.base_url();

    let output = project
        .command()
        .args(["run", "--resume", &id, "carry on", "--format", "json"])
        .output()
        .expect("resume");

    assert!(
        output.status.success(),
        "resume after SIGTERM failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = resumed_server.requests();

    assert_eq!(requests.len(), 1, "{requests:?}");
    let messages = &requests[0].body["messages"];

    assert_eq!(messages[1]["content"], json!("wait for the model"));
    assert_eq!(messages[2]["content"], json!("carry on"));
}

/// SIGTERM with a working child still publishes its pause state and warning
/// into the healthy output tail before closing, without replaying it on resume.
#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sigterm_with_working_child_publishes_pause_tail_and_never_replays_it() {
    let child_gate = std::sync::Arc::new(tokio::sync::Notify::new());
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
            .with_gate(std::sync::Arc::clone(&child_gate))
            .for_child_agent(),
        Reply::sse(chunked(text_stream("ROOT-NEVER-FINISHED"), 4))
            .with_gate(std::sync::Arc::new(tokio::sync::Notify::new()))
            .for_parent(),
    ])
    .await;
    let mut project = Project::new(&server);
    let running = project
        .raw_command()
        .args(["run", "start the job", "--format", "json"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("start the run");

    let journal = wait_for_journal(&project);
    wait_for_child_request(&server);

    let status = std::process::Command::new(bash_on_path())
        .args(["-c", &format!("kill -TERM {}", running.id())])
        .status()
        .expect("send SIGTERM");

    assert!(status.success(), "SIGTERM was not delivered");

    let output = wait_with_output_bounded(running, Duration::from_secs(20));

    assert_eq!(
        output.status.code(),
        Some(143),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);
    assert!(
        events.iter().any(|event| {
            event["event"]["type"] == json!("member_state")
                && event["event"]["status"] == json!("paused")
        }),
        "the paused member state reaches the interrupted output tail: {events:?}"
    );
    let warning = events
        .iter()
        .position(|event| {
            event["event"]["type"] == json!("warning")
                && event["event"]["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("paused 1 child agent")
        })
        .expect("the pause warning reaches the interrupted output tail");
    assert_eq!(
        warning + 1,
        events.len(),
        "the pause warning closes the healthy output tail: {events:?}"
    );

    let paused = journal_records(&journal, "member_state");
    assert!(
        paused
            .iter()
            .any(|record| record["status"] == json!("paused")),
        "the interruption is recorded in the journal: {paused:?}"
    );

    let id = session_id(&project);
    let resumed_server = FakeServer::start(vec![Reply::body(text_stream("continued"))]).await;
    project.base_url = resumed_server.base_url();
    let output = project
        .command()
        .args(["run", "--resume", &id, "carry on", "--format", "json"])
        .output()
        .expect("resume");

    assert!(
        output.status.success(),
        "resume after SIGTERM failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        resumed_server.requests().len(),
        1,
        "the paused member was replayed on resume"
    );
}

/// SIGTERM mid-tool cancels the in-flight call, records it indeterminate and
/// never replays it on resume.
#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sigterm_during_a_tool_records_indeterminate_and_never_replays_it() {
    let marker_dir = TempDir::new().expect("marker dir");
    let marker = marker_dir.path().join("sigterm-marker");
    let command = format!(
        "echo started >> '{}'; sleep 60; echo done >> '{}'",
        marker.display(),
        marker.display()
    );
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-sleep",
            "bash",
            &json!({ "command": command }),
        )),
        Reply::body(text_stream("resumed after signal")),
    ])
    .await;
    let mut project = Project::new(&server);
    let running = project
        .raw_command()
        .args(["run", "run a long tool", "--format", "json"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("start the run");

    let journal = wait_for_journal(&project);

    // The dispatch intent is synced before the tool can run, so the marker
    // proves the tool started only after its intent was durable.
    wait_for_file_contains(&marker, "started");
    assert!(
        !journal_records(&journal, "dispatch").is_empty(),
        "the dispatch intent was not journaled before the tool ran"
    );

    let status = std::process::Command::new(bash_on_path())
        .args(["-c", &format!("kill -TERM {}", running.id())])
        .status()
        .expect("send SIGTERM");

    assert!(status.success(), "SIGTERM was not delivered");

    let output = wait_with_output_bounded(running, Duration::from_secs(20));

    assert_eq!(
        output.status.code(),
        Some(143),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let results = journal_records(&journal, "tool_result");

    assert!(
        results.iter().any(|record| {
            record["result"]["call_id"] == "call-sleep"
                && record["result"]["status"] == "indeterminate"
        }),
        "the cancelled call must be recorded indeterminate: {results:?}"
    );
    let marker_text = std::fs::read_to_string(&marker).expect("marker");
    assert!(marker_text.contains("started"), "{marker_text}");
    assert!(
        !marker_text.contains("done"),
        "the cancelled tool kept running after SIGTERM: {marker_text}"
    );

    // Resume with a fresh server: the interrupted call is not dispatched again.
    let id = session_id(&project);
    let resumed_server =
        FakeServer::start(vec![Reply::body(text_stream("resumed after signal"))]).await;
    project.base_url = resumed_server.base_url();

    let output = project
        .command()
        .args(["run", "--resume", &id, "carry on", "--format", "json"])
        .output()
        .expect("resume");

    assert!(
        output.status.success(),
        "resume after SIGTERM failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = resumed_server.requests();

    assert_eq!(
        requests.len(),
        1,
        "resume replayed the interrupted tool: {requests:?}"
    );
    assert_eq!(
        journal_records(&journal, "dispatch").len(),
        1,
        "resume dispatched a second call"
    );
    assert!(
        !std::fs::read_to_string(&marker)
            .expect("marker")
            .contains("done"),
        "the interrupted tool was replayed"
    );
}
