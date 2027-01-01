#![cfg(test)]

mod switch;

use std::collections::BTreeMap;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::router_core::services::RouteServices as _;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::static_eligibility::optional::PreCallError;
use betterlite_router::usage_routing::window::Counts;
use betterlite_router_ports::router_caches::RouterCaches;
use chrono::{DateTime, Utc};
use rstest::rstest;
use serde_json::Number;

use super::StrategyState;
use super::loggers::SelectorLoggers;
use crate::app::inference::router_completion::tests::startup::loaded_state;
use crate::routing::router_core::startup::startup_services;

const NONE_BUILT: [bool; 5] = [false; 5];
const LEAST_BUSY: [bool; 5] = [true, false, false, false, false];
const LATENCY: [bool; 5] = [false, true, false, false, false];
const USAGE: [bool; 5] = [false, false, true, false, false];
const USAGE_V2: [bool; 5] = [false, false, false, true, false];
const COST: [bool; 5] = [false, false, false, false, true];

// One chat deployment under the given router strategy, followed by the given router_settings lines
pub(super) fn strategy_config(strategy: &str, settings: &str) -> Config {
    let source = format!(
        "model_list:\n  - model_name: chat\n    model_info:\n      id: dep-a\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: key\nrouter_settings:\n  routing_strategy: {strategy}\n{settings}"
    );
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&source)
    .unwrap()
}

// router_settings lines that add one routing group per given strategy
pub(super) fn groups(strategies: &[&str]) -> String {
    let entries: String = strategies
        .iter()
        .enumerate()
        .map(|(position, strategy)| {
            format!(
                "    - group_name: pool-{position}\n      models: [chat]\n      routing_strategy: {strategy}\n"
            )
        })
        .collect();
    format!("  routing_groups:\n{entries}")
}

// the class names a registry list holds, in registration order
pub(super) fn names(registry: &CallbackRegistry, list: CallbackList) -> Vec<String> {
    registry
        .list_identities(list)
        .iter()
        .map(|identity| identity.class_name.clone())
        .collect()
}

// a minute that never rolls over between two checks
pub(super) fn fixed_minute() -> DateTime<Utc> {
    DateTime::from_timestamp(1_700_000_000, 0).unwrap()
}

fn state(config: &Config) -> StrategyState {
    let caches = RouterCaches::new(config, None, Arc::new(|| 0.0_f64)).unwrap();
    StrategyState::build(config, &caches, None, Arc::new(fixed_minute))
}

// which selector states a config built: least-busy, latency, usage, usage v2 and cost
fn built(state: &StrategyState) -> [bool; 5] {
    [
        state.least_busy.load(Ordering::Relaxed),
        state.latency.is_some(),
        state.usage.load(Ordering::Relaxed),
        state.usage_v2.is_some(),
        state.cost.initialized(),
    ]
}

fn deployment(id: &str, rpm: Option<u64>) -> DeploymentSpec {
    let mut litellm_params = JsonObject::new();
    litellm_params.insert("model".to_owned(), Json::Text("openai/gpt-4o".to_owned()));
    if let Some(limit) = rpm {
        litellm_params.insert("rpm".to_owned(), Json::Number(Number::from(limit)));
    }
    let mut model_info = JsonObject::new();
    model_info.insert("id".to_owned(), Json::Text(id.to_owned()));
    DeploymentSpec::new(
        "chat".to_owned(),
        litellm_params,
        model_info,
        JsonObject::new(),
        String::new,
    )
    .unwrap()
}

fn rate_limited(id: &str) -> Result<(), PreCallError> {
    Err(PreCallError::RateLimited {
        deployment_id: id.to_owned(),
        status: 429,
    })
}

