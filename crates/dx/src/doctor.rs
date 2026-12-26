//! `dx doctor`: independent diagnostics for the host, credentials, terminal,
//! configuration and trust state, and reachable MCP servers.
//!
//! Each check collects its own result instead of aborting the run, so one bad
//! component never hides another. The report is read-only for dx state: it
//! never writes `auth.json`, `trust.json`, or a credential refresh.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::IsTerminal;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use dx_core::policy::Mode;
use dx_core::sandbox::{Sandbox, SandboxError, SandboxedCommand};
use dx_core::tool::ToolContext;
use dx_mcp::{McpHub, ServerState};
use dx_sandbox::Bubblewrap;
use serde::Serialize;
use serde_json::{Value, json};

use crate::auth::{self, AuthSource};
use crate::cli::{Cli, DoctorArgs, OutputFormat};
use crate::config::{
    CliOverrides, ConfigPaths, EnvSource, ProjectConfigSnapshot, Settings, resolve,
};
use crate::exit;
use crate::root::{self, RootInfo, RootSource};
use crate::state::StatePaths;
use crate::text::terminal_safe_line;
use crate::trust::{self, ProjectTrust, TrustState};

/// Bump with an incompatible change to the doctor report schema.
const REPORT_SCHEMA_VERSION: u32 = 1;

/// Upper bound for any one diagnostic message, in characters.
const MAX_DETAIL_CHARS: usize = 280;

/// How long a trivial bubblewrap probe may take before it is killed.
const SANDBOX_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Pass,
    Warn,
    Fail,
    Skip,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
            Self::Skip => "SKIP",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct Check {
    name: &'static str,
    status: Status,
    summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    data: Value,
}

impl Check {
    fn new(
        name: &'static str,
        status: Status,
        summary: impl Into<String>,
        detail: Option<String>,
        data: Value,
    ) -> Self {
        Self {
            name,
            status,
            summary: summary.into(),
            detail,
            data,
        }
    }

    fn pass(
        name: &'static str,
        summary: impl Into<String>,
        detail: Option<String>,
        data: Value,
    ) -> Self {
        Self::new(name, Status::Pass, summary, detail, data)
    }

    fn warn(
        name: &'static str,
        summary: impl Into<String>,
        detail: Option<String>,
        data: Value,
    ) -> Self {
        Self::new(name, Status::Warn, summary, detail, data)
    }

    fn fail(
        name: &'static str,
        summary: impl Into<String>,
        detail: Option<String>,
        data: Value,
    ) -> Self {
        Self::new(name, Status::Fail, summary, detail, data)
    }

    fn skip(
        name: &'static str,
        summary: impl Into<String>,
        detail: Option<String>,
        data: Value,
    ) -> Self {
        Self::new(name, Status::Skip, summary, detail, data)
    }
}

#[derive(Debug, Clone, Serialize)]
struct DoctorReport {
    schema_version: u32,
    ok: bool,
    checks: Vec<Check>,
}

impl DoctorReport {
    fn new(checks: Vec<Check>) -> Self {
        let ok = checks.iter().all(|check| check.status != Status::Fail);

        Self {
            schema_version: REPORT_SCHEMA_VERSION,
            ok,
            checks,
        }
    }

    fn exit_code(&self) -> i32 {
        if self.ok {
            exit::SUCCESS
        } else {
            exit::FAILURE
        }
    }
}

/// Run every diagnostic check, print the report, and return the process code.
pub(crate) async fn run(cli: &Cli, args: &DoctorArgs, paths: &StatePaths) -> i32 {
    let report = diagnose(cli, paths).await;
    let text = match args.output_format() {
        OutputFormat::Json => match serde_json::to_string_pretty(&report) {
            Ok(mut text) => {
                text.push('\n');
                text
            }
            Err(error) => {
                eprintln!("dx: cannot serialize the doctor report: {error}");

                return exit::FAILURE;
            }
        },
        OutputFormat::Text => render_plain(&report),
    };

    if let Err(error) = crate::write_stdout(&text) {
        eprintln!("dx: cannot write the doctor report: {error}");

        return exit::FAILURE;
    }

    report.exit_code()
}

async fn diagnose(cli: &Cli, paths: &StatePaths) -> DoctorReport {
    let launch_dir = std::env::current_dir().ok();
    let sandbox = check_sandbox(launch_dir.as_deref()).await;
    let credentials = check_credentials(paths);
    let terminal = check_terminal();
    let (config, trust_check, settings) = check_config_and_trust(cli, paths, launch_dir.as_deref());
    let mcp = check_mcp(settings.as_ref()).await;

    DoctorReport::new(vec![
        sandbox,
        credentials,
        terminal,
        config,
        trust_check,
        mcp,
    ])
}

fn render_plain(report: &DoctorReport) -> String {
    let width = report
        .checks
        .iter()
        .map(|check| check.name.chars().count())
        .max()
        .unwrap_or(0);
    let mut out = String::new();

    for check in &report.checks {
        let name = terminal_safe_line(check.name);
        let status = check.status.label();
        let summary = terminal_safe_line(&check.summary);

        let _ = write!(out, "{name:<width$}  {status:<4}  {summary}");

        if let Some(detail) = check.detail.as_deref().filter(|detail| !detail.is_empty()) {
            out.push_str(" — ");
            out.push_str(&terminal_safe_line(detail));
        }

        out.push('\n');
    }

    out
}

