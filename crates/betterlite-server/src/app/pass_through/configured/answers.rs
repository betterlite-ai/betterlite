use std::fmt::Display;

use axum::Json;
use axum::http::StatusCode;
use axum::http::header::{ALLOW, HeaderName, HeaderValue};
use axum::response::{IntoResponse as _, Response};
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use serde::Serialize;

use crate::error_body::json_error;
use crate::guardrails::callback_caps::errors::ProxyException;

// Starlette's answers carry a detail body, and B003's fallback sends the same one
pub(super) fn detail_response(status: StatusCode, detail: &str) -> Response {
    let body = DetailBody {
        detail: detail.to_owned(),
    };
    (status, Json(body)).into_response()
}

// Starlette's 405: the first path-matching route's methods, joined with ", "
pub(super) fn wrong_method_response(allow: &[String]) -> Response {
    let mut response = detail_response(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed");
    let joined = allow.join(", ");
    match HeaderValue::from_str(&joined) {
        Ok(value) => {
            response.headers_mut().insert(ALLOW, value);
        }
        Err(error) => tracing::warn!(%error, "the Allow header cannot be sent"),
    }
    response
}

// openai_exception_handler: {"error": to_dict()} at int(code), with the exception's headers copied over
pub(super) fn exception_response(exception: &ProxyException) -> Response {
    let body = ErrorResponse {
        error: ErrorObject {
            message: exception.message.clone(),
            error_type: WireField::Text(exception.error_type.clone()),
            param: exception
                .param
                .clone()
                .map_or(WireField::Null, WireField::Text),
            code: WireField::Text(exception.code.clone()),
        },
    };
    let status = exception
        .code
        .parse::<u16>()
        .ok()
        .and_then(|value| StatusCode::from_u16(value).ok())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = (status, Json(body)).into_response();
    for (name, value) in &exception.headers {
        let (Ok(header_name), Ok(header_value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_bytes(value.as_bytes()),
        ) else {
            continue;
        };
        response.headers_mut().insert(header_name, header_value);
    }
    response
}

pub(super) fn internal_error(error: &dyn Display) -> Response {
    json_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        &error.to_string(),
        "internal_server_error",
        "500",
    )
}

#[derive(Serialize)]
struct DetailBody {
    detail: String,
}
