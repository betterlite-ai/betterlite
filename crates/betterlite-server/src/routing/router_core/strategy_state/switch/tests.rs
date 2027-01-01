#![cfg(test)]

use std::sync::Arc;

use betterlite_logging::registry::phases::CallbackList;
use betterlite_router::router_core::services::SelectorChanges as _;
use betterlite_router::strategy_dispatch::args::{LatencyArgs, SelectorArgs};
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::strategy_dispatch::types::ArgsUpdate;

use crate::app::tests::started_state;
use crate::routing::router_core::strategy_state::StrategyState;
use crate::routing::router_core::strategy_state::loggers::{
    COST_NAME, LATENCY_NAME, LEAST_BUSY_NAME, USAGE_NAME, USAGE_V2_NAME,
};
use crate::routing::router_core::strategy_state::tests::{groups, names, strategy_config};
use crate::state::ServerState;
use crate::state::logging_wiring::Slot;

// a started server whose default strategy and routing groups built these selectors
async fn server(strategy: &str, group_strategies: &[&str]) -> Arc<ServerState> {
    started_state(&strategy_config(strategy, &groups(group_strategies))).await
}

fn strategies(state: &ServerState) -> &StrategyState {
    &state.token_limits.as_ref().unwrap().strategies
}

// the selector class names the server's live callbacks and input_callback lists hold, in order, without the proxy's other callbacks
fn listed(state: &ServerState) -> (Vec<String>, Vec<String>) {
    let registry = state.shared.callbacks.read().unwrap();
    let selectors = [
        LEAST_BUSY_NAME,
        LATENCY_NAME,
        USAGE_NAME,
        USAGE_V2_NAME,
        COST_NAME,
    ];
    let only = |list: CallbackList| -> Vec<String> {
        names(&registry, list)
            .into_iter()
            .filter(|name| selectors.contains(&name.as_str()))
            .collect()
    };
    (only(CallbackList::Callbacks), only(CallbackList::Input))
}

// routing_strategy_init unregisters the old default selector and registers the new one, least-busy in both lists
#[tokio::test]
async fn switch_to_latency_drops_least_busy_and_back_lists_it_again() {
    let state = server("least-busy", &["latency-based-routing"]).await;
    let both = vec![LEAST_BUSY_NAME.to_owned(), LATENCY_NAME.to_owned()];
    assert_eq!(listed(&state), (both, vec![LEAST_BUSY_NAME.to_owned()]));
    let mut dispatch = StrategyDispatch::new(RoutingStrategy::LatencyBasedRouting, None).unwrap();
    strategies(&state).changed(&dispatch.state());
    assert_eq!(listed(&state), (vec![LATENCY_NAME.to_owned()], vec![]));
    let back = dispatch.init(RoutingStrategy::LeastBusy, None).unwrap();
    strategies(&state).changed(&back);
    let least_busy = vec![LEAST_BUSY_NAME.to_owned()];
    assert_eq!(listed(&state), (least_busy.clone(), least_busy));
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}

// _apply_updated_routing_strategy_args retires the selector by identity and appends its rebuild, so it lists after the group's
#[tokio::test]
async fn an_args_only_rebuild_lists_the_selector_again_at_the_end() {
    let state = server("latency-based-routing", &["least-busy"]).await;
    let mut dispatch = StrategyDispatch::new(RoutingStrategy::LatencyBasedRouting, None).unwrap();
    let group = dispatch
        .build_group_selector(RoutingStrategy::LeastBusy, None)
        .unwrap()
        .unwrap();
    dispatch.register_selector(group).unwrap();
    strategies(&state).changed(&dispatch.state());
    let least_busy = vec![LEAST_BUSY_NAME.to_owned()];
    let started = vec![LATENCY_NAME.to_owned(), LEAST_BUSY_NAME.to_owned()];
    assert_eq!(listed(&state), (started, least_busy.clone()));
    let args = SelectorArgs::Latency(LatencyArgs::default());
    let update = dispatch.apply_updated_args(Some(args));
    assert!(matches!(update, ArgsUpdate::Rebuilt { .. }), "{update:?}");
    strategies(&state).changed(&dispatch.state());
    let rebuilt = vec![LEAST_BUSY_NAME.to_owned(), LATENCY_NAME.to_owned()];
    assert_eq!(listed(&state), (rebuilt, least_busy));
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}

// the default latency selector retires while a routing group's latency selector stays, so the latency logger stays listed
#[tokio::test]
async fn a_kept_group_selector_keeps_its_kind_listed_when_the_default_one_retires() {
    let state = server("latency-based-routing", &["latency-based-routing"]).await;
    let mut dispatch = StrategyDispatch::new(RoutingStrategy::LatencyBasedRouting, None).unwrap();
    let group = dispatch
        .build_group_selector(RoutingStrategy::LatencyBasedRouting, None)
        .unwrap()
        .unwrap();
    dispatch.register_selector(group).unwrap();
    strategies(&state).changed(&dispatch.state());
    let shuffled = dispatch.init(RoutingStrategy::SimpleShuffle, None).unwrap();
    assert_eq!(shuffled.callbacks.len(), 1_usize);
    strategies(&state).changed(&shuffled);
    assert_eq!(listed(&state), (vec![LATENCY_NAME.to_owned()], vec![]));
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}

// a strategy whose service startup never built has no logger, so switching to it only drops the old selector
#[tokio::test]
async fn switch_to_a_selector_whose_service_was_never_built_lists_nothing() {
    let state = started_state(&strategy_config("least-busy", "")).await;
    let dispatch = StrategyDispatch::new(RoutingStrategy::CostBasedRouting, None).unwrap();
    strategies(&state).changed(&dispatch.state());
    assert_eq!(listed(&state), (vec![], vec![]));
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}
