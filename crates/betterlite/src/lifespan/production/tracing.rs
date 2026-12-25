use std::sync::{Arc, Mutex, PoisonError, RwLock};

use betterlite_logging::clickhouse::clickhouse_logging::storage::ClickHouseStorage;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_server_ops::trace_lifecycle::ports::{ReceiverFactory, ReceiverHandle};
use betterlite_server_ops::trace_lifecycle::session::TraceSession;
use betterlite_server_ops::trace_lifecycle::spend_logger::SpendLoggerFactory;
use betterlite_server_ops::trace_lifecycle::start;
use betterlite_server_ops::tracing_routes::receiver::TraceRuntime;

use crate::job_scheduler::BoxFuture;
use crate::lifespan::error::StepError;
use crate::lifespan::ports::{StepResult, TraceStart, TracingSession};

mod tests;

// B8911's session and the registry it registered into, so stop takes the spend logger out of that same registry once
struct ClosingSession<Storage: ClickHouseStorage> {
    session: Mutex<Option<TraceSession<Storage>>>,
    callbacks: Arc<RwLock<CallbackRegistry>>,
}

impl<Storage: ClickHouseStorage> TracingSession for ClosingSession<Storage> {
    fn close(&self) -> BoxFuture<'_, Result<(), StepError>> {
        let taken = self
            .session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        Box::pin(async move {
            if let Some(session) = taken {
                session.close(&self.callbacks).await;
            }
            Ok::<(), StepError>(())
        })
    }
}

// manage_tracing's enter over the one registry Started carries: the receiver for the routes, the session for stop
pub(super) async fn started<Factory, Loggers>(
    enabled: bool,
    factory: &Factory,
    loggers: &Loggers,
    callbacks: &Arc<RwLock<CallbackRegistry>>,
) -> StepResult<Option<TraceStart>>
where
    Factory: ReceiverFactory,
    Factory::Receiver: ReceiverHandle<Error = Factory::Error> + TraceRuntime + 'static,
    Loggers: SpendLoggerFactory<<Factory::Receiver as ReceiverHandle>::Storage>,
{
    let begun = start(enabled, factory, loggers, callbacks)
        .await
        .map_err(|error| StepError::new("start_tracing", error))?;
    let Some(running) = begun else {
        return Ok(None);
    };
    let receiver: Arc<dyn TraceRuntime> = running.receiver;
    let session = ClosingSession {
        session: Mutex::new(Some(running.session)),
        callbacks: Arc::clone(callbacks),
    };
    Ok(Some(TraceStart {
        session: Box::new(session),
        receiver,
    }))
}
