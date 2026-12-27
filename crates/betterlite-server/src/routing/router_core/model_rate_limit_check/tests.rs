#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::static_eligibility::optional::{DeploymentPreCallCheck as _, PreCallError};

use super::ModelRateLimitPreCall;
use crate::routing::router_core::startup::startup_services;
use crate::routing::router_core::startup::tests::{config_source, limit_deployment, state_with};
use crate::state::ServerState;

// the startup router's check over the routing runtime, with the model rate limits only when the config names them
fn pre_call(checks: &[&str]) -> (ServerState, ModelRateLimitPreCall) {
    let state = state_with(&config_source(checks), &BTreeMap::new());
    let services = Arc::new(
        startup_services(
            &state,
            &state.config,
            state.token_limits.as_ref(),
            &state.shared.cache,
        )
        .unwrap(),
    );
    (state, ModelRateLimitPreCall { services })
}

fn refused() -> PreCallError {
    PreCallError::RateLimited {
        deployment_id: String::from("dep-a"),
        status: 429,
    }
}

#[tokio::test]
async fn pre_call_refuses_a_deployment_at_its_rpm_limit() {
    let (_state, check) = pre_call(&["enforce_model_rate_limits"]);
    let deployment = limit_deployment("rpm", 1);
    let request = JsonMap::new();
    check.async_check(&deployment, &request).await.unwrap();
    assert_eq!(
        check.async_check(&deployment, &request).await,
        Err(refused())
    );
    assert_eq!(check.check(&deployment, &request), Err(refused()));
}

#[tokio::test]
async fn pre_call_passes_a_deployment_under_its_rpm_limit() {
    let (_state, check) = pre_call(&["enforce_model_rate_limits"]);
    let deployment = limit_deployment("rpm", 2);
    let request = JsonMap::new();
    check.async_check(&deployment, &request).await.unwrap();
    check.check(&deployment, &request).unwrap();
}

#[tokio::test]
async fn pre_call_passes_everything_without_the_check() {
    let (_state, check) = pre_call(&[]);
    let deployment = limit_deployment("rpm", 0);
    let request = JsonMap::new();
    check.async_check(&deployment, &request).await.unwrap();
    check.check(&deployment, &request).unwrap();
}

// the io token estimate counts the prompt the request carries, so a second one over itpm 3 is a rate limit
#[tokio::test]
async fn pre_call_refuses_an_io_token_rate_limit_on_the_request_prompt() {
    let (_state, check) = pre_call(&["enforce_model_rate_limits"]);
    let deployment = limit_deployment("itpm", 3);
    let request = JsonMap::from([(
        String::from("prompt"),
        Json::Text(String::from("hello world")),
    )]);
    check.async_check(&deployment, &request).await.unwrap();
    assert_eq!(
        check.async_check(&deployment, &request).await,
        Err(refused())
    );
}
