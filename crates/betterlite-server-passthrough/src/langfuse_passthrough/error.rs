use std::collections::BTreeMap;
use std::fmt::Display;

use axum::Json;
use axum::http::HeaderMap;
use axum::http::HeaderName;
use axum::http::HeaderValue;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::response::Response;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_error::proxy_exception::body::ProxyErrorBody;
use serde::Serialize;
use thiserror::Error;

use super::basic_auth::BasicAuthError;
use super::credentials::CredentialsError;
use super::target::TargetError;

const INTERNAL_MESSAGE: &str = "Internal server error";
const INTERNAL_TYPE: &str = "internal_server_error";

#[derive(Debug, Error)]
pub(crate) enum LangfuseError {
    #[error(transparent)]
    BasicAuth(Box<BasicAuthError>),
    #[error(transparent)]
    Credentials(Box<CredentialsError>),
    #[error(transparent)]
    Target(Box<TargetError>),
    #[error(transparent)]
    Auth(Box<ProxyException>),
    #[error(transparent)]
    Relay(Box<ProxyException>),
}

#[derive(Serialize)]
struct ErrorDetail<'text> {
    error: &'text str,
}

#[derive(Serialize)]
struct NestedDetail<'text> {
    detail: ErrorDetail<'text>,
}

#[derive(Serialize)]
struct InternalMessage<'text> {
    message: &'text str,
    #[serde(rename = "type")]
    error_type: &'text str,
}

#[derive(Serialize)]
struct InternalBody<'text> {
    error: InternalMessage<'text>,
}

#[derive(Serialize)]
struct ProxyBody {
    error: ProxyErrorBody,
}

impl IntoResponse for LangfuseError {
    fn into_response(self) -> Response {
        match self {
            Self::BasicAuth(error) => internal_failure(&error),
            Self::Credentials(error) => credentials_response(&error),
            Self::Target(error) => target_response(&error),
            Self::Auth(exception) | Self::Relay(exception) => proxy_exception_response(&exception),
        }
    }
}

// an unhandled exception in LiteLLM reaches Starlette, whose body names the failure no further
fn internal_failure(error: &dyn Display) -> Response {
    tracing::error!(failure = %error, "the Langfuse request failed");
    let message = InternalMessage {
        message: INTERNAL_MESSAGE,
        error_type: INTERNAL_TYPE,
    };
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(InternalBody { error: message }),
    )
        .into_response()
}

// an HTTPException(detail={"error": ...}) answer: FastAPI writes it as {"detail": {"error": ...}}
fn credentials_response(error: &CredentialsError) -> Response {
    match error {
        CredentialsError::MissingDynamic => {
            let message = error.to_string();
            let detail = ErrorDetail { error: &message };
            (StatusCode::BAD_REQUEST, Json(NestedDetail { detail })).into_response()
        }
        CredentialsError::Secret(source) => internal_failure(source),
    }
}

fn target_response(error: &TargetError) -> Response {
    match error {
        TargetError::InvalidPath
        | TargetError::InvalidHost
        | TargetError::Credentials
        | TargetError::Parse { .. }
        | TargetError::Rejected { .. } => {
            let message = error.to_string();
            let detail = ErrorDetail { error: &message };
            (StatusCode::BAD_REQUEST, Json(NestedDetail { detail })).into_response()
        }
        TargetError::HostHeader(_) | TargetError::AuthorizationHeader(_) => internal_failure(error),
    }
}

// openai_exception_handler: the status from the exception code, its body and its own headers
fn proxy_exception_response(exception: &ProxyException) -> Response {
    let status = status_for_code(&exception.code);
    let headers = response_headers(&exception.headers);
    let body = ProxyBody {
        error: exception.to_body(),
    };
    let mut response = (status, Json(body)).into_response();
    response.headers_mut().extend(headers);
    response
}

fn status_for_code(code: &str) -> StatusCode {
    code.parse::<u16>()
        .ok()
        .and_then(|status| StatusCode::from_u16(status).ok())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

fn response_headers(source: &BTreeMap<String, String>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, text) in source {
        let Ok(header_name) = HeaderName::try_from(name.as_str()) else {
            tracing::warn!(header = %name, "the Langfuse exception header name is not valid");
            continue;
        };
        let Ok(header_value) = HeaderValue::from_str(text) else {
            tracing::warn!(header = %name, "the Langfuse exception header value is not valid");
            continue;
        };
        headers.insert(header_name, header_value);
    }
    headers
}
