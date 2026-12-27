#![cfg(test)]

use std::sync::Arc;

use betterlite_logging::callback_logger::CallbackLogger as _;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_models::decisions::Json;
use betterlite_router::router_observations::counter::CounterSink as _;
use betterlite_router::router_observations::keys::usage_keys;
use indexmap::IndexMap;

use super::{RouterSuccesses, SUCCESS_CALLBACK_NAME};
use crate::routing::cooldown_policy::tests::listener::{
    TWO_DEPLOYMENTS, fixed_now, object, routed_state,
};
use crate::state::ServerState;

const PAYLOAD: &str = r#"{"id": "payload", "trace_id": "trace", "session_id": "session", "call_type": "acompletion",
    "response_cost": 0, "status": "success",
    "status_fields": {"llm_api_status": "success", "guardrail_status": "not_run"},
    "total_tokens": 12, "prompt_tokens": 4, "completion_tokens": 8,
    "startTime": 0, "endTime": 0, "completionStartTime": 0, "response_time": 0,
    "model_map_information": {}, "model": "gpt-4o", "api_base": "", "metadata": {},
    "saved_cache_cost": 0, "request_tags": [], "model_parameters": {}, "hidden_params": {}}"#;

// a deployment with no limits of its own, whose model the cost map gives a tpm and an rpm
const COST_MAP_LIMITS: &str = "model_list:\n  - model_name: chat\n    model_info:\n      id: dep-g\n    litellm_params:\n      model: gemini/gemini-2.5-flash\n      api_key: deployment-key\n";

fn event() -> Arc<LoggerEvent> {
    let payload: StandardLoggingPayload = serde_json::from_str(PAYLOAD).unwrap();
    Arc::new(LoggerEvent {
        payload: Arc::new(payload),
        dynamic_params: Arc::new(Json::Object(IndexMap::new())),
        litellm_metadata: Arc::new(IndexMap::new()),
        stream: false,
        guardrail_snapshot: None,
    })
}

// the call details a served chat call hands the success callbacks, for the deployment the router picked
fn served(deployment_id: &str, deployment: &str) -> Arc<SuccessCall> {
    let call_details = object(&format!(
        r#"{{"call_type": "acompletion", "standard_logging_object": {{"total_tokens": 12}}, "litellm_params": {{"metadata": {{"model_group": "chat", "deployment": "{deployment}"}}, "model_info": {{"id": "{deployment_id}"}}}}}}"#
    ));
    Arc::new(SuccessCall {
        call_details,
        response: Json::Object(IndexMap::new()),
        message_logging_redacted: false,
        upstream: None,
    })
}

async fn serve(state: &ServerState, call: Arc<SuccessCall>) {
    let mut successes = RouterSuccesses::of_server(state).unwrap();
    successes.clock = fixed_now;
    successes
        .async_log_success_call(event(), call)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_served_call_counts_one_minute_success_and_its_usage() {
    let state = routed_state(TWO_DEPLOYMENTS);
    serve(&state, served("dep-a", "openai/gpt-4o")).await;
    let runtime = state.token_limits.as_ref().unwrap();
    assert_eq!(runtime.counters.successes_for_minute("dep-a"), 1);
    let keys = usage_keys("dep-a", "openai/gpt-4o", fixed_now());
    assert_eq!(runtime.counters.read(&keys.tpm), Some(12));
    assert_eq!(runtime.counters.read(&keys.rpm), Some(1));
}

#[tokio::test]
async fn a_deployment_without_limits_counts_only_the_success() {
    let state = routed_state(TWO_DEPLOYMENTS);
    serve(&state, served("dep-b", "openai/gpt-4o-mini")).await;
    let runtime = state.token_limits.as_ref().unwrap();
    assert_eq!(runtime.counters.successes_for_minute("dep-b"), 1);
    let keys = usage_keys("dep-b", "openai/gpt-4o-mini", fixed_now());
    assert_eq!(runtime.counters.read(&keys.tpm), None);
}

#[tokio::test]
async fn a_deployment_the_catalog_lacks_counts_nothing() {
    let state = routed_state(TWO_DEPLOYMENTS);
    serve(&state, served("dep-gone", "openai/gpt-4o")).await;
    let runtime = state.token_limits.as_ref().unwrap();
    assert_eq!(runtime.counters.successes_for_minute("dep-gone"), 0);
}

#[tokio::test]
async fn the_success_logger_reads_the_call_details_under_the_router_name() {
    let state = routed_state(TWO_DEPLOYMENTS);
    let successes = RouterSuccesses::of_server(&state).unwrap();
    assert_eq!(successes.callback_name(), SUCCESS_CALLBACK_NAME);
    assert!(successes.reads_call_details());
}

#[tokio::test]
async fn a_limit_only_the_cost_map_holds_turns_usage_tracking_on() {
    let state = routed_state(COST_MAP_LIMITS);
    serve(&state, served("dep-g", "gemini/gemini-2.5-flash")).await;
    let runtime = state.token_limits.as_ref().unwrap();
    assert_eq!(runtime.counters.successes_for_minute("dep-g"), 1);
    let keys = usage_keys("dep-g", "gemini/gemini-2.5-flash", fixed_now());
    assert_eq!(runtime.counters.read(&keys.tpm), Some(12));
    assert_eq!(runtime.counters.read(&keys.rpm), Some(1));
}
