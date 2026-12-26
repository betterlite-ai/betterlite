use std::collections::BTreeSet;
use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_router::cooldown_state::filter::fully_unhealthy_model_names;
use betterlite_router::cooldown_state::health::DeploymentHealthCache;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_management::model_visibility::healthy::RouterHealth;

use crate::state::ServerState;

// the routing Runtime's health cache and whether an allowed_fails_policy hides nothing, as the router reads them
pub(crate) struct HealthStates {
    cache: Arc<DeploymentHealthCache>,
    allowed_fails_policy: bool,
}

impl HealthStates {
    // without a routing Runtime there is no health state, so a listing fails open as LiteLLM's does
    pub(crate) fn new(state: &ServerState) -> Option<Self> {
        let runtime = state.token_limits.as_ref()?;
        let cooldowns = &state.config.sections.cooldown_decisions;
        Some(Self {
            cache: Arc::clone(&runtime.health),
            allowed_fails_policy: cooldowns.allowed_fails_policy.is_some(),
        })
    }
}

// async_get_fully_unhealthy_model_names: the health states over the deployments of the router one listing read
pub(crate) struct RouterHealthCache<'listing> {
    pub(crate) states: &'listing HealthStates,
    pub(crate) router: &'listing ProxyRouter,
}

#[async_trait]
impl RouterHealth for RouterHealthCache<'_> {
    type Error = Infallible;

    async fn fully_unhealthy_model_names(&self) -> Result<BTreeSet<String>, Infallible> {
        let unhealthy = self.states.cache.unhealthy().await;
        let snapshot = self.router.catalog_snapshot();
        Ok(fully_unhealthy_model_names(
            &snapshot.models,
            &unhealthy,
            self.states.allowed_fails_policy,
        ))
    }
}
