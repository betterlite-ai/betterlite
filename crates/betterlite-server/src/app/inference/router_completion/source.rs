use std::sync::{Arc, Weak};

use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_router_ports::router_source::{NoRouter, RouterSource};
use tokio::runtime::Handle;

use crate::proxy_router::handle::RouterHandle;
use crate::routing::router_core::RouterServices;
use crate::routing::routing_budgets::applied::install_applied;
use crate::state::ServerState;

impl RouterSource for RouterHandle {
    fn current(&self) -> Result<Arc<ProxyRouter>, NoRouter> {
        self.get().ok_or(NoRouter)
    }
}

// The routing port's router, its services' optional checks reconciled first against the list update_settings last applied
pub(super) struct CheckedSource {
    pub(super) handle: Arc<RouterHandle>,
    pub(super) services: Arc<RouterServices>,
    // a list that adds router_budget_limiting builds the limiter over the server's caches and tracker
    pub(super) state: Weak<ServerState>,
    // the sync completion path reads the router off the runtime too, so the install spawns on the runtime the assembly ran on
    pub(super) runtime: Handle,
}

impl RouterSource for CheckedSource {
    fn current(&self) -> Result<Arc<ProxyRouter>, NoRouter> {
        let router = self.handle.current()?;
        let applied = router.applied_settings();
        let requested = applied.optional_pre_call_checks.as_deref();
        if !self.services.optional.reconcile(requested) {
            return Ok(router);
        }
        tracing::debug!("the router's optional pre-call checks follow its applied list");
        let adds_budgets = requested
            .zip(self.services.budgets.as_ref())
            .is_some_and(|(listed, budgets)| budgets.wants_install(listed));
        if adds_budgets && let Some(state) = self.state.upgrade() {
            install_applied(&state, router.catalog_snapshot(), &self.runtime);
        }
        Ok(router)
    }
}
