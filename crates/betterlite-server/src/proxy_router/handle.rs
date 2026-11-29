use std::sync::{Arc, PoisonError, RwLock};

use super::router::ProxyRouter;

// The proxy's llm_router slot: empty until a config file or the database rows fill it, and never replaced once it holds a router.
#[derive(Debug, Default)]
pub struct RouterHandle {
    held: RwLock<Option<Arc<ProxyRouter>>>,
}

impl RouterHandle {
    #[must_use]
    pub fn new(router: Option<ProxyRouter>) -> Self {
        Self {
            held: RwLock::new(router.map(Arc::new)),
        }
    }

    #[must_use]
    pub fn get(&self) -> Option<Arc<ProxyRouter>> {
        let held = self.held.read().unwrap_or_else(PoisonError::into_inner);
        let router = held.clone();
        drop(held);
        router
    }

    // The database sync installs a router only while the handle is empty, so a loaded config always wins.
    #[must_use]
    pub fn install(&self, router: ProxyRouter) -> bool {
        let mut held = self.held.write().unwrap_or_else(PoisonError::into_inner);
        if held.is_some() {
            return false;
        }
        *held = Some(Arc::new(router));
        true
    }
}
