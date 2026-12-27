pub mod attempts;
pub mod reads;
pub mod scheduler;

mod tests;

use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_router::cooldown_decisions::config::{
    CooldownDecisionError, cooldown_policy, cooldown_settings,
};
use betterlite_router::cooldown_policy::counter::AllowedFailsStore;
use betterlite_router::cooldown_policy::service::CooldownPolicyService;
use betterlite_router::cooldown_state::cooldown::CooldownCache;
use betterlite_router::cooldown_state::store::StoreCooldowns;
use betterlite_router::routing_state::Settings as CounterSettings;
use betterlite_router::routing_state::counter::RouterCounters;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router::routing_value_store::{Clock, RoutingValueStore, StoreError, local_store};

#[derive(Debug, thiserror::Error)]
pub enum RouterCachesError {
    #[error("the local routing store could not be built: {0}")]
    Store(#[from] StoreError),
    #[error("the cooldown policy could not be built: {0}")]
    Policy(#[from] CooldownDecisionError),
}

// Router.cache, the dual cache over the router's Redis or memory alone, with the counters and the cooldown service over it
#[derive(Clone)]
pub struct RouterCaches {
    pub local: Arc<RoutingValueStore>,
    pub counters: Arc<RouterCounters<RoutingStateStore>>,
    pub cooldowns: Arc<CooldownPolicyService<RoutingStateStore>>,
}

impl RouterCaches {
    pub fn new(
        config: &Config,
        remote: Option<Arc<RoutingStateStore>>,
        clock: Clock,
    ) -> Result<Self, RouterCachesError> {
        let sections = &config.sections;
        let local = Arc::new(local_store(&sections.local_ttl_cache, Arc::clone(&clock))?);
        let counters = Arc::new(RouterCounters::new(
            CounterSettings {
                sync_interval: None,
                default_sync_interval: sections.routing_state.default_sync_interval,
                should_batch_redis_writes: remote.is_some(),
            },
            Arc::clone(&local),
            remote.clone(),
        ));
        let policy = cooldown_policy(&sections.cooldown_decisions)?;
        let settings = cooldown_settings(&sections.cooldown_state, policy.cooldown_time.0);
        let stores = Arc::new(StoreCooldowns {
            store: remote.clone(),
        });
        let cache = CooldownCache::new(&settings, stores, clock);
        let cooldowns = Arc::new(CooldownPolicyService::new(
            policy,
            cache,
            Arc::clone(&counters),
            AllowedFailsStore {
                local: Arc::clone(&local),
                remote,
            },
            Vec::new(),
        ));
        Ok(Self {
            local,
            counters,
            cooldowns,
        })
    }
}
