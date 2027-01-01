use betterlite_config::sections::settings::JsonValue;

use super::{GuardrailBlock, ToolCallFailure};
use crate::guardrails::callback_caps::errors::ProxyHookError;

// A ProxyHookError keeps the LiteLLM exception it was raised as; SensitiveDataRoute falls through to the generic 500
impl From<ProxyHookError> for ToolCallFailure {
    fn from(error: ProxyHookError) -> Self {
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
            ProxyHookError::Provider { message, .. } | ProxyHookError::Other(message) => {
                Self::internal("Exception", &message)
            }
        }
    }
}
