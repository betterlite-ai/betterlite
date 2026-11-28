use tokio::runtime::Handle;

use super::handlers::{SyncFailureJob, run_sync_failure};
use super::{SyncAdmission, SyncFailureExecutor};

mod tests;

// LiteLLM hands failure_handler to its thread pool; the blocking pool keeps a sync callback off the reactor.
pub struct BlockingFailureExecutor {
    runtime: Handle,
}

impl BlockingFailureExecutor {
    #[must_use]
    pub fn new(runtime: Handle) -> Self {
        Self { runtime }
    }
}

impl SyncFailureExecutor for BlockingFailureExecutor {
    fn enqueue_sync_failure(&self, job: SyncFailureJob) -> SyncAdmission {
        drop(self.runtime.spawn_blocking(move || run_sync_failure(job)));
        SyncAdmission::Accepted
    }
}
