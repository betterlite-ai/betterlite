use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_server_mcp::proxy_config_state::error::ConfigOwnedDetail;
use serde::Serialize;
use thiserror::Error;

use crate::coordination_redis_routes::reply::{object_detail, text_failure};
use crate::coordination_redis_routes::settings::{SettingsFailure, ValidationFailure};
use crate::settings_services::error::STORAGE_DISABLED;

const NO_DATABASE: &str = "Database not connected. Please connect a database.";

#[derive(Serialize)]
struct ConfigOwnedBody<'detail> {
    detail: &'detail ConfigOwnedDetail,
}

// The statuses the three handlers answer with: LiteLLM's HTTPException details and unhandled 500s.
#[derive(Debug, Error)]
pub enum RouteError {
    #[error("{}", NO_DATABASE)]
    NoDatabase,
    #[error("{}", STORAGE_DISABLED)]
    StorageDisabled,
    #[error("Invalid coordination_redis settings for fields: {0}")]
    InvalidFields(String),
    #[error(
        "coordination_redis needs a connection target: set one of host, url, startup_nodes, or sentinel_nodes"
    )]
    MissingTarget,
    #[error("Error validating coordination Redis settings: {0}")]
    ValidationResolution(String),
    #[error("{}", .0.error)]
    ConfigOwned(Box<ConfigOwnedDetail>),
    #[error("Error reading coordination Redis settings: {0}")]
    Read(SettingsFailure),
    #[error("Error saving coordination Redis settings: {0}")]
    Write(SettingsFailure),
    #[error("Error saving coordination Redis settings: {0}")]
    Internal(String),
}

impl RouteError {
    #[must_use]
    pub fn from_validation(error: ValidationFailure) -> Self {
        match error {
            ValidationFailure::InvalidFields(fields) => Self::InvalidFields(fields),
            ValidationFailure::MissingTarget => Self::MissingTarget,
            ValidationFailure::Resolution(message) => Self::ValidationResolution(message),
        }
    }
}

impl IntoResponse for RouteError {
    fn into_response(self) -> Response {
        let message = self.to_string();
        match &self {
            Self::NoDatabase => object_detail(StatusCode::INTERNAL_SERVER_ERROR, NO_DATABASE),
            // LiteLLM's storage guard message comes from the settings service's own constant.
            Self::StorageDisabled => {
                object_detail(StatusCode::INTERNAL_SERVER_ERROR, STORAGE_DISABLED)
            }
            Self::InvalidFields(_) | Self::MissingTarget => {
                object_detail(StatusCode::BAD_REQUEST, &message)
            }
            Self::ConfigOwned(detail) => (
                StatusCode::BAD_REQUEST,
                Json(ConfigOwnedBody {
                    detail: detail.as_ref(),
                }),
            )
                .into_response(),
            Self::ValidationResolution(_) | Self::Read(_) | Self::Write(_) | Self::Internal(_) => {
                text_failure(&message)
            }
        }
    }
}
