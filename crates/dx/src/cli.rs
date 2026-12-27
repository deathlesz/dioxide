//! Command-line surface.

use std::path::PathBuf;

use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use clap_complete::aot::{Shell, generate};

#[derive(Debug, Parser)]
#[command(
    name = "dx",
    disable_version_flag = true,
    about = "Breathe out code.",
    long_about = "dx is a coding agent for the terminal. Run `dx` for the full-screen interface, \
                  or `dx run` for headless execution that streams text or versioned JSONL events."
)]
pub struct Cli {
    /// Print version information.
    #[arg(short = 'V', long, action = clap::ArgAction::SetTrue)]
    pub version: bool,

    /// Include revision, architecture, worker, and sandbox details.
    #[arg(short = 'v', long, requires = "version")]
    pub verbose: bool,

    /// Configuration file that overrides project, user, and system settings.
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Log level for diagnostics (error, warn, info, debug, trace). The
    /// full-screen interface writes them to `$XDG_STATE_HOME/dx/logs/dx.log`
    /// so they cannot overwrite the dashboard; other commands use stderr.
    #[arg(long, global = true, value_name = "LEVEL", env = "DX_LOG")]
    pub log: Option<String>,

    /// Resume an existing session by id. New invocations start a new session.
    #[arg(long, global = true, value_name = "ID")]
    pub resume: Option<String>,

    /// Continue the most recent saved session for this project.
    #[arg(long = "continue", global = true, conflicts_with = "resume")]
    pub continue_session: bool,

    /// Operation mode. Only explicit user input can change it.
    #[arg(long, global = true, value_enum, value_name = "MODE")]
    pub mode: Option<ModeArg>,

    /// Model pin in route:model-id form. Overrides `DX_MODEL` and
    /// `provider.model` for this run.
    #[arg(long, global = true, value_name = "MODEL")]
    pub model: Option<String>,

    /// Trust this project's configuration for this invocation only. Use only
    /// with projects you trust. The decision is not saved.
    ///
    /// Project configuration may define MCP servers, set the LiteLLM gateway
    /// URL, or change the network proxy.
    #[arg(long, global = true)]
    pub trust_project: bool,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run one prompt without the full-screen interface.
    Run(RunArgs),

    /// List the models the configured account can use.
    Models(ModelsArgs),

    /// Sign in to a provider.
    Login {
        #[arg(value_enum)]
        provider: LoginProvider,

        /// Gateway base URL for `litellm`; other routes reject it.
        #[arg(long, value_name = "URL")]
        url: Option<String>,
    },

    /// Remove a local credential.
    Logout {
        #[arg(value_enum)]
        provider: LoginProvider,
    },

    /// List saved sessions without contacting the provider.
    Sessions(SessionsArgs),

    /// Show historical token and cost totals without contacting the provider.
    Usage(UsageArgs),

    /// List, install, or update skills without contacting the provider.
    Skills(SkillsArgs),

    /// Inspect or revoke per-project trust decisions.
    Trust(TrustArgs),

    /// Show, validate, or edit configuration without contacting the provider.
    Config(ConfigArgs),

    /// Diagnose the sandbox, credentials, terminal, configuration, and MCP servers.
    Doctor(DoctorArgs),

