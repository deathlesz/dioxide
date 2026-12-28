//! Resolve project settings, trust, credentials, instructions, and client MCP
//! servers before opening one dx session.

use std::path::Path;
use std::sync::{Arc, OnceLock};

use agent_client_protocol::Error;
use dx_core::Secret;
use dx_core::question::QuestionRouter;
use dx_session::AuthSources;
use dx_session::auth;
use dx_session::config::{
    CliOverrides, ConfigPaths, EnvSource, ProjectConfigSnapshot, Settings,
    resolve as resolve_config,
};
use dx_session::instructions;
use dx_session::root;
use dx_session::runtime::{
    Capabilities, IdleWake, OpenOptions, OpenTarget, ResumeRestrictions, Services, SessionEvents,
    SessionHandle, StartupInfo,
};
use dx_session::trust::{self, ProjectTrust, TrustState};

use crate::errors::{internal_error, invalid_params, map_session_error};
use crate::mcp::{self, ClientMcpServer};
use crate::protocol::{ConnectionHandle, Version};
use crate::question::AcpQuestionRouter;
use crate::server::Server;

pub(crate) struct OpenRuntime {
    pub(crate) handle: Arc<SessionHandle>,
    pub(crate) events: SessionEvents,
    pub(crate) startup: StartupInfo,
    pub(crate) launch_dir: std::path::PathBuf,
    pub(crate) max_image_encoded_bytes: usize,
}

pub(crate) async fn open_runtime(
    server: &Arc<Server>,
    cwd: &Path,
    mcp_servers: Vec<ClientMcpServer>,
    target: OpenTarget,
    version: Version,
    connection: ConnectionHandle,
    session_id_hint: Option<&str>,
) -> Result<OpenRuntime, Error> {
    if !cwd.is_absolute() {
        return Err(invalid_params("`cwd` must be an absolute path"));
    }

    let metadata = std::fs::metadata(cwd)
        .map_err(|_| invalid_params("`cwd` must be an existing directory"))?;
    if !metadata.is_dir() {
        return Err(invalid_params("`cwd` must be an existing directory"));
    }

    let root = root::discover(cwd)
        .map_err(|error| invalid_params(format!("cannot resolve project root: {error}")))?;

    #[cfg(not(test))]
    let env = EnvSource::Process;
    #[cfg(test)]
    let env = EnvSource::Map(
        [
            ("XDG_CONFIG_DIRS".into(), cwd.display().to_string()),
            ("HOME".into(), cwd.display().to_string()),
        ]
        .into(),
    );

    let config = ConfigPaths::discover(&root.path, server.options.config.clone(), &env);
    let snapshot = ProjectConfigSnapshot::load(&config.project)
        .map_err(|error| invalid_params(format!("cannot read project configuration: {error}")))?;

    let project = if server.options.trust_project {
        ProjectTrust::Trusted
    } else {
        match trust::state(&server.options.paths, &root.path, snapshot.hash()) {
            Ok(TrustState::Trusted) => ProjectTrust::Trusted,
            Ok(_) => ProjectTrust::Restricted,
            Err(error) => {
                eprintln!("dx: warning: {error}; project configuration is restricted");
                ProjectTrust::Restricted
            }
        }
    };

    let overrides = CliOverrides {
        model: server.options.model.clone(),
        max_steps: None,
        mode: server.options.mode,
    };
    let mut settings: Settings = resolve_config(
        root,
        cwd.to_path_buf(),
        &config,
        &overrides,
        &env,
        false,
        (&snapshot, project),
    )
    .map_err(|error| invalid_params(format!("cannot resolve configuration: {error}")))?;

    let configured_names = settings
        .mcp_servers
        .iter()
        .map(|server| server.name.clone())
        .collect::<Vec<_>>();
    let client_servers =
        mcp::build_client_servers(mcp_servers, project, &settings.root.path, &configured_names)
            .map_err(invalid_params)?;

    for client_server in client_servers {
        for variable in mcp::shell_denied_env_names(&client_server) {
            if !settings.deny_env.contains(&variable) {
                settings.deny_env.push(variable);
            }
        }
        settings.mcp_servers.push(client_server);
    }

    let auth_path = auth::path(&server.options.paths);
    let openrouter = auth::resolve(
        &server.options.paths,
        auth::OPENROUTER,
        settings.openrouter_api_key.as_ref().map(Secret::expose),
    )
    .map_err(|error| internal_error(format!("cannot apply credentials: {error}")))?;
    let opencode_go = auth::resolve(
        &server.options.paths,
        auth::OPENCODE_GO,
        settings.opencode_go_api_key.as_ref().map(Secret::expose),
    )
    .map_err(|error| internal_error(format!("cannot apply credentials: {error}")))?;
    let litellm = auth::resolve_litellm_credentials(
        &server.options.paths,
        settings.litellm_api_key.as_ref().map(Secret::expose),
        settings.litellm_base_url_env.as_deref(),
        &settings.litellm_base_url_config,
    )
    .map_err(|error| internal_error(format!("cannot apply credentials: {error}")))?;
    let chatgpt_connected = auth::chatgpt_connected(&auth_path)
        .map_err(|error| internal_error(format!("cannot read credentials: {error}")))?;
    settings.chatgpt_auth_path = chatgpt_connected.then_some(auth_path);
    settings.openrouter_api_key = openrouter.key;
    settings.opencode_go_api_key = opencode_go.key;
    settings.litellm_api_key = litellm.key;
    settings.litellm_base_url = litellm.url;

    let auth_sources = AuthSources {
        openrouter: openrouter.source,
        opencode_go: opencode_go.source,
        chatgpt: if chatgpt_connected {
            auth::AuthSource::Stored
        } else {
            auth::AuthSource::Missing
        },
        litellm: litellm.key_source,
    };

    let instructions = instructions::load(&settings.root.path, &settings.launch_dir, &env)
        .map_err(|error| internal_error(format!("cannot load instructions: {error}")))?;

    let max_image_encoded_bytes = settings.max_image_encoded_bytes;
    let explicit_model = server.options.model.is_some() || settings.model.is_some();
    let explicit_mode = server.options.mode.is_some();
    let launch_dir = settings.launch_dir.clone();

    let session_id_lock = Arc::new(OnceLock::new());
    if let Some(id) = session_id_hint {
        let _ = session_id_lock.set(id.to_owned());
    }
    let elicitation_form = server.client_info().elicitation_form;
    let question_router: Arc<dyn QuestionRouter> = Arc::new(AcpQuestionRouter::new(
        connection,
        version,
        elicitation_form,
        session_id_lock.clone(),
    ));

    let open_options = OpenOptions {
        settings,
        paths: server.options.paths.clone(),
        target,
        explicit_model,
        explicit_mode,
        remember_model: false,
        capabilities: Capabilities {
            questions: Some(question_router),
            idle_wake: IdleWake::CallerDriven,
            resume: ResumeRestrictions {
                refuse_active_swarm: true,
                refuse_pending_input: true,
                require_saved_credentials_on_open: false,
            },
        },
        services: Services {
            auth_sources,
            catalog: None,
            instructions,
        },
    };

    let (handle, events) = dx_session::open(open_options)
        .await
        .map_err(|error| map_session_error(version, session_id_hint, error))?;
    let startup = handle.startup_info().clone();
    let _ = session_id_lock.set(startup.session_id.clone());
    server.print_warnings(handle.warnings());

    Ok(OpenRuntime {
        handle: Arc::new(handle),
        events,
        startup,
        launch_dir,
        max_image_encoded_bytes,
    })
}
