//! Behavioral tests for discoverability: completions, verbose version, and
//! scoped global options in subcommand help.

use std::path::Path;
use std::process::{Command, Output};

use tempfile::TempDir;

struct Fixture {
    project: TempDir,
    home: TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self {
            project: TempDir::new().expect("project dir"),
            home: TempDir::new().expect("home dir"),
        }
    }

    fn raw_command(&self) -> Command {
        let mut command = Command::new(assert_cmd::cargo::cargo_bin("dx"));

        command
            .current_dir(self.project.path())
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join("config"))
            .env("XDG_STATE_HOME", self.home.path().join("state"))
            .env("XDG_CACHE_HOME", self.home.path().join("cache"))
            .env("XDG_CONFIG_DIRS", self.home.path().join("xdg"))
            .env("DX_LOG", "off")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("DX_MODEL")
            .env_remove("DX_MODE")
            .env_remove("DX_SANDBOX")
            .env_remove("DX_LIVE_TESTS")
            .env_remove("OPENROUTER_API_KEY")
            .env_remove("OPENCODE_GO_API_KEY")
            .env_remove("LITELLM_API_KEY")
            .env_remove("LITELLM_BASE_URL")
            .env_remove("OPENAI_API_KEY")
            .env_remove("VISUAL")
            .env_remove("EDITOR")
            .env_remove("RUST_LOG");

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

    fn run(&self, args: &[&str]) -> Output {
        self.raw_command().args(args).output().expect("run dx")
    }

    fn run_with_stdin(&self, args: &[&str], input: &str) -> Output {
        use std::io::Write as _;
        use std::process::Stdio;

        let mut command = self.raw_command();
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn dx");

        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(input.as_bytes()).expect("write stdin");
        }

        child.wait_with_output().expect("wait dx")
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn normalize_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn help_has(help: &str, flag: &str) -> bool {
    help.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .any(|word| word == flag)
}

fn check_shell_syntax(shell: &str, script: &str) {
    if Command::new(shell).arg("--version").output().is_err() {
        return;
    }

    let file = tempfile::NamedTempFile::new().expect("completion script");
    std::fs::write(file.path(), script).expect("write completion script");

    let output = Command::new(shell)
        .args(["-n", file.path().to_str().expect("utf-8 path")])
        .output()
        .expect("syntax check completion script");

    assert!(
        output.status.success(),
        "{shell} rejected generated completions:\n{}\n--- script ---\n{script}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn completions_generate_bash_zsh_and_fish_scripts() {
    let fixture = Fixture::new();

    for (shell, markers) in [
        ("bash", &["_dx()", "complete"][..]),
        ("zsh", &["#compdef dx", "_dx"][..]),
        ("fish", &["complete -c dx"][..]),
    ] {
        let output = fixture.run(&["completions", shell]);

        assert!(
            output.status.success(),
            "completions {shell} failed: {}",
            stderr(&output)
        );

        let script = stdout(&output);
        assert!(
            !script.trim().is_empty(),
            "completions {shell} produced no output"
        );
        for marker in markers {
            assert!(
                script.contains(marker),
                "completions {shell} missing {marker:?}:\n{script}"
            );
        }
        check_shell_syntax(shell, &script);

        assert!(
            !fixture.home.path().join("state/dx").exists(),
            "completions must not create state"
        );
    }

    let bash = stdout(&fixture.run(&["completions", "bash"]));
    let sessions_line = bash
        .lines()
        .skip_while(|line| line.trim() != "dx__subcmd__sessions)")
        .nth(1)
        .unwrap_or_else(|| panic!("missing sessions completion block in:\n{bash}"));
    assert!(sessions_line.contains("--log"), "{sessions_line}");
    assert!(sessions_line.contains("--json"), "{sessions_line}");
    assert!(
        !sessions_line.contains("--trust-project"),
        "{sessions_line}"
    );
    assert!(!sessions_line.contains("--mode"), "{sessions_line}");
    assert!(!sessions_line.contains("--resume"), "{sessions_line}");

    #[cfg(feature = "acp")]
    {
        assert!(
            bash.contains("dx,acp)"),
            "acp subcommand missing in:\n{bash}"
        );
        let acp_line = bash
            .lines()
            .skip_while(|line| line.trim() != "dx__subcmd__acp)")
            .nth(1)
            .unwrap_or_else(|| panic!("missing acp completion block in:\n{bash}"));
        for flag in ["--config", "--log", "--mode", "--model", "--trust-project"] {
            assert!(acp_line.contains(flag), "{acp_line}");
        }
        assert!(!acp_line.contains("--resume"), "{acp_line}");
        assert!(!acp_line.contains("--continue"), "{acp_line}");
    }

    let logout_line = bash
        .lines()
        .skip_while(|line| line.trim() != "dx__subcmd__logout)")
        .nth(1)
        .unwrap_or_else(|| panic!("missing logout completion block in:\n{bash}"));
    assert!(logout_line.contains("--log"), "{logout_line}");
    assert!(!logout_line.contains("--config"), "{logout_line}");

    let singular = fixture.run(&["completion", "bash"]);
    assert!(singular.status.success(), "{}", stderr(&singular));
    assert_eq!(
        stdout(&singular),
        stdout(&fixture.run(&["completions", "bash"]))
    );
}

fn copied_dx(dir: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let binary = dir.join("dx");
    std::fs::copy(assert_cmd::cargo::cargo_bin("dx"), &binary).expect("copy dx");
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))
        .expect("make dx executable");

    binary
}

