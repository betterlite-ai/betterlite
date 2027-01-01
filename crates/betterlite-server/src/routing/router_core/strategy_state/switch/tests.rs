#![cfg(test)]

use std::collections::BTreeMap;
use std::slice;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_error::error::ErrorClass;
use betterlite_http_fixture::server::serve;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::registry::identity::{Attribute, CallbackIdentity};
use betterlite_logging::registry::phases::{CallbackList, CallbackPhase};
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_logging::registry::{CallbackRegistry, Registration};
use betterlite_models::decisions::Json;
use betterlite_router::cost_routing::keys::minute_label;
use betterlite_router::least_busy::LeastBusy;
use betterlite_router::least_busy::identity::request_count_key;
use betterlite_router::router_core::services::RouteServices as _;
use betterlite_router::router_observations::counter::CounterSink as _;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_router::routing_value_store::RouteKey;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::usage_routing::window::window_keys;
use betterlite_router::usage_v2_accounting::keys::window_keys as v2_window_keys;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::types::{Deployment, Selection};
use futures_util::future::{Either, select};
use indexmap::IndexMap;
use rstest::rstest;
use serde_json::Number;
use tokio::time::sleep;

use crate::app::inference::router_completion::router_completion;
use crate::app::inference::router_completion::tests::strategy_seeded_picks::{
    answer, two_deployments,
};
use crate::app::inference::router_completion::tests::{
    chat_request, install_router, routing_adapter,
};
use crate::app::tests::started_state;
use crate::routing::router_core::strategy_state::StrategyState;
use crate::routing::router_core::strategy_state::loggers::tests::logged;
use crate::routing::router_core::strategy_state::loggers::{
    COST_NAME, LATENCY_NAME, LEAST_BUSY_NAME, USAGE_NAME, USAGE_V2_NAME,
};
use crate::routing::router_core::strategy_state::tests::{groups, names, strategy_config};
use crate::state::ServerState;
use crate::state::logging_wiring::Slot;

// a started server whose default strategy and routing groups built these selectors
async fn server(config: &Config) -> (Arc<ServerState>, RouterCompletion) {
    let state = started_state(config).await;
    assert!(install_router(&state, false));
    let completion = router_completion(&state).unwrap().completion;
    (state, completion)
}

fn strategies(state: &ServerState) -> &StrategyState {
    &state.token_limits.as_ref().unwrap().strategies
}

// Publish the same applied settings as database sync. Only the next selection can notify the registry.
fn publish(state: &ServerState, strategy: &str, args: JsonValue) {
    let values = BTreeMap::from([
        (
            "routing_strategy".to_owned(),
            JsonValue::String(strategy.to_owned()),
        ),
        ("routing_strategy_args".to_owned(), args),
    ]);
    let applied = AppliedSettings::from_values(&values).unwrap();
    let router = state.shared.router.get().unwrap();
    *router.applied.write().unwrap() = Arc::new(applied);
}

async fn pick(completion: &RouterCompletion) -> Json {
    let request = chat_request();
    let selection = Selection("chat", &request["messages"], None, &request, None, None);
    let picked = completion.parts.routing.select(&selection).await.unwrap();
    picked.model_info["id"].clone()
}

async fn wait_for_count(service: &LeastBusy, key: &RouteKey, expected: i64) {
    for _poll in 0..500_u16 {
        if service.local_count_values(slice::from_ref(key)).unwrap() == [Some(expected)] {
            return;
        }
        sleep(Duration::from_millis(10)).await;
    }
    panic!("the in-flight count did not reach {expected}");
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
    let (state, completion) = server(&strategy_config("least-busy", "")).await;
    let both = vec![LEAST_BUSY_NAME.to_owned()];
    assert_eq!(listed(&state), (both, vec![LEAST_BUSY_NAME.to_owned()]));
    publish(&state, "latency-based-routing", JsonValue::Null);
    pick(&completion).await;
    assert_eq!(listed(&state), (vec![LATENCY_NAME.to_owned()], vec![]));
    publish(&state, "least-busy", JsonValue::Null);
    pick(&completion).await;
    let least_busy = vec![LEAST_BUSY_NAME.to_owned()];
    assert_eq!(listed(&state), (least_busy.clone(), least_busy));
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}

