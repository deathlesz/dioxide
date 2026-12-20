//! The `dx` binary: CLI parsing, state, and process entry points.

use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, OnceLock};

use clap::Parser;

use dx_core::AgentError;
use dx_core::agent::{TurnFinish, TurnOutcome};
use dx_core::event::{EventEmitter, SequencedEvent};
use dx_core::message::Message;
use dx_core::policy::Mode;
use dx_tui::{DriverEnd, Header, TuiConfig, UsageTotals};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;

use crate::cli::{
    Cli, Command, ModelsArgs, OutputFormat, RunArgs, SessionsArgs, SkillsArgs, SkillsCommand,
    SkillsInstallArgs, SkillsUpdateArgs, TrustArgs, TrustCommand, UsageArgs,
};
use crate::compose::Session;
use crate::config::{
    CliOverrides, ConfigPaths, EnvSource, ProjectConfigSnapshot, Settings, resolve,
};
use crate::headless::{Drain, OutputWriter, SendOutcome, WriterStop};
use crate::session::{LoadedSession, SessionId, SessionJournal};
use crate::state::StatePaths;
use crate::text::terminal_safe_line;
use crate::trust::ProjectTrust;
use crate::usage::UsageLedger;
use dx_core::question::{Question, QuestionOption, QuestionRequest};

mod attachments;
mod auth;
mod catalog_cache;
mod chatgpt_auth;
mod child_journal;
mod children;
mod cli;
mod codemode;
mod compaction;
mod compose;
mod config;
mod doctor;
mod driver;
mod exit;
mod files;
mod headless;
mod history;
mod images;
mod instructions;
mod landing;
mod metrics;
mod model_select;
mod private_state;
mod project_fs;
mod providers;
mod recall;
mod root;
pub mod runtime;
mod session;
mod skills;
mod spawner;
mod state;
mod swarm_headless;
mod swarm_hub;
mod system_prompt;
mod text;
mod trust;
mod usage;
mod worktrees;

fn main() -> std::process::ExitCode {
    let cli = Cli::parse();

    let paths = match StatePaths::discover(&EnvSource::Process) {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("dx: {error}");

            return std::process::ExitCode::from(exit::FAILURE as u8);
        }
    };

    init_tracing(cli.log.as_deref(), cli.command.is_none(), &paths);
    let started = std::time::Instant::now();
    let interface = match &cli.command {
        None => "tui",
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
    match &cli.command {
        None => run_tui(&cli, paths).await,
        Some(Command::Run(args)) => run_headless(&cli, args, paths).await,
        Some(Command::Models(args)) => run_models(&cli, args, paths).await,
        Some(Command::Login {
            provider: cli::LoginProvider::Chatgpt,
        }) => {
            let settings = match settings_for(&cli, CliOverrides::default(), false, paths) {
                Ok(settings) => settings,
                Err(code) => return code,
            };
            chatgpt_cli(Some(&settings.proxy), paths).await
        }
        Some(Command::Logout {
            provider: cli::LoginProvider::Chatgpt,
        }) => chatgpt_cli(None, paths).await,
        Some(Command::Login {
            provider: cli::LoginProvider::Openrouter,
        }) => api_key_cli(true, providers::OPENROUTER, paths),
        Some(Command::Logout {
            provider: cli::LoginProvider::Openrouter,
        }) => api_key_cli(false, providers::OPENROUTER, paths),
        Some(Command::Login {
            provider: cli::LoginProvider::OpencodeGo,
        }) => api_key_cli(true, providers::OPENCODE_GO, paths),
        Some(Command::Logout {
            provider: cli::LoginProvider::OpencodeGo,
        }) => api_key_cli(false, providers::OPENCODE_GO, paths),
        Some(Command::Sessions(args)) => run_sessions(args, paths),
        Some(Command::Usage(args)) => run_usage(args, paths),
        Some(Command::Skills(args)) => run_skills(&cli, args, paths),
        Some(Command::Trust(args)) => run_trust(args, paths),
        Some(Command::Doctor(args)) => doctor::run(&cli, args, paths).await,
    }
}

