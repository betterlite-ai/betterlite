use std::collections::{BTreeMap, BTreeSet};
use std::ptr;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_router::cost_routing::service::SuccessEvent as CostSuccess;
use betterlite_router::latency_observations::event::{Channel, RequestChannels, SuccessEvent};
use betterlite_router::least_busy::identity::request_count_key;
use betterlite_router::router_core::services::RouteServices as _;
use betterlite_router::router_observations::counter::CounterSink as _;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_router::routing_groups::group::RoutingGroup;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router::usage_routing::window::{Counts, window_keys};
use betterlite_router::usage_v2_accounting::UsageV2Accounting;
use betterlite_router::usage_v2_accounting::keys::window_keys as v2_window_keys;
use betterlite_router_ports::completion_ports::routing::RoutingAdapter;
use betterlite_sdk::router_completion::ports::Routing as _;
use betterlite_sdk::router_completion::types::{Deployment, Selection};
use chrono::{TimeDelta, Utc};
use rust_decimal::Decimal;

use crate::app::inference::router_completion::tests::{
    chat_request, install_router, routing_adapter, state_from,
};
use crate::state::ServerState;

// A pick of dep-two rules out the startup strategy because simple-shuffle skips weight 0.
const CONFIG: &str = "model_list:\n  - model_name: chat\n    model_info:\n      id: dep-one\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\n      weight: 1\n  - model_name: chat\n    model_info:\n      id: dep-two\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\n      weight: 0\nrouter_settings:\n  routing_strategy: simple-shuffle\n";

fn apply(state: &Arc<ServerState>, strategy: &str) {
    let values = BTreeMap::from([(
        String::from("routing_strategy"),
        JsonValue::String(strategy.to_owned()),
    )]);
    let applied = AppliedSettings::from_values(&values).unwrap();
    let router = state.shared.router.get().unwrap();
    *router
        .applied
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Arc::new(applied);
}

fn id_of(deployment: &Deployment) -> String {
    let Some(Json::Text(id)) = deployment.model_info.get("id") else {
        panic!("the picked deployment carries no id");
    };
    id.clone()
}

async fn picked(adapter: &RoutingAdapter) -> String {
    let request = chat_request();
    let selection = Selection("chat", &Json::Null, None, &request, None, None);
    id_of(&adapter.select(&selection).await.unwrap())
}

// the synchronous path reads the services through SyncRouteServices
async fn picked_sync(adapter: &RoutingAdapter) -> String {
    let request = chat_request();
    let selection = Selection("chat", &Json::Null, None, &request, None, None);
    id_of(&adapter.select_sync(&selection).await.unwrap())
}

fn seed(adapter: &RoutingAdapter, deployment_id: &str, seconds: i64) {
    let latency = adapter.config.services.latency().unwrap();
    let event = SuccessEvent {
        call_type: None,
        channels: RequestChannels {
            litellm_metadata: Channel::Present(Some("chat")),
            metadata: Channel::Absent,
        },
        deployment_id: Some(deployment_id),
        stream: false,
        start_time: Decimal::ZERO,
        end_time: Decimal::from(seconds),
        completion_start_time: None,
        usage: None,
    };
    latency.record_success(&event).unwrap();
}

#[tokio::test]
async fn strategy_switch_builds_the_latency_service_once_and_picks_the_faster_deployment() {
    let state = state_from(CONFIG, &BTreeMap::new());
    assert!(install_router(&state, false));
    let adapter = routing_adapter(&state);
    assert_eq!(picked(&adapter).await, "dep-one");
    assert!(adapter.config.services.latency().is_none());
    apply(&state, "latency-based-routing");
    picked(&adapter).await;
    let built = adapter.config.services.latency().unwrap();
    seed(&adapter, "dep-one", 10_i64);
    seed(&adapter, "dep-two", 1_i64);
    assert_eq!(picked(&adapter).await, "dep-two");
    assert_eq!(picked_sync(&adapter).await, "dep-two");
    let read = adapter.config.services.latency().unwrap();
    assert!(ptr::eq(built, read));
}

#[tokio::test]
async fn strategy_switch_keeps_the_latency_service_after_its_strategy_retires() {
    let state = state_from(CONFIG, &BTreeMap::new());
    assert!(install_router(&state, false));
    let adapter = routing_adapter(&state);
    apply(&state, "latency-based-routing");
    picked(&adapter).await;
    let built = adapter.config.services.latency().unwrap();
    apply(&state, "simple-shuffle");
    assert_eq!(picked(&adapter).await, "dep-one");
    apply(&state, "latency-based-routing");
    picked(&adapter).await;
    let rebuilt = adapter.config.services.latency().unwrap();
    assert!(ptr::eq(built, rebuilt));
}

#[tokio::test]
async fn strategy_switch_exposes_the_existing_in_flight_store_to_a_new_group() {
    let state = state_from(CONFIG, &BTreeMap::new());
    assert!(install_router(&state, false));
    let adapter = routing_adapter(&state);
    assert!(adapter.config.services.least_busy().is_none());
    let store = state.routing.services().least_busy().unwrap();
    let key = request_count_key("chat", "dep-one").unwrap();
    assert!(store.add_local(&key, 3).is_none());
    let group = RoutingGroup::new(
        "pool".to_owned(),
        vec!["chat".to_owned()],
        "least-busy",
        None,
        None,
    )
    .unwrap();
    let known = BTreeSet::from(["chat".to_owned()]);
    let built = RoutingGroupIndex::build(vec![group], &known, &BTreeMap::new()).unwrap();
    let router = state.shared.router.get().unwrap();
    {
        let mut indexes = router.indexes.write().unwrap();
        Arc::make_mut(&mut indexes).routing_groups = built.index;
    }
    assert_eq!(picked(&adapter).await, "dep-two");
    assert_eq!(picked_sync(&adapter).await, "dep-two");
    let active = adapter.config.services.least_busy().unwrap();
    assert!(Arc::ptr_eq(&active, &store));
}

