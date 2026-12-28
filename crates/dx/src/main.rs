//! The `dx` binary: CLI parsing, state, and process entry points.

#[cfg(feature = "headless")]
use std::io::Read;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
#[cfg(feature = "headless")]
use std::sync::Arc;
use std::sync::OnceLock;

#[cfg(feature = "tui")]
use dx_tui::{DriverEnd, Header, TuiConfig, UsageTotals};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;

#[cfg(feature = "headless")]
use crate::cli::RunArgs;
use crate::cli::{
    Cli, Command, CompletionsArgs, ModelsArgs, OutputFormat, SessionExportArg, SessionsArgs,
    SessionsCommand, SessionsDeleteArgs, SessionsExportArgs, SessionsPruneArgs, SessionsShowArgs,
    SkillsArgs, SkillsCommand, SkillsInstallArgs, SkillsUpdateArgs, TrustArgs, TrustCommand,
    UsageArgs,
};
use crate::config::{
    CliOverrides, ConfigPaths, EnvSource, ProjectConfigSnapshot, Settings, resolve,
};

use crate::state::StatePaths;
use crate::trust::ProjectTrust;

#[cfg(feature = "tui")]
use dx_core::question::{Question, QuestionOption, QuestionRequest};

mod cli;
mod config;
mod doctor;
mod exit;
mod login;
mod output;
#[cfg(feature = "tui")]
use dx_session::is_resumable;
#[cfg(any(feature = "tui", feature = "headless"))]
use dx_session::latest_session_for_project;
use dx_session::{
    AuthSources, SENSITIVE_EXPORT_WARNING, SessionExportFormat, SessionId, auth, chatgpt_auth,
    delete_session as delete_saved_session, export_session as export_saved_session, providers,
    prune_sessions as prune_saved_sessions, root, session_rows, skills, state,
    text::{terminal_safe, terminal_safe_line},
    trust,
};
#[cfg(any(feature = "tui", feature = "headless", feature = "telegram"))]
use dx_session::{instructions, runtime};
fn main() -> std::process::ExitCode {
    let cli = cli::parse();

    if let Some(code) = run_early(&cli) {
        return std::process::ExitCode::from(code as u8);
    }

    let paths = match StatePaths::discover(&EnvSource::Process) {
        Ok(paths) => paths,
        Err(error) => {
            print_diagnostic(error);

            return std::process::ExitCode::from(exit::FAILURE as u8);
        }
    };

    init_tracing(
        cli.log.as_deref(),
        cfg!(feature = "tui") && cli.command.is_none(),
        &paths,
    );
    let started = std::time::Instant::now();
    let interface = match &cli.command {
        None => {
            if cfg!(feature = "tui") {
                "tui"
            } else {
                "cli"
            }
        }
        #[cfg(feature = "acp")]
        Some(Command::Acp) => "acp",
        #[cfg(feature = "telegram")]
        Some(Command::Telegram { .. }) => "telegram",
        #[cfg(feature = "headless")]
        Some(Command::Run(_)) => "headless",
        _ => "cli",
    };
    tracing::info!(interface, "dx started");

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("dx: cannot start the async runtime: {error}");

            return std::process::ExitCode::from(exit::FAILURE as u8);
        }
    };

    let code = runtime.block_on(run(cli, &paths));

    // A rotation dispatched before the catalog deadline expired must not be
    // stopped by process exit, but exit may not hang on it either.
    if !runtime.block_on(chatgpt_auth::finish_refreshes()) {
        eprintln!("dx: a credential refresh did not finish before exit");
    }

    tracing::info!(
        interface,
        code,
        elapsed_ms = started.elapsed().as_millis(),
        "dx finished"
    );
    std::process::ExitCode::from(code as u8)
}

async fn run(cli: Cli, paths: &StatePaths) -> i32 {
    if let Some(Command::Login {
        provider,
        url: Some(_),
    }) = &cli.command
        && !matches!(provider, cli::LoginProvider::Litellm)
    {
        eprintln!("dx: --url only applies to `dx login litellm`");

        return exit::USAGE;
    }

    match &cli.command {
        #[cfg(feature = "tui")]
        None => run_tui(&cli, paths).await,
        #[cfg(not(feature = "tui"))]
        None => {
            eprintln!("dx: this build does not include the full-screen interface");
            exit::USAGE
        }
        #[cfg(feature = "acp")]
        Some(Command::Acp) => run_acp(&cli, paths).await,
        #[cfg(feature = "telegram")]
        Some(Command::Telegram { allow_user }) => run_telegram(&cli, paths, allow_user)
            .await
            .unwrap_or_else(|code| code),
        #[cfg(feature = "headless")]
        Some(Command::Run(args)) => run_headless(&cli, args, paths).await,
        Some(Command::Models(args)) => run_models(&cli, args, paths).await,
        Some(Command::Login {
            provider: cli::LoginProvider::Chatgpt,
            ..
        }) => {
            let settings = match settings_for(&cli, CliOverrides::default(), false, paths) {
                Ok(settings) => settings,
                Err(code) => return code,
            };
            chatgpt_cli(Some(&settings.proxy), paths).await
        }
        Some(Command::Logout {
            provider: cli::LoginProvider::Chatgpt,
            ..
        }) => chatgpt_cli(None, paths).await,
        Some(Command::Login {
            provider: cli::LoginProvider::Openrouter,
            ..
        }) => api_key_cli(true, providers::OPENROUTER, paths),
        Some(Command::Logout {
            provider: cli::LoginProvider::Openrouter,
            ..
        }) => api_key_cli(false, providers::OPENROUTER, paths),
        Some(Command::Login {
            provider: cli::LoginProvider::OpencodeGo,
            ..
        }) => api_key_cli(true, providers::OPENCODE_GO, paths),
        Some(Command::Logout {
            provider: cli::LoginProvider::OpencodeGo,
            ..
        }) => api_key_cli(false, providers::OPENCODE_GO, paths),
        Some(Command::Login {
            provider: cli::LoginProvider::Litellm,
            url,
        }) => litellm_cli(url.as_deref(), &cli, paths),
        Some(Command::Logout {
            provider: cli::LoginProvider::Litellm,
            ..
        }) => litellm_logout_cli(paths),
        Some(Command::Sessions(args)) => run_sessions(args, paths),
        Some(Command::Usage(args)) => run_usage(args, paths),
        Some(Command::Skills(args)) => run_skills(&cli, args, paths),
        Some(Command::Trust(args)) => run_trust(args, paths),
        Some(Command::Config(args)) => config::run(&cli, args, paths),
        Some(Command::Doctor(args)) => doctor::run(&cli, args, paths).await,
        Some(Command::Completions(args)) => run_completions(args),
    }
}

/// Handle commands that need no state, runtime, or configuration discovery.
fn run_early(cli: &Cli) -> Option<i32> {
    if cli.version {
        return Some(print_version(cli.verbose));
    }

    if let Some(Command::Completions(args)) = &cli.command {
        return Some(run_completions(args));
    }

    None
}

fn print_version(verbose: bool) -> i32 {
    match write_stdout(&version_text(verbose)) {
        Ok(()) => exit::SUCCESS,
        Err(error) => {
            eprintln!("dx: cannot write output: {error}");

            exit::FAILURE
        }
    }
}

fn version_text(verbose: bool) -> String {
    use std::fmt::Write as _;

    let mut text = format!("dx {}\n", env!("CARGO_PKG_VERSION"));

    if !verbose {
        return text;
    }

    let _ = writeln!(text, "revision: {}", env!("DX_EMBEDDED_REVISION"));
    let _ = writeln!(
        text,
        "architecture: {}-{}",
        std::env::consts::ARCH,
        std::env::consts::OS
    );
    let _ = writeln!(text, "worker: {}", worker_status_label());
    let _ = writeln!(text, "sandbox: {}", sandbox_status_label());

    text
}

/// Match the companion worker checks used by codemode preflight without
/// launching it or touching configuration and session state.
fn worker_status_label() -> String {
    use dx_session::CodemodePreflightError;

    match dx_session::codemode_worker_status() {
        Ok(path) => format!("available ({})", terminal_safe_path(&path)),
        Err(CodemodePreflightError::WorkerMissing { path }) => {
            format!("missing ({})", terminal_safe_path(&path))
        }
        Err(CodemodePreflightError::WorkerInvalid { path, reason }) => {
            format!("unusable ({}: {reason})", terminal_safe_path(&path))
        }
        Err(CodemodePreflightError::Launch { detail }) => {
            format!("unavailable ({detail})")
        }
        Err(_) => "unavailable".to_owned(),
    }
}

