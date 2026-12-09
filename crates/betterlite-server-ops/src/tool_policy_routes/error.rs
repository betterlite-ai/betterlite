use std::fmt::Display;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::json_body::BodyError;
use serde::Serialize;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ToolPolicyError {
    #[error(transparent)]
    Body(#[from] BodyError),
    #[error("{}", CommonProxyErrors::DbNotConnectedError.as_str())]
    NoDatabase,
    #[error("{detail}")]
    BadRequest { detail: String },
    #[error("{detail}")]
    NotFound { detail: String },
    #[error("{detail}")]
    Failed { detail: String },
}

impl ToolPolicyError {
    #[must_use]
    pub fn scope_exclusive() -> Self {
        Self::BadRequest {
            detail: String::from("Provide either team_id or key_hash, not both"),
        }
    }

    #[must_use]
    pub fn missing_global_policy() -> Self {
        Self::BadRequest {
            detail: String::from("At least one of input_policy or output_policy must be provided"),
        }
    }

    #[must_use]
    pub fn missing_override_scope() -> Self {
        Self::BadRequest {
            detail: String::from(
                "At least one of team_id or key_hash is required to identify the override",
            ),
        }
    }

    #[must_use]
    pub fn scope_not_found() -> Self {
        Self::NotFound {
            detail: String::from("Key or team not found for the given identifier"),
        }
    }

    #[must_use]
    pub fn override_write_failed(tool_name: &str) -> Self {
        Self::Failed {
            detail: format!("Failed to update policy override for tool '{tool_name}'"),
        }
    }

    #[must_use]
    pub fn policy_write_failed(tool_name: &str) -> Self {
        Self::Failed {
            detail: format!("Failed to update policy for tool '{tool_name}'"),
        }
    }

    #[must_use]
    pub fn override_missing(tool_name: &str) -> Self {
        Self::NotFound {
            detail: format!("No override found for tool '{tool_name}' with the given scope"),
        }
    }
}

// Every store failure reaches LiteLLM's `raise HTTPException(status_code=500, detail=str(e))` handler through one mapper.
#[must_use]
pub(crate) fn failure<E>(source: E) -> ToolPolicyError
where
    E: Display,
{
    ToolPolicyError::Failed {
        detail: source.to_string(),
    }
}

#[derive(Serialize)]
pub(crate) struct DetailBody {
    pub(crate) detail: String,
}

impl IntoResponse for ToolPolicyError {
    fn into_response(self) -> Response {
        match self {
            Self::Body(error) => error.into_response(),
            Self::NoDatabase => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(DetailBody {
                    detail: String::from(CommonProxyErrors::DbNotConnectedError.as_str()),
                }),
            )
                .into_response(),
            Self::BadRequest { detail } => {
                (StatusCode::BAD_REQUEST, Json(DetailBody { detail })).into_response()
            }
            Self::NotFound { detail } => {
                (StatusCode::NOT_FOUND, Json(DetailBody { detail })).into_response()
            }
            Self::Failed { detail } => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(DetailBody { detail }),
            )
                .into_response(),
        }
    }
}
