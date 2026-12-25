use std::sync::Arc;

use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_router_ports::router_source::{NoRouter, RouterSource};

use crate::proxy_router::handle::RouterHandle;
use crate::routing::router_core::RouterServices;

impl RouterSource for RouterHandle {
    fn current(&self) -> Result<Arc<ProxyRouter>, NoRouter> {
        self.get().ok_or(NoRouter)
    }
}

// The routing port's router, its services' optional checks reconciled first against the list update_settings last applied
pub(super) struct CheckedSource {
    pub(super) handle: Arc<RouterHandle>,
    pub(super) services: Arc<RouterServices>,
}

impl RouterSource for CheckedSource {
    fn current(&self) -> Result<Arc<ProxyRouter>, NoRouter> {
        let router = self.handle.current()?;
        let applied = router.applied_settings();
        if self
            .services
            .optional
            .reconcile(applied.optional_pre_call_checks.as_deref())
        {
            tracing::debug!("the router's optional pre-call checks follow its applied list");
        }
        Ok(router)
    }
}