fn print_diagnostic(message: impl std::fmt::Display) {
    eprintln!("dx: {}", terminal_safe_line(&message.to_string()));
}

fn terminal_safe_path(path: &std::path::Path) -> String {
    terminal_safe_line(&path.display().to_string())
}

fn sandbox_status_label() -> &'static str {
    if std::env::var("DX_SANDBOX").is_ok_and(|value| value.eq_ignore_ascii_case("disabled")) {
        "disabled (DX_SANDBOX=disabled)"
    } else if dx_session::sandbox_available() {
        "available"
    } else {
        "unavailable"
    }
}

fn run_completions(args: &CompletionsArgs) -> i32 {
    let script = crate::cli::render_completions(args.shell);

    match write_stdout(&script) {
        Ok(()) => exit::SUCCESS,
        Err(error) => {
            eprintln!("dx: cannot write output: {error}");

            exit::FAILURE
        }
    }
}

async fn chatgpt_cli(proxy: Option<&dx_http::ProxyPolicy>, paths: &StatePaths) -> i32 {
    let path = auth::path(paths);
    let result = if let Some(proxy) = proxy {
        login::terminal_login(path, proxy).await
    } else {
        chatgpt_auth::logout(&path).await
    };
    match result {
        Ok(()) => {
            if proxy.is_some() {
                println!("{}", chatgpt_auth::CONNECTED);
            } else {
                println!("{}", chatgpt_auth::SIGNED_OUT);
            }
            exit::SUCCESS
        }
        Err(error) => {
            eprintln!("dx: {error}");
            exit::FAILURE
        }
    }
}

/// Save or forget one provider's API key from the command line.
///
/// Saving reads the key from a masked terminal prompt, or from one line of
/// stdin when stdin is not a terminal; the environment variable still wins, so
/// login says so instead of pretending it took effect. Logout only removes the
/// saved key.
fn api_key_cli(login: bool, provider: &'static str, paths: &StatePaths) -> i32 {
    let path = auth::path(paths);
    let label = providers::Route::from_id(provider).map_or(provider, providers::Route::label);
    let outcome = if login {
        login::masked_api_key(provider)
            .and_then(|key| {
                let key = auth::validate_api_key(key.expose())?;

                auth::save(&path, provider, key)
            })
            .map(Some)
    } else {
        auth::remove(&path, provider).map(|()| None)
    };

    match outcome {
        Ok(saved) => {
            match saved {
                Some(()) => println!("Saved the {label} API key as {provider}."),
                None => println!("Forgot the saved {provider} API key."),
            }

            if let Some((variable, _)) = auth::environment_credential(provider) {
                println!(
                    "{variable} is set, so {provider} stays connected through the environment."
                );
            }

            exit::SUCCESS
        }
        Err(error) => {
            eprintln!("dx: {error}");

            exit::FAILURE
        }
    }
}

/// Save or forget the LiteLLM gateway URL and API key from the command line.
///
/// The prompt shows the effective URL as a hint and a blank answer keeps it
/// without storing a new one. `--url` skips the prompt and saves the normalized
/// URL beside the key. Logout removes both the saved key and URL.
fn litellm_cli(url: Option<&str>, cli: &Cli, paths: &StatePaths) -> i32 {
    let settings = match settings_for(cli, CliOverrides::default(), false, paths) {
        Ok(settings) => settings,
        Err(code) => return code,
    };
    let path = auth::path(paths);
    let env_url = settings.litellm_base_url_env.as_deref();
    let env_key = settings
        .litellm_api_key
        .as_ref()
        .map(dx_core::Secret::expose);

    // The URL prompt's hint is the effective URL under the current auth.json.
    // A replacement `--url` skips it: the saved URL may be the very value that
    // is being repaired, so resolving it would abort before the new one is
    // considered.
    let current = match url {
        Some(_) => String::new(),
        None => match auth::resolve_litellm_credentials(
            paths,
            None,
            env_url,
            &settings.litellm_base_url_config,
        ) {
            Ok(credentials) => credentials.url,
            Err(error) => {
                eprintln!("dx: {error}");

                return exit::FAILURE;
            }
        },
    };

    let committed = match login::litellm_login(&path, url, &current) {
        Ok(committed) => committed,
        Err(error) => {
            eprintln!("dx: {error}");

            return exit::FAILURE;
        }
    };
    // The committed pair comes back from the save lock, so no reader can
    // observe a key and URL from different revisions.
    let credentials = match auth::effective_litellm_credentials(
        committed,
        env_key,
        env_url,
        &settings.litellm_base_url_config,
    ) {
        Ok(credentials) => credentials,
        Err(error) => {
            eprintln!("dx: {error}");

            return exit::FAILURE;
        }
    };

    println!(
        "Saved the LiteLLM API key as litellm (endpoint {}).",
        credentials.url
    );

    if let Some((variable, _)) = auth::environment_credential(providers::LITELLM) {
        println!("{variable} is set, so litellm stays connected through the environment.");
    }

    if credentials.url_from_env
        && credentials
            .stored_url
            .as_deref()
            .is_some_and(|saved| saved != credentials.url)
    {
        println!(
            "LITELLM_BASE_URL is set, so litellm uses {} instead of the saved URL.",
            credentials.url
        );
    }

    exit::SUCCESS
}

fn litellm_logout_cli(paths: &StatePaths) -> i32 {
    let path = auth::path(paths);

    match auth::remove(&path, providers::LITELLM) {
        Ok(()) => {
            println!("Forgot the saved litellm API key and gateway URL.");

            if let Some((variable, _)) = auth::environment_credential(providers::LITELLM) {
                println!("{variable} is set, so litellm stays connected through the environment.");
            }

            exit::SUCCESS
        }
        Err(error) => {
            eprintln!("dx: {error}");

            exit::FAILURE
        }
    }
}

fn init_tracing(level: Option<&str>, full_screen: bool, paths: &StatePaths) {
    // The full-screen interface logs to a private file; other commands keep
    // stderr to concise user errors unless diagnostics are requested.
    let default = if full_screen { "warn" } else { "error" };
    let filter = match level {
        Some(level) => EnvFilter::try_new(level).unwrap_or_else(|_| EnvFilter::new(default)),
        None => EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default)),
    };

    if full_screen {
        let path = paths.root.join("logs").join("dx.log");

        install_diagnostics(DashboardLog::new(path), filter, Some(false));
    } else {
        let ansi = std::io::stderr().is_terminal()
            && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty());

        install_diagnostics(std::io::stderr, filter, Some(ansi));
    }
}

fn install_diagnostics<W>(writer: W, filter: EnvFilter, ansi: Option<bool>)
where
    W: for<'writer> MakeWriter<'writer> + Send + Sync + 'static,
{
    use tracing_subscriber::prelude::*;

    // Dependency trace events may contain wire data, URLs and headers.
    let local = tracing_subscriber::filter::filter_fn(|meta| {
        let target = meta.target().split("::").next().unwrap_or_default();
        target == "dx" || target.starts_with("dx_")
    });
    let builder = tracing_subscriber::fmt::layer()
        .with_writer(writer)
        .with_target(false);
    let builder = match ansi {
        Some(ansi) => builder.with_ansi(ansi),
        None => builder,
    };

    let _ = tracing_subscriber::registry()
        .with(local)
        .with(filter)
        .with(builder)
        .try_init();
}

/// Diagnostic sink for the full-screen interface.
///
/// While the dashboard owns the terminal, stderr is the screen: a log record
/// would land where the cursor sits, usually the composer. Records go to a
/// private state-directory file instead, and the file is created only when
/// something is actually logged, so an untouched run leaves nothing behind.
struct DashboardLog {
    path: PathBuf,
    file: OnceLock<Option<std::fs::File>>,
}

impl DashboardLog {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            file: OnceLock::new(),
        }
    }
}

impl<'writer> MakeWriter<'writer> for DashboardLog {
    type Writer = DashboardLogWriter<'writer>;

    fn make_writer(&'writer self) -> Self::Writer {
        match self
            .file
            .get_or_init(|| crate::state::open_private_append(&self.path).ok())
        {
            Some(file) => DashboardLogWriter::File(file),
            None => DashboardLogWriter::Discard,
        }
    }
}

/// One record's destination, or a silent fallback when the file cannot open.
enum DashboardLogWriter<'writer> {
    File(&'writer std::fs::File),
    Discard,
}