#[rstest]
#[case::simple_shuffle("simple-shuffle", NONE_BUILT)]
#[case::lar1("lar1", NONE_BUILT)]
#[case::least_busy("least-busy", LEAST_BUSY)]
#[case::latency("latency-based-routing", LATENCY)]
#[case::usage("usage-based-routing", USAGE)]
#[case::usage_v2("usage-based-routing-v2", USAGE_V2)]
#[case::cost("cost-based-routing", COST)]
fn the_configured_strategy_gets_its_service(#[case] strategy: &str, #[case] expected: [bool; 5]) {
    let config = strategy_config(strategy, "");
    assert_eq!(built(&state(&config)), expected);
}

#[rstest]
#[case::least_busy("least-busy", LEAST_BUSY)]
#[case::latency("latency-based-routing", LATENCY)]
#[case::usage("usage-based-routing", USAGE)]
#[case::usage_v2("usage-based-routing-v2", USAGE_V2)]
#[case::cost("cost-based-routing", COST)]
#[case::priority("priority", NONE_BUILT)]
#[case::simple_shuffle("simple-shuffle", NONE_BUILT)]
fn a_routing_groups_strategy_gets_its_service(#[case] strategy: &str, #[case] expected: [bool; 5]) {
    let config = strategy_config("simple-shuffle", &groups(&[strategy]));
    assert_eq!(built(&state(&config)), expected);
}

#[test]
fn every_kind_the_router_and_its_groups_name_is_built() {
    let config = strategy_config(
        "least-busy",
        &groups(&["latency-based-routing", "least-busy", "cost-based-routing"]),
    );
    assert_eq!(built(&state(&config)), [true, true, false, false, true]);
}

// the services live on the routing Runtime, so two assemblies over it read one state and never build their own
#[tokio::test]
async fn the_router_services_read_the_runtimes_one_state() {
    let shuffled = strategy_config("simple-shuffle", "");
    let mut raw = loaded_state(&shuffled, &BTreeMap::new());
    let stateful = strategy_config(
        "least-busy",
        &groups(&[
            "latency-based-routing",
            "usage-based-routing-v2",
            "cost-based-routing",
        ]),
    );
    let runtime = raw.token_limits.as_mut().unwrap();
    runtime.strategies = Arc::new(state(&stateful));
    let server = Arc::new(raw);
    let routing = server.token_limits.as_ref();
    let cache = Arc::clone(&server.shared.cache);
    let first = startup_services(&server, &server.config, routing, &cache).unwrap();
    let second = startup_services(&server, &server.config, routing, &cache).unwrap();
    let strategies = &routing.unwrap().strategies;
    // pass-through selection reads the RoutingState's in-flight store, so a completion's count steers its pick too
    let counted = server.routing.services().least_busy().unwrap();
    assert!(Arc::ptr_eq(&first.least_busy().unwrap(), &counted));
    assert!(Arc::ptr_eq(&second.least_busy().unwrap(), &counted));
    let latency = strategies.latency.as_deref().unwrap();
    assert!(ptr::eq(first.latency().unwrap(), latency));
    let usage = strategies.usage_v2.as_deref().unwrap();
    assert!(ptr::eq(second.usage_v2().unwrap(), usage));
    let cost = strategies.cost.get().unwrap();
    assert!(ptr::eq(first.cost().unwrap(), cost.as_ref()));
    // usage-based-routing names none of the groups, so its windows stay unread
    assert!(first.usage().is_none());
}

// a router whose services were built without the strategy state answers every strategy cold
#[tokio::test]
async fn services_without_a_runtime_read_no_strategy_state() {
    let config = strategy_config("simple-shuffle", "");
    let server = Arc::new(loaded_state(&config, &BTreeMap::new()));
    let cache = Arc::clone(&server.shared.cache);
    let services = startup_services(&server, &server.config, None, &cache).unwrap();
    assert!(services.least_busy().is_none());
    assert!(services.latency().is_none());
    assert!(services.usage().is_none());
    assert!(services.usage_v2().is_none());
    assert!(services.cost().is_none());
}

