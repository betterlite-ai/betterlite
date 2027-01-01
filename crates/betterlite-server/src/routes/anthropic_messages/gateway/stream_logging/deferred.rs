use std::sync::{Arc, PoisonError, Weak};

use betterlite_core::api::messages_stream_logging::seams::{
    LoggingFuture, LoggingJob, ReportedFailure,
};
use betterlite_core::api::messages_stream_logging::{Logged, MessagesStreamLogging};
use betterlite_logging::logging_state::events::update_completion_start_time;
use betterlite_logging::passthrough_stream_lifecycle::ports::{
    DeferredStreamLogging as _, StreamJobKind, StreamLoggingJob,
};
use opentelemetry::Context;

use super::GatewayStreamSeams;
use crate::proxy_logging::deferred_stream::RequestParking;

impl GatewayStreamSeams {
    pub(in super::super) fn first_chunk(&self) {
        // A fallback shares the request state but replaces this stream and its still-empty log slot.
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.completion_start_time.is_none() {
            update_completion_start_time(&mut state, self.runtime.clock.now());
        }
    }

    pub(in super::super) fn bill(
        &self,
        logging: &MessagesStreamLogging<Self>,
        chunks: Vec<Vec<u8>>,
        teardown: bool,
    ) {
        let parking = self.armed_parking();
        if parking.is_some() {
            self.defer();
        }
        let billed = logging.bill_collected_chunks(chunks, teardown);
        if matches!(billed, Some(Logged::Parked)) {
            self.submit(parking.as_deref());
        }
    }

    // Only the reader polls with the request context. The pump leaves its success job here before EOF.
    pub(super) fn defer(&self) {
        self.slots
            .fields
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .deferred_callback = Some(Box::new(ready_log));
    }

    pub(in super::super) fn submit(&self, parking: Option<&RequestParking>) {
        let Some((callback, args)) = self.slots.take_pending() else {
            return;
        };
        let future = callback(args);
        if let Some(request) = parking {
            request.park(StreamLoggingJob {
                kind: StreamJobKind::Success,
                work: Box::pin(run_deferred_log(future)),
            });
        } else {
            let _admission = self.runtime.messages_worker.enqueue(LoggingJob { future });
        }
    }

    pub(in super::super) fn armed_parking(&self) -> Option<Arc<RequestParking>> {
        let request =
            Context::map_current(|context| context.get::<Weak<RequestParking>>()?.upgrade())
                .filter(|parking| Arc::ptr_eq(&parking.state, &self.state))?;
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.parked.on_complete.as_ref()?;
        drop(state);
        Some(request)
    }
}

async fn run_deferred_log(future: LoggingFuture) {
    if let Err(error) = future.await {
        tracing::warn!(%error, "the deferred messages stream log failed");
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
