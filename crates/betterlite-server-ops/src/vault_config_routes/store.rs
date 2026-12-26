use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::{
    auxiliary_repository::repository::TableError, postgres_store::errors::backend,
};
use betterlite_server_management::config_override_support::persist::{
    ConfigOverrideStore, DatabaseConfigOverrideStore,
};

// Some(Null) is an existing row; action selection must not confuse it with no row.
#[async_trait]
pub trait VaultStore: ConfigOverrideStore {
    async fn read(&self) -> Result<Option<JsonValue>, TableError>;
    async fn delete(&self) -> Result<bool, TableError>;
}

#[async_trait]
impl VaultStore for DatabaseConfigOverrideStore {
    async fn read(&self) -> Result<Option<JsonValue>, TableError> {
        let session = self.stores.read_target().session().await?;
        let row = session.query_opt("SELECT config_value::text FROM \"LiteLLM_ConfigOverrides\" WHERE config_type = 'hashicorp_vault'", &[]).await.map_err(|source| TableError::Database(backend(source)))?;
        let Some(found) = row else {
            return Ok(None);
        };
        let text: Option<String> = found
            .try_get(0)
            .map_err(|source| TableError::Database(backend(source)))?;
        text.map_or(Ok(Some(JsonValue::Null)), |value| {
            serde_json::from_str(&value)
                .map(Some)
                .map_err(TableError::Row)
        })
    }
    async fn delete(&self) -> Result<bool, TableError> {
        let session = self.stores.writer.session().await?;
        let count = session
            .execute(
                "DELETE FROM \"LiteLLM_ConfigOverrides\" WHERE config_type = 'hashicorp_vault'",
                &[],
            )
            .await
            .map_err(|source| TableError::Database(backend(source)))?;
        Ok(count != 0)
    }
}
