use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use thiserror::Error;

use super::query::ScimListQueryError;
use crate::error_body::json_error;
use betterlite_error::envelope::DetailBody;
use betterlite_server_management::key_list::query::QueryIssue;
use betterlite_server_management::scim_projections::error::ProjectionError;

#[derive(Debug, Error)]
pub enum ScimDirectoryError {
    #[error(transparent)]
    Projection(#[from] ProjectionError),
    // `filter.split("displayName eq ")[1]` raises this IndexError for a filter that lacks the spaced separator
    #[error("list index out of range")]
    GroupFilterSplit,
}

impl ScimDirectoryError {
    #[must_use]
    pub const fn status_code(&self) -> StatusCode {
        match self {
            Self::Projection(error) => error.status_code(),
            Self::GroupFilterSplit => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

// the `{"error": {...}}` envelope LiteLLM's ProxyException handler renders for every caught exception
#[must_use]
pub fn directory_failure(error: &ScimDirectoryError) -> Response {
    let status = error.status_code();
    json_error(
        status,
        &error.to_string(),
        "internal_server_error",
        &status.as_u16().to_string(),
    )
}

// FastAPI rejects a query value before the handler, so its validation detail replaces the proxy envelope
#[must_use]
pub fn query_failure(errors: &[ScimListQueryError]) -> Response {
    let detail: Vec<QueryIssue> = errors
        .iter()
        .map(|error| QueryIssue {
            kind: error.issue_type(),
            loc: ["query", error.field()],
            msg: String::from(error.message()),
        })
        .collect();
    let body = DetailBody { detail };
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}
