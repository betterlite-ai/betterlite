use std::sync::Arc;

use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_router_ports::router_source::{NoRouter, RouterSource};

use crate::proxy_router::handle::RouterHandle;

impl RouterSource for RouterHandle {
    fn current(&self) -> Result<Arc<ProxyRouter>, NoRouter> {
        self.get().ok_or(NoRouter)
    }
}