fn write_executable(path: &Path, contents: &str) {
    use std::os::unix::fs::PermissionsExt;

    std::fs::write(path, contents).expect("write executable");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .expect("make executable");
}

fn version_line(text: &str, key: &str) -> String {
    text.lines()
        .find_map(|line| line.strip_prefix(key).map(|value| value.trim().to_owned()))
        .unwrap_or_else(|| panic!("missing {key:?} line in:\n{text}"))
}

fn git_head_revision() -> Option<String> {
    let output = Command::new("git")
        .args([
            "-C",
            env!("CARGO_MANIFEST_DIR"),
            "rev-parse",
            "--short=12",
            "HEAD",
        ])
        .output()
        .ok()?;

    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|revision| !revision.is_empty())
}

#[test]
fn verbose_version_reports_revision_architecture_worker_and_sandbox() {
    let fixture = Fixture::new();
    let install = TempDir::new().expect("install dir");
    let dx = copied_dx(install.path());

    let short = Command::new(&dx)
        .arg("--version")
        .env("HOME", fixture.home.path())
        .env_remove("DX_SANDBOX")
        .output()
        .expect("run dx --version");
    assert!(short.status.success(), "{}", stderr(&short));
    assert_eq!(
        stdout(&short).trim(),
        format!("dx {}", env!("CARGO_PKG_VERSION"))
    );

    let verbose = Command::new(&dx)
        .args(["--version", "--verbose"])
        .env("HOME", fixture.home.path())
        .env("DX_SANDBOX", "disabled")
        .output()
        .expect("run dx --version --verbose");
    assert!(verbose.status.success(), "{}", stderr(&verbose));
    let text = stdout(&verbose);

    assert!(
        text.lines().next() == Some(format!("dx {}", env!("CARGO_PKG_VERSION")).as_str()),
        "verbose version must start with the version line:\n{text}"
    );

    let revision = version_line(&text, "revision:");
    assert!(!revision.is_empty(), "{text}");
    if let Some(expected) = option_env!("DX_BUILD_REVISION")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        assert_eq!(revision, expected);
    } else if let Some(expected) = git_head_revision() {
        assert!(
            revision.starts_with(&expected),
            "expected revision {expected:?}, got {revision:?}\n{text}"
        );
    }

    assert_eq!(
        version_line(&text, "architecture:"),
        format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS)
    );

    let worker = version_line(&text, "worker:");
    assert!(
        worker.starts_with("missing"),
        "expected missing worker beside copied dx, got {worker:?}\n{text}"
    );

    let sandbox = version_line(&text, "sandbox:");
    assert!(
        sandbox.starts_with("disabled") && sandbox.contains("DX_SANDBOX=disabled"),
        "expected disabled sandbox, got {sandbox:?}\n{text}"
    );

    // A companion worker beside dx is reported as available.
    write_executable(
        &install.path().join("dx-codemode-worker"),
        "#!/bin/sh\nexit 0\n",
    );
    let with_worker = Command::new(&dx)
        .args(["--version", "--verbose"])
        .env("HOME", fixture.home.path())
        .env("DX_SANDBOX", "disabled")
        .output()
        .expect("run dx --version --verbose with worker");
    assert!(with_worker.status.success(), "{}", stderr(&with_worker));
    let text = stdout(&with_worker);
    let worker = version_line(&text, "worker:");
    assert!(
        worker.starts_with("available"),
        "expected available worker, got {worker:?}\n{text}"
    );
    assert!(
        worker.contains("dx-codemode-worker"),
        "worker line should name the companion path: {worker:?}"
    );

    // A bwrap on PATH reports an available sandbox on supported targets.
    if cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
        let bin = TempDir::new().expect("fake bin dir");
        write_executable(&bin.path().join("bwrap"), "#!/bin/sh\nexit 0\n");

        let with_sandbox = Command::new(&dx)
            .args(["--version", "--verbose"])
            .env("HOME", fixture.home.path())
            .env("PATH", bin.path())
            .env_remove("DX_SANDBOX")
            .output()
            .expect("run dx --version --verbose with bwrap");
        assert!(with_sandbox.status.success(), "{}", stderr(&with_sandbox));
        let text = stdout(&with_sandbox);
        assert_eq!(version_line(&text, "sandbox:"), "available", "{text}");
    }
}

