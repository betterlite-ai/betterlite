use super::classification::classify;
use crate::mcp::upstream_auth::AuthError;
use crate::mcp::upstream_client::{ClientError, environment::EnvError};
use betterlite_guardrails::mcp_jwt_signer::sign_request::SignError;
use betterlite_mcp::client::sdk_transport::error::SdkError;
use betterlite_mcp::client::sessions::error::SessionError;
use betterlite_mcp::faults::list_outcomes::{
    ListCarrier, ListFailure, ListFailureKind, ListFaultCategory, ServerListFault,
    UpstreamResponseView, list_failure_carrier,
};
use betterlite_mcp::wire_compat::errors::{HttpException, ServerListError, UpstreamAuthError};
use betterlite_mcp::wire_compat::result_conversion::InvalidTool;
use std::collections::BTreeMap;
use std::io::Error as IoError;
use thiserror::Error;
use tokio::time::error::Elapsed;

#[derive(Debug, Error)]
pub enum Failure {
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error(transparent)]
    Environment(#[from] EnvError),
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error(transparent)]
    Sign(#[from] SignError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Tool(#[from] InvalidTool),
    #[error(transparent)]
    Session(#[from] SessionError<SdkError>),
    #[error(transparent)]
    Timeout(#[from] Elapsed),
    #[error(transparent)]
    UpstreamAuth(#[from] UpstreamAuthError),
    #[error(transparent)]
    ServerList(#[from] ServerListError<ServerListFault>),
    #[error("HTTP {}", .0.status_code)]
    Http(HttpException),
    #[error(transparent)]
    Connection(#[from] IoError),
}

#[derive(Debug, Error)]
pub enum ListingError {
    #[error("MCP tool listing failed")]
    Failed {
        carrier: ListCarrier,
        #[source]
        source: Box<Failure>,
    },
}

#[must_use]
pub fn map_failure(source: Failure, server_name: &str, suppress_challenge: bool) -> ListingError {
    let mut carrier = carrier(&source, server_name);
    if suppress_challenge
        && let ListCarrier::UpstreamAuth {
            www_authenticate, ..
        } = &mut carrier
    {
        *www_authenticate = None;
    }
    ListingError::Failed {
        carrier,
        source: Box::new(source),
    }
}

fn carrier(source: &Failure, server_name: &str) -> ListCarrier {
    match source {
        Failure::UpstreamAuth(error) => ListCarrier::UpstreamAuth {
            status_code: error.status_code,
            www_authenticate: error.www_authenticate.clone(),
            server_name: error.server_name.clone(),
        },
        Failure::ServerList(error) => ListCarrier::ServerList {
            fault: error.fault,
            server_name: error.server_name.clone(),
        },
        Failure::Http(error) => http_carrier(error.status_code, &error.headers, server_name),
        Failure::Client(
            error @ (ClientError::Credential { .. }
            | ClientError::Forbidden(_)
            | ClientError::Discovery(_)),
        ) => {
            let response = error.response();
            http_carrier(response.status_code, &response.headers, server_name)
        }
        Failure::Sign(error) => {
            http_carrier(error.status_code().as_u16(), &BTreeMap::new(), server_name)
        }
        Failure::Client(_)
        | Failure::Environment(_)
        | Failure::Auth(_)
        | Failure::Json(_)
        | Failure::Tool(_)
        | Failure::Session(_)
        | Failure::Timeout(_)
        | Failure::Connection(_) => list_failure_carrier(&classify(source), server_name, false),
    }
}

fn http_carrier(status: u16, headers: &BTreeMap<String, String>, server_name: &str) -> ListCarrier {
    let mut failure = ListFailure {
        kind: ListFailureKind::ServerList(ServerListFault {
            tag: ListFaultCategory::Internal,
            status_code: Some(status),
        }),
        responses: Vec::new(),
    };
    if matches!(status, 401 | 403) {
        failure.responses.push(UpstreamResponseView {
            status,
            www_authenticate: headers
                .get("WWW-Authenticate")
                .or_else(|| headers.get("www-authenticate"))
                .cloned(),
        });
    } else {
        tracing::warn!("Failed to get tools from server {server_name}: HTTP {status}");
    }
    list_failure_carrier(&failure, server_name, false)
}
