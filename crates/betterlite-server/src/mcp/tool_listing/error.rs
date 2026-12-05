use crate::mcp::upstream_auth::AuthError;
use crate::mcp::upstream_client::{ClientError, environment::EnvError};
use betterlite_guardrails::mcp_jwt_signer::sign_request::SignError;
use betterlite_mcp::client::http_transport::error::McpHttpError;
use betterlite_mcp::client::sdk_transport::error::SdkError;
use betterlite_mcp::client::sessions::error::SessionError;
use betterlite_mcp::faults::list_outcomes::{
    ListCarrier, ListFailure, ListFailureKind, ListFaultCategory, ServerListFault,
    UpstreamResponseView, list_failure_carrier,
};
use betterlite_mcp::wire_compat::errors::{HttpException, ServerListError, UpstreamAuthError};
use betterlite_mcp::wire_compat::result_conversion::InvalidTool;
use std::error::Error as _;
use thiserror::Error;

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
    Timeout(#[from] tokio::time::error::Elapsed),
    #[error(transparent)]
    UpstreamAuth(#[from] UpstreamAuthError),
    #[error(transparent)]
    ServerList(#[from] ServerListError<ServerListFault>),
    #[error("HTTP {}", .0.status_code)]
    Http(HttpException),
    #[error(transparent)]
    Connection(#[from] std::io::Error),
}

#[derive(Debug, Error)]
pub enum ListingError {
    #[error("MCP tool listing failed: {carrier:?}")]
    Failed {
        carrier: ListCarrier,
        #[source]
        source: Box<Failure>,
    },
}

pub fn map_failure(source: Failure, server_name: &str, suppress_challenge: bool) -> ListingError {
    let carrier = match &source {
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
        Failure::Http(error) => http_carrier(error, server_name, suppress_challenge),
        Failure::Client(error) => http_carrier(&error.response(), server_name, suppress_challenge),
        Failure::Sign(error) => http_carrier(
            &HttpException {
                status_code: error.status_code().as_u16(),
                detail: String::new(),
                headers: Default::default(),
            },
            server_name,
            suppress_challenge,
        ),
        Failure::Environment(_)
        | Failure::Auth(_)
        | Failure::Json(_)
        | Failure::Tool(_)
        | Failure::Session(_)
        | Failure::Timeout(_)
        | Failure::Connection(_) => {
            list_failure_carrier(&classify(&source), server_name, suppress_challenge)
        }
    };
    ListingError::Failed {
        carrier,
        source: Box::new(source),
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

fn classify(failure: &Failure) -> ListFailure {
    let kind = match failure {
        Failure::Timeout(_) => ListFailureKind::Timeout,
        Failure::Connection(_) => ListFailureKind::Connection,
        Failure::Session(SessionError::ReadTimeout(_)) => ListFailureKind::Timeout,
        Failure::Session(SessionError::Cancelled | SessionError::CleanupTimedOut) => {
            ListFailureKind::Other
        }
        Failure::Session(_)
        | Failure::Client(_)
        | Failure::Environment(_)
        | Failure::Auth(_)
        | Failure::Sign(_)
        | Failure::Json(_)
        | Failure::Tool(_)
        | Failure::UpstreamAuth(_)
        | Failure::ServerList(_)
        | Failure::Http(_) => ListFailureKind::Other,
    };
    let mut classified = ListFailure {
        kind,
        responses: Vec::new(),
    };
    let mut cause = failure.source();
    while let Some(error) = cause {
        if let Some(http) = error.downcast_ref::<McpHttpError>() {
            record_http(http, &mut classified);
        }
        cause = error.source();
    }
    classified
}

fn record_http(error: &McpHttpError, failure: &mut ListFailure) {
    if let McpHttpError::Status(head) = error {
        failure.responses.push(UpstreamResponseView {
            status: head.status,
            www_authenticate: head
                .headers
                .get("www-authenticate")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned),
        });
    } else if matches!(
        error,
        McpHttpError::Timeout(_) | McpHttpError::HeadTimeout(_) | McpHttpError::BodyTimeout(_)
    ) {
        failure.kind = ListFailureKind::HttpTimeout;
    } else if matches!(
        error,
        McpHttpError::Connect(_)
            | McpHttpError::Request(_)
            | McpHttpError::Body(_)
            | McpHttpError::Client(_)
    ) {
        failure.kind = ListFailureKind::HttpTransport;
    }
}