#[test]
fn verbose_flag_requires_version() {
    let fixture = Fixture::new();
    let output = fixture.run(&["--verbose"]);

    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(stderr(&output).contains("--version"), "{}", stderr(&output));
}

#[test]
fn trust_project_help_states_the_required_wording() {
    let fixture = Fixture::new();
    let output = fixture.run(&["--help"]);
    assert!(output.status.success(), "{}", stderr(&output));

    let help = normalize_whitespace(&stdout(&output));
    for sentence in [
        "Trust this project's configuration for this invocation only.",
        "Use only with projects you trust.",
        "The decision is not saved.",
    ] {
        assert!(help.contains(sentence), "missing {sentence:?} in:\n{help}");
    }
    assert!(!help.contains("safe in a script"), "{help}");
}

#[test]
fn root_help_and_completions_only_advertise_available_frontends() {
    let fixture = Fixture::new();
    let help = normalize_whitespace(&stdout(&fixture.run(&["--help"])));
    let bash = stdout(&fixture.run(&["completions", "bash"]));

    assert!(help.contains("models"), "{help}");
    assert_eq!(help.contains("`dx`"), cfg!(feature = "tui"), "{help}");
    assert_eq!(
        help.contains("`dx run`"),
        cfg!(feature = "headless"),
        "{help}"
    );
    assert_eq!(bash.contains("dx,run)"), cfg!(feature = "headless"));

    let root = bash
        .lines()
        .skip_while(|line| line.trim() != "dx)")
        .nth(1)
        .expect("root completion options");
    let can_resume = cfg!(any(feature = "tui", feature = "headless"));

    for flag in ["--resume", "--continue"] {
        assert_eq!(help.contains(flag), can_resume, "{help}");
        assert_eq!(root.contains(flag), can_resume, "{root}");
    }
}

