use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_router::request_scheduler::service::RequestScheduler;
use betterlite_router_ports::router_caches::scheduler::request_scheduler;

use crate::routing::routing_value_store::{shared_store, wall_clock};

mod tests;

// Router.scheduler: this worker's queue always, and the queue Redis shares when the config names a server
#[must_use]
pub fn build(config: &Config) -> Option<Arc<RequestScheduler>> {
    let shared = shared_store(
        config,
        "the scheduler queue's shared settings are unreadable",
        "the scheduler queue's shared store cannot be built",
    );
    match request_scheduler(config, shared, wall_clock()) {
        Ok(scheduler) => Some(scheduler),
        Err(error) => {
            tracing::error!(%error, "the scheduler queue's in-memory cache settings are unreadable");
            None
        }
    }
}
