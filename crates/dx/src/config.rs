//! `dx config`: inspect, validate, and edit configuration without providers.

use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::IsTerminal;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;

use dx_headless::text::terminal_safe_line;
use dx_session::auth::AuthSource;
use dx_session::root::RootInfo;
use dx_session::state::StatePaths;
use dx_session::trust::{self, ProjectTrust, TrustState};

use crate::cli::{Cli, ConfigArgs, ConfigCommand, ConfigSetArgs, ConfigUnsetArgs};
use crate::{exit, print_diagnostic, terminal_safe_path};

pub use dx_session::config::{
    CliOverrides, ConfigPaths, EnvSource, ProjectConfigSnapshot, Settings, resolve,
};
use dx_session::config::{
    ConfigReport, ConfigSource, SettingRow, resolve_with_report, set_user_config, unset_user_config,
};

const INIT_TEMPLATE: &str = "\
# dx user configuration.
# See docs/configuration.md for every setting.
# Uncomment and edit as needed.

# [provider]
# model = \"openrouter:vendor/model\"
";

/// Longest configuration key printed in `dx config show`, in characters.
const MAX_SHOWN_KEY_CHARS: usize = 200;

fn terminal_safe_key(key: &str) -> String {
    let safe = terminal_safe_line(key);

    if safe.chars().count() <= MAX_SHOWN_KEY_CHARS {
        return safe;
    }

    let mut bounded: String = safe.chars().take(MAX_SHOWN_KEY_CHARS).collect();
    bounded.push_str("...");
    bounded
}

pub(crate) fn run(cli: &Cli, args: &ConfigArgs, paths: &StatePaths) -> i32 {
    match &args.command {
        ConfigCommand::Show => show(cli, paths),
        ConfigCommand::Path => path(),
        ConfigCommand::Validate => validate(cli, paths),
        ConfigCommand::Edit => edit(),
        ConfigCommand::Init => init(),
        ConfigCommand::Set(args) => set(args),
        ConfigCommand::Unset(args) => unset(args),
    }
}

fn user_config_path() -> Result<PathBuf, i32> {
    let path = ConfigPaths::discover(Path::new("/"), None, &EnvSource::Process).user;

    if path.as_os_str().is_empty() {
        eprintln!(
            "dx: cannot locate a user configuration path: set XDG_CONFIG_HOME or HOME to an \
             absolute path"
        );

        return Err(exit::FAILURE);
    }

    Ok(path)
}

fn trust_decision(
    cli: &Cli,
    paths: &StatePaths,
    root: &RootInfo,
    snapshot: &ProjectConfigSnapshot,
) -> (ProjectTrust, Option<String>) {
    if cli.trust_project {
        return (
            ProjectTrust::Trusted,
            Some("trusted for this run (--trust-project)".to_owned()),
        );
    }

    match trust::state(paths, &root.path, snapshot.hash()) {
        Ok(TrustState::Trusted) => (
            ProjectTrust::Trusted,
            Some("project configuration is trusted".to_owned()),
        ),
        Ok(TrustState::Absent) => (ProjectTrust::Restricted, None),
        Ok(TrustState::Changed) => (
            ProjectTrust::Restricted,
            Some(
                "project configuration changed since it was trusted; restricted values are ignored \
                 until it is trusted again"
                    .to_owned(),
            ),
        ),
        Err(error) => (
            ProjectTrust::Restricted,
            Some(format!(
                "the trust store is unreadable ({error}); project configuration is restricted"
            )),
        ),
    }
}

fn untrusted_trust_line(snapshot: &ProjectConfigSnapshot, restricted: &[String]) -> String {
    let mut keys = restricted.to_vec();

    for key in snapshot.requires_trust() {
        if !keys.contains(&key) {
            keys.push(key);
        }
    }

    if keys.is_empty() {
        "project configuration requires no trust".to_owned()
    } else {
        format!(
            "project configuration is untrusted and requires trust ({}); restricted values are \
             ignored. Run interactively to trust it or pass --trust-project for one run",
            keys.join(", ")
        )
    }
}

