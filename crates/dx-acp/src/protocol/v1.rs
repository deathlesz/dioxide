//! ACP v1 agent handlers.

use std::sync::Arc;

use agent_client_protocol::v1::{ConnectionTo, Responder, schema};
use agent_client_protocol::{
    Agent, Client, ConnectTo, Error, on_receive_notification, on_receive_request,
};
use dx_core::policy::Mode;
use dx_session::runtime::OpenTarget;

use crate::config_options::{ConfigOption, to_v1_options};
use crate::content::prepare_prompt_v1;
use crate::errors::invalid_params;
use crate::mcp;
use crate::prompts::{PromptResponder, enqueue_v1};
use crate::protocol::{ConnectionHandle, Version};
use crate::server::{ClientInfo, Server};
use crate::session::{
    OpenSessionInputs, SessionInitMode, close_session_by_id, list_sessions, reject_if_active,
    reject_unsupported_session_fields, require_session, session_id_or_error, set_config_option,
    set_session_mode,
};
use crate::startup::open_runtime;

pub(crate) fn agent(server: Arc<Server>) -> impl ConnectTo<Client> + 'static {
    let initialize_server = server.clone();
    let new_server = server.clone();
    let load_server = server.clone();
    let resume_server = server.clone();
    let list_server = server.clone();
    let close_server = server.clone();
    let prompt_server = server.clone();
    let mode_server = server.clone();
    let config_server = server.clone();
    let cancel_server = server.clone();
    let close_callback_server = server;

    Agent
        .v1()
        .name("dx")
        .on_receive_request(
            async move |request: schema::InitializeRequest,
                        responder: Responder<schema::InitializeResponse>,
                        _connection: ConnectionTo<Client>| {
                handle_initialize(initialize_server.clone(), request, responder).await
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async move |request: schema::NewSessionRequest,
                        responder: Responder<schema::NewSessionResponse>,
                        connection: ConnectionTo<Client>| {
                handle_new_session(new_server.clone(), connection, request, responder).await
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async move |request: schema::LoadSessionRequest,
                        responder: Responder<schema::LoadSessionResponse>,
                        connection: ConnectionTo<Client>| {
                handle_load_session(load_server.clone(), connection, request, responder).await
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async move |request: schema::ResumeSessionRequest,
                        responder: Responder<schema::ResumeSessionResponse>,
                        connection: ConnectionTo<Client>| {
                handle_resume_session(resume_server.clone(), connection, request, responder).await
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async move |request: schema::ListSessionsRequest,
                        responder: Responder<schema::ListSessionsResponse>,
                        _connection: ConnectionTo<Client>| {
                handle_list_sessions(list_server.clone(), request, responder).await
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async move |request: schema::CloseSessionRequest,
                        responder: Responder<schema::CloseSessionResponse>,
                        _connection: ConnectionTo<Client>| {
                handle_close_session(close_server.clone(), request, responder).await
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async move |request: schema::PromptRequest,
                        responder: Responder<schema::PromptResponse>,
                        _connection: ConnectionTo<Client>| {
                handle_prompt(prompt_server.clone(), request, responder).await
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async move |request: schema::SetSessionModeRequest,
                        responder: Responder<schema::SetSessionModeResponse>,
                        _connection: ConnectionTo<Client>| {
                handle_set_mode(mode_server.clone(), request, responder).await
            },
            on_receive_request!(),
        )
        .on_receive_request(
            async move |request: schema::SetSessionConfigOptionRequest,
                        responder: Responder<schema::SetSessionConfigOptionResponse>,
                        _connection: ConnectionTo<Client>| {
                handle_set_config_option(config_server.clone(), request, responder).await
            },
            on_receive_request!(),
        )
        .on_receive_notification(
            async move |notification: schema::CancelNotification,
                        _connection: ConnectionTo<Client>| {
                if let Some(session) =
                    cancel_server.get_session(&notification.session_id.to_string())
                {
                    session.cancel_session().await;
                }
                Ok(())
            },
            on_receive_notification!(),
        )
        .on_close(async move |_connection: ConnectionTo<Client>| {
            close_callback_server.shutdown_all().await;
            Ok(())
        })
}

async fn handle_initialize(
    server: Arc<Server>,
    request: schema::InitializeRequest,
    responder: Responder<schema::InitializeResponse>,
) -> Result<(), Error> {
    let capabilities = &request.client_capabilities;
    server.set_client_info(ClientInfo {
        elicitation_form: capabilities
            .elicitation
            .as_ref()
            .is_some_and(|elicitation| elicitation.supports_form()),
        plan_supported: capabilities.plan.is_some(),
    });

    let response = schema::InitializeResponse::new(request.protocol_version)
        .agent_info(schema::Implementation::new("dx", env!("CARGO_PKG_VERSION")))
        .agent_capabilities(
            schema::AgentCapabilities::new()
                .load_session(true)
                .prompt_capabilities(schema::PromptCapabilities::new().image(true))
                .mcp_capabilities(schema::McpCapabilities::new())
                .session_capabilities(
                    schema::SessionCapabilities::new()
                        .list(schema::SessionListCapabilities::new())
                        .resume(schema::SessionResumeCapabilities::new())
                        .close(schema::SessionCloseCapabilities::new()),
                ),
        );

    responder.respond(response)
}

fn mode_state(mode: Mode) -> schema::SessionModeState {
    schema::SessionModeState::new(
        mode.label(),
        vec![
            schema::SessionMode::new("coding", "Coding").description(
                "Run tools autonomously without approval prompts; commands can write outside \
                 the project.",
            ),
            schema::SessionMode::new("plan", "Plan").description(
                "Plan without mutating the project; mutations are denied and shell commands \
                 run sandboxed.",
            ),
        ],
    )
}

async fn handle_new_session(
    server: Arc<Server>,
    connection: ConnectionTo<Client>,
    request: schema::NewSessionRequest,
    responder: Responder<schema::NewSessionResponse>,
) -> Result<(), Error> {
    let result = async {
        reject_unsupported_session_fields(
            request.additional_directories.len(),
            request.system_prompt.is_some(),
            request.config_options.len(),
        )?;

        let mcp_servers = mcp::extract_v1_servers(&request.mcp_servers).map_err(invalid_params)?;
        let runtime = open_runtime(
            &server,
            &request.cwd,
            mcp_servers,
            OpenTarget::New { lazy: false },
            Version::V1,
            ConnectionHandle::V1(connection.clone()),
            None,
        )
        .await?;
        let client = server.client_info();
        let started = crate::session::start_session(OpenSessionInputs {
            server: server.clone(),
            runtime,
            version: Version::V1,
            connection: ConnectionHandle::V1(connection),
            plan_supported: client.plan_supported,
            init: SessionInitMode::Fresh,
        });

        let mode = started.session.view().mode;
        let response = schema::NewSessionResponse::new(started.session.id.clone())
            .modes(mode_state(mode))
            .config_options(to_v1_options(&started.initial_options));
        Ok::<_, Error>((response, started))
    }
    .await;

    match result {
        Ok((response, mut started)) => {
            let sent = responder.respond(response);
            started.activate_after_response();
            sent
        }
        Err(error) => responder.respond_with_error(error),
    }
}

async fn handle_load_session(
    server: Arc<Server>,
    connection: ConnectionTo<Client>,
    request: schema::LoadSessionRequest,
    responder: Responder<schema::LoadSessionResponse>,
) -> Result<(), Error> {
    let result = async {
        reject_unsupported_session_fields(
            request.additional_directories.len(),
            request.system_prompt.is_some(),
            request.config_options.len(),
        )?;

        let raw_id = request.session_id.to_string();
        let session_id = session_id_or_error(&raw_id)?;
        reject_if_active(&server, &raw_id)?;
        let mcp_servers = mcp::extract_v1_servers(&request.mcp_servers).map_err(invalid_params)?;
        let runtime = open_runtime(
            &server,
            &request.cwd,
            mcp_servers,
            OpenTarget::Resume(session_id.clone()),
            Version::V1,
            ConnectionHandle::V1(connection.clone()),
            Some(session_id.as_str()),
        )
        .await?;
        let client = server.client_info();
        let mut started = crate::session::start_session(OpenSessionInputs {
            server: server.clone(),
            runtime,
            version: Version::V1,
            connection: ConnectionHandle::V1(connection),
            plan_supported: client.plan_supported,
            init: SessionInitMode::Replay,
        });
        started.wait_replay_ready().await;

        let mode = started.session.view().mode;
        let response = schema::LoadSessionResponse::new()
            .modes(mode_state(mode))
            .config_options(to_v1_options(&started.initial_options));
        Ok::<_, Error>((response, started))
    }
    .await;

    match result {
        Ok((response, mut started)) => {
            let sent = responder.respond(response);
            started.activate_after_response();
            sent
        }
        Err(error) => responder.respond_with_error(error),
    }
}

async fn handle_resume_session(
    server: Arc<Server>,
    connection: ConnectionTo<Client>,
    request: schema::ResumeSessionRequest,
    responder: Responder<schema::ResumeSessionResponse>,
) -> Result<(), Error> {
    let result = async {
        reject_unsupported_session_fields(
            request.additional_directories.len(),
            request.system_prompt.is_some(),
            request.config_options.len(),
        )?;

        let raw_id = request.session_id.to_string();
        let session_id = session_id_or_error(&raw_id)?;
        reject_if_active(&server, &raw_id)?;
        let mcp_servers = mcp::extract_v1_servers(&request.mcp_servers).map_err(invalid_params)?;
        let runtime = open_runtime(
            &server,
            &request.cwd,
            mcp_servers,
            OpenTarget::Resume(session_id.clone()),
            Version::V1,
            ConnectionHandle::V1(connection.clone()),
            Some(session_id.as_str()),
        )
        .await?;
        let client = server.client_info();
        let started = crate::session::start_session(OpenSessionInputs {
            server: server.clone(),
            runtime,
            version: Version::V1,
            connection: ConnectionHandle::V1(connection),
            plan_supported: client.plan_supported,
            init: SessionInitMode::ResumePaused,
        });

        let mode = started.session.view().mode;
        let response = schema::ResumeSessionResponse::new()
            .modes(mode_state(mode))
            .config_options(to_v1_options(&started.initial_options));
        Ok::<_, Error>((response, started))
    }
    .await;

    match result {
        Ok((response, mut started)) => {
            let sent = responder.respond(response);
            started.activate_after_response();
            sent
        }
        Err(error) => responder.respond_with_error(error),
    }
}

async fn handle_list_sessions(
    server: Arc<Server>,
    request: schema::ListSessionsRequest,
    responder: Responder<schema::ListSessionsResponse>,
) -> Result<(), Error> {
    match list_sessions(&server, request.cwd.as_deref(), request.cursor.is_some()) {
        Ok(rows) => {
            let sessions = rows
                .into_iter()
                .map(|row| {
                    let mut info =
                        schema::SessionInfo::new(schema::SessionId::new(row.id), row.cwd);
                    if let Some(title) = row.title {
                        info = info.title(title);
                    }
                    if let Some(updated_at) = row.updated_at {
                        info = info.updated_at(updated_at);
                    }
                    info
                })
                .collect();
            responder.respond(schema::ListSessionsResponse::new(sessions))
        }
        Err(error) => responder.respond_with_error(error),
    }
}

async fn handle_close_session(
    server: Arc<Server>,
    request: schema::CloseSessionRequest,
    responder: Responder<schema::CloseSessionResponse>,
) -> Result<(), Error> {
    match close_session_by_id(&server, &request.session_id.to_string()).await {
        Ok(()) => responder.respond(schema::CloseSessionResponse::new()),
        Err(error) => responder.respond_with_error(error),
    }
}

async fn handle_prompt(
    server: Arc<Server>,
    request: schema::PromptRequest,
    responder: Responder<schema::PromptResponse>,
) -> Result<(), Error> {
    let session = match require_session(&server, Version::V1, &request.session_id.to_string()) {
        Ok(session) => session,
        Err(error) => return responder.respond_with_error(error),
    };
    let prepared = prepare_prompt_v1(&request.prompt);
    let prompt_responder = PromptResponder::V1(responder);
    match prepared {
        Ok(prepared) => enqueue_v1(&session, prepared, prompt_responder),
        Err(message) => prompt_responder.respond_error(invalid_params(message)),
    }
    Ok(())
}

async fn handle_set_mode(
    server: Arc<Server>,
    request: schema::SetSessionModeRequest,
    responder: Responder<schema::SetSessionModeResponse>,
) -> Result<(), Error> {
    let result = async {
        let session = require_session(&server, Version::V1, &request.session_id.to_string())?;
        set_session_mode(&session, &request.mode_id.to_string()).await?;
        Ok::<_, Error>(())
    }
    .await;

    match result {
        Ok(()) => responder.respond(schema::SetSessionModeResponse::new()),
        Err(error) => responder.respond_with_error(error),
    }
}

async fn handle_set_config_option(
    server: Arc<Server>,
    request: schema::SetSessionConfigOptionRequest,
    responder: Responder<schema::SetSessionConfigOptionResponse>,
) -> Result<(), Error> {
    let Some(value) = request.value.as_value_id() else {
        return responder
            .respond_with_error(invalid_params("config option value must be a string id"));
    };
    let value = value.to_string();
    let result = async {
        let session = require_session(&server, Version::V1, &request.session_id.to_string())?;
        let options = set_config_option(&session, &request.config_id.to_string(), &value).await?;
        Ok::<Vec<ConfigOption>, Error>(options)
    }
    .await;

    match result {
        Ok(options) => responder.respond(schema::SetSessionConfigOptionResponse::new(
            to_v1_options(&options),
        )),
        Err(error) => responder.respond_with_error(error),
    }
}