async fn chatgpt_cli(proxy: Option<&dx_http::ProxyPolicy>, paths: &StatePaths) -> i32 {
    let path = auth::path(paths);
    let result = if let Some(proxy) = proxy {
        chatgpt_auth::terminal_login(path, proxy).await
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
        auth::masked_api_key(provider)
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

fn init_tracing(level: Option<&str>, full_screen: bool, paths: &StatePaths) {
    let filter = match level {
        Some(level) => EnvFilter::try_new(level).unwrap_or_else(|_| EnvFilter::new("warn")),
        None => EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
    };

    if full_screen {
        let path = paths.root.join("logs").join("dx.log");

        install_diagnostics(DashboardLog::new(path), filter, Some(false));
    } else {
        // Keep the subscriber's own color decision, including `NO_COLOR`.
        install_diagnostics(std::io::stderr, filter, None);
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
            eprintln!("dx: {error}");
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
            eprintln!("dx: {error}");
            exit::USAGE
        })?;

        for warning in &settings.warnings {
            eprintln!("dx: warning: {warning}");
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
        eprintln!("dx: {error}");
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

fn startup_instructions(settings: &Settings) -> Result<instructions::Instructions, i32> {
    let snapshot = instructions::load(
        &settings.root.path,
        &settings.launch_dir,
        &EnvSource::Process,
    )
    .map_err(|error| {
        eprintln!("dx: {error}");

        exit::FAILURE
    })?;

    for warning in &snapshot.warnings {
        tracing::warn!(target: "dx::instructions", "instruction loading warning");
        eprintln!("dx: warning: {warning}");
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
            eprintln!("dx: warning: {error}; project configuration is restricted");

            ProjectTrust::Restricted
        }
    }
}

/// Apply stored credentials to the resolved settings.
///
/// Each provider's environment variable always wins; `auth.json` only fills in
/// when that variable is absent. A malformed file is a startup error, not a
/// silent fallback, because the user asked for those keys to be used.
fn apply_auth(settings: &mut Settings, paths: &StatePaths) -> Result<AuthSources, i32> {
    let resolve = |provider, env| {
        auth::resolve(paths, provider, env).map_err(|error| {
            eprintln!("dx: {error}");
            exit::FAILURE
        })
    };
    let openrouter = resolve(auth::OPENROUTER, settings.openrouter_api_key.as_deref())?;
    let opencode = resolve(auth::OPENCODE_GO, settings.opencode_go_api_key.as_deref())?;
    let auth_path = auth::path(paths);
    let connected = auth::read_chatgpt(&auth_path)
        .map_err(|error| {
            eprintln!("dx: {error}");
            exit::FAILURE
        })?
        .and_then(|registration| registration.grant)
        .is_some_and(|grant| grant.tokens.is_some());
    settings.chatgpt_auth_path = connected.then_some(auth_path);

    settings.openrouter_api_key = openrouter.key;
    settings.opencode_go_api_key = opencode.key;

    Ok(AuthSources {
        openrouter: openrouter.source,
        opencode_go: opencode.source,
        chatgpt: if connected {
            auth::AuthSource::Stored
        } else {
            auth::AuthSource::Missing
        },
    })
}

/// Where each provider's active credential came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct AuthSources {
    pub(crate) openrouter: auth::AuthSource,
    pub(crate) opencode_go: auth::AuthSource,
    pub(crate) chatgpt: auth::AuthSource,
}

impl AuthSources {
    fn snapshot(self) -> dx_tui::AuthSnapshot {
        fn kind(source: auth::AuthSource) -> dx_tui::AuthKind {
            match source {
                auth::AuthSource::Environment => dx_tui::AuthKind::Environment,
                auth::AuthSource::Stored => dx_tui::AuthKind::Stored,
                auth::AuthSource::Missing => dx_tui::AuthKind::Missing,
            }
        }

        dx_tui::AuthSnapshot {
            openrouter: kind(self.openrouter),
            opencode_go: kind(self.opencode_go),
            chatgpt: kind(self.chatgpt),
        }
    }
}

fn ledger(paths: &StatePaths) -> Arc<UsageLedger> {
    Arc::new(UsageLedger::open(paths))
}

/// The session-recall backend shared by the terminal and headless entry points.
///
/// It reads the journals this process already writes; it keeps no index and
/// makes no provider request, so constructing it costs nothing.
fn recall(paths: &StatePaths) -> Arc<dyn dx_tools::recall::SessionRecall> {
    Arc::new(crate::recall::JournalRecall::new(
        paths.clone(),
        crate::recall::RecallLimits::default(),
    ))
}

async fn prepare_journal(
    settings: &mut Settings,
    cli: &Cli,
    paths: &StatePaths,
    ledger: Arc<UsageLedger>,
    explicit_model: bool,
    lazy: bool,
) -> Result<(Arc<SessionJournal>, Option<LoadedSession>), i32> {
    if let Some(raw) = &cli.resume {
        let id = SessionId::parse(raw).map_err(|error| {
            eprintln!("dx: {error}");
            exit::USAGE
        })?;

        let (journal, loaded) = SessionJournal::open(paths, &id, &settings.root.path, ledger)
            .await
            .map_err(|error| {
                eprintln!("dx: cannot resume session {id}: {error}");
                exit::FAILURE
            })?;

        let pin =
            model_select::ModelPin::saved(loaded.provider.as_deref(), loaded.model.as_deref())
                .map_err(|error| {
                    eprintln!("dx: cannot resume session {id}: {error}");
                    exit::FAILURE
                })?;

        if !explicit_model {
            settings.model = Some(pin.to_string());
        }

        // An explicit `--mode` already won during resolution. Otherwise the
        // journaled mode is a ceiling: it may restore a stricter plan mode but
        // may not widen one configured for this invocation through the
        // environment or a configuration file.
        if cli.mode.is_none() {
            settings.mode = settings.mode.most_restrictive(loaded.mode);
        }

        // A live swarm recorded in this journal locks the mode. Resume may keep
        // a stricter restored mode, never widen one; refusing the widening case
        // is what stops a startup from putting a plan root over coding members.
        match crate::driver::mode::startup_target(
            loaded.mode,
            loaded.swarm.as_ref(),
            &loaded.members,
            settings.mode,
        ) {
            Ok(mode) => {
                if mode != settings.mode {
                    let swarm = loaded
                        .swarm
                        .as_ref()
                        .map(dx_core::swarm::Swarm::name)
                        .unwrap_or("the session");

                    eprintln!(
                        "dx: warning: {}; keeping {} mode for session {id}",
                        crate::driver::mode::lock_message(swarm),
                        mode.label()
                    );
                }

                settings.mode = mode;
            }
            Err(message) => {
                eprintln!("dx: {message}");

                return Err(exit::FAILURE);
            }
        }

        settings.reasoning_effort = loaded.reasoning_effort;

        Ok((Arc::new(journal), Some(loaded)))
    } else if lazy {
        // The terminal interface writes nothing until the user does something,
        // so an unused session leaves no directory behind.
        let journal = SessionJournal::pending(
            paths,
            &settings.root.path,
            settings.model.clone(),
            settings.mode,
            settings.reasoning_effort,
            None,
            Some(ledger),
        )
        .map_err(|error| {
            eprintln!("dx: cannot allocate a session: {error}");
            exit::FAILURE
        })?;

        Ok((Arc::new(journal), None))
    } else {
        let journal = SessionJournal::create(
            paths,
            &settings.root.path,
            settings.model.clone(),
            settings.mode,
            settings.reasoning_effort,
            ledger,
        )
        .await
        .map_err(|error| {
            eprintln!("dx: cannot create a session: {error}");
            exit::FAILURE
        })?;

        Ok((Arc::new(journal), None))
    }
}

async fn run_tui(cli: &Cli, paths: &StatePaths) -> i32 {
    if !std::io::stdout().is_terminal() {
        eprintln!(
            "dx: the full-screen interface needs a terminal; use `dx run` for headless execution"
        );

        return exit::FAILURE;
    }

    // The trust decision has to be made before settings are resolved for real,
    // because it decides whether the project layer applies in full.
    let startup = match Startup::discover(cli) {
        Ok(startup) => startup,
        Err(code) => return code,
    };
    let bridge_start = dx_tui::bridge();
    let mut settings = match trust_gate(cli, &startup, paths, &bridge_start.1).await {
        Ok(settings) => settings,
        Err(code) => return code,
    };

    // Start the interface with a model instead of an empty id, which the catalog
    // cannot resolve. Headless runs keep requiring a configured one.
    if settings.model.is_none() {
        settings.model = Some(config::DEFAULT_MODEL.to_owned());
    }

    let instructions = match startup_instructions(&settings) {
        Ok(instructions) => instructions,
        Err(code) => return code,
    };

    let recall = recall(paths);
    let auth_sources = match apply_auth(&mut settings, paths) {
        Ok(source) => source,
        Err(code) => return code,
    };
    let ledger = ledger(paths);
    let (journal, loaded) =
        match prepare_journal(&mut settings, cli, paths, Arc::clone(&ledger), false, true).await {
            Ok(value) => value,
            Err(code) => return code,
        };

    let (bridge, endpoints) = bridge_start;

    let mode = settings.mode;

    let (conversation, projection, queued, queue_paused, attachments) = match &loaded {
        Some(loaded) => (
            loaded.conversation.clone(),
            loaded.projection.clone(),
            loaded.queued.clone(),
            loaded.queue_paused,
            loaded.attachments.clone(),
        ),
        None => (
            dx_core::message::Conversation::new(),
            None,
            Vec::new(),
            false,
            Vec::new(),
        ),
    };

    let (emitter, event_rx) = dx_core::event::EventEmitter::channel();
    let agent_env = compose::AgentEnv {
        paths: paths.clone(),
        ledger: Some(Arc::clone(&ledger)),
        events: emitter.clone(),
        tasks: loaded
            .as_ref()
            .map(|loaded| loaded.tasks.clone())
            .unwrap_or_default(),
        members: loaded
            .as_ref()
            .map(|loaded| loaded.members.clone())
            .unwrap_or_default(),
        swarm: loaded.as_ref().and_then(|loaded| loaded.swarm.clone()),
    };

    let mut session = match compose::build_interactive(compose::SessionInputs {
        settings: &settings,
        instructions: &instructions,
        questions: Some(bridge.question_router.clone()),
        model: settings.model.clone(),
        mode,
        conversation,
        projection,
        journal: Some(journal.clone()),
        recall: Some(recall),
        agents: Some(agent_env),
    })
    .await
    {
        Ok(session) => session,
        Err(error) => {
            eprintln!("dx: {error}");

            return exit::FAILURE;
        }
    };

    if !session.sandbox_available {
        eprintln!(
            "dx: warning: the planning sandbox is unavailable; plan-mode shell commands will fail \
             closed"
        );
    }

    report_skill_warnings(&session);

    let session_id = journal.id().to_string();
    let header = Header {
        model: session.agent.model().to_owned(),
        mode,
        session_id: session.id_string(),
        project_root: settings.root.path.clone(),
        launch_dir: settings.launch_dir.clone(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        branch: root::branch(&settings.launch_dir),
    };

    let init = driver::DriverInit {
        paths: paths.clone(),
        ledger: Arc::clone(&ledger),
        project_root: settings.root.path.clone(),
        queued,
        queue_paused,
        attachments,
        session_id,
        max_image_encoded_bytes: settings.max_image_encoded_bytes,
        notify_on_exit: settings.notify_on_exit,
        emitter,
        event_rx,
        sources: auth_sources,
    };
    let reasoning_effort = session.agent.reasoning_effort();
    // The journal's records are the footer's starting point; the driver only
    // replays them when a resume switches sessions at runtime.
    let usage = loaded
        .as_ref()
        .map(|loaded| UsageTotals::from_records(&loaded.usage))
        .unwrap_or_default();
    let _ = endpoints.auth_tx.send(auth_sources.snapshot());

    if let Some(loaded) = loaded {
        session.nested_audit = loaded.nested_audit;
        session.reasoning_history = loaded.reasoning_history;
    }
    let driver = tokio::spawn(driver::drive(session, endpoints, init));

    // The interface waits on the driver's end as well as its events: a driver
    // that panics or returns first leaves the dashboard with nothing to show,
    // so it must end visibly instead of freezing. The watcher keeps the task
    // itself awaited here, after the terminal is restored.
    let (driver_end_tx, driver_end_rx) = tokio::sync::oneshot::channel();
    let driver_watch = tokio::spawn(async move {
        let end = match driver.await {
            Ok(()) => DriverEnd::Finished,
            Err(error) => DriverEnd::Panicked(error.to_string()),
        };

        let _ = driver_end_tx.send(end);
    });

    let result = dx_tui::run_tui(
        TuiConfig {
            header,
            usage,
            show_reasoning: settings.show_reasoning,
            reasoning_effort,
            models: Vec::new(),
            mouse: settings.mouse,
            notifications: settings.notifications,
            notify_command: settings.notify_command.clone(),
        },
        bridge,
        driver_end_rx,
    )
    .await;

    // Let the driver finish its shutdown (journals, managed processes) before
    // the process exits; the interface returning normally sends it `/quit`.
    let _ = driver_watch.await;

    match result {
        Ok(()) => exit::SUCCESS,
        Err(dx_tui::TuiError::Terminated(code)) => code,
        Err(error) => {
            eprintln!("dx: terminal interface failed: {error}");

            exit::FAILURE
        }
    }
}

/// A headless run's inputs, resolved before any session exists.
struct HeadlessInputs {
    prompt: String,
    /// The swarm the prompt opens, when it is a `/swarm` command. Resolved here
    /// so a refused command leaves no session behind.
    swarm: Option<crate::swarm_headless::SwarmStart>,
    settings: Settings,
    instructions: crate::instructions::Instructions,
    ledger: Arc<UsageLedger>,
    skill_messages: Vec<Message>,
    skills: Arc<skills::SkillCatalog>,
}

/// A headless run between its built session and its turns.
struct HeadlessRun {
    session: Session,
    journal: Arc<SessionJournal>,
    max_image_encoded_bytes: usize,
    prompt: String,
    /// The swarm this run opened, which is what makes it more than one turn.
    swarm: Option<crate::swarm_headless::SwarmStart>,
    skill_messages: Vec<Message>,
    format: OutputFormat,
    emitter: EventEmitter,
    events: tokio::sync::mpsc::UnboundedReceiver<SequencedEvent>,
    /// A catalog refresh still running in the background, settled once the turn
    /// is over.
    warm_refresh: Option<tokio::task::JoinHandle<Result<providers::Catalog, String>>>,
    catalog_deadline: tokio::time::Instant,
}

/// What the run produced.
struct HeadlessTurn {
    /// The outcome of the last turn that ran.
    outcome: Result<TurnOutcome, AgentError>,
    write_error: Option<i32>,
    /// Why a swarm run stopped. `None` for a plain run, whose last turn's own
    /// outcome is the whole story.
    stop: Option<crate::swarm_headless::SwarmStop>,
    /// Exit code implied by the signal that interrupted the run, when one did.
    termination: Option<i32>,
}

async fn run_headless(cli: &Cli, args: &RunArgs, paths: &StatePaths) -> i32 {
    let inputs = match headless_inputs(cli, args, paths) {
        Ok(inputs) => inputs,
        Err(code) => return code,
    };

    let mut run = match headless_session(cli, args, paths, inputs).await {
        Ok(run) => run,
        Err(code) => return code,
    };

    if let Err(code) = record_headless_prompt(args, paths, &mut run).await {
        return code;
    }

    let turn = match headless_turn(&mut run).await {
        Ok(turn) => turn,
        Err(code) => return code,
    };

    headless_exit_code(turn.outcome, turn.write_error, turn.stop, turn.termination)
}

/// Resolve the settings, instructions, skills, and prompt a headless run needs.
///
/// Every skill is loaded before a journal exists, so a typo leaves no partial
/// session behind.
fn headless_inputs(cli: &Cli, args: &RunArgs, paths: &StatePaths) -> Result<HeadlessInputs, i32> {
    let prompt = read_prompt(args.prompt.as_deref()).map_err(|message| {
        eprintln!("dx: {message}");

        exit::USAGE
    })?;

    // Before anything is created: a `/swarm` command a headless run cannot act
    // on must leave no journal behind.
    let swarm = match crate::swarm_headless::parse_prompt(&prompt) {
        crate::swarm_headless::SwarmPrompt::Prompt => None,
        crate::swarm_headless::SwarmPrompt::Start(start) => Some(start),
        crate::swarm_headless::SwarmPrompt::Refused(message) => {
            eprintln!("dx: {message}");

            return Err(exit::USAGE);
        }
    };

    let overrides = CliOverrides {
        model: args.model.clone(),
        max_steps: args.max_steps,
        mode: cli.mode.map(Into::into),
    };
    let mut settings = settings_for(cli, overrides, false, paths)?;

    let instructions = startup_instructions(&settings)?;

    apply_auth(&mut settings, paths)?;

    // A swarm is the member runtime. Deciding that here, with the resolved
    // settings in hand, keeps a refused `/swarm` from leaving a session behind.
    if swarm.is_some() && !settings.agents.enabled {
        eprintln!("dx: this session cannot run a swarm: child agents are disabled");

        return Err(exit::USAGE);
    }

    let ledger = ledger(paths);

    // Resolve every requested skill before creating a journal or contacting the
    // provider, so a typo leaves no partial session behind.
    let mut skill_messages = Vec::new();
    let catalog = Arc::new(skills::SkillCatalog::discover(&settings.skill_roots));

    for warning in catalog.warnings() {
        eprintln!("dx: warning: {warning}");
    }

    for name in &args.skill {
        let document = catalog.load(name).map_err(|message| {
            eprintln!("dx: {message}");

            exit::USAGE
        })?;
        let (text, truncated) = dx_tools::skill::format_skill(
            &document,
            dx_tools::SkillLoadSource::User,
            None,
            settings.max_output_bytes,
        )
        .map_err(|message| {
            eprintln!("dx: {message}");

            exit::USAGE
        })?;

        if truncated {
            eprintln!("dx: warning: skill `{name}` was truncated to fit the output limit");
        }

        skill_messages.push(Message::user_text(text));
    }

    Ok(HeadlessInputs {
        prompt,
        swarm,
        settings,
        instructions,
        ledger,
        skill_messages,
        skills: catalog,
    })
}

/// Create the journal, build the session, and settle what it starts with.
async fn headless_session(
    cli: &Cli,
    args: &RunArgs,
    paths: &StatePaths,
    inputs: HeadlessInputs,
) -> Result<HeadlessRun, i32> {
    let HeadlessInputs {
        prompt,
        swarm,
        mut settings,
        instructions,
        ledger,
        skill_messages,
        skills,
    } = inputs;

    // A headless run has nobody typing, so a board post that addresses the
    // coordinator is the only thing that can wake it: a swarm run is woken on
    // every such post whatever the configuration says.
    if swarm.is_some() {
        settings.agents.wake_on_finish = true;
    }

    if cli.resume.is_none()
        && let Err(error) = settings.require_model()
    {
        eprintln!("dx: {error}");

        return Err(exit::USAGE);
    }

    let (journal, loaded) = prepare_journal(
        &mut settings,
        cli,
        paths,
        Arc::clone(&ledger),
        args.model.is_some(),
        false,
    )
    .await?;

    if let Err(error) = settings.require_model() {
        eprintln!("dx: {error}");

        return Err(exit::USAGE);
    }

    let mode = settings.mode;
    let recall = recall(paths);
    let (conversation, projection, queue_paused) = match &loaded {
        Some(loaded) => (
            loaded.conversation.clone(),
            loaded.projection.clone(),
            loaded.queue_paused,
        ),
        None => (dx_core::message::Conversation::new(), None, false),
    };

    // The headless run shares one event stream with its children, so a spawned
    // agent's events reach the same renderer as the root's.
    let (emitter, events) = EventEmitter::channel();
    let agent_env = compose::AgentEnv {
        paths: paths.clone(),
        ledger: Some(Arc::clone(&ledger)),
        events: emitter.clone(),
        tasks: loaded
            .as_ref()
            .map(|loaded| loaded.tasks.clone())
            .unwrap_or_default(),
        members: loaded
            .as_ref()
            .map(|loaded| loaded.members.clone())
            .unwrap_or_default(),
        swarm: loaded.as_ref().and_then(|loaded| loaded.swarm.clone()),
    };

    let mut session: Session = compose::build(
        compose::SessionInputs {
            settings: &settings,
            instructions: &instructions,
            questions: None,
            model: settings.model.clone(),
            mode,
            conversation,
            projection,
            journal: Some(journal.clone()),
            recall: Some(recall),
            agents: Some(agent_env),
        },
        Some(skills),
    )
    .await
    .map_err(|error| {
        eprintln!("dx: {error}");

        exit::FAILURE
    })?;

    // A member the resumed session left interrupted says so before the turn
    // starts: nothing about its last turn is replayed.
    for label in crate::spawner::interrupted_members(&session.agents) {
        emitter
            .send(dx_core::event::AgentEvent::Warning {
                message: crate::spawner::interrupted_warning(&label),
            })
            .await;
    }

    session.seed_catalog().await;

    let catalog_deadline = tokio::time::Instant::now() + session.catalog_timeout;
    let refresh = compose::start_catalog(&session, catalog_deadline);
    let warm_refresh = if session.catalog_warm() {
        Some(tokio::spawn(refresh))
    } else {
        report_catalog_result(session.finish_catalog(refresh.await));

        None
    };

    if let Err(error) = session.record_turn_route().await {
        eprintln!("dx: {error}");

        return Err(exit::FAILURE);
    }

    if queue_paused
        && loaded
            .as_ref()
            .is_some_and(|loaded| !loaded.queued.is_empty())
    {
        eprintln!(
            "dx: warning: {} queued follow-up(s) were restored paused; use the terminal interface \
             to resume or discard them",
            loaded.as_ref().map_or(0, |loaded| loaded.queued.len())
        );
    }

    Ok(HeadlessRun {
        session,
        journal,
        max_image_encoded_bytes: settings.max_image_encoded_bytes,
        prompt,
        swarm,
        skill_messages,
        format: args.format,
        emitter,
        events,
        warm_refresh,
        catalog_deadline,
    })
}

/// Record the attachments, the requested skills, and the prompt, in that order.
///
/// A `/swarm` prompt is recorded as the instructions it starts the coordinator
/// with, not as the command the user typed: the swarm opens here, exactly as
/// `/swarm` opens it in the terminal interface, and the conversation the model
/// reads is the one a resume restores.
async fn record_headless_prompt(
    args: &RunArgs,
    paths: &StatePaths,
    run: &mut HeadlessRun,
) -> Result<(), i32> {
    // The swarm opens before anything is recorded: a refusal (a swarm already
    // live, a task that yields no name) must leave no attachment, skill message,
    // or prompt behind in a session the run then abandons.
    let swarm_prompt = match run.swarm.clone() {
        Some(start) => Some(open_headless_swarm(run, &start).await.map_err(
            |(code, message)| {
                eprintln!("dx: {message}");

                code
            },
        )?),
        None => None,
    };

    let mut images = Vec::new();

    for path in &args.attach {
        let image = images::attach_path(paths, run.journal.id(), path, run.max_image_encoded_bytes)
            .map_err(|error| {
                eprintln!("dx: {error}");

                exit::USAGE
            })?;

        if let Err(error) = run.journal.record_attachment(image.clone()).await {
            eprintln!("dx: cannot record the attachment: {error}");

            return Err(exit::FAILURE);
        }

        images.push(image);
    }

    for message in std::mem::take(&mut run.skill_messages) {
        if let Err(error) = run
            .journal
            .append(crate::session::JournalRecord::Message {
                queue_id: None,
                message: message.clone(),
            })
            .await
        {
            eprintln!("dx: cannot record the skill message: {error}");

            return Err(exit::FAILURE);
        }

        run.session.conversation.push(message);
    }

    let from_swarm = swarm_prompt.is_some();
    let mut message = match swarm_prompt {
        Some(prompt) => Message::user_with_images(Some(prompt), images),
        None => Message::user_with_images(Some(std::mem::take(&mut run.prompt)), images),
    };
    if from_swarm {
        message = message.with_source(dx_core::message::MessageSource::Swarm);
    }

    if let Err(error) = run
        .journal
        .append(crate::session::JournalRecord::Message {
            queue_id: None,
            message: message.clone(),
        })
        .await
    {
        eprintln!("dx: cannot record the prompt: {error}");

        return Err(exit::FAILURE);
    }

    run.session.conversation.push(message);

    Ok(())
}

/// Open the run's swarm and return the coordinator's opening message.
///
/// The body of `/swarm` is the driver's, so a headless run starts exactly the
/// swarm the terminal interface starts; only the way the message is submitted
/// differs.
async fn open_headless_swarm(
    run: &HeadlessRun,
    start: &crate::swarm_headless::SwarmStart,
) -> Result<String, (i32, String)> {
    let Some(agents) = run.session.agents.as_ref() else {
        return Err((
            exit::USAGE,
            "this session cannot run a swarm: child agents are disabled".to_owned(),
        ));
    };

    match crate::driver::open_swarm(&agents.swarm, &start.task, start.budget_usd.as_deref()).await {
        Ok((_name, prompt)) => Ok(prompt),
        Err(error) => Err((exit::USAGE, error)),
    }
}

/// Run a headless run's turns, streaming every event to stdout.
///
/// A plain run is one turn. A run that opened a swarm keeps taking coordinator
/// turns until the swarm is finished, and reports why it stopped. Output is
/// flushed and managed processes are shut down before this returns, so the
/// caller only maps the result to an exit code. Writing runs on its own thread,
/// so neither a slow nor a stalled stdout keeps the loop from handling
/// cancellation.
/// The first termination signal (SIGINT, SIGTERM, or SIGHUP), as the process
/// exit code 128 + signal number.
async fn termination_signal() -> i32 {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let Ok(mut interrupt) = signal(SignalKind::interrupt()) else {
            std::future::pending::<()>().await;
            unreachable!()
        };
        let Ok(mut terminate) = signal(SignalKind::terminate()) else {
            std::future::pending::<()>().await;
            unreachable!()
        };
        let Ok(mut hangup) = signal(SignalKind::hangup()) else {
            std::future::pending::<()>().await;
            unreachable!()
        };

        tokio::select! {
            _ = interrupt.recv() => exit::INTERRUPTED,
            _ = terminate.recv() => exit::TERMINATED,
            _ = hangup.recv() => exit::HUNG_UP,
        }
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;

        exit::INTERRUPTED
    }
}

async fn headless_turn(run: &mut HeadlessRun) -> Result<HeadlessTurn, i32> {
    let HeadlessRun {
        session,
        emitter,
        events,
        format,
        warm_refresh,
        catalog_deadline,
        swarm,
        ..
    } = run;

    let swarm_run = swarm.is_some();
    let cancel = CancellationToken::new();
    let termination = Arc::new(AtomicI32::new(0));
    let mut write_error: Option<i32> = None;

    let output = match OutputWriter::stdout(*format) {
        Ok(output) => output,
        Err(error) => {
            eprintln!("dx: cannot start the output writer: {error}");

            return Err(exit::FAILURE);
        }
    };

    // The token releases the loop even if it is waiting on a stalled output
    // queue. Only the shutdown path pauses members: aborting this task must
    // never interrupt the journal write after a member was marked paused.
    let interrupts = {
        let cancel = cancel.clone();
        let signal_code = Arc::clone(&termination);

        tokio::spawn(async move {
            let code = termination_signal().await;

            signal_code.store(code, Ordering::Relaxed);
            cancel.cancel();
        })
    };

    let (outcome, stop) = match swarm_run {
        // The coordinator's first turn, and then every turn a notice earns it.
        true => {
            let run = match crate::swarm_headless::SwarmRun::new(
                session,
                emitter,
                &output,
                events,
                &cancel,
                &mut write_error,
            ) {
                Ok(run) => run,
                Err(error) => {
                    interrupts.abort();
                    eprintln!("dx: {error}");

                    return Err(exit::FAILURE);
                }
            };
            let (outcome, stop) = run.run().await;

            (outcome, Some(stop))
        }
        false => {
            let mut watchdog = crate::swarm_headless::WatchdogClock::default();
            let outcome = drive_turn(
                session,
                emitter,
                &output,
                events,
                &cancel,
                &mut write_error,
                &mut watchdog,
            )
            .await;

            (outcome, None)
        }
    };

    interrupts.abort();

    // Members that outlive the run have nobody to read their reports, so they
    // are paused rather than left spending money.
    pause_headless_children(&session.agents, emitter).await;

    let mut tail_stalled = false;

    match output.drain_tail(events).await {
        Drain::Queued => {}
        Drain::Closed => write_error = Some(exit::FAILURE),
        Drain::Stalled => {
            eprintln!("dx: warning: output stopped draining; the end of this run was not written");
            tail_stalled = true;
            write_error = Some(exit::FAILURE);
        }
    }

    // A swarm run ends by saying so, and it says so last: everything the run
    // produced is written first, and anything published after it stopped belongs
    // to the journals rather than to this stream. A stalled reader gets no last
    // line at all, because waiting for one is how a stopped reader would keep the
    // process alive.
    if !tail_stalled
        && let Some(stop) = stop
        && let Some(view) = session
            .agents
            .as_ref()
            .and_then(|agents| agents.swarm.view())
    {
        let finished = SequencedEvent {
            seq: emitter.next_seq(),
            event: dx_core::event::AgentEvent::RunFinished {
                stop_reason: stop.reason().to_owned(),
                swarm: dx_core::event::SwarmSummary {
                    name: view.name,
                    phase: view.phase,
                    budget_usd: view.budget_usd,
                    spent_usd: view.spent_usd,
                },
            },
        };

        if !output.send_last(finished).await {
            eprintln!("dx: warning: the output writer did not take the end of this run");
            write_error = Some(exit::FAILURE);
        }
    }

    match output.shutdown().await {
        WriterStop::Flushed => {}
        WriterStop::Failed(error) => {
            eprintln!("dx: cannot write output: {error}");
            write_error = Some(exit::FAILURE);
        }
        WriterStop::Abandoned => eprintln!(
            "dx: warning: the output writer is still stalled; exiting without waiting for it"
        ),
    }

    session.processes.shutdown().await;

    settle_warm_catalog(warm_refresh.take(), *catalog_deadline).await;
    crate::metrics::flush_journal(session.journal.as_ref()).await;

    let code = termination.load(Ordering::Relaxed);

    Ok(HeadlessTurn {
        outcome,
        write_error,
        stop,
        termination: (code != 0).then_some(code),
    })
}

/// Run one root turn, streaming its events, until it ends.
///
/// One path serves the opening turn and every swarm wake turn, so cancellation
/// and a stalled writer behave identically in all of them.
async fn drive_turn(
    session: &mut Session,
    emitter: &EventEmitter,
    output: &OutputWriter,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<SequencedEvent>,
    cancel: &CancellationToken,
    write_error: &mut Option<i32>,
    watchdog: &mut crate::swarm_headless::WatchdogClock,
) -> Result<TurnOutcome, AgentError> {
    let turn = session
        .agent
        .run(&mut session.conversation, emitter, cancel);

    tokio::pin!(turn);

    loop {
        tokio::select! {
            result = &mut turn => return result,
            Some(event) = events.recv() => {
                forward_event(output, cancel, write_error, watchdog, event).await;
            }
        }
    }
}

/// Write one event, and let the swarm's run read the board it publishes.
async fn forward_event(
    output: &OutputWriter,
    cancel: &CancellationToken,
    write_error: &mut Option<i32>,
    watchdog: &mut crate::swarm_headless::WatchdogClock,
    event: SequencedEvent,
) {
    watchdog.observe(&event.event);

    match output.send(event, cancel).await {
        SendOutcome::Queued => {}
        // Cancellation always wins over a stalled writer; the event it released
        // is dropped with the run.
        SendOutcome::Cancelled => {}
        // The writer stopped. Its error is reported by `shutdown`.
        SendOutcome::Closed => {
            *write_error = Some(exit::FAILURE);
            cancel.cancel();
        }
    }
}

/// Let a background catalog refresh settle, reporting it as a warning.
async fn settle_warm_catalog(
    refresh: Option<tokio::task::JoinHandle<Result<providers::Catalog, String>>>,
    deadline: tokio::time::Instant,
) {
    let Some(mut refresh) = refresh else {
        return;
    };

    match tokio::time::timeout_at(deadline, &mut refresh).await {
        Ok(Ok(result)) => report_catalog_result(
            result
                .map(|catalog| (!catalog.warnings.is_empty()).then(|| catalog.warnings.join("; "))),
        ),
        Ok(Err(error)) => eprintln!("dx: warning: model catalog task stopped: {error}"),
        Err(_) => {
            refresh.abort();
            eprintln!("dx: warning: model catalog refresh did not settle by its deadline");
        }
    }
}

/// The process exit code for a finished headless run.
///
/// A write failure wins over the run's own outcome: output the consumer did not
/// receive is a failed run even if the model finished. A swarm run's stop is
/// what decides the rest, because how its last coordinator turn ended is not why
/// the run ended.
fn headless_exit_code(
    outcome: Result<TurnOutcome, AgentError>,
    write_error: Option<i32>,
    stop: Option<crate::swarm_headless::SwarmStop>,
    termination: Option<i32>,
) -> i32 {
    if let Some(code) = termination {
        return code;
    }

    if let Some(code) = write_error {
        return code;
    }

    if let Some(stop) = stop {
        if stop == crate::swarm_headless::SwarmStop::Failed
            && let Err(error) = &outcome
        {
            eprintln!("dx: {error}");
        }

        return stop.exit_code();
    }

    match outcome {
        Ok(turn) if turn.finish == TurnFinish::InputRequired => exit::INPUT_REQUIRED,
        Ok(_) => exit::SUCCESS,
        Err(AgentError::Cancelled) => exit::INTERRUPTED,
        Err(error) => {
            eprintln!("dx: {error}");

            exit::FAILURE
        }
    }
}

fn report_catalog_result(result: Result<Option<String>, String>) {
    match result {
        Ok(Some(warning)) => eprintln!("dx: warning: {warning}"),
        Ok(None) => {}
        Err(error) => eprintln!(
            "dx: warning: could not load model metadata ({error}); using the configured context fallback"
        ),
    }
}

/// Pause any member that outlived a headless run, and say how many.
///
/// A headless run ends when it is done, and nothing it started may keep working
/// after it. The members are paused rather than forgotten or retired: the
/// interruption is journaled, a later `dx resume` restores them without replaying
/// a turn, and finishing a swarm stays the user's own command.
async fn pause_headless_children(
    agents: &Option<Arc<crate::spawner::SpawnerState>>,
    events: &dx_core::event::EventEmitter,
) {
    let Some(state) = agents else {
        return;
    };

    let paused = state.pause_members().await;

    if paused > 0 {
        events
            .send(dx_core::event::AgentEvent::Warning {
                message: format!(
                    "paused {paused} child agent{} when the headless run ended; their worktrees \
                 were kept",
                    if paused == 1 { "" } else { "s" }
                ),
            })
            .await;
    }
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

    if args.json {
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
                    "reasoning_levels": crate::model_select::reasoning_profile(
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
            Ok(text) => println!("{text}"),
            Err(error) => {
                eprintln!("dx: cannot serialize the model list: {error}");

                return exit::FAILURE;
            }
        }
    } else {
        print_model_table(&models);
    }

    let _ = std::io::stdout().flush();

    exit::SUCCESS
}

fn catalog_model_pin(model: &dx_core::ModelInfo) -> String {
    format!(
        "{}:{}",
        model.provider.as_deref().unwrap_or_default(),
        model.id
    )
}

/// Print the merged catalog with copyable billing pins and provider labels.
fn print_model_table(models: &[dx_core::ModelInfo]) {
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

    println!(
        "{:<id$}  {:<provider$}  NAME",
        header[0],
        header[1],
        id = widths[0],
        provider = widths[1]
    );

    for row in &rows {
        if row[2].is_empty() {
            println!(
                "{:<id$}  {:<provider$}",
                row[0],
                row[1],
                id = widths[0],
                provider = widths[1]
            );
        } else {
            println!(
                "{:<id$}  {:<provider$}  {}",
                row[0],
                row[1],
                row[2],
                id = widths[0],
                provider = widths[1]
            );
        }
    }
}

/// Say which provider a run without one of the keys will not reach.
///
/// Absent credentials are not an error while the other provider works, but the
/// omission is worth one line: the user may not know half the catalog is
/// missing.
fn report_provider_warning(routing: &providers::RoutingProvider) {
    for (route, variable) in [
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

/// One row of the session listing.
///
/// Listing a session decodes its whole journal, so the row keeps only the
/// columns the listing prints: holding the decoded conversations alive until
/// the table is written cost memory proportional to every session's history.
struct SessionRow {
    id: SessionId,
    created_at: u64,
    /// Unix seconds of the newest message, never earlier than the header's time.
    last_message_at: u64,
    project_root: PathBuf,
    model: Option<String>,
    mode: Mode,
    messages: usize,
    records: u64,
    title: String,
}

impl SessionRow {
    /// Reduce a decoded session to the row it lists as, or `None` when it holds
    /// no prompt.
    ///
    /// A session with no prompt has nothing to resume, so it is not listed. Its
    /// journal may still exist: a mode change, an attachment, or a queued
    /// follow-up is recorded before the first prompt.
    fn from_loaded(loaded: LoadedSession) -> Option<Self> {
        let LoadedSession {
            header,
            conversation,
            model,
            mode,
            records,
            last_message_at,
            ..
        } = loaded;

        if !session::has_prompt(&conversation) {
            return None;
        }

        Some(Self {
            id: header.id,
            created_at: header.created_at,
            last_message_at: last_message_at.max(header.created_at),
            project_root: header.project_root,
            model,
            mode,
            messages: conversation.messages().len(),
            records,
            title: session::title_from_prompt(&conversation),
        })
    }
}

/// The compact rows for every listed session, newest message first, plus one
/// warning per journal that could not be read.
///
/// A journal that fails to load is reported and skipped rather than failing the
/// whole listing, so one damaged session cannot hide the others.
fn session_rows(paths: &StatePaths) -> std::io::Result<(Vec<SessionRow>, Vec<String>)> {
    let entries = std::fs::read_dir(&paths.sessions)?;
    let mut rows = Vec::new();
    let mut warnings = Vec::new();

    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Ok(id) = SessionId::parse(name) else {
            continue;
        };

        match session::load_read_only(paths, &id) {
            // The row takes what it prints and drops the conversation with it.
            Ok(loaded) => rows.extend(SessionRow::from_loaded(loaded)),
            Err(error) => warnings.push(format!("skipping session {id}: {error}")),
        }
    }

    rows.sort_by(|left, right| {
        right
            .last_message_at
            .cmp(&left.last_message_at)
            .then_with(|| left.id.cmp(&right.id))
    });

    Ok((rows, warnings))
}

fn run_sessions(args: &SessionsArgs, paths: &StatePaths) -> i32 {
    let (rows, warnings) = match session_rows(paths) {
        Ok(listing) => listing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if args.json {
                println!("[]");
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

    if args.json {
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
            Ok(text) => println!("{text}"),
            Err(error) => {
                eprintln!("dx: cannot serialize sessions: {error}");

                return exit::FAILURE;
            }
        }
    } else {
        println!("ID\tLAST\tMESSAGES\tMODE\tMODEL\tROOT\tTITLE");

        for row in &rows {
            println!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                terminal_safe_line(&row.id.to_string()),
                row.last_message_at,
                row.messages,
                row.mode.label(),
                terminal_safe_line(row.model.as_deref().unwrap_or("-")),
                terminal_safe_line(&row.project_root.display().to_string()),
                terminal_safe_line(&row.title)
            );
        }
    }

    exit::SUCCESS
}

fn report_skill_warnings(session: &Session) {
    for warning in session.skills.warnings() {
        eprintln!("dx: warning: {warning}");
    }
}

/// Ask about the project's configuration when it needs a decision, then resolve
/// settings with the outcome.
///
/// The prompt appears only when the project configuration actually asks for
/// authority, so opening an ordinary repository stays silent. Answering is a
/// three-way choice: trust and remember, continue without the project layer for
/// this run, or exit.
async fn trust_gate(
    cli: &Cli,
    startup: &Startup,
    paths: &StatePaths,
    endpoints: &dx_tui::TuiEndpoints,
) -> Result<Settings, i32> {
    let overrides = CliOverrides {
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
            eprintln!("dx: warning: {error}; project configuration is restricted");

            trust::TrustState::Absent
        }
    };

    if recorded.is_trusted() {
        return startup.resolve(overrides, false, ProjectTrust::Trusted);
    }

    // Classify the project snapshot without resolving any layer. The trust
    // answer decides which settings win, and only those should be validated.
    let wanted = startup.snapshot.requires_trust();

    if wanted.is_empty() {
        return startup.resolve(overrides, false, ProjectTrust::Restricted);
    }

    let request = trust_request(startup, &wanted, recorded);
    let outcome = dx_tui::ask(endpoints, request, "Esc restricted").await;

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
            let now = dx_tui::now_seconds();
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
                eprintln!("dx: warning: cannot record the trust decision: {error}");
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrustAnswer {
    Trust,
    Continue,
    Exit,
}

/// The three-way prompt.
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
            startup.root.path.display()
        )
    } else {
        format!(
            "Trust this project?\n{} wants to:",
            startup.root.path.display()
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

            for (path, entry) in projects {
                let age = dx_tui::format_age(entry.trusted_at, dx_tui::now_seconds());

                println!("{path}\ttrusted {age}");
            }

            exit::SUCCESS
        }
        TrustCommand::Revoke(options) => {
            let root = match &options.path {
                Some(path) => match std::fs::canonicalize(path) {
                    Ok(path) => path,
                    Err(error) => {
                        eprintln!("dx: cannot resolve {}: {error}", path.display());

                        return exit::USAGE;
                    }
                },
                None => match discover_root() {
                    Ok((_, root)) => root.path,
                    Err(code) => return code,
                },
            };

            match trust::revoke(paths, &root) {
                Ok(true) => {
                    println!("revoked trust for {}", root.display());

                    exit::SUCCESS
                }
                Ok(false) => {
                    println!("{} was not trusted", root.display());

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
    for warning in catalog.warnings() {
        eprintln!("dx: warning: {warning}");
    }

    if json {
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
            Ok(text) => println!("{text}"),
            Err(error) => {
                eprintln!("dx: cannot serialize the skill list: {error}");

                return exit::FAILURE;
            }
        }
    } else if catalog.skills().is_empty() {
        println!("no skills found");
    } else {
        println!("NAME\tSOURCE\tCOMMIT\tDESCRIPTION");

        for skill in catalog.skills() {
            let commit = skill
                .managed
                .as_ref()
                .map(|managed| short_commit(&managed.commit))
                .unwrap_or("-");

            println!(
                "{}\t{}\t{}\t{}",
                terminal_safe_line(&skill.name),
                skill.source.label(),
                terminal_safe_line(commit),
                terminal_safe_line(&short_description(&skill.description))
            );
        }
    }

    exit::SUCCESS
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
        match ledger(paths).rebuild(paths) {
            Ok(_) => {}
            Err(error) => {
                eprintln!("dx: {error}");

                return exit::FAILURE;
            }
        }
    }

    let snapshot = match metrics::load_snapshot(paths, scope) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            eprintln!("dx: cannot read usage: {error}");

            return exit::FAILURE;
        }
    };

    match args.output_format() {
        OutputFormat::Json => match serde_json::to_string_pretty(&snapshot) {
            Ok(text) => println!("{text}"),
            Err(error) => {
                eprintln!("dx: cannot serialize usage: {error}");

                return exit::FAILURE;
            }
        },
        OutputFormat::Text => print!("{}", render_usage_text(&snapshot)),
    }

    exit::SUCCESS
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
    let unknown_input = totals
        .logical_requests
        .saturating_sub(totals.input_tokens.known());
    let unknown_cost = usage_unknown_cost_count(totals);

    if unknown_input > 0 || unknown_cost > 0 {
        let _ = writeln!(
            text,
            "partial: {unknown_input} request(s) with unknown input, {unknown_cost} with unknown cost"
        );
    }

    if !snapshot.by_model.is_empty() {
        text.push_str("\nBy model:\n");

        for row in &snapshot.by_model {
            let _ = writeln!(
                text,
                "  {}\t{} requests\t{}/{}\t{}",
                terminal_safe_line(&row.model),
                row.totals.logical_requests,
                total_u64_label(&row.totals.input_tokens),
                total_u64_label(&row.totals.output_tokens),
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
        return "$0".to_owned();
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
            parts.push(format!("{} ${}", source.as_str(), value.render()));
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

        assert!(label.contains("reported_usd $0.00042"), "{label}");
        assert!(label.contains("go_allowance $0.0001"), "{label}");
        assert!(label.contains("go_list_cost_fallback $0.0002"), "{label}");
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

        assert_eq!(usage_cost_label(&partial), "reported_usd $0.1 (partial)");

        let mut unknown = UsageTotalsV1 {
            logical_requests: 1,
            ..UsageTotalsV1::default()
        };

        unknown.charges.record(ChargeSource::Unavailable, None);

        assert_eq!(usage_cost_label(&unknown), "unknown");
    }

    #[test]
    fn metrics_export_text_zero_requests_keeps_the_currency_unit() {
        assert_eq!(usage_cost_label(&UsageTotalsV1::default()), "$0");
    }
}

impl Session {
    fn id_string(&self) -> String {
        self.journal
            .as_ref()
            .map(|journal| journal.id().to_string())
            .unwrap_or_default()
    }
}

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

#[cfg(test)]
mod session_rows_tests {
    use super::*;

    use dx_core::message::Message;
    use tempfile::TempDir;

    use crate::session::JournalRecord;

    fn paths(dir: &TempDir) -> StatePaths {
        StatePaths {
            root: dir.path().join("state"),
            sessions: dir.path().join("state/sessions"),
            usage: dir.path().join("state/usage"),
        }
    }

    /// One journal line, framed exactly as the session writer frames it.
    fn line(at: u64, record: JournalRecord) -> String {
        #[derive(serde::Serialize)]
        struct Line {
            v: u64,
            at: u64,
            #[serde(flatten)]
            record: JournalRecord,
        }

        serde_json::to_string(&Line { v: 1, at, record }).unwrap()
    }

    fn header(id: &str, project: &std::path::Path, created_at: u64) -> JournalRecord {
        JournalRecord::Header {
            session_id: id.to_owned(),
            project_root: project.display().to_string(),
            created_at,
            model: Some("openrouter:vendor/test-model".to_owned()),
            mode: Mode::Plan,
        }
    }

    fn message(text: &str) -> JournalRecord {
        JournalRecord::Message {
            queue_id: None,
            message: Message::user_text(text),
        }
    }

    fn write_journal(paths: &StatePaths, id: &str, lines: Vec<String>) {
        let dir = paths.sessions.join(id);

        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("journal.jsonl"), format!("{}\n", lines.join("\n"))).unwrap();
    }

    #[test]
    fn compact_rows_keep_the_listing_order_and_columns() {
        let dir = TempDir::new().unwrap();
        let paths = paths(&dir);
        let project = dir.path().join("project");

        std::fs::create_dir_all(&project).unwrap();

        // The newest message wins over directory order and over creation time.
        write_journal(
            &paths,
            "session-old",
            vec![
                line(10, header("session-old", &project, 10)),
                line(11, message("teach the picker to sort")),
            ],
        );
        write_journal(
            &paths,
            "session-new",
            vec![
                line(20, header("session-new", &project, 20)),
                line(21, message("keep the rows compact\nand drop the history")),
                line(40, message("now review it")),
            ],
        );
        // No prompt anywhere: nothing to resume, so it is not listed. Its mode
        // change is journaled before the first prompt.
        write_journal(
            &paths,
            "session-empty",
            vec![line(50, header("session-empty", &project, 50))],
        );
        // A journal that cannot be decoded is reported and skipped.
        write_journal(&paths, "session-broken", vec!["{not json".to_owned()]);

        let (rows, warnings) = session_rows(&paths).unwrap();

        assert_eq!(
            rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            vec!["session-new", "session-old"]
        );

        let newest = rows.first().unwrap();

        assert_eq!(newest.created_at, 20);
        assert_eq!(newest.last_message_at, 40);
        assert_eq!(newest.project_root, project);
        assert_eq!(
            newest.model.as_deref(),
            Some("openrouter:vendor/test-model")
        );
        assert_eq!(newest.mode, Mode::Plan);
        assert_eq!(newest.messages, 2);
        assert_eq!(newest.records, 3);
        assert_eq!(newest.title, "keep the rows compact");

        assert_eq!(rows[1].title, "teach the picker to sort");
        assert_eq!(rows[1].last_message_at, 11);

        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with("skipping session session-broken: "),
            "{warnings:?}"
        );
    }
}

