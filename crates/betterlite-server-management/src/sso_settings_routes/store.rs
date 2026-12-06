use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::sso_mappings::repository::SSO_CONFIG_ROW_ID;
use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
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

pub struct DatabaseEnvironmentVariables {
    pub store: Arc<PostgresStore>,
    pub availability: Arc<Availability>,
    pub invalidator: Arc<dyn ConfigParamInvalidator>,
}

impl DatabaseEnvironmentVariables {
    fn repository(&self) -> ConfigRepository<'_> {
        let client = PrismaClient {
            writer: self.store.as_ref(),
            reader: self.store.as_ref(),
            availability: self.availability.as_ref(),
        };
        ConfigRepository::new(Some(client), true)
    }
}

#[async_trait]
impl EnvironmentVariablesStore for DatabaseEnvironmentVariables {
    async fn environment_variables(&self) -> Result<Option<JsonData>, ConfigError> {
        let Some(param) = self.repository().get_param(ENVIRONMENT_VARIABLES).await? else {
            return Ok(None);
        };
        Ok(Some(param.param_value))
    }

    async fn update_environment_variables(
        &self,
        entries: &BTreeMap<String, JsonData>,
    ) -> Result<(), ConfigError> {
        self.repository()
            .set_param(ENVIRONMENT_VARIABLES, JsonData::Object(entries.clone()))
            .await?;
        Ok(())
    }

    async fn invalidate_environment_variables(&self) -> Result<(), EnvironmentInvalidationError> {
        self.invalidator.invalidate(ENVIRONMENT_VARIABLES).await
    }
}