    /// Generate shell completions for Bash, Zsh, or Fish.
    #[command(alias = "completion")]
    Completions(CompletionsArgs),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum LoginProvider {
    /// Browser sign-in for a ChatGPT subscription.
    Chatgpt,
    /// Masked API-key entry for OpenRouter.
    Openrouter,
    /// Masked API-key entry for OpenCode Go.
    OpencodeGo,
    /// Gateway URL and masked API-key entry for LiteLLM.
    Litellm,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// Prompt text. Use `-` to read the prompt from stdin; stdin is also read
    /// when no prompt is given.
    pub prompt: Option<String>,

    /// Output format written to stdout.
    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    pub format: OutputFormat,

    /// Maximum model steps in the turn. Unlimited when omitted.
    #[arg(long, value_name = "N")]
    pub max_steps: Option<u32>,

    /// Attach an image to the prompt. The file is copied into session storage.
    #[arg(long, value_name = "PATH")]
    pub attach: Vec<PathBuf>,

    /// Load a skill before the prompt. Repeatable and applied in order.
    #[arg(long, value_name = "NAME")]
    pub skill: Vec<String>,
}

#[derive(Debug, Args)]
pub struct ModelsArgs {
    /// Emit a JSON array instead of one model per line.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct SessionsArgs {
    /// Emit JSON where supported: the session list, show output, or an export
    /// when `--format` is omitted.
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Option<SessionsCommand>,
}

#[derive(Debug, Subcommand)]
pub enum SessionsCommand {
    /// Show one saved session and its transcript.
    Show(SessionsShowArgs),

    /// Export one saved session as Markdown or JSON.
    Export(SessionsExportArgs),

    /// Delete one saved session.
    Delete(SessionsDeleteArgs),

    /// Delete saved sessions with prompts that have not changed since a cutoff.
    Prune(SessionsPruneArgs),
}

#[derive(Debug, Args)]
pub struct SessionsShowArgs {
    /// Session identifier.
    pub id: String,
}

#[derive(Debug, Args)]
pub struct SessionsExportArgs {
    /// Session identifier.
    pub id: String,

    /// Export format written to stdout (default: markdown). Overrides `--json`.
    #[arg(long, value_enum)]
    pub format: Option<SessionExportArg>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SessionExportArg {
    /// Human-readable Markdown transcript.
    Markdown,
    /// Structured JSON with metadata, messages, and reasoning.
    Json,
}

#[derive(Debug, Args)]
pub struct SessionsDeleteArgs {
    /// Session identifier.
    pub id: String,

    /// Skip the confirmation prompt. Required when stdin is not a terminal.
    #[arg(long)]
    pub yes: bool,
}

#[derive(Debug, Args)]
pub struct SessionsPruneArgs {
    /// Delete prompt-bearing sessions whose newest message is older than this
    /// many days.
    #[arg(long, value_name = "DAYS", default_value_t = 30)]
    pub older_than: u64,

    /// Skip the confirmation prompt. Required when stdin is not a terminal.
    #[arg(long)]
    pub yes: bool,
}

#[derive(Debug, Args)]
pub struct UsageArgs {
    /// Output format written to stdout: a readable report or the v1 snapshot.
    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    pub format: OutputFormat,

    /// Shorthand for `--format json`; emits the same snapshot schema.
    #[arg(long = "json", hide = true)]
    pub json_alias: bool,

    /// Show one session's history instead of all locally recorded sessions.
    #[arg(long, value_name = "ID")]
    pub session: Option<String>,

    /// Rebuild totals from session journals before printing.
    #[arg(long)]
    pub rebuild: bool,
}

impl UsageArgs {
    pub fn output_format(&self) -> OutputFormat {
        if self.json_alias {
            OutputFormat::Json
        } else {
            self.format
        }
    }
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Output format written to stdout: readable rows or the versioned JSON report.
    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    pub format: OutputFormat,

