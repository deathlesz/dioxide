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
use dx_session::model_select::ModelPin;
use dx_session::providers::Route;
use dx_session::text::terminal_safe_line;
use dx_session::{CodemodePreflightError, codemode_preflight, remembered_model};
#[cfg(feature = "tui")]
use dx_tui::images::ImageEnv;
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
use crate::trust::{self, ProjectTrust, TrustState};

/// Bump with an incompatible change to the doctor report schema.
const REPORT_SCHEMA_VERSION: u32 = 1;

/// Upper bound for any one diagnostic message, in characters.
const MAX_DETAIL_CHARS: usize = 280;

/// How long a trivial bubblewrap probe may take before it is killed.
const SANDBOX_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the sandboxed codemode worker probe may take before it is killed.
const CODEMODE_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// The production filesystem contract the sandbox must enforce: project reads,
/// disposable scratch writes, and refusal of writes to the host project.
const SANDBOX_PROBE_SCRIPT: &str = r#"set -u
if ! test -d . || ! test -r . || ! ls -a . >/dev/null 2>&1; then
    echo "the project directory is not readable" >&2
    exit 11
fi
scratch=
for dir in "$@"; do
    test -d "$dir" || continue
    probe="$dir/dx-doctor-$$-$RANDOM"
    if ! mkdir "$probe" 2>/dev/null; then
        echo "cannot write scratch space in $dir" >&2
        exit 12
    fi
    if ! (printf probe > "$probe/file" && rm -f "$probe/file" && rmdir "$probe") >/dev/null 2>&1; then
        echo "cannot write scratch space in $dir" >&2
        exit 12
    fi
    scratch=1
done
if test -z "$scratch"; then
    echo "no writable scratch directory is available" >&2
    exit 12
fi
write_probe="./.dx-doctor-probe-$$-$RANDOM"
if mkdir "$write_probe" 2>/dev/null; then
    rmdir "$write_probe" 2>/dev/null
    echo "the sandbox allowed a write to the project directory" >&2
    exit 13
fi
exit 0
"#;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SandboxState {
    Disabled,
    /// Bubblewrap could not create or launch the planning sandbox at all.
    Unavailable,
    /// Bubblewrap launched, but the planning filesystem probe failed or timed
    /// out; empty-root codemode isolation may still work independently.
    PlanningBroken,
    Ready,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CredentialSources {
    openrouter: AuthSource,
    opencode_go: AuthSource,
    litellm: AuthSource,
    chatgpt: AuthSource,
}

impl CredentialSources {
    fn for_route(self, route: Route) -> AuthSource {
        match route {
            Route::OpenRouter => self.openrouter,
            Route::OpencodeGo => self.opencode_go,
            Route::ChatGpt => self.chatgpt,
            Route::Litellm => self.litellm,
        }
    }

    fn route_authenticated(self, route: Route) -> bool {
        self.for_route(route) != AuthSource::Missing
    }
}

