use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::{Arc, PoisonError};

use betterlite_router::router_runtime_settings::RouterRuntimeSettings;
use betterlite_server_management::model_reload::cache::ReconcileOutcome;
use betterlite_server_ops::deployment_sync_port::DeploymentSyncPort;

use crate::deployment_sync::DeploymentSync;
use crate::deployment_sync::ports::DatabaseHandle;

// The config write routes call add_deployment(prisma_client); without one there is nothing to reconcile
pub struct SyncPortAdapter {
    pub sync: Arc<DeploymentSync>,
    pub database: Option<DatabaseHandle>,
}

impl DeploymentSyncPort for SyncPortAdapter {
    fn add_deployment(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let _outcome = self.add_with_outcome().await;
        })
    }

    fn add_with_outcome(&self) -> Pin<Box<dyn Future<Output = ReconcileOutcome> + Send + '_>> {
        let Some(database) = &self.database else {
            return Box::pin(ready(ReconcileOutcome::default()));
        };
        Box::pin(self.sync.add_deployment(Some(database.client())))
    }

    // clear_cache already holds MODEL_RECONCILE_LOCK, so the public wrapper would deadlock.
    fn add_deployment_locked(&self) -> Pin<Box<dyn Future<Output = ReconcileOutcome> + Send + '_>> {
        match &self.database {
            Some(database) => Box::pin(self.sync.add_deployment_locked(Some(database.client()))),
            None => Box::pin(ready(ReconcileOutcome::default())),
        }
    }

    fn router_settings(&self) -> Option<RouterRuntimeSettings> {
        Some(
            self.sync
                .router_settings
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        )
    }
}
