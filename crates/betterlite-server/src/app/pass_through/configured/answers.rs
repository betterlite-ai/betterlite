use std::fmt::Display;

use axum::Json;
use axum::http::StatusCode;
use axum::http::header::{ALLOW, HeaderName, HeaderValue};
use axum::response::{IntoResponse as _, Response};
use serde::Serialize;

use crate::auth::auth_resource_grants::denial_response;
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

// LiteLLM's ProxyException envelope, with the headers the exception carries
pub(super) fn exception_response(exception: &ProxyException) -> Response {
    let mut response = denial_response(exception);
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