/// The remembered TUI model, only when the run has no configured model and its
/// route is authenticated (the TUI ignores an unauthenticated remembered route).
fn remembered_fallback(
    paths: &StatePaths,
    settings: Option<&Settings>,
    sources: Option<&CredentialSources>,
) -> Option<ModelPin> {
    if settings?.model.is_some() {
        return None;
    }

    let pin = remembered_model(paths)?;

    sources?.route_authenticated(pin.route).then_some(pin)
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
    let sources = resolve_credential_sources(paths);
    let (config, trust_check, settings) =
        check_config_and_trust(cli, paths, launch_dir.as_deref(), sources.as_ref().ok());
    let (sandbox, sandbox_state) = check_sandbox(launch_dir.as_deref()).await;
    let codemode = check_codemode(sandbox_state, settings.as_ref()).await;
    let credentials = check_credentials(paths, settings.as_ref(), sources);
    let terminal = check_terminal();
    let mcp = check_mcp(settings.as_ref()).await;

    DoctorReport::new(vec![
        sandbox,
        codemode,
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

async fn check_sandbox(launch_dir: Option<&Path>) -> (Check, SandboxState) {
    if std::env::var("DX_SANDBOX").is_ok_and(|value| value.eq_ignore_ascii_case("disabled")) {
        return (
            Check::warn(
                "sandbox",
                "sandbox is disabled by DX_SANDBOX=disabled",
                Some(
                    "plan mode fails closed without it; unset DX_SANDBOX to enable bubblewrap"
                        .to_owned(),
                ),
                json!({"disabled": true, "available": false, "reason": "disabled"}),
            ),
            SandboxState::Disabled,
        );
    }

    let backend = match Bubblewrap::discover() {
        Ok(backend) => backend,
        Err(error) => return (sandbox_discover_failure(&error), SandboxState::Unavailable),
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
        args: ["-c", SANDBOX_PROBE_SCRIPT, "dx-doctor"]
            .into_iter()
            .chain(dx_sandbox::SCRATCH_DIRS)
            .map(str::to_owned)
            .collect(),
        cwd: cwd.to_path_buf(),
        env,
        read_only_paths: probe_mounts(cwd),
    };
    let process = match backend.spawn(command).await {
        Ok(process) => process,
        Err(error) => {
            return (
                Check::fail(
                    "sandbox",
                    "bubblewrap probe could not start",
                    Some(format!(
                        "{}; plan mode fails closed",
                        single_line(&error.to_string(), MAX_DETAIL_CHARS)
                    )),
                    json!({"disabled": false, "available": false, "reason": "launch_failed"}),
                ),
                SandboxState::Unavailable,
            );
        }
    };

    let output =
        match tokio::time::timeout(SANDBOX_PROBE_TIMEOUT, process.child.wait_with_output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => {
                return (
                    Check::fail(
                        "sandbox",
                        "bubblewrap probe could not run",
                        Some(format!(
                            "{}; plan mode fails closed",
                            single_line(&error.to_string(), MAX_DETAIL_CHARS)
                        )),
                        json!({"disabled": false, "available": false, "reason": "probe_failed"}),
                    ),
                    SandboxState::PlanningBroken,
                );
            }
            Err(_) => {
                return (
                    Check::fail(
                        "sandbox",
                        "bubblewrap probe timed out",
                        Some(format!(
                            "no exit within {} seconds; plan mode fails closed",
                            SANDBOX_PROBE_TIMEOUT.as_secs()
                        )),
                        json!({"disabled": false, "available": false, "reason": "probe_timeout"}),
                    ),
                    SandboxState::PlanningBroken,
                );
            }
        };

    if output.status.success() {
        return (
            Check::pass(
                "sandbox",
                "bubblewrap sandbox is usable",
                Some(
                    "Bubblewrap completed the filesystem probe: project readable, scratch \
                     writable, host writes refused"
                        .to_owned(),
                ),
                json!({
                    "disabled": false,
                    "available": true,
                    "reason": "ready",
                    "filesystem": {
                        "project_read": true,
                        "scratch_write": true,
                        "host_write_rejected": true,
                    },
                }),
            ),
            SandboxState::Ready,
        );
    }

    let raw = probe_output(&output.stderr, &output.stdout);
    let cleaned = single_line(&raw, MAX_DETAIL_CHARS);
    let (reason, summary, mut detail) = sandbox_probe_failure(&raw);

    if cleaned.is_empty() {
        let _ = write!(detail, "; probe exited with {}", output.status);
    } else {
        let _ = write!(detail, "; probe exited with {}: {cleaned}", output.status);
    }
    let state = if reason == "namespaces_denied" {
        SandboxState::Unavailable
    } else {
        SandboxState::PlanningBroken
    };

    (
        Check::fail(
            "sandbox",
            summary,
            Some(detail),
            json!({"disabled": false, "available": false, "reason": reason}),
        ),
        state,
    )
}

/// The production planning sandbox rebinds read-only roots after mounting the
/// scratch tmpfs, so a project under `/tmp` or `/var/tmp` stays visible.
fn probe_mounts(cwd: &Path) -> Vec<PathBuf> {
    let root = root::discover(cwd)
        .map(|root| root.path)
        .unwrap_or_else(|_| cwd.to_path_buf());

    match std::fs::canonicalize(&root).or_else(|_| std::fs::canonicalize(cwd)) {
        Ok(path) if path != Path::new("/") => vec![path],
        _ => Vec::new(),
    }
}

fn sandbox_probe_failure(raw: &str) -> (&'static str, &'static str, String) {
    if namespace_setup_denied(raw) {
        return (
            "namespaces_denied",
            "bubblewrap cannot create the namespaces it needs on this host",
            "enable unprivileged user namespaces or run outside the restricted container; \
             plan mode fails closed"
                .to_owned(),
        );
    }

    if raw.contains("the project directory is not readable") {
        return (
            "project_unreadable",
            "bubblewrap probe could not read the project directory",
            "the project directory is not readable inside the sandbox; plan mode fails closed"
                .to_owned(),
        );
    }

    if raw.contains("cannot write scratch space") || raw.contains("no writable scratch directory") {
        return (
            "scratch_unwritable",
            "bubblewrap probe could not write scratch space",
            "plan mode requires writable /tmp or /var/tmp scratch space in the sandbox; \
             plan mode fails closed"
                .to_owned(),
        );
    }

    if raw.contains("allowed a write") {
        return (
            "writes_allowed",
            "bubblewrap probe could write to the host",
            "sandbox isolation did not reject a write to the host project; do not use plan mode \
             until bubblewrap works"
                .to_owned(),
        );
    }

    (
        "probe_failed",
        "bubblewrap probe failed",
        "plan mode fails closed".to_owned(),
    )
}

fn sandbox_discover_failure(error: &SandboxError) -> Check {
    let message = single_line(&error.to_string(), MAX_DETAIL_CHARS);

    match error {
        SandboxError::Unavailable(_) => Check::fail(
            "sandbox",
            "bubblewrap sandbox is unavailable",
            Some(format!("{message}; plan mode fails closed without it")),
            json!({"disabled": false, "available": false, "reason": "missing"}),
        ),
        SandboxError::Unsupported(_) => Check::fail(
            "sandbox",
            "bubblewrap is not supported on this host",
            Some(format!("{message}; plan mode fails closed")),
            json!({"disabled": false, "available": false, "reason": "unsupported"}),
        ),
        SandboxError::Launch(_) => Check::fail(
            "sandbox",
            "bubblewrap could not be started",
            Some(format!("{message}; plan mode fails closed")),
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

async fn check_codemode(sandbox: SandboxState, settings: Option<&Settings>) -> Check {
    if settings.is_some_and(|settings| settings.tool_disabled.contains("codemode")) {
        return Check::skip(
            "codemode",
            "codemode is disabled by tools.disabled",
            None,
            json!({"available": false, "reason": "disabled"}),
        );
    }

    match sandbox {
        SandboxState::Disabled => {
            return Check::skip(
                "codemode",
                "codemode was not checked because the sandbox is disabled",
                Some(
                    "unset DX_SANDBOX to enable bubblewrap for codemode; direct tools still work"
                        .to_owned(),
                ),
                json!({"available": false, "reason": "sandbox_disabled"}),
            );
        }
        SandboxState::Unavailable => {
            return Check::skip(
                "codemode",
                "codemode was not checked because the sandbox could not start",
                Some(
                    "fix the sandbox check before using codemode; direct tools still work"
                        .to_owned(),
                ),
                json!({"available": false, "reason": "sandbox_unavailable"}),
            );
        }
        SandboxState::PlanningBroken | SandboxState::Ready => {}
    }

    match codemode_preflight(CODEMODE_PROBE_TIMEOUT).await {
        Ok(()) => Check::pass(
            "codemode",
            "codemode worker is compatible and ran a sandboxed probe",
            Some(
                "dx-codemode-worker completed a trivial sandboxed probe inside the empty-root \
                 sandbox"
                    .to_owned(),
            ),
            json!({"available": true, "reason": "ready"}),
        ),
        Err(error) => codemode_failure(error),
    }
}

fn codemode_failure(error: CodemodePreflightError) -> Check {
    match error {
        CodemodePreflightError::WorkerMissing { path } => {
            let path = single_line(&path.display().to_string(), 200);
            let detail = format!(
                "install dx-codemode-worker beside dx (Nix/Docker/install.sh include it) or set \
                 tools.disabled = [\"codemode\"]; direct tools still work; path: {path}"
            );

            Check::warn(
                "codemode",
                "codemode worker is missing",
                Some(single_line(&detail, MAX_DETAIL_CHARS)),
                json!({"available": false, "reason": "missing_worker", "worker": path}),
            )
        }
        CodemodePreflightError::WorkerInvalid { path, reason } => {
            let path = single_line(&path.display().to_string(), 200);
            let detail = format!(
                "install the matching dx-codemode-worker beside dx, or set \
                 tools.disabled = [\"codemode\"]; {path} {reason}"
            );

            Check::fail(
                "codemode",
                "codemode worker is unusable",
                Some(single_line(&detail, MAX_DETAIL_CHARS)),
                json!({
                    "available": false,
                    "reason": "invalid_worker",
                    "worker": path,
                    "error": reason,
                }),
            )
        }
        CodemodePreflightError::Incompatible {
            expected,
            found,
            detail,
        } => {
            let found_text = found.map_or_else(
                || "no handshake".to_owned(),
                |version| format!("version {version}"),
            );
            let detail = format!(
                "dx uses protocol version {expected} but the worker reported {found_text} \
                 ({detail}); install matching dx and dx-codemode-worker from one build, or set \
                 tools.disabled = [\"codemode\"]"
            );

            Check::fail(
                "codemode",
                "codemode worker is incompatible with this dx build",
                Some(single_line(&detail, MAX_DETAIL_CHARS)),
                json!({
                    "available": false,
                    "reason": "incompatible_worker",
                    "expected_protocol": expected,
                    "found_protocol": found,
                }),
            )
        }
        CodemodePreflightError::Launch { detail } => {
            let detail = format!(
                "{}; plan-mode sandbox or worker installation is broken; reinstall dx or set \
                 tools.disabled = [\"codemode\"]",
                single_line(&detail, MAX_DETAIL_CHARS)
            );

            Check::fail(
                "codemode",
                "codemode worker could not start in the sandbox",
                Some(single_line(&detail, MAX_DETAIL_CHARS)),
                json!({"available": false, "reason": "launch_failed"}),
            )
        }
        CodemodePreflightError::Operation { detail } => {
            let detail = format!(
                "{detail}; replace dx-codemode-worker with the matching worker from this dx build, \
                 or set tools.disabled = [\"codemode\"]"
            );

            Check::fail(
                "codemode",
                "sandboxed codemode probe failed",
                Some(single_line(&detail, MAX_DETAIL_CHARS)),
                json!({"available": false, "reason": "probe_failed"}),
            )
        }
        CodemodePreflightError::Timeout { seconds } => Check::fail(
            "codemode",
            "codemode worker probe timed out",
            Some(format!(
                "no result within {seconds} seconds; replace dx-codemode-worker with the matching \
                 worker from this dx build, or set tools.disabled = [\"codemode\"]"
            )),
            json!({"available": false, "reason": "probe_timeout"}),
        ),
    }
}

fn resolve_credential_sources(paths: &StatePaths) -> Result<CredentialSources, String> {
    let auth_path = auth::path(paths);
    let env = EnvSource::Process;
    let openrouter_env = env.get("OPENROUTER_API_KEY");
    let opencode_env = env.get("OPENCODE_GO_API_KEY");
    let litellm_env = env.get("LITELLM_API_KEY");
    let openrouter = auth::resolve(paths, auth::OPENROUTER, openrouter_env.as_deref())
        .map_err(|error| error.to_string())?;
    let opencode_go = auth::resolve(paths, auth::OPENCODE_GO, opencode_env.as_deref())
        .map_err(|error| error.to_string())?;
    let litellm = auth::resolve(paths, auth::LITELLM, litellm_env.as_deref())
        .map_err(|error| error.to_string())?;
    let chatgpt = if auth::chatgpt_connected(&auth_path).map_err(|error| error.to_string())? {
        AuthSource::Stored
    } else {
        AuthSource::Missing
    };

    Ok(CredentialSources {
        openrouter: openrouter.source,
        opencode_go: opencode_go.source,
        litellm: litellm.source,
        chatgpt,
    })
}

fn check_credentials(
    paths: &StatePaths,
    settings: Option<&Settings>,
    resolved: Result<CredentialSources, String>,
) -> Check {
    let auth_path = auth::path(paths);
    let sources = match resolved {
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
    let CredentialSources {
        openrouter,
        opencode_go,
        litellm,
        chatgpt,
    } = sources;
    let all_summary = format!(
        "litellm: {}; openrouter: {}; opencode-go: {}; chatgpt: {}",
        source_label(litellm),
        source_label(openrouter),
        source_label(opencode_go),
        source_label(chatgpt)
    );
    let configured_summary =
        configured_credentials_summary(litellm, openrouter, opencode_go, chatgpt);
    let configured = settings
        .and_then(|settings| settings.model.as_deref())
        .and_then(|model| ModelPin::parse(model).ok());
    let (selected_route, selected_from) = match configured {
        Some(pin) => (Some(pin.route), Some("configured")),
        None => match remembered_fallback(paths, settings, Some(&sources)) {
            Some(pin) => (Some(pin.route), Some("remembered_tui")),
            None => (None, None),
        },
    };
    let data = json!({
        "auth_file": auth_path.display().to_string(),
        "sources": {
            "litellm": source_label(litellm),
            "openrouter": source_label(openrouter),
            "opencode_go": source_label(opencode_go),
            "chatgpt": source_label(chatgpt),
        },
        "selected_route": selected_route.map(Route::id),
        "selected_from": selected_from,
    });
    let present = [openrouter, opencode_go, litellm, chatgpt]
        .into_iter()
        .filter(|source| *source != AuthSource::Missing)
        .count();

    if present == 0 {
        let mut detail = "set LITELLM_API_KEY, OPENROUTER_API_KEY or OPENCODE_GO_API_KEY, or run \
                          `dx login litellm`, `dx login openrouter`, `dx login opencode-go`, or \
                          `dx login chatgpt`"
            .to_owned();

        if let Some(route) = selected_route {
            detail = format!(
                "the selected model uses route `{}`: {}; {detail}",
                route.id(),
                credential_guidance(route)
            );
        }

        return Check::fail(
            "credentials",
            "no usable credentials are configured",
            Some(detail),
            data,
        );
    }

    if let Some(route) = selected_route {
        if sources.for_route(route) == AuthSource::Missing {
            return Check::fail(
                "credentials",
                format!("{} credentials are missing", route.label()),
                Some(format!(
                    "the selected model uses route `{}`: {}; other routes do not satisfy this \
                     pin",
                    route.id(),
                    credential_guidance(route)
                )),
                data,
            );
        }

        return Check::pass("credentials", configured_summary, None, data);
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
        Check::pass("credentials", all_summary, None, data)
    } else {
        Check::warn(
            "credentials",
            all_summary,
            Some(format!(
                "missing optional provider credentials: {}",
                missing.join("; ")
            )),
            data,
        )
    }
}

fn configured_credentials_summary(
    litellm: AuthSource,
    openrouter: AuthSource,
    opencode_go: AuthSource,
    chatgpt: AuthSource,
) -> String {
    let configured = [
        ("litellm", litellm),
        ("openrouter", openrouter),
        ("opencode-go", opencode_go),
        ("chatgpt", chatgpt),
    ]
    .into_iter()
    .filter(|(_, source)| *source != AuthSource::Missing)
    .map(|(name, source)| format!("{name}: {}", source_label(source)))
    .collect::<Vec<_>>();

    configured.join("; ")
}

fn credential_guidance(route: Route) -> &'static str {
    match route {
        Route::OpenRouter => "set OPENROUTER_API_KEY or run `dx login openrouter`",
        Route::OpencodeGo => "set OPENCODE_GO_API_KEY or run `dx login opencode-go`",
        Route::ChatGpt => "run `dx login chatgpt`",
        Route::Litellm => "set LITELLM_API_KEY or run `dx login litellm`",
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

    #[cfg(feature = "tui")]
    let (raw_term, protocol, protocol_override) = {
        let env = ImageEnv::from_environment();
        let protocol = dx_tui::images::protocol_label(&env);
        let protocol_override = env.protocol.is_some();

        (env.term, protocol, protocol_override)
    };
    #[cfg(not(feature = "tui"))]
    let (raw_term, protocol, protocol_override) = (
        std::env::var("TERM").unwrap_or_default(),
        "not built",
        false,
    );

    terminal_check(
        stdin_tty,
        stdout_tty,
        &raw_term,
        protocol,
        protocol_override,
    )
}

fn terminal_check(
    stdin_tty: bool,
    stdout_tty: bool,
    raw_term: &str,
    protocol: &'static str,
    protocol_override: bool,
) -> Check {
    let raw_term = raw_term.trim();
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
    let environment = if stdout_tty {
        "interactive"
    } else {
        "headless"
    };
    let headless = !stdout_tty;
    let data = json!({
        "stdin_is_terminal": stdin_tty,
        "stdout_is_terminal": stdout_tty,
        "headless": headless,
        "environment": environment,
        "term": term,
        "image_protocol": protocol,
        "image_protocol_override": protocol_override,
    });

    if headless {
        return Check::pass(
            "terminal",
            format!("headless environment; {summary}"),
            None,
            data,
        );
    }

    let mut warnings = Vec::new();

    if !stdin_tty {
        warnings.push("stdin is not a terminal");
    }

    if term.is_none() {
        warnings.push("TERM is unset");
    }

    if raw_term.eq_ignore_ascii_case("dumb") {
        warnings.push("TERM is dumb");
    }

    if warnings.is_empty() {
        Check::pass("terminal", summary, None, data)
    } else {
        let hint = if !stdin_tty {
            "the full-screen interface needs stdin and stdout terminals; headless commands still \
             work"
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
    sources: Option<&CredentialSources>,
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
    let mut required_keys = snapshot.requires_trust();

    if let Ok(restricted) = snapshot.restricted_keys(&config_paths) {
        for key in restricted {
            if !required_keys.contains(&key) {
                required_keys.push(key);
            }
        }
    }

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
            let check = config_check_from_settings(&root, launch_dir, &settings, paths, sources);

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

fn config_check_from_settings(
    root: &RootInfo,
    launch_dir: &Path,
    settings: &Settings,
    paths: &StatePaths,
    sources: Option<&CredentialSources>,
) -> Check {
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
    let pin = settings
        .model
        .as_deref()
        .and_then(|model| ModelPin::parse(model).ok());
    let route = pin.as_ref().map(|pin| pin.route.id());
    let route_label = pin.as_ref().map(|pin| pin.route.label());
    let model_id = pin.as_ref().map(|pin| single_line(&pin.model, 120));
    let remembered = remembered_fallback(paths, Some(settings), sources);
    let remembered_pin = remembered
        .as_ref()
        .map(|pin| single_line(&pin.to_string(), 120));
    let remembered_model_id = remembered.as_ref().map(|pin| single_line(&pin.model, 120));
    let remembered_route = remembered.as_ref().map(|pin| pin.route.id());
    let remembered_route_label = remembered.as_ref().map(|pin| pin.route.label());
    let layer_summary = match layers.len() {
        0 => "no configuration files loaded".to_owned(),
        1 => "1 configuration layer loaded".to_owned(),
        count => format!("{count} configuration layers loaded"),
    };
    let model_summary = match (&model, route) {
        (Some(model), Some(route)) => format!("model: {model} (route: {route})"),
        (Some(model), None) => format!("model: {model}"),
        (None, _) => match (&remembered_pin, remembered_route) {
            (Some(pin), Some(route)) => {
                format!("no model configured; TUI fallback model: {pin} (route: {route})")
            }
            _ => "no model configured".to_owned(),
        },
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
        let detail = match (&remembered_pin, remembered_route) {
            (Some(pin), Some(route)) => format!(
                "no model configured: pass --model, set DX_MODEL, or set provider.model (headless \
                 runs require one); the TUI starts with remembered model {pin} (route: {route})"
            ),
            _ => "no model configured: pass --model, set DX_MODEL, or set provider.model \
                  (headless runs require one; the TUI starts without a model and remembers the \
                  last selection)"
                .to_owned(),
        };

        detail_parts.push(detail);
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
        "model_id": model_id,
        "route": route,
        "route_label": route_label,
        "remembered_model": remembered_pin,
        "remembered_model_id": remembered_model_id,
        "remembered_route": remembered_route,
        "remembered_route_label": remembered_route_label,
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
        Check, DoctorReport, Status, first_untrusted_mcp_marker, namespace_setup_denied,
        render_plain, sandbox_probe_failure, sanitize_mcp_error, single_line, terminal_check,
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

    #[test]
    fn terminal_check_distinguishes_headless_from_broken_interactive_terminal() {
        let headless = terminal_check(false, false, "xterm-256color", "halfblocks", false);

        assert_eq!(headless.status, Status::Pass);
        assert_eq!(headless.data["headless"], json!(true));
        assert_eq!(headless.data["environment"], json!("headless"));
        assert!(headless.summary.contains("headless environment"));
        assert!(headless.detail.is_none());

        let broken_stdin = terminal_check(false, true, "xterm-256color", "halfblocks", false);

        assert_eq!(broken_stdin.status, Status::Warn);
        assert_eq!(broken_stdin.data["headless"], json!(false));
        assert_eq!(broken_stdin.data["environment"], json!("interactive"));
        assert!(
            broken_stdin
                .detail
                .as_deref()
                .unwrap_or_default()
                .contains("stdin is not a terminal")
        );

        for term in ["", "dumb"] {
            let broken_term = terminal_check(true, true, term, "halfblocks", false);

            assert_eq!(broken_term.status, Status::Warn, "{term:?}");
            assert_eq!(broken_term.data["headless"], json!(false));
        }

        let interactive = terminal_check(true, true, "xterm-256color", "halfblocks", false);

        assert_eq!(interactive.status, Status::Pass);
        assert!(interactive.detail.is_none());
    }

    #[test]
    fn sandbox_probe_failure_matches_exact_scratch_markers() {
        for raw in [
            "bwrap: Can't find source path /home/u/scratch/proj",
            "probe path contains scratch but failed for another reason",
        ] {
            assert_eq!(
                sandbox_probe_failure(raw).0,
                "probe_failed",
                "path-like `scratch` must not classify as scratch failure: {raw}"
            );
        }

        for raw in [
            "cannot write scratch space in /tmp",
            "no writable scratch directory is available",
        ] {
            assert_eq!(sandbox_probe_failure(raw).0, "scratch_unwritable", "{raw}");
        }
    }
}
