use betterlite_core::api::responses_create_call::deps::prompt_status;
use betterlite_core::api::responses_provider_selection::prompting::PromptManagerError;
use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_exception::ProxyException;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{detail}")]
pub struct HttpException {
    pub status: u16,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("sensitive data detected in the request, routing to {route_to_model}")]
pub struct SensitiveRouteError {
    pub session_id: String,
    pub route_to_model: String,
    pub guardrail_name: Option<String>,
    pub sticky_session_routing: bool,
    pub detection_info: BTreeMap<String, JsonValue>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ModifiedResponseError {
    pub message: String,
    pub model: String,
    pub guardrail_name: Option<String>,
    pub detection_info: BTreeMap<String, JsonValue>,
    pub original_response: Option<JsonValue>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProxyHookError {
    #[error("{detail}")]
    Http { status: u16, detail: String },
    #[error("{0}")]
    Proxy(Box<ProxyException>),
    #[error("{message}")]
    GuardrailRaised {
        message: String,
        guardrail_name: Option<String>,
        status: u16,
        blocked_content: bool,
    },
    #[error("{0}")]
    SensitiveDataRoute(Box<SensitiveRouteError>),
    #[error("{0}")]
    ModifyResponse(Box<ModifiedResponseError>),
    #[error("{message}")]
    RejectedRequest { message: String, model: String },
    // a litellm exception from the provider call with its status_code, such as RateLimitError; LiteLLM never counts it as proxy-only
    #[error("{message}")]
    Provider { status: u16, message: String },
    #[error("{0}")]
    Other(String),
}

#[derive(Debug, thiserror::Error)]
pub enum PreCallHookError {
    #[error("{0}")]
    Prompt(#[from] PromptManagerError),
    #[error("{0}")]
    Hook(#[from] ProxyHookError),
}

impl From<PreCallHookError> for ProxyHookError {
    fn from(error: PreCallHookError) -> Self {
        match error {
            PreCallHookError::Hook(hook) => hook,
            PreCallHookError::Prompt(prompt) => match prompt.source {
                Some(source) => Self::Http {
                    status: prompt_status(&source),
                    detail: source.to_string(),
                },
                None => Self::Other(prompt.message),
            },
        }
    }
}

impl From<ProxyException> for ProxyHookError {
    fn from(exception: ProxyException) -> Self {
        Self::Proxy(Box::new(exception))
    }
}

impl From<HttpException> for ProxyHookError {
    fn from(exception: HttpException) -> Self {
        Self::Http {
            status: exception.status,
            detail: exception.detail,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GuardrailGateError {
    #[error("a tag-based event hook cannot be evaluated outside the enterprise tag logic")]
    TagMode,
    #[error("the request's guardrails value is not a list")]
    RequestedNotList,
}

#[must_use]
pub fn is_client_error(error: &ProxyHookError) -> bool {
    match error {
        ProxyHookError::Http { status, .. } => *status < 500,
        ProxyHookError::Proxy(exception) => !code_is_server_range(&exception.code),
        ProxyHookError::GuardrailRaised { .. }
        | ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::ModifyResponse(_)
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Provider { .. }
        | ProxyHookError::Other(_) => false,
    }
}

// LiteLLM gates int() behind isdigit(), so a sign, a space or empty text is never a server code
fn code_is_server_range(code: &str) -> bool {
    if code.is_empty() || !code.as_bytes().iter().all(u8::is_ascii_digit) {
        return false;
    }
    let digits = code.trim_start_matches('0');
    if digits.len() > 3 {
        return true;
    }
    digits.parse::<u16>().is_ok_and(|number| number >= 500)
}

#[must_use]
pub const fn changes_request_flow(error: &ProxyHookError) -> bool {
    match error {
        ProxyHookError::SensitiveDataRoute(_) | ProxyHookError::ModifyResponse(_) => true,
        ProxyHookError::Http { .. }
        | ProxyHookError::Proxy(_)
        | ProxyHookError::GuardrailRaised { .. }
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Provider { .. }
        | ProxyHookError::Other(_) => false,
    }
}
