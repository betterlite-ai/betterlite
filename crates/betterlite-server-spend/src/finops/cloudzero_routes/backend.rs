use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::finops::cloudzero_settings::{CloudZeroSettings, CloudZeroSettingsWrite};
use betterlite_db::finops::settings_row::SettingsRowError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::resource_repository::config::ConfigError;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use chrono::{DateTime, Utc};

use crate::finops::cloudzero::schedule::ExportOperation;
use crate::finops::cloudzero::schedule::dry_run::DryRunExport;

// LiteLLM's HTTPException for a missing database, and the decrypt failure _get_cloudzero_settings raises.
#[derive(Debug, thiserror::Error)]
pub enum CloudZeroStoreError {
    #[error("{}", CommonProxyErrors::DbNotConnectedError.as_str())]
    DatabaseMissing,
    #[error("Failed to decrypt CloudZero API key. Check your salt key configuration.")]
    DecryptFailed,
    #[error(transparent)]
    Row(#[from] SettingsRowError),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Table(#[from] TableError),
    #[error(transparent)]
    Database(#[from] DbError),
}

// The CloudZeroLogger method's failure, without its transport type parameter.
#[derive(Debug, Clone, thiserror::Error)]
pub enum CloudZeroRunError {
    #[error("{}", CommonProxyErrors::DbNotConnectedError.as_str())]
    DatabaseMissing,
    #[error(
        "CloudZero configuration missing. Please set CLOUDZERO_API_KEY and CLOUDZERO_CONNECTION_ID environment variables."
    )]
    MissingConfiguration,
    #[error("{message}")]
    Failed { message: String },
}

#[derive(Debug, Clone, Copy)]
pub struct ExportRequest {
    pub limit: Option<i64>,
    pub operation: ExportOperation,
    pub start_time_utc: Option<DateTime<Utc>>,
    pub end_time_utc: Option<DateTime<Utc>>,
}

#[async_trait]
pub trait CloudZeroBackend: Send + Sync {
    async fn read_settings(&self) -> Result<Option<CloudZeroSettings>, CloudZeroStoreError>;

    async fn write_settings(
        &self,
        settings: CloudZeroSettingsWrite,
    ) -> Result<(), CloudZeroStoreError>;

    // true when the row existed and the delete ran; false is the route's 404.
    async fn delete_settings(&self) -> Result<bool, CloudZeroStoreError>;

    async fn dry_run(&self, limit: Option<i64>) -> Result<DryRunExport, CloudZeroRunError>;

    // None is an unconfigured row: LiteLLM still lets the logger fall back to its environment.
    async fn export(
        &self,
        settings: Option<CloudZeroSettings>,
        request: ExportRequest,
    ) -> Result<(), CloudZeroRunError>;
}
