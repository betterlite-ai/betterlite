use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_error::envelope::DetailBody;
use betterlite_mcp::rest_access::error::RestAccessError;
use betterlite_mcp::server_utils::env_vars::MCPMissingUserEnvVarsError;
use betterlite_mcp::wire_compat::errors::UpstreamAuthError;
use serde::Serialize;
use thiserror::Error;

use crate::api::mcp_rest_tools::facts::RequestFacts;
use crate::api::mcp_rest_tools::reply::ToolListReply;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::mcp::ops_execution::logging::LogError;
use crate::mcp::ops_execution::types::CallFailure;
use crate::pre_call::failure::PreCallFailure;

use super::relay::relay_auth_exception;

mod details;

use self::details::{detail_message, header_map};

// LiteLLM's MCPMissingUserEnvVarsError 412 detail: the class, its message, the server and the missing variables
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MissingEnvVars {
    pub error: &'static str,
    pub message: String,
    pub server_id: String,
    pub server_name: Option<String>,
    pub missing: Vec<String>,
    pub setup_url: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PiiBlock {
    pub error: &'static str,
    pub message: String,
    pub entity_type: Option<String>,
    pub guardrail_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GuardrailBlock {
    pub error: &'static str,
    pub message: String,
    pub guardrail_name: Option<String>,
}

// The LiteLLM exception classes the endpoint's except block tells apart, plus the HTTP and internal shapes it builds
#[derive(Clone, Debug, Error)]
pub enum ToolCallFailure {
    #[error("{}", .0.message)]
    MissingUserEnvVars(Box<MissingEnvVars>),
    #[error("{}", .0.message)]
    BlockedPii(PiiBlock),
    #[error("{}", .0.message)]
    GuardrailRaised(GuardrailBlock),
    #[error("{}", .0.message)]
    ModifyResponse(GuardrailBlock),
    #[error("{0}")]
    UpstreamAuth(UpstreamAuthError),
    #[error("HTTP {status}")]
    Http {
        status: u16,
        detail: JsonValue,
        headers: BTreeMap<String, String>,
    },
    #[error("{message}")]
    Internal { error_type: String, message: String },
    #[error("{}", .0.as_ref())]
    Serialization(#[source] Arc<serde_json::Error>),
}

// The message the endpoint returns when the post-call hook is cancelled
const CANCELLED_MESSAGE: &str = "the MCP tool call was cancelled";

impl ToolCallFailure {
    #[must_use]
    pub fn field_type(field: &str, expected: &str) -> Self {
        Self::Http {
            status: 400,
            detail: JsonValue::String(format!("the request field '{field}' must be {expected}")),
            headers: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn bad_request(message: &str) -> Self {
        Self::Http {
            status: 400,
            detail: JsonValue::String(message.to_owned()),
            headers: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn parameter(status: u16, error: &'static str, message: &str) -> Self {
        let detail = details::ParameterDetail { error, message };
        Self::Http {
            status,
            detail: serde_json::to_value(&detail).unwrap_or(JsonValue::Null),
            headers: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn missing_parameter(field: &str) -> Self {
        Self::parameter(
            400,
            "missing_parameter",
            &format!("{field} is required in request body"),
        )
    }

    #[must_use]
    pub fn forbidden(tool_name: &str) -> Self {
        Self::parameter(
            403,
            "forbidden",
            &format!("{tool_name} requires mcp_tool_search_enabled on the key"),
        )
    }

    const fn http_failure(status: u16, detail: JsonValue) -> Self {
        Self::Http {
            status,
            detail,
            headers: BTreeMap::new(),
        }
    }

    #[must_use]
    fn internal(error_type: &str, message: &str) -> Self {
        Self::Internal {
            error_type: error_type.to_owned(),
            message: message.to_owned(),
        }
    }

    // LiteLLM's MCPMissingUserEnvVarsError catch; the 412 body's message is the error's own text
    #[must_use]
    pub fn missing_user_env_vars(error: MCPMissingUserEnvVarsError) -> Self {
        Self::MissingUserEnvVars(Box::new(MissingEnvVars {
            error: "missing_user_env_vars",
            message: error.to_string(),
            server_id: error.server_id,
            server_name: error.server_name,
            missing: error.missing,
            setup_url: error.setup_url,
        }))
    }

    // A ProxyHookError keeps the LiteLLM exception it was raised as; SensitiveDataRoute falls through to the generic 500
    #[must_use]
    pub fn from_hook(error: ProxyHookError) -> Self {
        match error {
            ProxyHookError::Http { status, detail } => {
                Self::http_failure(status, JsonValue::String(detail))
            }
            ProxyHookError::Proxy(exception) => {
                Self::internal(&exception.error_type, &exception.message)
            }
            ProxyHookError::GuardrailRaised {
                message,
                guardrail_name,
                ..
            } => Self::GuardrailRaised(GuardrailBlock {
                error: "guardrail_violation",
                message,
                guardrail_name,
            }),
            ProxyHookError::SensitiveDataRoute(route) => {
                Self::internal("SensitiveDataRouteException", &route.to_string())
            }
            ProxyHookError::ModifyResponse(response) => Self::ModifyResponse(GuardrailBlock {
                error: "guardrail_violation",
                message: response.message.clone(),
                guardrail_name: response.guardrail_name.clone(),
            }),
            ProxyHookError::RejectedRequest { message, .. } => {
                Self::internal("RejectedRequest", &message)
            }
            ProxyHookError::Other(message) => Self::internal("Exception", &message),
        }
    }

    // A pre-call guardrail rejection arrives as the hook's three failure kinds; a ProxyException is not an HTTPException
    #[must_use]
    pub fn from_pre_call(failure: PreCallFailure) -> Self {
        let limited = match failure {
            PreCallFailure::Http { status, detail } => return Self::http_failure(status, detail),
            PreCallFailure::RateLimited(rate) => rate,
            PreCallFailure::Proxy(exception) => {
                return Self::internal(&exception.error_type, &exception.message);
            }
        };
        Self::Http {
            status: 429,
            detail: limited.detail.clone(),
            headers: limited.headers.as_ref().map(header_map).unwrap_or_default(),
        }
    }

    #[must_use]
    pub fn from_access(error: RestAccessError) -> Self {
        match error {
            RestAccessError::Http { status, detail } => Self::http_failure(
                status,
                serde_json::to_value(&detail).unwrap_or(JsonValue::Null),
            ),
            RestAccessError::Port(message) => Self::internal("RestAccessError", &message),
        }
    }

    // LiteLLM re-raises a guardrail error from the logging hook but swallows every other logging failure
    #[must_use]
    pub fn from_log(error: LogError) -> Self {
        match error {
            LogError::Guardrail(hook) => Self::from_hook(hook),
            LogError::Cancelled => Self::internal("CancelledError", CANCELLED_MESSAGE),
            LogError::Failed(message) => Self::internal("MCPLoggingError", &message),
        }
    }

    // The exception's LiteLLM class name and message, as the failure row, its hooks and the log line record them
    fn class(&self) -> (&str, String) {
        match self {
            Self::MissingUserEnvVars(error) => {
                ("MCPMissingUserEnvVarsError", error.message.clone())
            }
            Self::BlockedPii(error) => ("BlockedPiiEntityError", error.message.clone()),
            Self::GuardrailRaised(error) => ("GuardrailRaisedException", error.message.clone()),
            Self::ModifyResponse(error) => ("ModifyResponseException", error.message.clone()),
            Self::UpstreamAuth(error) => ("MCPUpstreamAuthError", error.to_string()),
            Self::Http { detail, .. } => ("HTTPException", detail_message(detail)),
            Self::Internal {
                error_type,
                message,
            } => (error_type.as_str(), message.clone()),
            Self::Serialization(error) => ("SerializationError", error.to_string()),
        }
    }

    #[must_use]
    pub fn call_failure(&self) -> CallFailure {
        let (error_type, message) = self.class();
        CallFailure::new(error_type, &message, "")
    }

    // The log level is LiteLLM's: a missing env var or a relayed upstream 401 is info, every other failure is an error
    pub fn log(&self) {
        let (error_type, message) = self.class();
        match self {
            Self::MissingUserEnvVars(_) | Self::UpstreamAuth(_) => {
                tracing::info!("{error_type} in MCP tool call: {message}");
            }
            Self::BlockedPii(_)
            | Self::GuardrailRaised(_)
            | Self::ModifyResponse(_)
            | Self::Http { .. }
            | Self::Internal { .. }
            | Self::Serialization(_) => {
                tracing::error!("{error_type} in MCP tool call: {message}");
            }
        }
    }

    pub fn reply(&self, facts: Option<&RequestFacts>) -> ToolListReply {
        match self {
            Self::MissingUserEnvVars(error) => {
                ToolListReply::json(412, &DetailBody { detail: error })
            }
            Self::BlockedPii(error) => ToolListReply::json(400, &DetailBody { detail: error }),
            Self::GuardrailRaised(error) | Self::ModifyResponse(error) => {
                ToolListReply::json(400, &DetailBody { detail: error })
            }
            Self::UpstreamAuth(error) => {
                ToolListReply::exception(relay_auth_exception(error, facts))
            }
            Self::Http {
                status,
                detail,
                headers,
            } => {
                let mut reply = ToolListReply::json(*status, &DetailBody { detail });
                reply.headers.clone_from(headers);
                reply
            }
            Self::Internal { message, .. } => details::internal_reply(message),
            Self::Serialization(error) => details::internal_reply(&error.to_string()),
        }
    }
}

// The serde error is behind an Arc because a test fake returns a stored failure, and serde_json::Error is not Clone
impl From<serde_json::Error> for ToolCallFailure {
    fn from(error: serde_json::Error) -> Self {
        Self::Serialization(Arc::new(error))
    }
}