/// Collapse external text to one safe, bounded marker-free line.
fn single_line(text: &str, max_chars: usize) -> String {
    let safe = terminal_safe_line(text.trim());

    if safe.chars().count() <= max_chars {
        safe
    } else {
        let mut truncated: String = safe.chars().take(max_chars).collect();

        truncated.push_str("...");
        truncated
    }
}

async fn check_sandbox(launch_dir: Option<&Path>) -> Check {
    if std::env::var("DX_SANDBOX").is_ok_and(|value| value.eq_ignore_ascii_case("disabled")) {
        return Check::warn(
            "sandbox",
            "sandbox is disabled by DX_SANDBOX=disabled",
            Some(
                "plan mode and codemode fail closed without it; unset DX_SANDBOX to enable \
                 bubblewrap"
                    .to_owned(),
            ),
            json!({"disabled": true, "available": false, "reason": "disabled"}),
        );
    }

    let backend = match Bubblewrap::discover() {
        Ok(backend) => backend,
        Err(error) => return sandbox_discover_failure(&error),
    };
    let cwd = launch_dir.unwrap_or_else(|| Path::new("/"));
    let bash = find_program("bash").unwrap_or_else(|| PathBuf::from("bash"));
    let mut env = BTreeMap::new();

    if let Some(path) = std::env::var_os("PATH") {
        env.insert("PATH".to_owned(), path.to_string_lossy().into_owned());
    }

    if let Some(home) = std::env::var_os("HOME") {
        env.insert("HOME".to_owned(), home.to_string_lossy().into_owned());
    }

    let command = SandboxedCommand {
        program: bash.to_string_lossy().into_owned(),
        args: vec!["-c".to_owned(), "true".to_owned()],
        cwd: cwd.to_path_buf(),
        env,
        read_only_paths: Vec::new(),
    };
    let process = match backend.spawn(command).await {
        Ok(process) => process,
        Err(error) => {
            return Check::fail(
                "sandbox",
                "bubblewrap probe could not start",
                Some(format!(
                    "{}; plan mode and codemode fail closed",
                    single_line(&error.to_string(), MAX_DETAIL_CHARS)
                )),
                json!({"disabled": false, "available": false, "reason": "launch_failed"}),
            );
        }
    };

    let output =
        match tokio::time::timeout(SANDBOX_PROBE_TIMEOUT, process.child.wait_with_output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => {
                return Check::fail(
                    "sandbox",
                    "bubblewrap probe could not run",
                    Some(format!(
                        "{}; plan mode and codemode fail closed",
                        single_line(&error.to_string(), MAX_DETAIL_CHARS)
                    )),
                    json!({"disabled": false, "available": false, "reason": "probe_failed"}),
                );
            }
            Err(_) => {
                return Check::fail(
                    "sandbox",
                    "bubblewrap probe timed out",
                    Some(format!(
                        "no exit within {} seconds; plan mode and codemode fail closed",
                        SANDBOX_PROBE_TIMEOUT.as_secs()
                    )),
                    json!({"disabled": false, "available": false, "reason": "probe_timeout"}),
                );
            }
        };

    if output.status.success() {
        return Check::pass(
            "sandbox",
            "bubblewrap sandbox is usable",
            Some("Bubblewrap completed the trivial sandbox probe".to_owned()),
            json!({"disabled": false, "available": true, "reason": "ready"}),
        );
    }

    let raw = probe_output(&output.stderr, &output.stdout);
    let cleaned = single_line(&raw, MAX_DETAIL_CHARS);
    let reason = if namespace_setup_denied(&raw) {
        "namespaces_denied"
    } else {
        "probe_failed"
    };
    let summary = if reason == "namespaces_denied" {
        "bubblewrap cannot create the namespaces it needs on this host"
    } else {
        "bubblewrap probe failed"
    };
    let mut detail = if reason == "namespaces_denied" {
        "enable unprivileged user namespaces or run outside the restricted container; \
         plan mode and codemode fail closed"
            .to_owned()
    } else {
        "plan mode and codemode fail closed".to_owned()
    };

    if cleaned.is_empty() {
        let _ = write!(detail, "; probe exited with {}", output.status);
    } else {
        let _ = write!(detail, "; probe exited with {}: {cleaned}", output.status);
    }

    Check::fail(
        "sandbox",
        summary,
        Some(detail),
        json!({"disabled": false, "available": false, "reason": reason}),
    )
}

fn sandbox_discover_failure(error: &SandboxError) -> Check {
    let message = single_line(&error.to_string(), MAX_DETAIL_CHARS);

    match error {
        SandboxError::Unavailable(_) => Check::fail(
            "sandbox",
            "bubblewrap sandbox is unavailable",
            Some(format!(
                "{message}; plan mode and codemode fail closed without it"
            )),
            json!({"disabled": false, "available": false, "reason": "missing"}),
        ),
        SandboxError::Unsupported(_) => Check::fail(
            "sandbox",
            "bubblewrap is not supported on this host",
            Some(format!("{message}; plan mode and codemode fail closed")),
            json!({"disabled": false, "available": false, "reason": "unsupported"}),
        ),
        SandboxError::Launch(_) => Check::fail(
            "sandbox",
            "bubblewrap could not be started",
            Some(format!("{message}; plan mode and codemode fail closed")),
            json!({"disabled": false, "available": false, "reason": "launch_failed"}),
        ),
    }
}

fn probe_output(stderr: &[u8], stdout: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(stderr);

    if stderr.trim().is_empty() {
        String::from_utf8_lossy(stdout).into_owned()
    } else {
        stderr.into_owned()
    }
}

