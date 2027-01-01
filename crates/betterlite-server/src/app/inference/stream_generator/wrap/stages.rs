use std::sync::{Mutex, PoisonError};

use betterlite_logging::fields::response::ServedTexts;
use betterlite_logging::passthrough_stream_lifecycle::ports::StreamLoggingJob;
use betterlite_models::decisions::Json;

use crate::guardrails::proxy_stream_wrapper::serve_log::ParkedStreamLogging;
use crate::proxy_logging::deferred_stream::RequestParking;

mod tests;

// GuardedStream claims the job before dropping a failing stage, so schedule it only after that poll returns.
pub(super) struct StageLog<'request> {
    pub(super) parking: &'request RequestParking,
    pub(super) pending: Mutex<Option<StreamLoggingJob>>,
}

impl StageLog<'_> {
    pub(super) fn flush(&self) {
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(job) = pending {
            self.parking.schedule_deferred(job);
        }
    }
}

impl ParkedStreamLogging for StageLog<'_> {
    fn record_served_texts(&self, texts: Option<ServedTexts>) {
        self.parking.record_served_texts(texts);
    }

    fn parked_assembled(&self) -> Option<Json> {
        self.parking.parked_assembled()
    }

    fn take_deferred(&self) -> Option<StreamLoggingJob> {
        self.parking.take_deferred()
    }

    fn clear_deferred(&self) {
        self.parking.clear_deferred();
    }

    fn schedule_deferred(&self, job: StreamLoggingJob) {
        *self.pending.lock().unwrap_or_else(PoisonError::into_inner) = Some(job);
    }

    fn record_assembled_for_failure(&self, assembled: &Json) {
        self.parking.record_assembled_for_failure(assembled);
    }
}
