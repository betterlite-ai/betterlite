use std::sync::Arc;

use betterlite_auth::auth_read::table::ReadContext;
use betterlite_db::database_failures::gate::SystemClock;
use tokio_util::task::TaskTracker;

// a bounded row read's deadline and stall tracker, built per call so no session is held between calls
#[must_use]
pub(super) fn read_context(deadline_seconds: f64, tasks: &TaskTracker) -> ReadContext<SystemClock> {
    ReadContext {
        default_deadline_seconds: deadline_seconds,
        tracker: Arc::new(super::build::tracker()),
        tasks: tasks.clone(),
    }
}
