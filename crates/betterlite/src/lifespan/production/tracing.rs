use std::convert::Infallible;
use std::sync::{Arc, RwLock};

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
use crate::lifespan::ports::{StepResult, StepUnit, TraceStart, TracingSession};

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
) -> StepResult<Option<TraceStart>>
where
    S: ClickHouseStorage,
    F: Fn(&Settings) -> Result<Receiver<S>, BackendError<S::Error>> + Send + Sync,
{
    let settings = &config.sections.agent_tracing;
    let factory = Factory { settings, connect };
    let loggers = spend_loggers(settings);
    let running = trace_lifecycle::start(settings.enabled, &factory, &loggers, callbacks)
        .await
        .map_err(|source| StepError::new("start_tracing", source))?;
    Ok(running.map(|started| TraceStart {
        receiver: Arc::clone(&started.receiver.runtime),
        session: Box::new(Session {
            callbacks: Arc::clone(callbacks),
            inner: started.session,
        }),
    }))
}

// No value can inhabit this storage until the native bridge exists. In particular it cannot acknowledge a write.
pub(super) enum NoStore {}

impl ClickHouseStorage for NoStore {
    type Error = Infallible;
    async fn insert_rows(&self, _table: &str, _rows: &[SpendLogRecord]) -> Result<(), Infallible> {
        match *self {}
    }
    async fn ensure_schema(&self, _trace: u32, _spend: u32) -> Result<(), Infallible> {
        match *self {}
    }
}
pub(super) fn unavailable(
    settings: &Settings,
) -> Result<Receiver<NoStore>, BackendError<Infallible>> {
    if settings.clickhouse_url.is_none() {
        return Err(BackendError::MissingUrl);
    }
    Err(BackendError::Unavailable)
}
