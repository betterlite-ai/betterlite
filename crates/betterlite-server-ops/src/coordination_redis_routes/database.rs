use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::resource_repository::config::ConfigRepository;

use crate::coordination_redis_routes::settings::{GENERAL_SETTINGS_PARAM, SettingsFailure};

// LiteLLM's _read_general_settings and ConfigRepository.set_param over the LiteLLM_Config row.
#[async_trait]
pub trait GeneralSettingsRows: Send + Sync {
    async fn read(&self) -> Result<Option<JsonValue>, SettingsFailure>;

    async fn write(&self, row: &JsonValue) -> Result<(), SettingsFailure>;
}

// B725's repository, built the way LiteLLM builds it: ConfigRepository(prisma_client) reads the row from the writer.
pub struct DatabaseGeneralSettings {
    pub stores: RoutedStores,
}

#[async_trait]
impl GeneralSettingsRows for DatabaseGeneralSettings {
    async fn read(&self) -> Result<Option<JsonValue>, SettingsFailure> {
        let parameter = ConfigRepository::new(Some(self.stores.client()), true)
            .get_param(GENERAL_SETTINGS_PARAM)
            .await
            .map_err(|error| SettingsFailure::Database(error.to_string()))?;
        let Some(value) = parameter.map(|param| param.param_value) else {
            return Ok(None);
        };
        let decoded = serde_json::to_value(&value)
            .map_err(|error| SettingsFailure::Database(error.to_string()))?;
        if decoded.is_object() {
            return Ok(Some(decoded));
        }
        if decoded.is_null() {
            return Ok(None);
        }
        Err(SettingsFailure::NotAnObject)
    }

    async fn write(&self, row: &JsonValue) -> Result<(), SettingsFailure> {
        let data: JsonData = serde_json::from_value(row.clone())
            .map_err(|error| SettingsFailure::Database(error.to_string()))?;
        ConfigRepository::new(Some(self.stores.client()), true)
            .set_param(GENERAL_SETTINGS_PARAM, data)
            .await
            .map(|_stored| ())
            .map_err(|error| SettingsFailure::Database(error.to_string()))
    }
}