impl std::io::Write for DashboardLogWriter<'_> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::File(file) => std::io::Write::write(file, buffer),
            Self::Discard => Ok(buffer.len()),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::File(file) => std::io::Write::flush(file),
            Self::Discard => Ok(()),
        }
    }
}

/// Everything needed to resolve settings, discovered once per run.
struct Startup {
    launch_dir: PathBuf,
    root: root::RootInfo,
    config: ConfigPaths,
    snapshot: ProjectConfigSnapshot,
}

impl Startup {
    fn discover(cli: &Cli) -> Result<Self, i32> {
        let (launch_dir, root) = discover_root()?;
        let config = ConfigPaths::discover(&root.path, cli.config.clone(), &EnvSource::Process);

        let snapshot = ProjectConfigSnapshot::load(&config.project).map_err(|error| {
            print_diagnostic(error);
            exit::USAGE
        })?;

        Ok(Self {
            launch_dir,
            root,
            config,
            snapshot,
        })
    }

    fn resolve(
        &self,
        overrides: CliOverrides,
        require_model: bool,
        project: ProjectTrust,
    ) -> Result<Settings, i32> {
        let env = EnvSource::Process;
        let settings = resolve(
            self.root.clone(),
            self.launch_dir.clone(),
            &self.config,
            &overrides,
            &env,
            require_model,
            (&self.snapshot, project),
        )
        .map_err(|error| {
            print_diagnostic(error);
            exit::USAGE
        })?;

        for warning in &settings.warnings {
            eprintln!("dx: warning: {}", terminal_safe_line(warning));
        }

        tracing::debug!(target: "dx::config", sources = settings.config_sources.len(), "loaded configuration");

        Ok(settings)
    }
}

fn discover_root() -> Result<(PathBuf, root::RootInfo), i32> {
    let launch_dir = std::env::current_dir().map_err(|error| {
        eprintln!("dx: cannot determine the current directory: {error}");
        exit::FAILURE
    })?;
    let root = root::discover(&launch_dir).map_err(|error| {
        print_diagnostic(error);
        exit::FAILURE
    })?;

    Ok((launch_dir, root))
}

/// Resolve settings shared by every command.
fn settings_for(
    cli: &Cli,
    overrides: CliOverrides,
    require_model: bool,
    paths: &StatePaths,
) -> Result<Settings, i32> {
    let startup = Startup::discover(cli)?;
    let project = if cli.trust_project {
        ProjectTrust::Trusted
    } else {
        stored_trust(&startup, paths)
    };

    startup.resolve(overrides, require_model, project)
}

#[cfg(any(feature = "tui", feature = "headless", feature = "telegram"))]
fn startup_instructions(settings: &Settings) -> Result<instructions::Instructions, i32> {
    let snapshot = instructions::load(
        &settings.root.path,
        &settings.launch_dir,
        &EnvSource::Process,
    )
    .map_err(|error| {
        print_diagnostic(error);

        exit::FAILURE
    })?;

    for warning in &snapshot.warnings {
        tracing::warn!(target: "dx::instructions", "instruction loading warning");
        eprintln!("dx: warning: {}", terminal_safe_line(warning));
    }

    Ok(snapshot)
}

/// The trust decision recorded for this project, if it is still current.
///
/// A malformed trust file is a startup error rather than a silent "untrusted":
/// the user made decisions that are now unreadable, and asking again without
/// saying why would hide a real problem. Headless runs surface it as a warning
/// and continue, because a CI script must not block on a prompt.
fn stored_trust(startup: &Startup, paths: &StatePaths) -> ProjectTrust {
    match trust::state(paths, &startup.root.path, startup.snapshot.hash()) {
        Ok(trust::TrustState::Trusted) => ProjectTrust::Trusted,
        Ok(_) => ProjectTrust::Restricted,
        Err(error) => {
            print_diagnostic(format_args!(
                "warning: {error}; project configuration is restricted"
            ));

            ProjectTrust::Restricted
        }
    }
}

/// Apply stored credentials to the resolved settings, reporting failures as a
/// startup diagnostic.
fn apply_auth(settings: &mut Settings, paths: &StatePaths) -> Result<AuthSources, i32> {
    apply_auth_detailed(settings, paths).map(|applied| applied.sources)
}

fn apply_auth_detailed(
    settings: &mut Settings,
    paths: &StatePaths,
) -> Result<auth::AppliedAuth, i32> {
    auth::apply_auth(settings, paths).map_err(|error| {
        print_diagnostic(error);
        exit::FAILURE
    })
}

#[cfg(feature = "telegram")]
async fn run_telegram(
    cli: &Cli,
    paths: &StatePaths,
    allowed: &[std::num::NonZeroU64],
) -> Result<i32, i32> {
    if cli.resume.is_some() || cli.continue_session {
        eprintln!("dx: telegram cannot resume sessions");
        return Err(exit::USAGE);
    }

    let mut settings = settings_for(
        cli,
        CliOverrides {
            model: cli.model.clone(),
            mode: cli.mode.map(Into::into),
            max_steps: None,
        },
        false,
        paths,
    )?;
    let users = if allowed.is_empty() {
        &settings.telegram_users
    } else {
        allowed
    };
    let users = users
        .iter()
        .map(|id| id.get())
        .collect::<std::collections::HashSet<_>>();
    if users.is_empty() {
        eprintln!("dx: set telegram.allowed_user_ids or pass --allow-user");
        return Err(exit::USAGE);
    }
    let token = std::env::var("DX_TELEGRAM_BOT_TOKEN").unwrap_or_default();
    if !dx_telegram::valid_token(&token) {
        eprintln!("dx: set a valid DX_TELEGRAM_BOT_TOKEN");
        return Err(exit::USAGE);
    }

    let instructions = startup_instructions(&settings)?;
    let auth_sources = apply_auth(&mut settings, paths)?;
    let paths = paths.clone();
    let explicit_mode = cli.mode.is_some();
    let options = move || runtime::OpenOptions {
        paths: paths.clone(),
        target: runtime::OpenTarget::New { lazy: true },
        explicit_model: settings.model.is_some(),
        explicit_mode,
        remember_model: false,
        settings: settings.clone(),
        capabilities: runtime::Capabilities {
            idle_wake: runtime::IdleWake::Automatic,
            ..Default::default()
        },
        services: runtime::Services {
            auth_sources,
            instructions: instructions.clone(),
            catalog: None,
        },
    };
    Ok(dx_telegram::run(token, users, options).await)
}

#[cfg(feature = "acp")]
async fn run_acp(cli: &Cli, paths: &StatePaths) -> i32 {
    let options = dx_acp::AcpOptions {
        paths: paths.clone(),
        config: cli.config.clone(),
        model: cli.model.clone(),
        mode: cli.mode.map(Into::into),
        trust_project: cli.trust_project,
    };

    match dx_acp::run(options).await {
        Ok(()) => exit::SUCCESS,
        Err(error) => {
            eprintln!("dx: {error}");

            exit::FAILURE
        }
    }
}

