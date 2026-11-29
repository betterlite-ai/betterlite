use std::future::Future;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_availability::chain::Chain;
use betterlite_db::database_availability::projection::service_unavailable_error;
use betterlite_db::database_faults::native::is_native_transport_error;

use crate::config_fields::ConfigFieldState;
use crate::config_fields::error::ConfigFieldError;
use crate::config_fields::ports::{ConfigFieldCaller, ConfigFieldServices, PROXY_ADMIN_ROLE};
use crate::config_fields::read::get_config_general_settings;
use crate::config_fields::records::{
    ConfigFieldInfo as RowFieldInfo, ConfigFieldUpdate as RowFieldUpdate, ConfigType,
};
use crate::config_fields::write::update_config_general_settings;
use crate::config_overlay_port::ConfigOverlayPort;
use crate::endpoints::passthrough_config_writes::settings_port::{
    ConfigFieldInfo, ConfigFieldUpdate, GeneralSettingsError, GeneralSettingsStore,
};
use crate::proxy_config_state::error::ConfigStateError;
use crate::proxy_config_state::state::ProxyConfigState;

const INTERNAL_MESSAGE: &str = "Internal server error";
const UNAUTHENTICATED_MESSAGE: &str = "the API key is not valid";

// get_config_general_settings and update_config_general_settings over B8595's services, with the status and detail those services answer
pub struct ProxySettingsStore {
    pub state: ConfigFieldState,
    pub overlay: Arc<dyn ConfigOverlayPort>,
}

impl ProxySettingsStore {
    pub fn new(state: ConfigFieldState, overlay: Arc<dyn ConfigOverlayPort>) -> Self {
        Self { state, overlay }
    }
}

impl GeneralSettingsStore for ProxySettingsStore {
    fn get_field(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<ConfigFieldInfo, GeneralSettingsError>> + Send {
        async move {
            let mut config = self.state.config.lock().await;
            let outcome = get_config_general_settings(
                services(&self.state, &mut config, self.overlay.as_ref()),
                &admin_caller(),
                name,
            )
            .await;
            outcome.map(field_info).map_err(GeneralSettingsError::from)
        }
    }

    fn update_field(
        &self,
        update: ConfigFieldUpdate,
    ) -> impl Future<Output = Result<(), GeneralSettingsError>> + Send {
        async move {
            let mut config = self.state.config.lock().await;
            let row = RowFieldUpdate {
                field_name: update.field_name,
                field_value: json_value(update.field_value),
                config_type: ConfigType::GeneralSettings,
            };
            update_config_general_settings(
                services(&self.state, &mut config, self.overlay.as_ref()),
                &admin_caller(),
                &row,
            )
            .await
            .map(drop)
            .map_err(GeneralSettingsError::from)
        }
    }
}

// The routes carry a principal; a port caller has none, so the store acts with the role LiteLLM's own update route requires
fn admin_caller() -> ConfigFieldCaller {
    ConfigFieldCaller {
        user_id: None,
        user_role: Some(PROXY_ADMIN_ROLE.to_owned()),
        api_key: None,
    }
}

fn services<'run>(
    state: &'run ConfigFieldState,
    config: &'run mut ProxyConfigState,
    overlay: &'run dyn ConfigOverlayPort,
) -> ConfigFieldServices<'run> {
    ConfigFieldServices {
        state: config,
        database: state.database.as_ref(),
        runtime: state.runtime.as_ref(),
        plugins: state.plugins.as_ref(),
        audit: state.audit.as_ref(),
        overlay,
    }
}

fn field_info(row: RowFieldInfo) -> ConfigFieldInfo {
    ConfigFieldInfo {
        field_name: row.field_name,
        field_value: json_data(row.field_value),
    }
}

fn json_data(value: JsonValue) -> JsonData {
    match value {
        JsonValue::Null => JsonData::Null,
        JsonValue::Bool(flag) => JsonData::Bool(flag),
        JsonValue::Number(number) => JsonData::Number(number),
        JsonValue::String(text) => JsonData::String(text),
        JsonValue::Array(items) => JsonData::Array(items.into_iter().map(json_data).collect()),
        JsonValue::Object(entries) => JsonData::Object(
            entries
                .into_iter()
                .map(|(key, entry)| (key, json_data(entry)))
                .collect(),
        ),
    }
}

fn json_value(value: JsonData) -> JsonValue {
    match value {
        JsonData::Null => JsonValue::Null,
        JsonData::Bool(flag) => JsonValue::Bool(flag),
        JsonData::Number(number) => JsonValue::Number(number),
        JsonData::String(text) => JsonValue::String(text),
        JsonData::Array(items) => JsonValue::Array(items.into_iter().map(json_value).collect()),
        JsonData::Object(entries) => JsonValue::Object(
            entries
                .into_iter()
                .map(|(key, entry)| (key, json_value(entry)))
                .collect(),
        ),
    }
}

impl From<ConfigFieldError> for GeneralSettingsError {
    fn from(error: ConfigFieldError) -> Self {
        match error {
            ConfigFieldError::Unauthenticated => Self {
                status: axum::http::StatusCode::UNAUTHORIZED,
                detail: UNAUTHENTICATED_MESSAGE.to_owned(),
            },
            ConfigFieldError::BadRequest { detail } => Self {
                status: axum::http::StatusCode::BAD_REQUEST,
                detail,
            },
            ConfigFieldError::Unprocessable { detail } => Self {
                status: axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                detail: detail.to_owned(),
            },
            ConfigFieldError::Unavailable => Self {
                status: axum::http::StatusCode::SERVICE_UNAVAILABLE,
                detail: unavailable_message(),
            },
            ConfigFieldError::Save(source) => save_failure(source),
            ConfigFieldError::Internal => internal_failure(),
        }
    }
}

// SettingsUpdateError's projection: a refused config-owned key is a 400 with its own detail, a transport failure a 503, the rest a logged 500
fn save_failure(source: ConfigStateError) -> GeneralSettingsError {
    match source {
        ConfigStateError::ConfigOwned(detail) => GeneralSettingsError {
            status: axum::http::StatusCode::BAD_REQUEST,
            detail: detail.error,
        },
        ConfigStateError::Database { source } if is_native_transport_error(&source) => {
            GeneralSettingsError {
                status: axum::http::StatusCode::SERVICE_UNAVAILABLE,
                detail: unavailable_message(),
            }
        }
        other => {
            tracing::error!(error = %other, "the settings update failed");
            internal_failure()
        }
    }
}

fn internal_failure() -> GeneralSettingsError {
    GeneralSettingsError {
        status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        detail: INTERNAL_MESSAGE.to_owned(),
    }
}

fn unavailable_message() -> String {
    service_unavailable_error(&Chain::default()).message
}
