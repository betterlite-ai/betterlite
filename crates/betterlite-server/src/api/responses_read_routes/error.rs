use axum::Json;
use axum::http::StatusCode;
use axum::http::header::{HeaderName, HeaderValue};
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::responses_id_security::error::ResponsesIdSecurityError;
use betterlite_core::api::responses_poll_state::access::PollDenial;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_error::rate_limit::ProxyRateLimitError;

use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::api::vector_file_routes::failure::{
    detail_response, exception_response, internal_error,
};
use crate::pre_call::failure::{PreCallError, PreCallFailure};

pub(crate) const CALL_ID_HEADER: &str = "x-litellm-call-id";

struct ErrorFields {
    error_type: WireField,
    param: WireField,
    code: WireField,
}

// user_api_key_auth's missing-key answer, before any route work
pub(crate) fn missing_key_response() -> Response {
    envelope(
        401,
        String::from("Authentication Error, No api key passed in."),
        ErrorFields {
            error_type: WireField::Text(String::from("authentication_error")),
            param: WireField::MISSING,
            code: WireField::Text(String::from("401")),
        },
        None,
    )
}

// B004's _handle_llm_api_exception: the mapped status, type, param and string code as an error object
pub(crate) fn failure_response(failure: &ProviderFailure, call_id: Option<&str>) -> Response {
    envelope(
        failure.status,
        failure.message.clone(),
        ErrorFields {
            error_type: failure.error_type.clone(),
            param: failure.param.clone(),
            code: failure.code.clone(),
        },
        call_id,
    )
}

// B929's denial and the polling owner deviation share the 403 permission_error envelope
pub(crate) fn id_denial(error: &ResponsesIdSecurityError, call_id: Option<&str>) -> Response {
    let status = error.status_code();
    let (error_type, code) = if status == 403 {
        (
            WireField::Text(String::from("permission_error")),
            WireField::Text(String::from("403")),
        )
    } else {
        (
            WireField::Text(String::from("internal_server_error")),
            WireField::Text(status.to_string()),
        )
    };
    envelope(
        status,
        error.to_string(),
        ErrorFields {
            error_type,
            param: WireField::Null,
            code,
        },
        call_id,
    )
}

pub(crate) fn poll_denial(denial: PollDenial, call_id: Option<&str>) -> Response {
    envelope(
        403,
        denial.to_string(),
        ErrorFields {
            error_type: WireField::Text(String::from("permission_error")),
            param: WireField::Null,
            code: WireField::Text(String::from("403")),
        },
        call_id,
    )
}

// a pre-call refusal is a proxy exception, a rate limit or an HTTPException; only the last is a detail body
pub(crate) fn pre_call_failure(error: PreCallError) -> Response {
    match error.failure {
        PreCallFailure::Proxy(exception) => exception_response(&exception),
        PreCallFailure::RateLimited(limited) => rate_limited_response(&limited),
        PreCallFailure::Http { status, detail } => {
            let text = detail
                .as_str()
                .map_or_else(|| detail.to_string(), str::to_owned);
            detail_response(status, &text)
        }
    }
}

fn rate_limited_response(limited: &ProxyRateLimitError) -> Response {
    envelope(
        429,
        limited.message.clone(),
        ErrorFields {
            error_type: WireField::Text(String::from("rate_limit_error")),
            param: WireField::Null,
            code: WireField::Text(String::from("429")),
        },
        None,
    )
}

fn envelope(status: u16, message: String, fields: ErrorFields, call_id: Option<&str>) -> Response {
    let http_status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = ErrorResponse {
        error: ErrorObject {
            message,
            error_type: fields.error_type,
            param: fields.param,
            code: fields.code,
        },
    };
    let mut response = (http_status, Json(body)).into_response();
    if let Some(id) = call_id
        && let Ok(value) = HeaderValue::from_str(id)
    {
        response
            .headers_mut()
            .insert(HeaderName::from_static(CALL_ID_HEADER), value);
    }
    response
}

pub(crate) fn internal(message: String) -> Response {
    tracing::warn!(%message, "the responses read route could not finish");
    internal_error()
}
