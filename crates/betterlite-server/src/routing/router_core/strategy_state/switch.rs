use std::sync::Arc;

use betterlite_router::latency_observations::LatencyObservations;
use betterlite_router::latency_observations::settings::Settings;
use betterlite_router::router_core::services::SelectorChanges;
use betterlite_router::strategy_dispatch::args::{LatencyArgs, SelectorArgs};
use betterlite_router::strategy_dispatch::selector::SelectorState;

use super::StrategyState;
use crate::routing::routing_value_store::wall_clock;

// _build_strategy_selector over Router.cache: the first registered selector of a kind builds its service, and later ones share it
impl SelectorChanges for StrategyState {
    fn changed(&self, state: &SelectorState) {
        for selector in &state.callbacks {
            match selector.args {
                SelectorArgs::Latency(arguments) => self.build_latency(arguments),
                // the usage and cost arms have no read seam yet (B10424), and least-busy's counts follow a switch in B10431
                SelectorArgs::Fixed | SelectorArgs::Usage(_) => {}
            }
        }
    }
}

impl StrategyState {
    // LowestLatencyLoggingHandler(router_cache, routing_args): the samples outlive the selector, so a later one reads them
    fn build_latency(&self, arguments: LatencyArgs) {
        if self.latency.load().is_some() {
            return;
        }
        let settings = Settings {
            ttl_seconds: arguments.ttl_seconds,
            lowest_latency_buffer: arguments.lowest_latency_buffer,
            max_latency_list_size: i64::from(arguments.max_latency_list_size),
            ttft_percentile: arguments.ttft_percentile,
        };
        match LatencyObservations::new(settings, wall_clock()) {
            // only an empty cell takes it, so a concurrent switch that built one first keeps its own
            Ok(service) => {
                let empty: Option<Arc<LatencyObservations>> = None;
                self.latency
                    .compare_and_swap(&empty, Some(Arc::new(service)));
            }
            Err(error) => {
                tracing::error!(%error, "the latency routing samples cache cannot be built");
            }
        }
    }
}
