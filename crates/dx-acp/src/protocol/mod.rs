//! Protocol-version-specific ACP handlers and the shared connection handle.

use std::sync::Arc;

use agent_client_protocol::{Agent, AgentProtocolRouter, Client, Error};

pub(crate) mod v1;
pub(crate) mod v2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Version {
    V1,
    V2,
}

/// A typed connection for whichever protocol version negotiated this connection.
#[derive(Clone, Debug)]
pub(crate) enum ConnectionHandle {
    V1(agent_client_protocol::v1::ConnectionTo<Client>),
    V2(agent_client_protocol::v2::ConnectionTo<Client>),
}

impl ConnectionHandle {
    pub(crate) async fn send_v1_elicitation(
        &self,
        request: agent_client_protocol::v1::schema::CreateElicitationRequest,
    ) -> Result<agent_client_protocol::v1::schema::CreateElicitationResponse, Error> {
        match self {
            Self::V1(connection) => connection.send_request(request).block_task().await,
            Self::V2(_) => Err(version_mismatch()),
        }
    }

    pub(crate) async fn send_v2_elicitation(
        &self,
        request: agent_client_protocol::v2::schema::CreateElicitationRequest,
    ) -> Result<agent_client_protocol::v2::schema::CreateElicitationResponse, Error> {
        match self {
            Self::V2(connection) => connection.send_request(request).block_task().await,
            Self::V1(_) => Err(version_mismatch()),
        }
    }
}

fn version_mismatch() -> Error {
    Error::internal_error().data("ACP connection protocol version mismatch")
}

pub(crate) fn router(server: Arc<crate::server::Server>) -> AgentProtocolRouter {
    Agent
        .protocol_router()
        .with_v1(v1::agent(server.clone()))
        .with_v2(v2::agent(server))
}
