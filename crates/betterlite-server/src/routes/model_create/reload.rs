use async_trait::async_trait;
use betterlite_server_management::model_block::reload::WriteReload;
use betterlite_server_management::model_reload::cache::ReconcileOutcome;

use crate::state::ServerState;

// add_new_model and patch_model end in clear_cache, which reloads this pod's serving router from the database
pub(in crate::routes) struct SyncReload<'server> {
    pub(in crate::routes) server: &'server ServerState,
}

#[async_trait]
impl WriteReload for SyncReload<'_> {
    // the deployment sync reads the written row back, which only a real route over a live database reaches
    #[cfg_attr(test, mutants::skip)]
    async fn reload_after_write(&mut self) -> ReconcileOutcome {
        let shared = &self.server.shared;
        if shared.router.get().is_some() {
            // the lifespan port takes the reconcile lock itself
            shared.model_sync.deployment_sync.add_deployment().await;
        }
        ReconcileOutcome::default()
    }
}