#[cfg(test)]
mod tests {
    //! Crate-level suites.
    //!
    //! Each of these spans several modules, so none of them belongs beside a single
    //! source file. The crate-root slot for unit tests is `src/tests.rs`; because
    //! there is more than one suite, that slot is this directory module.

    #[cfg(test)]
    mod headless_exit {
        //! Characterization tests for the headless exit-code contract.
        //!
        //! The codes themselves are documented in `exit.rs`; these tables pin which
        //! outcome of a finished turn produces which code, including the precedence
        //! between a failed write and the turn's own result.

        use dx_core::AgentError;
        use dx_core::agent::{TurnFinish, TurnOutcome};

        use crate::exit;
        use crate::headless_exit_code;

        fn turn(finish: TurnFinish) -> TurnOutcome {
            TurnOutcome { steps: 1, finish }
        }

        #[test]
        fn a_finished_headless_run_maps_to_its_documented_exit_code() {
            use crate::swarm_headless::SwarmStop;

            let cases = [
                (Ok(turn(TurnFinish::Stop)), None, None, exit::SUCCESS),
                (Ok(turn(TurnFinish::Length)), None, None, exit::SUCCESS),
                (Ok(turn(TurnFinish::MaxSteps)), None, None, exit::SUCCESS),
                (
                    Ok(turn(TurnFinish::InputRequired)),
                    None,
                    None,
                    exit::INPUT_REQUIRED,
                ),
                (Err(AgentError::Cancelled), None, None, exit::INTERRUPTED),
                (Err(AgentError::EventSinkClosed), None, None, exit::FAILURE),
                (
                    Err(AgentError::Journal("disk full".to_owned())),
                    None,
                    None,
                    exit::FAILURE,
                ),
                (
                    Ok(turn(TurnFinish::Stop)),
                    Some(exit::FAILURE),
                    None,
                    exit::FAILURE,
                ),
                (
                    Ok(turn(TurnFinish::InputRequired)),
                    Some(exit::FAILURE),
                    None,
                    exit::FAILURE,
                ),
                // A swarm run's stop decides, whatever its last turn did.
                (
                    Ok(turn(TurnFinish::Stop)),
                    None,
                    Some(SwarmStop::Done),
                    exit::SUCCESS,
                ),
                (
                    Ok(turn(TurnFinish::Stop)),
                    None,
                    Some(SwarmStop::Quiescent),
                    exit::SUCCESS,
                ),
                (
                    Ok(turn(TurnFinish::Stop)),
                    None,
                    Some(SwarmStop::BudgetExhausted),
                    exit::BUDGET_EXHAUSTED,
                ),
                (
                    Ok(turn(TurnFinish::Stop)),
                    None,
                    Some(SwarmStop::InputRequired),
                    exit::INPUT_REQUIRED,
                ),
                (
                    Ok(turn(TurnFinish::Stop)),
                    None,
                    Some(SwarmStop::Interrupted),
                    exit::INTERRUPTED,
                ),
                (
                    Ok(turn(TurnFinish::Stop)),
                    None,
                    Some(SwarmStop::Failed),
                    exit::FAILURE,
                ),
                // A write failure still wins over the swarm's own reason.
                (
                    Ok(turn(TurnFinish::Stop)),
                    Some(exit::FAILURE),
                    Some(SwarmStop::BudgetExhausted),
                    exit::FAILURE,
                ),
            ];

            for (outcome, write_error, stop, expected) in cases {
                let described = format!(
                    "outcome {outcome:?} with write_error {write_error:?} and stop {stop:?}"
                );

                assert_eq!(
                    headless_exit_code(outcome, write_error, stop, None),
                    expected,
                    "{described}"
                );
            }

            assert_eq!(
                headless_exit_code(
                    Err(AgentError::Cancelled),
                    Some(exit::FAILURE),
                    Some(crate::swarm_headless::SwarmStop::Interrupted),
                    Some(143),
                ),
                143,
                "a termination signal owns the exit code after graceful cleanup"
            );
        }
    }
    #[cfg(test)]
    mod journal_read {
        //! Characterization tests for the journal readers.
        //!
        //! Resume, session listing, recall, and prompt history all read the same JSONL
        //! journal, but each keeps its own recovery policy and its own idea of which
        //! user messages count as prompts. These tables pin the observable behavior of
        //! every reader against one journal body, so shared framing and classification
        //! cannot quietly change one consumer while another stays as it was.