    /// Shorthand for `--format json`; emits the versioned diagnosis report.
    #[arg(long = "json")]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct CompletionsArgs {
    /// Shell to generate completions for.
    #[arg(value_enum)]
    pub shell: CompletionShell,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CompletionShell {
    Bash,
    Zsh,
    Fish,
}

impl DoctorArgs {
    pub fn output_format(&self) -> OutputFormat {
        if self.json {
            OutputFormat::Json
        } else {
            self.format
        }
    }
}

const ALL_GLOBALS: &[&str] = &[
    "config",
    "log",
    "resume",
    "continue_session",
    "mode",
    "model",
    "trust_project",
];
const LOG_GLOBAL: &[&str] = &["log"];
const CONFIG_LOG: &[&str] = &["config", "log"];
const CONFIG_LOG_TRUST: &[&str] = &["config", "log", "trust_project"];
const CONFIG_LOG_MODE_MODEL_TRUST: &[&str] = &["config", "log", "mode", "model", "trust_project"];
const CONFIG_LOG_MODEL_TRUST: &[&str] = &["config", "log", "model", "trust_project"];

/// Parse arguments with global options hidden where they have no effect.
pub fn parse() -> Cli {
    let command = scoped_command();
    let matches = command.get_matches();

    Cli::from_arg_matches(&matches).unwrap_or_else(|error| error.exit())
}

/// Render one shell completion script from the same scoped command surface.
pub fn render_completions(shell: CompletionShell) -> String {
    let mut command = completion_command();
    let mut out = Vec::new();
    let shell = match shell {
        CompletionShell::Bash => Shell::Bash,
        CompletionShell::Zsh => Shell::Zsh,
        CompletionShell::Fish => Shell::Fish,
    };

    generate(shell, &mut command, "dx", &mut out);

    String::from_utf8(out).expect("generated completion scripts are UTF-8")
}

/// Reject global options a command would otherwise accept and ignore.
pub fn validate_global_options(cli: &Cli) -> Result<(), String> {
    let path = command_path(cli);
    let allowed = allowed_global_ids(&path);

    for (id, used) in [
        ("config", cli.config.is_some()),
        ("resume", cli.resume.is_some()),
        ("continue_session", cli.continue_session),
        ("mode", cli.mode.is_some()),
        ("model", cli.model.is_some()),
        ("trust_project", cli.trust_project),
    ] {
        if !used || allowed.contains(&id) {
            continue;
        }

        let label = command_label(&path);
        let flag = match id {
            "config" => "--config",
            "resume" => "--resume",
            "continue_session" => "--continue",
            "mode" => "--mode",
            "model" => "--model",
            "trust_project" => "--trust-project",
            _ => unreachable!("unknown global option id"),
        };

        return Err(format!(
            "{flag} is not supported by `{label}`; see `{label} --help`"
        ));
    }

    Ok(())
}

fn scoped_command() -> clap::Command {
    let mut command = Cli::command();
    command.build();

    scope_globals(command, &mut Vec::new())
}

fn scope_globals(command: clap::Command, path: &mut Vec<String>) -> clap::Command {
    let parts: Vec<&str> = path.iter().map(String::as_str).collect();
    let allowed = allowed_global_ids(&parts);
    let command = command.mut_args(|arg| {
        let id = arg.get_id().as_str();

        if ALL_GLOBALS.contains(&id) && !allowed.contains(&id) {
            arg.hide(true)
        } else {
            arg
        }
    });

    command.mut_subcommands(|sub| {
        path.push(sub.get_name().to_owned());
        let scoped = scope_globals(sub, path);
        path.pop();

        scoped
    })
}

/// Completion generators read every argument and ignore `hide`, so rebuild
/// the command with only each subcommand's applicable global options.
fn completion_command() -> clap::Command {
    let base = Cli::command();
    let globals: Vec<clap::Arg> = base
        .get_arguments()
        .filter(|arg| ALL_GLOBALS.contains(&arg.get_id().as_str()))
        .cloned()
        .collect();
    let root = base.mut_args(|arg| {
        if ALL_GLOBALS.contains(&arg.get_id().as_str()) {
            arg.global(false)
        } else {
            arg
        }
    });

    attach_completion_globals(root, &mut Vec::new(), &globals)
}

fn attach_completion_globals(
    command: clap::Command,
    path: &mut Vec<String>,
    globals: &[clap::Arg],
) -> clap::Command {
    let parts: Vec<&str> = path.iter().map(String::as_str).collect();
    let allowed = allowed_global_ids(&parts);
    let mut command = command;

    if !path.is_empty() {
        for arg in globals {
            if allowed.contains(&arg.get_id().as_str()) {
                command = command.arg(arg.clone().global(false));
            }
        }
    }

    command.mut_subcommands(|sub| {
        path.push(sub.get_name().to_owned());
        let scoped = attach_completion_globals(sub, path, globals);
        path.pop();

        scoped
    })
}

fn allowed_global_ids(path: &[&str]) -> &'static [&'static str] {
    match path {
        [] | ["run"] => ALL_GLOBALS,
        ["models"] | ["skills", ..] => CONFIG_LOG_TRUST,
        ["login"] | ["login", "chatgpt"] | ["login", "litellm"] => CONFIG_LOG_TRUST,
        ["logout", ..] => CONFIG_LOG,
        ["config", "show"] | ["config", "validate"] => CONFIG_LOG_MODE_MODEL_TRUST,
        ["doctor", ..] => CONFIG_LOG_MODEL_TRUST,
        _ => LOG_GLOBAL,
    }
}

fn command_path(cli: &Cli) -> Vec<&'static str> {
    match &cli.command {
        None => Vec::new(),
        Some(Command::Run(_)) => vec!["run"],
        Some(Command::Models(_)) => vec!["models"],
        Some(Command::Login { provider, .. }) => vec!["login", provider_name(*provider)],
        Some(Command::Logout { provider }) => vec!["logout", provider_name(*provider)],
        Some(Command::Sessions(args)) => match &args.command {
            None => vec!["sessions"],
            Some(SessionsCommand::Show(_)) => vec!["sessions", "show"],
            Some(SessionsCommand::Export(_)) => vec!["sessions", "export"],
            Some(SessionsCommand::Delete(_)) => vec!["sessions", "delete"],
            Some(SessionsCommand::Prune(_)) => vec!["sessions", "prune"],
        },
        Some(Command::Usage(_)) => vec!["usage"],
        Some(Command::Skills(args)) => match &args.command {
            SkillsCommand::List(_) => vec!["skills", "list"],
            SkillsCommand::Install(_) => vec!["skills", "install"],
            SkillsCommand::Update(_) => vec!["skills", "update"],
        },
        Some(Command::Trust(args)) => match &args.command {
            TrustCommand::List => vec!["trust", "list"],
            TrustCommand::Revoke(_) => vec!["trust", "revoke"],
        },
        Some(Command::Config(args)) => match &args.command {
            ConfigCommand::Show => vec!["config", "show"],
            ConfigCommand::Path => vec!["config", "path"],
            ConfigCommand::Validate => vec!["config", "validate"],
            ConfigCommand::Edit => vec!["config", "edit"],
            ConfigCommand::Init => vec!["config", "init"],
            ConfigCommand::Set(_) => vec!["config", "set"],
            ConfigCommand::Unset(_) => vec!["config", "unset"],
        },
        Some(Command::Doctor(_)) => vec!["doctor"],
        Some(Command::Completions(_)) => vec!["completions"],
    }
}

fn command_label(path: &[&str]) -> String {
    if path.is_empty() {
        "dx".to_owned()
    } else {
        format!("dx {}", path.join(" "))
    }
}

fn provider_name(provider: LoginProvider) -> &'static str {
    match provider {
        LoginProvider::Chatgpt => "chatgpt",
        LoginProvider::Openrouter => "openrouter",
        LoginProvider::OpencodeGo => "opencode-go",
        LoginProvider::Litellm => "litellm",
    }
}

