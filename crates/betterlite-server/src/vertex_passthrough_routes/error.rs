use std::fmt::Display;

use axum::http::StatusCode;
use axum::http::header::{InvalidHeaderName, InvalidHeaderValue};
use axum::response::Response;
use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_http::user_url::error::InvalidUrl;
use betterlite_vertex::endpoint_target::error::EndpointTargetError;

use super::base::{BaseTargetError, LOCATION_REQUIRED_DETAIL};
use super::deps::{RelayError, StoreAccessError};
use crate::app::pass_through::configured::answers::exception_response;
use crate::auth::auth_resource_grants::denial_response;
use crate::passthrough_route_helpers::body::{BodyReadError, read_failure};
use crate::saml_entrypoints::error::internal_error;
use crate::sso_login_entry::response::detail;
use crate::vertex_passthrough_auth::auth::VertexAuthError;

// the two ProxyException-carrying variants are boxed to keep the enum under 128 bytes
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
            Self::Body(error) => read_failure(&error),
            Self::Relay(error) => match *error {
                RelayError::Proxy(exception) => exception_response(&exception),
                RelayError::Other(text) => internal_failure(&text),
            },
        }
    }
}

// the unhandled exceptions LiteLLM's Exception handler turns into its generic 500 body
fn internal_failure(error: &dyn Display) -> Response {
    tracing::error!(%error, "the vertex pass-through request failed");
    internal_error()
}