fn inspect(cli: &Cli, paths: &StatePaths) -> Result<(Settings, ConfigReport, String), i32> {
    let (launch_dir, root) = crate::discover_root()?;
    let config = ConfigPaths::discover(&root.path, cli.config.clone(), &EnvSource::Process);
    let snapshot = ProjectConfigSnapshot::load(&config.project).map_err(|error| {
        print_diagnostic(error);

        exit::FAILURE
    })?;
    let (project, trust_line) = trust_decision(cli, paths, &root, &snapshot);
    let overrides = CliOverrides {
        model: cli.model.clone(),
        mode: cli.mode.map(Into::into),
        ..CliOverrides::default()
    };
    let (settings, report) = resolve_with_report(
        root,
        launch_dir,
        &config,
        &overrides,
        &EnvSource::Process,
        false,
        (&snapshot, project),
    )
    .map_err(|error| {
        print_diagnostic(error);

        exit::FAILURE
    })?;
    let trust_line =
        trust_line.unwrap_or_else(|| untrusted_trust_line(&snapshot, &report.restricted));

    Ok((settings, report, trust_line))
}

fn credential_row(key: &str, source: AuthSource) -> SettingRow {
    let (value, source) = match source {
        AuthSource::Environment => ("<redacted>", ConfigSource::Environment),
        AuthSource::Stored => ("<redacted>", ConfigSource::Stored),
        AuthSource::Missing => ("unset", ConfigSource::Default),
    };

    SettingRow {
        key: key.to_owned(),
        value: value.to_owned(),
        source,
    }
}

fn show(cli: &Cli, paths: &StatePaths) -> i32 {
    let (mut settings, report, trust_line) = match inspect(cli, paths) {
        Ok(inspected) => inspected,
        Err(code) => return code,
    };
    let applied = match crate::apply_auth_detailed(&mut settings, paths) {
        Ok(applied) => applied,
        Err(code) => return code,
    };
    let auth_sources = applied.sources;
    let mut rows = report.settings;

    if let Some(source) = applied.litellm_url_source {
        let source = match source {
            AuthSource::Environment => ConfigSource::Environment,
            AuthSource::Stored => ConfigSource::Stored,
            AuthSource::Missing => ConfigSource::Default,
        };

        for row in &mut rows {
            if row.key == "provider.litellm_base_url" {
                row.value = settings.litellm_base_url.clone();
                row.source = source;
            }
        }
    }

    rows.push(credential_row(
        "credentials.openrouter",
        auth_sources.openrouter,
    ));
    rows.push(credential_row(
        "credentials.opencode-go",
        auth_sources.opencode_go,
    ));
    rows.push(credential_row("credentials.litellm", auth_sources.litellm));
    rows.push(credential_row("credentials.chatgpt", auth_sources.chatgpt));

    let table = rows
        .into_iter()
        .map(|row| {
            [
                terminal_safe_key(&row.key),
                terminal_safe_line(&row.value),
                format!("[{}]", row.source.label()),
            ]
        })
        .collect::<Vec<_>>();
    let mut out = if std::io::stdout().is_terminal() {
        dx_tui::terminal::aligned_rows(&table, [" = ", "  ", ""])
    } else {
        table
            .iter()
            .map(|[key, value, source]| format!("{key} = {value}  {source}\n"))
            .collect()
    };

    let _ = writeln!(out, "\ntrust: {}", terminal_safe_line(&trust_line));

    if !report.warnings.is_empty() {
        out.push_str("\nIgnored settings:\n");

        for warning in &report.warnings {
            let _ = writeln!(out, "  - {}", terminal_safe_line(warning));
        }
    }

    crate::finish_stdout(&out)
}

fn validate(cli: &Cli, paths: &StatePaths) -> i32 {
    let (_, report, trust_line) = match inspect(cli, paths) {
        Ok(inspected) => inspected,
        Err(code) => return code,
    };

    for warning in &report.warnings {
        eprintln!("dx: warning: {}", terminal_safe_line(warning));
    }

    let text = format!(
        "configuration is valid\ntrust: {}\n",
        terminal_safe_line(&trust_line)
    );

    crate::finish_stdout(&text)
}

