use std::fmt::Display;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::database_availability::chain::Chain;
use betterlite_db::database_availability::projection::service_unavailable_error;
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use serde::Serialize;
use thiserror::Error;

use crate::ui_settings_state::decode::StoredUiSettingsError;
use crate::ui_settings_state::record::UiSettingsError as RecordValidationError;

use super::decode::ValidationIssue;

const DATABASE_NOT_CONNECTED: &str = "Database not connected. Please connect a database.";
const STORAGE_DISABLED: &str =
    "Set `'STORE_MODEL_IN_DB='True'` in your env to enable this feature.";
const INTERNAL_MESSAGE: &str = "Internal server error";
const INTERNAL_TYPE: &str = "internal_server_error";

#[derive(Debug, Error)]
pub enum UiSettingsRouteError {
    #[error("Only proxy admins can update UI settings.")]
    Forbidden,
    #[error("Database not connected. Please connect a database.")]
    NoDatabase,
    #[error("Set `'STORE_MODEL_IN_DB='True'` in your env to enable this feature.")]
    StorageDisabled,
    #[error("a derived UI setting was changed: {keys}")]
    Derived { keys: String },
    #[error("{message}")]
    TeamFields { message: String },
    #[error("an enterprise UI setting was sent: {keys}")]
    Enterprise { keys: String },
    #[error("the UI settings are invalid")]
    Validation(Vec<ValidationIssue>),
    #[error(transparent)]
    Table(#[from] TableError),
    #[error(transparent)]
    Stored(#[from] StoredUiSettingsError),
    #[error(transparent)]
    Record(#[from] RecordValidationError),
    #[error("the UI settings could not be encoded")]
    Encode(#[from] serde_json::Error),
    #[error("the caller identity could not be read")]
    Caller(#[source] serde_json::Error),
}

#[derive(Serialize)]
struct DetailBody<Detail> {
    detail: Detail,
}

#[derive(Serialize)]
struct ErrorDetail<'text> {
    error: &'text str,
}

// otel_unhandled_exception_handler's body: no param or code fields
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

impl IntoResponse for UiSettingsRouteError {
    fn into_response(self) -> Response {
        let internal = StatusCode::INTERNAL_SERVER_ERROR;
        match &self {
            Self::Forbidden => {
                let body = DetailBody {
                    detail: "Only proxy admins can update UI settings.",
                };
                (StatusCode::FORBIDDEN, Json(body)).into_response()
            }
            Self::NoDatabase => detail_error(internal, DATABASE_NOT_CONNECTED),
            Self::StorageDisabled => detail_error(internal, STORAGE_DISABLED),
            Self::Derived { keys } => {
                let body = DetailBody {
                    detail: format!(
                        "Setting(s) {keys} are derived from the deployment environment and cannot be changed from the UI."
                    ),
                };
                (StatusCode::BAD_REQUEST, Json(body)).into_response()
            }
            Self::TeamFields { message } => detail_error(StatusCode::BAD_REQUEST, message),
            Self::Enterprise { keys } => detail_error(
                StatusCode::FORBIDDEN,
                &format!(
                    "Setting(s) {keys} are a LiteLLM Enterprise feature and are not available on this build."
                ),
            ),
            Self::Validation(issues) => {
                let body = DetailBody {
                    detail: issues.clone(),
                };
                (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
            }
            Self::Table(error) => {
                if let TableError::Database(source) = error
                    && is_native_transport_error(source)
                {
                    // B1217's projection, whose status is the 503 constant
                    let unavailable = service_unavailable_error(&Chain::default());
                    let body = ErrorResponse {
                        error: ErrorObject {
                            message: unavailable.message,
                            error_type: WireField::Text(unavailable.error_type.to_owned()),
                            param: WireField::Text(unavailable.param.to_owned()),
                            code: WireField::Text(unavailable.code.to_owned()),
                        },
                    };
                    return (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response();
                }
                unhandled(error, "the UI settings row failed")
            }
            Self::Stored(_) | Self::Record(_) | Self::Encode(_) | Self::Caller(_) => {
                unhandled(&self.to_string(), "the UI settings request failed")
            }
        }
    }
}

fn detail_error(status: StatusCode, message: &str) -> Response {
    let body = DetailBody {
        detail: ErrorDetail { error: message },
    };
    (status, Json(body)).into_response()
}

fn unhandled(error: &dyn Display, context: &'static str) -> Response {
    tracing::error!(error = %error, context, "the UI settings request failed");
    let body = InternalBody {
        error: InternalMessage {
            message: INTERNAL_MESSAGE,
            error_type: INTERNAL_TYPE,
        },
    };
    (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
}
