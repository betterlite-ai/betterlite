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
use secrecy::{ExposeSecret as _, SecretString};

use super::backend::{CloudZeroBackend, CloudZeroRunError, CloudZeroStoreError, ExportRequest};
use crate::finops::cloudzero::schedule::dry_run::{DryRunExport, dry_run_export_usage_data};
use crate::finops::cloudzero::schedule::error::CloudZeroExportError;
use crate::finops::cloudzero::schedule::export::export_usage_data;
use crate::finops::cloudzero::schedule::{
    CloudZeroLogger, CloudZeroSettings as LoggerSettings, DEFAULT_INTERVAL_MINUTES,
    DEFAULT_MAX_FETCHED_RECORDS, ExportPipeline,
};

const API_KEY_ENV: &str = "CLOUDZERO_API_KEY";
const CONNECTION_ID_ENV: &str = "CLOUDZERO_CONNECTION_ID";
const TIMEZONE_ENV: &str = "CLOUDZERO_TIMEZONE";
const DEFAULT_TIMEZONE: &str = "UTC";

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
        let settings = logger_settings(None, self.environment.as_ref());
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
        let settings = logger_settings(settings.as_ref(), self.environment.as_ref());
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

// The environment names CloudZeroLogger.__init__ reads, with the parameters ahead of them.
fn logger_settings(
    stored: Option<&StoredSettings>,
    environment: &dyn EnvironmentLookup,
) -> LoggerSettings {
    LoggerSettings {
        api_key: stored
            .and_then(|settings| settings.api_key.as_ref())
            .and_then(|key| configured_text(Some(key.expose_secret()), API_KEY_ENV, environment))
            .map(SecretString::from),
        connection_id: configured_text(
            stored.and_then(|settings| settings.connection_id.as_deref()),
            CONNECTION_ID_ENV,
            environment,
        )
        .map(SecretString::from),
        timezone: configured_text(
            stored.and_then(|settings| settings.timezone.as_deref()),
            TIMEZONE_ENV,
            environment,
        )
        .unwrap_or_else(|| String::from(DEFAULT_TIMEZONE)),
        interval_minutes: DEFAULT_INTERVAL_MINUTES,
        max_fetched_records: DEFAULT_MAX_FETCHED_RECORDS,
    }
}

fn configured_text(
    parameter: Option<&str>,
    name: &str,
    environment: &dyn EnvironmentLookup,
) -> Option<String> {
    parameter
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| environment.lookup(name).filter(|value| !value.is_empty()))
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
