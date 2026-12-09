use axum::Json;
use axum::http::HeaderValue;
use axum::http::StatusCode;
use axum::http::header::ALLOW;
use axum::response::{IntoResponse as _, Response};
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use serde::Serialize;

use crate::daily_activity_export::error::ExportError;
use crate::daily_activity_export::query::QueryIssue;

const NO_API_KEY_MESSAGE: &str = "Authentication Error, No api key passed in.";

#[derive(Serialize)]
struct DetailBody<T> {
    detail: T,
}

#[derive(Serialize)]
struct MethodText {
    detail: &'static str,
}

#[derive(Serialize)]
struct AuthenticationBody {
    error: AuthenticationDetail,
}

#[derive(Serialize)]
struct AuthenticationDetail {
    message: &'static str,
    #[serde(rename = "type")]
    kind: &'static str,
    param: &'static str,
    code: &'static str,
}

// Starlette's default 405 carries `allow: GET`; the response sets it so axum does not add its GET, HEAD pair.
pub(super) async fn method_not_allowed() -> Response {
    let mut response = (
        StatusCode::METHOD_NOT_ALLOWED,
        Json(MethodText {
            detail: "Method Not Allowed",
        }),
    )
        .into_response();
    response
        .headers_mut()
        .insert(ALLOW, HeaderValue::from_static("GET"));
    response
}

pub(super) fn validation(issues: Vec<QueryIssue>) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(DetailBody { detail: issues }),
    )
        .into_response()
}

pub(super) fn no_credentials() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(AuthenticationBody {
            error: AuthenticationDetail {
                message: NO_API_KEY_MESSAGE,
                kind: "auth_error",
                param: "None",
                code: "401",
            },
        }),
    )
        .into_response()
}

pub(super) fn database_not_connected() -> Response {
    ExportError::http(
        500,
        CommonProxyErrors::DbNotConnectedError.as_str().to_owned(),
    )
    .into_response()
}
