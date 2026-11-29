use std::fmt;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use thiserror::Error;

use crate::guardrails::catalog_apply::body::BodyError;

#[derive(Serialize)]
struct DetailBody {
    detail: String,
}

// BodyError answers straight with the shared 422 response but carries no Debug of its own
pub struct ValidationFailure(BodyError);

impl ValidationFailure {
    pub fn new(error: BodyError) -> Self {
        Self(error)
    }
}

impl fmt::Debug for ValidationFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ValidationFailure")
    }
}

#[derive(Debug, Error)]
pub enum PipelineTestError {
    #[error("the request body does not decode")]
    Validation(ValidationFailure),
    #[error("Invalid pipeline: {reason}")]
    InvalidPipeline { reason: String },
    #[error("Error testing pipeline: {message}")]
    Execution { message: String },
}

impl IntoResponse for PipelineTestError {
    fn into_response(self) -> Response {
        match self {
            Self::Validation(ValidationFailure(error)) => error.into_response(),
            Self::InvalidPipeline { reason } => (
                StatusCode::BAD_REQUEST,
                Json(DetailBody {
                    detail: format!("Invalid pipeline: {reason}"),
                }),
            )
                .into_response(),
            Self::Execution { message } => {
                tracing::error!("Error testing pipeline: {message}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(DetailBody { detail: message }),
                )
                    .into_response()
            }
        }
    }
}
