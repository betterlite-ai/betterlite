use std::sync::{Arc, OnceLock};

use betterlite_router::latency_observations::LatencyObservations;

mod switch;
mod tests;

// The stateful strategies' services over Router.cache, each built the first time a selector of its kind appears and kept after it retires
#[derive(Default)]
pub struct StrategyState {
    pub(super) latency: OnceLock<Arc<LatencyObservations>>,
}
