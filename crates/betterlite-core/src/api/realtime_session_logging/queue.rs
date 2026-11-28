use std::convert::Infallible;
use std::sync::Arc;

use betterlite_logging::worker::{Admission, Callback, LoggingWorker};

use crate::api::realtime_session_state::logging::{RealtimeSuccessQueue, SuccessWork};

// One logging work on its way to B191's worker; LiteLLM's GLOBAL_LOGGING_WORKER runs the same coroutine.
pub struct RealtimeLogJob {
    pub work: SuccessWork,
}

impl Callback for RealtimeLogJob {
    type Error = Infallible;

    fn name(&self) -> &'static str {
        "realtime_session_log"
    }

    async fn call(self) -> Result<(), Self::Error> {
        self.work.await;
        Ok(())
    }
}

pub struct RealtimeLogQueue {
    pub worker: Arc<LoggingWorker<RealtimeLogJob>>,
}

impl RealtimeSuccessQueue for RealtimeLogQueue {
    // ensure_initialized_and_enqueue: a rejected work leaves the session's logged key unset.
    fn enqueue(&self, work: SuccessWork) -> bool {
        self.worker.enqueue(RealtimeLogJob { work }) == Admission::Accepted
    }
}