#[cfg(feature = "tui")]
async fn run_tui(cli: &Cli, paths: &StatePaths) -> i32 {
    if !std::io::stdout().is_terminal() {
        let hint = if cfg!(feature = "headless") {
            "; use `dx run` for headless execution"
        } else {
            ""
        };
        eprintln!("dx: the full-screen interface needs a terminal{hint}");

        return exit::FAILURE;
    }

    // The trust decision has to be made before settings are resolved for real,
    // because it decides whether the project layer applies in full.
    let startup = match Startup::discover(cli) {
        Ok(startup) => startup,
        Err(code) => return code,
    };
    let bridge_start = dx_tui::bridge();
    let mut settings = match trust_gate(cli, &startup, paths).await {
        Ok(settings) => settings,
        Err(code) => return code,
    };

    let instructions = match startup_instructions(&settings) {
        Ok(instructions) => instructions,
        Err(code) => return code,
    };

    let auth_sources = match apply_auth(&mut settings, paths) {
        Ok(source) => source,
        Err(code) => return code,
    };
    let max_image_encoded_bytes = settings.max_image_encoded_bytes;
    let explicit_target = match explicit_session_target(cli, &startup.root.path, paths) {
        Ok(target) => target,
        Err(code) => return code,
    };
    let target = match explicit_target {
        Some(id) => runtime::OpenTarget::Resume(id),
        None => runtime::OpenTarget::New { lazy: true },
    };
    // Guided onboarding only appears for an unconfigured interactive launch.
    // Resuming a session never interrupts it; configured installs and scripts
    // skip it.
    let start_onboarding = std::io::stdin().is_terminal()
        && dx_session::onboarding::should_offer(
            paths,
            settings.model.as_deref(),
            &auth_sources,
            matches!(&target, runtime::OpenTarget::Resume(_)),
        );
    // A configured model (--model, DX_MODEL or provider.model) outranks a
    // resumed session's saved pin and the remembered last model. The global
    // `--model` flag is merged into `settings.model` by `trust_gate`.
    let explicit_model = cli.model.is_some() || settings.model.is_some();
    let options = runtime::OpenOptions {
        settings: settings.clone(),
        paths: paths.clone(),
        target,
        explicit_model,
        explicit_mode: cli.mode.is_some(),
        remember_model: true,
        capabilities: runtime::Capabilities {
            questions: Some(bridge_start.0.question_router.clone()),
            idle_wake: runtime::IdleWake::Automatic,
            resume: runtime::ResumeRestrictions::default(),
        },
        services: runtime::Services {
            auth_sources,
            catalog: None,
            instructions,
        },
    };
    let (handle, events) = match runtime::open(options).await {
        Ok(opened) => opened,
        Err(error) => {
            eprintln!("dx: {error}");

            return exit::FAILURE;
        }
    };

    for warning in handle.warnings() {
        eprintln!("dx: warning: {}", terminal_safe_line(warning));
    }

    if !dx_session::sandbox_available() {
        eprintln!(
            "dx: warning: the planning sandbox is unavailable; plan-mode shell commands will fail \
             closed"
        );
    }

    // The TUI may switch sessions after startup; the watch follows the active id.
    let context_watch = handle.watch_context();
    let info = handle.startup_info().clone();
    let header = Header {
        model: info.model.clone(),
        mode: info.mode,
        session_id: info.session_id.clone(),
        project_root: info.project_root.clone(),
        launch_dir: settings.launch_dir.clone(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        branch: root::branch(&settings.launch_dir),
    };
    let usage = UsageTotals::from_records(&info.usage);
    let (bridge, endpoints) = bridge_start;
    let adapter = dx_tui::spawn_session(handle, events, endpoints, max_image_encoded_bytes);
    let (driver_end_tx, driver_end_rx) = tokio::sync::oneshot::channel();
    let driver_watch = tokio::spawn(async move {
        let result = adapter.await;
        let end = match &result {
            Ok(_) => DriverEnd::Finished,
            Err(error) => DriverEnd::Panicked(error.to_string()),
        };
        let _ = driver_end_tx.send(end);
        result
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())
    });

    let result = dx_tui::run_tui(
        TuiConfig {
            header,
            usage,
            show_reasoning: settings.show_reasoning,
            reasoning_effort: info.reasoning_effort,
            models: Vec::new(),
            mouse: settings.mouse,
            start_onboarding,
            notifications: settings.notifications,
            notify_command: settings.notify_command.clone(),
        },
        bridge,
        driver_end_rx,
    )
    .await;

    // Let the session owner finish its shutdown before the process exits; the
    // interface returning normally sends it `Quit`.
    let should_hint = matches!(&result, Ok(()) | Err(dx_tui::TuiError::Terminated(_)));
    let shutdown = driver_watch
        .await
        .unwrap_or_else(|error| Err(error.to_string()));
    if let Err(error) = shutdown {
        eprintln!("dx: session failed: {error}");
        if result.is_ok() {
            return exit::FAILURE;
        }
    }

    let code = match result {
        Ok(()) => exit::SUCCESS,
        Err(dx_tui::TuiError::Terminated(code)) => code,
        Err(error) => {
            eprintln!("dx: terminal interface failed: {error}");

            exit::FAILURE
        }
    };
    let active_session_id = context_watch
        .borrow()
        .value
        .session_id
        .clone()
        .unwrap_or_else(|| info.session_id.clone());
    if should_hint
        && let Ok(id) = SessionId::parse(&active_session_id)
        && is_resumable(paths, &id)
    {
        println!("To resume this session: dx --resume {id}");
    }

    code
}

#[cfg(feature = "headless")]
async fn run_headless(cli: &Cli, args: &RunArgs, paths: &StatePaths) -> i32 {
    match headless_inputs(cli, args, paths) {
        Ok((options, input)) => dx_headless::run(options, input).await,
        Err(code) => code,
    }
}

/// Resolve the settings, instructions, skills, prompt, and target a headless run
/// needs. Refuse `/swarm` before opening a journal. The session validates
/// attachment contents later, when it stores them.
#[cfg(feature = "headless")]
fn headless_inputs(
    cli: &Cli,
    args: &RunArgs,
    paths: &StatePaths,
) -> Result<(runtime::OpenOptions, dx_headless::RunInput), i32> {
    let prompt = read_prompt(args.prompt.as_deref()).map_err(|message| {
        eprintln!("dx: {message}");

        exit::USAGE
    })?;

    if let Some(guidance) = dx_headless::swarm_command_guidance(&prompt) {
        eprintln!("dx: {guidance}");

        return Err(exit::USAGE);
    }

    let overrides = CliOverrides {
        model: cli.model.clone(),
        max_steps: args.max_steps,
        mode: cli.mode.map(Into::into),
    };
    let mut settings = settings_for(cli, overrides, false, paths)?;

    let instructions = startup_instructions(&settings)?;

    let auth_sources = apply_auth(&mut settings, paths)?;

    // Resolve every requested skill before creating a journal or contacting the
    // provider, so a typo leaves no partial session behind.
    let catalog = Arc::new(skills::SkillCatalog::discover(&settings.skill_roots));

    for warning in catalog.warnings() {
        eprintln!("dx: warning: {}", terminal_safe_line(warning));
    }

    for name in &args.skill {
        catalog.load(name).map_err(|message| {
            eprintln!("dx: {message}");

            exit::USAGE
        })?;
    }

    let explicit_target = explicit_session_target(cli, &settings.root.path, paths)?;

    // A new headless run needs an explicit or configured model. A resume or
    // `--continue` may fall back to the session's saved pin inside
    // `prepare_journal`, but never to the TUI's remembered-model file.
    if explicit_target.is_none()
        && let Err(error) = settings.require_model()
    {
        eprintln!("dx: {error}");

        return Err(exit::USAGE);
    }

    let target = match explicit_target {
        Some(id) => runtime::OpenTarget::Resume(id),
        None => runtime::OpenTarget::New { lazy: true },
    };

    // Any configured model (--model, DX_MODEL or provider.model) outranks a
    // resumed session's saved pin. Headless runs never read the remembered
    // model file.
    let explicit_model = cli.model.is_some() || settings.model.is_some();

    Ok((
        runtime::OpenOptions {
            settings,
            paths: paths.clone(),
            target,
            explicit_model,
            explicit_mode: cli.mode.is_some(),
            remember_model: false,
            capabilities: runtime::Capabilities::default(),
            services: runtime::Services {
                auth_sources,
                instructions,
                catalog: Some(catalog),
            },
        },
        dx_headless::RunInput {
            prompt,
            skills: args.skill.clone(),
            attachments: args.attach.clone(),
            format: match args.format {
                OutputFormat::Json => dx_headless::OutputFormat::Json,
                OutputFormat::Text => dx_headless::OutputFormat::Text,
            },
        },
    ))
}

/// Write the complete command output to stdout and flush it fallibly.
pub(crate) fn write_stdout(text: &str) -> std::io::Result<()> {
    let mut stdout = std::io::stdout().lock();

    stdout.write_all(text.as_bytes())?;
    stdout.flush()
}

fn finish_stdout(text: &str) -> i32 {
    if let Err(error) = write_stdout(text) {
        eprintln!("dx: cannot write output: {error}");

        return exit::FAILURE;
    }

    exit::SUCCESS
}

