use std::collections::BTreeMap;

use axum::Json;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::envelope::DetailBody;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

use super::{LlmApiFailure, PlainFailure, StatusAnswer};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::messages_call::steps::CallStepError;
use crate::messages_call::{CallFailure, MessagesCallError};
use crate::pre_call::failure::PreCallFailure;
use crate::proxy_logging::adapters::rate_limited_exception;
use crate::sse_error_frames::exception_detail_parts;

// ProxyMissingRequiredParamError and RejectedRequestError are 400s, PermissionDeniedError a 403
const BAD_REQUEST: u16 = 400;
const FORBIDDEN: u16 = 403;

// A call step's error with the route type it ran under, since the user_config answer names the route
pub struct RouteCallError {
    pub route_type: &'static str,
    pub error: MessagesCallError,
}

// An exception that carries only a status (or none) and its text
pub struct Raised {
    pub status: Option<u16>,
    pub message: String,
}

impl From<Raised> for PlainFailure {
    fn from(raised: Raised) -> Self {
        Self {
            status: raised.status,
            message: raised.message,
            error_type: None,
            param: None,
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
            headers: BTreeMap::new(),
            response_headers: BTreeMap::new(),
            timeout: None,
            attribute_error: false,
            cooldown_seconds: None,
        }
    }
}

impl From<Raised> for LlmApiFailure {
    fn from(raised: Raised) -> Self {
        Self::Other(Box::new(PlainFailure::from(raised)))
    }
}

impl From<CallFailure> for LlmApiFailure {
    fn from(failure: CallFailure) -> Self {
        let mut plain = PlainFailure::from(Raised {
            status: failure.status,
            message: failure.message,
        });
        plain.error_type = failure.error_type;
        plain.param = failure.param;
        // the class's own headers, already through allowed_response_headers
        plain.headers = failure.headers;
        plain.timeout = failure.timeout;
        plain.cooldown_seconds = failure.cooldown;
        Self::Other(Box::new(plain))
    }
}

impl From<PreCallFailure> for LlmApiFailure {
    fn from(failure: PreCallFailure) -> Self {
        match failure {
            PreCallFailure::Proxy(exception) => Self::Proxy(exception),
            PreCallFailure::RateLimited(limited) => Self::from(rate_limited_exception(&limited)),
            PreCallFailure::Http { status, detail } => Self::from((status, detail)),
        }
    }
}

impl From<ProxyException> for LlmApiFailure {
    fn from(exception: ProxyException) -> Self {
        Self::Proxy(Box::new(exception))
    }
}

// An HTTPException's status and detail, with no headers of its own
impl From<(u16, JsonValue)> for LlmApiFailure {
    fn from((status, detail): (u16, JsonValue)) -> Self {
        Self::Http {
            status,
            detail,
            headers: BTreeMap::new(),
        }
    }
}

impl From<RouteCallError> for LlmApiFailure {
    fn from(failed: RouteCallError) -> Self {
        let RouteCallError { route_type, error } = failed;
        // the mock gate and the unknown model raise HTTPExceptions with a {"error": ...} detail
        if let Some(detail) = error.http_detail() {
            return Self::from((error.status(), detail));
        }
        let message = error.to_string();
        let status = match error {
            MessagesCallError::Steps(step @ CallStepError::MissingParam { .. }) => {
                return Self::Proxy(Box::new(ProxyException::new(ProxyExceptionInit {
                    message,
                    error_type: step.error_type().unwrap_or_default().to_owned(),
                    param: step.param().map(str::to_owned),
                    code: ExceptionCode::Status(i64::from(BAD_REQUEST)),
                    headers: BTreeMap::new(),
                    openai_code: None,
                    provider_specific_fields: BTreeMap::new(),
                })));
            }
            MessagesCallError::Call(failure) => return Self::from(*failure),
            MessagesCallError::UserConfig => {
                return Self::from(Raised {
                    status: Some(BAD_REQUEST),
                    message: format!("user_config is not supported on {route_type}"),
                });
            }
            MessagesCallError::Context(context) => Some(context.status),
            MessagesCallError::Blocked => Some(FORBIDDEN),
            // LiteLLM's data["model"] lookup is a KeyError, which carries no status
            MessagesCallError::MissingModel
            | MessagesCallError::Steps(CallStepError::MockParamsDisabled { .. })
            | MessagesCallError::NotFound(_) => None,
        };
        Self::from(Raised { status, message })
    }
}

impl From<ProxyHookError> for LlmApiFailure {
    fn from(error: ProxyHookError) -> Self {
        let message = error.to_string();
        let status = match error {
            ProxyHookError::Http { status, detail } => {
                return Self::from((status, JsonValue::String(detail)));
            }
            ProxyHookError::Proxy(exception) => return Self::Proxy(exception),
            ProxyHookError::GuardrailRaised { status, .. } => Some(status),
            ProxyHookError::RejectedRequest { .. } => Some(BAD_REQUEST),
            ProxyHookError::SensitiveDataRoute(_)
            | ProxyHookError::ModifyResponse(_)
            | ProxyHookError::Other(_) => None,
        };
        Self::from(Raised { status, message })
    }
}

// The exception post_call_failure_hook is handed: an HTTPException keeps its status and detail text, anything else that is no ProxyException goes by its text
impl From<&LlmApiFailure> for ProxyHookError {
    fn from(failure: &LlmApiFailure) -> Self {
        match failure {
            LlmApiFailure::Proxy(exception) => Self::Proxy(exception.clone()),
            LlmApiFailure::Http { status, detail, .. } => Self::Http {
                status: *status,
                detail: exception_detail_parts(detail).0,
            },
            LlmApiFailure::Upstream { .. } | LlmApiFailure::Other(_) => {
                Self::Other(failure.to_string())
            }
        }
    }
}

// FastAPI's HTTPException answer: {"detail": detail} with its status and headers
impl IntoResponse for StatusAnswer {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut response = (
            status,
            Json(DetailBody {
                detail: &self.detail,
            }),
        )
            .into_response();
        for (name, text) in &self.headers {
            if let (Ok(header), Ok(value)) = (
                HeaderName::try_from(name.as_str()),
                HeaderValue::from_str(text),
            ) {
                response.headers_mut().insert(header, value);
            }
        }
        response
    }
}
