use rstest::rstest;

use crate::strategy_dispatch::accepted::accepted;
use crate::strategy_dispatch::error::StrategyDispatchError;
use crate::strategy_dispatch::strategy::RoutingStrategy;

#[test]
fn accepted_lets_simple_shuffle_through() {
    accepted(RoutingStrategy::SimpleShuffle).unwrap();
}

#[rstest]
#[case::lar1(RoutingStrategy::Lar1, "lar1")]
#[case::least_busy(RoutingStrategy::LeastBusy, "least-busy")]
#[case::latency(RoutingStrategy::LatencyBasedRouting, "latency-based-routing")]
#[case::cost(RoutingStrategy::CostBasedRouting, "cost-based-routing")]
#[case::usage_v2(RoutingStrategy::UsageBasedRoutingV2, "usage-based-routing-v2")]
#[case::usage(RoutingStrategy::UsageBasedRouting, "usage-based-routing")]
#[case::provider_budget(RoutingStrategy::ProviderBudgetRouting, "provider-budget-routing")]
fn accepted_refuses_every_other_strategy_by_its_wire_name(
    #[case] strategy: RoutingStrategy,
    #[case] wire_name: &str,
) {
    let error = accepted(strategy).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "router_settings.routing_strategy '{wire_name}' is not supported, only simple-shuffle is"
        )
    );
    assert!(
        matches!(error, StrategyDispatchError::NotAccepted { strategy: refused } if refused == strategy),
        "{error:?}"
    );
}