fn path() -> i32 {
    let path = match user_config_path() {
        Ok(path) => path,
        Err(code) => return code,
    };

    crate::finish_stdout(&format!("{}\n", terminal_safe_path(&path)))
}

fn set(args: &ConfigSetArgs) -> i32 {
    let path = match user_config_path() {
        Ok(path) => path,
        Err(code) => return code,
    };

    match set_user_config(&path, &args.key, &args.value) {
        Ok(true) => {
            println!("set {} in {}", args.key, terminal_safe_path(&path));

            exit::SUCCESS
        }
        Ok(false) => {
            println!(
                "{} already has that value in {}",
                args.key,
                terminal_safe_path(&path)
            );

            exit::SUCCESS
        }
        Err(error) => {
            print_diagnostic(error);

            exit::FAILURE
        }
    }
}

fn unset(args: &ConfigUnsetArgs) -> i32 {
    let path = match user_config_path() {
        Ok(path) => path,
        Err(code) => return code,
    };

    match unset_user_config(&path, &args.key) {
        Ok(true) => {
            println!("removed {} from {}", args.key, terminal_safe_path(&path));

            exit::SUCCESS
        }
        Ok(false) => {
            println!("{} is not set in {}", args.key, terminal_safe_path(&path));

            exit::SUCCESS
        }
        Err(error) => {
            print_diagnostic(error);

            exit::FAILURE
        }
    }
}

fn init() -> i32 {
    let path = match user_config_path() {
        Ok(path) => path,
        Err(code) => return code,
    };

    if let Some(parent) = path.parent()
        && let Err(error) = dx_session::state::ensure_private_dir(parent)
    {
        print_diagnostic(format_args!("cannot create {}: {error}", parent.display()));

        return exit::FAILURE;
    }

    let mut file = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            eprintln!(
                "dx: {} already exists; edit it with `dx config edit`",
                terminal_safe_path(&path)
            );

            return exit::FAILURE;
        }
        Err(error) => {
            print_diagnostic(format_args!("cannot create {}: {error}", path.display()));

            return exit::FAILURE;
        }
    };

    if let Err(error) = std::io::Write::write_all(&mut file, INIT_TEMPLATE.as_bytes()) {
        print_diagnostic(format_args!("cannot write {}: {error}", path.display()));

        return exit::FAILURE;
    }

    println!("created {}", terminal_safe_path(&path));
    exit::SUCCESS
}

fn edit() -> i32 {
    let path = match user_config_path() {
        Ok(path) => path,
        Err(code) => return code,
    };

    let editor = std::env::var("VISUAL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .filter(|value| !value.trim().is_empty())
        });

    let Some(editor) = editor else {
        eprintln!("dx: no editor is configured; set VISUAL or EDITOR");

        return exit::FAILURE;
    };
    let mut parts = editor.split_whitespace();
    let Some(program) = parts.next() else {
        eprintln!("dx: no editor is configured; set VISUAL or EDITOR");

        return exit::FAILURE;
    };

    if let Some(parent) = path.parent()
        && let Err(error) = dx_session::state::ensure_private_dir(parent)
    {
        print_diagnostic(format_args!("cannot create {}: {error}", parent.display()));

        return exit::FAILURE;
    }

    if !path.exists()
        && let Err(error) = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        && error.kind() != std::io::ErrorKind::AlreadyExists
    {
        print_diagnostic(format_args!("cannot create {}: {error}", path.display()));

        return exit::FAILURE;
    }

    let mut command = ProcessCommand::new(program);
    command.args(parts).arg(&path);

    match command.status() {
        Ok(status) if status.success() => exit::SUCCESS,
        Ok(status) => {
            eprintln!("dx: editor exited with {status}");

            exit::FAILURE
        }
        Err(error) => {
            print_diagnostic(format_args!("cannot run editor `{program}`: {error}"));

            exit::FAILURE
        }
    }
}
