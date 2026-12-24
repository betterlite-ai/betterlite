use std::sync::Arc;

use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_sdk::router_completion::ports::Routing as _;
use betterlite_sdk::router_completion::types::Selection;
use tokio_util::task::TaskTracker;

use super::{assembled, chat_request, environment, install_router, stand_in, state_from};
use crate::routing::routing_budgets::tests::{install_local, shutdown};
use crate::state::ServerState;

const OPENAI: &str = "  - model_name: chat\n    model_info:\n      id: dep-openai\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\n";
const AZURE: &str = "  - model_name: chat\n    model_info:\n      id: dep-azure\n    litellm_params:\n      model: azure/gpt-4o\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\n";
// a negative limit is truthy in LiteLLM, so the openai provider is over its budget at zero spend
const SETTINGS: &str = "router_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 0\n  provider_budget_config:\n    openai: {budget_limit: -1, time_period: 1d}\n";

// the budget runtime startup installs before the first call assembles the router
async fn budgeted(deployments: &str) -> (Arc<ServerState>, TaskTracker) {
    let source = format!("model_list:\n{deployments}{SETTINGS}");
    let state = state_from(&source, &environment());
    let tasks = install_local(&state).await;
    assert!(install_router(&state, false));
    (state, tasks)
}

#[tokio::test]
async fn budget_crossed_answers_the_bare_error_with_no_upstream_request() {
    let (state, tasks) = budgeted(OPENAI).await;
    let target = stand_in(None);
    let completion = assembled(&state, &target);
    let Err(error) = completion.acompletion(chat_request()).await else {
        panic!("the spent provider's deployment answered");
    };
    assert!(matches!(error.class, ErrorClass::Unclassified(_)));
    assert!(error.no_deployment.is_none());
    assert!(
        error
            .to_string()
            .starts_with("No deployments available - crossed budget")
    );
    assert!(target.seen_requests().is_empty());
    shutdown(&tasks).await;
}

#[tokio::test]
async fn budget_skips_the_spent_provider_for_the_deployment_beside_it() {
    let (state, tasks) = budgeted(&format!("{OPENAI}{AZURE}")).await;
    let target = stand_in(None);
    let completion = assembled(&state, &target);
    let request = chat_request();
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, &request, None, None);
    let picked = completion.parts.routing.select(&selection).await.unwrap();
    assert_eq!(
        picked.model_info.get("id"),
        Some(&Json::Text(String::from("dep-azure")))
    );
    assert!(target.seen_requests().is_empty());
    shutdown(&tasks).await;
}
