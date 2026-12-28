//! Deterministic integration tests for `dx config`.

use std::path::{Path, PathBuf};

use tempfile::TempDir;

const PROJECT_MODEL: &str = "openrouter:project/model";
const USER_MODEL: &str = "openrouter:user/model";
const CLI_MODEL: &str = "openrouter:cli/model";

struct ConfigFixture {
    project: TempDir,
    home: TempDir,
}

impl ConfigFixture {
    fn new() -> Self {
        Self {
            project: TempDir::new().expect("project dir"),
            home: TempDir::new().expect("home dir"),
        }
    }

    fn user_config(&self) -> PathBuf {
        self.home.path().join("config/dx/config.toml")
    }

    fn system_config(&self) -> PathBuf {
        self.home.path().join("xdg/dx/config.toml")
    }

    fn project_config(&self) -> PathBuf {
        self.project.path().join(".dx/config.toml")
    }

    fn explicit_config(&self) -> PathBuf {
        self.home.path().join("explicit.toml")
    }

    fn write_file(&self, path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create config dir");
        }

        std::fs::write(path, contents).expect("write config");
    }

    fn command(&self) -> std::process::Command {
        let mut command = std::process::Command::new(assert_cmd::cargo::cargo_bin("dx"));

        command
            .current_dir(self.project.path())
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join("config"))
            .env("XDG_STATE_HOME", self.home.path().join("state"))
            .env("XDG_CACHE_HOME", self.home.path().join("cache"))
            .env("XDG_CONFIG_DIRS", self.home.path().join("xdg"))
            .env("DX_LOG", "off")
            .env_remove("DX_MODEL")
            .env_remove("DX_MODE")
            .env_remove("OPENROUTER_API_KEY")
            .env_remove("OPENCODE_GO_API_KEY")
            .env_remove("LITELLM_API_KEY")
            .env_remove("LITELLM_BASE_URL")
            .env_remove("VISUAL")
            .env_remove("EDITOR")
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

    fn run(&self, args: &[&str]) -> std::process::Output {
        self.command().args(args).output().expect("run dx config")
    }
}

fn stdout(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_success(output: &std::process::Output) {
    assert!(
        output.status.success(),
        "expected success, status {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        stdout(output),
        stderr(output)
    );
}

fn line<'a>(text: &'a str, prefix: &str) -> &'a str {
    text.lines()
        .find(|line| line.starts_with(prefix))
        .unwrap_or_else(|| panic!("missing line starting `{prefix}` in:\n{text}"))
}

