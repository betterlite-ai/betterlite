use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_server::spend::runtime::SpendRuntimeSlot;
use thiserror::Error;
use tokio::sync::Mutex as AsyncMutex;

use super::jobs::Jobs;
use crate::background_jobs::ports::WorkerHeartbeat;
use crate::deployment_sync::DeploymentSync;
use crate::deployment_sync::ports::{DatabaseHandle, LiveCleanupScheduler};
use crate::job_scheduler::ProxyScheduler;
use crate::lifespan::error::StepError;
use crate::lifespan::ports::{ShutdownSteps, StartupSteps};
use crate::lifespan::shutdown::release_scheduler;

#[derive(Debug, Error)]
#[error("the cleanup scheduler slot was already set")]
struct CleanupSlotTaken;

// A failure after the initial beat still has to stop the jobs before the pool closes.
#[derive(Default)]
pub(super) struct Registration {
    pub(super) scheduler: Option<Arc<AsyncMutex<ProxyScheduler>>>,
    pub(super) heartbeat: Option<Arc<dyn WorkerHeartbeat>>,
    deployment: Option<Arc<DeploymentSync>>,
}

impl Registration {
    pub(super) async fn register(
        &mut self,
        startup: &dyn StartupSteps,
        config: &Config,
        handle: &DatabaseHandle,
        jobs: &Jobs<'_>,
    ) -> Result<(), StepError> {
        let inputs = jobs.inputs(config, handle).await?;
        self.heartbeat = Some(Arc::clone(&inputs.heartbeat));
        self.deployment = Some(Arc::clone(&jobs.model.deployment_sync));
        let Some(registered) = startup.register_jobs(inputs).await? else {
            self.heartbeat = None;
            return Ok(());
        };
        self.heartbeat = Some(registered.heartbeat);
        let shared = Arc::new(AsyncMutex::new(registered.scheduler));
        self.scheduler = Some(Arc::clone(&shared));
        let assembled = jobs.assembled;
        assembled.config_sync.overlay.lock().await.cleanup = registered.cleanup;
        let live: LiveCleanupScheduler = shared;
        assembled
            .loaded
            .values
            .cleanup_scheduler
            .set(live)
            .map_err(|_taken| StepError::new("register_jobs", CleanupSlotTaken))
    }

    pub(super) async fn rollback(&self, shutdown: &dyn ShutdownSteps, runtime: &SpendRuntimeSlot) {
        release_scheduler(self.scheduler.as_deref()).await;
        if let Some(sync) = &self.deployment {
            sync.stop_config_sync().await;
            sync.stop_auth_invalidation().await;
        }
        if let Some(heartbeat) = &self.heartbeat {
            if let Err(error) = shutdown.drain_spend_logs(runtime.get()).await {
                tracing::error!("failed to drain spend logs during startup rollback: {error}");
            }
            heartbeat.deregister().await;
        }
    }
}
