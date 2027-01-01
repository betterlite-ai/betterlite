use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::sso_mappings::repository::SSO_CONFIG_ROW_ID;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::config::{ConfigError, ConfigRepository};
use tokio_postgres::types::ToSql;

use super::state::{
    ConfigParamInvalidator, EnvironmentInvalidationError, EnvironmentVariablesStore,
    SsoSettingsWriter,
};

const ENVIRONMENT_VARIABLES: &str = "environment_variables";

const UPSERT_SQL: &str = r#"INSERT INTO "LiteLLM_SSOConfig" AS entry (id, sso_settings, updated_at)
    VALUES ($1, $2::TEXT::JSONB, CURRENT_TIMESTAMP)
    ON CONFLICT (id) DO UPDATE SET sso_settings = $2::TEXT::JSONB, updated_at = CURRENT_TIMESTAMP"#;

pub struct DatabaseSsoSettingsWriter {
    pub store: Arc<PostgresStore>,
}

#[async_trait]
impl SsoSettingsWriter for DatabaseSsoSettingsWriter {
    async fn upsert_sso_settings(&self, sso_settings: &str) -> Result<(), TableError> {
        let client = self.store.session().await.map_err(TableError::Database)?;
        let parameters: [&(dyn ToSql + Sync); 2] = [&SSO_CONFIG_ROW_ID, &sso_settings];
        client
            .execute(UPSERT_SQL, &parameters)
            .await
            .map_err(|source| TableError::Database(backend(source)))?;
        Ok(())
    }
}

// the config row reads keep LiteLLM's use_writer=True, so only the client is the routed one
pub struct DatabaseEnvironmentVariables {
    pub stores: RoutedStores,
    pub invalidator: Arc<dyn ConfigParamInvalidator>,
}

#[async_trait]
impl EnvironmentVariablesStore for DatabaseEnvironmentVariables {
    async fn environment_variables(&self) -> Result<Option<JsonData>, ConfigError> {
        let Some(param) = ConfigRepository::new(Some(self.stores.client()), true)
            .get_param(ENVIRONMENT_VARIABLES)
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(param.param_value))
    }

    async fn update_environment_variables(
        &self,
        entries: &BTreeMap<String, JsonData>,
    ) -> Result<(), ConfigError> {
        ConfigRepository::new(Some(self.stores.client()), true)
            .set_param(ENVIRONMENT_VARIABLES, JsonData::Object(entries.clone()))
            .await?;
        Ok(())
    }

    async fn invalidate_environment(&self) -> Result<(), EnvironmentInvalidationError> {
        self.invalidator.invalidate(ENVIRONMENT_VARIABLES).await
    }
}