#[cfg(feature = "telegram")]
#[test]
fn telegram_rejects_project_and_system_grants_and_requires_a_secret() {
    let f = ConfigFixture::new();
    let acl = "[telegram]\nallowed_user_ids = [7, 9]\n";
    f.write_file(&f.system_config(), acl);
    f.write_file(&f.project_config(), acl);
    let launch = |args: &[&str]| {
        f.command()
            .env_remove("DX_TELEGRAM_BOT_TOKEN")
            .args(args)
            .output()
            .unwrap()
    };
    let out = launch(&["telegram", "--trust-project"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("pass --allow-user"));
    for args in [
        vec!["telegram", "--allow-user", "123"],
        vec!["telegram", "--allow-user", "123", "--allow-user", "456"],
    ] {
        let out = launch(&args);
        assert!(String::from_utf8_lossy(&out.stderr).contains("DX_TELEGRAM_BOT_TOKEN"));
    }
    f.write_file(&f.user_config(), acl);
    let out = launch(&["telegram"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("DX_TELEGRAM_BOT_TOKEN"));
    f.write_file(&f.explicit_config(), "[telegram]\nallowed_user_ids=[]\n");
    let out = launch(&[
        "telegram",
        "--config",
        f.explicit_config().to_str().unwrap(),
    ]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("pass --allow-user"));
    let out = f
        .command()
        .args(["telegram"])
        .env("DX_TELEGRAM_BOT_TOKEN", "sensitive/token")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("sensitive"));
}

#[test]
fn config_show_reports_effective_sources_and_defaults() {
    let fixture = ConfigFixture::new();
    fixture.write_file(
        &fixture.system_config(),
        "[provider]\ncatalog_timeout_ms = 2222\n[ui]\nmouse = true\n",
    );
    fixture.write_file(
        &fixture.user_config(),
        "[ui]\nmouse = false\n[shell]\ndefault_timeout_ms = 5000\n",
    );
    fixture.write_file(
        &fixture.project_config(),
        "[shell]\ndefault_timeout_ms = 7000\n",
    );
    fixture.write_file(&fixture.explicit_config(), "[agent]\nmax_steps = 44\n");

    let output = fixture
        .command()
        .args([
            "config",
            "show",
            "--trust-project",
            "--config",
            fixture.explicit_config().to_str().expect("explicit path"),
            "--model",
            CLI_MODEL,
        ])
        .env("DX_MODE", "plan")
        .output()
        .expect("run dx config show");
    assert_success(&output);
    let text = stdout(&output);

    assert_eq!(
        line(&text, "provider.model = "),
        format!("provider.model = {CLI_MODEL}  [CLI]")
    );
    assert_eq!(
        line(&text, "agent.mode = "),
        "agent.mode = plan  [environment]"
    );
    assert_eq!(
        line(&text, "agent.max_steps = "),
        "agent.max_steps = 44  [explicit file]"
    );
    assert_eq!(
        line(&text, "shell.default_timeout_ms = "),
        "shell.default_timeout_ms = 7000  [trusted project]"
    );
    assert_eq!(line(&text, "ui.mouse = "), "ui.mouse = false  [user]");
    assert_eq!(
        line(&text, "provider.catalog_timeout_ms = "),
        "provider.catalog_timeout_ms = 2222  [system]"
    );
    assert_eq!(
        line(&text, "shell.notify_on_exit = "),
        "shell.notify_on_exit = true  [default]"
    );
}

#[test]
fn config_show_redacts_secrets_and_explains_why_settings_were_ignored() {
    let fixture = ConfigFixture::new();
    fixture.write_file(
        &fixture.user_config(),
        &format!("[provider]\nmodel = \"{USER_MODEL}\"\n"),
    );
    fixture.write_file(
        &fixture.project_config(),
        &format!(
            "[provider]\nmodel = \"{PROJECT_MODEL}\"\n[network]\nproxy = \"http://proxy.example:3128\"\n"
        ),
    );

    let env_secret = "sk-or-ENV-CANARY-0123456789";
    let go_secret = "oc_sk-ENV-CANARY-9876543210";
    let stored_secret = "sk-lit-STORED-CANARY-5555555555";
    fixture.write_file(
        &fixture.home.path().join("state/dx/auth.json"),
        &format!("{{\"version\":1,\"litellm\":{{\"api_key\":\"{stored_secret}\"}}}}"),
    );

    let output = fixture
        .command()
        .args(["config", "show"])
        .env("OPENROUTER_API_KEY", env_secret)
        .env("OPENCODE_GO_API_KEY", go_secret)
        .output()
        .expect("run dx config show");
    assert_success(&output);
    let text = stdout(&output);
    let both = format!("{text}{}", stderr(&output));

    assert_eq!(
        line(&text, "provider.model = "),
        format!("provider.model = {USER_MODEL}  [user]")
    );
    assert_eq!(
        line(&text, "network.proxy = "),
        "network.proxy = env  [default]"
    );
    assert!(
        text.contains("provider.model") && text.to_ascii_lowercase().contains("ignoring"),
        "ignored project settings must be explained:\n{text}"
    );
    assert!(
        text.contains("network.proxy") && text.to_ascii_lowercase().contains("ignoring"),
        "ignored proxy must be explained:\n{text}"
    );
    assert!(
        text.to_ascii_lowercase().contains("untrusted")
            || text.to_ascii_lowercase().contains("requires trust"),
        "trust decision must be explained:\n{text}"
    );
    assert!(
        text.contains("<redacted>"),
        "secrets must be redacted:\n{text}"
    );
    assert_eq!(
        line(&text, "credentials.openrouter = "),
        "credentials.openrouter = <redacted>  [environment]"
    );
    assert_eq!(
        line(&text, "credentials.opencode-go = "),
        "credentials.opencode-go = <redacted>  [environment]"
    );
    assert_eq!(
        line(&text, "credentials.litellm = "),
        "credentials.litellm = <redacted>  [stored]"
    );

    for secret in [env_secret, go_secret, stored_secret] {
        assert!(!both.contains(secret), "secret leaked: {secret}\n{both}");
    }

    let trusted = fixture
        .command()
        .args(["config", "show", "--trust-project"])
        .env("OPENROUTER_API_KEY", env_secret)
        .output()
        .expect("run trusted dx config show");
    assert_success(&trusted);
    let trusted_text = stdout(&trusted);
    assert_eq!(
        line(&trusted_text, "provider.model = "),
        format!("provider.model = {PROJECT_MODEL}  [trusted project]")
    );
    assert_eq!(
        line(&trusted_text, "network.proxy = "),
        "network.proxy = http://proxy.example:3128  [trusted project]"
    );
    assert!(!trusted_text.contains(env_secret), "{trusted_text}");
}

#[test]
fn config_path_prints_the_user_config_file() {
    let fixture = ConfigFixture::new();

    let output = fixture.run(&["config", "path"]);
    assert_success(&output);

    assert_eq!(
        stdout(&output).trim(),
        fixture.user_config().display().to_string()
    );
}

#[test]
fn config_init_creates_the_user_config_without_overwriting_it() {
    let fixture = ConfigFixture::new();

    let created = fixture.run(&["config", "init"]);
    assert_success(&created);
    assert!(
        fixture.user_config().exists(),
        "init must create the user config"
    );
    let original = std::fs::read_to_string(fixture.user_config()).expect("read config");
    assert!(
        original.contains("#"),
        "init template keeps guidance comments"
    );

    std::fs::write(fixture.user_config(), "# hand edited\n").expect("edit config");
    let second = fixture.run(&["config", "init"]);
    assert!(
        !second.status.success(),
        "init must not overwrite an existing file"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.user_config()).expect("read config"),
        "# hand edited\n"
    );
}

