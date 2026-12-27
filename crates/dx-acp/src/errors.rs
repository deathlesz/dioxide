//! Safe ACP error construction and runtime error mapping.

use agent_client_protocol::{Error, ErrorCode, v1::schema as v1, v2::schema as v2};
use dx_core::AgentError;
use dx_session::SessionError;

use crate::protocol::Version;

pub(crate) fn invalid_params(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::INVALID_PARAMS, message)
}

pub(crate) fn internal_error(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::INTERNAL_ERROR, message)
}

pub(crate) fn session_not_found(version: Version, session_id: &str) -> Error {
    match version {
        Version::V1 => v1::Error::session_not_found(session_id.to_owned()).into(),
        Version::V2 => v2::Error::session_not_found(session_id.to_owned()).into(),
    }
}

pub(crate) fn agent_error_message(error: &AgentError) -> String {
    match error {
        AgentError::Cancelled => "the turn was cancelled".to_owned(),
        AgentError::Stopped => "the turn was stopped".to_owned(),
        AgentError::Provider(error) => error.to_string(),
        other => other.to_string(),
    }
}

pub(crate) fn map_session_error(
    version: Version,
    session_id: Option<&str>,
    error: SessionError,
) -> Error {
    match error {
        SessionError::InvalidInput(message)
        | SessionError::Locked(message)
        | SessionError::Busy(message)
        | SessionError::InUse(message)
        | SessionError::Active(message) => invalid_params(message),
        SessionError::InvalidId(message) => {
            invalid_params(format!("invalid session id `{message}`"))
        }
        SessionError::RootMismatch {
            id,
            stored,
            current,
        } => invalid_params(format!(
            "session `{id}` belongs to project {stored}, not the current project {current}"
        )),
        SessionError::NotFound(id) => match session_id {
            Some(_) => session_not_found(version, &id),
            None => invalid_params(format!("session `{id}` does not exist")),
        },
        SessionError::Empty => match session_id {
            Some(id) => invalid_params(format!("session `{id}` has no journal")),
            None => internal_error("the session journal is empty"),
        },
        SessionError::Unsafe(message) => {
            internal_error(format!("unsafe session storage: {message}"))
        }
        SessionError::Corrupt { line, message } => internal_error(format!(
            "session journal is corrupt at line {line}: {message}"
        )),
        SessionError::UnsupportedVersion(version) => internal_error(format!(
            "session journal version {version} is not supported"
        )),
        SessionError::TooLarge { path, limit } => internal_error(format!(
            "session journal {} exceeds the {limit}-byte load limit",
            path.display()
        )),
        SessionError::Closed => invalid_params("the session is closed"),
        SessionError::Provider(error) => {
            internal_error(format!("provider request failed: {error}"))
        }
        SessionError::Agent(error) => {
            internal_error(format!("turn failed: {}", agent_error_message(&error)))
        }
        SessionError::Config(error) => internal_error(format!("configuration error: {error}")),
        SessionError::Storage(message) => {
            internal_error(format!("session storage error: {message}"))
        }
        SessionError::Io(error) => internal_error(format!("session storage error: {error}")),
        SessionError::Serialize(message) => {
            internal_error(format!("cannot serialize a session record: {message}"))
        }
        SessionError::Failed(message) => {
            internal_error(format!("session journal failed: {message}"))
        }
    }
}
