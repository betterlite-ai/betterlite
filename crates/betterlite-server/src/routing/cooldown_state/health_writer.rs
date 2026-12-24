use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::model_visibility::Settings as ListingSettings;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::cooldown_decisions::config::{cooldown_policy, cooldown_settings};
use betterlite_router::cooldown_policy::direct::SendLookup;
use betterlite_router::cooldown_policy::service::CooldownPolicyService;
use betterlite_router::cooldown_state::health::DeploymentHealthCache;
use betterlite_router::cooldown_state::settings::Settings as RouterSettings;
use betterlite_router::routing_state::counter::RouterCounters;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router::routing_value_store::Clock;
use betterlite_server_ops::health_router_state::{RouterState, write_health_state};

use crate::health_cycle::ports::ProbeFailure;
use crate::health_shared::health_state::HealthStateWriter;
use crate::proxy_router::handle::RouterHandle;
use crate::routing::routing_value_store::wall_clock;
use crate::state::ServerState;

// _write_health_state_to_router_cache over the proxy's router and the routing Runtime's health cache, counters and cooldown service
pub struct RouterHealthWriter {
    health: Arc<DeploymentHealthCache>,
    counters: Arc<RouterCounters<RoutingStateStore>>,
    cooldowns: Arc<CooldownPolicyService<RoutingStateStore>>,
    router: Arc<RouterHandle>,
    settings: RouterSettings,
    listing: ListingSettings,
    clock: Clock,
}

#[async_trait]
impl HealthStateWriter for RouterHealthWriter {
    async fn write(
        &self,
        healthy: &[JsonObject],
        unhealthy: &[JsonObject],
        exceptions: &BTreeMap<String, ProbeFailure>,
    ) {
        // LiteLLM's write returns at once while llm_router is None
        let Some(router) = self.router.get() else {
            return;
        };
        // one catalog snapshot for the whole write, taken before the await so no catalog lock is held across it
        let snapshot = router.catalog_snapshot();
        let state = RouterState {
            settings: &self.settings,
            health_states: &self.health,
            counters: self.counters.as_ref(),
            cooldowns: self.cooldowns.as_ref(),
            lookup: SendLookup {
                catalog: &snapshot,
                model_group_alias: &router.aliases,
                routing_groups: &router.routing_groups,
            },
            clock: Arc::clone(&self.clock),
        };
        write_health_state(Some(&state), self.listing, healthy, unhealthy, exceptions).await;
    }
}

// the background loop's writer exists only beside a routing Runtime, whose caches it writes
#[must_use]
pub fn health_writer(state: &ServerState) -> Option<Arc<dyn HealthStateWriter>> {
    let runtime = state.token_limits.as_ref()?;
    let sections = &state.config.sections;
    // the Runtime built the same policy, so this only fails for a config the Runtime already refused
    let policy = cooldown_policy(&sections.cooldown_decisions)
        .inspect_err(|error| {
            tracing::warn!(%error, "the health loop writes no router state without a cooldown policy");
        })
        .ok()?;
    Some(Arc::new(RouterHealthWriter {
        health: Arc::clone(&runtime.health),
        counters: Arc::clone(&runtime.counters),
        cooldowns: Arc::clone(&runtime.cooldowns),
        router: Arc::clone(&state.shared.router),
        settings: cooldown_settings(&sections.cooldown_state, policy.cooldown_time.0),
        listing: sections.model_visibility,
        clock: wall_clock(),
    }))
}