async fn run_models(cli: &Cli, args: &ModelsArgs, paths: &StatePaths) -> i32 {
    let mut settings = match settings_for(cli, CliOverrides::default(), false, paths) {
        Ok(settings) => settings,
        Err(code) => return code,
    };

    if let Err(code) = apply_auth(&mut settings, paths) {
        return code;
    }

    let routing = match providers::RoutingProvider::new(&settings) {
        Ok(routing) => routing,
        Err(error) => {
            eprintln!("dx: {error}");

            return exit::FAILURE;
        }
    };

    if !routing.has_credentials() {
        eprintln!("dx: {}", dx_core::ProviderError::MissingCredentials);

        return exit::FAILURE;
    }

    let cached = routing.cached_catalog().await;
    let catalog = routing
        .refresh(
            cached,
            tokio::time::Instant::now() + settings.catalog_timeout,
        )
        .await;

    // A provider whose catalog failed is reported, but the other one's models
    // remain usable, so this is not fatal unless nothing at all came back.
    if catalog.models.is_empty() {
        if catalog.warnings.is_empty() {
            eprintln!("dx: the model catalog is empty");
        } else {
            for warning in &catalog.warnings {
                eprintln!("dx: {warning}");
            }
        }

        return exit::FAILURE;
    }

    for warning in &catalog.warnings {
        eprintln!("dx: warning: {warning}");
    }

    report_provider_warning(&routing);

    let models = catalog.models;

    let text = if args.json {
        let payload = models
            .iter()
            .map(|model| {
                serde_json::json!({
                    "id": model.id,
                    "pin": catalog_model_pin(model),
                    "provider": model.provider,
                    "name": model.name,
                    "context_length": model.context_length,
                    "max_output_tokens": model.max_output_tokens,
                    "supports_images": model.supports_images,
                    "supports_reasoning": model.supports_reasoning,
                    // The levels this model offers, so a script can pick one
                    // instead of filtering a fixed menu. The precedence is the
                    // same one the picker uses: catalog row, then the derived
                    // default, then any configured per-model map.
                    "reasoning_levels": dx_session::model_select::reasoning_profile(
                        std::slice::from_ref(model),
                        &settings.reasoning_models,
                        &model.id,
                    )
                    .levels(),
                    "prompt_price": model.prompt_price,
                    "completion_price": model.completion_price,
                })
            })
            .collect::<Vec<_>>();

        match serde_json::to_string_pretty(&payload) {
            Ok(mut text) => {
                text.push('\n');
                text
            }
            Err(error) => {
                eprintln!("dx: cannot serialize the model list: {error}");

                return exit::FAILURE;
            }
        }
    } else {
        render_model_table(&models)
    };

    finish_stdout(&text)
}

fn catalog_model_pin(model: &dx_core::ModelInfo) -> String {
    format!(
        "{}:{}",
        model.provider.as_deref().unwrap_or_default(),
        model.id
    )
}

/// Render the merged catalog with copyable billing pins and provider labels.
fn render_model_table(models: &[dx_core::ModelInfo]) -> String {
    use std::fmt::Write as _;

    let header = ["PIN", "PROVIDER", "NAME"];
    let mut widths = [header[0].len(), header[1].len(), header[2].len()];
    let rows = models
        .iter()
        .map(|model| {
            [
                terminal_safe_line(&catalog_model_pin(model)),
                terminal_safe_line(match model.provider.as_deref() {
                    Some("chatgpt") => "ChatGPT (subscription)",
                    Some(provider) => dx_core::route::display_name(provider),
                    None => "-",
                }),
                model
                    .name
                    .as_deref()
                    .map(terminal_safe_line)
                    .unwrap_or_default(),
            ]
        })
        .collect::<Vec<_>>();

    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row.iter()) {
            *width = (*width).max(cell.chars().count());
        }
    }

    let mut out = String::new();

    let _ = writeln!(
        out,
        "{:<id$}  {:<provider$}  NAME",
        header[0],
        header[1],
        id = widths[0],
        provider = widths[1]
    );

    for row in &rows {
        if row[2].is_empty() {
            let _ = writeln!(
                out,
                "{:<id$}  {:<provider$}",
                row[0],
                row[1],
                id = widths[0],
                provider = widths[1]
            );
        } else {
            let _ = writeln!(
                out,
                "{:<id$}  {:<provider$}  {}",
                row[0],
                row[1],
                row[2],
                id = widths[0],
                provider = widths[1]
            );
        }
    }

    out
}

/// Say which provider a run without one of the keys will not reach.
///
/// Absent credentials are not an error while the other provider works, but the
/// omission is worth one line: the user may not know half the catalog is
/// missing.
fn report_provider_warning(routing: &providers::RoutingProvider) {
    for (route, variable) in [
        (providers::Route::Litellm, "LITELLM_API_KEY"),
        (providers::Route::OpenRouter, "OPENROUTER_API_KEY"),
        (providers::Route::OpencodeGo, "OPENCODE_GO_API_KEY"),
    ] {
        if !routing.provider_authenticated(route) {
            eprintln!(
                "dx: warning: no {variable}; models from {} are not listed",
                route.id()
            );
        }
    }
}

#[cfg(any(feature = "tui", feature = "headless"))]
fn explicit_session_target(
    cli: &Cli,
    project_root: &std::path::Path,
    paths: &StatePaths,
) -> Result<Option<SessionId>, i32> {
    if let Some(raw) = &cli.resume {
        return SessionId::parse(raw).map(Some).map_err(|error| {
            eprintln!("dx: {error}");

            exit::USAGE
        });
    }

    if cli.continue_session {
        return match latest_session_for_project(paths, project_root) {
            Some(id) => Ok(Some(id)),
            None => {
                eprintln!(
                    "dx: no saved sessions to continue for {}",
                    terminal_safe_line(&project_root.display().to_string())
                );

                Err(exit::FAILURE)
            }
        };
    }

    Ok(None)
}

fn parse_session_id(raw: &str) -> Result<SessionId, i32> {
    SessionId::parse(raw).map_err(|error| {
        eprintln!("dx: {error}");

        exit::USAGE
    })
}

fn run_sessions(args: &SessionsArgs, paths: &StatePaths) -> i32 {
    match &args.command {
        None => list_sessions(args.json, paths),
        Some(SessionsCommand::Show(show)) => show_session(show, args.json, paths),
        Some(SessionsCommand::Export(export)) => export_session(export, args.json, paths),
        Some(SessionsCommand::Delete(delete)) => delete_session(delete, paths),
        Some(SessionsCommand::Prune(prune)) => prune_sessions(prune, paths),
    }
}

fn list_sessions(json: bool, paths: &StatePaths) -> i32 {
    let (rows, warnings) = match session_rows(paths) {
        Ok(listing) => listing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if json {
                return finish_stdout("[]\n");
            }

            return exit::SUCCESS;
        }
        Err(error) => {
            eprintln!("dx: cannot list sessions: {error}");

            return exit::FAILURE;
        }
    };

    for warning in &warnings {
        eprintln!("dx: warning: {warning}");
    }

    let text = if json {
        let payload = rows
            .iter()
            .map(|row| {
                serde_json::json!({
                    "id": row.id.as_str(),
                    "created_at": row.created_at,
                    "last_message_at": row.last_message_at,
                    "project_root": row.project_root.display().to_string(),
                    "model": row.model,
                    "mode": row.mode,
                    "messages": row.messages,
                    "records": row.records,
                    "title": row.title,
                })
            })
            .collect::<Vec<_>>();

        match serde_json::to_string_pretty(&payload) {
            Ok(mut text) => {
                text.push('\n');
                text
            }
            Err(error) => {
                eprintln!("dx: cannot serialize sessions: {error}");

                return exit::FAILURE;
            }
        }
    } else {
        let mut table =
            vec![["ID", "LAST", "MESSAGES", "MODE", "MODEL", "ROOT", "TITLE"].map(String::from)];
        table.extend(rows.iter().map(|row| {
            [
                terminal_safe_line(&row.id.to_string()),
                row.last_message_at.to_string(),
                row.messages.to_string(),
                row.mode.label().to_owned(),
                terminal_safe_line(row.model.as_deref().unwrap_or("-")),
                terminal_safe_line(&row.project_root.display().to_string()),
                terminal_safe_line(&row.title),
            ]
        }));
        if std::io::stdout().is_terminal() {
            crate::output::aligned_rows(&table, ["  "; 7])
        } else {
            table.iter().map(|row| row.join("\t") + "\n").collect()
        }
    };

    finish_stdout(&text)
}

fn show_session(args: &SessionsShowArgs, json: bool, paths: &StatePaths) -> i32 {
    let id = match parse_session_id(&args.id) {
        Ok(id) => id,
        Err(code) => return code,
    };
    let format = if json {
        SessionExportFormat::Json
    } else {
        SessionExportFormat::Markdown
    };

    match export_saved_session(paths, &id, format) {
        Ok(text) => {
            eprintln!("dx: warning: {SENSITIVE_EXPORT_WARNING}");
            let text = if json { text } else { terminal_safe(&text) };
            finish_stdout(&text)
        }
        Err(error) => {
            eprintln!("dx: {error}");

            exit::FAILURE
        }
    }
}

