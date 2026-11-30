use std::fmt;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use thiserror::Error;

use crate::guardrails::catalog_apply::body::BodyError;
use crate::guardrails::pipeline_executor::error::PipelineExecError;

#[derive(Serialize)]
struct DetailBody {
    detail: String,
}

// BodyError answers straight with the shared 422 response but carries no Debug of its own
pub struct ValidationFailure(pub(super) BodyError);

impl fmt::Debug for ValidationFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ValidationFailure")
    }
}

#[derive(Debug, Error)]
pub enum PipelineTestError {
    #[error("the request body does not decode")]
    Validation(ValidationFailure),
    #[error("Invalid pipeline: {source}")]
    InvalidPipeline {
        #[source]
        source: serde_json::Error,
    },
    #[error("Error testing pipeline: {source}")]
    Execution {
        #[source]
        source: PipelineExecError,
    },
}

impl IntoResponse for PipelineTestError {
    fn into_response(self) -> Response {
        match self {
            Self::Validation(ValidationFailure(error)) => error.into_response(),
            Self::InvalidPipeline { source } => (
                StatusCode::BAD_REQUEST,
                Json(DetailBody {
                    detail: format!("Invalid pipeline: {source}"),
                }),
            )
                .into_response(),
            Self::Execution { source } => {
                tracing::error!("Error testing pipeline: {source}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(DetailBody {
                        detail: source.to_string(),
                    }),
                )
                    .into_response()
            }
        }
    }
}
