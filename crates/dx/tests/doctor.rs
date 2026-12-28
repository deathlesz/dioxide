//! Deterministic integration tests for `dx doctor`.

#[path = "../../dx-sandbox/tests/support/codemode.rs"]
mod codemode_fixture;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const BASELINE_KEY: &str = "sk-or-doctor-baseline-SECRET-0123456789";
const STORED_OR_KEY: &str = "sk-or-stored-SECRET-0123456789";
const STORED_GO_KEY: &str = "oc_sk-stored-SECRET-0123456789";
const STORED_LITELLM_KEY: &str = "sk-litellm-stored-SECRET-0123456789";
const CHATGPT_ACCESS: &str = "ACCESS-SECRET-SENTINEL-0123456789";
const CHATGPT_REFRESH: &str = "REFRESH-SECRET-SENTINEL-0123456789";
const MCP_TOKEN: &str = "MCP-TOKEN-SECRET-SENTINEL";
const MCP_BODY_SECRET: &str = "MCP-BODY-SECRET-SENTINEL";

struct DoctorFixture {
    project: TempDir,
    home: TempDir,
}

impl DoctorFixture {
    fn new() -> Self {
        Self {
            project: TempDir::new().expect("project dir"),
            home: TempDir::new().expect("home dir"),
        }
    }

    fn new_in(parent: &Path) -> Self {
        let project = tempfile::Builder::new()
            .prefix("dx-doctor-project-")
            .tempdir_in(parent)
            .expect("project dir");

        Self {
            project,
            home: TempDir::new().expect("home dir"),
        }
    }

    fn auth_file(&self) -> PathBuf {
        self.home.path().join("state/dx/auth.json")
    }

    fn trust_file(&self) -> PathBuf {
        self.home.path().join("state/dx/trust.json")
    }

    fn state_dir(&self) -> PathBuf {
        self.home.path().join("state/dx")
    }

    fn project_config(&self) -> PathBuf {
        self.project.path().join(".dx/config.toml")
    }

    fn user_config(&self) -> PathBuf {
        self.home.path().join("config/dx/config.toml")
    }

    fn write_project_config(&self, contents: &str) {
        write_file(&self.project_config(), contents);
    }

    fn write_user_config(&self, contents: &str) {
        write_file(&self.user_config(), contents);
    }

    fn command(&self) -> std::process::Command {
        self.command_at(&assert_cmd::cargo::cargo_bin("dx"))
    }

    fn command_at(&self, dx: &Path) -> std::process::Command {
        let mut command = std::process::Command::new(dx);

        command
            .current_dir(self.project.path())
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join("config"))
            .env("XDG_STATE_HOME", self.home.path().join("state"))
            .env("XDG_CACHE_HOME", self.home.path().join("cache"))
            .env("XDG_CONFIG_DIRS", self.home.path().join("xdg"))
            .env("DX_LOG", "off")
            .env("DX_SANDBOX", "disabled")
            .env("DX_MODEL", "openrouter:vendor/test-model")
            .env("OPENROUTER_API_KEY", BASELINE_KEY)
            .env("TERM", "xterm-256color")
            .env_remove("OPENCODE_GO_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .env_remove("LITELLM_API_KEY")
            .env_remove("LITELLM_BASE_URL")
            .env_remove("DX_CHATGPT_SAMPLE_TOKEN")
            .env_remove("DX_CHATGPT_ACCOUNT_ID")
            .env_remove("DX_MODE")
            .env_remove("DX_IMAGE_PROTOCOL")
            .env_remove("TMUX")
            .env_remove("TERM_PROGRAM")
            .env_remove("LC_TERMINAL")
            .env_remove("KITTY_WINDOW_ID")
            .env_remove("NO_COLOR")
            .env_remove("RUST_LOG")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");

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

fn run_doctor(
    fixture: &DoctorFixture,
    args: &[&str],
    configure: impl FnOnce(&mut std::process::Command),
) -> std::process::Output {
    run_doctor_with_bin(
        fixture,
        &assert_cmd::cargo::cargo_bin("dx"),
        args,
        configure,
    )
}

fn run_doctor_with_bin(
    fixture: &DoctorFixture,
    dx: &Path,
    args: &[&str],
    configure: impl FnOnce(&mut std::process::Command),
) -> std::process::Output {
    let mut command = fixture.command_at(dx);

    command.args(args);
    configure(&mut command);
    command.output().expect("run dx doctor")
}

fn parse_report(output: &std::process::Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout is not a JSON report ({error}): {}\nstderr: {}",
            stdout(output),
            stderr(output)
        )
    })
}

fn stdout(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn check<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["checks"]
        .as_array()
        .expect("checks array")
        .iter()
        .find(|check| check["name"] == name)
        .unwrap_or_else(|| panic!("missing check `{name}`: {report}"))
}

fn assert_check_names(report: &Value) {
    let names: Vec<&str> = report["checks"]
        .as_array()
        .expect("checks array")
        .iter()
        .map(|check| check["name"].as_str().expect("check name"))
        .collect();

    assert_eq!(
        names,
        [
            "sandbox",
            "codemode",
            "credentials",
            "terminal",
            "config",
            "trust",
            "mcp"
        ]
    );
}

fn assert_no_secret(output: &std::process::Output, secrets: &[&str]) {
    let out = stdout(output);
    let err = stderr(output);

    for secret in secrets {
        assert!(!out.contains(secret), "stdout leaked `{secret}`: {out}");
        assert!(!err.contains(secret), "stderr leaked `{secret}`: {err}");
    }
}

fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent");
    }

    std::fs::write(path, contents).expect("write file");
}

fn write_private_file(path: &Path, contents: &str) {
    use std::os::unix::fs::PermissionsExt;

    write_file(path, contents);
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
}

