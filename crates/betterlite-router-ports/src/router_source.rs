use std::sync::{Arc, PoisonError};

use betterlite_openai::chat::execution::ChatExecutor;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use thiserror::Error;
use tokio::time::Instant;

use crate::proxy_router::router::ProxyRouter;

// LiteLLM's CommonProxyErrors.no_llm_router, the text a port answers with while the proxy has no router.
#[derive(Debug, Error)]
#[error("No models configured on proxy")]
pub struct NoRouter;

// The one router a port adapter reads, looked up on every call so a router installed later is the one the next call uses.
pub trait RouterSource: Send + Sync {
    fn current(&self) -> Result<Arc<ProxyRouter>, NoRouter>;
}

// A fallback walk needs both even when its router is a fixed snapshot.
pub struct CallSource {
    pub clock: Box<dyn Fn() -> Instant + Send + Sync>,
    pub random: Box<dyn Fn() -> StdRng + Send + Sync>,
}

// Fork before awaiting a provider so concurrent calls never hold the executor lock.
#[must_use]
pub fn draw_random(executor: &ChatExecutor) -> StdRng {
    let mut rng = executor
        .random
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    StdRng::from_rng(&mut *rng)
}

impl RouterSource for Arc<ProxyRouter> {
    fn current(&self) -> Result<Self, NoRouter> {
        Ok(Self::clone(self))
    }
}

mod tests;
