use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_error::envelope::error_body_call_id;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_openai::text_completion_request::CompletionRequestError;

use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::proxy_logging::adapters::rate_limited_exception;
use crate::routes::chat::call_hooks::failure::hook_exception;
use crate::routes::chat::headers::failure_headers;
use crate::server::{ErrorBody, ErrorObject};

pub(super) struct FailureAnswer {
    pub(super) status: u16,
    pub(super) error_type: Option<String>,
    pub(super) param: Option<String>,
    pub(super) message: String,
}

pub(super) fn failure_answer(error: DispatchError) -> FailureAnswer {
    match error {
        DispatchError::Rejected {
            status,
            error_type,
            param,
            message,
            ..
        } => FailureAnswer {
            status,
            // the text completion dispatch keeps a null type as an empty string, so it serializes as null again
            error_type: (!error_type.is_empty()).then_some(error_type),
            param,
            message,
        },
        DispatchError::MissingDeployment { model_id } => FailureAnswer {
            status: 400,
            error_type: Some(String::from("invalid_request_error")),
            param: None,
            message: format!("no model_list entry serves the model {model_id}"),
        },
        DispatchError::DeadlineExpired { .. } => FailureAnswer {
            status: 408,
            error_type: Some(String::from("invalid_request_error")),
            param: None,
            message: String::from("the completion call passed its deadline"),
        },
        DispatchError::NotBuilt { .. }
        | DispatchError::UnknownOperation { .. }
        | DispatchError::MismatchedOperation { .. }
        | DispatchError::Rules { .. }
        | DispatchError::Chat { .. }
        | DispatchError::Embedding { .. } => FailureAnswer {
            status: 500,
            error_type: Some(String::from("internal_server_error")),
            param: None,
            message: String::from("the completion call could not be dispatched"),
        },
    }
}

// a body the completion request can't be read from; LiteLLM's provider call raises it as a 400
pub(super) fn request_failure(
    error: &CompletionRequestError,
    body: &[u8],
    call_id: &str,
    include_call_id: bool,
) -> Response {
    let mut include = include_call_id;
    // LiteLLM's _read_request_body reads an empty body as {} and never builds a call id for a body it cannot parse
    if let CompletionRequestError::Body { source } = error {
        include &= body.is_empty() || !(source.is_syntax() || source.is_eof());
    }
    let answer = FailureAnswer {
        status: 400,
        error_type: Some(String::from("invalid_request_error")),
        param: None,
        message: error.to_string(),
    };
    render(&answer, call_id, include)
}

// a step the route could not set up, or an answer it could not encode or read back
pub(super) fn internal_failure(message: &str, call_id: &str, include_call_id: bool) -> Response {
    let answer = FailureAnswer {
        status: 500,
        error_type: Some(String::from("internal_server_error")),
        param: None,
        message: message.to_owned(),
    };
    render(&answer, call_id, include_call_id)
}

// a failed step answers under the call id it wrote into its data, else the one the route resolved from the header
pub(super) fn pre_call_failure(
    error: PreCallError,
    resolved: &str,
    include_call_id: bool,
) -> Response {
    let written = error
        .data
        .get("litellm_call_id")
        .and_then(JsonValue::as_str);
    let call_id = written.unwrap_or(resolved);
    match error.failure {
        PreCallFailure::Http { status, detail } => {
            http_failure(status, &detail, call_id, include_call_id)
        }
        PreCallFailure::Proxy(exception) => exception_failure(&exception, call_id, include_call_id),
        PreCallFailure::RateLimited(limited) => {
            exception_failure(&rate_limited_exception(&limited), call_id, include_call_id)
        }
    }
}

// what a during-call or post-call hook raised, through the same except clause
pub(super) fn hook_failure(
    error: ProxyHookError,
    call_id: &str,
    include_call_id: bool,
) -> Response {
    match error {
        ProxyHookError::Http { status, detail } => {
            http_failure(status, &JsonValue::String(detail), call_id, include_call_id)
        }
        raised @ (ProxyHookError::Proxy(_)
        | ProxyHookError::GuardrailRaised { .. }
        | ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::ModifyResponse(_)
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Other(_)) => {
            exception_failure(&hook_exception(raised), call_id, include_call_id)
        }
    }
}

// the except clause's ProxyException(message, type, param, code): a raised ProxyException keeps all four
fn exception_failure(exception: &ProxyException, call_id: &str, include_call_id: bool) -> Response {
    let answer = FailureAnswer {
        status: exception.code.parse().unwrap_or(500),
        error_type: Some(exception.error_type.clone()),
        param: exception.param.clone(),
        message: exception.message.clone(),
    };
    render(&answer, call_id, include_call_id)
}

// an HTTPException has no message, type or param, so the except clause answers str(e) and getattr's "None"
fn http_failure(status: u16, detail: &JsonValue, call_id: &str, include_call_id: bool) -> Response {
    let text = detail
        .as_str()
        .map_or_else(|| detail.to_string(), str::to_owned);
    let answer = FailureAnswer {
        status,
        error_type: Some(String::from("None")),
        param: Some(String::from("None")),
        message: format!("{status}: {text}"),
    };
    render(&answer, call_id, include_call_id)
}

// proxy_server.py's completion except answers a failure with litellm_call_id_headers alone, so no provider or deployment header comes back
pub(super) fn render(answer: &FailureAnswer, call_id: &str, include_call_id: bool) -> Response {
    let status = StatusCode::from_u16(answer.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = ErrorBody {
        error: ErrorObject {
            message: answer.message.clone(),
            error_type: answer.error_type.clone(),
            param: answer.param.clone(),
            code: answer.status.to_string(),
            provider_specific_fields: None,
            litellm_call_id: error_body_call_id(include_call_id, Some(call_id)).map(str::to_owned),
        },
    };
    (
        status,
        failure_headers(None, None, call_id, None),
        Json(body),
    )
        .into_response()
}