/// Host restrictions that present as a failed trivial bubblewrap probe.
fn namespace_setup_denied(stderr: &str) -> bool {
    const DENIALS: [&str; 5] = [
        "no permissions to create a new namespace",
        "no permissions to creating new namespace",
        "creating new namespace failed",
        "setting up uid map",
        "setting up gid map",
    ];
    let lower = stderr.to_ascii_lowercase();

    DENIALS.iter().any(|reason| lower.contains(reason))
        // A nested Nix builder can reach network namespace setup, but be unable
        // to assign the loopback address. Do not mask other loopback errors.
        || lower.lines().any(|line| {
            line.trim() == "bwrap: loopback: failed rtm_newaddr: operation not permitted"
        })
}

fn find_program(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;

    for directory in std::env::split_paths(&path) {
        let candidate = directory.join(name);
        let executable = candidate
            .metadata()
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0);

        if executable {
            return Some(candidate);
        }
    }

    None
}

fn check_credentials(paths: &StatePaths) -> Check {
    let auth_path = auth::path(paths);
    let env = EnvSource::Process;
    let openrouter_env = env.get("OPENROUTER_API_KEY");
    let opencode_env = env.get("OPENCODE_GO_API_KEY");
    let litellm_env = env.get("LITELLM_API_KEY");
    let resolved = (|| -> Result<(AuthSource, AuthSource, AuthSource, AuthSource), String> {
        let openrouter = auth::resolve(paths, auth::OPENROUTER, openrouter_env.as_deref())
            .map_err(|error| error.to_string())?;
        let opencode_go = auth::resolve(paths, auth::OPENCODE_GO, opencode_env.as_deref())
            .map_err(|error| error.to_string())?;
        let litellm = auth::resolve(paths, auth::LITELLM, litellm_env.as_deref())
            .map_err(|error| error.to_string())?;
        let chatgpt_source =
            if auth::chatgpt_connected(&auth_path).map_err(|error| error.to_string())? {
                AuthSource::Stored
            } else {
                AuthSource::Missing
            };

        Ok((
            openrouter.source,
            opencode_go.source,
            litellm.source,
            chatgpt_source,
        ))
    })();

    let (openrouter, opencode_go, litellm, chatgpt) = match resolved {
        Ok(sources) => sources,
        Err(error) => {
            return Check::fail(
                "credentials",
                "the credentials store is unusable",
                Some(format!(
                    "{}; credentials were not modified",
                    single_line(&error, MAX_DETAIL_CHARS)
                )),
                json!({"auth_file": auth_path.display().to_string()}),
            );
        }
    };
    let summary = format!(
        "litellm: {}; openrouter: {}; opencode-go: {}; chatgpt: {}",
        source_label(litellm),
        source_label(openrouter),
        source_label(opencode_go),
        source_label(chatgpt)
    );
    let data = json!({
        "auth_file": auth_path.display().to_string(),
        "sources": {
            "litellm": source_label(litellm),
            "openrouter": source_label(openrouter),
            "opencode_go": source_label(opencode_go),
            "chatgpt": source_label(chatgpt),
        },
    });
    let present = [openrouter, opencode_go, litellm, chatgpt]
        .into_iter()
        .filter(|source| *source != AuthSource::Missing)
        .count();

    if present == 0 {
        return Check::fail(
            "credentials",
            "no usable credentials are configured",
            Some(
                "set LITELLM_API_KEY, OPENROUTER_API_KEY or OPENCODE_GO_API_KEY, or run \
                 `dx login litellm`, `dx login openrouter`, `dx login opencode-go`, or \
                 `dx login chatgpt`"
                    .to_owned(),
            ),
            data,
        );
    }

    let mut missing = Vec::new();

    if litellm == AuthSource::Missing {
        missing.push("litellm (set LITELLM_API_KEY or run `dx login litellm`)");
    }

    if openrouter == AuthSource::Missing {
        missing.push("openrouter (set OPENROUTER_API_KEY or run `dx login openrouter`)");
    }

    if opencode_go == AuthSource::Missing {
        missing.push("opencode-go (set OPENCODE_GO_API_KEY or run `dx login opencode-go`)");
    }

    if chatgpt == AuthSource::Missing {
        missing.push("chatgpt (run `dx login chatgpt`)");
    }

    if missing.is_empty() {
        Check::pass("credentials", summary, None, data)
    } else {
        Check::warn(
            "credentials",
            summary,
            Some(format!(
                "missing optional provider credentials: {}",
                missing.join("; ")
            )),
            data,
        )
    }
}

fn source_label(source: AuthSource) -> &'static str {
    match source {
        AuthSource::Environment => "environment",
        AuthSource::Stored => "stored",
        AuthSource::Missing => "missing",
    }
}

