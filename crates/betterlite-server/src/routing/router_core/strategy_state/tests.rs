#![cfg(test)]

use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::static_eligibility::optional::PreCallError;
use rstest::rstest;
use serde_json::Number;

use super::StrategyState;
use crate::proxy_router::handle::RouterHandle;
use crate::routing::io_token_limits::Runtime;
use crate::routing::router_core::tests::{config, prompt_inputs};

const MODELS: &str = "model_list:
  - model_name: g
    litellm_params: {model: openai/gpt-4o}
    model_info: {id: dep-1}
";

// the routing Runtime a server builds once for the given router_settings, with the selectors it holds
fn runtime(router_settings: &str) -> Runtime {
    let source = format!("{MODELS}router_settings:\n{router_settings}");
    let handle = Arc::new(RouterHandle::new(None));
    Runtime::new(&config(&source), handle, &prompt_inputs().cache).unwrap()
}

// the strategies whose selector the state built, by their router_settings names
fn built(state: &StrategyState) -> Vec<&'static str> {
    let present = [
        ("least-busy", state.least_busy.is_some()),
        ("latency-based-routing", state.latency.is_some()),
        ("usage-based-routing", state.usage.is_some()),
        ("usage-based-routing-v2", state.usage_v2.is_some()),
        ("cost-based-routing", state.cost.is_some()),
    ];
    present
        .into_iter()
        .filter_map(|(name, held)| held.then_some(name))
        .collect()
}

#[rstest]
#[case::least_busy("least-busy", &["least-busy"])]
#[case::latency("latency-based-routing", &["latency-based-routing"])]
#[case::usage("usage-based-routing", &["usage-based-routing"])]
#[case::usage_v2("usage-based-routing-v2", &["usage-based-routing-v2"])]
#[case::cost("cost-based-routing", &["cost-based-routing"])]
#[case::simple_shuffle("simple-shuffle", &[])]
#[tokio::test]
async fn the_configured_strategy_gets_its_selector(
    #[case] strategy: &str,
    #[case] expected: &[&str],
) {
    let built_once = runtime(&format!("  routing_strategy: {strategy}\n"));
    assert_eq!(built(&built_once.strategies), expected);
}

// a priority group names no strategy with a selector, so only the latency group adds one
#[tokio::test]
async fn a_routing_groups_strategy_gets_its_selector() {
    let settings = "  routing_strategy: simple-shuffle
  routing_groups:
    - group_name: fast
      models: [g]
      routing_strategy: latency-based-routing
    - group_name: ordered
      models: [g]
      routing_strategy: priority
      model_priorities: {g: 1}
";
    let grouped = runtime(settings);
    assert_eq!(built(&grouped.strategies), ["latency-based-routing"]);
}

// the router and its groups share the router cache, so a strategy they both route with keeps one selector
#[tokio::test]
async fn one_selector_serves_the_router_and_every_group_of_its_strategy() {
    let settings = "  routing_strategy: least-busy
  routing_groups:
    - group_name: busy
      models: [g]
      routing_strategy: least-busy
    - group_name: cheap
      models: [g]
      routing_strategy: cost-based-routing
";
    let shared = runtime(settings);
    assert_eq!(
        built(&shared.strategies),
        ["least-busy", "cost-based-routing"]
    );
}

// a deployment of the g group whose own litellm_params allow one request a minute
fn one_rpm() -> DeploymentSpec {
    let params = JsonObject::from([
        ("model".to_owned(), Json::Text("openai/gpt-4o".to_owned())),
        ("rpm".to_owned(), Json::Number(Number::from(1_u64))),
    ]);
    let info = JsonObject::from([("id".to_owned(), Json::Text("dep-1".to_owned()))]);
    DeploymentSpec::new("g".to_owned(), params, info, JsonObject::new(), String::new).unwrap()
}

#[tokio::test]
async fn v2_pre_call_holds_the_check_and_refuses_a_deployment_at_its_rpm_limit() {
    let v2 = runtime("  routing_strategy: usage-based-routing-v2\n");
    let checks = v2.strategies.pre_call_checks();
    assert_eq!(checks.len(), 1);
    let deployment = one_rpm();
    let request = JsonObject::new();
    let check = checks.first().unwrap();
    check.async_check(&deployment, &request).await.unwrap();
    let refused = check.async_check(&deployment, &request).await;
    let expected = PreCallError::RateLimited {
        deployment_id: "dep-1".to_owned(),
        status: 429,
    };
    assert_eq!(refused.unwrap_err(), expected);
    assert_eq!(check.check(&deployment, &request).unwrap_err(), expected);
}

#[rstest]
#[case::simple_shuffle("  routing_strategy: simple-shuffle\n")]
#[case::v2_only_on_a_group(
    "  routing_strategy: simple-shuffle
  routing_groups:
    - group_name: counted
      models: [g]
      routing_strategy: usage-based-routing-v2
"
)]
#[tokio::test]
async fn v2_pre_call_is_empty_without_the_routers_own_v2_strategy(#[case] settings: &str) {
    let other = runtime(settings);
    assert!(other.strategies.pre_call_checks().is_empty());
}