#[tokio::test]
async fn strategy_switch_usage_reads_the_rpm_windows_on_the_blocking_path() {
    let state = state_from(CONFIG, &BTreeMap::new());
    assert!(install_router(&state, false));
    let adapter = routing_adapter(&state);
    assert!(adapter.config.services.usage().is_none());
    apply(&state, "usage-based-routing");
    picked(&adapter).await;
    let windows = adapter.config.services.usage().unwrap();
    let mut counts = Counts::new();
    counts.insert("dep-one".to_owned(), 5);
    // Cover a minute boundary between the write and the pick.
    let now = Utc::now();
    let next = now.checked_add_signed(TimeDelta::minutes(1)).unwrap();
    let (key, _) = window_keys("chat", now);
    windows.write(&key, &counts, 60).unwrap();
    windows
        .write(&window_keys("chat", next).0, &counts, 60)
        .unwrap();
    assert!(state.shared.cache.get_cache(&key, true).is_some());
    assert_eq!(picked_sync(&adapter).await, "dep-two");
}

fn seed_v2(
    accounting: &UsageV2Accounting<RoutingStateStore>,
    id: &str,
    model: &str,
    requests: i64,
    tokens: i64,
) {
    // Keep the counters visible if the minute changes before selection.
    let now = Utc::now();
    let next = now.checked_add_signed(TimeDelta::minutes(1)).unwrap();
    for minute in [now, next] {
        let keys = v2_window_keys(id, model, minute);
        accounting
            .counters
            .write(&keys.rpm, requests, Some(accounting.ttl));
        accounting
            .counters
            .write(&keys.tpm, tokens, Some(accounting.ttl));
    }
}

#[tokio::test]
async fn strategy_switch_sync_selection_reads_the_switched_v2_counters() {
    let config = CONFIG.replace(
        "      weight:",
        "      rpm: 5\n      tpm: 100\n      weight:",
    );
    let state = state_from(&config, &BTreeMap::new());
    assert!(install_router(&state, false));
    let adapter = routing_adapter(&state);
    apply(&state, "usage-based-routing-v2");
    picked(&adapter).await;
    let accounting = adapter.config.services.usage_v2().unwrap();
    seed_v2(accounting, "dep-one", "openai/gpt-4o", 1, 101);
    assert_eq!(picked_sync(&adapter).await, "dep-two");

    // A cold tie could also pick dep-two. With dep-one over TPM and dep-two at
    // its next-request RPM limit, only the real counters exhaust the pool.
    seed_v2(accounting, "dep-two", "openai/gpt-4o-mini", 4, 10);
    let request = chat_request();
    let selection = Selection("chat", &Json::Null, None, &request, None, None);
    let error = adapter.select_sync(&selection).await.unwrap_err();
    assert!(error.no_deployment.is_some());
}

#[tokio::test]
async fn strategy_switch_cost_uses_the_same_map_to_break_price_ties_on_both_paths() {
    let config = CONFIG.replace(
        "      weight:",
        "      input_cost_per_token: 1\n      output_cost_per_token: 1\n      weight:",
    );
    let state = state_from(&config, &BTreeMap::new());
    assert!(install_router(&state, false));
    let adapter = routing_adapter(&state);
    apply(&state, "cost-based-routing");
    assert_eq!(picked(&adapter).await, "dep-one");

    // At equal prices the first recorded success takes precedence over pool order.
    let cost = adapter.config.services.cost().unwrap();
    cost.record_success(&CostSuccess {
        call_type: None,
        model_group: Some("chat"),
        deployment_id: Some("dep-two"),
        total_tokens: 1,
    })
    .await;
    assert_eq!(picked(&adapter).await, "dep-two");
    assert_eq!(picked_sync(&adapter).await, "dep-two");
}

#[tokio::test]
async fn strategy_switch_shares_cost_and_v2_services_across_adapters_and_retirement() {
    let state = state_from(CONFIG, &BTreeMap::new());
    assert!(install_router(&state, false));
    let first = routing_adapter(&state);
    let second = routing_adapter(&state);
    let services = &first.config.services;
    assert!(Arc::ptr_eq(
        &services.strategy_switch().unwrap().kept,
        &second.config.services.strategy_switch().unwrap().kept,
    ));
    assert!(services.cost().is_none());
    assert!(services.usage_v2().is_none());
    apply(&state, "cost-based-routing");
    picked(&first).await;
    let cost = services.cost().unwrap();
    assert!(services.usage_v2().is_none());
    apply(&state, "usage-based-routing-v2");
    picked(&second).await;
    let accounting = services.usage_v2().unwrap();
    assert_eq!(accounting.ttl, Duration::from_secs(60));
    let runtime = state.token_limits.as_ref().unwrap();
    assert!(Arc::ptr_eq(&accounting.counters, &runtime.counters));
    apply(&state, "cost-based-routing");
    picked(&second).await;
    assert!(ptr::eq(cost, second.config.services.cost().unwrap()));
    assert!(ptr::eq(
        accounting,
        second.config.services.usage_v2().unwrap()
    ));
}