        use std::path::{Path, PathBuf};

        use dx_tools::recall::{RecallReport, RecallRequest, RecallScope, SessionRecall};

        use crate::history::prompt_history;
        use crate::recall::{JournalRecall, RecallLimits};
        use crate::session::{SessionError, SessionId, has_prompt, load_read_only, summaries};
        use crate::state::StatePaths;

        struct Fixture {
            dir: tempfile::TempDir,
        }

        impl Fixture {
            fn new() -> Self {
                Self {
                    dir: tempfile::TempDir::new().expect("temp dir"),
                }
            }

            fn paths(&self) -> StatePaths {
                StatePaths {
                    root: self.dir.path().join("state"),
                    sessions: self.dir.path().join("state/sessions"),
                    usage: self.dir.path().join("state/usage"),
                }
            }

            fn project(&self) -> PathBuf {
                let project = self.dir.path().join("project");

                std::fs::create_dir_all(&project).expect("project dir");

                project
            }

            fn write(&self, paths: &StatePaths, id: &str, body: &str) {
                std::fs::create_dir_all(paths.session_dir(id)).expect("session dir");
                std::fs::write(paths.journal_path(id), body).expect("journal");
            }
        }

        fn header(id: &str, root: &Path) -> String {
            format!(
                "{}\n",
                serde_json::json!({
                    "v": 1,
                    "at": 1_000,
                    "kind": "header",
                    "session_id": id,
                    "project_root": root.display().to_string(),
                    "created_at": 1_000,
                    "model": "vendor/model",
                    "mode": "coding",
                })
            )
        }

