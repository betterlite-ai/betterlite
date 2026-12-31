use async_trait::async_trait;
use betterlite_server_management::model_block::reload::WriteReload;
use betterlite_server_management::model_reload::cache::ReconcileOutcome;
use betterlite_server_ops::deployment_sync_port::DeploymentSyncPort;

use crate::proxy_router::handle::RouterHandle;

mod tests;

// add_new_model and patch_model end in clear_cache, which reloads this pod's serving router from the database
pub(in crate::routes) struct SyncReload<'server> {
    pub(in crate::routes) router: &'server RouterHandle,
    pub(in crate::routes) sync: &'server dyn DeploymentSyncPort,
}

#[async_trait]
impl WriteReload for SyncReload<'_> {
    // the routes pass no catalog, so no serving verdict follows, as with the router-less clear_cache before
    async fn reload_after_write(&mut self) -> ReconcileOutcome {
        if self.router.get().is_some() {
            // the lifespan port takes the reconcile lock itself
            self.sync.add_deployment().await;
        }
        ReconcileOutcome::default()
    }
}