// _apply_updated_routing_strategy_args retires the selector by identity and appends its rebuild, so it lists after the group's
#[tokio::test]
async fn switch_loggers_rebuild_moves_only_the_replaced_selector() {
    let config = strategy_config("latency-based-routing", &groups(&["least-busy"]));
    let (state, completion) = server(&config).await;
    pick(&completion).await;
    let least_busy = vec![LEAST_BUSY_NAME.to_owned()];
    let started = vec![LATENCY_NAME.to_owned(), LEAST_BUSY_NAME.to_owned()];
    assert_eq!(listed(&state), (started, least_busy.clone()));
    let args = serde_json::from_str(r#"{"max_latency_list_size":3}"#).unwrap();
    publish(&state, "latency-based-routing", args);
    pick(&completion).await;
    let rebuilt = vec![LEAST_BUSY_NAME.to_owned(), LATENCY_NAME.to_owned()];
    assert_eq!(listed(&state), (rebuilt, least_busy));
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}

// the default latency selector retires while a routing group's latency selector stays, so the latency logger stays listed
#[tokio::test]
async fn switch_loggers_keep_a_group_selector_when_the_default_retires() {
    let config = strategy_config("latency-based-routing", &groups(&["latency-based-routing"]));
    let (state, completion) = server(&config).await;
    pick(&completion).await;
    publish(&state, "least-busy", JsonValue::Null);
    pick(&completion).await;
    let (callbacks, input) = listed(&state);
    assert_eq!(input, vec![LEAST_BUSY_NAME.to_owned()]);
    assert!(callbacks.contains(&LATENCY_NAME.to_owned()));
    assert!(callbacks.contains(&LEAST_BUSY_NAME.to_owned()));
    assert_eq!(callbacks.len(), 2);
    publish(&state, "simple-shuffle", JsonValue::Null);
    pick(&completion).await;
    assert_eq!(listed(&state), (vec![LATENCY_NAME.to_owned()], vec![]));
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
    let (state, completion) = server(&strategy_config("simple-shuffle", "")).await;
    let deployment = pick(&completion).await;
    assert_eq!(listed(&state), (vec![], vec![]));
    publish(&state, kind.wire_name(), JsonValue::Null);
    assert_eq!(pick(&completion).await, deployment);
    assert_eq!(pick(&completion).await, deployment);
    let inputs = if kind == RoutingStrategy::LeastBusy {
        vec![name.to_owned()]
    } else {
        Vec::new()
    };
    assert_eq!(listed(&state), (vec![name.to_owned()], inputs));
    publish(&state, "simple-shuffle", JsonValue::Null);
    assert_eq!(pick(&completion).await, deployment);
    assert_eq!(listed(&state), (vec![], vec![]));
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}

fn success_logger(state: &ServerState, name: &str) -> Arc<dyn CallbackLogger> {
    state
        .shared
        .callbacks
        .read()
        .unwrap()
        .loggers(CallbackPhase::Success)
        .into_iter()
        .find(|logger| logger.callback_name() == name)
        .unwrap()
}

fn log_latency(state: &ServerState, group: &str, seconds: i64) {
    let logger = success_logger(state, LATENCY_NAME);
    let mut event = logged("acompletion", "dep-a", seconds);
    let metadata = Arc::make_mut(&mut Arc::make_mut(&mut event).litellm_metadata);
    metadata.insert("model_group".to_owned(), Json::Text(group.to_owned()));
    logger.log_success_event(&event).unwrap();
}

#[tokio::test]
async fn switch_loggers_latency_keeps_samples_across_retirement() {
    let (state, completion) = server(&strategy_config("simple-shuffle", "")).await;
    publish(&state, "latency-based-routing", JsonValue::Null);
    pick(&completion).await;
    log_latency(&state, "chat", 2);
    publish(&state, "simple-shuffle", JsonValue::Null);
    pick(&completion).await;
    assert_eq!(listed(&state), (vec![], vec![]));
    publish(&state, "latency-based-routing", JsonValue::Null);
    pick(&completion).await;
    let observations = strategies(&state).latency_service().unwrap();
    let samples = observations.samples("chat").unwrap();
    assert_eq!(samples.deployments["dep-a"].latency, vec![0.5_f64]);
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}

#[tokio::test]
async fn switch_loggers_latency_rebuild_keeps_samples_and_changes_window_and_ttl() {
    let (state, completion) = server(&strategy_config("latency-based-routing", "")).await;
    pick(&completion).await;
    log_latency(&state, "chat", 2);
    let observations = strategies(&state).latency_service().unwrap();
    let args = serde_json::from_str(r#"{"max_latency_list_size":2,"ttl":1}"#).unwrap();
    publish(&state, "latency-based-routing", args);
    pick(&completion).await;
    log_latency(&state, "chat", 4);
    let retained = observations.samples("chat").unwrap();
    assert_eq!(retained.deployments["dep-a"].latency, vec![0.5_f64, 1.0]);
    log_latency(&state, "chat", 8);
    let rolled = observations.samples("chat").unwrap();
    assert_eq!(rolled.deployments["dep-a"].latency, vec![1.0_f64, 2.0]);
    // InMemoryCache keeps a live key's original deadline. A new group gets the rebuilt selector's TTL.
    log_latency(&state, "fresh", 4);
    assert_eq!(
        observations.samples("fresh").unwrap().deployments["dep-a"].latency,
        vec![1.0_f64]
    );
    sleep(Duration::from_millis(1_050)).await;
    assert!(
        observations
            .samples("fresh")
            .unwrap()
            .deployments
            .is_empty()
    );
    assert_eq!(
        observations.samples("chat").unwrap().deployments["dep-a"].latency,
        rolled.deployments["dep-a"].latency
    );
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}

#[tokio::test]
async fn switch_loggers_retire_only_the_router_identity() {
    let (state, completion) = server(&strategy_config("least-busy", "")).await;
    let other = CallbackIdentity {
        class_name: LEAST_BUSY_NAME.to_owned(),
        attributes: IndexMap::from([("external".to_owned(), Attribute::Flag(true))]),
    };
    let _registration = state.shared.callbacks.write().unwrap().register(
        other.clone(),
        CallbackSink::Tracing,
        CallbackList::Input,
    );
    publish(&state, "simple-shuffle", JsonValue::Null);
    pick(&completion).await;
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
    let upstream = serve(answer(), Duration::from_secs(1)).unwrap();
    let yaml = two_deployments("simple-shuffle", "live", upstream.address, upstream.address);
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let (state, completion) = server(&loader.load(&yaml).unwrap()).await;
    let service = state.routing.services().least_busy().unwrap();
    let key = request_count_key("chat", "dep-first-live").unwrap();
    publish(&state, "least-busy", JsonValue::Null);
    let call = Box::pin(completion.acompletion(chat_request(), None, None));
    let counted = Box::pin(wait_for_count(&service, &key, 1));
    let Either::Right(((), held)) = select(call, counted).await else {
        panic!("the provider answered before the registered pre-call hook counted the attempt");
    };
    let busy = vec![LEAST_BUSY_NAME.to_owned()];
    assert_eq!(listed(&state), (busy.clone(), busy.clone()));
    publish(&state, "simple-shuffle", JsonValue::Null);
    pick(&completion).await;
    assert_eq!(listed(&state), (vec![], vec![]));
    publish(&state, "least-busy", JsonValue::Null);
    let idle = pick(&completion).await;
    assert_eq!(idle, Json::Text("dep-second-live".to_owned()));
    assert_eq!(listed(&state), (busy.clone(), busy));
    held.await.unwrap();
    upstream.finish().unwrap();
    wait_for_count(&service, &key, 0).await;
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}

#[tokio::test]
async fn switch_loggers_usage_rebuild_applies_the_new_window_ttl() {
    let (state, completion) = server(&strategy_config("usage-based-routing", "")).await;
    let services = strategies(&state);
    pick(&completion).await;
    let args = serde_json::from_str(r#"{"ttl":31}"#).unwrap();
    publish(&state, "usage-based-routing", args);
    pick(&completion).await;
    {
        let live = services.selector_loggers.get().unwrap().lock().unwrap();
        assert_eq!(live.loggers.usage.as_ref().unwrap().ttl_seconds, 31);
    }
    assert_eq!(listed(&state), (vec![USAGE_NAME.to_owned()], vec![]));
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}

fn install_plain(state: &ServerState, name: &str, capacity: usize) -> CallbackIdentity {
    let identity = CallbackIdentity {
        class_name: name.to_owned(),
        attributes: IndexMap::new(),
    };
    let mut registry = CallbackRegistry::new(capacity);
    let list = CallbackList::Callbacks;
    let added = registry.register(identity.clone(), CallbackSink::Tracing, list);
    assert_eq!(added, Registration::Registered);
    *state.shared.callbacks.write().unwrap() = registry;
    identity
}

async fn limited_deployment(completion: &RouterCompletion, request: &RequestMap) -> Deployment {
    let selection = Selection("chat", &request["messages"], None, request, None, None);
    let mut deployment = completion.parts.routing.select(&selection).await.unwrap();
    deployment
        .litellm_params
        .insert("rpm".to_owned(), Json::Number(Number::from(1_i64)));
    deployment
}

#[rstest]
#[case::full("external", 1, None)]
#[case::duplicate_name(USAGE_V2_NAME, 2, Some(1))]
#[tokio::test]
async fn switch_loggers_v2_respects_capacity_with_a_plain_callback(
    #[case] existing: &str,
    #[case] capacity: usize,
    #[case] expected_rpm: Option<i64>,
) {
    let (state, completion) = server(&strategy_config("simple-shuffle", "")).await;
    let identity = install_plain(&state, existing, capacity);
    publish(&state, "usage-based-routing-v2", JsonValue::Null);
    let routing = &completion.parts.routing;
    let request = chat_request();
    let deployment = limited_deployment(&completion, &request).await;
    let services = strategies(&state);
    let counters = &services.usage_v2_service().unwrap().counters;
    let callbacks = &state.shared.callbacks;
    let before = (services.clock)();
    routing.check(&deployment, &request).await.unwrap();
    if expected_rpm.is_some() {
        assert_eq!(listed(&state).0, [USAGE_V2_NAME, USAGE_V2_NAME]);
        let loggers = callbacks.read().unwrap().loggers(CallbackPhase::Success);
        assert_eq!(loggers.len(), 1);
        assert_eq!(loggers[0].callback_name(), USAGE_V2_NAME);
    } else {
        routing.check_sync(&deployment, &request).await.unwrap();
        assert!(services.active_v2().is_none());
    }
    let rpm = [before, (services.clock)()]
        .into_iter()
        .find_map(|time| counters.read(&v2_window_keys("dep-a", "openai/gpt-4o", time).rpm));
    assert_eq!(rpm, expected_rpm);
    publish(&state, "simple-shuffle", JsonValue::Null);
    pick(&completion).await;
    {
        let retired = callbacks.read().unwrap();
        assert_eq!(retired.list_identities(CallbackList::Callbacks), [identity]);
        assert!(retired.loggers(CallbackPhase::Success).is_empty());
    }
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}

#[rstest]
#[case::already_configured("usage-based-routing-v2")]
#[case::activated_after_assembly("simple-shuffle")]
#[tokio::test]
async fn switch_loggers_v2_reserves_rpm_only_while_registered(#[case] initial: &str) {
    let (state, completion) = server(&strategy_config(initial, "")).await;
    let reader = routing_adapter(&state);
    let routing = &completion.parts.routing;
    let request = chat_request();
    let args = serde_json::from_str(r#"{"ttl":31}"#).unwrap();
    publish(&state, "usage-based-routing-v2", args);
    let deployment = limited_deployment(&completion, &request).await;
    let active = strategies(&state).active_v2().unwrap();
    let service = reader.config.services.usage_v2().unwrap();
    assert!(Arc::ptr_eq(&active.accounting.counters, &service.counters));
    assert_eq!(active.accounting.ttl, Duration::from_secs(31));
    routing.check(&deployment, &request).await.unwrap();
    let refused = routing.check_sync(&deployment, &request).await.unwrap_err();
    assert!(matches!(refused.class, ErrorClass::RateLimit(_)));
    publish(&state, "simple-shuffle", JsonValue::Null);
    pick(&completion).await;
    assert!(strategies(&state).active_v2().is_none());
    routing.check_sync(&deployment, &request).await.unwrap();
    routing.check(&deployment, &request).await.unwrap();
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}

#[tokio::test]
async fn switch_loggers_usage_writes_the_existing_adapters_windows() {
    let (state, completion) = server(&strategy_config("simple-shuffle", "")).await;
    let reader = routing_adapter(&state);
    assert!(reader.config.services.usage().is_none());
    publish(&state, "usage-based-routing", JsonValue::Null);
    pick(&completion).await;
    let windows = reader.config.services.usage().unwrap();
    let clock = &strategies(&state).clock;
    let before = clock();
    success_logger(&state, USAGE_NAME)
        .async_log_success_event(logged("acompletion", "dep-a", 1))
        .await
        .unwrap();
    let tokens = [before, clock()].into_iter().find_map(|time| {
        let (key, _) = window_keys("chat", time);
        windows.read(&key).unwrap()?.get("dep-a").copied()
    });
    assert_eq!(tokens, Some(5));
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}

#[tokio::test]
async fn switch_loggers_cost_writes_the_existing_adapters_map() {
    let (state, completion) = server(&strategy_config("simple-shuffle", "")).await;
    let reader = routing_adapter(&state);
    assert!(reader.config.services.cost().is_none());
    publish(&state, "cost-based-routing", JsonValue::Null);
    pick(&completion).await;
    let cost = reader.config.services.cost().unwrap();
    let clock = &strategies(&state).clock;
    let before = clock();
    success_logger(&state, COST_NAME)
        .async_log_success_event(logged("acompletion", "dep-a", 1))
        .await
        .unwrap();
    let entry = [before, clock()]
        .into_iter()
        .find_map(|time| {
            let minute = minute_label(SystemTime::from(time));
            cost.entries("chat", &minute).into_iter().next()
        })
        .unwrap();
    assert_eq!(entry.deployment_id, "dep-a");
    assert_eq!(entry.usage.tokens, 5);
    assert_eq!(entry.usage.requests, 1);
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}