fn check_terminal() -> Check {
    let stdin_tty = std::io::stdin().is_terminal();
    let stdout_tty = std::io::stdout().is_terminal();
    let env = dx_tui::images::ImageEnv::from_environment();
    let protocol = dx_tui::images::protocol_label(&env);
    let raw_term = env.term.trim();
    let term = (!raw_term.is_empty()).then(|| single_line(raw_term, 80));
    let tty_summary = match (stdin_tty, stdout_tty) {
        (true, true) => "stdin and stdout are terminals",
        (false, false) => "stdin and stdout are not terminals",
        (true, false) => "stdin is a terminal; stdout is not a terminal",
        (false, true) => "stdin is not a terminal; stdout is a terminal",
    };
    let term_summary = match &term {
        Some(term) => format!("TERM={term}"),
        None => "TERM is unset".to_owned(),
    };
    let summary = format!("{tty_summary}; {term_summary}; images: {protocol}");
    let mut warnings = Vec::new();

    if !stdin_tty {
        warnings.push("stdin is not a terminal");
    }

    if !stdout_tty {
        warnings.push("stdout is not a terminal");
    }

    if term.is_none() {
        warnings.push("TERM is unset");
    }

    if raw_term.eq_ignore_ascii_case("dumb") {
        warnings.push("TERM is dumb");
    }

    let data = json!({
        "stdin_is_terminal": stdin_tty,
        "stdout_is_terminal": stdout_tty,
        "term": term,
        "image_protocol": protocol,
        "image_protocol_override": env.protocol.is_some(),
    });

    if warnings.is_empty() {
        Check::pass("terminal", summary, None, data)
    } else {
        let hint = if !stdin_tty || !stdout_tty {
            "the full-screen interface needs a terminal; headless commands still work"
        } else {
            "colors and key handling may be degraded; set TERM to a supported terminal"
        };

        Check::warn(
            "terminal",
            summary,
            Some(format!("{}; {hint}", warnings.join(", "))),
            data,
        )
    }
}

fn check_config_and_trust(
    cli: &Cli,
    paths: &StatePaths,
    launch_dir: Option<&Path>,
) -> (Check, Check, Option<Settings>) {
    let Some(launch_dir) = launch_dir else {
        return (
            Check::fail(
                "config",
                "cannot determine the current directory",
                None,
                json!({"error": "current directory is unavailable"}),
            ),
            Check::skip(
                "trust",
                "project trust was not checked without a launch directory",
                None,
                json!({"state": "unavailable"}),
            ),
            None,
        );
    };
    let root = match root::discover(launch_dir) {
        Ok(root) => root,
        Err(error) => {
            return (
                Check::fail(
                    "config",
                    "project root discovery failed",
                    Some(single_line(&error.to_string(), MAX_DETAIL_CHARS)),
                    json!({"launch_dir": single_line(&launch_dir.display().to_string(), 200)}),
                ),
                Check::skip(
                    "trust",
                    "project trust was not checked because root discovery failed",
                    None,
                    json!({"state": "unavailable"}),
                ),
                None,
            );
        }
    };
    let root_text = single_line(&root.path.display().to_string(), 200);
    let launch_text = single_line(&launch_dir.display().to_string(), 200);
    let config_paths = ConfigPaths::discover(&root.path, cli.config.clone(), &EnvSource::Process);
    let snapshot = match ProjectConfigSnapshot::load(&config_paths.project) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            let config = Check::fail(
                "config",
                "project configuration could not be loaded",
                Some(single_line(&error.to_string(), MAX_DETAIL_CHARS)),
                json!({
                    "root": root_text,
                    "root_source": root_source_label(root.source),
                    "launch_dir": launch_text,
                    "project_config": single_line(&config_paths.project.display().to_string(), 200),
                }),
            );
            let effective = if cli.trust_project {
                ProjectTrust::Trusted
            } else {
                ProjectTrust::Restricted
            };
            let trust = match trust::list(paths) {
                Ok(_) => Check::skip(
                    "trust",
                    "project trust was not evaluated because project configuration is unreadable",
                    Some(format!(
                        "config hash unavailable for {}",
                        single_line(&config_paths.project.display().to_string(), 200)
                    )),
                    json!({
                        "root": root_text,
                        "state": "unavailable",
                        "config_hash": null,
                        "required_keys": [],
                        "one_run_trust": cli.trust_project,
                        "effective": trust_label(effective),
                    }),
                ),
                Err(error) => Check::fail(
                    "trust",
                    "the trust store is unusable",
                    Some(single_line(&error.to_string(), MAX_DETAIL_CHARS)),
                    json!({
                        "root": root_text,
                        "state": "unusable",
                        "config_hash": null,
                        "required_keys": [],
                        "one_run_trust": cli.trust_project,
                        "effective": trust_label(effective),
                    }),
                ),
            };

            return (config, trust, None);
        }
    };
    let required_keys = snapshot.requires_trust();
    let config_hash = snapshot.hash().map(str::to_owned);
    let trust_result = trust::state(paths, &root.path, config_hash.as_deref());
    let (trust_check, effective_trust) = match &trust_result {
        Ok(state) => {
            let effective = if cli.trust_project || *state == TrustState::Trusted {
                ProjectTrust::Trusted
            } else {
                ProjectTrust::Restricted
            };
            let check = trust_check(
                &root,
                *state,
                config_hash.as_deref(),
                &required_keys,
                cli.trust_project,
            );

            (check, effective)
        }
        Err(error) => {
            let effective = if cli.trust_project {
                ProjectTrust::Trusted
            } else {
                ProjectTrust::Restricted
            };
            let check = Check::fail(
                "trust",
                "the trust store is unusable",
                Some(single_line(&error.to_string(), MAX_DETAIL_CHARS)),
                json!({
                    "root": single_line(&root.path.display().to_string(), 200),
                    "state": "unusable",
                    "config_hash": config_hash,
                    "required_keys": required_keys,
                    "one_run_trust": cli.trust_project,
                    "effective": trust_label(effective),
                }),
            );

            (check, effective)
        }
    };
    let resolved = resolve(
        root.clone(),
        launch_dir.to_path_buf(),
        &config_paths,
        &CliOverrides {
            model: cli.model.clone(),
            ..CliOverrides::default()
        },
        &EnvSource::Process,
        false,
        (&snapshot, effective_trust),
    );
    let (config_check, settings) = match resolved {
        Err(error) => (
            Check::fail(
                "config",
                "configuration could not be resolved",
                Some(single_line(&error.to_string(), MAX_DETAIL_CHARS)),
                json!({
                    "root": root_text,
                    "root_source": root_source_label(root.source),
                    "launch_dir": launch_text,
                    "project_config": single_line(&config_paths.project.display().to_string(), 200),
                }),
            ),
            None,
        ),
        Ok(settings) => {
            let check = config_check_from_settings(&root, launch_dir, &settings);

            (check, Some(settings))
        }
    };

    (config_check, trust_check, settings)
}