#[test]
fn subcommand_help_only_advertises_applicable_global_options() {
    let fixture = Fixture::new();

    let cases: &[(&[&str], &[&str], &[&str])] = &[
        (
            &["--help"],
            &[
                "--version",
                "--verbose",
                "--config",
                "--log",
                "--mode",
                "--model",
                "--trust-project",
            ],
            &[],
        ),
        #[cfg(feature = "acp")]
        (
            &["acp", "--help"],
            &["--config", "--log", "--mode", "--model", "--trust-project"],
            &["--resume", "--continue"],
        ),
        #[cfg(feature = "headless")]
        (
            &["run", "--help"],
            &[
                "--config",
                "--log",
                "--resume",
                "--continue",
                "--mode",
                "--model",
                "--trust-project",
                "--format",
                "--max-steps",
            ],
            &[],
        ),
        (
            &["models", "--help"],
            &["--config", "--log", "--trust-project", "--json"],
            &["--mode", "--model", "--resume", "--continue"],
        ),
        (
            &["sessions", "--help"],
            &["--log", "--json", "show", "export", "delete", "prune"],
            &[
                "--config",
                "--mode",
                "--model",
                "--resume",
                "--continue",
                "--trust-project",
            ],
        ),
        (
            &["sessions", "show", "--help"],
            &["--log", "--json"],
            &[
                "--config",
                "--mode",
                "--model",
                "--resume",
                "--continue",
                "--trust-project",
            ],
        ),
        (
            &["config", "--help"],
            &[
                "--log", "show", "path", "validate", "edit", "init", "set", "unset",
            ],
            &[
                "--config",
                "--mode",
                "--model",
                "--resume",
                "--continue",
                "--trust-project",
            ],
        ),
        (
            &["config", "show", "--help"],
            &["--config", "--log", "--mode", "--model", "--trust-project"],
            &["--resume", "--continue"],
        ),
        (
            &["config", "validate", "--help"],
            &["--config", "--log", "--mode", "--model", "--trust-project"],
            &["--resume", "--continue"],
        ),
        (
            &["config", "path", "--help"],
            &["--log"],
            &[
                "--config",
                "--mode",
                "--model",
                "--resume",
                "--continue",
                "--trust-project",
            ],
        ),
        (
            &["skills", "--help"],
            &["--config", "--log", "--trust-project"],
            &["--mode", "--model", "--resume", "--continue"],
        ),
        (
            &["skills", "list", "--help"],
            &["--config", "--log", "--trust-project", "--json"],
            &["--mode", "--model", "--resume", "--continue"],
        ),
        (
            &["usage", "--help"],
            &["--log", "--format", "--session", "--rebuild"],
            &[
                "--config",
                "--mode",
                "--model",
                "--resume",
                "--continue",
                "--trust-project",
            ],
        ),
        (
            &["trust", "--help"],
            &["--log", "list", "revoke"],
            &[
                "--config",
                "--mode",
                "--model",
                "--resume",
                "--continue",
                "--trust-project",
            ],
        ),
        (
            &["doctor", "--help"],
            &[
                "--config",
                "--log",
                "--model",
                "--trust-project",
                "--format",
                "--json",
            ],
            &["--mode", "--resume", "--continue"],
        ),
        (
            &["login", "--help"],
            &["--config", "--log", "--trust-project"],
            &["--mode", "--model", "--resume", "--continue"],
        ),
        (
            &["logout", "--help"],
            &["--log"],
            &[
                "--config",
                "--mode",
                "--model",
                "--resume",
                "--continue",
                "--trust-project",
            ],
        ),
        (
            &["completions", "--help"],
            &["--log", "bash", "zsh", "fish"],
            &[
                "--config",
                "--mode",
                "--model",
                "--resume",
                "--continue",
                "--trust-project",
            ],
        ),
    ];

    for (args, expected, rejected) in cases {
        let output = fixture.run(args);
        assert!(
            output.status.success(),
            "dx {} --help failed: {}",
            args.join(" "),
            stderr(&output)
        );
        let help = stdout(&output);

        for flag in *expected {
            assert!(
                help_has(&help, flag),
                "dx {} --help missing {flag}:\n{help}",
                args.join(" ")
            );
        }
        for flag in *rejected {
            assert!(
                !help_has(&help, flag),
                "dx {} --help must not advertise {flag}:\n{help}",
                args.join(" ")
            );
        }
    }
}

#[test]
fn existing_global_option_acceptance_is_preserved() {
    let fixture = Fixture::new();

    // Headless/agents fixtures prepend `--trust-project` to every invocation,
    // including commands whose help hides that flag.
    let sessions = fixture.run(&[
        "sessions",
        "--mode",
        "plan",
        "--model",
        "openrouter:vendor/model",
        "--config",
        "missing.toml",
        "--trust-project",
        "--resume",
        "session-1",
        "--json",
    ]);
    assert!(sessions.status.success(), "{}", stderr(&sessions));
    assert_eq!(stdout(&sessions), "[]\n");

    let usage = fixture.run(&[
        "--trust-project",
        "usage",
        "--resume",
        "session-1",
        "--json",
    ]);
    assert!(usage.status.success(), "{}", stderr(&usage));

    let trust = fixture.run(&[
        "--trust-project",
        "trust",
        "list",
        "--mode",
        "plan",
        "--config",
        "missing.toml",
    ]);
    assert!(trust.status.success(), "{}", stderr(&trust));
    assert!(
        stdout(&trust).contains("no trusted projects"),
        "{}",
        stdout(&trust)
    );

    let config_path = fixture.run(&[
        "config",
        "path",
        "--mode",
        "plan",
        "--model",
        "openrouter:vendor/model",
        "--config",
        "missing.toml",
        "--trust-project",
    ]);
    assert!(config_path.status.success(), "{}", stderr(&config_path));

    let skills = fixture.run(&["skills", "list", "--mode", "plan", "--trust-project"]);
    assert!(skills.status.success(), "{}", stderr(&skills));

    let openrouter = fixture.run_with_stdin(
        &["--trust-project", "login", "openrouter"],
        "sk-or-piped-key\n",
    );
    assert!(openrouter.status.success(), "{}", stderr(&openrouter));

    let opencode = fixture.run_with_stdin(
        &["--config", "missing.toml", "login", "opencode-go"],
        "opencode-go-piped-key\n",
    );
    assert!(opencode.status.success(), "{}", stderr(&opencode));

    let logout_api = fixture.run(&["--trust-project", "logout", "opencode-go"]);
    assert!(logout_api.status.success(), "{}", stderr(&logout_api));
    let logout_chatgpt = fixture.run(&["--config", "missing.toml", "logout", "chatgpt"]);
    assert!(
        logout_chatgpt.status.success(),
        "{}",
        stderr(&logout_chatgpt)
    );
    let logout_after = fixture.run(&["logout", "--config", "missing.toml", "openrouter"]);
    assert!(logout_after.status.success(), "{}", stderr(&logout_after));
}

