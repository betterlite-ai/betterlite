use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_core::api::container_ownership::errors::ContainerOwnershipError;
use betterlite_core::api::request_body::RequestBodyError;
use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;
use betterlite_error::envelope::DetailBody;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_server_management::user_activity::query::{INT_MESSAGE, issue};
use thiserror::Error;

use crate::api::vector_file_routes::failure::{
    detail_response, exception_response, internal_error,
};

use crate::mcp::oauth_routes::body_failure;

#[derive(Debug, Error)]
#[error("invalid container list limit")]
pub struct InvalidLimit;

// every failure a container route answers with; Access, Owner, Query and Limit are raised outside the guarded section
#[derive(Debug, Error)]
pub enum ContainerRouteError {
    #[error(transparent)]
    Body(#[from] RequestBodyError),
    #[error("custom_llm_provider must be a string")]
    Provider,
    #[error(transparent)]
    Access(#[from] ContainerOwnershipError),
    #[error(transparent)]
    Owner(#[from] OwnerError),
    #[error(transparent)]
    Query(#[from] InvalidLimit),
    #[error("limit must be a non-negative integer, got {limit}")]
    Limit { limit: i64 },
    #[error(transparent)]
    Page(#[from] ResponseRewriteError),
    // _handle_llm_api_exception's answer, raised once for the guarded section
    #[error("{0}")]
    Processing(#[from] Box<ProxyException>),
}

// record_container_owner's failures after the upstream create
#[derive(Debug, Error)]
pub enum OwnerError {
    #[error(transparent)]
    Ownership(#[from] ContainerOwnershipError),
    #[error(transparent)]
    Reply(#[from] ResponseRewriteError),
}

impl OwnerError {
    // the HTTPException create lets through; any other failure is the one endpoints.py logs and swallows
    #[must_use]
    pub const fn http_status(&self) -> Option<u16> {
        match self {
            Self::Ownership(error) => http_status(error),
            Self::Reply(_) => None,
        }
    }
}

// B3362's HTTPException kinds keep their status and detail; a storage failure is the proxy's unhandled 500
#[must_use]
pub const fn http_status(error: &ContainerOwnershipError) -> Option<u16> {
    match error {
        ContainerOwnershipError::NoIdentityScope
        | ContainerOwnershipError::Forbidden
        | ContainerOwnershipError::ConflictingPurpose => Some(error.status_code()),
        ContainerOwnershipError::Table(_)
        | ContainerOwnershipError::Cache(_)
        | ContainerOwnershipError::Encode(_) => None,
    }
}

impl IntoResponse for ContainerRouteError {
    fn into_response(self) -> Response {
        let detail = self.to_string();
        match self {
            Self::Body(error) => body_failure(&error),
            Self::Access(error) => http_status(&error)
                .map_or_else(internal_error, |status| detail_response(status, &detail)),
            Self::Owner(error) => error
                .http_status()
                .map_or_else(internal_error, |status| detail_response(status, &detail)),
            Self::Query(_) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(DetailBody {
                    detail: vec![issue("int_parsing", "limit", INT_MESSAGE)],
                }),
            )
                .into_response(),
            Self::Provider | Self::Limit { .. } => {
                detail_response(StatusCode::BAD_REQUEST.as_u16(), &detail)
            }
            Self::Page(_) => internal_error(),
            Self::Processing(exception) => exception_response(&exception),
        }
    }
}