        fn record(at: u64, role: &str, text: &str) -> String {
            format!(
                "{}\n",
                serde_json::json!({
                    "v": 1,
                    "at": at,
                    "kind": "message",
                    "message": {
                        "role": role,
                        "content": [{ "kind": "text", "text": text }],
                    },
                })
            )
        }

        fn listed_titles(paths: &StatePaths) -> Vec<String> {
            summaries(paths)
                .into_iter()
                .map(|listing| listing.title)
                .collect()
        }

        fn recall(paths: &StatePaths, project_root: &Path) -> RecallReport {
            JournalRecall::new(paths.clone(), RecallLimits::default())
                .search(&RecallRequest {
                    query: "needle".to_owned(),
                    scope: RecallScope::Project,
                    limit: 6,
                    project_root: project_root.to_path_buf(),
                    current_session: None,
                })
                .expect("search")
        }

        struct Case {
            /// Write the journal and return what each reader should make of it.
            fixture: Fixture,
            paths: StatePaths,
            project: PathBuf,
        }

        impl Case {
            fn new() -> Self {
                let fixture = Fixture::new();
                let paths = fixture.paths();
                let project = fixture.project();

                Self {
                    fixture,
                    paths,
                    project,
                }
            }

            fn id(&self) -> SessionId {
                SessionId::parse("session-a").expect("session id")
            }

