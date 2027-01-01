#![cfg(test)]

use std::sync::Arc;

use betterlite_logging::registry::identity::{Attribute, CallbackIdentity};
use betterlite_logging::registry::phases::{CallbackList, CallbackPhase};
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_router::least_busy::identity::request_count_key;
use betterlite_router::router_core::services::SelectorChanges as _;
use betterlite_router::strategy_dispatch::args::{LatencyArgs, SelectorArgs, UsageArgs};
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::strategy_dispatch::types::ArgsUpdate;
use indexmap::IndexMap;
use rstest::rstest;

use crate::app::tests::started_state;
use crate::routing::router_core::strategy_state::StrategyState;
use crate::routing::router_core::strategy_state::loggers::least_busy::InputHooks;
use crate::routing::router_core::strategy_state::loggers::tests::logged;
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
async fn switch_loggers_swap_least_busy_and_latency() {
    let state = started_state(&strategy_config("least-busy", "")).await;
    let both = vec![LEAST_BUSY_NAME.to_owned()];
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
async fn switch_loggers_rebuild_moves_only_the_replaced_selector() {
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
async fn switch_loggers_keep_a_group_selector_when_the_default_retires() {
    let state = server("latency-based-routing", &["latency-based-routing"]).await;
    let mut dispatch = StrategyDispatch::new(RoutingStrategy::LatencyBasedRouting, None).unwrap();
    let group = dispatch
        .build_group_selector(RoutingStrategy::LatencyBasedRouting, None)
        .unwrap()
        .unwrap();
    dispatch.register_selector(group).unwrap();
    let other = dispatch
        .build_group_selector(RoutingStrategy::LeastBusy, None)
        .unwrap()
        .unwrap();
    dispatch.register_selector(other).unwrap();
    strategies(&state).changed(&dispatch.state());
    let shuffled = dispatch.init(RoutingStrategy::SimpleShuffle, None).unwrap();
    assert_eq!(shuffled.callbacks.len(), 2_usize);
    strategies(&state).changed(&shuffled);
    let order = vec![LATENCY_NAME.to_owned(), LEAST_BUSY_NAME.to_owned()];
    assert_eq!(listed(&state), (order, vec![LEAST_BUSY_NAME.to_owned()]));
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}

#[rstest]
#[case::least_busy(RoutingStrategy::LeastBusy, LEAST_BUSY_NAME)]
#[case::usage(RoutingStrategy::UsageBasedRouting, USAGE_NAME)]
#[case::usage_v2(RoutingStrategy::UsageBasedRoutingV2, USAGE_V2_NAME)]
#[case::latency(RoutingStrategy::LatencyBasedRouting, LATENCY_NAME)]
#[case::cost(RoutingStrategy::CostBasedRouting, COST_NAME)]
#[tokio::test]
async fn switch_loggers_join_a_running_shuffle_router_and_leave_again(
    #[case] kind: RoutingStrategy,
    #[case] name: &str,
) {
    let state = started_state(&strategy_config("simple-shuffle", "")).await;
    let mut dispatch = StrategyDispatch::new(RoutingStrategy::SimpleShuffle, None).unwrap();
    let changed = dispatch.init(kind, None).unwrap();
    strategies(&state).changed(&changed);
    strategies(&state).changed(&changed);
    let inputs = if kind == RoutingStrategy::LeastBusy {
        vec![name.to_owned()]
    } else {
        Vec::new()
    };
    assert_eq!(listed(&state), (vec![name.to_owned()], inputs));
    let back = dispatch.init(RoutingStrategy::SimpleShuffle, None).unwrap();
    strategies(&state).changed(&back);
    assert_eq!(listed(&state), (vec![], vec![]));
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}

#[tokio::test]
async fn switch_loggers_latency_keeps_samples_across_retirement() {
    let state = started_state(&strategy_config("simple-shuffle", "")).await;
    let mut dispatch = StrategyDispatch::new(RoutingStrategy::LatencyBasedRouting, None).unwrap();
    let services = strategies(&state);
    services.changed(&dispatch.state());
    let logger = state
        .shared
        .callbacks
        .read()
        .unwrap()
        .loggers(CallbackPhase::Success)
        .into_iter()
        .find(|logger| logger.callback_name() == LATENCY_NAME)
        .unwrap();
    logger
        .async_log_success_event(logged("acompletion", "dep-a", 2))
        .await
        .unwrap();
    services.changed(&dispatch.init(RoutingStrategy::SimpleShuffle, None).unwrap());
    assert_eq!(listed(&state), (vec![], vec![]));
    services.changed(
        &dispatch
            .init(RoutingStrategy::LatencyBasedRouting, None)
            .unwrap(),
    );
    let samples = services.latency_service().unwrap().samples("chat").unwrap();
    assert_eq!(samples.deployments["dep-a"].latency, vec![0.5_f64]);
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}

#[tokio::test]
async fn switch_loggers_retire_only_the_router_identity() {
    let state = started_state(&strategy_config("least-busy", "")).await;
    let other = CallbackIdentity {
        class_name: LEAST_BUSY_NAME.to_owned(),
        attributes: IndexMap::from([("external".to_owned(), Attribute::Flag(true))]),
    };
    let _registration = state.shared.callbacks.write().unwrap().register(
        other.clone(),
        CallbackSink::Tracing,
        CallbackList::Input,
    );
    let dispatch = StrategyDispatch::new(RoutingStrategy::SimpleShuffle, None).unwrap();
    strategies(&state).changed(&dispatch.state());
    assert!(
        state
            .shared
            .callbacks
            .read()
            .unwrap()
            .list_identities(CallbackList::Input)
            .contains(&other)
    );
    assert_eq!(listed(&state), (vec![], vec![LEAST_BUSY_NAME.to_owned()]));
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}

#[tokio::test]
async fn switch_loggers_least_busy_resumes_from_the_cached_count() {
    let state = started_state(&strategy_config("simple-shuffle", "")).await;
    let hooks = InputHooks::of_server(&state);
    let service = &hooks.least_busy.as_ref().unwrap().service;
    let keys = [request_count_key("chat", "dep-a").unwrap()];
    let params =
        serde_json::from_str(r#"{"model_info":{"id":"dep-a"},"metadata":{"model_group":"chat"}}"#)
            .unwrap();
    let mut dispatch = StrategyDispatch::new(RoutingStrategy::LeastBusy, None).unwrap();
    let services = strategies(&state);
    services.changed(&dispatch.state());
    hooks.log_pre_api_call(&params);
    assert_eq!(service.local_count_values(&keys).unwrap(), [Some(1)]);
    services.changed(&dispatch.init(RoutingStrategy::SimpleShuffle, None).unwrap());
    hooks.log_pre_api_call(&params);
    services.changed(&dispatch.init(RoutingStrategy::LeastBusy, None).unwrap());
    assert_eq!(service.local_count_values(&keys).unwrap(), [Some(1)]);
    let logger = state
        .shared
        .callbacks
        .read()
        .unwrap()
        .loggers(CallbackPhase::Failure)
        .into_iter()
        .find(|logger| logger.callback_name() == LEAST_BUSY_NAME)
        .unwrap();
    logger
        .async_log_failure_event(logged("acompletion", "dep-a", 1))
        .await
        .unwrap();
    assert_eq!(service.local_count_values(&keys).unwrap(), [Some(0)]);
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}

#[tokio::test]
async fn switch_loggers_usage_rebuild_applies_the_new_window_ttl() {
    let state = started_state(&strategy_config("usage-based-routing", "")).await;
    let services = strategies(&state);
    let mut dispatch = StrategyDispatch::new(RoutingStrategy::UsageBasedRouting, None).unwrap();
    services.changed(&dispatch.state());
    let args = SelectorArgs::Usage(UsageArgs { ttl_seconds: 31 });
    let update = dispatch.apply_updated_args(Some(args));
    assert!(matches!(update, ArgsUpdate::Rebuilt { .. }));
    services.changed(&dispatch.state());
    {
        let live = services.selector_loggers.get().unwrap().lock().unwrap();
        assert_eq!(live.loggers.usage.as_ref().unwrap().ttl_seconds, 31);
    }
    assert_eq!(listed(&state), (vec![USAGE_NAME.to_owned()], vec![]));
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}
