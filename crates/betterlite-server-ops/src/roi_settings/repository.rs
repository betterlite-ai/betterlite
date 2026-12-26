use std::future::Future;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::resource_repository::config::ConfigError;
use betterlite_db::resource_repository::config::ConfigRepository;

use crate::roi_cache::store::ReportRepository;

#[async_trait]
pub trait SettingsRepository: Send + Sync {
    async fn param(&self, name: &str) -> Result<Option<JsonData>, ConfigError>;
    async fn set_param(&self, name: &str, value: JsonData) -> Result<(), ConfigError>;
}

pub struct DatabaseSettingsRepository {
    pub stores: RoutedStores,
}

// LiteLLM builds the repository with use_writer=True, so the row is read from the writer too
#[async_trait]
impl SettingsRepository for DatabaseSettingsRepository {
    async fn param(&self, name: &str) -> Result<Option<JsonData>, ConfigError> {
        let parameter = ConfigRepository::new(Some(self.stores.client()), true)
            .get_param(name)
            .await?;
        Ok(parameter.map(|param| param.param_value))
    }

    async fn set_param(&self, name: &str, value: JsonData) -> Result<(), ConfigError> {
        ConfigRepository::new(Some(self.stores.client()), true)
            .set_param(name, value)
            .await
            .map(|_param| ())
    }
}

// the sync runner needs its repository by value; the Arc is the only object-safe way to keep it
impl ReportRepository for Arc<dyn SettingsRepository> {
    type Error = ConfigError;

    fn get_param(
        &self,
        param_name: &str,
    ) -> impl Future<Output = Result<Option<JsonData>, ConfigError>> + Send {
        let repository = Arc::clone(self);
        async move { repository.param(param_name).await }
    }

    fn set_param(
        &self,
        param_name: &str,
        param_value: JsonData,
    ) -> impl Future<Output = Result<(), ConfigError>> + Send {
        let repository = Arc::clone(self);
        async move { SettingsRepository::set_param(repository.as_ref(), param_name, param_value).await }
    }
}
