use std::fmt::Display;

use axum::Json;
use axum::http::StatusCode;
use axum::http::header::{HeaderName, HeaderValue, InvalidHeaderName, InvalidHeaderValue};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_http::user_url::error::InvalidUrl;
use betterlite_vertex::endpoint_target::error::EndpointTargetError;

use super::base::{BaseTargetError, LOCATION_REQUIRED_DETAIL};
use super::deps::{RelayError, StoreAccessError};
use crate::auth::auth_resource_grants::denial_response;
use crate::error_body::json_error;
use crate::guardrails::callback_caps::errors::ProxyException as RelayProxyException;
use crate::mcp::oauth_routes::body_failure;
use crate::passthrough_route_helpers::body::BodyReadError;
use crate::saml_entrypoints::error::internal_error;
use crate::sso_login_entry::response::detail;
use crate::vertex_passthrough_auth::auth::VertexAuthError;

// the Auth and Relay sources carry a ProxyException, so they are boxed to keep the enum under
// result_large_err's 128-byte limit
#[derive(Debug, thiserror::Error)]
pub(crate) enum VertexRouteError {
    #[error("the requested endpoint is not a valid URL")]
    Endpoint(#[source] InvalidUrl),
    #[error(transparent)]
    Auth(#[from] Box<AuthFailure>),
    #[error(transparent)]
    Store(#[from] StoreAccessError),
    #[error(transparent)]
    AuthHeaders(#[from] VertexAuthError),
    #[error(transparent)]
    Base(#[from] BaseTargetError),
    #[error(transparent)]
    Target(#[from] EndpointTargetError),
    #[error(transparent)]
    Body(#[from] BodyReadError),
    #[error("the vertex upstream header name {name} is invalid")]
    HeaderName {
        name: String,
        #[source]
        source: InvalidHeaderName,
    },
    #[error("the vertex upstream header value for {name} is invalid")]
    HeaderValue {
        name: String,
        #[source]
        source: InvalidHeaderValue,
    },
    #[error(transparent)]
    Relay(#[from] Box<RelayError>),
}

impl VertexRouteError {
    pub(crate) fn into_response(self) -> Response {
        match self {
            Self::Auth(failure) => denial_response(as_proxy_exception(&failure).exception()),
            Self::Store(error) => detail(
                StatusCode::from_u16(error.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                &error.detail,
            ),
            Self::AuthHeaders(VertexAuthError::CallerHeaders(error)) => {
                detail(error.status(), &error.to_string())
            }
            Self::AuthHeaders(error) => internal_failure(&error),
            Self::Base(BaseTargetError::LocationRequired) => {
                detail(StatusCode::BAD_REQUEST, LOCATION_REQUIRED_DETAIL)
            }
            Self::Base(BaseTargetError::InvalidLocation) => {
                internal_failure(&BaseTargetError::InvalidLocation)
            }
            Self::Endpoint(error) => internal_failure(&error),
            Self::Target(error) => internal_failure(&error),
            Self::HeaderName { name, source } => {
                internal_failure(&format!("the vertex header {name} is invalid: {source}"))
            }
            Self::HeaderValue { name, source } => internal_failure(&format!(
                "the vertex header {name} has an invalid value: {source}"
            )),
            Self::Body(error) => body_read_response(&error),
            Self::Relay(error) => match *error {
                RelayError::Proxy(exception) => relay_exception_response(&exception),
                RelayError::Other(text) => internal_failure(&text),
            },
        }
    }
}

// the errors is_streaming_request_fn's body read raises carry a ProxyException's status and fields
fn body_read_response(error: &BodyReadError) -> Response {
    match error {
        BodyReadError::Json(source) => body_failure(source),
        BodyReadError::Form(source) => detail(
            StatusCode::BAD_REQUEST,
            &format!("Invalid form payload: {source}"),
        ),
        BodyReadError::Unreadable(message) => json_error(
            StatusCode::BAD_REQUEST,
            message,
            "invalid_request_error",
            "400",
        ),
    }
}

// openai_exception_handler: {"error": to_dict()} at int(code), with the exception's headers copied over
fn relay_exception_response(exception: &RelayProxyException) -> Response {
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
        .and_then(|code| StatusCode::from_u16(code).ok())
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

// the unhandled exceptions LiteLLM's Exception handler turns into its generic 500 body
fn internal_failure(error: &dyn Display) -> Response {
    tracing::error!(%error, "the vertex pass-through request failed");
    internal_error()
}
