use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use betterlite_router::router_core::services::SelectorChanges;
use betterlite_router::strategy_dispatch::args::{SelectorArgs, UsageArgs};
use betterlite_router::strategy_dispatch::selector::{Selector, SelectorState};
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::usage_v2_accounting::UsageV2Accounting;

use super::{StrategyState, cost_router};

// _build_strategy_selector over Router.cache: the first registered selector of a kind builds its service, and later ones share it
impl SelectorChanges for StrategyState {
    fn changed(&self, state: &SelectorState) {
        for selector in &state.callbacks {
            activate(self, selector);
        }
    }
}

fn activate(state: &StrategyState, selector: &Selector) {
    match selector.strategy {
        RoutingStrategy::LeastBusy => state.least_busy.store(true, Ordering::Relaxed),
        RoutingStrategy::UsageBasedRouting => state.usage.store(true, Ordering::Relaxed),
        RoutingStrategy::LatencyBasedRouting => {
            if let SelectorArgs::Latency(arguments) = selector.args {
                state.build_latency(arguments);
            }
        }
        RoutingStrategy::UsageBasedRoutingV2 => {
            if let SelectorArgs::Usage(arguments) = selector.args {
                build_usage_v2(state, arguments);
            }
        }
        RoutingStrategy::CostBasedRouting => {
            if !state.cost.initialized() && state.cost.set(cost_router(&state.caches)).is_err() {
                tracing::debug!("another selector initialized cost routing");
            }
        }
        RoutingStrategy::SimpleShuffle
        | RoutingStrategy::Lar1
        | RoutingStrategy::ProviderBudgetRouting => {}
    }
}

// The runtime already starts and drains these counters, including when v2 was absent at startup.
fn build_usage_v2(state: &StrategyState, args: UsageArgs) {
    if state.usage_v2.is_some() || state.switched_usage_v2.initialized() {
        return;
    }
    let accounting = UsageV2Accounting {
        counters: Arc::clone(&state.caches.counters),
        ttl: Duration::from_secs(u64::try_from(args.ttl_seconds).unwrap_or_default()),
    };
    if state.switched_usage_v2.set(accounting).is_err() {
        tracing::debug!("another selector initialized v2 usage routing");
    }
}