#[test]
fn config_set_and_unset_preserve_comments_and_validate_the_model_pin() {
    let fixture = ConfigFixture::new();
    let original = "\
# my header
[provider]
# model comment
model = \"openrouter:old/model\" # inline note
catalog_timeout_ms = 1234 # keep me

[agent]
mode = \"plan\" # stay plan
";
    fixture.write_file(&fixture.user_config(), original);

    let set = fixture.run(&["config", "set", "provider.model", "openrouter:new/model"]);
    assert_success(&set);
    let edited = std::fs::read_to_string(fixture.user_config()).expect("read config");

    assert!(edited.contains("# my header"), "{edited}");
    assert!(edited.contains("# model comment"), "{edited}");
    assert!(
        edited.contains("catalog_timeout_ms = 1234 # keep me"),
        "{edited}"
    );
    assert!(edited.contains("mode = \"plan\" # stay plan"), "{edited}");
    assert!(
        edited.contains("model = \"openrouter:new/model\" # inline note"),
        "{edited}"
    );
    assert_eq!(edited.matches("[provider]").count(), 1, "{edited}");

    let invalid = fixture.run(&["config", "set", "provider.model", "not-a-pin"]);
    assert!(!invalid.status.success(), "an invalid pin must be rejected");
    assert_eq!(
        std::fs::read_to_string(fixture.user_config()).expect("read config"),
        edited
    );

    let unknown = fixture.run(&["config", "set", "provider.nope", "value"]);
    assert!(!unknown.status.success(), "unknown keys must be rejected");
    assert_eq!(
        std::fs::read_to_string(fixture.user_config()).expect("read config"),
        edited
    );

    let unset = fixture.run(&["config", "unset", "provider.model"]);
    assert_success(&unset);
    let after_unset = std::fs::read_to_string(fixture.user_config()).expect("read config");
    assert!(!after_unset.contains("provider.model"), "{after_unset}");
    assert!(!after_unset.contains("inline note"), "{after_unset}");
    assert!(after_unset.contains("# model comment"), "{after_unset}");
    assert!(
        after_unset.contains("catalog_timeout_ms = 1234 # keep me"),
        "{after_unset}"
    );
    assert!(
        after_unset.contains("mode = \"plan\" # stay plan"),
        "{after_unset}"
    );

    let reset = fixture.run(&[
        "config",
        "set",
        "provider.model",
        "openrouter:restored/model",
    ]);
    assert_success(&reset);
    let after_reset = std::fs::read_to_string(fixture.user_config()).expect("read config");
    assert_eq!(
        after_reset.matches("[provider]").count(),
        1,
        "{after_reset}"
    );
    assert!(
        after_reset.contains("model = \"openrouter:restored/model\""),
        "{after_reset}"
    );
}

