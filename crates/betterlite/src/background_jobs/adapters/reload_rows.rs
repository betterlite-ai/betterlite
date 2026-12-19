use async_trait::async_trait;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::reload_schedule::ReloadSchedule;
use betterlite_db::table_ops::rows::ConfigParamRow;
use betterlite_server_ops::periodic_reloads::config_rows::ReloadConfigRows;
use chrono::{DateTime, Utc};

use super::super::bodies::error::JobBodyError;
use super::super::bodies::ports::ReloadRowsPort;
use crate::db_object_sync::settings_reloads::config_rows::ConfigReloadRows;

#[async_trait]
impl ReloadRowsPort for ConfigReloadRows<LocalMemoryOps> {
    async fn read_schedule(&self) -> Result<Option<ReloadSchedule>, JobBodyError> {
        ReloadConfigRows::read_schedule(self)
            .await
            .map_err(|error| JobBodyError::Message {
                message: error.to_string(),
            })
    }

    async fn record_run(&self, ran_at: DateTime<Utc>) -> Result<(), JobBodyError> {
        ReloadConfigRows::record_run(self, ran_at)
            .await
            .map_err(|error| JobBodyError::Message {
                message: error.to_string(),
            })
    }

    async fn read_beta_headers(&self) -> Result<Option<ConfigParamRow>, JobBodyError> {
        ReloadConfigRows::read_beta_headers(self)
            .await
            .map_err(|error| JobBodyError::Message {
                message: error.to_string(),
            })
    }

    async fn write_beta_headers(&self, value: JsonData) -> Result<(), JobBodyError> {
        ReloadConfigRows::write_beta_headers(self, value)
            .await
            .map_err(|error| JobBodyError::Message {
                message: error.to_string(),
            })
    }

    async fn evict_beta_headers(&self) -> Result<(), JobBodyError> {
        ReloadConfigRows::evict_beta_headers(self)
            .await
            .map_err(|error| JobBodyError::Message {
                message: error.to_string(),
            })
    }
}

mod tests;
