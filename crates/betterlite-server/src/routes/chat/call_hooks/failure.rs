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
// RejectedRequestError sets status_code 400, prefixes its message and BadRequestError prefixes it again
const REJECTED_STATUS: u16 = 400;
pub(crate) const REJECTED_PREFIX: &str = "litellm.BadRequestError: litellm.RejectedRequestError: ";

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

// the completion except clause: a ProxyException goes out as raised, an HTTPException as ProxyException(str(e), "None", "None", status)
pub(crate) fn clause_step_exception(failure: PreCallFailure) -> ProxyException {
    match failure {
        PreCallFailure::Proxy(exception) => *exception,
        PreCallFailure::RateLimited(limited) => rate_limited_exception(&limited),
        PreCallFailure::Http { status, detail } => clause_exception(status, &detail),
    }
}

// which except answers what a call hook raised
#[derive(Clone, Copy)]
pub(crate) enum RaisedAt {
    // _handle_llm_api_exception on chat and embeddings: the type follows the status
    Handler,
    // the completion except clause: str(e) of an HTTPException, with getattr's "None" for type and param
    Clause,
}

// a ProxyException as raised, anything else by its message and status_code
pub(crate) fn hook_exception(error: ProxyHookError, at: RaisedAt) -> ProxyException {
    let (message, status) = match error {
        ProxyHookError::Proxy(exception) => return *exception,
        ProxyHookError::Http { status, detail } => match at {
            RaisedAt::Handler => (detail, status),
            RaisedAt::Clause => (format!("{status}: {detail}"), status),
        },
        ProxyHookError::GuardrailRaised {
            message, status, ..
        } => (message, status),
        ProxyHookError::RejectedRequest { message, .. } => {
            (format!("{REJECTED_PREFIX}{message}"), REJECTED_STATUS)
        }
        raised @ (ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::ModifyResponse(_)
        | ProxyHookError::Other(_)) => (raised.to_string(), RAISED_STATUS),
    };
    match at {
        RaisedAt::Handler => exception(message, status),
        RaisedAt::Clause => clause_raised(message, status),
    }
}

// the completion except clause: an HTTPException has no message, type or param, so it answers str(e) and getattr's "None"
pub(crate) fn clause_exception(status: u16, detail: &JsonValue) -> ProxyException {
    let text = detail
        .as_str()
        .map_or_else(|| detail.to_string(), str::to_owned);
    clause_raised(format!("{status}: {text}"), status)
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

pub(crate) fn exception(message: String, status: u16) -> ProxyException {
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