#[test]
fn config_set_adds_a_missing_section_and_unset_is_idempotent() {
    let fixture = ConfigFixture::new();

    let unset = fixture.run(&["config", "unset", "provider.model"]);
    assert_success(&unset);
    assert!(!fixture.user_config().exists());

    let set = fixture.run(&["config", "set", "provider.model", "openrouter:vendor/model"]);
    assert_success(&set);
    let edited = std::fs::read_to_string(fixture.user_config()).expect("read config");
    assert!(edited.contains("[provider]"), "{edited}");
    assert!(
        edited.contains("model = \"openrouter:vendor/model\""),
        "{edited}"
    );

    let again = fixture.run(&["config", "unset", "provider.model"]);
    assert_success(&again);
    let twice = fixture.run(&["config", "unset", "provider.model"]);
    assert_success(&twice);
}

#[test]
fn config_diagnostics_keep_untrusted_controls_off_the_terminal() {
    let fixture = ConfigFixture::new();
    for key in ["agent.reasoning_effort", "swarm.budget_usd"] {
        fixture.write_file(
            &fixture.project_config(),
            &format!(r#"{key} = "canary\u001b[2J\r\nforged""#),
        );

        for command in ["show", "validate"] {
            let output = fixture.run(&["config", command]);
            assert_eq!(output.status.code(), Some(1));
            assert!(output.stdout.is_empty());
            let error = stderr(&output);
            let line = error.strip_suffix('\n').expect("final line ending");
            assert!(!line.contains(char::is_control), "{line:?}");
            assert!(line.contains(key) && line.contains("expected"));
            assert!(!line.contains("canary"));
        }
    }
}

#[test]
fn config_diagnostics_escape_paths_and_startup_warnings() {
    let fixture = ConfigFixture::new();
    let path = fixture.home.path().join("bad\x1b[2J\r\nfile.toml");
    fixture.write_file(&path, "[broken");

    for args in [
        ["config", "show"],
        ["config", "validate"],
        ["skills", "list"],
    ] {
        let output = fixture
            .command()
            .args(args)
            .arg("--config")
            .arg(&path)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let error = stderr(&output);
        assert!(error.contains(r"bad\x1B[2J\x0D\x0Afile.toml"), "{error:?}");
        assert!(!error.strip_suffix('\n').unwrap().contains(char::is_control));
    }

    fixture.write_file(&fixture.project_config(), r#"["key\u001b[2J\r\nforged"]"#);
    let output = fixture.run(&["skills", "list", "--json"]);
    assert_success(&output);
    assert!(stderr(&output).contains(r"key\x1B[2J\x0D\x0Aforged"));
    serde_json::from_slice::<serde_json::Value>(&output.stdout).expect("valid JSON");
}

#[test]
fn config_validate_accepts_valid_files_and_rejects_invalid_ones() {
    let fixture = ConfigFixture::new();
    fixture.write_file(
        &fixture.user_config(),
        &format!("[provider]\nmodel = \"{USER_MODEL}\"\n"),
    );

    let valid = fixture.run(&["config", "validate"]);
    assert_success(&valid);
    assert!(stdout(&valid).contains("valid"), "{}", stdout(&valid));

    fixture.write_file(&fixture.user_config(), "[agent]\nmax_steps = \"nope\"\n");
    let invalid = fixture.run(&["config", "validate"]);
    assert!(!invalid.status.success());
    assert!(
        stderr(&invalid).contains("invalid configuration")
            && stderr(&invalid).contains(&fixture.user_config().display().to_string()),
        "{}",
        stderr(&invalid)
    );
}

#[test]
fn config_validate_reports_ignored_untrusted_settings() {
    let fixture = ConfigFixture::new();
    fixture.write_file(
        &fixture.project_config(),
        &format!("[provider]\nmodel = \"{PROJECT_MODEL}\"\n"),
    );

    let output = fixture.run(&["config", "validate"]);
    assert_success(&output);
    let diagnostics = format!("{}{}", stdout(&output), stderr(&output));
    assert!(
        diagnostics.to_ascii_lowercase().contains("ignoring")
            && diagnostics.contains("provider.model"),
        "{diagnostics}"
    );
}

#[test]
fn config_edit_runs_the_editor_and_reports_failures() {
    let fixture = ConfigFixture::new();
    let editor = fixture.home.path().join("editor.sh");
    fixture.write_file(
        &editor,
        "#!/bin/sh\nprintf '[ui]\\nmouse = false\\n' > \"$1\"\n",
    );
    let mut permissions = std::fs::metadata(&editor).expect("metadata").permissions();
    use std::os::unix::fs::PermissionsExt;
    permissions.set_mode(0o755);
    std::fs::set_permissions(&editor, permissions).expect("chmod editor");

    let edited = fixture
        .command()
        .args(["config", "edit"])
        .env("EDITOR", &editor)
        .output()
        .expect("run dx config edit");
    assert_success(&edited);
    assert_eq!(
        std::fs::read_to_string(fixture.user_config()).expect("read config"),
        "[ui]\nmouse = false\n"
    );

    let failing = fixture
        .command()
        .args(["config", "edit"])
        .env("EDITOR", "/bin/false")
        .output()
        .expect("run failing editor");
    assert!(
        !failing.status.success(),
        "a failed editor must fail the command"
    );

    let missing = fixture.run(&["config", "edit"]);
    assert!(
        !missing.status.success(),
        "without an editor edit must fail"
    );
    assert!(
        stderr(&missing).contains("EDITOR") || stderr(&missing).contains("VISUAL"),
        "{}",
        stderr(&missing)
    );
}

#[test]
fn config_show_sanitizes_and_bounds_configuration_key_names() {
    let fixture = ConfigFixture::new();
    let long_name = "x".repeat(1_000);

    fixture.write_file(
        &fixture.project_config(),
        &format!(
            "[agent.models.\"\\u001B]0;title\\u0007\"]\nthinking_level_map = {{ high = \"safe\" }}\n\
             [agent.models.\"{long_name}\"]\n"
        ),
    );

    let output = fixture.run(&["config", "show"]);
    assert_success(&output);
    let bytes = &output.stdout;
    assert!(!bytes.contains(&0x1b), "raw ESC reached stdout");
    assert!(!bytes.contains(&0x07), "raw BEL reached stdout");
    let text = stdout(&output);
    assert!(
        text.contains("agent.models.\\x1B]0;title\\x07 = "),
        "control characters in a key must be escaped: {text}"
    );
    assert!(
        !text.contains(&long_name),
        "an unbounded key reached stdout: {text}"
    );
    assert!(
        text.contains("... = "),
        "the long key was not bounded: {text}"
    );
    assert!(
        text.lines().all(|line| line.chars().count() < 300),
        "a bounded key line is still too long: {text}"
    );
}

#[test]
fn config_edit_without_an_editor_does_not_create_the_config_file() {
    let fixture = ConfigFixture::new();
    let missing = fixture.run(&["config", "edit"]);

    assert!(
        !missing.status.success(),
        "edit must fail without an editor"
    );
    assert!(
        stderr(&missing).contains("EDITOR") || stderr(&missing).contains("VISUAL"),
        "{}",
        stderr(&missing)
    );
    assert!(
        !fixture.user_config().exists(),
        "config edit created the user config without an editor"
    );
    assert!(
        !fixture
            .user_config()
            .parent()
            .expect("config parent")
            .exists(),
        "config edit created the config directory without an editor"
    );
}

#[test]
fn config_set_edits_a_dotted_section_scalar_key() {
    let fixture = ConfigFixture::new();
    fixture.write_file(
        &fixture.user_config(),
        "[agent.compaction]\nthreshold_percent = 70 # keep me\n",
    );

    let set = fixture.run(&["config", "set", "agent.compaction.threshold_percent", "80"]);
    assert_success(&set);

    let edited = std::fs::read_to_string(fixture.user_config()).expect("read config");
    assert_eq!(
        edited,
        "[agent.compaction]\nthreshold_percent = 80 # keep me\n"
    );

    let invalid = fixture.run(&["config", "set", "agent.compaction.threshold_percent", "101"]);
    assert!(!invalid.status.success());
    assert_eq!(
        std::fs::read_to_string(fixture.user_config()).expect("read config"),
        edited
    );

    let unset = fixture.run(&["config", "unset", "agent.compaction.threshold_percent"]);
    assert_success(&unset);
    assert_eq!(
        std::fs::read_to_string(fixture.user_config()).expect("read config"),
        "[agent.compaction]\n"
    );
}

#[test]
fn config_show_reports_stored_litellm_url_source_even_when_it_matches_the_default() {
    let fixture = ConfigFixture::new();
    let secret = "sk-lit-STORED-URL-CANARY-0123456789";
    fixture.write_file(
        &fixture.home.path().join("state/dx/auth.json"),
        &format!(
            "{{\"version\":1,\"litellm\":{{\"api_key\":\"{secret}\",\"base_url\":\"http://localhost:4000/v1\"}}}}"
        ),
    );

    let stored = fixture.run(&["config", "show"]);
    assert_success(&stored);
    let text = stdout(&stored);
    assert_eq!(
        line(&text, "provider.litellm_base_url = "),
        "provider.litellm_base_url = http://localhost:4000/v1  [stored]"
    );
    assert!(!text.contains(secret), "{text}");

    let env = fixture
        .command()
        .args(["config", "show"])
        .env("LITELLM_BASE_URL", "http://localhost:4000/v1")
        .output()
        .expect("run dx config show with env URL");
    assert_success(&env);
    let text = stdout(&env);
    assert_eq!(
        line(&text, "provider.litellm_base_url = "),
        "provider.litellm_base_url = http://localhost:4000/v1  [environment]"
    );
    assert!(!text.contains(secret), "{text}");
}

#[test]
fn config_scalar_edits_resolve_toml_paths_and_preserve_unrelated_bytes() {
    let fixture = ConfigFixture::new();
    let path = fixture.user_config();
    let nested = "[[extra]]\r\nprovider.model=\"openrouter:a\" # nested\r\n";
    let dotted = "provider.model = 'openrouter:a' # keep\r\n";

    for (key, value, original, edited, removed) in [
        (
            "provider.model",
            "openrouter:b",
            nested,
            "[[extra]]\r\nprovider.model=\"openrouter:a\" # nested\r\n\r\n[provider]\r\nmodel = \"openrouter:b\"\r\n",
            "[[extra]]\r\nprovider.model=\"openrouter:a\" # nested\r\n\r\n[provider]\r\n",
        ),
        (
            "provider.model",
            "openrouter:b",
            "[provider]\r\n  \"model\"\t= 'openrouter:a' # note\r\n# keep\r\n",
            "[provider]\r\n  \"model\"\t= \"openrouter:b\" # note\r\n# keep\r\n",
            "[provider]\r\n# keep\r\n",
        ),
        (
            "provider.catalog_timeout_ms",
            "1234",
            dotted,
            "provider.catalog_timeout_ms = 1234\r\nprovider.model = 'openrouter:a' # keep\r\n",
            dotted,
        ),
        (
            "agent.compaction.threshold_percent",
            "80",
            "['agent' . \"compaction\"] # keep\r\nthreshold_percent=70\r\n",
            "['agent' . \"compaction\"] # keep\r\nthreshold_percent=80\r\n",
            "['agent' . \"compaction\"] # keep\r\n",
        ),
        (
            "provider.model",
            "openrouter:b",
            "'provider' . 'model'='openrouter:a'\r\n# keep\r\n",
            "'provider' . 'model'=\"openrouter:b\"\r\n# keep\r\n",
            "# keep\r\n",
        ),
        (
            "agent.compaction.threshold_percent",
            "80",
            "[\"agent.compaction\"]\nthreshold_percent=70 # literal\n",
            "[\"agent.compaction\"]\nthreshold_percent=70 # literal\n\n[agent.compaction]\nthreshold_percent = 80\n",
            "[\"agent.compaction\"]\nthreshold_percent=70 # literal\n\n[agent.compaction]\n",
        ),
        (
            "provider.model",
            "openrouter:b",
            "\u{feff}provider.model='openrouter:a'\n# keep\r\n",
            "\u{feff}provider.model=\"openrouter:b\"\n# keep\r\n",
            "\u{feff}# keep\r\n",
        ),
    ] {
        fixture.write_file(&path, original);
        assert_success(&fixture.run(&["config", "set", key, value]));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);
        let show = fixture.run(&["config", "show"]);
        assert_success(&show);
        assert_eq!(
            line(&stdout(&show), &format!("{key} = ")),
            format!("{key} = {value}  [user]")
        );

        assert_success(&fixture.run(&["config", "unset", key]));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), removed);
        let show = fixture.run(&["config", "show"]);
        assert_success(&show);
        assert!(!line(&stdout(&show), &format!("{key} = ")).contains("[user]"));
    }

    fixture.write_file(&path, nested);
    assert_success(&fixture.run(&["config", "unset", "provider.model"]));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), nested);

    let inline = "provider = { model = 'openrouter:a' } # keep\r\n";
    fixture.write_file(&path, inline);
    for args in [
        &["config", "set", "provider.model", "openrouter:b"][..],
        &["config", "unset", "provider.model"],
    ] {
        assert!(!fixture.run(args).status.success());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), inline);
    }
}

