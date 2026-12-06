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

use super::decode::{PatchBodyError, ValidationIssue};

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
    #[error("the request body is not a JSON object")]
    Body(#[from] PatchBodyError),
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
        match &self {
            Self::Forbidden => detail_message(
                StatusCode::FORBIDDEN,
                "Only proxy admins can update UI settings.",
            ),
            Self::NoDatabase => {
                detail_error(StatusCode::INTERNAL_SERVER_ERROR, DATABASE_NOT_CONNECTED)
            }
            Self::StorageDisabled => {
                detail_error(StatusCode::INTERNAL_SERVER_ERROR, STORAGE_DISABLED)
            }
            Self::Derived { keys } => detail_message(
                StatusCode::BAD_REQUEST,
                &format!(
                    "Setting(s) {keys} are derived from the deployment environment and cannot be changed from the UI."
                ),
            ),
            Self::TeamFields { message } => detail_error(StatusCode::BAD_REQUEST, message),
            Self::Enterprise { keys } => detail_error(
                StatusCode::FORBIDDEN,
                &format!(
                    "Setting(s) {keys} are a LiteLLM Enterprise feature and are not available on this build."
                ),
            ),
            Self::Body(error) => validation_response(vec![error.issue()]),
            Self::Validation(issues) => validation_response(issues.clone()),
            Self::Table(error) => table_response(error),
            Self::Stored(_) | Self::Record(_) | Self::Encode(_) | Self::Caller(_) => {
                unhandled(&self)
            }
        }
    }
}

fn detail_message(status: StatusCode, message: &str) -> Response {
    let body = DetailBody { detail: message };
    (status, Json(body)).into_response()
}

fn detail_error(status: StatusCode, message: &str) -> Response {
    let body = DetailBody {
        detail: ErrorDetail { error: message },
    };
    (status, Json(body)).into_response()
}

fn validation_response(issues: Vec<ValidationIssue>) -> Response {
    let body = DetailBody { detail: issues };
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}

fn table_response(error: &TableError) -> Response {
    if let TableError::Database(source) = error {
        if is_native_transport_error(source) {
            return database_unavailable();
        }
    }
    unhandled_table(error)
}

// B1217's projection, whose status is the 503 constant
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

fn unhandled(error: &UiSettingsRouteError) -> Response {
    tracing::error!(error = %error, "the UI settings request failed");
    let body = InternalBody {
        error: InternalMessage {
            message: INTERNAL_MESSAGE,
            error_type: INTERNAL_TYPE,
        },
    };
    (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
}

fn unhandled_table(error: &TableError) -> Response {
    tracing::error!(error = %error, "the UI settings row failed");
    let body = InternalBody {
        error: InternalMessage {
            message: INTERNAL_MESSAGE,
            error_type: INTERNAL_TYPE,
        },
    };
    (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
}
