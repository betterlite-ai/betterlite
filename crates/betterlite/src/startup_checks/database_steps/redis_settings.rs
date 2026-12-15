use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::config::{
    ConfigError, ConfigStoredRow, decode_config_json,
};
use betterlite_server_ops::coordination_redis_settings::store::{
    GENERAL_SETTINGS, GeneralSettingsStore,
};

use super::migrations::MigrationSession;

const GENERAL_SETTINGS_QUERY: &str =
    r#"SELECT row_to_json(t)::text FROM "LiteLLM_Config" AS t WHERE t."param_name" = $1"#;
const REDIS_SETTINGS_TIMEOUT: &str = "SET LOCAL statement_timeout = '10s'";

pub(super) struct RedisSettingsStore {
    pub(super) store: PostgresStore,
}

impl RedisSettingsStore {
    async fn guarded_row(&self) -> Result<Option<String>, ConfigError> {
        let session = self.store.session().await.map_err(ConfigError::Database)?;
        let mut guard = MigrationSession(Some(session));
        let row = {
            let client = guard
                .0
                .as_mut()
                .ok_or(ConfigError::Database(DbError::NoDbConnected))?;
            let transaction = client
                .transaction()
                .await
                .map_err(|source| ConfigError::Database(backend(source)))?;
            transaction
                .batch_execute(REDIS_SETTINGS_TIMEOUT)
                .await
                .map_err(|source| ConfigError::Database(backend(source)))?;
            let record = transaction
                .query_opt(GENERAL_SETTINGS_QUERY, &[&GENERAL_SETTINGS])
                .await
                .map_err(|source| ConfigError::Database(backend(source)))?;
            transaction
                .rollback()
                .await
                .map_err(|source| ConfigError::Database(backend(source)))?;
            record
        };
        drop(guard.0.take());
        let Some(found) = row else {
            return Ok(None);
        };
        let text: String = found
            .try_get(0)
            .map_err(|source| ConfigError::Database(backend(source)))?;
        Ok(Some(text))
    }
}

#[async_trait]
impl GeneralSettingsStore for RedisSettingsStore {
    async fn general_settings(&self) -> Result<Option<JsonData>, ConfigError> {
        let Some(text) = self.guarded_row().await? else {
            return Ok(None);
        };
        let stored: ConfigStoredRow = serde_json::from_str(&text).map_err(TableError::Row)?;
        let value = match stored.param_value {
            JsonData::String(raw) => decode_config_json(raw.as_bytes())?,
            other @ (JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_)) => other,
        };
        Ok(Some(value))
    }
}