            fn write(&self, body: &str) {
                self.fixture.write(&self.paths, self.id().as_str(), body);
            }
        }

        /// How the readers treat one journaled user message holding `text`.
        struct PromptCase {
            name: &'static str,
            role: &'static str,
            text: &'static str,
            /// Whether resume finds a prompt in the loaded conversation.
            resume_prompt: bool,
            /// The title the session listing derives, or `None` when it skips the
            /// session.
            listed_title: Option<&'static str>,
            history: &'static [&'static str],
            recall_hits: usize,
            recall_title: Option<&'static str>,
        }

        #[test]
        fn each_reader_decides_for_itself_whether_a_message_is_a_prompt() {
            let cases = [
                PromptCase {
                    name: "typed prompt",
                    role: "user",
                    text: "find the needle",
                    resume_prompt: true,
                    listed_title: Some("find the needle"),
                    history: &["find the needle"],
                    recall_hits: 2,
                    recall_title: Some("find the needle"),
                },
                PromptCase {
                    name: "loaded skill wrapper",
                    role: "user",
                    text: "<skill name=\"review\">\ncheck the needle\n</skill>",
                    resume_prompt: false,
                    listed_title: None,
                    history: &[],
                    recall_hits: 0,
                    recall_title: None,
                },
                PromptCase {
                    name: "child agent notice",
                    role: "user",
                    text: "<agent_notice agent=\"a1\" status=\"completed\">\nfound the needle\n</agent_notice>",
                    resume_prompt: true,
                    listed_title: Some("<agent_notice agent=\"a1\" status=\"completed\">"),
                    history: &[],
                    recall_hits: 2,
                    recall_title: Some("<agent_notice agent=\"a1\" status=\"completed\">"),
                },
                PromptCase {
                    name: "process notice",
                    role: "user",
                    text: "<process_notice id=\"p1\" state=\"exited\" code=\"0\">\nneedle done\n</process_notice>",
                    resume_prompt: true,
                    listed_title: Some("<process_notice id=\"p1\" state=\"exited\" code=\"0\">"),
                    history: &[],
                    recall_hits: 2,
                    recall_title: Some("<process_notice id=\"p1\" state=\"exited\" code=\"0\">"),
                },
                PromptCase {
                    name: "blank text",
                    role: "user",
                    text: "   \n\t",
                    resume_prompt: false,
                    listed_title: None,
                    history: &[],
                    recall_hits: 0,
                    recall_title: None,
                },
                PromptCase {
                    name: "system text",
                    role: "system",
                    text: "find the needle",
                    resume_prompt: false,
                    listed_title: None,
                    history: &[],
                    recall_hits: 0,
                    recall_title: None,
                },
            ];

            for case in cases {
                let case_fixture = Case::new();

                case_fixture.write(&format!(
                    "{}{}{}",
                    header(case_fixture.id().as_str(), &case_fixture.project),
                    record(1_001, case.role, case.text),
                    record(1_002, "assistant", "the needle is fine"),
                ));

                let loaded = load_read_only(&case_fixture.paths, &case_fixture.id())
                    .unwrap_or_else(|error| panic!("{}: resume failed: {error}", case.name));

                assert_eq!(
                    has_prompt(&loaded.conversation),
                    case.resume_prompt,
                    "{}: resume",
                    case.name
                );

                let listed = listed_titles(&case_fixture.paths);

                match case.listed_title {
                    Some(title) => {
                        assert_eq!(listed, vec![title.to_owned()], "{}: listing", case.name)
                    }
                    None => assert!(listed.is_empty(), "{}: listing {listed:?}", case.name),
                }

                assert_eq!(
                    prompt_history(&case_fixture.paths, &case_fixture.project, None),
                    case.history,
                    "{}: history",
                    case.name
                );

                let report = recall(&case_fixture.paths, &case_fixture.project);

                assert_eq!(
                    report.hits.len(),
                    case.recall_hits,
                    "{}: recall {report:?}",
                    case.name
                );
                assert_eq!(
                    report.hits.first().map(|hit| hit.title.as_str()),
                    case.recall_title,
                    "{}: recall title {report:?}",
                    case.name
                );
            }
        }

