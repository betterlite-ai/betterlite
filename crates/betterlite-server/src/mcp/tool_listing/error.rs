use super::classification::classify;
use crate::mcp::upstream_auth::AuthError;
use crate::mcp::upstream_client::{ClientError, environment::EnvError};
use betterlite_guardrails::mcp_jwt_signer::sign_request::SignError;
use betterlite_mcp::client::sdk_transport::error::SdkError;
use betterlite_mcp::client::sessions::error::SessionError;
use betterlite_mcp::faults::list_outcomes::{
    ListCarrier, ListFaultCategory, ServerListFault, list_failure_carrier,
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
    let carrier = carrier(&source, server_name, suppress_challenge);
    ListingError::Failed {
        carrier,
        source: Box::new(source),
    }
}

fn preserved(source: &Failure, suppress_challenge: bool) -> Option<ListCarrier> {
    let carrier = match source {
        Failure::UpstreamAuth(error) => ListCarrier::UpstreamAuth {
            status_code: error.status_code,
            www_authenticate: if suppress_challenge {
                None
            } else {
                error.www_authenticate.clone()
            },
            server_name: error.server_name.clone(),
        },
        Failure::ServerList(error) => ListCarrier::ServerList {
            fault: error.fault,
            server_name: error.server_name.clone(),
        },
        Failure::Http(_)
        | Failure::Client(_)
        | Failure::Environment(_)
        | Failure::Auth(_)
        | Failure::Sign(_)
        | Failure::Json(_)
        | Failure::Tool(_)
        | Failure::Session(_)
        | Failure::Timeout(_)
        | Failure::Connection(_) => return None,
    };
    Some(carrier)
}

fn carrier(source: &Failure, server_name: &str, suppress_challenge: bool) -> ListCarrier {
    if let Some(value) = preserved(source, suppress_challenge) {
        return value;
    }
    match source {
        Failure::Http(error) => http_carrier(error, server_name, suppress_challenge),
        Failure::Client(error @ (ClientError::Credential { .. } | ClientError::Forbidden(_))) => {
            http_carrier(&error.response(), server_name, suppress_challenge)
        }
        Failure::Sign(error) => http_carrier(
            &HttpException {
                status_code: error.status_code().as_u16(),
                detail: String::new(),
                headers: BTreeMap::new(),
            },
            server_name,
            suppress_challenge,
        ),
        Failure::UpstreamAuth(_)
        | Failure::ServerList(_)
        | Failure::Client(_)
        | Failure::Environment(_)
        | Failure::Auth(_)
        | Failure::Json(_)
        | Failure::Tool(_)
        | Failure::Session(_)
        | Failure::Timeout(_)
        | Failure::Connection(_) => {
            list_failure_carrier(&classify(source), server_name, suppress_challenge)
        }
    }
}

fn http_carrier(error: &HttpException, server_name: &str, suppress: bool) -> ListCarrier {
    if matches!(error.status_code, 401 | 403) {
        return ListCarrier::UpstreamAuth {
            status_code: error.status_code,
            www_authenticate: if suppress {
                None
            } else {
                error
                    .headers
                    .get("WWW-Authenticate")
                    .or_else(|| error.headers.get("www-authenticate"))
                    .cloned()
            },
            server_name: server_name.to_owned(),
        };
    }
    tracing::warn!(
        "Failed to get tools from server {server_name}: HTTP {}",
        error.status_code
    );
    ListCarrier::ServerList {
        fault: ServerListFault {
            tag: ListFaultCategory::Internal,
            status_code: Some(error.status_code),
        },
        server_name: server_name.to_owned(),
    }
}
