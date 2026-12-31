use std::time::Duration;

use async_trait::async_trait;
use betterlite_server_management::model_block::reload::WriteReload;
use betterlite_server_management::model_reload::cache::ReconcileOutcome;
use betterlite_server_ops::deployment_sync_port::DeploymentSyncPort;
use tokio::time::timeout;

mod tests;

// a stalled reconcile or a reconcile lock held elsewhere must not keep a stored write from answering
const RELOAD_DEADLINE: Duration = Duration::from_secs(60);

// add_new_model and patch_model end in clear_cache, which reloads this pod's router from the database
pub(in crate::routes) struct SyncReload<'server> {
    pub(in crate::routes) sync: &'server dyn DeploymentSyncPort,
}

#[async_trait]
impl WriteReload for SyncReload<'_> {
    // the routes pass no catalog, so no serving verdict follows, as with the router-less clear_cache before
    async fn reload_after_write(&mut self) -> ReconcileOutcome {
        // the lifespan port takes the reconcile lock itself, and with a master key a pod with no router builds one from the rows
        if let Err(elapsed) = timeout(RELOAD_DEADLINE, self.sync.add_deployment()).await {
            tracing::warn!(%elapsed, "the router reload after a model write did not finish in time");
        }
        ReconcileOutcome::default()
    }
}