fn write_executable(path: &Path, contents: &str) {
    use std::os::unix::fs::PermissionsExt;

    write_file(path, contents);
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

fn stage_executable(source: &Path, destination: &Path) {
    let status = std::process::Command::new("cp")
        .args(["--preserve=mode", "--"])
        .arg(source)
        .arg(destination)
        .status()
        .expect("copy test executable");

    assert!(status.success(), "stage {source:?} at {destination:?}");
}

/// Copy `dx` into an isolated directory with no companion worker beside it.
fn isolated_dx(fixture: &DoctorFixture) -> PathBuf {
    let directory = fixture.home.path().join("dx-bin");

    std::fs::create_dir_all(&directory).expect("create isolated dx bin dir");
    let dx = directory.join("dx");

    stage_executable(&assert_cmd::cargo::cargo_bin("dx"), &dx);
    dx
}

/// A fake bubblewrap that runs the requested command unsandboxed on the host.
fn fake_bwrap_executing_command(bin: &Path) {
    fake_bwrap(
        bin,
        r#"while [ "$#" -gt 0 ]; do
  if [ "$1" = "--" ]; then
    shift
    break
  fi
  shift
done
exec "$@""#,
    );
}

fn bash_on_path() -> PathBuf {
    let path = std::env::var("PATH").expect("PATH must be set");

    std::env::split_paths(&path)
        .map(|directory| directory.join("bash"))
        .find(|candidate| candidate.is_file())
        .expect("bash must be on PATH")
}

fn mcp_server_script() -> PathBuf {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../dx-mcp/tests/support/fake_server.sh");

    assert!(path.is_file(), "missing fixture {}", path.display());

    path
}

fn fake_bwrap(bin: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;

    std::fs::create_dir_all(bin).expect("fake bin dir");
    let path = bin.join("bwrap");
    let contents = format!("#!{}\n{body}\n", bash_on_path().display());

    write_file(&path, &contents);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

fn config_hash(path: &Path) -> String {
    use sha2::Digest;
    use std::fmt::Write as _;

    let digest = sha2::Sha256::digest(std::fs::read(path).expect("read config"));
    let mut hex = String::with_capacity(digest.len() * 2);

    for byte in digest {
        write!(hex, "{byte:02x}").expect("write hex");
    }

    hex
}

fn trust_project(fixture: &DoctorFixture) {
    let hash = config_hash(&fixture.project_config());
    let root = std::fs::canonicalize(fixture.project.path())
        .expect("canonical root")
        .display()
        .to_string();
    let document = json!({
        "version": 1,
        "projects": BTreeMap::from([(
            root,
            json!({"trusted_at": 1_700_000_000u64, "config_sha256": hash}),
        )]),
    });

    write_file(
        &fixture.trust_file(),
        &serde_json::to_string(&document).expect("serialize trust"),
    );
}

#[test]
fn sandbox_probe_rejects_success_without_completion_marker() {
    let fixture = DoctorFixture::new();
    let bin = fixture.home.path().join("fake-bin");
    let dx = isolated_dx(&fixture);

    fake_bwrap(&bin, "exit 0");
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").expect("PATH"));
    let output = run_doctor_with_bin(&fixture, &dx, &["doctor", "--json"], |command| {
        command.env_remove("DX_SANDBOX").env("PATH", path);
    });
    let report = parse_report(&output);
    let sandbox = check(&report, "sandbox");
    let codemode = check(&report, "codemode");

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(sandbox["status"], json!("fail"), "{sandbox}");
    assert_eq!(sandbox["data"]["reason"], json!("probe_incomplete"));
    let detail = sandbox["detail"].as_str().unwrap_or_default();

    assert!(detail.contains("filesystem"), "{sandbox}");
    assert_eq!(codemode["status"], json!("warn"), "{codemode}");
    assert_eq!(codemode["data"]["reason"], json!("missing_worker"));
}

#[cfg(target_os = "linux")]
#[test]
fn doctor_report_write_failure_returns_failure_without_panicking() {
    let fixture = DoctorFixture::new();
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .expect("open /dev/full");
    let output = fixture
        .command()
        .args(["doctor", "--json"])
        .stdout(std::process::Stdio::from(full))
        .output()
        .expect("run dx doctor");
    let stderr = stderr(&output);

    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("cannot write the doctor report"),
        "{stderr}"
    );
    assert!(!stderr.contains("panicked"), "{stderr}");
}

#[test]
fn sandbox_probe_fails_on_namespace_denial_and_reports_other_checks() {
    let fixture = DoctorFixture::new();
    let bin = fixture.home.path().join("fake-bin");

    fake_bwrap(
        &bin,
        "printf 'bwrap: No permissions to create a new namespace, likely because the kernel does \
         not allow non-privileged user namespaces.\\n' >&2; exit 1",
    );
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").expect("PATH"));
    let output = run_doctor(&fixture, &["doctor", "--json"], |command| {
        command.env_remove("DX_SANDBOX").env("PATH", path);
    });
    let report = parse_report(&output);
    let sandbox = check(&report, "sandbox");

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(sandbox["status"], json!("fail"), "{sandbox}");
    assert_eq!(sandbox["data"]["reason"], json!("namespaces_denied"));
    assert!(
        sandbox["summary"]
            .as_str()
            .unwrap_or_default()
            .contains("namespaces"),
        "{sandbox}"
    );
    assert!(
        sandbox["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("No permissions to create a new namespace"),
        "{sandbox}"
    );
    assert_check_names(&report);
    assert_eq!(check(&report, "credentials")["status"], json!("pass"));
    assert_eq!(check(&report, "config")["status"], json!("pass"));
    assert_eq!(check(&report, "trust")["status"], json!("pass"));
    assert_eq!(check(&report, "codemode")["status"], json!("skip"));
}

#[test]
fn sandbox_probe_failure_sanitizes_and_truncates_stderr() {
    let fixture = DoctorFixture::new();
    let bin = fixture.home.path().join("fake-bin");

    fake_bwrap(
        &bin,
        "printf '\\033[31mboom\\033[0m ' >&2; i=0; while [ \"$i\" -lt 500 ]; do printf 'a' >&2; \
         i=$((i+1)); done; printf '\\n' >&2; exit 2",
    );
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").expect("PATH"));
    let output = run_doctor(&fixture, &["doctor"], |command| {
        command.env_remove("DX_SANDBOX").env("PATH", path);
    });
    let text = stdout(&output);

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(!output.stdout.contains(&0x1b), "raw escape reached stdout");
    assert!(!output.stderr.contains(&0x1b), "raw escape reached stderr");
    assert!(text.contains("FAIL"), "{text}");
    assert!(text.contains("bubblewrap probe failed"), "{text}");
    assert!(text.contains("\\x1B[31mboom\\x1B[0m"), "{text}");
    assert!(text.contains("..."), "{text}");
    assert!(!text.contains(&"a".repeat(300)), "stderr was not truncated");
}

#[test]
fn sandbox_probe_fails_when_bwrap_is_missing() {
    let fixture = DoctorFixture::new();
    let empty = fixture.home.path().join("empty-bin");

    std::fs::create_dir_all(&empty).expect("empty bin");
    let output = run_doctor(&fixture, &["doctor", "--json"], |command| {
        command.env_remove("DX_SANDBOX").env("PATH", &empty);
    });
    let report = parse_report(&output);
    let sandbox = check(&report, "sandbox");

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(sandbox["status"], json!("fail"), "{sandbox}");
    assert_eq!(sandbox["data"]["reason"], json!("missing"));
    assert!(
        sandbox["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("not installed"),
        "{sandbox}"
    );
}

#[test]
fn sandbox_check_warns_when_disabled() {
    let fixture = DoctorFixture::new();
    let output = run_doctor(&fixture, &["doctor", "--json"], |_| {});
    let report = parse_report(&output);
    let sandbox = check(&report, "sandbox");

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(sandbox["status"], json!("warn"));
    assert_eq!(sandbox["data"]["disabled"], json!(true));
    assert_eq!(sandbox["data"]["reason"], json!("disabled"));
    assert!(
        sandbox["summary"]
            .as_str()
            .unwrap_or_default()
            .contains("DX_SANDBOX=disabled"),
        "{sandbox}"
    );
}

#[cfg(feature = "tui")]
#[derive(Clone, Copy)]
struct TerminalCase {
    term: Option<&'static str>,
    term_program: Option<&'static str>,
    tmux: Option<&'static str>,
    image_protocol: Option<&'static str>,
    expected_protocol: &'static str,
    expected_detail: Option<&'static str>,
}

#[cfg(feature = "tui")]
fn terminal_cases() -> Vec<TerminalCase> {
    vec![
        TerminalCase {
            term: Some("xterm-kitty"),
            term_program: None,
            tmux: None,
            image_protocol: None,
            expected_protocol: "kitty",
            expected_detail: None,
        },
        TerminalCase {
            term: Some("xterm-sixel"),
            term_program: None,
            tmux: None,
            image_protocol: None,
            expected_protocol: "sixel",
            expected_detail: None,
        },
        TerminalCase {
            term: Some("xterm-256color"),
            term_program: Some("iTerm.app"),
            tmux: None,
            image_protocol: None,
            expected_protocol: "iterm2",
            expected_detail: None,
        },
        TerminalCase {
            term: Some("tmux-256color"),
            term_program: None,
            tmux: Some("/tmp/dx-tmux-0"),
            image_protocol: None,
            expected_protocol: "halfblocks",
            expected_detail: None,
        },
        TerminalCase {
            term: Some("xterm-kitty"),
            term_program: None,
            tmux: None,
            image_protocol: Some("sixel"),
            expected_protocol: "sixel",
            expected_detail: None,
        },
        TerminalCase {
            term: Some("dumb"),
            term_program: None,
            tmux: None,
            image_protocol: None,
            expected_protocol: "halfblocks",
            expected_detail: Some("TERM=dumb"),
        },
        TerminalCase {
            term: None,
            term_program: None,
            tmux: None,
            image_protocol: None,
            expected_protocol: "halfblocks",
            expected_detail: Some("TERM is unset"),
        },
    ]
}

#[cfg(feature = "tui")]
#[test]
fn terminal_env_matrix_reports_protocols_and_headless_environment() {
    let fixture = DoctorFixture::new();

    for case in terminal_cases() {
        let term = case.term;
        let output = run_doctor(&fixture, &["doctor", "--json"], |command| {
            set_optional_env(command, "TERM", case.term);
            set_optional_env(command, "TERM_PROGRAM", case.term_program);
            set_optional_env(command, "TMUX", case.tmux);
            set_optional_env(command, "DX_IMAGE_PROTOCOL", case.image_protocol);
        });
        let report = parse_report(&output);
        let terminal = check(&report, "terminal");

        assert_eq!(
            output.status.code(),
            Some(0),
            "{term:?} {}",
            stderr(&output)
        );
        assert_eq!(terminal["status"], json!("pass"), "{term:?} {terminal}");
        assert_eq!(terminal["data"]["stdin_is_terminal"], json!(false));
        assert_eq!(terminal["data"]["stdout_is_terminal"], json!(false));
        assert_eq!(terminal["data"]["headless"], json!(true));
        assert_eq!(terminal["data"]["environment"], json!("headless"));
        assert_eq!(
            terminal["data"]["image_protocol"],
            json!(case.expected_protocol),
            "{term:?}"
        );
        assert!(terminal.get("detail").is_none(), "{terminal}");

        let summary = terminal["summary"].as_str().unwrap_or_default();

        assert!(
            summary.contains("headless environment") && summary.contains("not terminals")
                || summary.contains("is a terminal"),
            "{term:?}: {summary}"
        );

        if let Some(expected) = case.expected_detail {
            assert!(summary.contains(expected), "{term:?}: {summary}");
        }

        if term.is_none() {
            assert_eq!(terminal["data"]["term"], Value::Null);
        }
    }
}

#[cfg(not(feature = "tui"))]
#[test]
fn feature_doctor_reports_image_protocol_not_built_without_tui() {
    let fixture = DoctorFixture::new();
    let output = run_doctor(&fixture, &["doctor", "--json"], |command| {
        set_optional_env(command, "TERM", Some("xterm-kitty"));
        set_optional_env(command, "DX_IMAGE_PROTOCOL", Some("kitty"));
    });
    let report = parse_report(&output);
    let terminal = check(&report, "terminal");

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(terminal["status"], json!("pass"), "{terminal}");
    assert_eq!(terminal["data"]["headless"], json!(true));
    assert_eq!(terminal["data"]["image_protocol"], json!("not built"));
    assert_eq!(terminal["data"]["image_protocol_override"], json!(false));
    assert!(
        terminal["summary"]
            .as_str()
            .unwrap_or_default()
            .contains("images: not built"),
        "{terminal}"
    );
}

fn set_optional_env(command: &mut std::process::Command, name: &str, value: Option<&str>) {
    match value {
        Some(value) => {
            command.env(name, value);
        }
        None => {
            command.env_remove(name);
        }
    }
}

#[test]
fn stored_credentials_are_reported_and_never_printed() {
    let fixture = DoctorFixture::new();
    let auth = json!({
        "version": 1,
        "openrouter": {"api_key": STORED_OR_KEY},
        "opencode_go": {"api_key": STORED_GO_KEY},
        "litellm": {"api_key": STORED_LITELLM_KEY},
        "chatgpt": {
            "host_id": "urn:uuid:doctor-test",
            "operation": "operation-1",
            "grant": {
                "client_id": "client-1",
                "subject": "subject-1",
                "revision": "revision-1",
                "tokens": {
                    "access_token": CHATGPT_ACCESS,
                    "refresh_token": CHATGPT_REFRESH,
                    "scopes": [
                        "offline_access",
                        "resource.invoke",
                        "chatgpt.tokens.use.direct"
                    ],
                    "expires_at": 1
                }
            }
        }
    });
    let auth_path = fixture.auth_file();

    write_private_file(
        &auth_path,
        &serde_json::to_string_pretty(&auth).expect("serialize auth"),
    );
    let before = std::fs::read(&auth_path).expect("read auth");

    let output = run_doctor(&fixture, &["doctor", "--json"], |command| {
        command.env_remove("OPENROUTER_API_KEY");
    });
    let report = parse_report(&output);
    let credentials = check(&report, "credentials");

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(credentials["status"], json!("pass"), "{credentials}");
    assert_eq!(
        credentials["data"]["sources"]["openrouter"],
        json!("stored")
    );
    assert_eq!(
        credentials["data"]["sources"]["opencode_go"],
        json!("stored")
    );
    assert_eq!(credentials["data"]["sources"]["litellm"], json!("stored"));
    assert_eq!(credentials["data"]["sources"]["chatgpt"], json!("stored"));
    assert_no_secret(
        &output,
        &[
            STORED_OR_KEY,
            STORED_GO_KEY,
            STORED_LITELLM_KEY,
            CHATGPT_ACCESS,
            CHATGPT_REFRESH,
            BASELINE_KEY,
        ],
    );
    assert_eq!(std::fs::read(&auth_path).expect("read auth"), before);
    assert!(
        !fixture.state_dir().join("auth.lock").exists(),
        "doctor must not create credential locks"
    );

    let plain = run_doctor(&fixture, &["doctor"], |command| {
        command.env_remove("OPENROUTER_API_KEY");
    });
    let text = stdout(&plain);

    assert_eq!(plain.status.code(), Some(0), "{}", stderr(&plain));
    assert!(
        text.contains("litellm: stored; openrouter: stored; opencode-go: stored; chatgpt: stored"),
        "{text}"
    );
    assert_no_secret(
        &plain,
        &[
            STORED_OR_KEY,
            STORED_GO_KEY,
            CHATGPT_ACCESS,
            CHATGPT_REFRESH,
        ],
    );
    assert_eq!(std::fs::read(&auth_path).expect("read auth"), before);
}

#[test]
fn environment_credentials_win_and_secrets_never_appear() {
    let fixture = DoctorFixture::new();

    write_private_file(
        &fixture.auth_file(),
        &serde_json::to_string(&json!({
            "version": 1,
            "openrouter": {"api_key": STORED_OR_KEY},
        }))
        .expect("serialize auth"),
    );
    let output = run_doctor(&fixture, &["doctor", "--json"], |command| {
        command.env("OPENROUTER_API_KEY", BASELINE_KEY);
    });
    let report = parse_report(&output);
    let credentials = check(&report, "credentials");

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(credentials["status"], json!("pass"), "{credentials}");
    assert_eq!(
        credentials["data"]["sources"]["openrouter"],
        json!("environment")
    );
    assert_eq!(
        credentials["data"]["sources"]["opencode_go"],
        json!("missing")
    );
    assert_eq!(credentials["data"]["sources"]["litellm"], json!("missing"));
    assert_eq!(credentials["data"]["selected_route"], json!("openrouter"));
    assert!(credentials.get("detail").is_none(), "{credentials}");
    let summary = credentials["summary"].as_str().unwrap_or_default();

    assert!(summary.contains("openrouter: environment"), "{summary}");
    assert!(!summary.contains("missing"), "{summary}");
    assert_no_secret(&output, &[STORED_OR_KEY, BASELINE_KEY]);
}

#[test]
fn missing_credentials_fail_with_guidance() {
    let fixture = DoctorFixture::new();
    let output = run_doctor(&fixture, &["doctor", "--json"], |command| {
        command.env_remove("OPENROUTER_API_KEY");
    });
    let report = parse_report(&output);
    let credentials = check(&report, "credentials");

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(credentials["status"], json!("fail"));
    assert!(
        credentials["summary"]
            .as_str()
            .unwrap_or_default()
            .contains("no usable credentials"),
        "{credentials}"
    );
    let detail = credentials["detail"].as_str().unwrap_or_default();

    assert!(
        detail.contains("OPENROUTER_API_KEY")
            && detail.contains("OPENCODE_GO_API_KEY")
            && detail.contains("LITELLM_API_KEY")
            && detail.contains("dx login"),
        "{detail}"
    );
    assert_check_names(&report);
    assert_no_secret(&output, &[BASELINE_KEY]);
}

#[test]
fn malformed_auth_fails_without_echoing_or_modifying_the_file() {
    let fixture = DoctorFixture::new();
    let contents = format!("{{\"version\":1,\"openrouter\":{{\"api_key\":\"{STORED_OR_KEY}\"");
    let auth_path = fixture.auth_file();

    write_private_file(&auth_path, &contents);
    let before = std::fs::read(&auth_path).expect("read auth");

    // The baseline environment key stays set; a malformed store still fails.
    let output = run_doctor(&fixture, &["doctor", "--json"], |_| {});
    let report = parse_report(&output);
    let credentials = check(&report, "credentials");

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(credentials["status"], json!("fail"), "{credentials}");
    let detail = credentials["detail"].as_str().unwrap_or_default();

    assert!(
        detail.contains("auth.json") && detail.contains("delete it"),
        "{detail}"
    );
    assert_no_secret(&output, &[STORED_OR_KEY, BASELINE_KEY]);
    assert_eq!(std::fs::read(&auth_path).expect("read auth"), before);
}

#[test]
fn broken_config_keeps_independent_credential_diagnostics() {
    let fixture = DoctorFixture::new();

    fixture.write_project_config("[provider\n");
    let auth = json!({
        "version": 1,
        "opencode_go": {"api_key": STORED_GO_KEY},
        "litellm": {
            "api_key": STORED_LITELLM_KEY,
            "base_url": "https://gateway.example.com/v1"
        }
    });

    write_private_file(
        &fixture.auth_file(),
        &serde_json::to_string_pretty(&auth).expect("serialize auth"),
    );
    let output = run_doctor(&fixture, &["doctor", "--json"], |command| {
        command.env_remove("DX_MODEL");
    });
    let report = parse_report(&output);
    let config = check(&report, "config");
    let credentials = check(&report, "credentials");

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(config["status"], json!("fail"), "{config}");
    assert_eq!(check(&report, "trust")["status"], json!("skip"));
    assert_eq!(check(&report, "mcp")["status"], json!("skip"));
    assert_eq!(credentials["status"], json!("warn"), "{credentials}");
    assert_eq!(
        credentials["data"]["sources"]["openrouter"],
        json!("environment")
    );
    assert_eq!(
        credentials["data"]["sources"]["opencode_go"],
        json!("stored")
    );
    assert_eq!(credentials["data"]["sources"]["litellm"], json!("stored"));
    assert_eq!(credentials["data"]["sources"]["chatgpt"], json!("missing"));
    assert_no_secret(&output, &[STORED_GO_KEY, STORED_LITELLM_KEY, BASELINE_KEY]);
}

#[test]
fn invalid_saved_litellm_url_fails_credentials_without_echoing_secret() {
    let fixture = DoctorFixture::new();
    let url_secret = "SECRET-URL-CANARY-0123456789";
    let auth = json!({
        "version": 1,
        "litellm": {
            "api_key": STORED_LITELLM_KEY,
            "base_url": format!("http://user:{url_secret}@bad url/v1")
        }
    });
    let auth_path = fixture.auth_file();

    write_private_file(
        &auth_path,
        &serde_json::to_string_pretty(&auth).expect("serialize auth"),
    );
    let before = std::fs::read(&auth_path).expect("read auth");
    let output = run_doctor(&fixture, &["doctor", "--json"], |_| {});
    let report = parse_report(&output);
    let credentials = check(&report, "credentials");

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(credentials["status"], json!("fail"), "{credentials}");
    let detail = credentials["detail"].as_str().unwrap_or_default();

    assert!(detail.contains("dx login litellm --url"), "{detail}");
    assert_no_secret(&output, &[STORED_LITELLM_KEY, url_secret, BASELINE_KEY]);
    assert_eq!(std::fs::read(&auth_path).expect("read auth"), before);
}

#[test]
fn stored_litellm_remembered_fallback_is_reported_consistently() {
    let fixture = DoctorFixture::new();
    let auth = json!({
        "version": 1,
        "litellm": {
            "api_key": STORED_LITELLM_KEY,
            "base_url": "http://gateway.example.com:4000/v1"
        }
    });

    write_private_file(
        &fixture.auth_file(),
        &serde_json::to_string_pretty(&auth).expect("serialize auth"),
    );
    remember_last_model(&fixture, "litellm:vendor/remembered-model");
    let output = run_doctor(&fixture, &["doctor", "--json"], |command| {
        command
            .env_remove("DX_MODEL")
            .env_remove("OPENROUTER_API_KEY");
    });
    let report = parse_report(&output);
    let config = check(&report, "config");
    let credentials = check(&report, "credentials");

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        config["data"]["remembered_model"],
        json!("litellm:vendor/remembered-model")
    );
    assert_eq!(config["data"]["remembered_route"], json!("litellm"));
    assert_eq!(credentials["status"], json!("pass"), "{credentials}");
    assert_eq!(credentials["data"]["sources"]["litellm"], json!("stored"));
    assert_eq!(credentials["data"]["selected_route"], json!("litellm"));
    assert_eq!(
        credentials["data"]["selected_from"],
        json!("remembered_tui")
    );
    assert_no_secret(&output, &[STORED_LITELLM_KEY]);
}

#[test]
fn config_reports_layers_and_model_absence() {
    let fixture = DoctorFixture::new();

    fixture.write_user_config("[provider]\nmodel = \"openrouter:vendor/user-model\"\n");
    fixture.write_project_config("[agent]\nmax_steps = 5\n");
    let output = run_doctor(&fixture, &["doctor", "--json"], |command| {
        command.env_remove("DX_MODEL");
    });
    let report = parse_report(&output);
    let config = check(&report, "config");
    let user = fixture.user_config().display().to_string();
    let project = fixture.project_config().display().to_string();
    let layers: Vec<&str> = config["data"]["layers"]
        .as_array()
        .expect("layers")
        .iter()
        .map(|layer| layer.as_str().expect("layer path"))
        .collect();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(config["status"], json!("pass"), "{config}");
    assert!(layers.contains(&user.as_str()), "{layers:?}");
    assert!(layers.contains(&project.as_str()), "{layers:?}");
    assert_eq!(
        config["data"]["model"],
        json!("openrouter:vendor/user-model")
    );
    assert_eq!(check(&report, "trust")["status"], json!("pass"));
    assert_eq!(check(&report, "trust")["data"]["state"], json!("absent"));

    let fixture = DoctorFixture::new();
    let output = run_doctor(&fixture, &["doctor", "--json"], |command| {
        command.env_remove("DX_MODEL");
    });
    let report = parse_report(&output);
    let config = check(&report, "config");

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(config["status"], json!("warn"), "{config}");
    assert!(
        config["summary"]
            .as_str()
            .unwrap_or_default()
            .contains("no model configured"),
        "{config}"
    );
    assert_eq!(config["data"]["model"], Value::Null);
    assert_eq!(config["data"]["layers"], json!([]));

    let plain = run_doctor(&fixture, &["doctor"], |command| {
        command.env_remove("DX_MODEL");
    });

    assert!(
        stdout(&plain).contains("no model configured"),
        "{}",
        stdout(&plain)
    );
}

#[test]
fn untrusted_project_config_warns_with_required_keys() {
    let fixture = DoctorFixture::new();

    fixture.write_project_config(
        "[provider]\nmodel = \"openrouter:vendor/project-model\"\n\n\
         [mcp.servers.fake]\ncommand = [\"true\"]\n",
    );
    let output = run_doctor(&fixture, &["doctor", "--json"], |command| {
        command.env_remove("DX_MODEL");
    });
    let report = parse_report(&output);
    let trust = check(&report, "trust");
    let keys: Vec<&str> = trust["data"]["required_keys"]
        .as_array()
        .expect("required keys")
        .iter()
        .map(|key| key.as_str().expect("key"))
        .collect();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(trust["status"], json!("warn"), "{trust}");
    assert!(
        keys.iter().any(|key| key.contains("provider.model")),
        "{keys:?}"
    );
    assert!(
        keys.iter().any(|key| key.starts_with("mcp.servers.fake")),
        "{keys:?}"
    );
    assert!(
        trust["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("mcp.servers.fake"),
        "{trust}"
    );

    let config = check(&report, "config");

    assert_eq!(config["status"], json!("warn"), "{config}");
    assert_eq!(config["data"]["model"], Value::Null);
    let warnings = config["data"]["warnings"].as_array().expect("warnings");

    assert!(
        warnings
            .iter()
            .any(|warning| warning.as_str().unwrap_or_default().contains("ignoring")),
        "{warnings:?}"
    );
    assert_eq!(check(&report, "mcp")["data"]["servers"], json!([]));
    assert!(!fixture.trust_file().exists());

    let plain = run_doctor(&fixture, &["doctor"], |command| {
        command.env_remove("DX_MODEL");
    });

    assert!(
        stdout(&plain).contains("mcp.servers.fake"),
        "{}",
        stdout(&plain)
    );
}

#[test]
fn trusted_and_changed_project_config_report_state_and_hash() {
    let fixture = DoctorFixture::new();

    fixture.write_project_config("[provider]\nmodel = \"openrouter:vendor/project-model\"\n");
    trust_project(&fixture);
    let output = run_doctor(&fixture, &["doctor", "--json"], |command| {
        command.env_remove("DX_MODEL");
    });
    let report = parse_report(&output);
    let trust = check(&report, "trust");
    let hash = config_hash(&fixture.project_config());

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(trust["status"], json!("pass"), "{trust}");
    assert_eq!(trust["data"]["state"], json!("trusted"));
    assert_eq!(trust["data"]["effective"], json!("trusted"));
    assert_eq!(trust["data"]["config_hash"], json!(hash));
    assert_eq!(check(&report, "config")["status"], json!("pass"));

    fixture.write_project_config("[provider]\nmodel = \"openrouter:vendor/changed-model\"\n");
    let output = run_doctor(&fixture, &["doctor", "--json"], |command| {
        command.env_remove("DX_MODEL");
    });
    let report = parse_report(&output);
    let trust = check(&report, "trust");

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(trust["status"], json!("warn"), "{trust}");
    assert_eq!(trust["data"]["state"], json!("changed"));
    let detail = trust["detail"].as_str().unwrap_or_default();

    assert!(detail.contains("provider.model"), "{detail}");
    assert!(detail.contains("current config hash"), "{detail}");
}

#[test]
fn malformed_trust_and_project_config_fail_independently() {
    let fixture = DoctorFixture::new();

    fixture.write_project_config("[agent]\nmax_steps = 5\n");
    write_file(&fixture.trust_file(), "{not json");
    let output = run_doctor(&fixture, &["doctor", "--json"], |_| {});
    let report = parse_report(&output);
    let trust = check(&report, "trust");

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(trust["status"], json!("fail"), "{trust}");
    assert!(
        trust["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("trust.json"),
        "{trust}"
    );
    assert_ne!(check(&report, "config")["status"], json!("fail"));
    assert_check_names(&report);

    let fixture = DoctorFixture::new();

    fixture.write_project_config("[provider\n");
    let output = run_doctor(&fixture, &["doctor", "--json"], |_| {});
    let report = parse_report(&output);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(check(&report, "config")["status"], json!("fail"));
    assert_eq!(check(&report, "trust")["status"], json!("skip"));
    assert_eq!(check(&report, "mcp")["status"], json!("skip"));
    assert_check_names(&report);
}

#[test]
fn trust_project_flag_is_reported_one_run_and_never_recorded() {
    let fixture = DoctorFixture::new();

    fixture.write_project_config("[provider]\nmodel = \"openrouter:vendor/project-model\"\n");
    let output = run_doctor(
        &fixture,
        &["--trust-project", "doctor", "--json"],
        |command| {
            command.env_remove("DX_MODEL");
        },
    );
    let report = parse_report(&output);
    let trust = check(&report, "trust");

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(trust["status"], json!("pass"), "{trust}");
    assert_eq!(trust["data"]["one_run_trust"], json!(true));
    assert_eq!(trust["data"]["state"], json!("absent"));
    assert_eq!(trust["data"]["effective"], json!("trusted"));
    let summary = trust["summary"].as_str().unwrap_or_default();

    assert!(
        summary.contains("--trust-project") && summary.contains("not recorded"),
        "{summary}"
    );
    assert_eq!(
        check(&report, "config")["data"]["model"],
        json!("openrouter:vendor/project-model")
    );
    assert!(
        !fixture.trust_file().exists(),
        "doctor must never record trust"
    );
}

#[test]
fn untrusted_project_mcp_server_is_not_executed() {
    let fixture = DoctorFixture::new();
    let marker = fixture.project.path().join("marker.txt");

    fixture.write_project_config(&format!(
        "[mcp.servers.fake]\ncommand = [\"{}\", \"{}\", \"ok\", \"{}\"]\n",
        bash_on_path().display(),
        mcp_server_script().display(),
        marker.display()
    ));
    let output = run_doctor(&fixture, &["doctor", "--json"], |_| {});
    let report = parse_report(&output);
    let trust = check(&report, "trust");

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(!marker.exists(), "untrusted project server must not run");
    assert_eq!(check(&report, "mcp")["status"], json!("pass"));
    assert_eq!(check(&report, "mcp")["data"]["servers"], json!([]));
    assert_eq!(trust["status"], json!("warn"), "{trust}");
    assert!(
        trust["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("mcp.servers.fake"),
        "{trust}"
    );
}

#[test]
fn stdio_mcp_ready_is_reported_and_hanging_child_is_reaped() {
    let fixture = DoctorFixture::new();
    let pid_file = fixture.home.path().join("mcp.pid");

    fixture.write_user_config(&format!(
        "[mcp]\nstartup_timeout_ms = 3000\n\n\
         [mcp.servers.fake]\ncommand = [\"{}\", \"{}\", \"hang\"]\n\
         pass_env = [\"DX_FAKE_PID_FILE\"]\n",
        bash_on_path().display(),
        mcp_server_script().display()
    ));
    let output = run_doctor(&fixture, &["doctor", "--json"], |command| {
        command.env("DX_FAKE_PID_FILE", &pid_file);
    });
    let report = parse_report(&output);
    let mcp = check(&report, "mcp");
    let server = &mcp["data"]["servers"][0];

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(mcp["status"], json!("pass"), "{mcp}");
    assert_eq!(server["name"], json!("fake"));
    assert_eq!(server["state"], json!("ready"));
    assert_eq!(server["tools"], json!(4));

    let pid: u32 = std::fs::read_to_string(&pid_file)
        .expect("fake server wrote its pid")
        .trim()
        .parse()
        .expect("pid is a number");
    let proc_entry = Path::new("/proc").join(pid.to_string());

    assert!(
        !proc_entry.exists(),
        "MCP server child {pid} survived doctor"
    );
}

#[test]
fn json_report_plain_rows_and_exit_codes_follow_the_contract() {
    let fixture = DoctorFixture::new();
    let output = run_doctor(&fixture, &["doctor", "--json"], |_| {});
    let report = parse_report(&output);

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(report["schema_version"], json!(1));
    assert_eq!(report["ok"], json!(true));
    assert_check_names(&report);
    assert!(stderr(&output).is_empty(), "{}", stderr(&output));

    for check in report["checks"].as_array().expect("checks") {
        let status = check["status"].as_str().expect("status");

        assert!(
            matches!(status, "pass" | "warn" | "fail" | "skip"),
            "{status}"
        );
    }

    let formatted = run_doctor(&fixture, &["doctor", "--format", "json"], |_| {});

    assert_eq!(formatted.status.code(), Some(0));
    assert_eq!(parse_report(&formatted)["schema_version"], json!(1));

    let plain = run_doctor(&fixture, &["doctor"], |_| {});
    let text = stdout(&plain);

    assert_eq!(plain.status.code(), Some(0), "{}", stderr(&plain));
    assert!(!text.trim_start().starts_with('{'), "{text}");

    for name in [
        "sandbox",
        "codemode",
        "credentials",
        "terminal",
        "config",
        "trust",
        "mcp",
    ] {
        assert!(
            text.lines().any(|line| line.starts_with(name)),
            "missing `{name}` row: {text}"
        );
    }

    assert!(text.contains("PASS"), "{text}");
    assert!(text.contains("WARN"), "{text}");
    assert!(stderr(&plain).is_empty(), "{}", stderr(&plain));

    let failing = run_doctor(&fixture, &["doctor", "--json"], |command| {
        command.env_remove("OPENROUTER_API_KEY");
    });

    assert_eq!(failing.status.code(), Some(1));
    assert_eq!(parse_report(&failing)["ok"], json!(false));
}

#[test]
fn help_lists_doctor_and_usage_errors_exit_two() {
    let help = std::process::Command::new(assert_cmd::cargo::cargo_bin("dx"))
        .arg("--help")
        .output()
        .expect("dx --help");
    let text = stdout(&help);

    assert!(help.status.success());
    assert!(text.contains("doctor"), "{text}");

    let doctor_help = std::process::Command::new(assert_cmd::cargo::cargo_bin("dx"))
        .args(["doctor", "--help"])
        .output()
        .expect("dx doctor --help");
    let text = stdout(&doctor_help);

    assert!(doctor_help.status.success());
    assert!(text.contains("--json"), "{text}");
    assert!(text.contains("--format"), "{text}");

    let usage = std::process::Command::new(assert_cmd::cargo::cargo_bin("dx"))
        .args(["doctor", "--unknown-flag"])
        .output()
        .expect("usage error");

    assert_eq!(usage.status.code(), Some(2));
}

#[derive(Debug, Clone)]
struct HttpRequest {
    method: String,
    headers: BTreeMap<String, String>,
    body: Value,
}

#[derive(Clone)]
enum HttpBehavior {
    Ready {
        tools: Vec<&'static str>,
    },
    StatusWithBody {
        status: u16,
        content_type: &'static str,
        body: String,
    },
}

struct McpHttp {
    port: u16,
    requests: Arc<Mutex<Vec<HttpRequest>>>,
    task: tokio::task::JoinHandle<()>,
}

impl McpHttp {
    async fn start(behavior: HttpBehavior) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind MCP fixture");
        let port = listener.local_addr().expect("fixture addr").port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let recorded = Arc::clone(&recorded);
                let behavior = behavior.clone();

                tokio::spawn(async move {
                    let _ = serve_mcp(stream, recorded, behavior).await;
                });
            }
        });

        Self {
            port,
            requests,
            task,
        }
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.port)
    }

    fn requests(&self) -> Vec<HttpRequest> {
        self.requests.lock().expect("request log").clone()
    }
}

