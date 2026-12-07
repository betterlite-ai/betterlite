use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::sso_resolution::SsoResolutionError;
use betterlite_auth::sso_types::decode::SsoRecordError;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::database_availability::chain::Chain;
use betterlite_db::database_availability::projection::service_unavailable_error;
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_db::resource_repository::config::ConfigError;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use serde::Serialize;
use thiserror::Error;

use crate::env_value_codec::EnvValueCodecError;

use super::decode::StoredSsoSettingsError;
use super::state::{ConfigOverlayPortError, EnvironmentInvalidationError};

pub const DATABASE_NOT_CONNECTED: &str = "Database not connected. Please connect a database.";
pub const STORAGE_DISABLED: &str =
    "Set `'STORE_MODEL_IN_DB='True'` in your env to enable this feature.";
const INTERNAL_MESSAGE: &str = "Internal server error";
const INTERNAL_TYPE: &str = "internal_server_error";

#[derive(Debug, Error)]
pub enum SsoSettingsError {
    #[error("Database not connected. Please connect a database.")]
    DatabaseNotConnected,
    #[error("Set `'STORE_MODEL_IN_DB='True'` in your env to enable this feature.")]
    StorageDisabled,
    #[error("the request body is not a valid SSO settings record")]
    Request(#[source] SsoRecordError),
    #[error(transparent)]
    Stored(#[from] StoredSsoSettingsError),
    #[error("the SSO config model dump is not a JSON object")]
    ModelDump,
    #[error(transparent)]
    Resolution(#[from] SsoResolutionError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Encrypt(#[from] EnvValueCodecError),
    #[error(transparent)]
    Overlay(#[from] ConfigOverlayPortError),
    #[error(transparent)]
    Store(#[from] TableError),
    #[error(transparent)]
    Cleanup(#[from] EnvironmentCleanupError),
}

// The legacy environment_variables cleanup's own failures, under LiteLLM's one detail prefix.
#[derive(Debug, Error)]
pub enum EnvironmentCleanupError {
    #[error("Error updating environment_variables: {0}")]
    Config(#[from] ConfigError),
    #[error("Error updating environment_variables: {0}")]
    Invalidation(#[from] EnvironmentInvalidationError),
    #[error(
        "Error updating environment_variables: the environment_variables row is not valid JSON"
    )]
    InvalidJson(#[source] serde_json::Error),
    #[error(
        "Error updating environment_variables: the environment_variables row is not a JSON object"
    )]
    NotAnObject,
}

impl IntoResponse for SsoSettingsError {
    fn into_response(self) -> Response {
        match &self {
            Self::DatabaseNotConnected => detail_error(DATABASE_NOT_CONNECTED),
            Self::StorageDisabled => detail_error(STORAGE_DISABLED),
            Self::Request(source) => validation_error(&source.to_string()),
            Self::Cleanup(source) => detail_error(&source.to_string()),
            Self::Overlay(ConfigOverlayPortError::DatabaseUnavailable) => database_unavailable(),
            Self::Overlay(ConfigOverlayPortError::Reload | ConfigOverlayPortError::PassThrough) => {
                unhandled_error(&self)
            }
            Self::Store(TableError::Database(source)) if is_native_transport_error(source) => {
                database_unavailable()
            }
            Self::Store(
                TableError::Database(_)
                | TableError::Batch(_)
                | TableError::Row(_)
                | TableError::MissingRow
                | TableError::RowCount { .. }
                | TableError::Publish { .. },
            )
            | Self::Stored(_)
            | Self::ModelDump
            | Self::Resolution(_)
            | Self::Json(_)
            | Self::Encrypt(_) => unhandled_error(&self),
        }
    }
}

#[derive(Serialize)]
struct DetailBody<'body> {
    detail: DetailError<'body>,
}

#[derive(Serialize)]
struct DetailError<'body> {
    error: &'body str,
}

fn detail_error(detail: &str) -> Response {
    let body = DetailBody {
        detail: DetailError { error: detail },
    };
    (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
}

#[derive(Serialize)]
struct ValidationBody<'body> {
    detail: [ValidationIssue<'body>; 1],
}

#[derive(Serialize)]
struct ValidationIssue<'body> {
    #[serde(rename = "type")]
    error_type: &'static str,
    loc: [&'static str; 1],
    msg: &'body str,
}

fn validation_error(message: &str) -> Response {
    let body = ValidationBody {
        detail: [ValidationIssue {
            error_type: "value_error",
            loc: ["body"],
            msg: message,
        }],
    };
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}

#[derive(Serialize)]
struct InternalBody {
    error: InternalMessage,
}

#[derive(Serialize)]
struct InternalMessage {
    message: &'static str,
    #[serde(rename = "type")]
    error_type: &'static str,
}

fn unhandled_error(error: &SsoSettingsError) -> Response {
    tracing::error!(error = %error, "the SSO settings request failed");
    let body = InternalBody {
        error: InternalMessage {
            message: INTERNAL_MESSAGE,
            error_type: INTERNAL_TYPE,
        },
    };
    (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
}

// B1217's projection, whose status is the 503 constant.
fn database_unavailable() -> Response {
    let unavailable = service_unavailable_error(&Chain::default());
    let body = ErrorResponse {
        error: ErrorObject {
            message: unavailable.message,
            error_type: WireField::Text(unavailable.error_type.to_owned()),
            param: WireField::Text(unavailable.param.to_owned()),
            code: WireField::Text(unavailable.code.to_owned()),
        },
    };
    (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response()
}
