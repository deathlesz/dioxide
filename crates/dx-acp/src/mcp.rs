//! Validation and conversion of client-supplied MCP servers.
//!
//! Only stdio servers are supported, and only for a trusted project. Values
//! supplied in ACP `env` entries are kept in [`dx_core::Secret`] and never
//! appear in logs, diagnostics, or error messages.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use agent_client_protocol::v1::schema as v1;
use agent_client_protocol::v2::schema as v2;
use dx_core::Secret;
use dx_mcp::ServerConfig;
use dx_session::trust::ProjectTrust;

const INHERITED_CHILD_ENV: [&str; 3] = ["PATH", "HOME", "TMPDIR"];

/// Literal env names a client server must withhold from shell commands.
///
/// `PATH`, `HOME`, and `TMPDIR` are standard inherited variables rather than
/// secrets, so denying them would strip the session's own shell environment.
pub(crate) fn shell_denied_env_names(config: &ServerConfig) -> Vec<String> {
    config
        .credential_variables()
        .into_iter()
        .filter(|name| !INHERITED_CHILD_ENV.contains(name))
        .map(str::to_owned)
        .collect()
}

/// A client-supplied stdio MCP server, before validation.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ClientMcpServer {
    pub name: String,
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl std::fmt::Debug for ClientMcpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientMcpServer")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

pub(crate) fn extract_v1_servers(
    servers: &[v1::McpServer],
) -> Result<Vec<ClientMcpServer>, String> {
    let mut out = Vec::with_capacity(servers.len());

    for server in servers {
        match server {
            v1::McpServer::Stdio(stdio) => out.push(ClientMcpServer {
                name: stdio.name.clone(),
                command: stdio.command.clone(),
                args: stdio.args.clone(),
                env: stdio
                    .env
                    .iter()
                    .map(|variable| (variable.name.clone(), variable.value.clone()))
                    .collect(),
            }),
            _ => {
                return Err("only stdio MCP servers are supported".to_owned());
            }
        }
    }

    Ok(out)
}

pub(crate) fn extract_v2_servers(
    servers: &[v2::McpServer],
) -> Result<Vec<ClientMcpServer>, String> {
    let mut out = Vec::with_capacity(servers.len());

    for server in servers {
        match server {
            v2::McpServer::Stdio(stdio) => out.push(ClientMcpServer {
                name: stdio.name.clone(),
                command: stdio.command.clone().into_inner(),
                args: stdio.args.clone(),
                env: stdio
                    .env
                    .iter()
                    .map(|variable| (variable.name.clone(), variable.value.clone()))
                    .collect(),
            }),
            _ => {
                return Err("only stdio MCP servers are supported".to_owned());
            }
        }
    }

    Ok(out)
}

