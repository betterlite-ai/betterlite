use std::future::Future;
use std::sync::Arc;

use axum::http::StatusCode;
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
    // The read and the write differ only in the config-field call they make, so that call arrives as the body
    async fn with_services<T, Body>(&self, body: Body) -> Result<T, GeneralSettingsError>
    where
        Body:
            AsyncFnOnce(ConfigFieldServices<'_>, &ConfigFieldCaller) -> Result<T, ConfigFieldError>,
    {
        let reply = {
            let mut config = self.state.config.lock().await;
            let caller = admin_caller();
            body(
                services(&self.state, &mut config, self.overlay.as_ref()),
                &caller,
            )
            .await
        };
        reply.map_err(GeneralSettingsError::from)
    }
}

impl GeneralSettingsStore for ProxySettingsStore {
    fn get_field(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<ConfigFieldInfo, GeneralSettingsError>> + Send {
        self.with_services(async |field_services, caller| {
            get_config_general_settings(field_services, caller, name)
                .await
                .map(field_info)
        })
    }

    async fn update_field(&self, update: ConfigFieldUpdate) -> Result<(), GeneralSettingsError> {
        let row = RowFieldUpdate {
            field_name: update.field_name,
            field_value: serde_json::to_value(update.field_value)
                .map_err(|_invalid| internal_failure())?,
            config_type: ConfigType::GeneralSettings,
        };
        self.with_services(async |field_services, caller| {
            update_config_general_settings(field_services, caller, &row)
                .await
                .map(drop)
        })
        .await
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

fn internal_failure() -> GeneralSettingsError {
    GeneralSettingsError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        detail: INTERNAL_MESSAGE.to_owned(),
    }
}
