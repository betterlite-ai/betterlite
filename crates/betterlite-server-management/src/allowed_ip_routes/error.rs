use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_config::sections::settings::ConfigOwnedKeyError;
use betterlite_db::database_availability::chain::Chain;
use betterlite_db::database_availability::projection::service_unavailable_error;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use serde::Serialize;
use thiserror::Error;

use super::overlay::ConfigOverlayPortError;

pub const STORAGE_DISABLED: &str =
    "Set `'STORE_MODEL_IN_DB='True'` in your env to enable this feature.";
const INTERNAL_MESSAGE: &str = "Internal server error";
const INTERNAL_TYPE: &str = "internal_server_error";
const DUPLICATE: &str = "IP address already exists";
const NOT_FOUND: &str = "IP address not found";

#[derive(Debug, Error)]
pub enum AllowedIpError {
    #[error("IP address already exists")]
    Duplicate,
    #[error("IP address not found")]
    NotFound,
    #[error("Set `'STORE_MODEL_IN_DB='True'` in your env to enable this feature.")]
    StorageDisabled,
    #[error(transparent)]
    ConfigOwned(#[from] ConfigOwnedKeyError),
    #[error(transparent)]
    ConfigOverlay(#[from] ConfigOverlayPortError),
    #[error("the allowed IP change could not be served")]
    Internal,
}

#[derive(Serialize)]
struct DetailBody<Detail> {
    detail: Detail,
}

#[derive(Serialize)]
struct ErrorDetail {
    error: &'static str,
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

#[derive(Serialize)]
struct ConfigOwnedDetail {
    error: String,
    keys: [String; 1],
    section: &'static str,
    stored_database_value_ignored: bool,
}

impl IntoResponse for AllowedIpError {
    fn into_response(self) -> Response {
        match self {
            Self::Duplicate => (
                StatusCode::BAD_REQUEST,
                Json(DetailBody { detail: DUPLICATE }),
            )
                .into_response(),
            Self::NotFound => (
                StatusCode::NOT_FOUND,
                Json(DetailBody { detail: NOT_FOUND }),
            )
                .into_response(),
            Self::StorageDisabled => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(DetailBody {
                    detail: ErrorDetail {
                        error: STORAGE_DISABLED,
                    },
                }),
            )
                .into_response(),
            Self::ConfigOwned(error) => config_owned(error),
            Self::ConfigOverlay(ConfigOverlayPortError::DatabaseUnavailable) => {
                database_unavailable()
            }
            error @ (Self::ConfigOverlay(
                ConfigOverlayPortError::Reload | ConfigOverlayPortError::PassThrough,
            )
            | Self::Internal) => internal(&error),
        }
    }
}

// _store_allowed_ips turns ConfigOwnedKeyError into this 400 detail before either operation loads the config
fn config_owned(error: ConfigOwnedKeyError) -> Response {
    let detail = ConfigOwnedDetail {
        error: error.to_string(),
        keys: [error.key],
        section: error.section.name(),
        stored_database_value_ignored: error.shadows_db_value,
    };
    (StatusCode::BAD_REQUEST, Json(DetailBody { detail })).into_response()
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

// otel_unhandled_exception_handler's body: no param or code fields
fn internal(error: &AllowedIpError) -> Response {
    tracing::error!(error = %error, "the allowed IP change failed");
    let body = InternalBody {
        error: InternalMessage {
            message: INTERNAL_MESSAGE,
            error_type: INTERNAL_TYPE,
        },
    };
    (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
}