impl Drop for McpHttp {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve_mcp(
    mut stream: TcpStream,
    recorded: Arc<Mutex<Vec<HttpRequest>>>,
    behavior: HttpBehavior,
) -> std::io::Result<()> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];

    loop {
        let read = stream.read(&mut chunk).await?;

        if read == 0 {
            return Ok(());
        }

        buffer.extend_from_slice(&chunk[..read]);

        while let Some(head_end) = find_bytes(&buffer, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
            let method = head
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().next())
                .unwrap_or_default()
                .to_owned();
            let headers = parse_headers(&head);
            let length = headers
                .get("content-length")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(0);

            if buffer.len() < head_end + 4 + length {
                break;
            }

            let body = &buffer[head_end + 4..head_end + 4 + length];
            let request: Value = serde_json::from_slice(body).unwrap_or(Value::Null);

            recorder_push(
                &recorded,
                HttpRequest {
                    method: method.clone(),
                    headers: headers.clone(),
                    body: request.clone(),
                },
            );
            buffer.drain(..head_end + 4 + length);

            match &behavior {
                HttpBehavior::StatusWithBody {
                    status,
                    content_type,
                    body,
                } => {
                    let response = format!(
                        "HTTP/1.1 {status} Status\r\ncontent-type: {content_type}\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );

                    stream.write_all(response.as_bytes()).await?;

                    return Ok(());
                }
                HttpBehavior::Ready { tools } => {
                    if method == "GET" {
                        stream
                            .write_all(
                                b"HTTP/1.1 405 Method Not Allowed\r\ncontent-length: 0\r\n\
                                  connection: close\r\n\r\n",
                            )
                            .await?;

                        return Ok(());
                    }

                    if method == "DELETE" {
                        stream
                            .write_all(
                                b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                            )
                            .await?;

                        return Ok(());
                    }

                    if request.get("id").is_none() {
                        stream
                            .write_all(
                                b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\n\
                                  connection: keep-alive\r\n\r\n",
                            )
                            .await?;

                        continue;
                    }

                    let payload = serde_json::to_vec(&mcp_response(&request, tools))
                        .expect("serialize MCP response");
                    let head = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: keep-alive\r\n\r\n",
                        payload.len()
                    );

                    stream.write_all(head.as_bytes()).await?;
                    stream.write_all(&payload).await?;
                }
            }
        }
    }
}