#[test]
fn config_validation_enforces_scalar_bounds_from_file_and_cli() {
    let fixture = ConfigFixture::new();
    fixture.write_file(&fixture.user_config(), "[agent]\nmax_output_tokens = 0\n");

    for command in ["validate", "show"] {
        let output = fixture.run(&["config", command]);
        assert!(!output.status.success(), "{command}: {}", stdout(&output));
        let error = stderr(&output);
        assert!(error.contains("agent.max_output_tokens"), "{error}");
        assert!(error.contains("at least 1"), "{error}");
        assert!(
            error.contains(&fixture.user_config().display().to_string()),
            "{error}"
        );
    }

    fixture.write_file(&fixture.user_config(), "[agent]\nmax_output_tokens = 1\n");
    let valid = fixture.run(&["config", "validate"]);
    assert_success(&valid);
    let show = fixture.run(&["config", "show"]);
    assert_success(&show);
    assert_eq!(
        line(&stdout(&show), "agent.max_output_tokens = "),
        "agent.max_output_tokens = 1  [user]"
    );

    std::fs::remove_file(fixture.user_config()).expect("remove user config");
    let rejected = fixture.run(&["config", "set", "agent.max_output_tokens", "0"]);
    assert!(!rejected.status.success());
    assert!(
        stderr(&rejected).contains("at least 1"),
        "{}",
        stderr(&rejected)
    );
    assert!(!fixture.user_config().exists());

    assert_success(&fixture.run(&["config", "set", "agent.max_output_tokens", "1"]));
    assert_eq!(
        std::fs::read_to_string(fixture.user_config()).expect("read user config"),
        "[agent]\nmax_output_tokens = 1\n"
    );
}

