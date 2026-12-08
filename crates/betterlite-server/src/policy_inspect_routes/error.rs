use std::fmt;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use serde::Serialize;
use thiserror::Error;

use crate::error_body::ModelError;
use crate::error_handlers::request::failure_facts;
use betterlite_server_base::json_body::BodyError;

use super::PolicySyncError;

const INTERNAL_DETAIL: &str = "Internal Server Error";

// The server's shared 422 for a body that never reached the declared shape
#[derive(Debug, Error)]
#[error(transparent)]
pub struct InspectRequestError(#[from] BodyError);

impl IntoResponse for InspectRequestError {
    fn into_response(self) -> Response {
        self.0.into_response()
    }
}

// ModelError carries no Debug, so a query failure travels in a wrapper that renders the same 422
pub struct QueryFailure(pub ModelError);

impl fmt::Debug for QueryFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("QueryFailure")
    }
}

impl IntoResponse for QueryFailure {
    fn into_response(self) -> Response {
        self.0.into_response()
    }
}

#[derive(Debug, Error)]
pub enum PolicyInspectError {
    #[error(transparent)]
    Body(#[from] InspectRequestError),
    #[error("the query parameters do not match the declared types")]
    Query(QueryFailure),
    #[error("the management default auth could not be built")]
    DefaultAuth(#[source] AuthError),
    #[error("Policy engine not initialized. No policies loaded.")]
    NotInitialized,
    #[error("Policy '{policy_name}' not found")]
    PolicyNotFound { policy_name: String },
    #[error("Database not connected")]
    DbNotConnected,
    #[error(transparent)]
    Sync(#[from] PolicySyncError),
}

impl PolicyInspectError {
    const fn status(&self) -> StatusCode {
        match self {
            Self::Body(_) | Self::Query(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::DefaultAuth(_) | Self::DbNotConnected | Self::Sync(_) => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
            Self::NotInitialized | Self::PolicyNotFound { .. } => StatusCode::NOT_FOUND,
        }
    }

    const fn exception_class(&self) -> &'static str {
        match self {
            Self::Body(_) | Self::Query(_) => "RequestValidationError",
            Self::NotInitialized
            | Self::PolicyNotFound { .. }
            | Self::DbNotConnected
            | Self::Sync(_) => "HTTPException",
            Self::DefaultAuth(_) => "Exception",
        }
    }

    // The failure span's facts: LiteLLM's exception class and the status the route answers with
    pub(crate) fn facts(&self) -> ExceptionFacts {
        let status = match self {
            Self::DefaultAuth(_) => None,
            Self::Body(_)
            | Self::Query(_)
            | Self::NotInitialized
            | Self::PolicyNotFound { .. }
            | Self::DbNotConnected
            | Self::Sync(_) => Some(self.status().as_u16()),
        };
        failure_facts(self.exception_class(), self.to_string(), status)
    }
}

#[derive(Serialize)]
struct DetailBody {
    detail: String,
}

impl IntoResponse for PolicyInspectError {
    fn into_response(self) -> Response {
        let status = self.status();
        let detail = self.to_string();
        match self {
            Self::Body(error) => error.into_response(),
            Self::Query(error) => error.into_response(),
            Self::DefaultAuth(_) => {
                let internal = DetailBody {
                    detail: INTERNAL_DETAIL.to_owned(),
                };
                (status, Json(internal)).into_response()
            }
            Self::NotInitialized
            | Self::PolicyNotFound { .. }
            | Self::DbNotConnected
            | Self::Sync(_) => {
                let body = DetailBody { detail };
                (status, Json(body)).into_response()
            }
        }
    }
}
