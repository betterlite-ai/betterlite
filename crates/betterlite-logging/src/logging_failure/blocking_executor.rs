use tokio_util::task::TaskTracker;

use super::handlers::{SyncFailureJob, run_sync_failure};
use super::{SyncAdmission, SyncFailureExecutor};

mod tests;

// LiteLLM hands failure_handler to its thread pool; the tracked pool is closed by the server at shutdown.
pub struct BlockingFailureExecutor {
    pub tasks: TaskTracker,
}

impl SyncFailureExecutor for BlockingFailureExecutor {
    fn enqueue_sync_failure(&self, job: SyncFailureJob) -> SyncAdmission {
        let _task = self.tasks.spawn_blocking(move || run_sync_failure(job));
        SyncAdmission::Accepted
    }
}
