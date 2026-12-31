use std::sync::{Arc, PoisonError, Weak};

use betterlite_core::api::messages_stream_logging::seams::{LoggingFuture, ReportedFailure};
use betterlite_core::api::messages_stream_logging::{Logged, MessagesStreamLogging};
use betterlite_logging::passthrough_stream_lifecycle::ports::{
    DeferredStreamLogging as _, StreamJobKind, StreamLoggingJob,
};
use opentelemetry::Context;

use super::GatewayStreamSeams;
use crate::proxy_logging::deferred_stream::RequestParking;

impl GatewayStreamSeams {
    pub(in super::super) fn bill(
        &self,
        logging: &MessagesStreamLogging<Self>,
        chunks: Vec<Vec<u8>>,
        teardown: bool,
    ) {
        let parking = self.armed_parking();
        if parking.is_some() {
            self.slots
                .fields
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .deferred_callback = Some(Box::new(ready_log));
        }
        let billed = logging.bill_collected_chunks(chunks, teardown);
        if let (Some(Logged::Parked), Some(request)) = (billed, parking)
            && let Some((callback, args)) = self.slots.take_pending()
        {
            let future = callback(args);
            request.park(StreamLoggingJob {
                kind: StreamJobKind::Success,
                work: Box::pin(async move {
                    if let Err(error) = future.await {
                        tracing::warn!(%error, "the deferred messages stream log failed");
                    }
                }),
            });
        }
    }

    fn armed_parking(&self) -> Option<Arc<RequestParking>> {
        let request =
            Context::map_current(|context| context.get::<Weak<RequestParking>>()?.upgrade())
                .filter(|parking| Arc::ptr_eq(&parking.state, &self.state))?;
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.parked.on_complete.as_ref()?;
        drop(state);
        Some(request)
    }
}

// The messages iterator stores exactly one ready coroutine.
fn ready_log(args: Vec<LoggingFuture>) -> LoggingFuture {
    match <[LoggingFuture; 1]>::try_from(args) {
        Ok([future]) => future,
        Err(unexpected) => Box::pin(async move {
            Err(ReportedFailure {
                kind: "DeferredStreamLogging".to_owned(),
                message: format!("expected one messages log, received {}", unexpected.len()),
            })
        }),
    }
}
