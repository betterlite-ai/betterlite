use std::error::Error as StdError;

use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::wire_compat::errors::UpstreamAuthError;
use thiserror::Error;

use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::mcp::ops_auth::byok::ByokError;
use crate::mcp::ops_auth::subject::SubjectError;
use crate::mcp::ops_execution::logging::LogError;
use crate::mcp::tool_precheck::error::{CheckError, PreCheckError};
use crate::mcp::transport_checks::McpHttpError;

pub const USER_NOT_ALLOWED: &str = "User not allowed to call this tool.";
const INTERNAL_STATUS: u16 = 500;

#[derive(Debug, Error)]
pub enum ExecutionError<Access>
where
    Access: StdError + Send + Sync + 'static,
{
    #[error("{message}")]
    Http {
        response: McpHttpError,
        message: String,
    },
    #[error(transparent)]
    UpstreamAuth(#[from] UpstreamAuthError),
    #[error(transparent)]
    PreCheck(#[from] PreCheckError<Access>),
    #[error(transparent)]
    Guardrail(#[from] ProxyHookError),
    #[error(transparent)]
    Log(#[from] LogError),
    #[error("the MCP tool call was cancelled")]
    Cancelled,
    #[error("the key and team tool permission could not be read: {0}")]
    Access(#[source] Access),
    #[error("{message}")]
    Internal { error_type: String, message: String },
}

impl<Access: StdError + Send + Sync + 'static> ExecutionError<Access> {
    #[must_use]
    pub fn http(status: u16, detail: JsonValue) -> Self {
        let message = detail_message(&detail);
        Self::Http {
            response: McpHttpError {
                status,
                detail,
                headers: Vec::new(),
            },
            message,
        }
    }

    #[must_use]
    pub fn from_http(response: McpHttpError) -> Self {
        Self::Http {
            message: detail_message(&response.detail),
            response,
        }
    }

    // A pre-call guardrail rejection keeps its own error, so a caller matches it exactly as the hook raised it
    #[must_use]
    pub fn from_precheck(error: PreCheckError<Access>) -> Self {
        match error {
            PreCheckError::Check(CheckError::Hooks(hook)) => Self::Guardrail(hook),
            other => Self::PreCheck(other),
        }
    }

    #[must_use]
    pub fn bad_request(detail: &str) -> Self {
        Self::http(400, JsonValue::String(detail.to_owned()))
    }

    #[must_use]
    pub fn user_not_allowed() -> Self {
        Self::http(403, JsonValue::String(USER_NOT_ALLOWED.to_owned()))
    }

    #[must_use]
    pub fn mismatch(mcp_server: &str, requested_server: &str, tool: &str) -> Self {
        Self::http(
            403,
            super::types::tool_server_mismatch(tool, mcp_server, requested_server),
        )
    }

    #[must_use]
    pub fn tool_not_found(name: &str) -> Self {
        Self::http(404, JsonValue::String(format!("Tool '{name}' not found")))
    }

    #[must_use]
    pub fn server_unavailable(name: &str) -> Self {
        Self::http(
            503,
            JsonValue::String(format!(
                "MCP server for tool '{name}' is not available; refusing to dispatch without authorization checks. Retry once the server is registered."
            )),
        )
    }

    #[must_use]
    pub fn from_byok(error: &ByokError) -> Self {
        match error {
            ByokError::Challenge {
                status,
                detail,
                www_authenticate,
            } => {
                let detail = serde_json::to_value(detail).unwrap_or(JsonValue::Null);
                Self::Http {
                    response: McpHttpError {
                        status: *status,
                        detail: detail.clone(),
                        headers: www_authenticate
                            .iter()
                            .map(|value| ("WWW-Authenticate".to_owned(), value.clone()))
                            .collect(),
                    },
                    message: detail_message(&detail),
                }
            }
            ByokError::Store(error) => Self::internal("CredentialError", error.to_string()),
        }
    }

    #[must_use]
    pub fn from_subject(error: &SubjectError) -> Self {
        match error {
            SubjectError::Challenge(exception) => Self::Http {
                response: McpHttpError {
                    status: exception.status_code,
                    detail: JsonValue::String(exception.detail.clone()),
                    headers: exception
                        .headers
                        .iter()
                        .map(|(name, value)| (name.clone(), value.clone()))
                        .collect(),
                },
                message: exception.detail.clone(),
            },
            SubjectError::Auth(error) => Self::internal("AuthError", error.to_string()),
        }
    }

    #[must_use]
    pub fn internal(error_type: &str, message: String) -> Self {
        Self::Internal {
            error_type: error_type.to_owned(),
            message,
        }
    }

    #[must_use]
    pub fn http_response(&self) -> Option<McpHttpError> {
        match self {
            Self::Http { response, .. } => Some(response.clone()),
            Self::UpstreamAuth(error) => Some(upstream_response(error)),
            Self::PreCheck(error) => precheck_response(error),
            Self::Internal { message, .. } => Some(McpHttpError {
                status: INTERNAL_STATUS,
                detail: JsonValue::String(message.clone()),
                headers: Vec::new(),
            }),
            Self::Access(error) => Some(McpHttpError {
                status: INTERNAL_STATUS,
                detail: JsonValue::String(error.to_string()),
                headers: Vec::new(),
            }),
            Self::Guardrail(_) | Self::Log(_) | Self::Cancelled => None,
        }
    }

    #[must_use]
    pub fn error_type(&self) -> &str {
        match self {
            Self::Http { .. } | Self::PreCheck(_) | Self::Access(_) => "HTTPException",
            Self::UpstreamAuth(_) => "MCPUpstreamAuthError",
            Self::Guardrail(_) => "GuardrailRaisedException",
            Self::Log(_) => "LoggingError",
            Self::Cancelled => "CancelledError",
            Self::Internal { error_type, .. } => error_type,
        }
    }
}

fn precheck_response<Access: StdError + Send + Sync + 'static>(
    error: &PreCheckError<Access>,
) -> Option<McpHttpError> {
    match error {
        PreCheckError::Check(CheckError::Denied(denial)) => Some(denial.clone()),
        PreCheckError::Check(CheckError::Hooks(_)) => None,
        PreCheckError::Check(
            CheckError::Payload(_)
            | CheckError::Data(_)
            | CheckError::HookData(_)
            | CheckError::Format(_)
            | CheckError::Record(_),
        ) => Some(server_error(error)),
        PreCheckError::Access(access) => Some(McpHttpError {
            status: INTERNAL_STATUS,
            detail: JsonValue::String(access.to_string()),
            headers: Vec::new(),
        }),
    }
}

fn server_error<Access: StdError + Send + Sync + 'static>(
    error: &PreCheckError<Access>,
) -> McpHttpError {
    McpHttpError {
        status: INTERNAL_STATUS,
        detail: JsonValue::String(error.to_string()),
        headers: Vec::new(),
    }
}

fn upstream_response(error: &UpstreamAuthError) -> McpHttpError {
    let detail = if error.status_code == 403 {
        "Forbidden"
    } else {
        "Unauthorized"
    };
    McpHttpError {
        status: error.status_code,
        detail: JsonValue::String(detail.to_owned()),
        headers: error
            .www_authenticate
            .iter()
            .map(|value| ("www-authenticate".to_owned(), value.clone()))
            .collect(),
    }
}

fn detail_message(detail: &JsonValue) -> String {
    match detail {
        JsonValue::String(text) => text.clone(),
        other => other.to_string(),
    }
}