fn trust_check(
    root: &RootInfo,
    state: TrustState,
    config_hash: Option<&str>,
    required_keys: &[String],
    one_run: bool,
) -> Check {
    let keys = if required_keys.is_empty() {
        None
    } else {
        Some(format!("restricted keys: {}", required_keys.join("; ")))
    };
    let effective = if one_run || state == TrustState::Trusted {
        ProjectTrust::Trusted
    } else {
        ProjectTrust::Restricted
    };
    let data = json!({
        "root": single_line(&root.path.display().to_string(), 200),
        "state": trust_state_label(state),
        "config_hash": config_hash,
        "required_keys": required_keys,
        "one_run_trust": one_run,
        "effective": trust_label(effective),
    });

    if one_run {
        let mut detail = vec![format!("stored trust state: {}", trust_state_label(state))];

        if let Some(keys) = keys {
            detail.push(keys);
        }

        return Check::pass(
            "trust",
            "project configuration is trusted for this run via --trust-project (not recorded)",
            Some(detail.join("; ")),
            data,
        );
    }

    match state {
        TrustState::Trusted => Check::pass(
            "trust",
            "project configuration is trusted",
            config_hash.map(|hash| format!("config hash: {}", short_hash(hash))),
            data,
        ),
        TrustState::Absent => {
            if let Some(keys) = keys {
                Check::warn(
                    "trust",
                    "project configuration requires trust",
                    Some(format!(
                        "{keys}; run dx interactively to trust this project, or pass \
                         --trust-project for this run"
                    )),
                    data,
                )
            } else if config_hash.is_none() {
                Check::pass(
                    "trust",
                    "no project configuration; no trust required",
                    None,
                    data,
                )
            } else {
                Check::pass(
                    "trust",
                    "project configuration requires no trust",
                    None,
                    data,
                )
            }
        }
        TrustState::Changed => {
            let mut detail = vec!["the configuration changed since it was trusted".to_owned()];

            if let Some(hash) = config_hash {
                detail.push(format!("current config hash: {}", short_hash(hash)));
            }

            if let Some(keys) = keys {
                detail.push(keys);
            }

            detail.push(
                "ask interactively to trust the new configuration, or pass --trust-project for \
                 this run"
                    .to_owned(),
            );

            Check::warn(
                "trust",
                "project configuration changed since it was trusted",
                Some(detail.join("; ")),
                data,
            )
        }
    }
}

fn config_check_from_settings(root: &RootInfo, launch_dir: &Path, settings: &Settings) -> Check {
    let layers: Vec<String> = settings
        .config_sources
        .iter()
        .map(|path| single_line(&path.display().to_string(), 200))
        .collect();
    let warnings: Vec<String> = settings
        .warnings
        .iter()
        .map(|warning| single_line(warning, MAX_DETAIL_CHARS))
        .collect();
    let model = settings
        .model
        .as_deref()
        .map(|model| single_line(model, 120));
    let layer_summary = match layers.len() {
        0 => "no configuration files loaded".to_owned(),
        1 => "1 configuration layer loaded".to_owned(),
        count => format!("{count} configuration layers loaded"),
    };
    let model_summary = match &model {
        Some(model) => format!("model: {model}"),
        None => "no model configured".to_owned(),
    };
    let summary = format!("{layer_summary}; {model_summary}");
    let mut detail_parts = Vec::new();

    if !layers.is_empty() {
        detail_parts.push(format!("layers: {}", layers.join(", ")));
    }

    if !warnings.is_empty() {
        detail_parts.push(format!("warnings: {}", warnings.join("; ")));
    }

    if model.is_none() {
        detail_parts.push(
            "no model configured: pass --model, set DX_MODEL, or set provider.model (headless \
             runs require one; the TUI starts without a model and remembers the last selection)"
                .to_owned(),
        );
    }

    let status = if warnings.is_empty() && model.is_some() {
        Status::Pass
    } else {
        Status::Warn
    };
    let detail = (!detail_parts.is_empty()).then(|| detail_parts.join("; "));
    let data = json!({
        "root": single_line(&root.path.display().to_string(), 200),
        "root_source": root_source_label(root.source),
        "launch_dir": single_line(&launch_dir.display().to_string(), 200),
        "layers": layers,
        "model": model,
        "warnings": warnings,
    });

    Check::new("config", status, summary, detail, data)
}

fn root_source_label(source: RootSource) -> &'static str {
    match source {
        RootSource::Git => "git",
        RootSource::LaunchDir => "launch_dir",
    }
}

fn trust_state_label(state: TrustState) -> &'static str {
    match state {
        TrustState::Trusted => "trusted",
        TrustState::Absent => "absent",
        TrustState::Changed => "changed",
    }
}

