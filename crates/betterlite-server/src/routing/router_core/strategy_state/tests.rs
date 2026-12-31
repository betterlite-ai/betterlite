#![cfg(test)]

use std::collections::BTreeMap;
use std::ptr;
use std::sync::Arc;
use std::time::Duration;

use super::UsageV2PreCall;
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::router_observations::counter::CounterSink as _;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::static_eligibility::optional::{DeploymentPreCallCheck as _, PreCallError};
use betterlite_router::usage_v2_accounting::keys::window_keys;
use chrono::{DateTime, TimeDelta, Utc};
use rstest::rstest;

use crate::app::inference::router_completion::tests::routing_adapter;
use crate::app::inference::router_completion::tests::strategy_seeded_selection::configured;
use crate::routing::router_core::startup::tests::limit_deployment;
use crate::state::ServerState;

const V2: &str = "usage-based-routing-v2";

fn state(default: &str, group: &str) -> Arc<ServerState> {
    let source = format!(
        "model_list: [{{model_name: chat, litellm_params: {{model: openai/gpt-4o, api_key: deployment-key}}}}]\nrouter_settings:\n  routing_strategy: {default}\n  routing_groups:\n    - group_name: routed\n      models: [chat]\n      routing_strategy: {group}\n"
    );
    configured(&source, &BTreeMap::new())
}

fn selectors(services: &dyn RouteServices) -> [bool; 5] {
    [
        services.least_busy().is_some(),
        services.latency().is_some(),
        services.usage().is_some(),
        services.usage_v2().is_some(),
        services.cost().is_some(),
    ]
}

#[rstest]
#[case::least_busy("least-busy", [true, false, false, false, false])]
#[case::latency("latency-based-routing", [false, true, false, false, false])]
#[case::usage("usage-based-routing", [false, false, true, false, false])]
#[case::usage_v2(V2, [false, false, false, true, false])]
#[case::cost("cost-based-routing", [false, false, false, false, true])]
#[case::shuffle("simple-shuffle", [false; 5])]
fn default_and_group_selectors(#[case] strategy: &str, #[case] expected: [bool; 5]) {
    let default = routing_adapter(&state(strategy, "simple-shuffle"));
    assert_eq!(selectors(default.config.services.as_ref()), expected);
    let grouped = routing_adapter(&state("simple-shuffle", strategy));
    assert_eq!(selectors(grouped.config.services.as_ref()), expected);
}

#[test]
fn shared_across_assemblies() {
    let server = state(V2, V2);
    let first = routing_adapter(&server);
    let second = routing_adapter(&server);
    let usage = first.config.services.usage_v2().unwrap();
    assert!(ptr::addr_eq(
        usage,
        second.config.services.usage_v2().unwrap()
    ));
    assert_eq!(first.config.checks.len(), 2);
}

#[rstest]
#[case::shuffle("simple-shuffle")]
#[case::group_only(V2)]
fn v2_pre_call_not_registered(#[case] group: &str) {
    let server = state("simple-shuffle", group);
    let runtime = server.token_limits.as_ref().unwrap();
    assert!(runtime.strategies.checks.is_empty());
    let adapter = routing_adapter(&server);
    // The existing model rate-limit adapter remains installed.
    assert_eq!(adapter.config.checks.len(), 1);
}

#[tokio::test]
async fn v2_pre_call_shared_limit() {
    let server = state(V2, "least-busy");
    let runtime = server.token_limits.as_ref().unwrap();
    assert_eq!(runtime.strategies.checks.len(), 1);
    let adapter = routing_adapter(&server);
    assert!(adapter.config.services.least_busy().is_some());
    let accounting = adapter.config.services.usage_v2().unwrap();
    let now = Utc::now();
    let seed = |minute| {
        let keys = window_keys("dep-a", "openai/gpt-4o", minute);
        accounting
            .counters
            .write(&keys.rpm, 1, Some(Duration::from_secs(60)));
    };
    seed(now);
    seed(now.checked_add_signed(TimeDelta::minutes(1)).unwrap());
    let check = adapter.config.checks.first().unwrap();
    let deployment = limit_deployment("rpm", 1);
    let request = JsonMap::new();
    let expected = PreCallError::RateLimited {
        deployment_id: "dep-a".to_owned(),
        status: 429,
    };
    assert_eq!(check.check(&deployment, &request).unwrap_err(), expected);
    assert_eq!(
        check.async_check(&deployment, &request).await.unwrap_err(),
        expected
    );
}

#[tokio::test]
async fn v2_pre_call_reservations() {
    let server = state(V2, "simple-shuffle");
    let strategies = &server.token_limits.as_ref().unwrap().strategies;
    let service = strategies.usage_v2.as_ref().unwrap();
    let check = UsageV2PreCall {
        accounting: Arc::clone(service),
        clock: || DateTime::UNIX_EPOCH,
    };
    let deployment = limit_deployment("rpm", 2);
    let request = JsonMap::new();
    let keys = window_keys("dep-a", "openai/gpt-4o", DateTime::UNIX_EPOCH);
    check.check(&deployment, &request).unwrap();
    assert_eq!(service.counters.read(&keys.rpm), Some(1));
    check.async_check(&deployment, &request).await.unwrap();
    assert_eq!(service.counters.read(&keys.rpm), Some(2));
    assert!(matches!(
        check.check(&deployment, &request),
        Err(PreCallError::RateLimited { status: 429, .. })
    ));
    assert_eq!(service.counters.read(&keys.rpm), Some(2));
}
