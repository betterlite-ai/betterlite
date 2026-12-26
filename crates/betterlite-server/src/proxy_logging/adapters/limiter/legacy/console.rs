use std::sync::Arc;

use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::verbose::VerboseConsole;
use tokio::sync::Semaphore;
use tokio_util::task::TaskTracker;

// a slow stdout pipe must not block an async thread, and queued writes stay bounded
pub(super) const MAX_PENDING_VERBOSE_LINES: usize = 64;

pub(super) struct BoundedVerboseConsole<C> {
    pub(super) console: Arc<C>,
    pub(super) tasks: Arc<TaskTracker>,
    pub(super) pending: Arc<Semaphore>,
}

impl<C> VerboseConsole for BoundedVerboseConsole<C>
where
    C: VerboseConsole + 'static,
{
    fn print_line(&self, statement: &str) -> bool {
        if self.tasks.is_closed() {
            return false;
        }
        let Ok(permit) = Arc::clone(&self.pending).try_acquire_owned() else {
            return false;
        };
        let console = Arc::clone(&self.console);
        let line = statement.to_owned();
        let _task = self.tasks.spawn_blocking(move || {
            let _written = console.print_line(&line);
            drop(permit);
        });
        true
    }
}
