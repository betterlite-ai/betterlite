use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use betterlite_config::types::Config;
use betterlite_router::io_token_limits::Attempt;
use betterlite_router::io_token_reservations::counter::DualIoCounter;
use betterlite_router::io_token_reservations::estimate::TokenizerInputCounter;
use betterlite_router::io_token_reservations::service::IoTokenReservations;
use betterlite_router::routing_state::Settings;
use betterlite_router::routing_state::counter::RouterCounters;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router::routing_value_store::{RoutingValueStore, StoreError};
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::reservation::schedule::BoundedPool;
use tokio::time::sleep;
use tokio_util::task::TaskTracker;

use super::model_rate_limits::{ModelRateLimitStores, build};
use super::routing_value_store::{local_store, shared_store, wall_clock};
use crate::state::ServerState;

mod tests;

pub struct Runtime {
    pub counters: Arc<RouterCounters<RoutingStateStore>>,
    local: Arc<RoutingValueStore>,
    io: Arc<DualIoCounter>,
    pool: Arc<BoundedPool>,
    refunds: TaskTracker,
}

impl Runtime {
    pub fn new(config: &Config) -> Result<Self, StoreError> {
        let local = Arc::new(local_store(&config.sections.local_ttl_cache, wall_clock())?);
        let remote = shared_store(
            config,
            "invalid shared counter settings",
            "cannot open the shared counters",
        )
        .map(Arc::new);
        let settings = Settings {
            sync_interval: None,
            default_sync_interval: config.sections.routing_state.default_sync_interval,
            should_batch_redis_writes: remote.is_some(),
        };
        let counters = Arc::new(RouterCounters::new(
            settings,
            Arc::clone(&local),
            remote.clone(),
        ));
        let io = DualIoCounter {
            local: local_store(&config.sections.local_ttl_cache, wall_clock())?,
            remote,
        };
        Ok(Self {
            counters,
            local,
            io: Arc::new(io),
            pool: Arc::new(BoundedPool::new(4)),
            refunds: TaskTracker::new(),
        })
    }

    pub(crate) fn start(&self, tasks: &TaskTracker, owner: Weak<ServerState>) {
        let counters = Arc::clone(&self.counters);
        let refunds = self.refunds.clone();
        let server = tasks.clone();
        counters.start();
        // The server closes its tracker after draining connections and waits for this final flush.
        tasks.spawn(async move {
            while !server.is_closed() {
                // Startup can fail after installation, before the server enters its normal drain.
                if owner.upgrade().is_none() {
                    break;
                }
                sleep(Duration::from_millis(50)).await;
            }
            refunds.close();
            refunds.wait().await;
            counters.retire().await;
        });
    }
}

impl ServerState {
    #[must_use]
    pub fn token_attempt(&self, counter: Arc<Counter>) -> Option<Attempt> {
        let runtime = self.token_limits.as_ref()?;
        let pool = Arc::clone(&runtime.pool);
        let io = Arc::clone(&runtime.io);
        let reservations = IoTokenReservations {
            counter: io,
            estimator: Arc::new(TokenizerInputCounter { counter, pool }),
            catalog: Arc::clone(&self.shared.bundled_catalog),
            clock: Arc::new(SystemTime::now),
        };
        let stores = ModelRateLimitStores {
            local: Arc::clone(&runtime.local),
            remote: runtime.io.remote.clone(),
        };
        Attempt::bind(Arc::new(reservations), runtime.refunds.clone(), |hook| {
            build(
                &self.config.sections.model_rate_limits,
                stores,
                Some(hook),
                Arc::new(SystemTime::now),
            )
        })
    }
}
