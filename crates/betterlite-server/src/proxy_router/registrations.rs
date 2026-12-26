use std::sync::Arc;

use betterlite_models::reload::RuntimeRegistrations;
use betterlite_models::source::CatalogSnapshot;
use betterlite_router_ports::proxy_router::follow::CostMapFollow as _;

use super::handle::RouterHandle;

// The live deployment replay LiteLLM's router installs: every cost map swap reaches the installed router, and nothing happens while the slot is empty.
pub struct RouterRegistrations {
    pub router: Arc<RouterHandle>,
}

impl RuntimeRegistrations for RouterRegistrations {
    fn reapply(&self, snapshot: &CatalogSnapshot) {
        let Some(router) = self.router.get() else {
            return;
        };
        if let Err(error) = router.follow(snapshot) {
            tracing::error!(%error, "the router could not replay its deployments over the swapped cost map");
        }
    }
}