#[derive(Debug, Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub command: ConfigCommand,
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Show effective settings, their sources, ignored settings, and trust.
    Show,

    /// Print the user configuration file path.
    Path,

    /// Check the effective configuration.
    Validate,

    /// Open the user configuration in $VISUAL or $EDITOR.
    Edit,

    /// Create the user configuration file if it is missing.
    Init,

    /// Set one scalar setting in the user configuration.
    Set(ConfigSetArgs),

    /// Remove one scalar setting from the user configuration.
    Unset(ConfigUnsetArgs),
}

#[derive(Debug, Args)]
pub struct ConfigSetArgs {
    /// Dotted setting name, for example `provider.model`.
    pub key: String,

    /// New value; strings are written unquoted on the command line.
    pub value: String,
}

#[derive(Debug, Args)]
pub struct ConfigUnsetArgs {
    /// Dotted setting name, for example `provider.model`.
    pub key: String,
}

#[derive(Debug, Args)]
pub struct TrustArgs {
    #[command(subcommand)]
    pub command: TrustCommand,
}

#[derive(Debug, Subcommand)]
pub enum TrustCommand {
    /// List trusted projects.
    List,

    /// Revoke the trust decision for a project.
    Revoke(TrustRevokeArgs),
}

#[derive(Debug, Args)]
pub struct TrustRevokeArgs {
    /// Project root to distrust. Defaults to the current project.
    pub path: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct SkillsArgs {
    #[command(subcommand)]
    pub command: SkillsCommand,
}

#[derive(Debug, Subcommand)]
pub enum SkillsCommand {
    /// List discovered skills.
    List(SkillsListArgs),

