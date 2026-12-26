use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::{
    auxiliary_repository::repository::TableError, postgres_store::errors::backend,
};
use betterlite_server_management::config_override_support::persist::{
    ConfigOverrideStore, DatabaseConfigOverrideStore,
};

#[async_trait]
pub trait CyberArkStore: ConfigOverrideStore {
    // Some(Null) preserves row existence for audit action selection.
    async fn fetch(&self) -> Result<Option<JsonValue>, TableError>;
    async fn remove(&self) -> Result<bool, TableError>;
}
#[async_trait]
impl CyberArkStore for DatabaseConfigOverrideStore {
    async fn fetch(&self) -> Result<Option<JsonValue>, TableError> {
        let session = self.stores.read_target().session().await?;
        let row = session
            .query_opt(
                "SELECT config_value::text FROM \"LiteLLM_ConfigOverrides\" WHERE config_type = $1",
                &[&"cyberark"],
            )
            .await
            .map_err(|source| TableError::Database(backend(source)))?;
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
    async fn remove(&self) -> Result<bool, TableError> {
        let session = self.stores.writer.session().await?;
        session
            .execute(
                "DELETE FROM \"LiteLLM_ConfigOverrides\" WHERE config_type = $1",
                &[&"cyberark"],
            )
            .await
            .map(|count| count > 0)
            .map_err(|source| TableError::Database(backend(source)))
    }
}
