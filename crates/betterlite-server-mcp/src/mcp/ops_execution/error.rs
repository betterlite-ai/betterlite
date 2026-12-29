use std::{error::Error as StdError, sync::Arc};

use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::client::tools::result::ToolCallResult;
use betterlite_mcp::outbound_credentials::adapter::errors::raise_public;
use betterlite_mcp::rest_access::error::RestAccessError;
use betterlite_mcp::wire_compat::errors::{HttpException, UpstreamAuthError};
use thiserror::Error;

use crate::mcp::managed_openapi::ManagedOpenApiError;
use crate::mcp::ops_auth::byok::ByokError;
use crate::mcp::ops_auth::subject::SubjectError;
use crate::mcp::ops_execution::logging::LogError;
use crate::mcp::tool_call::error::{CallError, DispatchError};
use crate::mcp::tool_precheck::error::{CheckError, PreCheckError};
use crate::mcp::transport_checks::McpHttpError;
use crate::mcp::upstream_auth::AuthError;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;

pub const USER_NOT_ALLOWED: &str = "User not allowed to call this tool.";
const INTERNAL_STATUS: u16 = 500;

pub type ToolResult<Access> = Result<ToolCallResult, ExecutionError<Access>>;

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
    #[error("{source}")]
    Internal {
        error_type: String,
        source: InternalError,
    },
}

#[derive(Debug, Error)]
pub enum InternalError {
    #[error("{0}")]
    Call(#[source] Box<CallError>),
    #[error("{0}")]
    Serialization(#[source] Arc<serde_json::Error>),
    #[error("{0}")]
    Message(String),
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
            other @ (PreCheckError::Check(_) | PreCheckError::Access(_)) => Self::PreCheck(other),
        }
    }

    pub(super) fn from_dispatch(error: DispatchError<RestAccessError>) -> Self {
        if let DispatchError::Call(
            CallError::UpstreamAuth {
                status,
                www_authenticate,
                server,
            }
            | CallError::OpenApi(ManagedOpenApiError::UpstreamAuth {
                status,
                www_authenticate,
                server,
            }),
        ) = error
        {
            return Self::UpstreamAuth(UpstreamAuthError {
                status_code: status,
                www_authenticate,
                server_name: server,
            });
        }
        match error {
            DispatchError::Precheck(PreCheckError::Check(check))
            | DispatchError::Call(CallError::Check(check)) => {
                Self::from_precheck(PreCheckError::Check(check))
            }
            DispatchError::Precheck(PreCheckError::Access(access)) => match access {
                RestAccessError::Http { status, detail } => Self::http(
                    status,
                    serde_json::to_value(detail).unwrap_or(JsonValue::Null),
                ),
                RestAccessError::Port(message) => Self::internal("RestAccessError", message),
            },
            DispatchError::Call(CallError::Hook(hook)) => Self::Guardrail(hook),
            DispatchError::Call(CallError::Client(client)) => {
                Self::from_http(McpHttpError::from(client.response()))
            }
            DispatchError::Call(
                CallError::Spec(source) | CallError::Auth(AuthError::Spec(source)),
            ) => Self::from_http(McpHttpError::from(raise_public(&source))),
            DispatchError::Call(failure) => Self::call_response(failure),
        }
    }

    fn call_response(error: CallError) -> Self {
        if let CallError::NotFound(_) = error {
            return Self::http(404, JsonValue::String(error.to_string()));
        }
        match error.http_response() {
            Ok(Some(response)) => Self::from_http(response),
            Ok(None) => Self::Internal {
                error_type: "MCPError".to_owned(),
                source: InternalError::Call(Box::new(error)),
            },
            Err(source) => Self::Internal {
                error_type: "SerializationError".to_owned(),
                source: InternalError::Serialization(Arc::new(source)),
            },
        }
    }

    // The subject-token challenge keeps its HTTP exception and headers, as the hook raised it
    #[must_use]
    pub fn from_subject(error: SubjectError) -> Self {
        match error {
            SubjectError::Challenge(exception) => Self::from_http(McpHttpError::from(exception)),
            SubjectError::Auth(auth_error) => Self::internal("AuthError", auth_error.to_string()),
        }
    }

    #[must_use]
    pub fn mismatch(mcp_server: &str, requested_server: &str, tool: &str) -> Self {
        Self::http(
            403,
            super::types::tool_server_mismatch(tool, mcp_server, requested_server),
        )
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
                let encoded = serde_json::to_value(detail).unwrap_or(JsonValue::Null);
                let message = detail_message(&encoded);
                let headers = www_authenticate
                    .iter()
                    .map(|value| ("WWW-Authenticate".to_owned(), value.clone()))
                    .collect();
                Self::Http {
                    response: McpHttpError {
                        status: *status,
                        detail: encoded,
                        headers,
                    },
                    message,
                }
            }
            ByokError::Store(store_error) => {
                Self::internal("CredentialError", store_error.to_string())
            }
        }
    }

    #[must_use]
    pub fn internal(error_type: &str, message: String) -> Self {
        Self::Internal {
            error_type: error_type.to_owned(),
            source: InternalError::Message(message),
        }
    }

    #[must_use]
    pub fn http_response(&self) -> Option<McpHttpError> {
        match self {
            Self::Http { response, .. } => Some(response.clone()),
            Self::UpstreamAuth(error) => Some(McpHttpError {
                status: error.status_code,
                detail: JsonValue::String(
                    if error.status_code == 403 {
                        "Forbidden"
                    } else {
                        "Unauthorized"
                    }
                    .to_owned(),
                ),
                headers: error
                    .www_authenticate
                    .iter()
                    .map(|value| ("www-authenticate".to_owned(), value.clone()))
                    .collect(),
            }),
            Self::PreCheck(error) => precheck_response(error),
            Self::Internal { source, .. } => Some(McpHttpError {
                status: INTERNAL_STATUS,
                detail: JsonValue::String(source.to_string()),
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
}

impl From<HttpException> for McpHttpError {
    fn from(exception: HttpException) -> Self {
        Self {
            status: exception.status_code,
            detail: JsonValue::String(exception.detail),
            headers: exception.headers.into_iter().collect(),
        }
    }
}

fn precheck_response<Access>(error: &PreCheckError<Access>) -> Option<McpHttpError>
where
    Access: StdError + Send + Sync + 'static,
{
    match error {
        PreCheckError::Check(CheckError::Denied(denial)) => Some(denial.clone()),
        PreCheckError::Check(CheckError::Hooks(_)) => None,
        PreCheckError::Check(
            CheckError::Payload(_)
            | CheckError::Data(_)
            | CheckError::HookData(_)
            | CheckError::Format(_)
            | CheckError::Record(_),
        ) => Some(McpHttpError {
            status: INTERNAL_STATUS,
            detail: JsonValue::String(error.to_string()),
            headers: Vec::new(),
        }),
        PreCheckError::Access(access) => Some(McpHttpError {
            status: INTERNAL_STATUS,
            detail: JsonValue::String(access.to_string()),
            headers: Vec::new(),
        }),
    }
}

fn detail_message(detail: &JsonValue) -> String {
    match detail {
        JsonValue::String(text) => text.clone(),
        other @ (JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::Array(_)
        | JsonValue::Object(_)) => other.to_string(),
    }
}
