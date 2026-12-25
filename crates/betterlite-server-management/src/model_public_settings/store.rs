use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::config::{ConfigError, ConfigRepository};
use thiserror::Error;

pub const LITELLM_SETTINGS: &str = "litellm_settings";

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("no database is connected")]
    Disconnected,
    #[error(transparent)]
    Config(#[from] ConfigError),
}

// LiteLLM's ProxyConfig.get_config and save_config over the litellm_settings row
#[async_trait]
pub trait SettingsStore: Send + Sync {
    async fn litellm_settings(&self) -> Result<Option<JsonData>, StoreError>;
    async fn save_litellm_settings(&self, value: JsonData) -> Result<(), StoreError>;
}

pub struct DatabaseSettingsStore {
    pub store: Arc<PostgresStore>,
    pub availability: Availability,
}

impl DatabaseSettingsStore {
    // LiteLLM builds the repository with use_writer=True, so the row is read from the writer too
    fn repository(&self) -> ConfigRepository<'_> {
        let client = PrismaClient {
            writer: self.store.as_ref(),
            reader: self.store.as_ref(),
            availability: &self.availability,
        };
        ConfigRepository::new(Some(client), true)
    }
}

// LiteLLM's save_config writes the YAML file when no database is connected; this route has no file store
pub struct DisconnectedStore;

#[async_trait]
impl SettingsStore for DisconnectedStore {
    async fn litellm_settings(&self) -> Result<Option<JsonData>, StoreError> {
        Err(StoreError::Disconnected)
    }

    async fn save_litellm_settings(&self, _value: JsonData) -> Result<(), StoreError> {
        Err(StoreError::Disconnected)
    }
}

#[async_trait]
impl SettingsStore for DatabaseSettingsStore {
    async fn litellm_settings(&self) -> Result<Option<JsonData>, StoreError> {
        let parameter = self.repository().get_param(LITELLM_SETTINGS).await?;
        Ok(parameter.map(|param| param.param_value))
    }

    async fn save_litellm_settings(&self, value: JsonData) -> Result<(), StoreError> {
        self.repository().set_param(LITELLM_SETTINGS, value).await?;
        Ok(())
    }
}