fn trust_label(trust: ProjectTrust) -> &'static str {
    if trust.is_trusted() {
        "trusted"
    } else {
        "restricted"
    }
}

fn short_hash(hash: &str) -> String {
    let short: String = hash.chars().take(12).collect();

    if short.chars().count() == hash.chars().count() {
        short
    } else {
        format!("{short}...")
    }
}

#[derive(Debug, Clone, Serialize)]
struct McpServerReport {
    name: String,
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

async fn check_mcp(settings: Option<&Settings>) -> Check {
    let Some(settings) = settings else {
        return Check::skip(
            "mcp",
            "MCP servers were not checked because configuration could not be resolved",
            None,
            json!({"servers": []}),
        );
    };
    let timeout_ms = settings.mcp_startup_timeout.as_millis() as u64;

    if settings.mcp_servers.is_empty() {
        return Check::pass(
            "mcp",
            "no MCP servers configured",
            None,
            json!({"servers": [], "timeout_ms": timeout_ms}),
        );
    }

    let mut ctx = ToolContext::new(settings.root.path.clone(), settings.launch_dir.clone());
    ctx.mode = Mode::Coding;
    ctx.deny_env = settings.deny_env.clone();
    ctx.default_timeout = settings.default_timeout;
    ctx.max_output_bytes = settings.max_output_bytes;
    ctx.max_image_encoded_bytes = settings.max_image_encoded_bytes;

    let mut ignored_warnings = Vec::new();
    let mut hub = McpHub::start_with_proxy(
        settings.mcp_servers.clone(),
        &ctx,
        settings.mcp_startup_timeout,
        &settings.proxy,
        &mut ignored_warnings,
    )
    .await;
    let mut servers = Vec::new();

    for (name, state) in hub.states() {
        let name = single_line(name, 120);
        let report = match state {
            ServerState::Ready { tools } => McpServerReport {
                name,
                state: "ready",
                tools: Some(*tools),
                reason: None,
                error: None,
            },
            ServerState::Skipped { reason } => McpServerReport {
                name,
                state: "skipped",
                tools: None,
                reason: Some(single_line(reason, MAX_DETAIL_CHARS)),
                error: None,
            },
            ServerState::Failed { message } => McpServerReport {
                name,
                state: "failed",
                tools: None,
                reason: None,
                error: Some(sanitize_mcp_error(message)),
            },
        };

        servers.push(report);
    }

    let retirement_errors: Vec<String> = hub
        .stop_all()
        .await
        .into_iter()
        .map(|error| single_line(&error, MAX_DETAIL_CHARS))
        .collect();
    let ready = servers
        .iter()
        .filter(|server| server.state == "ready")
        .count();
    let skipped = servers
        .iter()
        .filter(|server| server.state == "skipped")
        .count();
    let failed = servers
        .iter()
        .filter(|server| server.state == "failed")
        .count();
    let total = servers.len();
    let summary = format!(
        "{total} MCP server{} checked: {ready} ready, {skipped} skipped, {failed} failed",
        if total == 1 { "" } else { "s" }
    );
    let mut detail_parts: Vec<String> = servers.iter().map(server_line).collect();

    if !retirement_errors.is_empty() {
        detail_parts.push(format!(
            "retirement errors: {}",
            retirement_errors.join("; ")
        ));
    }

    let detail = Some(detail_parts.join("; ")).filter(|detail| !detail.is_empty());
    let status = if failed > 0 {
        Status::Fail
    } else if skipped > 0 || !retirement_errors.is_empty() {
        Status::Warn
    } else {
        Status::Pass
    };
    let data = json!({
        "servers": servers,
        "timeout_ms": timeout_ms,
        "retirement_errors": retirement_errors,
    });

    Check::new("mcp", status, summary, detail, data)
}

fn server_line(server: &McpServerReport) -> String {
    match server.state {
        "ready" => {
            let tools = server.tools.unwrap_or(0);

            format!(
                "{}: ready ({} tool{})",
                server.name,
                tools,
                if tools == 1 { "" } else { "s" }
            )
        }
        "skipped" => format!(
            "{}: skipped ({})",
            server.name,
            server.reason.as_deref().unwrap_or("no reason")
        ),
        _ => format!(
            "{}: failed ({})",
            server.name,
            server.error.as_deref().unwrap_or("unknown error")
        ),
    }
}

/// Scrub untrusted response content from an MCP failure before reporting it.
///
/// The transport can include a bounded response body preview or a received
/// server message in its error string. Doctor reports actionable causes but
/// never response bodies, headers, or received JSON payloads.
fn sanitize_mcp_error(message: &str) -> String {
    if let Some(safe) = trusted_oauth_advice(message) {
        return single_line(&safe, MAX_DETAIL_CHARS);
    }

    let mut safe = message.to_owned();

    if let Some((cut, replacement)) = first_untrusted_mcp_marker(&safe) {
        let mut cleaned = safe[..cut].trim_end().to_owned();

        cleaned.push_str(&replacement);
        safe = cleaned;
    }

    single_line(&safe, MAX_DETAIL_CHARS)
}

/// Keep the OAuth advice only as the generated outer error prefix.
fn trusted_oauth_advice(message: &str) -> Option<String> {
    const PREFIX: &str = "server `";
    const ADVICE: &str = "` requires interactive OAuth, which dx does not implement; configure a \
                          static token with `bearer_token_env` instead";

    let rest = message.strip_prefix(PREFIX)?;
    let (name, _) = rest.split_once(ADVICE)?;

    if name.is_empty() || name.contains('`') {
        return None;
    }

    Some(format!(
        "server `{name}` requires interactive OAuth, which dx does not implement; configure a \
         static token with `bearer_token_env` instead"
    ))
}

const MCP_UNTRUSTED_MARKERS: &[(&str, &str)] = &[
    ("unexpected server response:", " unexpected server response"),
    (
        "could not parse JSON response as ServerJsonRpcMessage:",
        " invalid JSON-RPC response",
    ),
    (
        "expect initialized response, but received",
        " unexpected initialize response",
    ),
    (
        "expected initialized response, but received",
        " unexpected initialize response",
    ),
    (
        "expect initialized result, but received",
        " unexpected initialize response",
    ),
    (
        "expected initialized result, but received",
        " unexpected initialize response",
    ),
    ("expect json, got", " unexpected initialize response"),
    (
        "expect accepted or json, got",
        " unexpected initialize response",
    ),
    ("JSON-RPC error:", " server returned a JSON-RPC error"),
    ("Mcp error:", " server returned an MCP error"),
];

fn first_untrusted_mcp_marker(text: &str) -> Option<(usize, String)> {
    let mut earliest: Option<(usize, &'static str, &'static str)> = None;
    let mut consider = |index: usize, marker: &'static str, replacement: &'static str| {
        if earliest.is_none_or(|(current, _, _)| index < current) {
            earliest = Some((index, marker, replacement));
        }
    };

    for (marker, replacement) in MCP_UNTRUSTED_MARKERS {
        if let Some(index) = text.find(marker) {
            consider(index, marker, replacement);
        }
    }

    if let Some((_, status_end, _)) = find_http_status(text) {
        // Keep the status code and drop the diagnostic response body.
        consider(status_end, "HTTP", " response");
    }

    let (cut, marker, replacement) = earliest?;

    if marker == "unexpected server response:" {
        let remainder = &text[cut + marker.len()..];

        return Some((cut, unexpected_response_replacement(remainder)));
    }

    Some((cut, replacement.to_owned()))
}

/// Find the first body-free `HTTP <status>: ` marker and its cut position.
fn find_http_status(text: &str) -> Option<(usize, usize, &str)> {
    for (index, _) in text.match_indices("HTTP ") {
        let status_start = index + "HTTP ".len();
        let status_end = status_start + 3;
        let bytes = text.as_bytes();

        if status_end + 2 <= bytes.len()
            && bytes[status_start..status_end]
                .iter()
                .all(u8::is_ascii_digit)
            && bytes[status_end..status_end + 2] == *b": "
        {
            return Some((index, status_end, &text[status_start..status_end]));
        }
    }

    None
}

/// Replace everything after an outer unexpected-response boundary with only
/// any safe status code or known marker label found in its remainder.
fn unexpected_response_replacement(remainder: &str) -> String {
    let mut label: Option<(usize, String)> = None;
    let mut consider_label = |index: usize, label_text: String| {
        if label.as_ref().is_none_or(|(current, _)| index < *current) {
            label = Some((index, label_text));
        }
    };

    for (marker, replacement) in MCP_UNTRUSTED_MARKERS {
        if *marker == "unexpected server response:" {
            continue;
        }

        if let Some(index) = remainder.find(marker) {
            consider_label(index, replacement.trim_start().to_owned());
        }
    }

    if let Some((index, _, code)) = find_http_status(remainder) {
        consider_label(index, format!("HTTP {code} response"));
    }

    match label {
        Some((_, label)) => format!(" unexpected server response: {label}"),
        None => " unexpected server response".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Check, DoctorReport, first_untrusted_mcp_marker, namespace_setup_denied, render_plain,
        sanitize_mcp_error, single_line,
    };
    use serde_json::json;

    #[test]
    fn plain_rendering_uses_uppercase_status_rows_and_escapes_controls() {
        let report = DoctorReport::new(vec![
            Check::pass("sandbox", "ready", None, json!({})),
            Check::warn(
                "terminal",
                "bad\u{1b}]0;title\u{7}",
                Some("detail\nline".to_owned()),
                json!({}),
            ),
            Check::fail("config", "broken", Some("reason".to_owned()), json!({})),
            Check::skip("mcp", "skipped", None, json!({})),
        ]);
        let plain = render_plain(&report);

        for status in ["PASS", "WARN", "FAIL", "SKIP"] {
            assert!(plain.contains(status), "{plain}");
        }

        assert!(plain.contains("\\x1B]0;title\\x07"), "{plain}");
        assert!(plain.contains("detail\\x0Aline"), "{plain}");
        assert!(
            !plain.lines().any(|line| line.chars().any(char::is_control)),
            "{plain:?}"
        );
    }

    #[test]
    fn report_json_is_versioned_and_ok_tracks_failed_checks() {
        let passing = DoctorReport::new(vec![
            Check::pass("sandbox", "ready", None, json!({})),
            Check::warn("terminal", "warn", None, json!({})),
            Check::skip("mcp", "skip", None, json!({})),
        ]);
        let failing = DoctorReport::new(vec![Check::fail("config", "broken", None, json!({}))]);
        let value = serde_json::to_value(&passing).expect("serialize");
        let failed = serde_json::to_value(&failing).expect("serialize");

        assert_eq!(value["schema_version"], json!(1));
        assert_eq!(value["ok"], json!(true));
        assert_eq!(value["checks"][0]["status"], json!("pass"));
        assert_eq!(value["checks"][1]["status"], json!("warn"));
        assert_eq!(value["checks"][2]["status"], json!("skip"));
        assert_eq!(failed["ok"], json!(false));
        assert_eq!(failed["checks"][0]["status"], json!("fail"));
        assert_eq!(passing.exit_code(), 0);
        assert_eq!(failing.exit_code(), 1);
    }

    #[test]
    fn namespace_denial_classifier_recognises_host_restrictions() {
        let cases = [
            (
                "bwrap: No permissions to create a new namespace, likely because the kernel does \
                 not allow non-privileged user namespaces.",
                true,
            ),
            (
                "bwrap: Creating new namespace failed, likely because the kernel does not support \
                 user namespaces.",
                true,
            ),
            ("bwrap: setting up uid map: Permission denied", true),
            (
                " bwrap: loopback: Failed RTM_NEWADDR: Operation not permitted\n",
                true,
            ),
            (
                "bwrap: Can't mount proc on /newroot/proc: Invalid argument",
                false,
            ),
            (
                "bwrap: loopback: Failed RTM_NEWADDR: Invalid argument",
                false,
            ),
            ("", false),
        ];

        for (detail, expected) in cases {
            assert_eq!(namespace_setup_denied(detail), expected, "{detail}");
        }
    }

    #[test]
    fn details_are_bounded_and_keep_char_boundaries() {
        let long = format!("prefix\u{1b}[31m{}", "é".repeat(400));
        let bounded = single_line(&long, 20);

        assert!(bounded.ends_with("..."), "{bounded}");
        assert!(bounded.chars().count() <= 23, "{bounded}");
        assert!(!bounded.chars().any(char::is_control), "{bounded:?}");
        assert_eq!(single_line("short", 20), "short");
    }

    #[test]
    fn mcp_error_sanitizer_drops_response_bodies_and_payloads() {
        let cases = [
            (
                "server `remote` failed to initialize over streamable HTTP: unexpected server \
                 response: HTTP 400: SECRET-BODY",
                "SECRET-BODY",
                "HTTP 400",
            ),
            (
                "server `remote` failed to initialize over streamable HTTP: unexpected server \
                 response: could not parse JSON response as ServerJsonRpcMessage: expected value \
                 at line 1 column 1: {\"secret\":\"SECRET-BODY\"}",
                "SECRET-BODY",
                "invalid JSON-RPC response",
            ),
            (
                "server `remote` failed to initialize over streamable HTTP: expect initialized \
                 response, but received: Some(InitializeResult { secret: \"SECRET-BODY\" })",
                "SECRET-BODY",
                "unexpected initialize response",
            ),
            (
                "server `remote` requires interactive OAuth, which dx does not implement; \
                 configure a static token with `bearer_token_env` instead (HTTP 401: SECRET-BODY)",
                "SECRET-BODY",
                "bearer_token_env",
            ),
            (
                "MCP server `remote` failed to list its tools: Mcp error: SECRET-BODY",
                "SECRET-BODY",
                "server returned an MCP error",
            ),
            (
                "MCP server `remote` failed to initialize over streamable HTTP: JSON-RPC error: \
                 SECRET-BODY",
                "SECRET-BODY",
                "JSON-RPC error",
            ),
            (
                "server `remote` failed to initialize over streamable HTTP: unexpected server \
                 response: HTTP 400: SECRET-BODY requires interactive OAuth, which dx does not \
                 implement",
                "SECRET-BODY",
                "HTTP 400",
            ),
            (
                "server `remote` failed to initialize over streamable HTTP: unexpected server \
                 response: SECRET-BODY JSON-RPC error: more SECRET-BODY",
                "SECRET-BODY",
                "server returned a JSON-RPC error",
            ),
            (
                "server `remote` failed to initialize over streamable HTTP: unexpected server \
                 response: SECRET-BODY could not parse JSON response as \
                 ServerJsonRpcMessage: SECRET-BODY",
                "SECRET-BODY",
                "invalid JSON-RPC response",
            ),
            (
                "MCP server `remote` failed to list its tools: JSON-RPC error: SECRET-BODY \
                 requires interactive OAuth, which dx does not implement; configure a static \
                 token with `bearer_token_env` instead",
                "SECRET-BODY",
                "server returned a JSON-RPC error",
            ),
        ];

        for (message, secret, expected) in cases {
            let sanitized = sanitize_mcp_error(message);

            assert!(!sanitized.contains(secret), "{sanitized}");
            assert!(sanitized.contains(expected), "{sanitized}");
        }

        for message in [
            "server `remote` failed to initialize over streamable HTTP: unexpected server \
             response: HTTP 400: SECRET-BODY requires interactive OAuth, which dx does not \
             implement",
            "MCP server `remote` failed to list its tools: JSON-RPC error: SECRET-BODY requires \
             interactive OAuth, which dx does not implement",
        ] {
            let sanitized = sanitize_mcp_error(message);

            assert!(
                !sanitized.contains("requires interactive OAuth"),
                "{sanitized}"
            );
        }

        let safe = "MCP server `remote` did not finish initializing within 1500 ms";
        assert_eq!(sanitize_mcp_error(safe), safe);
        assert_eq!(
            sanitize_mcp_error("server `remote` failed to initialize: connection refused"),
            "server `remote` failed to initialize: connection refused"
        );
        assert!(first_untrusted_mcp_marker(safe).is_none());
    }
}
