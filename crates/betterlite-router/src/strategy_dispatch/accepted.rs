use crate::strategy_dispatch::error::StrategyDispatchError;
use crate::strategy_dispatch::strategy::RoutingStrategy;

// startup and the runtime settings switch both ask here, so a switch never reaches a strategy startup refuses
pub const fn accepted(strategy: RoutingStrategy) -> Result<(), StrategyDispatchError> {
    match strategy {
        RoutingStrategy::SimpleShuffle => Ok(()),
        RoutingStrategy::Lar1
        | RoutingStrategy::LeastBusy
        | RoutingStrategy::LatencyBasedRouting
        | RoutingStrategy::CostBasedRouting
        | RoutingStrategy::UsageBasedRoutingV2
        | RoutingStrategy::UsageBasedRouting
        | RoutingStrategy::ProviderBudgetRouting => {
            Err(StrategyDispatchError::NotAccepted { strategy })
        }
    }
}
