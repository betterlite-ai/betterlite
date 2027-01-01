use std::sync::{Arc, RwLock};
use thiserror::Error;

use betterlite_config::sections::agent_tracing::Settings;
use betterlite_config::types::Config;
use betterlite_logging::clickhouse::clickhouse_logging::storage::ClickHouseStorage;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::trace_types::SpendLogRecord;
use betterlite_server::app::callbacks::telemetry::receiver::{
    BackendError, Factory, Receiver, spend_loggers,
};
use betterlite_server_ops::trace_lifecycle;
use betterlite_server_ops::trace_lifecycle::session::TraceSession;

use crate::lifespan::error::StepError;
use crate::lifespan::ports::{StepUnit, TraceStart, TracingSession};

mod tests;

struct Session<S: ClickHouseStorage> {
    callbacks: Arc<RwLock<CallbackRegistry>>,
    inner: TraceSession<S>,
}

impl<S: ClickHouseStorage> TracingSession for Session<S> {
    fn close(self: Box<Self>) -> StepUnit<'static> {
        Box::pin(async move {
            self.inner.close(&self.callbacks).await;
            Ok(())
        })
    }
}

pub(super) async fn start<S, F>(
    config: &Config,
    callbacks: &Arc<RwLock<CallbackRegistry>>,
    connect: F,
) -> Result<Option<TraceStart>, StepError>
where
    S: ClickHouseStorage,
    F: Fn(&Settings) -> Result<Receiver<S>, BackendError<S::Error>> + Send + Sync,
{
    let settings = &config.sections.agent_tracing;
    let factory = Factory(|| connect(settings));
    // the lifespan port carries no runtime overrides, so spend rows read the startup privacy settings
    let loggers = spend_loggers(settings, Arc::new(config.sections.logging_privacy));
    let result = trace_lifecycle::start(settings.enabled, &factory, &loggers, callbacks).await;
    let running = result.map_err(|source| StepError::new("start_tracing", source))?;
    Ok(running.map(|started| TraceStart {
        receiver: Arc::clone(&started.receiver.runtime),
        session: Box::new(Session {
            callbacks: Arc::clone(callbacks),
            inner: started.session,
        }),
    }))
}

// Even if handed directly to the batch logger this port cannot acknowledge a write.
#[derive(Debug, Error)]
#[error("no native ClickHouse trace backend is installed")]
pub(super) struct NoStore;

impl ClickHouseStorage for NoStore {
    type Error = NoStore;
    async fn insert_rows(&self, _table: &str, _rows: &[SpendLogRecord]) -> Result<(), NoStore> {
        Err(Self)
    }
    async fn ensure_schema(&self, _trace: u32, _spend: u32) -> Result<(), NoStore> {
        Err(Self)
    }
}
pub(super) fn unavailable(settings: &Settings) -> Result<Receiver<NoStore>, BackendError<NoStore>> {
    if settings.clickhouse_url.is_none() {
        return Err(BackendError::MissingUrl);
    }
    Err(BackendError::Unavailable)
}