fn export_session(args: &SessionsExportArgs, json: bool, paths: &StatePaths) -> i32 {
    let id = match parse_session_id(&args.id) {
        Ok(id) => id,
        Err(code) => return code,
    };
    let format = match args.format {
        Some(SessionExportArg::Markdown) => SessionExportFormat::Markdown,
        Some(SessionExportArg::Json) => SessionExportFormat::Json,
        None if json => SessionExportFormat::Json,
        None => SessionExportFormat::Markdown,
    };

    match export_saved_session(paths, &id, format) {
        Ok(text) => {
            eprintln!("dx: warning: {SENSITIVE_EXPORT_WARNING}");
            finish_stdout(&text)
        }
        Err(error) => {
            eprintln!("dx: {error}");

            exit::FAILURE
        }
    }
}

fn confirm_destructive(prompt: &str) -> Result<bool, String> {
    if !std::io::stdin().is_terminal() {
        return Err(
            "refusing to continue without confirmation; pass --yes when stdin is not a terminal"
                .to_owned(),
        );
    }

    eprint!("{prompt}");
    std::io::stderr()
        .flush()
        .map_err(|error| format!("cannot write confirmation prompt: {error}"))?;

    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .map_err(|error| format!("cannot read confirmation: {error}"))?;

    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

fn delete_session(args: &SessionsDeleteArgs, paths: &StatePaths) -> i32 {
    let id = match parse_session_id(&args.id) {
        Ok(id) => id,
        Err(code) => return code,
    };

    if !args.yes {
        match confirm_destructive(&format!("Delete session {id}? [y/N] ")) {
            Ok(true) => {}
            Ok(false) => {
                println!("cancelled");

                return exit::SUCCESS;
            }
            Err(message) => {
                eprintln!("dx: {message}");

                return exit::FAILURE;
            }
        }
    }

    match delete_saved_session(paths, &id) {
        Ok(()) => {
            println!("deleted session {id}");

            exit::SUCCESS
        }
        Err(error) => {
            eprintln!("dx: {error}");

            exit::FAILURE
        }
    }
}

fn prune_sessions(args: &SessionsPruneArgs, paths: &StatePaths) -> i32 {
    if !args.yes {
        match confirm_destructive(&format!(
            "Delete saved sessions older than {} days? [y/N] ",
            args.older_than
        )) {
            Ok(true) => {}
            Ok(false) => {
                println!("cancelled");

                return exit::SUCCESS;
            }
            Err(message) => {
                eprintln!("dx: {message}");

                return exit::FAILURE;
            }
        }
    }

    let cutoff =
        dx_session::state::unix_seconds().saturating_sub(args.older_than.saturating_mul(86_400));

    match prune_saved_sessions(paths, cutoff) {
        Ok(report) => {
            for warning in &report.warnings {
                eprintln!("dx: warning: {warning}");
            }
            for id in &report.active {
                eprintln!("dx: warning: skipping active session {id}");
            }
            let count = report.removed.len();
            let suffix = if count == 1 { "" } else { "s" };
            println!("pruned {count} session{suffix}");

            exit::SUCCESS
        }
        Err(error) => {
            eprintln!("dx: cannot prune sessions: {error}");

            exit::FAILURE
        }
    }
}

/// Ask about the project's configuration when it needs a decision, then resolve
/// settings with the outcome.
///
/// The prompt appears only when the project configuration actually asks for
/// authority, so opening an ordinary repository stays silent. Answering is a
/// three-way choice: trust and remember, continue without the project layer for
/// this run, or exit.
#[cfg(feature = "tui")]
async fn trust_gate(cli: &Cli, startup: &Startup, paths: &StatePaths) -> Result<Settings, i32> {
    let overrides = CliOverrides {
        model: cli.model.clone(),
        mode: cli.mode.map(Into::into),
        ..CliOverrides::default()
    };

    // `--trust-project` is a one-run grant and never consults or writes the
    // store, so a script cannot accidentally make it permanent.
    if cli.trust_project {
        return startup.resolve(overrides, false, ProjectTrust::Trusted);
    }

    let hash = startup.snapshot.hash();
    let recorded = match trust::state(paths, &startup.root.path, hash) {
        Ok(state) => state,
        Err(error) => {
            print_diagnostic(format_args!(
                "warning: {error}; project configuration is restricted"
            ));

            trust::TrustState::Absent
        }
    };

    if recorded.is_trusted() {
        return startup.resolve(overrides, false, ProjectTrust::Trusted);
    }

    // Classify what the project actually wants, including restrictions that
    // depend on the merged lower layers. The trust answer decides which
    // settings win, and only those should be validated.
    let mut wanted = startup.snapshot.requires_trust();

    match startup.snapshot.restricted_keys(&startup.config) {
        Ok(restricted) => {
            for key in restricted {
                if !wanted.contains(&key) {
                    wanted.push(key);
                }
            }
        }
        Err(error) => {
            print_diagnostic(error);

            return Err(exit::USAGE);
        }
    }

    if wanted.is_empty() {
        return startup.resolve(overrides, false, ProjectTrust::Restricted);
    }

    let request = trust_request(startup, &wanted, recorded);
    let outcome = dx_tui::ask(request, "Esc restricted").await;

    // Row order matches `trust_request`: trust, continue, exit. A dismissed
    // prompt or an unusable terminal continues restricted, which is the safe
    // default and matches what happens when there is nothing to ask about.
    let answer = match outcome {
        dx_tui::AskOutcome::Chosen(0) => TrustAnswer::Trust,
        dx_tui::AskOutcome::Chosen(2) => TrustAnswer::Exit,
        _ => TrustAnswer::Continue,
    };

    match answer {
        TrustAnswer::Trust => {
            let owned_paths = paths.clone();
            let root = startup.root.path.clone();
            let hash = hash.map(str::to_owned);
            let now = dx_session::state::unix_seconds();
            let saved = tokio::task::spawn_blocking(move || {
                trust::record(&owned_paths, &root, hash.as_deref(), now)
            })
            .await
            .unwrap_or_else(|error| {
                Err(trust::TrustError::Write {
                    path: trust::path(paths),
                    source: std::io::Error::other(error),
                })
            });

            if let Err(error) = saved {
                print_diagnostic(format_args!(
                    "warning: cannot record the trust decision: {error}"
                ));
            }

            startup.resolve(overrides, false, ProjectTrust::Trusted)
        }
        // Report what was ignored, now that the user has chosen to continue.
        TrustAnswer::Continue => startup.resolve(overrides, false, ProjectTrust::Restricted),
        TrustAnswer::Exit => {
            eprintln!("dx: exiting; the project was not trusted");

            Err(exit::SUCCESS)
        }
    }
}

/// What the user chose at the trust prompt.
#[cfg(feature = "tui")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrustAnswer {
    Trust,
    Continue,
    Exit,
}

/// The three-way prompt.
#[cfg(feature = "tui")]
fn trust_request(
    startup: &Startup,
    wanted: &[String],
    recorded: trust::TrustState,
) -> QuestionRequest {
    // The question panel renders the question body, not the header, so the
    // heading has to be part of the text for the user to see it.
    let mut intro = if recorded == trust::TrustState::Changed {
        format!(
            "Trust this project?\nThe configuration of {} has changed since you trusted it, and \
             it now wants to:",
            terminal_safe_path(&startup.root.path)
        )
    } else {
        format!(
            "Trust this project?\n{} wants to:",
            terminal_safe_path(&startup.root.path)
        )
    };

    for key in wanted {
        intro.push_str(&format!("\n  - {key}"));
        if key == "network.proxy" {
            intro.push_str(" (change the network proxy for dx HTTP requests)");
        }
    }

    let option = |label: &str, description: &str| QuestionOption {
        label: label.to_owned(),
        description: description.to_owned(),
        preview: None,
    };

    QuestionRequest {
        questions: vec![Question {
            header: "Trust this project?".to_owned(),
            question: intro,
            options: vec![
                option(
                    "Trust this project",
                    "Apply its configuration and remember this decision",
                ),
                option(
                    "Continue without project configuration",
                    "Ordinary settings still apply; this run only",
                ),
                option("Exit", "Do not start the session"),
            ],
            multi_select: false,
        }],
    }
}