#[test]
fn usage_rebuild_retains_deleted_session_ledger_entries() {
    use serde_json::json;

    let fixture = Fixture::new();
    let state = fixture.home.path().join("state/dx");
    let journal = state.join("sessions/deleted-session/journal.jsonl");
    std::fs::create_dir_all(journal.parent().expect("session dir")).expect("create session dir");
    let records = [
        json!({
            "v": 1,
            "at": 1797206400,
            "kind": "header",
            "session_id": "deleted-session",
            "project_root": fixture.project.path().display().to_string(),
            "created_at": 1797206400,
            "model": "openrouter:vendor/model",
            "mode": "coding",
        }),
        json!({
            "v": 1,
            "at": 1797206401,
            "kind": "message",
            "message": {
                "role": "user",
                "content": [{ "kind": "text", "text": "historical prompt" }],
            },
        }),
        json!({
            "v": 1,
            "at": 1797206402,
            "kind": "usage",
            "record": {
                "request_id": "old-r1",
                "model": "vendor/model",
                "agent": "root",
                "kind": "turn",
                "usage": {
                    "input_tokens": 120,
                    "output_tokens": 30,
                    "cost_usd": "0.75",
                    "charge_source": "reported_usd",
                    "generation_id": "gen-old",
                },
            },
        }),
    ];
    let text = records
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&journal, format!("{text}\n")).expect("write journal");

    let ledger = state.join("usage/ledger.jsonl");
    let rebuilt = fixture.run(&["usage", "--rebuild", "--format", "json"]);
    assert!(rebuilt.status.success(), "{}", stderr(&rebuilt));
    let before: serde_json::Value =
        serde_json::from_slice(&rebuilt.stdout).expect("usage snapshot JSON");
    assert_eq!(before["totals"]["logical_requests"], json!(1));
    assert_eq!(before["totals"]["input_tokens"]["value"], json!(120));
    assert_eq!(
        before["totals"]["charges"]["reported_usd"]["value"],
        json!("0.75")
    );
    let ledger_before = std::fs::read_to_string(&ledger).expect("ledger file");
    assert!(
        ledger_before.contains("\"session_id\":\"deleted-session\""),
        "{ledger_before}"
    );

    let deleted = fixture.run(&["sessions", "delete", "deleted-session", "--yes"]);
    assert!(deleted.status.success(), "{}", stderr(&deleted));
    assert!(
        !fixture
            .home
            .path()
            .join("state/dx/sessions/deleted-session")
            .exists()
    );

    let reconciled = fixture.run(&["usage", "--rebuild", "--format", "json"]);
    assert!(reconciled.status.success(), "{}", stderr(&reconciled));
    let after: serde_json::Value =
        serde_json::from_slice(&reconciled.stdout).expect("usage snapshot JSON");
    assert_eq!(after["totals"], before["totals"]);
    let ledger_after = std::fs::read_to_string(&ledger).expect("ledger file");
    assert_eq!(ledger_after, ledger_before);
}

