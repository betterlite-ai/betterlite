use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::types::Config;
use betterlite_router::cooldown_policy::service::CooldownPolicyService;
use betterlite_router::cooldown_state::health::DeploymentHealthCache;
use betterlite_router::cooldown_state::health_store::StoreHealth;
use betterlite_router::io_token_limits::Attempt;
use betterlite_router::io_token_reservations::counter::DualIoCounter;
use betterlite_router::io_token_reservations::estimate::TokenizerInputCounter;
use betterlite_router::io_token_reservations::service::IoTokenReservations;
use betterlite_router::router_runtime_settings::applied::{AppliedSettings, AppliedSource};
use betterlite_router::routing_state::counter::RouterCounters;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router::routing_value_store::{RoutingValueStore, StoreError, local_store};
use betterlite_router_ports::router_caches::{RouterCaches, RouterCachesError};
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::reservation::schedule::BoundedPool;
use tokio::time::sleep;
use tokio_util::task::TaskTracker;

use super::model_rate_limits::{ModelRateLimitInputs, ModelRateLimitStores, build};
use super::router_core::strategy_state::{StrategyState, StrategyStores};
use super::routing_value_store::{shared_store, wall_clock};
use crate::proxy_router::handle::RouterHandle;
use crate::state::ServerState;

mod tests;

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Caches(#[from] RouterCachesError),
}

pub struct Runtime {
    pub counters: Arc<RouterCounters<RoutingStateStore>>,
    pub cooldowns: Arc<CooldownPolicyService<RoutingStateStore>>,
    // Router.health_state_cache: the one snapshot the health loop writes and the routes and listings read
    pub health: Arc<DeploymentHealthCache>,
    pub local: Arc<RoutingValueStore>,
    pub io: Arc<DualIoCounter>,
    pub pool: Arc<BoundedPool>,
    pub refunds: TaskTracker,
    // routing_strategy_init's selectors over this router cache, which the routes read through RouterServices
    pub strategies: Arc<StrategyState>,
}

// The installed router's runtime router_settings, which the cooldown service reads on every decision
pub struct RouterApplied {
    pub router: Arc<RouterHandle>,
}

impl AppliedSource for RouterApplied {
    fn applied(&self) -> Arc<AppliedSettings> {
        let Some(router) = self.router.get() else {
            return Arc::new(AppliedSettings::default());
        };
        router.applied_settings()
    }
}

impl Runtime {
    pub fn new(
        config: &Config,
        router: Arc<RouterHandle>,
        cache: &Arc<DualCache<LocalMemoryOps>>,
    ) -> Result<Self, RuntimeError> {
        let remote = shared_store(
            config,
            "invalid shared counter settings",
            "cannot open the shared counters",
        )
        .map(Arc::new);
        let RouterCaches {
            local,
            counters,
            cooldowns,
        } = RouterCaches::new(config, remote.clone(), wall_clock())?;
        cooldowns.applied.attach(Arc::new(RouterApplied { router }));
        let health = health_cache(config, remote.clone());
        let stores = StrategyStores {
            local: &local,
            remote: remote.as_ref(),
            counters: &counters,
            cache,
        };
        let strategies = Arc::new(StrategyState::from_config(config, &stores));
        let io = DualIoCounter {
            local: local_store(&config.sections.local_ttl_cache, wall_clock())?,
            remote,
        };
        Ok(Self {
            counters,
            cooldowns,
            health: Arc::new(health),
            local,
            io: Arc::new(io),
            pool: Arc::new(BoundedPool::new(4)),
            refunds: TaskTracker::new(),
            strategies,
        })
    }

    pub(crate) fn start(&self, tasks: &TaskTracker, owner: Weak<ServerState>) {
        let counters = Arc::clone(&self.counters);
        // the v2 selector batches through counters of its own, which flush and retire beside the router's
        let v2_counters = self.strategies.v2_counters();
        let refunds = self.refunds.clone();
        let server = tasks.clone();
        counters.start();
        if let Some(own) = &v2_counters {
            own.start();
        }
        // The server closes its tracker after draining connections and waits for this final flush.
        tasks.spawn(async move {
            // Startup can fail after installation, before the server enters its normal drain.
            while !server.is_closed() && owner.upgrade().is_some() {
                sleep(Duration::from_millis(50)).await;
            }
            refunds.close();
            refunds.wait().await;
            counters.retire().await;
            if let Some(own) = v2_counters {
                own.retire().await;
            }
        });
    }
}

// Router.health_state_cache, the snapshot the health loop writes into the shared store
fn health_cache(config: &Config, remote: Option<Arc<RoutingStateStore>>) -> DeploymentHealthCache {
    DeploymentHealthCache::new(
        config.sections.cooldown_state.staleness_threshold,
        Arc::new(StoreHealth { store: remote }),
        wall_clock(),
    )
}

#[must_use]
pub fn token_attempt(state: &ServerState, counter: Arc<Counter>) -> Option<Attempt> {
    let runtime = state.token_limits.as_ref()?;
    let pool = Arc::clone(&runtime.pool);
    let io = Arc::clone(&runtime.io);
    let reservations = IoTokenReservations {
        counter: io,
        estimator: Arc::new(TokenizerInputCounter { counter, pool }),
        catalog: Arc::clone(&state.shared.bundled_catalog),
        clock: Arc::new(SystemTime::now),
    };
    let stores = ModelRateLimitStores {
        local: Arc::clone(&runtime.local),
        remote: runtime.io.remote.clone(),
    };
    // Router.add_optional_pre_call_checks builds the check only when the config names enforce_model_rate_limits
    let enforced = state
        .config
        .sections
        .model_rate_limits
        .enforce_model_rate_limits;
    Attempt::bind(Arc::new(reservations), runtime.refunds.clone(), |hook| {
        enforced.then(|| {
            build(ModelRateLimitInputs {
                stores,
                io: Some(hook),
                clock: Arc::new(SystemTime::now),
            })
        })
    })
}
