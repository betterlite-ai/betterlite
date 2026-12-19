use std::sync::Arc;

use thiserror::Error;

use crate::proxy_router::router::ProxyRouter;

// LiteLLM's CommonProxyErrors.no_llm_router, the text a port answers with while the proxy has no router.
#[derive(Debug, Error)]
#[error("No models configured on proxy")]
pub struct NoRouter;

// The one router a port adapter reads, looked up on every call so a router installed later is the one the next call uses.
pub trait RouterSource: Send + Sync {
    fn current(&self) -> Result<Arc<ProxyRouter>, NoRouter>;
}

impl RouterSource for Arc<ProxyRouter> {
    fn current(&self) -> Result<Self, NoRouter> {
        Ok(Self::clone(self))
    }
}

mod tests;
