use betterlite_router::router_core::services::SelectorChanges;
use betterlite_router::strategy_dispatch::args::SelectorArgs;
use betterlite_router::strategy_dispatch::selector::SelectorState;

use super::StrategyState;

// _build_strategy_selector over Router.cache: the first registered selector of a kind builds its service, and later ones share it
impl SelectorChanges for StrategyState {
    fn changed(&self, state: &SelectorState) {
        // only the latency service builds here: the usage and cost services need the runtime's caches, and least-busy's counts follow a switch in B10431
        for selector in &state.callbacks {
            if let SelectorArgs::Latency(arguments) = selector.args {
                self.build_latency(arguments);
            }
        }
    }
}