// the usage windows are the router cache's own, which the rpm check reads under the same keys
#[tokio::test]
async fn the_usage_strategy_reads_the_rpm_checks_windows() {
    let shuffled = strategy_config("simple-shuffle", "");
    let mut raw = loaded_state(&shuffled, &BTreeMap::new());
    let runtime = raw.token_limits.as_mut().unwrap();
    runtime.strategies = Arc::new(state(&strategy_config("usage-based-routing", "")));
    let server = Arc::new(raw);
    let cache = Arc::clone(&server.shared.cache);
    let routing = server.token_limits.as_ref();
    let services = startup_services(&server, &server.config, routing, &cache).unwrap();
    // The router reads the server's in-flight store only once a switch turns least-busy on, and no logger counts into it yet.
    assert!(services.least_busy().is_none());
    assert!(server.routing.services().least_busy().is_some());
    assert!(SelectorLoggers::of_server(&server).least_busy.is_none());
    let windows = services.usage().unwrap();
    let mut counts = Counts::new();
    counts.insert("dep-a".to_owned(), 3);
    windows.write("chat:tpm:00-00", &counts, 60).unwrap();
    let stored = server.shared.cache.get_cache("chat:tpm:00-00", true);
    assert!(stored.is_some());
    assert_eq!(windows.read("chat:tpm:00-00").unwrap(), Some(counts));
}

#[tokio::test]
async fn v2_pre_call_runs_for_the_configured_v2_strategy() {
    let strategies = state(&strategy_config("usage-based-routing-v2", ""));
    let checks = strategies.pre_call_checks();
    assert_eq!(checks.len(), 1);
    let registered = strategies.pre_call.as_ref().unwrap();
    assert!(Arc::ptr_eq(
        &registered.accounting,
        strategies.usage_v2.as_ref().unwrap()
    ));
    let request = JsonMap::new();
    let limited = deployment("dep-a", Some(1));
    let check = checks.first().unwrap();
    assert_eq!(check.check(&limited, &request), Ok(()));
    assert_eq!(check.check(&limited, &request), rate_limited("dep-a"));
    let unlimited = deployment("dep-b", None);
    assert_eq!(check.check(&unlimited, &request), Ok(()));
    assert_eq!(check.check(&unlimited, &request), Ok(()));
}

#[tokio::test]
async fn v2_pre_call_async_check_refuses_a_deployment_at_its_rpm_limit() {
    let strategies = state(&strategy_config("usage-based-routing-v2", ""));
    let checks = strategies.pre_call_checks();
    let check = checks.first().unwrap();
    let request = JsonMap::new();
    let limited = deployment("dep-a", Some(2));
    assert_eq!(check.async_check(&limited, &request).await, Ok(()));
    assert_eq!(check.async_check(&limited, &request).await, Ok(()));
    assert_eq!(
        check.async_check(&limited, &request).await,
        rate_limited("dep-a")
    );
}

// LiteLLM registers the router's and every group's selector in litellm.callbacks, and its dedup keeps one v2 logger
#[rstest]
#[case::simple_shuffle("simple-shuffle", &[], 0)]
#[case::least_busy("least-busy", &[], 0)]
#[case::v2_on_a_group_only("simple-shuffle", &["usage-based-routing-v2"], 1)]
#[case::v2_on_the_router_and_a_group("usage-based-routing-v2", &["usage-based-routing-v2"], 1)]
fn v2_pre_call_is_one_check_when_the_router_or_a_group_names_v2(
    #[case] strategy: &str,
    #[case] group_strategies: &[&str],
    #[case] expected: usize,
) {
    let settings = if group_strategies.is_empty() {
        String::new()
    } else {
        groups(group_strategies)
    };
    let strategies = state(&strategy_config(strategy, &settings));
    assert_eq!(strategies.pre_call_checks().len(), expected);
    assert_eq!(strategies.pre_call.is_some(), expected == 1);
    if let Some(registered) = &strategies.pre_call {
        let accounting = strategies.usage_v2.as_ref().unwrap();
        assert!(Arc::ptr_eq(&registered.accounting, accounting));
    }
}