#[test]
fn config_semantic_errors_name_the_winning_file() {
    let fixture = ConfigFixture::new();
    fixture.write_file(&fixture.user_config(), "[agent]\nmax_steps = 0\n");
    fixture.write_file(&fixture.explicit_config(), "[agent]\nmax_steps = 1\n");

    let overridden = fixture
        .command()
        .args(["config", "validate", "--config"])
        .arg(fixture.explicit_config())
        .output()
        .expect("run validate with explicit override");
    assert_success(&overridden);

    fixture.write_file(&fixture.user_config(), "[agent]\nmax_steps = 4\n");
    fixture.write_file(&fixture.explicit_config(), "[agent]\nmax_steps = 0\n");
    let rejected = fixture
        .command()
        .args(["config", "validate", "--config"])
        .arg(fixture.explicit_config())
        .output()
        .expect("run validate with invalid explicit override");
    assert!(!rejected.status.success());
    let error = stderr(&rejected);
    assert!(error.contains("agent.max_steps"), "{error}");
    assert!(
        error.contains(&fixture.explicit_config().display().to_string()),
        "{error}"
    );
    assert!(
        !error.contains(&fixture.user_config().display().to_string()),
        "{error}"
    );
}

#[test]
fn config_trust_report_reflects_lower_layer_agent_switches() {
    let fixture = ConfigFixture::new();
    fixture.write_file(
        &fixture.user_config(),
        "[agents]\nenabled = false\nwake_on_finish = false\n",
    );
    fixture.write_file(
        &fixture.project_config(),
        "[agents]\nenabled = true\nwake_on_finish = true\n",
    );

    for command in ["show", "validate"] {
        let output = fixture.run(&["config", command]);
        assert_success(&output);
        let out = stdout(&output);
        let trust_line = out
            .lines()
            .find(|line| line.starts_with("trust: "))
            .unwrap_or_else(|| panic!("{command}: missing trust line in:\n{out}"));
        assert!(
            trust_line.to_ascii_lowercase().contains("untrusted"),
            "{trust_line}"
        );
        assert!(!trust_line.contains("requires no trust"), "{trust_line}");
        assert!(trust_line.contains("agents.enabled"), "{trust_line}");
        assert!(trust_line.contains("agents.wake_on_finish"), "{trust_line}");

        if command == "show" {
            assert_eq!(
                line(&out, "agents.enabled = "),
                "agents.enabled = false  [user]"
            );
            assert_eq!(
                line(&out, "agents.wake_on_finish = "),
                "agents.wake_on_finish = false  [user]"
            );
        }
    }
}