    /// Install a skill from a Git repository.
    Install(SkillsInstallArgs),

    /// Update a skill that dx installed.
    Update(SkillsUpdateArgs),
}

#[derive(Debug, Args)]
pub struct SkillsListArgs {
    /// Emit a JSON array instead of a table.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct SkillsInstallArgs {
    /// Git repository URL or path.
    pub source: String,

    /// Revision to check out; the resolved commit is recorded either way.
    #[arg(long, value_name = "REV")]
    pub rev: Option<String>,

    /// Subdirectory inside the repository that holds the skill.
    #[arg(long, value_name = "PATH")]
    pub subdir: Option<String>,

    /// Directory name for the installed skill.
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,

    /// Install under <project-root>/.dx/skills instead of the user directory.
    #[arg(long)]
    pub project: bool,
}

#[derive(Debug, Args)]
pub struct SkillsUpdateArgs {
    /// Name of a discovered skill that dx installed.
    pub name: String,

    /// Move to this revision instead of the recorded one or the default branch.
    #[arg(long, value_name = "REV")]
    pub rev: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ModeArg {
    Coding,
    Plan,
}

impl From<ModeArg> for dx_core::policy::Mode {
    fn from(value: ModeArg) -> Self {
        match value {
            ModeArg::Coding => Self::Coding,
            ModeArg::Plan => Self::Plan,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    /// Human-readable streaming text.
    Text,

    /// One versioned JSON event per line.
    Json,
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{Cli, Command, OutputFormat};

    #[test]
    fn bare_invocation_launches_the_tui() {
        let cli = Cli::try_parse_from(["dx"]).expect("parses");

        assert!(cli.command.is_none());
    }

    #[test]
    fn run_defaults_to_text_output() {
        let cli = Cli::try_parse_from(["dx", "run", "hello"]).expect("parses");

        let Some(Command::Run(args)) = cli.command else {
            panic!("expected the run subcommand");
        };

        assert_eq!(args.format, OutputFormat::Text);
        assert_eq!(args.prompt.as_deref(), Some("hello"));
    }

    #[test]
    fn run_accepts_json_and_run_options() {
        let cli = Cli::try_parse_from([
            "dx",
            "run",
            "go",
            "--format",
            "json",
            "--model",
            "vendor/model",
            "--max-steps",
            "4",
        ])
        .expect("parses");

        let Some(Command::Run(args)) = cli.command else {
            panic!("expected the run subcommand");
        };

        assert_eq!(args.format, OutputFormat::Json);
        assert_eq!(cli.model.as_deref(), Some("vendor/model"));
        assert_eq!(args.max_steps, Some(4));
    }

    #[test]
    fn model_is_a_global_option_for_the_tui_and_every_subcommand() {
        let cli = Cli::try_parse_from(["dx", "--model", "litellm:vendor/model"]).expect("parses");
        assert!(cli.command.is_none());
        assert_eq!(cli.model.as_deref(), Some("litellm:vendor/model"));

        let cli = Cli::try_parse_from([
            "dx",
            "--resume",
            "session-1",
            "--model",
            "litellm:vendor/model",
        ])
        .expect("parses");
        assert_eq!(cli.resume.as_deref(), Some("session-1"));
        assert_eq!(cli.model.as_deref(), Some("litellm:vendor/model"));

        let cli =
            Cli::try_parse_from(["dx", "run", "go", "--model", "vendor/model"]).expect("parses");
        assert_eq!(cli.model.as_deref(), Some("vendor/model"));
        assert!(matches!(cli.command, Some(Command::Run(_))));
    }

    #[test]
    fn removed_authorization_flags_are_rejected() {
        for flag in ["--allow-dangerous", "--autonomous"] {
            let error = Cli::try_parse_from(["dx", "run", "go", flag]).expect_err("rejected");

            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::UnknownArgument,
                "{flag}"
            );
        }
    }

    #[test]
    fn models_defaults_to_plain_output() {
        let cli = Cli::try_parse_from(["dx", "models"]).expect("parses");

        let Some(Command::Models(args)) = cli.command else {
            panic!("expected the models subcommand");
        };

        assert!(!args.json);
    }

    #[test]
    fn login_and_logout_accept_every_credential_route() {
        use super::LoginProvider;

        for (argument, expected) in [
            ("chatgpt", LoginProvider::Chatgpt),
            ("openrouter", LoginProvider::Openrouter),
            ("opencode-go", LoginProvider::OpencodeGo),
            ("litellm", LoginProvider::Litellm),
        ] {
            for subcommand in ["login", "logout"] {
                let cli = Cli::try_parse_from(["dx", subcommand, argument]).expect("parses");

                let provider = match cli.command {
                    Some(Command::Login { provider, .. }) | Some(Command::Logout { provider }) => {
                        provider
                    }
                    other => panic!("expected a credential command, got {other:?}"),
                };

                assert_eq!(provider, expected, "{subcommand} {argument}");
            }
        }

        // Only `dx login` takes `--url`, and only for a route that has an endpoint.
        let cli =
            Cli::try_parse_from(["dx", "login", "litellm", "--url", "host:4000"]).expect("parses");
        assert!(matches!(
            cli.command,
            Some(Command::Login { url: Some(ref url), .. }) if url == "host:4000"
        ));
        let error = Cli::try_parse_from(["dx", "logout", "litellm", "--url", "host:4000"])
            .expect_err("logout takes no url");
        assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);

        // The first-party OpenAI API-key route stays retired.
        let error = Cli::try_parse_from(["dx", "login", "openai"]).expect_err("rejected");

        assert_eq!(error.kind(), clap::error::ErrorKind::InvalidValue);
    }

