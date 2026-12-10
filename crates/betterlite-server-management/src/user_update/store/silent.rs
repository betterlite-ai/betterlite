use betterlite_db::key_user_writes::retry::{FailureEvent, FailureFuture, FailureSink};
use betterlite_db::migration_ledger::lock::JitterSource;

// The write retry backs off without jitter: a request must not sleep on a random delay it cannot test.
pub(super) struct NoJitter;

impl JitterSource for NoJitter {
    fn uniform_nanos(&self, _upper_exclusive_nanos: u64) -> u64 {
        0
    }
}

// A failed write is reported through the answer the caller gets, not through a sink.
pub(super) struct SilentSink;

impl FailureSink for SilentSink {
    fn record(&self, _event: FailureEvent<'_>) -> FailureFuture<'_> {
        Box::pin(async {})
    }
}

#[cfg(test)]
mod tests;