        /// How the readers recover from a damaged journal.
        struct DamageCase {
            name: &'static str,
            body: String,
            /// `Some` when resume accepts the journal, holding whether it finds a
            /// prompt; `None` when resume rejects it as corrupt.
            resume: Option<bool>,
            /// The line resume reports for a corrupt journal.
            corrupt_line: Option<usize>,
            listed: bool,
            history: &'static [&'static str],
            recall_hits: usize,
        }

        #[test]
        fn each_reader_recovers_from_a_damaged_journal_by_its_own_policy() {
            let fixture = Fixture::new();
            let project = fixture.project();
            let id = "session-a";
            let header_line = header(id, &project);
            let prompt = record(1_001, "user", "find the needle");
            let reply = record(1_002, "assistant", "the needle is fine");
            let clean = format!("{header_line}{prompt}{reply}");
            let unterminated_prompt = prompt.trim_end_matches('\n');

            let cases = [
                DamageCase {
                    name: "clean journal",
                    body: clean.clone(),
                    resume: Some(true),
                    corrupt_line: None,
                    listed: true,
                    history: &["find the needle"],
                    recall_hits: 2,
                },
                DamageCase {
                    name: "blank line between records",
                    body: format!("{header_line}\n{prompt}{reply}"),
                    resume: Some(true),
                    corrupt_line: None,
                    listed: false,
                    history: &["find the needle"],
                    recall_hits: 2,
                },
                DamageCase {
                    name: "unparsable record before the prompt",
                    body: format!("{header_line}{{not json}}\n{prompt}{reply}"),
                    resume: None,
                    corrupt_line: Some(2),
                    listed: false,
                    history: &["find the needle"],
                    recall_hits: 2,
                },
                DamageCase {
                    name: "unparsable record after the prompt",
                    body: format!("{clean}{{not json}}\n"),
                    resume: None,
                    corrupt_line: Some(4),
                    listed: true,
                    history: &["find the needle"],
                    recall_hits: 2,
                },
                DamageCase {
                    name: "torn record at the end",
                    body: format!(
                        "{header_line}{prompt}{reply}{{\"v\":1,\"kind\":\"message\",\"message\":{{\"role\":\"user\""
                    ),
                    resume: None,
                    corrupt_line: Some(4),
                    listed: true,
                    history: &["find the needle"],
                    recall_hits: 2,
                },
                DamageCase {
                    name: "final prompt without a newline",
                    body: format!("{header_line}{unterminated_prompt}"),
                    resume: Some(true),
                    corrupt_line: None,
                    listed: false,
                    history: &[],
                    recall_hits: 0,
                },
            ];

            for case in cases {
                let fixture = Fixture::new();
                let paths = fixture.paths();
                let id = SessionId::parse(id).expect("session id");

                fixture.write(&paths, id.as_str(), &case.body);

                let loaded = load_read_only(&paths, &id);

                match (case.resume, loaded) {
                    (None, Err(SessionError::Corrupt { line, .. })) => {
                        assert_eq!(Some(line), case.corrupt_line, "{}: corrupt line", case.name)
                    }
                    (Some(prompt), Ok(loaded)) => {
                        assert_eq!(
                            has_prompt(&loaded.conversation),
                            prompt,
                            "{}: resume",
                            case.name
                        );
                    }
                    (expected, actual) => panic!(
                        "{}: expected resume {expected:?}, got {:?}",
                        case.name,
                        actual.map(|_| ()).map_err(|error| error.to_string())
                    ),
                }

                let listed = listed_titles(&paths);

                assert_eq!(
                    !listed.is_empty(),
                    case.listed,
                    "{}: listing {listed:?}",
                    case.name
                );

                assert_eq!(
                    prompt_history(&paths, &project, None),
                    case.history,
                    "{}: history",
                    case.name
                );

                let report = recall(&paths, &project);

                assert_eq!(
                    report.hits.len(),
                    case.recall_hits,
                    "{}: recall {report:?}",
                    case.name
                );
            }
        }
    }
}
