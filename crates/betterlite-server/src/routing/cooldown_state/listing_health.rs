use std::collections::BTreeSet;
use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_router::cooldown_state::filter::fully_unhealthy_model_names;
use betterlite_router::cooldown_state::health::DeploymentHealthCache;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_management::model_visibility::healthy::RouterHealth;

use crate::state::ServerState;

// async_get_fully_unhealthy_model_names: the routing Runtime's health cache over the listed router's deployments
pub(crate) struct RouterHealthCache {
    cache: Arc<DeploymentHealthCache>,
    router: Arc<ProxyRouter>,
    allowed_fails_policy: bool,
}

impl RouterHealthCache {
    // without a routing Runtime there is no health state, so a listing fails open as LiteLLM's does
    pub(crate) fn new(state: &ServerState, router: Arc<ProxyRouter>) -> Option<Self> {
        let runtime = state.token_limits.as_ref()?;
        let cooldowns = &state.config.sections.cooldown_decisions;
        Some(Self {
            cache: Arc::clone(&runtime.health),
            router,
            allowed_fails_policy: cooldowns.allowed_fails_policy.is_some(),
        })
    }
}

#[async_trait]
impl RouterHealth for RouterHealthCache {
    type Error = Infallible;

    async fn fully_unhealthy_model_names(&self) -> Result<BTreeSet<String>, Infallible> {
        let unhealthy = self.cache.unhealthy().await;
        let snapshot = self.router.catalog_snapshot();
        Ok(fully_unhealthy_model_names(
            &snapshot.models,
            &unhealthy,
            self.allowed_fails_policy,
        ))
    }
}