/// Inspect or revoke per-project trust decisions.
///
/// Revoking takes effect on the next run: this process has already resolved its
/// settings, and changing them mid-run would leave the session built from a
/// configuration the user just rejected.
fn run_trust(args: &TrustArgs, paths: &StatePaths) -> i32 {
    match &args.command {
        TrustCommand::List => {
            let projects = match trust::list(paths) {
                Ok(projects) => projects,
                Err(error) => {
                    eprintln!("dx: {error}");

                    return exit::FAILURE;
                }
            };

            if projects.is_empty() {
                println!("no trusted projects");

                return exit::SUCCESS;
            }

            let now = dx_session::state::unix_seconds();
            for (path, entry) in projects {
                let age = crate::output::format_age(entry.trusted_at, now);

                println!("{}\ttrusted {age}", terminal_safe_line(&path));
            }

            exit::SUCCESS
        }
        TrustCommand::Revoke(options) => {
            let root = match &options.path {
                Some(path) => path.clone(),
                None => match discover_root() {
                    Ok((_, root)) => root.path,
                    Err(code) => return code,
                },
            };
            let root_label = terminal_safe_line(&root.display().to_string());

            match trust::revoke(paths, &root) {
                Ok(true) => {
                    println!("revoked trust for {root_label}");

                    exit::SUCCESS
                }
                Ok(false) => {
                    println!("{root_label} was not trusted");

                    exit::SUCCESS
                }
                Err(error) => {
                    eprintln!("dx: {error}");

                    exit::FAILURE
                }
            }
        }
    }
}

fn run_skills(cli: &Cli, args: &SkillsArgs, paths: &StatePaths) -> i32 {
    let settings = match settings_for(cli, CliOverrides::default(), false, paths) {
        Ok(settings) => settings,
        Err(code) => return code,
    };

    match &args.command {
        SkillsCommand::List(options) => {
            let catalog = skills::SkillCatalog::discover(&settings.skill_roots);

            skills_list(&catalog, options.json)
        }
        SkillsCommand::Install(options) => skills_install(&settings, options),
        SkillsCommand::Update(options) => skills_update(&settings, options),
    }
}

fn skills_list(catalog: &skills::SkillCatalog, json: bool) -> i32 {
    use std::fmt::Write as _;

    for warning in catalog.warnings() {
        eprintln!("dx: warning: {}", terminal_safe_line(warning));
    }

    let text = if json {
        let payload = catalog
            .skills()
            .iter()
            .map(|skill| {
                let managed = skill.managed.as_ref();

                serde_json::json!({
                    "name": skill.name,
                    "description": skill.description,
                    "source": skill.source.label(),
                    "path": skill.directory.display().to_string(),
                    "commit": managed.map(|managed| managed.commit.clone()),
                    "revision": managed.and_then(|managed| managed.revision.clone()),
                    "subdir": managed.and_then(|managed| managed.subdir.clone()),
                    "source_url": managed.map(|managed| managed.source_url.clone()),
                })
            })
            .collect::<Vec<_>>();

        match serde_json::to_string_pretty(&payload) {
            Ok(mut text) => {
                text.push('\n');
                text
            }
            Err(error) => {
                eprintln!("dx: cannot serialize the skill list: {error}");

                return exit::FAILURE;
            }
        }
    } else if catalog.skills().is_empty() {
        "no skills found\n".to_owned()
    } else {
        let mut text = String::from("NAME\tSOURCE\tCOMMIT\tDESCRIPTION\n");

        for skill in catalog.skills() {
            let commit = skill
                .managed
                .as_ref()
                .map(|managed| short_commit(&managed.commit))
                .unwrap_or("-");

            let _ = writeln!(
                text,
                "{}\t{}\t{}\t{}",
                terminal_safe_line(&skill.name),
                skill.source.label(),
                terminal_safe_line(commit),
                terminal_safe_line(&short_description(&skill.description))
            );
        }

        text
    };

    finish_stdout(&text)
}

fn skills_install(settings: &Settings, options: &SkillsInstallArgs) -> i32 {
    let Some(destination) =
        skills::install::destination_root(&settings.skill_roots, options.project)
    else {
        eprintln!("dx: cannot determine the skills directory for this installation");

        return exit::FAILURE;
    };
    let request = skills::install::InstallOptions {
        source: &options.source,
        revision: options.rev.as_deref(),
        subdir: options.subdir.as_deref(),
        name: options.name.as_deref(),
    };

    match skills::install::install(&settings.skill_roots, &destination, &request) {
        Ok(installed) => {
            println!(
                "installed {} at {} in {}",
                terminal_safe_line(&installed.name),
                short_commit(&installed.commit),
                terminal_safe_line(&installed.path.display().to_string())
            );

            for warning in installed.warnings {
                eprintln!("dx: warning: {warning}");
            }

            exit::SUCCESS
        }
        Err(error) => install_error_exit(&error),
    }
}

fn skills_update(settings: &Settings, options: &SkillsUpdateArgs) -> i32 {
    match skills::install::update(&settings.skill_roots, &options.name, options.rev.as_deref()) {
        Ok(skills::install::UpdateOutcome::Updated {
            name,
            old_commit,
            new_commit,
            warnings,
        }) => {
            println!(
                "updated {} {} → {}",
                terminal_safe_line(&name),
                short_commit(&old_commit),
                short_commit(&new_commit)
            );

            for warning in warnings {
                eprintln!("dx: warning: {warning}");
            }

            exit::SUCCESS
        }
        Ok(skills::install::UpdateOutcome::AlreadyCurrent { name, commit }) => {
            println!(
                "{} is already at {}",
                terminal_safe_line(&name),
                short_commit(&commit)
            );

            exit::SUCCESS
        }
        Err(error) => install_error_exit(&error),
    }
}

fn install_error_exit(error: &skills::install::InstallError) -> i32 {
    eprintln!("dx: {}", error.message());

    match error {
        skills::install::InstallError::Usage(_) => exit::USAGE,
        skills::install::InstallError::Failure(_) => exit::FAILURE,
    }
}

fn short_commit(commit: &str) -> &str {
    commit.get(..8).unwrap_or(commit)
}

fn short_description(description: &str) -> String {
    const LIMIT: usize = 60;

    if description.chars().count() <= LIMIT {
        return description.to_owned();
    }

    let mut shortened = description.chars().take(LIMIT - 1).collect::<String>();

    shortened.push('…');

    shortened
}

fn run_usage(args: &UsageArgs, paths: &StatePaths) -> i32 {
    let scope = match &args.session {
        Some(id) => match SessionId::parse(id) {
            Ok(id) => dx_core::metrics::UsageScope::Session {
                session_id: id.as_str().to_owned(),
            },
            Err(error) => {
                eprintln!("dx: {error}");

                return exit::USAGE;
            }
        },
        None => dx_core::metrics::UsageScope::AllTime,
    };

    if args.rebuild {
        match dx_session::rebuild_usage(paths) {
            Ok(_) => {}
            Err(error) => {
                eprintln!("dx: {error}");

                return exit::FAILURE;
            }
        }
    }

    let snapshot = match dx_session::load_snapshot(paths, scope) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            eprintln!("dx: cannot read usage: {error}");

            return exit::FAILURE;
        }
    };

    let text = match args.output_format() {
        OutputFormat::Json => match serde_json::to_string_pretty(&snapshot) {
            Ok(mut text) => {
                text.push('\n');
                text
            }
            Err(error) => {
                eprintln!("dx: cannot serialize usage: {error}");

                return exit::FAILURE;
            }
        },
        OutputFormat::Text => render_usage_text(&snapshot),
    };

    finish_stdout(&text)
}

fn render_usage_text(snapshot: &dx_core::metrics::UsageSnapshotV1) -> String {
    use std::fmt::Write as _;

    let totals = &snapshot.totals;
    let mut text = String::new();
    let _ = writeln!(
        text,
        "{} request(s): input {} / output {} tokens, cost {}",
        totals.logical_requests,
        total_u64_label(&totals.input_tokens),
        total_u64_label(&totals.output_tokens),
        usage_cost_label(totals)
    );
    let _ = writeln!(
        text,
        "Cache read {} / Cache write {} tokens",
        total_u64_label(&totals.cache_read_tokens),
        total_u64_label(&totals.cache_write_tokens)
    );
    let unknown_input = totals
        .logical_requests
        .saturating_sub(totals.input_tokens.known());
    let unknown_cache_read = totals
        .logical_requests
        .saturating_sub(totals.cache_read_tokens.known());
    let unknown_cache_write = totals
        .logical_requests
        .saturating_sub(totals.cache_write_tokens.known());
    let unknown_cost = usage_unknown_cost_count(totals);

    if unknown_input > 0 || unknown_cache_read > 0 || unknown_cache_write > 0 || unknown_cost > 0 {
        let _ = writeln!(
            text,
            "partial: {unknown_input} request(s) with unknown input, {unknown_cost} with unknown cost, {unknown_cache_read} with unknown cache read, {unknown_cache_write} with unknown cache write"
        );
    }

    if !snapshot.by_model.is_empty() {
        text.push_str("\nBy model:\n");

        for row in &snapshot.by_model {
            let _ = writeln!(
                text,
                "  {}\t{} requests\t{}/{}\tCache read {} / Cache write {}\t{}",
                terminal_safe_line(&row.model),
                row.totals.logical_requests,
                total_u64_label(&row.totals.input_tokens),
                total_u64_label(&row.totals.output_tokens),
                total_u64_label(&row.totals.cache_read_tokens),
                total_u64_label(&row.totals.cache_write_tokens),
                usage_cost_label(&row.totals)
            );
        }
    }

    text
}

