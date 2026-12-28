use super::migrations::MigrationSession;
use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::config::{
    ConfigDecodeError, ConfigError, MAX_CONFIG_VALUE_BYTES, decode_config_json,
};
use betterlite_server_ops::coordination_redis_settings::store::{
    GENERAL_SETTINGS, GeneralSettingsStore,
};
const QUERY: &str = r#"SELECT CASE WHEN octet_length(raw) <= $2 THEN raw ELSE '' END AS value, octet_length(raw) AS size FROM (SELECT CASE WHEN t."param_value" IS NULL THEN 'null' WHEN jsonb_typeof(t."param_value") = 'string' THEN t."param_value" #>> '{}' ELSE t."param_value"::text END AS raw FROM "LiteLLM_Config" AS t WHERE t."param_name" = $1) AS settings"#;
const STATEMENT_LIMIT: &str = "SET LOCAL statement_timeout = '10s'";
pub(super) struct RedisSettingsStore<'store> {
    pub(super) store: &'store PostgresStore,
}
impl RedisSettingsStore<'_> {
    async fn guarded_row(&self) -> Result<Option<String>, ConfigError> {
        let session = self.store.session().await.map_err(ConfigError::Database)?;
        let mut guard = MigrationSession(Some(session));
        let fail = |source: tokio_postgres::Error| ConfigError::Database(backend(source));
        let limit = i32::try_from(MAX_CONFIG_VALUE_BYTES).unwrap_or(i32::MAX);
        let row = {
            let client = guard
                .0
                .as_mut()
                .ok_or(ConfigError::Database(DbError::NoDbConnected))?;
            let tx = client.transaction().await.map_err(fail)?;
            tx.batch_execute(STATEMENT_LIMIT).await.map_err(fail)?;
            let param = GENERAL_SETTINGS;
            let record = tx.query_opt(QUERY, &[&param, &limit]).await.map_err(fail)?;
            tx.rollback().await.map_err(fail)?;
            record
        };
        drop(guard.0.take());
        let Some(found) = row else {
            return Ok(None);
        };
        let size: i32 = found.try_get(1).map_err(fail)?;
        if size > limit {
            let len = usize::try_from(size).unwrap_or(usize::MAX);
            return Err(ConfigError::Json(ConfigDecodeError::TooLarge { len }));
        }
        let text = found.try_get(0).map_err(fail)?;
        Ok(Some(text))
    }
}
#[async_trait]
impl GeneralSettingsStore for RedisSettingsStore<'_> {
    async fn general_settings(&self) -> Result<Option<JsonData>, ConfigError> {
        let Some(text) = self.guarded_row().await? else {
            return Ok(None);
        };
        Ok(Some(decode_config_json(text.as_bytes())?))
    }
}