#[test]
fn removed_apply_patch_requires_removing_only_that_denial() {
    let fixture = Fixture::new();
    let config = fixture.home.path().join("config/dx/config.toml");
    std::fs::create_dir_all(config.parent().expect("config dir")).expect("create config dir");
    std::fs::write(
        &config,
        "[provider]\nmodel = \"openrouter:vendor/model\"\n[tools]\ndisabled = [\"apply_patch\", \"bash\"]\n",
    )
    .expect("write old config");

    let old = fixture.run(&["config", "validate"]);
    assert_eq!(old.status.code(), Some(1), "{}", stderr(&old));
    let error = stderr(&old);
    assert!(error.contains("unknown tool `apply_patch`"), "{error}");
    assert!(!error.contains("unknown tool `bash`"), "{error}");

    std::fs::write(
        &config,
        "[provider]\nmodel = \"openrouter:vendor/model\"\n[tools]\ndisabled = [\"bash\"]\n",
    )
    .expect("write migrated config");

    let migrated = fixture.run(&["config", "validate"]);
    assert!(migrated.status.success(), "{}", stderr(&migrated));
    assert!(stdout(&migrated).contains("configuration is valid"));
    let shown = fixture.run(&["config", "show"]);
    assert!(shown.status.success(), "{}", stderr(&shown));
    assert!(
        stdout(&shown).contains("tools.disabled = bash"),
        "{}",
        stdout(&shown)
    );
}

#[test]
fn useful_global_options_remain_accepted() {
    let fixture = Fixture::new();

    let sessions = fixture.run(&["--log", "off", "sessions", "--json"]);
    assert!(sessions.status.success(), "{}", stderr(&sessions));
    assert_eq!(stdout(&sessions), "[]\n");

    let config = fixture.run(&[
        "--trust-project",
        "config",
        "show",
        "--config",
        "missing.toml",
        "--model",
        "openrouter:vendor/model",
        "--mode",
        "plan",
        "--log",
        "off",
    ]);
    assert!(config.status.success(), "{}", stderr(&config));
    let config_out = stdout(&config);
    assert!(
        config_out.contains("provider.model = openrouter:vendor/model  [CLI]"),
        "{config_out}"
    );
    assert!(
        config_out.contains("agent.mode = plan  [CLI]"),
        "{config_out}"
    );

    let skills = fixture.run(&[
        "skills",
        "list",
        "--trust-project",
        "--config",
        "missing.toml",
    ]);
    assert!(skills.status.success(), "{}", stderr(&skills));
}

#[cfg(not(feature = "tui"))]
#[test]
fn feature_bare_invocation_without_tui_reports_missing_interface() {
    let fixture = Fixture::new();
    let output = fixture.run(&[]);

    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("does not include the full-screen interface"),
        "{}",
        stderr(&output)
    );
}

#[cfg(not(feature = "acp"))]
#[test]
fn feature_acp_command_is_hidden_without_acp() {
    let fixture = Fixture::new();
    let output = fixture.run(&["acp", "--help"]);

    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let bash = stdout(&fixture.run(&["completions", "bash"]));
    assert!(!bash.contains("dx,acp)"), "{bash}");
}

#[cfg(not(feature = "headless"))]
#[test]
fn feature_run_command_is_hidden_without_headless() {
    let fixture = Fixture::new();
    let output = fixture.run(&["run", "--help"]);

    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let bash = stdout(&fixture.run(&["completions", "bash"]));
    assert!(!bash.contains("dx,run)"), "{bash}");
}

#[cfg(not(any(feature = "tui", feature = "headless", feature = "acp")))]
#[test]
fn feature_cli_commands_smoke_without_frontends() {
    let fixture = Fixture::new();

    for args in [
        &["config", "path"][..],
        &["sessions", "--json"],
        &["trust", "list"],
        &["login", "--help"],
        &["completions", "bash"],
    ] {
        let output = fixture.run(args);
        assert!(
            output.status.success(),
            "dx {} failed: {}",
            args.join(" "),
            stderr(&output)
        );
    }

    let doctor = fixture.run(&["doctor", "--json"]);
    assert!(
        matches!(doctor.status.code(), Some(0) | Some(1)),
        "dx doctor failed without a report: {}",
        stderr(&doctor)
    );
    let report = stdout(&doctor);
    assert!(report.contains("\"schema_version\""), "{report}");
    assert!(report.contains("images: not built"), "{report}");
}
