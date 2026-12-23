use std::collections::BTreeMap;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::envelope::error_body_call_id;
use betterlite_error::proxy_exception::body::ProxyErrorBody;
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use serde::Serialize;

use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::proxy_logging::adapters::rate_limited_exception;
use crate::routes::chat::headers::failure_headers;
use crate::sse_error_frames::exception_detail_parts;

use super::overlay;

const RAISED_STATUS: u16 = 500;

#[derive(Serialize)]
struct ExceptionReply<'reply> {
    error: ExceptionFields<'reply>,
}

#[derive(Serialize)]
struct ExceptionFields<'reply> {
    #[serde(flatten)]
    body: ProxyErrorBody,
    #[serde(skip_serializing_if = "Option::is_none")]
    litellm_call_id: Option<&'reply str>,
}

// _handle_llm_api_exception: a ProxyException is raised as it is, a rate limit keeps its 429 and an HTTPException goes through proxy_exception_from_http_exception
pub(crate) fn pre_call_exception(failure: PreCallFailure) -> ProxyException {
    match failure {
        PreCallFailure::Proxy(exception) => *exception,
        PreCallFailure::RateLimited(limited) => rate_limited_exception(&limited),
        PreCallFailure::Http { status, detail } => http_exception(status, &detail),
    }
}

// what a during-call or post-call hook raised, as _handle_llm_api_exception answers it
pub(crate) fn hook_exception(error: ProxyHookError) -> ProxyException {
    match error {
        ProxyHookError::Proxy(exception) => *exception,
        ProxyHookError::Http { status, detail }
        | ProxyHookError::GuardrailRaised {
            status,
            message: detail,
            ..
        } => http_exception(status, &JsonValue::String(detail)),
        raised @ (ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::ModifyResponse(_)
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Other(_)) => exception(raised.to_string(), RAISED_STATUS),
    }
}

// the completion and embeddings except clauses: an HTTPException has no message, type or param, so they answer str(e) and getattr's "None"
pub(crate) fn clause_exception(status: u16, detail: &JsonValue) -> ProxyException {
    let text = detail
        .as_str()
        .map_or_else(|| detail.to_string(), str::to_owned);
    clause_raised(format!("{status}: {text}"), status)
}

// what a hook raised, as the completion and embeddings except clauses answer it: a ProxyException as raised, anything else by its message and status_code
pub(crate) fn clause_hook_exception(error: ProxyHookError) -> ProxyException {
    match error {
        ProxyHookError::Proxy(exception) => *exception,
        ProxyHookError::Http { status, detail } => {
            clause_exception(status, &JsonValue::String(detail))
        }
        ProxyHookError::GuardrailRaised {
            message, status, ..
        } => clause_raised(message, status),
        raised @ (ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::ModifyResponse(_)
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Other(_)) => clause_raised(raised.to_string(), RAISED_STATUS),
    }
}

fn clause_raised(message: String, status: u16) -> ProxyException {
    let mut raised = exception(message, status);
    raised.error_type = String::from("None");
    raised.param = Some(String::from("None"));
    raised
}

// a failed step answers under the call id it wrote into its data, else the one the route resolved from the header
pub(crate) fn pre_call_response(
    error: PreCallError,
    resolved: &str,
    include_call_id: bool,
    raised: fn(PreCallFailure) -> ProxyException,
) -> Response {
    let written = error
        .data
        .get("litellm_call_id")
        .and_then(JsonValue::as_str);
    let call_id = written.unwrap_or(resolved).to_owned();
    exception_response(&raised(error.failure), &call_id, include_call_id)
}

// openai_exception_handler: the status is int(code), the body is to_dict() and the exception's headers go out with the call id
pub(crate) fn exception_response(
    exception: &ProxyException,
    call_id: &str,
    include_call_id: bool,
) -> Response {
    let status = exception
        .code
        .parse::<u16>()
        .ok()
        .and_then(|code| StatusCode::from_u16(code).ok())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut headers = failure_headers(None, None, call_id, None);
    overlay(&mut headers, exception.headers.clone());
    let reply = ExceptionReply {
        error: ExceptionFields {
            body: exception.to_body(),
            litellm_call_id: error_body_call_id(include_call_id, Some(call_id)),
        },
    };
    (status, headers, Json(reply)).into_response()
}

fn http_exception(status: u16, detail: &JsonValue) -> ProxyException {
    let (message, structured) = exception_detail_parts(detail);
    let mut raised = exception(message, status);
    raised.provider_specific_fields = structured.unwrap_or_default();
    raised
}

fn exception(message: String, status: u16) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message,
        error_type: openai_error_type_for(status).to_owned(),
        param: None,
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}
