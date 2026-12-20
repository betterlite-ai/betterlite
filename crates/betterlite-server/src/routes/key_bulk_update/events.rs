use betterlite_db::key_user_writes::retry::{FailureEvent, FailureFuture, FailureSink};

pub(super) struct Diagnostics;
#[cfg_attr(test, mutants::skip)]
impl FailureSink for Diagnostics {
    fn record(&self, _event: FailureEvent<'_>) -> FailureFuture<'_> {
        Box::pin(async {
            tracing::warn!("bulk key database write failed");
        })
    }
}