    #[test]
    fn config_subcommands_parse() {
        for (arguments, expected) in [
            (vec!["dx", "config", "show"], "show"),
            (vec!["dx", "config", "path"], "path"),
            (vec!["dx", "config", "validate"], "validate"),
            (vec!["dx", "config", "edit"], "edit"),
            (vec!["dx", "config", "init"], "init"),
        ] {
            let cli = Cli::try_parse_from(arguments).expect("parses");
            let Some(Command::Config(args)) = cli.command else {
                panic!("expected config command");
            };
            let actual = match args.command {
                super::ConfigCommand::Show => "show",
                super::ConfigCommand::Path => "path",
                super::ConfigCommand::Validate => "validate",
                super::ConfigCommand::Edit => "edit",
                super::ConfigCommand::Init => "init",
                _ => panic!("unexpected config subcommand"),
            };
            assert_eq!(actual, expected);
        }

        let Some(Command::Config(super::ConfigArgs {
            command: super::ConfigCommand::Set(args),
        })) = Cli::try_parse_from([
            "dx",
            "config",
            "set",
            "provider.model",
            "openrouter:vendor/model",
        ])
        .unwrap()
        .command
        else {
            panic!("expected config set");
        };
        assert_eq!(args.key, "provider.model");
        assert_eq!(args.value, "openrouter:vendor/model");

        let Some(Command::Config(super::ConfigArgs {
            command: super::ConfigCommand::Unset(args),
        })) = Cli::try_parse_from(["dx", "config", "unset", "provider.model"])
            .unwrap()
            .command
        else {
            panic!("expected config unset");
        };
        assert_eq!(args.key, "provider.model");
    }