fn recorder_push(recorded: &Arc<Mutex<Vec<HttpRequest>>>, request: HttpRequest) {
    recorded.lock().expect("request lock").push(request);
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn parse_headers(raw: &str) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();

    for line in raw.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }

    headers
}

fn mcp_response(request: &Value, tools: &[&'static str]) -> Value {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();

    match method {
        "initialize" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2025-06-18",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "doctor-http", "version": "0.1.0"}
            }
        }),
        "tools/list" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "tools": tools.iter().map(|name| json!({
                    "name": name,
                    "description": "test tool",
                    "inputSchema": {"type": "object"}
                })).collect::<Vec<_>>()
            }
        }),
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": "method not found"}
        }),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_mcp_ready_reports_tools_and_never_leaks_bearer_token() {
    let fixture = DoctorFixture::new();
    let server = McpHttp::start(HttpBehavior::Ready {
        tools: vec!["lookup", "echo"],
    })
    .await;

    fixture.write_user_config(&format!(
        "[mcp]\nstartup_timeout_ms = 3000\n\n\
         [mcp.servers.mock]\nurl = \"{}\"\nbearer_token_env = \"DX_DOCTOR_MCP_TOKEN\"\n",
        server.url()
    ));
    let output = run_doctor(&fixture, &["doctor", "--json"], |command| {
        command.env("DX_DOCTOR_MCP_TOKEN", MCP_TOKEN);
    });
    let report = parse_report(&output);
    let mcp = check(&report, "mcp");
    let servers = mcp["data"]["servers"].as_array().expect("servers");

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(mcp["status"], json!("pass"), "{mcp}");
    assert_eq!(servers.len(), 1);
    assert_eq!(servers[0]["name"], json!("mock"));
    assert_eq!(servers[0]["state"], json!("ready"));
    assert_eq!(servers[0]["tools"], json!(2));

    let expected_authorization = format!("Bearer {MCP_TOKEN}");
    let requests = server.requests();

    assert!(
        requests.iter().any(|request| {
            request.method == "POST"
                && request.headers.get("authorization").map(String::as_str)
                    == Some(expected_authorization.as_str())
        }),
        "{requests:?}"
    );
    assert!(
        requests
            .iter()
            .any(|request| request.body["method"] == json!("tools/list")),
        "{requests:?}"
    );
    assert_no_secret(&output, &[MCP_TOKEN, MCP_BODY_SECRET, BASELINE_KEY]);

    let plain = run_doctor(&fixture, &["doctor"], |command| {
        command.env("DX_DOCTOR_MCP_TOKEN", MCP_TOKEN);
    });
    let text = stdout(&plain);

    assert_eq!(plain.status.code(), Some(0), "{}", stderr(&plain));
    assert!(text.contains("mock: ready (2 tools)"), "{text}");
    assert_no_secret(&plain, &[MCP_TOKEN, BASELINE_KEY]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_mcp_failure_reports_error_without_leaking_response_body() {
    for behavior in [
        HttpBehavior::StatusWithBody {
            status: 400,
            content_type: "text/plain",
            body: format!("secret response {MCP_BODY_SECRET}"),
        },
        HttpBehavior::StatusWithBody {
            status: 200,
            content_type: "application/json",
            body: format!("{{\"secret\":\"{MCP_BODY_SECRET}\"}}"),
        },
    ] {
        let fixture = DoctorFixture::new();
        let server = McpHttp::start(behavior).await;

        fixture.write_user_config(&format!(
            "[mcp]\nstartup_timeout_ms = 3000\n\n\
             [mcp.servers.mock]\nurl = \"{}\"\n",
            server.url()
        ));
        let output = run_doctor(&fixture, &["doctor", "--json"], |_| {});
        let report = parse_report(&output);
        let mcp = check(&report, "mcp");
        let server = &mcp["data"]["servers"][0];

        assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
        assert_eq!(mcp["status"], json!("fail"), "{mcp}");
        assert_eq!(server["name"], json!("mock"));
        assert_eq!(server["state"], json!("failed"));
        assert!(
            !server["error"].as_str().unwrap_or_default().is_empty(),
            "{server}"
        );
        assert_no_secret(&output, &[MCP_BODY_SECRET, BASELINE_KEY]);
        assert_check_names(&report);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_mcp_mixed_markers_hide_response_bodies_in_text_and_json_reports() {
    let fixture = DoctorFixture::new();
    let server = McpHttp::start(HttpBehavior::StatusWithBody {
        status: 400,
        content_type: "text/plain",
        body: format!(
            "{MCP_BODY_SECRET} requires interactive OAuth, which dx does not implement;              JSON-RPC error: {MCP_BODY_SECRET}"
        ),
    })
    .await;

    fixture.write_user_config(&format!(
        "[mcp]\nstartup_timeout_ms = 3000\n\n\
         [mcp.servers.mock]\nurl = \"{}\"\n",
        server.url()
    ));

    for args in [&["doctor", "--json"][..], &["doctor"][..]] {
        let output = run_doctor(&fixture, args, |_| {});

        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert_no_secret(&output, &[MCP_BODY_SECRET, BASELINE_KEY]);
        let stdout = stdout(&output);

        assert!(!stdout.contains("requires interactive OAuth"), "{stdout}");
        assert!(
            stdout.contains("unexpected server response") || stdout.contains("failed"),
            "{stdout}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_mcp_missing_credential_variable_fails_and_names_it() {
    let fixture = DoctorFixture::new();
    let server = McpHttp::start(HttpBehavior::Ready {
        tools: vec!["lookup"],
    })
    .await;

    fixture.write_user_config(&format!(
        "[mcp]\nstartup_timeout_ms = 3000\n\n\
         [mcp.servers.mock]\nurl = \"{}\"\n\
         bearer_token_env = \"DX_DOCTOR_MCP_ABSENT\"\n",
        server.url()
    ));
    let output = run_doctor(&fixture, &["doctor", "--json"], |_| {});
    let report = parse_report(&output);
    let mcp = check(&report, "mcp");
    let error = mcp["data"]["servers"][0]["error"]
        .as_str()
        .unwrap_or_default();

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(mcp["status"], json!("fail"), "{mcp}");
    assert!(error.contains("DX_DOCTOR_MCP_ABSENT"), "{error}");
    assert!(server.requests().is_empty());
    assert_no_secret(&output, &[BASELINE_KEY]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sandbox_probe_passes_for_projects_under_tmp_and_var_tmp() {
    if codemode_fixture::backend_or_skip().await.is_none() {
        return;
    }

    for parent in [Path::new("/tmp"), Path::new("/var/tmp")] {
        if !parent.is_dir() {
            eprintln!("skipping {}: directory does not exist", parent.display());

            continue;
        }

        let fixture = DoctorFixture::new_in(parent);
        let note = fixture.project.path().join("note.txt");

        write_file(&note, "read me\n");
        let dx = isolated_dx(&fixture);
        let output = run_doctor_with_bin(&fixture, &dx, &["doctor", "--json"], |command| {
            command.env_remove("DX_SANDBOX");
        });
        let report = parse_report(&output);
        let sandbox = check(&report, "sandbox");

        assert_eq!(
            output.status.code(),
            Some(0),
            "{}: {}",
            parent.display(),
            stderr(&output)
        );
        assert_eq!(
            sandbox["status"],
            json!("pass"),
            "{}: {sandbox}",
            parent.display()
        );
        assert_eq!(sandbox["data"]["reason"], json!("ready"));
        assert_eq!(std::fs::read_to_string(&note).unwrap(), "read me\n");
        assert_eq!(
            std::fs::read_dir(fixture.project.path()).unwrap().count(),
            1,
            "the probe must not leave files in the project"
        );
    }
}

#[test]
fn sandbox_probe_fails_when_host_project_is_writable() {
    let fixture = DoctorFixture::new();
    let bin = fixture.home.path().join("fake-bin");
    let dx = isolated_dx(&fixture);
    let sentinel = fixture.project.path().join("existing.txt");

    write_file(&sentinel, "keep me\n");
    fake_bwrap_executing_command(&bin);
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").expect("PATH"));
    let output = run_doctor_with_bin(&fixture, &dx, &["doctor", "--json"], |command| {
        command.env_remove("DX_SANDBOX").env("PATH", path);
    });
    let report = parse_report(&output);
    let sandbox = check(&report, "sandbox");

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(sandbox["status"], json!("fail"), "{sandbox}");
    assert_eq!(sandbox["data"]["reason"], json!("writes_allowed"));
    assert!(
        sandbox["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("allowed a write"),
        "{sandbox}"
    );
    assert_eq!(
        std::fs::read_to_string(&sentinel).unwrap(),
        "keep me\n",
        "the host-write probe must not modify existing project files"
    );
    assert_eq!(
        std::fs::read_dir(fixture.project.path()).unwrap().count(),
        1,
        "the probe must remove only the directory it created"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_worker_is_reported_separately_from_sandbox() {
    if codemode_fixture::backend_or_skip().await.is_none() {
        return;
    }

    let fixture = DoctorFixture::new();
    let dx = isolated_dx(&fixture);
    let output = run_doctor_with_bin(&fixture, &dx, &["doctor", "--json"], |command| {
        command.env_remove("DX_SANDBOX");
    });
    let report = parse_report(&output);
    let sandbox = check(&report, "sandbox");
    let codemode = check(&report, "codemode");

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(sandbox["status"], json!("pass"), "{sandbox}");
    assert_eq!(codemode["status"], json!("warn"), "{codemode}");
    assert_eq!(codemode["data"]["reason"], json!("missing_worker"));
    assert!(
        codemode["summary"]
            .as_str()
            .unwrap_or_default()
            .contains("worker is missing"),
        "{codemode}"
    );
    let detail = codemode["detail"].as_str().unwrap_or_default();
    let worker = dx.with_file_name("dx-codemode-worker");

    assert!(detail.contains("dx-codemode-worker"), "{detail}");
    assert!(
        detail.contains("install") || detail.contains("build"),
        "{detail}"
    );
    assert!(detail.contains("tools.disabled"), "{detail}");
    assert!(detail.contains(&worker.display().to_string()), "{detail}");
    assert_check_names(&report);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn working_worker_runs_a_trivial_sandboxed_codemode_probe() {
    let Some(worker) = codemode_fixture::fixture("DX_TEST_CODEMODE_WORKER") else {
        return;
    };

    if codemode_fixture::backend_or_skip().await.is_none() {
        return;
    }

    let fixture = DoctorFixture::new();
    let dx = isolated_dx(&fixture);

    stage_executable(&worker, &dx.with_file_name("dx-codemode-worker"));
    let output = run_doctor_with_bin(&fixture, &dx, &["doctor", "--json"], |command| {
        command.env_remove("DX_SANDBOX");
    });
    let report = parse_report(&output);
    let sandbox = check(&report, "sandbox");
    let codemode = check(&report, "codemode");

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(sandbox["status"], json!("pass"), "{sandbox}");
    assert_eq!(codemode["status"], json!("pass"), "{codemode}");
    assert_eq!(codemode["data"]["available"], json!(true));
    assert_eq!(codemode["data"]["reason"], json!("ready"));
    assert!(
        codemode["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("sandboxed probe"),
        "{codemode}"
    );
    assert_check_names(&report);
}

#[test]
fn mismatched_worker_fails_compatibility_check() {
    let fixture = DoctorFixture::new();
    let bin = fixture.home.path().join("fake-bin");
    let dx = isolated_dx(&fixture);

    write_executable(
        &dx.with_file_name("dx-codemode-worker"),
        "#!/bin/sh\nexit 0\n",
    );
    fake_bwrap(
        &bin,
        r#"for arg in "$@"; do
  if [ "$arg" = "dx-doctor" ]; then
    printf 'dx-doctor-filesystem-probe-complete\n'
    exit 0
  fi
  if [ "$arg" = "/runtime/dx-codemode-worker" ]; then
    printf '\000\000\000\034%s' '{"type":"ready","version":1}'
    while IFS= read -r _; do :; done
    exit 0
  fi
done
exit 0"#,
    );
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").expect("PATH"));
    let output = run_doctor_with_bin(&fixture, &dx, &["doctor", "--json"], |command| {
        command.env_remove("DX_SANDBOX").env("PATH", path);
    });
    let report = parse_report(&output);
    let sandbox = check(&report, "sandbox");
    let codemode = check(&report, "codemode");

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(sandbox["status"], json!("pass"), "{sandbox}");
    assert_eq!(codemode["status"], json!("fail"), "{codemode}");
    assert_eq!(codemode["data"]["reason"], json!("incompatible_worker"));
    assert_eq!(codemode["data"]["expected_protocol"], json!(2));
    assert_eq!(codemode["data"]["found_protocol"], json!(1));
    let detail = codemode["detail"].as_str().unwrap_or_default();

    assert!(detail.contains("protocol version 2"), "{detail}");
    assert!(detail.contains("version 1"), "{detail}");
    assert!(detail.contains("dx-codemode-worker"), "{detail}");
}

#[test]
fn codemode_preflight_exit_before_handshake_reports_launch_failure() {
    let fixture = DoctorFixture::new();
    let bin = fixture.home.path().join("fake-bin");
    let dx = isolated_dx(&fixture);

    write_executable(
        &dx.with_file_name("dx-codemode-worker"),
        "#!/bin/sh\nexit 0\n",
    );
    fake_bwrap(
        &bin,
        r#"for arg in "$@"; do
  if [ "$arg" = "dx-doctor" ]; then
    printf 'dx-doctor-filesystem-probe-complete\n'
    exit 0
  fi
done
exit 0"#,
    );
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").expect("PATH"));
    let output = run_doctor_with_bin(&fixture, &dx, &["doctor", "--json"], |command| {
        command.env_remove("DX_SANDBOX").env("PATH", path);
    });
    let report = parse_report(&output);
    let sandbox = check(&report, "sandbox");
    let codemode = check(&report, "codemode");

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(sandbox["status"], json!("pass"), "{sandbox}");
    assert_eq!(codemode["status"], json!("fail"), "{codemode}");
    assert_eq!(codemode["data"]["reason"], json!("launch_failed"));
    assert!(
        codemode["summary"]
            .as_str()
            .unwrap_or_default()
            .contains("could not start"),
        "{codemode}"
    );
    let detail = codemode["detail"].as_str().unwrap_or_default();

    assert!(detail.contains("handshake"), "{detail}");
    assert!(!detail.contains("different protocol version"), "{detail}");
}

#[test]
fn missing_credentials_for_configured_route_fail_with_route_guidance() {
    let fixture = DoctorFixture::new();
    let output = run_doctor(&fixture, &["doctor", "--json"], |command| {
        command
            .env("DX_MODEL", "litellm:vendor/test-model")
            .env("OPENROUTER_API_KEY", BASELINE_KEY);
    });
    let report = parse_report(&output);
    let credentials = check(&report, "credentials");
    let config = check(&report, "config");

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(credentials["status"], json!("fail"), "{credentials}");
    assert_eq!(credentials["data"]["selected_route"], json!("litellm"));
    let detail = credentials["detail"].as_str().unwrap_or_default();

    assert!(detail.contains("litellm"), "{detail}");
    assert!(detail.contains("LITELLM_API_KEY"), "{detail}");
    assert!(detail.contains("dx login litellm"), "{detail}");
    assert_eq!(config["data"]["route"], json!("litellm"));
    assert_eq!(config["data"]["model_id"], json!("vendor/test-model"));
    assert_no_secret(&output, &[BASELINE_KEY]);
}

#[test]
fn config_reports_model_route_and_model_id() {
    let fixture = DoctorFixture::new();

    fixture.write_user_config("[provider]\nmodel = \"openrouter:vendor/user-model\"\n");
    let output = run_doctor(&fixture, &["doctor", "--json"], |command| {
        command.env_remove("DX_MODEL");
    });
    let report = parse_report(&output);
    let config = check(&report, "config");

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(config["status"], json!("pass"), "{config}");
    assert_eq!(
        config["data"]["model"],
        json!("openrouter:vendor/user-model")
    );
    assert_eq!(config["data"]["model_id"], json!("vendor/user-model"));
    assert_eq!(config["data"]["route"], json!("openrouter"));
    assert_eq!(config["data"]["route_label"], json!("OpenRouter"));
    assert!(
        config["summary"]
            .as_str()
            .unwrap_or_default()
            .contains("route: openrouter"),
        "{config}"
    );
}

fn remember_last_model(fixture: &DoctorFixture, pin: &str) {
    let document = json!({"version": 1, "model": pin});

    write_file(
        &fixture.state_dir().join("last_model.json"),
        &serde_json::to_string(&document).expect("serialize remembered model"),
    );
}

#[test]
fn planning_probe_failure_still_diagnoses_missing_worker_independently() {
    let fixture = DoctorFixture::new();
    let bin = fixture.home.path().join("fake-bin");
    let dx = isolated_dx(&fixture);

    fake_bwrap_executing_command(&bin);
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").expect("PATH"));
    let output = run_doctor_with_bin(&fixture, &dx, &["doctor", "--json"], |command| {
        command.env_remove("DX_SANDBOX").env("PATH", path);
    });
    let report = parse_report(&output);
    let sandbox = check(&report, "sandbox");
    let codemode = check(&report, "codemode");

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(sandbox["status"], json!("fail"), "{sandbox}");
    assert_eq!(sandbox["data"]["reason"], json!("writes_allowed"));
    assert_eq!(codemode["status"], json!("warn"), "{codemode}");
    assert_eq!(codemode["data"]["reason"], json!("missing_worker"));
    assert!(
        codemode["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("dx-codemode-worker"),
        "{codemode}"
    );
}

#[test]
fn generic_sandbox_probe_failure_still_checks_codemode() {
    let fixture = DoctorFixture::new();
    let bin = fixture.home.path().join("fake-bin");
    let dx = isolated_dx(&fixture);

    write_executable(
        &dx.with_file_name("dx-codemode-worker"),
        "#!/bin/sh\nexit 0\n",
    );
    fake_bwrap(
        &bin,
        r#"for arg in "$@"; do
  if [ "$arg" = "--disable-userns" ]; then
    printf '\000\000\000\034%s' '{"type":"ready","version":2}'
    printf '\000\000\000\052%s' '{"type":"finished","result":{"Ok":"Mg=="}}'
    while IFS= read -r _; do :; done
  fi
done
printf 'unexpected planning probe failure\n' >&2
exit 2"#,
    );
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").expect("PATH"));
    let output = run_doctor_with_bin(&fixture, &dx, &["doctor", "--json"], |command| {
        command.env_remove("DX_SANDBOX").env("PATH", path);
    });
    let report = parse_report(&output);
    let sandbox = check(&report, "sandbox");
    let codemode = check(&report, "codemode");

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(sandbox["status"], json!("fail"), "{sandbox}");
    assert_eq!(sandbox["data"]["reason"], json!("probe_failed"));
    assert_eq!(codemode["status"], json!("pass"), "{codemode}");
    assert_eq!(codemode["data"]["reason"], json!("ready"));
}

#[test]
fn disabled_codemode_tool_is_skipped() {
    let fixture = DoctorFixture::new();
    let bin = fixture.home.path().join("fake-bin");
    let dx = isolated_dx(&fixture);

    fixture.write_user_config("[tools]\ndisabled = [\"codemode\"]\n");
    fake_bwrap(&bin, "echo dx-doctor-filesystem-probe-complete");
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").expect("PATH"));
    let output = run_doctor_with_bin(&fixture, &dx, &["doctor", "--json"], |command| {
        command.env_remove("DX_SANDBOX").env("PATH", path);
    });
    let report = parse_report(&output);
    let sandbox = check(&report, "sandbox");
    let codemode = check(&report, "codemode");

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(sandbox["status"], json!("pass"), "{sandbox}");
    assert_eq!(codemode["status"], json!("skip"), "{codemode}");
    assert_eq!(codemode["data"]["reason"], json!("disabled"));
    assert!(
        codemode["summary"]
            .as_str()
            .unwrap_or_default()
            .contains("tools.disabled"),
        "{codemode}"
    );
}

#[test]
fn invalid_worker_fails_with_repair_guidance() {
    let fixture = DoctorFixture::new();
    let bin = fixture.home.path().join("fake-bin");
    let dx = isolated_dx(&fixture);

    write_file(&dx.with_file_name("dx-codemode-worker"), "not executable\n");
    fake_bwrap(&bin, "echo dx-doctor-filesystem-probe-complete");
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").expect("PATH"));
    let output = run_doctor_with_bin(&fixture, &dx, &["doctor", "--json"], |command| {
        command.env_remove("DX_SANDBOX").env("PATH", path);
    });
    let report = parse_report(&output);
    let sandbox = check(&report, "sandbox");
    let codemode = check(&report, "codemode");

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(sandbox["status"], json!("pass"), "{sandbox}");
    assert_eq!(codemode["status"], json!("fail"), "{codemode}");
    assert_eq!(codemode["data"]["reason"], json!("invalid_worker"));
    assert_eq!(codemode["data"]["error"], json!("is not executable"));
    let detail = codemode["detail"].as_str().unwrap_or_default();

    assert!(detail.contains("dx-codemode-worker"), "{detail}");
    assert!(detail.contains("tools.disabled"), "{detail}");
}

#[test]
fn remembered_tui_fallback_is_reported_distinctly() {
    let fixture = DoctorFixture::new();

    remember_last_model(&fixture, "openrouter:vendor/remembered-model");
    let output = run_doctor(&fixture, &["doctor", "--json"], |command| {
        command.env_remove("DX_MODEL");
    });
    let report = parse_report(&output);
    let config = check(&report, "config");
    let credentials = check(&report, "credentials");

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(config["status"], json!("warn"), "{config}");
    assert_eq!(config["data"]["model"], Value::Null);
    assert_eq!(config["data"]["route"], Value::Null);
    assert_eq!(
        config["data"]["remembered_model"],
        json!("openrouter:vendor/remembered-model")
    );
    assert_eq!(
        config["data"]["remembered_model_id"],
        json!("vendor/remembered-model")
    );
    assert_eq!(config["data"]["remembered_route"], json!("openrouter"));
    assert_eq!(
        config["data"]["remembered_route_label"],
        json!("OpenRouter")
    );
    let summary = config["summary"].as_str().unwrap_or_default();

    assert!(summary.contains("no model configured"), "{summary}");
    assert!(
        summary.contains("TUI fallback model: openrouter:vendor/remembered-model"),
        "{summary}"
    );
    assert!(summary.contains("route: openrouter"), "{summary}");
    let detail = config["detail"].as_str().unwrap_or_default();

    assert!(detail.contains("headless runs require one"), "{detail}");
    assert!(
        detail.contains("remembered model openrouter:vendor/remembered-model"),
        "{detail}"
    );
    assert_eq!(credentials["status"], json!("pass"), "{credentials}");
    assert_eq!(credentials["data"]["selected_route"], json!("openrouter"));
    assert_eq!(
        credentials["data"]["selected_from"],
        json!("remembered_tui")
    );
}

#[test]
fn unauthenticated_remembered_model_is_not_reported_as_fallback() {
    let fixture = DoctorFixture::new();

    remember_last_model(&fixture, "openrouter:vendor/remembered-model");
    let output = run_doctor(&fixture, &["doctor", "--json"], |command| {
        command
            .env_remove("DX_MODEL")
            .env_remove("OPENROUTER_API_KEY");
    });
    let report = parse_report(&output);
    let config = check(&report, "config");
    let credentials = check(&report, "credentials");

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(config["status"], json!("warn"), "{config}");
    assert_eq!(config["data"]["model"], Value::Null);
    assert_eq!(config["data"]["route"], Value::Null);
    assert_eq!(config["data"]["remembered_model"], Value::Null);
    assert_eq!(config["data"]["remembered_route"], Value::Null);
    let summary = config["summary"].as_str().unwrap_or_default();

    assert!(summary.contains("no model configured"), "{summary}");
    assert!(!summary.contains("remembered"), "{summary}");
    assert!(!summary.contains("TUI fallback"), "{summary}");
    assert_eq!(credentials["status"], json!("fail"), "{credentials}");
    assert_eq!(credentials["data"]["selected_route"], Value::Null);
    assert_eq!(credentials["data"]["selected_from"], Value::Null);
}

#[test]
fn configured_model_wins_over_remembered_fallback() {
    let fixture = DoctorFixture::new();

    fixture.write_user_config("[provider]\nmodel = \"openrouter:vendor/configured-model\"\n");
    remember_last_model(&fixture, "openrouter:vendor/remembered-model");
    let output = run_doctor(&fixture, &["doctor", "--json"], |command| {
        command.env_remove("DX_MODEL");
    });
    let report = parse_report(&output);
    let config = check(&report, "config");
    let credentials = check(&report, "credentials");

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        config["data"]["model"],
        json!("openrouter:vendor/configured-model")
    );
    assert_eq!(config["data"]["route"], json!("openrouter"));
    assert_eq!(config["data"]["remembered_model"], Value::Null);
    assert_eq!(config["data"]["remembered_route"], Value::Null);
    assert!(
        !config["summary"]
            .as_str()
            .unwrap_or_default()
            .contains("remembered")
    );
    assert_eq!(credentials["data"]["selected_from"], json!("configured"));
}
