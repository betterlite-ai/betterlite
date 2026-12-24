use std::sync::Arc;

use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::finops::settings_row::read_settings_row;
use betterlite_db::finops::vantage_settings::VANTAGE_SETTINGS_PARAM_NAME;
use betterlite_db::finops::vantage_settings::VantageSettings as StoredSettings;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::finops::focus::destinations::factory::DestinationProvider;
use betterlite_logging::finops::focus::destinations::factory::error::FactoryError;
use betterlite_logging::finops::focus::destinations::factory::resolve::DestinationOverrides;
use betterlite_logging::finops::focus::engine::source::PostgresUsageSource;
use betterlite_logging::finops::focus::engine::{ExportSettings, FocusExportEngine};
use betterlite_logging::finops::metering::clock::SystemClock;
use betterlite_logging::finops::vantage::destination::VantageDestination;
use betterlite_logging::finops::vantage::sender::{DEFAULT_UPLOAD_TIMEOUT, HttpCsvSender};
use betterlite_logging::finops::vantage::settings::VantageSettings;
use betterlite_models::vantage_endpoints::{VantageExportRequest, VantageExportResponse};

use super::{ExportState, VantageExportError};
use crate::finops::focus::export::{FocusEngineFactory, FocusExporter, FocusLoggerDeps};
use crate::finops::vantage::export::{VantageExportLogger, VantageLogger};
use crate::finops::vantage::settings::VantageLoggerParams;
use crate::finops::vantage_routes::store::VantageStoreError;

pub(super) async fn export(
    state: &ExportState,
    input: VantageExportRequest,
) -> Result<VantageExportResponse, VantageExportError> {
    let registered = state.settings.loggers.snapshot().into_iter().next();
    let logger = match registered {
        Some(instance) => instance,
        None => local_logger(state).await?,
    };
    logger
        .export_usage_data(input.limit, input.start_time_utc, input.end_time_utc)
        .await?;
    Ok(VantageExportResponse {
        message: "Vantage export completed successfully".to_owned(),
        status: "success".to_owned(),
        dry_run_data: None,
        summary: None,
    })
}

async fn local_logger(
    state: &ExportState,
) -> Result<Arc<dyn VantageExportLogger>, VantageExportError> {
    let store = state
        .settings
        .store
        .as_ref()
        .ok_or(VantageExportError::Database)?;
    let settings = store
        .load()
        .await?
        .ok_or(VantageExportError::Unconfigured)?;
    if !stored_row_non_empty(state).await? {
        return Err(VantageExportError::Unconfigured);
    }
    build_logger(state, settings)
}

async fn stored_row_non_empty(state: &ExportState) -> Result<bool, VantageExportError> {
    let database = state
        .database
        .as_deref()
        .ok_or(VantageExportError::Database)?;
    let availability = Availability::default();
    let client = PrismaClient {
        writer: database,
        reader: database,
        availability: &availability,
    };
    let row = read_settings_row(Some(client), VANTAGE_SETTINGS_PARAM_NAME)
        .await
        .map_err(VantageStoreError::from)?;
    Ok(row.is_some_and(|fields| !fields.is_empty()))
}

fn build_logger(
    state: &ExportState,
    settings: StoredSettings,
) -> Result<Arc<dyn VantageExportLogger>, VantageExportError> {
    let database = state
        .database
        .as_ref()
        .ok_or(VantageExportError::Database)?;
    let logger = VantageLogger::new(
        state.environment.as_ref(),
        VantageLoggerParams {
            api_key: settings.api_key,
            integration_token: settings.integration_token,
            base_url: settings.base_url,
            frequency: None,
            interval_seconds: None,
            cron_offset_minute: None,
        },
        FocusLoggerDeps {
            factory: ManualEngine {
                database: Arc::clone(database),
                http: Arc::clone(&state.http),
            },
            clock: Arc::new(SystemClock),
            tasks: state.http.tracker.clone(),
            pod_lock: None,
        },
    )?;
    Ok(Arc::new(logger))
}

struct ManualEngine {
    database: Arc<PostgresStore>,
    http: Arc<ProxiedClient>,
}

impl FocusEngineFactory for ManualEngine {
    type Engine =
        FocusExportEngine<VantageDestination<HttpCsvSender>, PostgresUsageSource, SystemClock>;

    fn create(
        &self,
        settings: ExportSettings,
    ) -> Result<Self::Engine, <Self::Engine as FocusExporter>::Error> {
        FocusExportEngine::new(
            settings,
            Upload(&self.http),
            PostgresUsageSource {
                store: self.database.as_ref().clone(),
            },
            SystemClock,
        )
    }
}

struct Upload<'client>(&'client ProxiedClient);

impl DestinationProvider for Upload<'_> {
    type Destination = VantageDestination<HttpCsvSender>;

    fn create(
        self,
        _provider: &str,
        _prefix: &str,
        overrides: &DestinationOverrides,
    ) -> Result<Self::Destination, FactoryError> {
        let sender = HttpCsvSender {
            client: self.0.clone(),
            deadline: DEFAULT_UPLOAD_TIMEOUT,
        };
        let destination = VantageSettings {
            api_key: overrides.api_key.clone(),
            integration_token: overrides.integration_token.clone(),
            base_url: overrides.base_url.clone(),
        };
        VantageDestination::new(sender, destination).map_err(FactoryError::VantageDestination)
    }
}
