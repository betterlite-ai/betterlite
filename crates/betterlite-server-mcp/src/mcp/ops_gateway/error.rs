use crate::mcp::ops_execution::error::ExecutionError;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::client::tools::result::{
    CallToolResult, ContentBlock, TextContent, ToolCallResult, error_text_result,
};
use betterlite_mcp::rest_access::error::RestAccessError;
use betterlite_mcp::wire_compat::errors::UpstreamAuthError;
use betterlite_prompts::arguments::json::Object;
use std::sync::Arc;
use thiserror::Error;

use crate::mcp::ops_scoping::ancillary::HttpDetail;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;

pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const PROXY_UNAVAILABLE: &str = "Operation unavailable on /mcp/proxy";
const PII_MESSAGE_PREFIX: &str = "Blocked entity detected: ";
const MISSING_USER_ENV_VARS: &str = "MCPMissingUserEnvVarsError";

// The exception classes _execute_mcp_server_tool_call tells apart; everything else takes the generic branch
#[derive(Clone, Debug, Error)]
pub enum GatewayError {
    #[error(transparent)]
    Execution(#[from] Arc<ExecutionError<RestAccessError>>),
    #[error("{message}")]
    Mcp { code: i64, message: String },
    #[error("HTTP {status}")]
    Http { status: u16, detail: JsonValue },
    #[error("upstream authentication required (HTTP {})", .0.status_code)]
    UpstreamAuth(UpstreamAuthError),
    #[error(transparent)]
    Guardrail(ProxyHookError),
    #[error("{message}")]
    Other { error_type: String, message: String },
}

// LiteLLM's _http_detail_message: a dict detail speaks through its error member
#[must_use]
pub fn http_detail_message(detail: &JsonValue) -> String {
    match serde_json::from_value::<HttpDetail>(detail.clone()) {
        Ok(parsed) => parsed.message().to_owned(),
        Err(_error) => detail.to_string(),
    }
}

// The isError CallToolResult _execute_mcp_server_tool_call returns for each exception class it names
#[must_use]
pub fn tool_call_failure(error: &GatewayError) -> ToolCallResult {
    match error {
        GatewayError::Execution(cause) => error_text_result("Error", &cause.to_string()),
        GatewayError::Other {
            error_type,
            message,
        } if error_type == MISSING_USER_ENV_VARS => bare_text_result(message),
        GatewayError::Guardrail(ProxyHookError::GuardrailRaised { message, .. })
            if message.starts_with(PII_MESSAGE_PREFIX) =>
        {
            error_text_result("Error", &format!("Blocked PII entity detected - {message}"))
        }
        GatewayError::Guardrail(ProxyHookError::GuardrailRaised { message, .. }) => {
            error_text_result("Error", &format!("Guardrail violation - {message}"))
        }
        GatewayError::Guardrail(ProxyHookError::Http { detail, .. }) => {
            error_text_result("Error", detail)
        }
        GatewayError::Guardrail(hook) => error_text_result("Error", &hook.to_string()),
        GatewayError::Http { detail, .. } => {
            error_text_result("Error", &http_detail_message(detail))
        }
        GatewayError::UpstreamAuth(_) => error_text_result("Error", &error.to_string()),
        GatewayError::Mcp { message, .. } | GatewayError::Other { message, .. } => {
            error_text_result("Error", message)
        }
    }
}

// MCPMissingUserEnvVarsError is the one class whose text LiteLLM returns without the Error: prefix
fn bare_text_result(message: &str) -> ToolCallResult {
    ToolCallResult::Complete(CallToolResult {
        content: vec![ContentBlock::Text(TextContent {
            text: message.to_owned(),
            extra: Object::new(),
        })],
        is_error: true,
        structured_content: None,
        meta: None,
    })
}

impl From<ExecutionError<RestAccessError>> for GatewayError {
    fn from(error: ExecutionError<RestAccessError>) -> Self {
        if let ExecutionError::UpstreamAuth(challenge) = error {
            Self::UpstreamAuth(challenge)
        } else {
            Self::Execution(Arc::new(error))
        }
    }
}
