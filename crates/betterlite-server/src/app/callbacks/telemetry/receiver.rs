use betterlite_config::sections::agent_tracing::Settings;
use betterlite_logging::clickhouse::clickhouse_logging::context::LensAnalysis;
use betterlite_logging::clickhouse::clickhouse_logging::settings::{
    ClickHouseSettings, DEFAULT_BATCH_SIZE, DEFAULT_MAX_BUFFERED_ROWS, DEFAULT_MAX_RETRIES,
};
use betterlite_logging::clickhouse::clickhouse_logging::storage::ClickHouseStorage;
use betterlite_logging::logging_privacy::PrivacySource;
use betterlite_server_ops::trace_lifecycle::error::{ReceiverFailure, StartupFailure};
use betterlite_server_ops::trace_lifecycle::ports::{ReceiverFactory, ReceiverHandle};
use betterlite_server_ops::trace_lifecycle::spend_logger::ClickHouseSpendLoggers;
use betterlite_server_ops::tracing_routes::receiver::TraceRuntime;
use std::{error::Error, sync::Arc, time::Duration};
use thiserror::Error;
use tokio_util::task::TaskTracker;

#[derive(Debug, Error)]
pub enum BackendError<E> {
    #[error("CLICKHOUSE_URL is missing")]
    MissingUrl,
    #[error("the native ClickHouse trace store and OTLP codec are unavailable")]
    Unavailable,
    #[error("the trace store failed to start")]
    Storage(#[source] E),
}
impl<E: Error + Send + Sync + 'static> ReceiverFailure for BackendError<E> {
    fn startup_failure(&self) -> StartupFailure {
        match self {
            Self::MissingUrl => StartupFailure::MissingSetting,
            Self::Unavailable => StartupFailure::Runtime,
            Self::Storage(_) => StartupFailure::Storage,
        }
    }
}

pub struct Receiver<S> {
    pub storage: Arc<S>,
    pub runtime: Arc<dyn TraceRuntime>,
}
impl<S: ClickHouseStorage> ReceiverHandle for Receiver<S> {
    type Storage = S;
    type Error = BackendError<S::Error>;
    fn storage(&self) -> Arc<S> {
        Arc::clone(&self.storage)
    }
    async fn start(&self) -> Result<(), Self::Error> {
        self.storage
            .ensure_schema(30, 90)
            .await
            .map_err(BackendError::Storage)
    }
}

pub struct Factory<'config, F> {
    pub settings: &'config Settings,
    pub connect: F,
}
impl<S, F> ReceiverFactory for Factory<'_, F>
where
    S: ClickHouseStorage,
    F: Fn(&Settings) -> Result<Receiver<S>, BackendError<S::Error>> + Send + Sync,
{
    type Error = BackendError<S::Error>;
    type Receiver = Receiver<S>;
    fn build(&self) -> Result<Self::Receiver, Self::Error> {
        (self.connect)(self.settings)
    }
}

#[must_use]
pub fn spend_loggers(
    settings: &Settings,
    privacy: Arc<dyn PrivacySource>,
) -> ClickHouseSpendLoggers {
    // The automatic logger shares the receiver's connection. Its own tracker drains with the batch, after server shutdown.
    let batch = ClickHouseSettings {
        database: settings.clickhouse_database.clone(),
        url: settings.clickhouse_url.clone().unwrap_or_default(),
        batch_size: DEFAULT_BATCH_SIZE,
        flush_interval: Duration::from_secs(1),
        max_buffered_rows: DEFAULT_MAX_BUFFERED_ROWS,
        max_retries: DEFAULT_MAX_RETRIES,
    };
    ClickHouseSpendLoggers {
        settings: batch,
        tasks: TaskTracker::new(),
        lens: LensAnalysis::default(),
        privacy,
    }
}