    #[test]
    fn unknown_subcommands_are_rejected() {
        let error = Cli::try_parse_from(["dx", "nonsense"]).expect_err("rejected");

        assert_eq!(error.kind(), clap::error::ErrorKind::InvalidSubcommand);
    }

    #[test]
    fn doctor_accepts_json_and_format_options() {
        for arguments in [
            vec!["dx", "doctor", "--json"],
            vec!["dx", "doctor", "--format", "json"],
        ] {
            let cli = Cli::try_parse_from(arguments).expect("parses");

            let Some(Command::Doctor(args)) = cli.command else {
                panic!("expected the doctor subcommand");
            };

            assert_eq!(args.output_format(), OutputFormat::Json);
        }

        let cli = Cli::try_parse_from(["dx", "doctor"]).expect("parses");
        let Some(Command::Doctor(args)) = cli.command else {
            panic!("expected the doctor subcommand");
        };

        assert_eq!(args.output_format(), OutputFormat::Text);
    }

    #[test]
    fn run_accepts_repeatable_skill_activations() {
        let cli =
            Cli::try_parse_from(["dx", "run", "go", "--skill", "review", "--skill", "release"])
                .expect("parses");

        let Some(Command::Run(args)) = cli.command else {
            panic!("expected the run subcommand");
        };

        assert_eq!(args.skill, vec!["review", "release"]);
    }

    #[test]
    fn the_skills_subcommands_parse_their_options() {
        assert!(matches!(
            Cli::try_parse_from(["dx", "skills", "list", "--json"])
                .unwrap()
                .command,
            Some(Command::Skills(super::SkillsArgs {
                command: super::SkillsCommand::List(super::SkillsListArgs { json: true })
            }))
        ));

        let Some(Command::Skills(super::SkillsArgs {
            command: super::SkillsCommand::Install(args),
        })) = Cli::try_parse_from([
            "dx",
            "skills",
            "install",
            "https://example.com/review.git",
            "--rev",
            "v1",
            "--subdir",
            "skills/review",
            "--name",
            "review",
            "--project",
        ])
        .unwrap()
        .command
        else {
            panic!("expected skills install");
        };

        assert_eq!(args.source, "https://example.com/review.git");
        assert_eq!(args.rev.as_deref(), Some("v1"));
        assert_eq!(args.subdir.as_deref(), Some("skills/review"));
        assert_eq!(args.name.as_deref(), Some("review"));
        assert!(args.project);

        assert!(matches!(
            Cli::try_parse_from(["dx", "skills", "update", "review", "--rev", "main"])
                .unwrap()
                .command,
            Some(Command::Skills(super::SkillsArgs {
                command: super::SkillsCommand::Update(_)
            }))
        ));
    }
}

#[cfg(test)]
mod phase_two_tests {
    use clap::Parser;

    use super::{Cli, Command, ModeArg};

    #[test]
    fn resume_and_mode_are_global_options() {
        let cli = Cli::try_parse_from([
            "dx",
            "--resume",
            "session-1",
            "--mode",
            "plan",
            "run",
            "hello",
        ])
        .expect("parses");

        assert_eq!(cli.resume.as_deref(), Some("session-1"));
        assert_eq!(cli.mode, Some(ModeArg::Plan));
        assert!(matches!(cli.command, Some(Command::Run(_))));
    }

