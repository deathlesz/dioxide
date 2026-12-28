//! ACP v2 agent handlers.

use std::sync::Arc;

use agent_client_protocol::v2::{ConnectionTo, Responder, schema};
use agent_client_protocol::{
    Agent, Client, ConnectTo, Error, on_receive_notification, on_receive_request,
};
use dx_session::runtime::OpenTarget;

use crate::config_options::to_v2_options;
use crate::content::prepare_prompt_v2;
use crate::errors::invalid_params;
use crate::mcp;
use crate::prompts::{PromptResponder, enqueue_v2};
use crate::protocol::{ConnectionHandle, Version};
use crate::server::{ClientInfo, Server};
use crate::session::{
    OpenSessionInputs, SessionInitMode, close_session_by_id, list_sessions, reject_if_active,
    reject_unsupported_session_fields, require_session, session_id_or_error, set_config_option,
};
use crate::startup::open_runtime;
use crate::updates::{OutUpdate, send_update};

pub(crate) fn agent(server: Arc<Server>) -> impl ConnectTo<Client> + 'static {
    let initialize_server = server.clone();
    let new_server = server.clone();
    let resume_server = server.clone();
    let list_server = server.clone();
    let close_server = server.clone();
    let prompt_server = server.clone();
    let config_server = server.clone();
    let cancel_server = server.clone();
    let close_callback_server = server;

    Agent
        .v2()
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
            async move |request: schema::SetSessionConfigOptionRequest,
                        responder: Responder<schema::SetSessionConfigOptionResponse>,
                        _connection: ConnectionTo<Client>| {
                handle_set_config_option(config_server.clone(), request, responder).await
            },
            on_receive_request!(),
        )
        .on_receive_notification(
            async move |notification: schema::CancelSessionNotification,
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
    server.set_client_info(ClientInfo {
        elicitation_form: request
            .capabilities
            .elicitation
            .as_ref()
            .is_some_and(|elicitation| elicitation.supports_form()),
        plan_supported: true,
    });

    let response = schema::InitializeResponse::new(
        request.protocol_version,
        schema::Implementation::new("dx", env!("CARGO_PKG_VERSION")),
    )
    .capabilities(
        schema::AgentCapabilities::new().session(
            schema::SessionCapabilities::new()
                .prompt(
                    schema::PromptCapabilities::new().image(schema::PromptImageCapabilities::new()),
                )
                .mcp(schema::McpCapabilities::new().stdio(schema::McpStdioCapabilities::new())),
        ),
    );

    responder.respond(response)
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

        let mcp_servers = mcp::extract_v2_servers(&request.mcp_servers).map_err(invalid_params)?;
        let runtime = open_runtime(
            &server,
            request.cwd.as_ref(),
            mcp_servers,
            OpenTarget::New { lazy: false },
            Version::V2,
            ConnectionHandle::V2(connection.clone()),
            None,
        )
        .await?;
        let client = server.client_info();
        let started = crate::session::start_session(OpenSessionInputs {
            server: server.clone(),
            runtime,
            version: Version::V2,
            connection: ConnectionHandle::V2(connection),
            plan_supported: client.plan_supported,
            init: SessionInitMode::Fresh,
        });

        let response = schema::NewSessionResponse::new(started.session.id.clone())
            .config_options(to_v2_options(&started.initial_options))
            .available_commands(Vec::new());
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

        let replay = match &request.replay_from {
            None => false,
            Some(schema::ReplayFrom::Start(_)) => true,
            Some(_) => {
                return Err(invalid_params("unsupported replay cursor"));
            }
        };

        let raw_id = request.session_id.to_string();
        let session_id = session_id_or_error(&raw_id)?;
        reject_if_active(&server, &raw_id)?;
        let mcp_servers = mcp::extract_v2_servers(&request.mcp_servers).map_err(invalid_params)?;
        let runtime = open_runtime(
            &server,
            request.cwd.as_ref(),
            mcp_servers,
            OpenTarget::Resume(session_id.clone()),
            Version::V2,
            ConnectionHandle::V2(connection.clone()),
            Some(session_id.as_str()),
        )
        .await?;
        let client = server.client_info();
        let mut started = crate::session::start_session(OpenSessionInputs {
            server: server.clone(),
            runtime,
            version: Version::V2,
            connection: ConnectionHandle::V2(connection),
            plan_supported: client.plan_supported,
            init: if replay {
                SessionInitMode::Replay
            } else {
                SessionInitMode::ResumePaused
            },
        });

        if replay {
            started.wait_replay_ready().await;
        } else {
            let _ = send_update(
                &started.session.connection,
                &started.session.id,
                OutUpdate::StateIdle {
                    stop_reason: None,
                    error: None,
                },
            );
        }

        let response = schema::ResumeSessionResponse::new()
            .config_options(to_v2_options(&started.initial_options));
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
    let cwd = request.cwd.as_ref().map(|cwd| cwd.as_ref());
    match list_sessions(&server, cwd, request.cursor.is_some()) {
        Ok(rows) => {
            let sessions = rows
                .into_iter()
                .map(|row| {
                    let mut info = schema::SessionInfo::new(
                        schema::SessionId::new(row.id),
                        schema::AbsolutePath::new(row.cwd),
                    );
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
    let session = match require_session(&server, Version::V2, &request.session_id.to_string()) {
        Ok(session) => session,
        Err(error) => return responder.respond_with_error(error),
    };
    let key = request
        .idempotency_key
        .as_ref()
        .map(|key| key.as_str().to_owned());
    let prepared = prepare_prompt_v2(&request.prompt);
    enqueue_v2(&session, prepared, key, PromptResponder::V2(responder));
    Ok(())
}

async fn handle_set_config_option(
    server: Arc<Server>,
    request: schema::SetSessionConfigOptionRequest,
    responder: Responder<schema::SetSessionConfigOptionResponse>,
) -> Result<(), Error> {
    let value = match &request.value {
        schema::SessionConfigOptionValue::Id { value } => value.to_string(),
        _ => {
            return responder
                .respond_with_error(invalid_params("config option value must be a string id"));
        }
    };
    let result = async {
        let session = require_session(&server, Version::V2, &request.session_id.to_string())?;
        let options = set_config_option(&session, &request.config_id.to_string(), &value).await?;
        Ok::<_, Error>(options)
    }
    .await;

    match result {
        Ok(options) => responder.respond(schema::SetSessionConfigOptionResponse::new(
            to_v2_options(&options),
        )),
        Err(error) => responder.respond_with_error(error),
    }
}
