use std::sync::Arc;

use thiserror::Error;
use tokio::sync::Mutex as AsyncMutex;

use crate::background_jobs::RegisteredJobs;
use crate::db_config_overlay::state::OverlayState;
use crate::deployment_sync::ports::{CleanupSchedulerSlot, LiveCleanupScheduler};
use crate::job_scheduler::ProxyScheduler;
use crate::lifespan::error::StepError;

pub(super) type SharedScheduler = Arc<AsyncMutex<ProxyScheduler>>;

#[derive(Debug, Error)]
#[error("the cleanup scheduler slot was already set")]
struct CleanupSlotTaken;

// where register_jobs' scheduler goes: the deployment sync's slot and the one overlay its cleanup hook records in
pub(super) struct Handover<'run> {
    pub(super) overlay: &'run AsyncMutex<OverlayState>,
    pub(super) cleanup: &'run CleanupSchedulerSlot,
}

// the scheduler goes behind its one mutex, and the startup attempt lands under the overlay lock before the slot is set
pub(super) async fn hand_over(
    registered: RegisteredJobs,
    handover: &Handover<'_>,
) -> Result<SharedScheduler, StepError> {
    let shared = Arc::new(AsyncMutex::new(registered.scheduler));
    handover.overlay.lock().await.cleanup = registered.cleanup;
    let live: LiveCleanupScheduler = Arc::<AsyncMutex<ProxyScheduler>>::clone(&shared);
    handover
        .cleanup
        .set(live)
        .map_err(|_taken| StepError::new("background_jobs", CleanupSlotTaken))?;
    Ok(shared)
}