    #[test]
    fn usage_accepts_snapshot_json_and_a_session_scope() {
        let cli =
            Cli::try_parse_from(["dx", "usage", "--format", "json", "--session", "session-1"])
                .expect("parses");
        let Some(Command::Usage(args)) = cli.command else {
            panic!("expected usage");
        };

        assert_eq!(args.output_format(), crate::cli::OutputFormat::Json);
        assert_eq!(args.session.as_deref(), Some("session-1"));
        assert!(!args.rebuild);
        assert_eq!(
            Cli::try_parse_from(["dx", "usage"])
                .expect("parses")
                .command
                .map(|command| match command {
                    Command::Usage(args) => args.output_format(),
                    _ => panic!("expected usage"),
                }),
            Some(crate::cli::OutputFormat::Text)
        );
        assert!(
            matches!(
                Cli::try_parse_from(["dx", "usage", "--json"])
                    .expect("parses")
                    .command,
                Some(Command::Usage(args))
                    if args.output_format() == crate::cli::OutputFormat::Json
            ),
            "--json is an alias for the same snapshot schema"
        );
    }
}

#[cfg(test)]
mod session_cli_tests {
    use clap::Parser;

    use super::{Cli, Command, SessionExportArg, SessionsCommand};

    #[test]
    fn continue_is_a_global_flag_and_conflicts_with_resume() {
        let cli = Cli::try_parse_from(["dx", "--continue"]).expect("parses");
        assert!(cli.continue_session);
        assert!(cli.command.is_none());

        let cli = Cli::try_parse_from(["dx", "run", "hello", "--continue"]).expect("parses global");
        assert!(cli.continue_session);

        let error =
            Cli::try_parse_from(["dx", "--continue", "--resume", "id"]).expect_err("conflict");
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn sessions_subcommands_parse_show_export_delete_and_prune() {
        let cli = Cli::try_parse_from(["dx", "sessions", "--json"]).expect("list json");
        let Some(Command::Sessions(args)) = cli.command else {
            panic!("expected sessions");
        };
        assert!(args.json);
        assert!(args.command.is_none());

        let cli =
            Cli::try_parse_from(["dx", "sessions", "show", "session-1", "--json"]).expect("show");
        let Some(Command::Sessions(args)) = cli.command else {
            panic!("expected sessions");
        };
        assert!(args.json);
        assert!(
            matches!(args.command, Some(SessionsCommand::Show(ref show)) if show.id == "session-1")
        );

        let cli = Cli::try_parse_from(["dx", "sessions", "export", "session-1", "--json"])
            .expect("export json");
        let Some(Command::Sessions(args)) = cli.command else {
            panic!("expected sessions");
        };
        assert!(args.json);
        assert!(matches!(args.command, Some(SessionsCommand::Export(_))));

        let cli = Cli::try_parse_from([
            "dx",
            "sessions",
            "export",
            "session-1",
            "--format",
            "markdown",
        ])
        .expect("export md");
        let Some(Command::Sessions(args)) = cli.command else {
            panic!("expected sessions");
        };
        assert!(matches!(
            args.command,
            Some(SessionsCommand::Export(ref export))
                if export.format == Some(SessionExportArg::Markdown)
        ));

        // Explicit `--format` parses alongside global `--json`; the handler
        // gives the explicit format precedence.
        let cli = Cli::try_parse_from([
            "dx",
            "sessions",
            "export",
            "session-1",
            "--json",
            "--format",
            "markdown",
        ])
        .expect("export with both flags");
        let Some(Command::Sessions(args)) = cli.command else {
            panic!("expected sessions");
        };
        assert!(args.json);
        assert!(matches!(
            args.command,
            Some(SessionsCommand::Export(ref export))
                if export.format == Some(SessionExportArg::Markdown)
        ));

        let cli = Cli::try_parse_from(["dx", "sessions", "delete", "session-1", "--yes"])
            .expect("delete");
        let Some(Command::Sessions(args)) = cli.command else {
            panic!("expected sessions");
        };
        assert!(
            matches!(args.command, Some(SessionsCommand::Delete(ref delete)) if delete.id == "session-1" && delete.yes)
        );

        let cli = Cli::try_parse_from(["dx", "sessions", "prune", "--older-than", "7", "--yes"])
            .expect("prune");
        let Some(Command::Sessions(args)) = cli.command else {
            panic!("expected sessions");
        };
        assert!(
            matches!(args.command, Some(SessionsCommand::Prune(ref prune)) if prune.older_than == 7 && prune.yes)
        );
    }
}
