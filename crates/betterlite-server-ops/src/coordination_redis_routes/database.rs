use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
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
    pub store: Arc<PostgresStore>,
    pub availability: Availability,
}

impl DatabaseGeneralSettings {
    fn repository(&self) -> ConfigRepository<'_> {
        let client = PrismaClient {
            writer: self.store.as_ref(),
            reader: self.store.as_ref(),
            availability: &self.availability,
        };
        ConfigRepository::new(Some(client), true)
    }
}

#[async_trait]
impl GeneralSettingsRows for DatabaseGeneralSettings {
    async fn read(&self) -> Result<Option<JsonValue>, SettingsFailure> {
        let parameter = self
            .repository()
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
        self.repository()
            .set_param(GENERAL_SETTINGS_PARAM, data)
            .await
            .map(|_stored| ())
            .map_err(|error| SettingsFailure::Database(error.to_string()))
    }
}
