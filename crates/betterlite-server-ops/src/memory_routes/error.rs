use std::error::Error as _;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_error::envelope::DetailBody;
use betterlite_server_base::error_body::unauthenticated;
use betterlite_server_base::json_body::BodyError;
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::key_list::query::QueryIssue;
use betterlite_server_management::organization_members::response::internal_error;
use thiserror::Error;

use crate::memory_records::error::MemoryHttpError;
use crate::memory_records::store::MemoryLookupError;

#[derive(Debug, Error)]
pub enum MemoryRouteError {
    #[error("the request carries no resolved key")]
    Unauthenticated,
    #[error("the caller's key cannot be rebuilt")]
    Auth(#[source] AuthError),
    #[error("the caller's key fields cannot be read")]
    Caller(#[source] TeamAccessError),
    // BodyError carries the FastAPI validation body itself and has no Display of its own
    #[error("the request body is not a valid memory request")]
    Body(BodyError),
    #[error("the query parameters are not valid")]
    Query(Vec<QueryIssue>),
    #[error(transparent)]
    Http(#[from] MemoryHttpError),
    #[error(transparent)]
    Metadata(serde_json::Error),
    // a store failure outside the route's own try block reaches LiteLLM's global exception handler
    #[error(transparent)]
    Store(TableError),
}

impl From<MemoryLookupError> for MemoryRouteError {
    fn from(error: MemoryLookupError) -> Self {
        match error {
            MemoryLookupError::Http(http) => Self::Http(http),
            MemoryLookupError::Rows(rows) => Self::Store(rows),
        }
    }
}

impl IntoResponse for MemoryRouteError {
    fn into_response(self) -> Response {
        match self {
            Self::Unauthenticated => unauthenticated(),
            Self::Body(error) => error.into_response(),
            Self::Query(issues) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(DetailBody { detail: issues }),
            )
                .into_response(),
            Self::Http(error) => (
                error.status,
                Json(DetailBody {
                    detail: error.detail,
                }),
            )
                .into_response(),
            unhandled @ (Self::Auth(_) | Self::Caller(_) | Self::Metadata(_) | Self::Store(_)) => {
                tracing::error!(error = %unhandled, source = ?unhandled.source(), "Unhandled exception in request");
                internal_error()
            }
        }
    }
}
