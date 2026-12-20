use crate::mcp::managed_openapi::ManagedOpenApiError;
use crate::mcp::ops_auth::byok::ByokError;
use crate::mcp::tool_precheck::error::{CheckError, PreCheckError};
use crate::mcp::transport_checks::McpHttpError;
use crate::mcp::upstream_auth::AuthError;
use crate::mcp::upstream_client::{ClientError, environment::EnvError};
use betterlite_mcp::client::sdk_transport::error::SdkError;
use betterlite_mcp::client::sessions::error::SessionError;
use betterlite_mcp::credential_contracts::errors::CredError;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use std::error::Error as StdError;
use std::time::TryFromFloatSecsError;
use thiserror::Error;
use tokio::{sync::AcquireError, task::JoinError};
#[derive(Debug, Error)]
pub enum CallError {
    #[error("Tool {0} not found")]
    NotFound(String),
    #[error("{0}")]
    Forbidden(&'static str),
    #[error(transparent)]
    Byok(#[from] ByokError),
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error(transparent)]
    Spec(#[from] CredError),
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error(transparent)]
    Environment(#[from] EnvError),
    #[error(transparent)]
    OpenApi(#[from] ManagedOpenApiError),
    #[error(transparent)]
    Check(#[from] CheckError),
    #[error(transparent)]
    Hook(#[from] ProxyHookError),
    #[error(transparent)]
    Session(#[from] SessionError<SdkError>),
    #[error("upstream authentication failed for {server}")]
    UpstreamAuth {
        status: u16,
        www_authenticate: Option<String>,
        server: String,
    },
    #[error("MCP tool call timed out after {seconds}s")]
    Timeout { seconds: f64 },
    #[error("invalid MCP tool timeout")]
    InvalidTimeout(#[from] TryFromFloatSecsError),
    #[error("invalid max_concurrent_requests: {0}")]
    InvalidLimit(i64),
    #[error("MCP concurrency limiter closed")]
    Closed(#[from] AcquireError),
    #[error("MCP hook task failed")]
    Join(#[from] JoinError),
    #[error("could not read MCP caller identity")]
    Identity(#[from] serde_json::Error),
}
#[derive(Debug, Error)]
pub enum DispatchError<Access: StdError + Send + Sync + 'static> {
    #[error(transparent)]
    Call(#[from] CallError),
    #[error(transparent)]
    Precheck(#[from] PreCheckError<Access>),
}
#[derive(serde::Serialize)]
struct TimeoutDetail {
    error: &'static str,
    message: String,
}
impl CallError {
    pub fn http_response(&self) -> Result<Option<McpHttpError>, serde_json::Error> {
        let (status, detail, headers) = if let Self::Forbidden(message) = self {
            (403, serde_json::to_value(message)?, Vec::new())
        } else if let Self::Timeout { .. } = self {
            (
                504,
                serde_json::to_value(TimeoutDetail {
                    error: "timeout",
                    message: self.to_string(),
                })?,
                Vec::new(),
            )
        } else if let Self::Byok(ByokError::Challenge {
            status,
            detail,
            www_authenticate,
        }) = self
        {
            (
                *status,
                serde_json::to_value(detail)?,
                www_authenticate
                    .iter()
                    .map(|value| ("WWW-Authenticate".to_owned(), value.clone()))
                    .collect(),
            )
        } else {
            return Ok(None);
        };
        Ok(Some(McpHttpError {
            status,
            detail,
            headers,
        }))
    }
}