/// Validate every client server against the resolved project trust and build
/// ephemeral dx MCP configurations without touching any persisted state.
pub(crate) fn build_client_servers(
    servers: Vec<ClientMcpServer>,
    trust: ProjectTrust,
    project_root: &Path,
    configured_names: &[String],
) -> Result<Vec<ServerConfig>, String> {
    if servers.is_empty() {
        return Ok(Vec::new());
    }

    if !trust.is_trusted() {
        return Err(
            "client-supplied MCP servers require a trusted project; record trust for this \
             project first or pass --trust-project for this invocation"
                .to_owned(),
        );
    }

    let mut names = configured_names
        .iter()
        .cloned()
        .collect::<BTreeSet<String>>();
    let mut built = Vec::with_capacity(servers.len());

    for server in servers {
        let name = server.name.trim().to_owned();
        if name.is_empty() {
            return Err("an MCP server name must not be empty".to_owned());
        }

        if !names.insert(name.clone()) {
            return Err(format!(
                "MCP server `{name}` is already defined or named twice"
            ));
        }

        if server.command.as_os_str().is_empty() {
            return Err(format!("MCP server `{name}`: command must not be empty"));
        }

        if !server.command.is_absolute() {
            return Err(format!(
                "MCP server `{name}`: command must be an absolute path"
            ));
        }

        let command_text = server
            .command
            .to_str()
            .ok_or_else(|| format!("MCP server `{name}`: command path is not valid UTF-8"))?;

        if command_text.contains('\0') {
            return Err(format!("MCP server `{name}`: command contains a NUL byte"));
        }

        for argument in &server.args {
            if argument.contains('\0') {
                return Err(format!(
                    "MCP server `{name}`: an argument contains a NUL byte"
                ));
            }
        }

        let mut env_names = BTreeSet::new();
        let mut literal_env = BTreeMap::new();

        for (variable, value) in server.env {
            if !env_names.insert(variable.clone()) {
                return Err(format!(
                    "MCP server `{name}`: environment variable `{variable}` is repeated"
                ));
            }

            literal_env.insert(variable, Secret::new(value));
        }

        let mut command = Vec::with_capacity(1 + server.args.len());
        command.push(command_text.to_owned());
        command.extend(server.args);

        let config =
            ServerConfig::ephemeral_stdio(name, command, project_root.to_path_buf(), literal_env)
                .map_err(|error| error.to_string())?;

        built.push(config);
    }

    Ok(built)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(name: &str, env: Vec<(&str, &str)>) -> ClientMcpServer {
        ClientMcpServer {
            name: name.to_owned(),
            command: PathBuf::from("/usr/bin/fake-mcp"),
            args: vec!["--stdio".to_owned()],
            env: env
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .collect(),
        }
    }

    #[test]
    fn shell_deny_env_keeps_standard_inherited_names_and_denies_secrets() {
        let literal = BTreeMap::from([
            ("PATH".to_owned(), Secret::new("/usr/bin")),
            ("HOME".to_owned(), Secret::new("/home/tester")),
            ("TMPDIR".to_owned(), Secret::new("/tmp")),
            ("API_TOKEN".to_owned(), Secret::new("secret-value")),
        ]);
        let config = ServerConfig::ephemeral_stdio(
            "client",
            vec!["/bin/true".to_owned()],
            PathBuf::from("/tmp/project"),
            literal,
        )
        .expect("valid client server");

        assert_eq!(shell_denied_env_names(&config), vec!["API_TOKEN"]);
    }

    #[test]
    fn untrusted_projects_reject_client_servers() {
        let error = build_client_servers(
            vec![server("docs", vec![])],
            ProjectTrust::Restricted,
            Path::new("/tmp/project"),
            &[],
        )
        .expect_err("untrusted");

        assert!(error.contains("trusted project"), "{error}");
    }

    #[test]
    fn trusted_projects_build_mutating_stdio_servers_with_redacted_env() {
        let value = "super-secret-value-12345";
        let servers = build_client_servers(
            vec![server("docs", vec![("API_TOKEN", value)])],
            ProjectTrust::Trusted,
            Path::new("/tmp/project"),
            &[],
        )
        .expect("built");

        assert_eq!(servers.len(), 1);
        let config = &servers[0];
        assert_eq!(config.name, "docs");
        assert_eq!(config.plan, dx_mcp::PlanTrust::Mutating);
        assert_eq!(config.credential_variables(), vec!["API_TOKEN".to_owned()]);
        let debug = format!("{config:#?}");
        assert!(!debug.contains(value), "{debug}");
    }

    #[test]
    fn duplicate_and_colliding_server_names_are_rejected() {
        let error = build_client_servers(
            vec![server("dup", vec![]), server("dup", vec![])],
            ProjectTrust::Trusted,
            Path::new("/tmp/project"),
            &[],
        )
        .expect_err("duplicate");
        assert!(error.contains("defined or named twice"), "{error}");

        let error = build_client_servers(
            vec![server("configured", vec![])],
            ProjectTrust::Trusted,
            Path::new("/tmp/project"),
            &["configured".to_owned()],
        )
        .expect_err("collision");
        assert!(error.contains("defined or named twice"), "{error}");
    }

    #[test]
    fn relative_command_duplicate_env_and_protected_credentials_are_rejected() {
        let mut relative = server("rel", vec![]);
        relative.command = PathBuf::from("fake-mcp");
        let error = build_client_servers(
            vec![relative],
            ProjectTrust::Trusted,
            Path::new("/tmp/project"),
            &[],
        )
        .expect_err("relative");
        assert!(error.contains("absolute"), "{error}");

        let error = build_client_servers(
            vec![server(
                "dupenv",
                vec![("TOKEN", "first-value"), ("TOKEN", "second-value")],
            )],
            ProjectTrust::Trusted,
            Path::new("/tmp/project"),
            &[],
        )
        .expect_err("duplicate env");
        assert!(error.contains("TOKEN"), "{error}");
        assert!(!error.contains("first-value"), "{error}");
        assert!(!error.contains("second-value"), "{error}");

        let error = build_client_servers(
            vec![server(
                "credential",
                vec![("OPENROUTER_API_KEY", "should-not-leak")],
            )],
            ProjectTrust::Trusted,
            Path::new("/tmp/project"),
            &[],
        )
        .expect_err("protected");
        assert!(error.contains("OPENROUTER_API_KEY"), "{error}");
        assert!(!error.contains("should-not-leak"), "{error}");
    }

    #[test]
    fn non_utf8_commands_and_nul_values_are_rejected() {
        #[cfg(unix)]
        {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt;

            let mut bad = server("utf8", vec![]);
            bad.command = PathBuf::from(OsString::from_vec(vec![b'/', 0xff]));
            let error = build_client_servers(
                vec![bad],
                ProjectTrust::Trusted,
                Path::new("/tmp/project"),
                &[],
            )
            .expect_err("utf8");
            assert!(error.contains("UTF-8"), "{error}");
        }

        let error = build_client_servers(
            vec![server("nul", vec![("TOKEN", "bad\0value")])],
            ProjectTrust::Trusted,
            Path::new("/tmp/project"),
            &[],
        )
        .expect_err("nul value");
        assert!(!error.contains("bad"), "{error}");
    }

    #[test]
    fn non_stdio_transports_are_rejected() {
        let http = v1::McpServer::Http(v1::McpServerHttp::new("remote", "https://example.com"));
        let error = extract_v1_servers(&[http]).expect_err("http");
        assert!(error.contains("stdio"), "{error}");

        let http = v2::McpServer::Http(v2::McpServerHttp::new("remote", "https://example.com"));
        let error = extract_v2_servers(&[http]).expect_err("http");
        assert!(error.contains("stdio"), "{error}");
    }
}
