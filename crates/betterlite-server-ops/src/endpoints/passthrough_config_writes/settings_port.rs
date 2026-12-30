use std::future::Future;

use axum::http::StatusCode;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_availability::chain::Chain;
use betterlite_db::database_availability::projection::service_unavailable_error;
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use thiserror::Error;

use crate::config_fields::error::ConfigFieldError;

const INTERNAL_MESSAGE: &str = "Internal server error";
const UNAUTHENTICATED_MESSAGE: &str = "the API key is not valid";

// LiteLLM's ConfigFieldInfo: one general_settings field as the store currently holds it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigFieldInfo {
    pub field_name: String,
    pub field_value: JsonData,
}

// LiteLLM's ConfigFieldUpdate: the whole field replaced by the list the route built
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigFieldUpdate {
    pub field_name: String,
    pub field_value: JsonData,
}

// the store's refusal keeps the status and detail it chose, so the route answers what a LiteLLM HTTPException would
#[derive(Debug, Clone, Error)]
#[error("the general settings store refused the call with status {status}")]
pub struct GeneralSettingsError {
    pub status: StatusCode,
    pub detail: String,
}

// get_config_general_settings and update_config_general_settings live in proxy_server.py; the routes reach them here
pub trait GeneralSettingsStore: Send + Sync {
    fn get_field(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<ConfigFieldInfo, GeneralSettingsError>> + Send;

    fn update_field(
        &self,
        update: ConfigFieldUpdate,
    ) -> impl Future<Output = Result<(), GeneralSettingsError>> + Send;
}

impl From<ConfigFieldError> for GeneralSettingsError {
    fn from(error: ConfigFieldError) -> Self {
        match error {
            ConfigFieldError::Unauthenticated => Self {
                status: StatusCode::UNAUTHORIZED,
                detail: UNAUTHENTICATED_MESSAGE.to_owned(),
            },
            ConfigFieldError::BadRequest { detail } => Self {
                status: StatusCode::BAD_REQUEST,
                detail,
            },
            ConfigFieldError::Unprocessable { detail } => Self {
                status: StatusCode::UNPROCESSABLE_ENTITY,
                detail: detail.to_owned(),
            },
            ConfigFieldError::Unavailable => Self {
                status: StatusCode::SERVICE_UNAVAILABLE,
                detail: service_unavailable_error(&Chain::default()).message,
            },
            ConfigFieldError::Save(source) => save_failure(source),
            ConfigFieldError::Internal => internal_failure(),
        }
    }
}

// SettingsUpdateError's projection: a refused config-owned key is a 400 with its own detail, a transport failure a 503, the rest a logged 500
fn save_failure(error: ConfigStateError) -> GeneralSettingsError {
    match error {
        ConfigStateError::ConfigOwned(detail) => GeneralSettingsError {
            status: StatusCode::BAD_REQUEST,
            detail: detail.error,
        },
        ConfigStateError::Database { source } if is_native_transport_error(&source) => {
            GeneralSettingsError {
                status: StatusCode::SERVICE_UNAVAILABLE,
                detail: service_unavailable_error(&Chain::default()).message,
            }
        }
        other @ (ConfigStateError::InvalidSetting { .. }
        | ConfigStateError::InvalidStoredSection { .. }
        | ConfigStateError::MissingTeamId { .. }
        | ConfigStateError::WriteConfigFile { .. }
        | ConfigStateError::SerializeConfig { .. }
        | ConfigStateError::Encode { .. }
        | ConfigStateError::Decode { .. }
        | ConfigStateError::Database { .. }
        | ConfigStateError::EnvironmentValue(_)) => {
            tracing::error!(error = %other, "the settings update failed");
            internal_failure()
        }
    }
}

#[must_use]
pub fn internal_failure() -> GeneralSettingsError {
    GeneralSettingsError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        detail: INTERNAL_MESSAGE.to_owned(),
    }
}