fn total_u64_label(total: &dx_core::usage::Total<u64>) -> String {
    match (total.value(), total.is_partial()) {
        (Some(value), true) => format!("{value}+"),
        (Some(value), false) => value.to_string(),
        (None, _) => "unknown".to_owned(),
    }
}

fn usage_known_charge_count(totals: &dx_core::metrics::UsageTotalsV1) -> u64 {
    [
        dx_core::metrics::ChargeSource::ReportedUsd,
        dx_core::metrics::ChargeSource::GoAllowance,
        dx_core::metrics::ChargeSource::GoListCostFallback,
        dx_core::metrics::ChargeSource::LegacyUnknown,
    ]
    .into_iter()
    .map(|source| totals.charges.get(source).known())
    .sum()
}

fn usage_unknown_cost_count(totals: &dx_core::metrics::UsageTotalsV1) -> u64 {
    totals
        .logical_requests
        .saturating_sub(usage_known_charge_count(totals))
}

fn usage_cost_label(totals: &dx_core::metrics::UsageTotalsV1) -> String {
    if totals.logical_requests == 0 {
        return dx_core::usage::format_usd(dx_core::usage::Decimal::zero());
    }

    let sources = [
        dx_core::metrics::ChargeSource::ReportedUsd,
        dx_core::metrics::ChargeSource::GoAllowance,
        dx_core::metrics::ChargeSource::GoListCostFallback,
        dx_core::metrics::ChargeSource::LegacyUnknown,
    ];
    let mut parts = Vec::new();
    let mut partial = false;

    for source in sources {
        let total = totals.charges.get(source);

        if total.is_partial() {
            partial = true;
        }

        if let Some(value) = total.value() {
            parts.push(format!(
                "{} {}",
                source.as_str(),
                dx_core::usage::format_usd(value)
            ));
        }
    }

    if parts.is_empty() {
        return "unknown".to_owned();
    }

    let mut label = parts.join(" + ");

    if usage_unknown_cost_count(totals) > 0 || partial {
        label.push_str(" (partial)");
    }

    label
}

#[cfg(test)]
mod usage_text_tests {
    use dx_core::metrics::{ChargeSource, UsageTotalsV1};
    use dx_core::usage::Decimal;

    use super::usage_cost_label;

    #[test]
    fn metrics_export_text_labels_mixed_charge_sources_separately_with_partial_unknown() {
        let mut totals = UsageTotalsV1 {
            logical_requests: 5,
            ..UsageTotalsV1::default()
        };

        totals
            .charges
            .record(ChargeSource::ReportedUsd, Decimal::parse("0.00042"));
        totals
            .charges
            .record(ChargeSource::GoAllowance, Decimal::parse("0.0001"));
        totals
            .charges
            .record(ChargeSource::GoListCostFallback, Decimal::parse("0.0002"));
        totals
            .charges
            .record(ChargeSource::LegacyUnknown, Decimal::parse("0.75"));
        totals.charges.record(ChargeSource::Unavailable, None);

        let label = usage_cost_label(&totals);

        assert!(label.contains("reported_usd <$0.01"), "{label}");
        assert!(label.contains("go_allowance <$0.01"), "{label}");
        assert!(label.contains("go_list_cost_fallback <$0.01"), "{label}");
        assert!(label.contains("legacy_unknown $0.75"), "{label}");
        assert!(label.ends_with("(partial)"), "{label}");
    }

    #[test]
    fn metrics_export_text_keeps_partial_and_unknown_charge_labels_explicit() {
        let mut partial = UsageTotalsV1 {
            logical_requests: 2,
            ..UsageTotalsV1::default()
        };

        partial
            .charges
            .record(ChargeSource::ReportedUsd, Decimal::parse("0.1"));
        partial.charges.record(ChargeSource::ReportedUsd, None);

        assert_eq!(usage_cost_label(&partial), "reported_usd $0.10 (partial)");

        let mut unknown = UsageTotalsV1 {
            logical_requests: 1,
            ..UsageTotalsV1::default()
        };

        unknown.charges.record(ChargeSource::Unavailable, None);

        assert_eq!(usage_cost_label(&unknown), "unknown");
    }

    #[test]
    fn metrics_export_text_zero_requests_keeps_the_currency_unit() {
        assert_eq!(usage_cost_label(&UsageTotalsV1::default()), "$0.00");
    }

    #[test]
    fn human_usage_report_shows_cache_read_and_write_separately() {
        use dx_core::usage::Total;

        use super::render_usage_text;

        let mut totals = UsageTotalsV1 {
            logical_requests: 2,
            ..UsageTotalsV1::default()
        };

        for _ in 0..2 {
            totals.input_tokens.record(Some(60));
            totals.output_tokens.record(Some(15));
        }

        let mut snapshot = dx_core::metrics::UsageSnapshotV1 {
            schema_version: dx_core::metrics::SCHEMA_VERSION,
            scope: dx_core::metrics::UsageScope::AllTime,
            coverage: dx_core::metrics::Coverage::default(),
            totals,
            by_model: Vec::new(),
            by_agent: Vec::new(),
            by_role: Default::default(),
            by_purpose: Vec::new(),
            tools: Vec::new(),
            performance: Default::default(),
            context_estimates: Default::default(),
            trends: Default::default(),
        };

        snapshot.totals.cache_read_tokens.record(Some(64));
        snapshot.totals.cache_read_tokens.record(None);
        snapshot.totals.cache_write_tokens.record(Some(16));
        snapshot.totals.cache_write_tokens.record(Some(4));

        let text = render_usage_text(&snapshot);

        assert!(
            text.contains("Cache read 64+ / Cache write 20 tokens"),
            "{text}"
        );
        assert!(
            text.contains(
                "partial: 0 request(s) with unknown input, 2 with unknown cost, 1 with unknown cache read, 0 with unknown cache write"
            ),
            "{text}"
        );

        let mut unknown = snapshot.clone();

        unknown.totals.cache_read_tokens = Total::default();
        unknown.totals.cache_read_tokens.record(None);
        unknown.totals.cache_read_tokens.record(None);
        unknown.totals.cache_write_tokens = Total::default();
        unknown.totals.cache_write_tokens.record(None);
        unknown.totals.cache_write_tokens.record(None);
        let text = render_usage_text(&unknown);

        assert!(
            text.contains("Cache read unknown / Cache write unknown tokens"),
            "{text}"
        );
    }
}

#[cfg(feature = "headless")]
fn read_prompt(prompt: Option<&str>) -> Result<String, String> {
    match prompt {
        Some("-") => read_stdin(),
        Some(text) if !text.trim().is_empty() => Ok(text.to_owned()),
        Some(_) => Err("the prompt must not be empty".to_owned()),
        None => {
            if std::io::stdin().is_terminal() {
                return Err(
                    "no prompt given: pass one as an argument or pipe it on stdin".to_owned(),
                );
            }

            read_stdin()
        }
    }
}

#[cfg(feature = "headless")]
fn read_stdin() -> Result<String, String> {
    let mut buffer = String::new();

    std::io::stdin()
        .read_to_string(&mut buffer)
        .map_err(|error| format!("cannot read the prompt from stdin: {error}"))?;

    if buffer.trim().is_empty() {
        return Err("the prompt read from stdin is empty".to_owned());
    }

    Ok(buffer)
}

#[cfg(feature = "headless")]
#[test]
fn swarm_lookalike_prompts_remain_ordinary_prompts() {
    for prompt in [
        "audit the parser",
        "/swarms are not a command",
        "/swarmy",
        "/ swarming",
        "/swarm-lane",
    ] {
        assert_eq!(
            dx_headless::swarm_command_guidance(prompt),
            None,
            "{prompt:?}"
        );
    }

    for prompt in ["/swarm", "/swarm start", "/swarm finish", "  /swarm audit"] {
        let guidance = dx_headless::swarm_command_guidance(prompt).expect("refused command");
        assert!(guidance.contains("terminal interface"), "{prompt:?}");
        assert!(guidance.contains("/swarm finish"), "{prompt:?}");
    }
}
