use std::error::Error;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::finops::cloudzero_settings::{
    CLOUDZERO_SETTINGS_PARAM_NAME, CloudZeroSettings as StoredSettings, CloudZeroSettingsWrite,
    get_cloudzero_settings, set_cloudzero_settings,
};
use betterlite_db::finops::settings_row::SettingsRowError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::config::ConfigRepository;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_logging::finops::cloudzero::delivery::transport::{BillingTransport, Clock};
use betterlite_redis::config_sync::table_actions::TableActions as _;
use jiff::tz::TimeZoneDatabase;
use secrecy::ExposeSecret as _;

use super::backend::{CloudZeroBackend, CloudZeroRunError, CloudZeroStoreError, ExportRequest};
use crate::finops::cloudzero::schedule::dry_run::{DryRunExport, dry_run_export_usage_data};
use crate::finops::cloudzero::schedule::error::CloudZeroExportError;
use crate::finops::cloudzero::schedule::export::export_usage_data;
use crate::finops::cloudzero::schedule::{
    CloudZeroLogger, CloudZeroSettings as LoggerSettings, ExportPipeline,
};

pub(crate) struct DatabaseCloudZeroBackend<Sender, Time> {
    pub(crate) store: Arc<PostgresStore>,
    pub(crate) availability: Availability,
    pub(crate) cipher: Arc<DbCipher>,
    pub(crate) environment: Arc<dyn EnvironmentLookup>,
    pub(crate) timezone_database: TimeZoneDatabase,
    pub(crate) transport: Sender,
    pub(crate) clock: Time,
}

impl<Sender, Time> DatabaseCloudZeroBackend<Sender, Time> {
    fn client(&self) -> Option<PrismaClient<'_>> {
        if self.store.pool.is_none() {
            return None;
        }
        Some(PrismaClient {
            writer: self.store.as_ref(),
            reader: self.store.as_ref(),
            availability: &self.availability,
        })
    }
}

#[async_trait]
impl<Sender, Time> CloudZeroBackend for DatabaseCloudZeroBackend<Sender, Time>
where
    Sender: BillingTransport + Clone + Send + Sync + 'static,
    Time: Clock + Clone + Send + Sync + 'static,
{
    async fn read_settings(&self) -> Result<Option<StoredSettings>, CloudZeroStoreError> {
        let Some(client) = self.client() else {
            return Err(CloudZeroStoreError::DatabaseMissing);
        };
        get_cloudzero_settings(Some(client), &self.cipher)
            .await
            .map_err(store_error)
    }

    async fn write_settings(
        &self,
        settings: CloudZeroSettingsWrite,
    ) -> Result<(), CloudZeroStoreError> {
        let Some(client) = self.client() else {
            return Err(CloudZeroStoreError::DatabaseMissing);
        };
        set_cloudzero_settings(Some(client), &self.cipher, &settings)
            .await
            .map_err(store_error)
    }

    async fn delete_settings(&self) -> Result<bool, CloudZeroStoreError> {
        let Some(client) = self.client() else {
            return Err(CloudZeroStoreError::DatabaseMissing);
        };
        let repository = ConfigRepository::new(Some(client), false);
        let table = repository.table()?;
        let deleted = table
            .delete(CLOUDZERO_SETTINGS_PARAM_NAME.to_owned())
            .await?;
        Ok(deleted.is_some())
    }

    async fn dry_run(&self, limit: Option<i64>) -> Result<DryRunExport, CloudZeroRunError> {
        if self.store.pool.is_none() {
            return Err(CloudZeroRunError::DatabaseMissing);
        }
        let settings = logger_settings(None, self.environment.as_ref())?;
        let logger = self.logger(settings);
        dry_run_export_usage_data(&logger, limit)
            .await
            .map_err(run_error)
    }

    async fn export(
        &self,
        settings: Option<StoredSettings>,
        request: ExportRequest,
    ) -> Result<(), CloudZeroRunError> {
        if self.store.pool.is_none() {
            return Err(CloudZeroRunError::DatabaseMissing);
        }
        let settings = logger_settings(settings.as_ref(), self.environment.as_ref())?;
        let logger = self.logger(settings);
        export_usage_data(
            &logger,
            request.limit,
            Some(request.operation),
            request.start_time_utc,
            request.end_time_utc,
        )
        .await
        .map_err(run_error)
    }
}

impl<Sender, Time> DatabaseCloudZeroBackend<Sender, Time>
where
    Sender: BillingTransport + Clone + Sync,
    Time: Clock + Clone,
{
    fn logger(&self, settings: LoggerSettings) -> CloudZeroLogger<Sender, Time> {
        CloudZeroLogger {
            settings,
            pipeline: ExportPipeline {
                store: self.store.as_ref().clone(),
                timezone_database: self.timezone_database.clone(),
                clock: self.clock.clone(),
                transport: self.transport.clone(),
            },
            lease: None,
        }
    }
}

// CloudZeroLogger.__init__: the stored values first, then the environment, then the defaults.
pub(super) fn logger_settings(
    stored: Option<&StoredSettings>,
    environment: &dyn EnvironmentLookup,
) -> Result<LoggerSettings, CloudZeroRunError> {
    LoggerSettings::resolve(
        stored
            .and_then(|settings| settings.api_key.as_ref())
            .map(|key| key.expose_secret()),
        stored.and_then(|settings| settings.connection_id.as_deref()),
        stored.and_then(|settings| settings.timezone.as_deref()),
        environment,
    )
    .map_err(|error| CloudZeroRunError::Failed {
        message: error.to_string(),
    })
}

fn store_error(error: SettingsRowError) -> CloudZeroStoreError {
    match error {
        SettingsRowError::Decrypt { .. } => CloudZeroStoreError::DecryptFailed,
        other => CloudZeroStoreError::Row(other),
    }
}

fn run_error<Failure>(error: CloudZeroExportError<Failure>) -> CloudZeroRunError
where
    Failure: Error + 'static,
{
    if matches!(error, CloudZeroExportError::MissingConfiguration) {
        return CloudZeroRunError::MissingConfiguration;
    }
    CloudZeroRunError::Failed {
        message: error.to_string(),
    }
}
