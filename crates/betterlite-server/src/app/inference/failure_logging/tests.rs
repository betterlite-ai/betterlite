#![cfg(test)]

use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::cost::recording::PortFailure;
use betterlite_logging::logging_failure::FailureReport;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::updates::{CallUpdate, update_environment_variables};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::Utc;
use indexmap::IndexMap;
use rust_decimal::Decimal;

use super::{FailureExit, HookStep, hook_step};
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::management_effects::wrapper::default_management_auth;
use crate::pass_through_logging::response_costing::{ResponseCostRequest, ResponseCostService};
use crate::proxy_logging::failure_ports::factory::StateLoggingFactory;
use crate::proxy_logging::failure_ports::runtime::failure_runtime;
use crate::proxy_logging::failure_ports::tests::record_failures;
use crate::proxy_logging::testing::{TestProxyLogging, proxy_logging};
use crate::routes::tests::{empty_config, state_for};
use crate::routing::cooldown_policy::tests::listener::{
    STAMPED, TWO_DEPLOYMENTS, object, routed_state,
};
use crate::sse_data_generator::types::{FailureKind, FailureParam, FailureType, StreamFailure};
use crate::state::ServerState;

pub(crate) const CALL_ID: &str = "call-failed";
const ROUTE: &str = "/v1/chat/completions";

// the exit over the test server's one registry, with recording hooks in place of the proxy's
pub(crate) fn exit(server: &ServerState, test: &TestProxyLogging) -> FailureExit {
    FailureExit {
        runtime: Arc::new(failure_runtime(server).unwrap()),
        proxy_logging: Arc::clone(&test.logging),
        costs: None,
    }
}

// the pre-call's logging object, as function_setup builds it for the request, with the litellm_params the router stamped on it
pub(crate) fn request_state(exit: &FailureExit, stamped: &str) -> Arc<Mutex<LoggingState>> {
    let factory = StateLoggingFactory {
        runtime: Arc::clone(&exit.runtime),
    };
    let mut state = factory
        .logging_state("acompletion", CALL_ID, &JsonMap::new())
        .unwrap();
    update_environment_variables(&mut state, &object(stamped), CallUpdate::default()).unwrap();
    Arc::new(Mutex::new(state))
}

fn report(class: &str, status: u16) -> FailureReport {
    FailureReport {
        exception: Arc::new(failure_facts(class, "boom".to_owned(), Some(status))),
        traceback: String::new(),
        start_time: None,
        end_time: None,
    }
}

#[tokio::test]
async fn failure_log_call_step_logs_once_on_the_requests_state() {
    let server = state_for(&empty_config());
    let seen = record_failures(&server);
    let test = proxy_logging().unwrap();
    let exit = exit(&server, &test);
    let state = request_state(&exit, "{}");
    exit.log_call(&state, report("InternalServerError", 500))
        .await;
    exit.log_call(&state, report("InternalServerError", 500))
        .await;
    assert_eq!(seen.call_ids(), vec![Some(CALL_ID.to_owned())]);
}

#[tokio::test]
async fn failure_log_call_step_unbinds_the_budget_reservation() {
    let server = state_for(&empty_config());
    let test = proxy_logging().unwrap();
    let exit = exit(&server, &test);
    let state = request_state(&exit, "{}");
    let reservation = IndexMap::from([("callback_bound".to_owned(), Json::Bool(true))]);
    let metadata = IndexMap::from([(
        "user_api_key_budget_reservation".to_owned(),
        Json::Object(reservation),
    )]);
    state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .litellm_params
        .insert("metadata".to_owned(), Json::Object(metadata));
    exit.log_call(&state, report("InternalServerError", 500))
        .await;
    let locked = state.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(Json::Object(stamped)) = locked.litellm_params.get("metadata") else {
        panic!("the metadata bucket should stay an object");
    };
    let Some(Json::Object(bound)) = stamped.get("user_api_key_budget_reservation") else {
        panic!("the reservation should stay an object");
    };
    assert_eq!(bound.get("callback_bound"), Some(&Json::Bool(false)));
}

#[tokio::test]
async fn failure_log_hook_step_hands_the_hook_the_requests_state() {
    let server = state_for(&empty_config());
    let seen = record_failures(&server);
    let test = proxy_logging().unwrap();
    let exit = exit(&server, &test);
    let state = request_state(&exit, "{}");
    let key = default_management_auth(None).unwrap();
    let error = ProxyHookError::Other("boom".to_owned());
    let data = JsonMap::new();
    let step = HookStep {
        data: &data,
        error: &error,
        key: &key,
        route: Some(ROUTE),
    };
    let logging = Some(exit.logging(&state));
    assert_eq!(hook_step(&exit.proxy_logging, step, logging).await, None);
    assert_eq!(test.hooks.calls().failures, 1);
    let handed = test.hooks.failure_logging();
    assert_eq!(handed.len(), 1);
    // the proxy-only branch logs on what the hook was handed, so the failure carries the request's call id
    handed[0].async_failure_handler(&error, "").await;
    assert_eq!(seen.call_ids(), vec![Some(CALL_ID.to_owned())]);
}

#[tokio::test]
async fn failure_log_hook_step_answers_the_callbacks_replacement() {
    let server = state_for(&empty_config());
    let test = proxy_logging().unwrap();
    let replacement = HttpException {
        status: 418,
        detail: "a callback replaced the error".to_owned(),
    };
    test.hooks.set_failure(Some(replacement.clone()));
    let exit = exit(&server, &test);
    let state = request_state(&exit, "{}");
    let key = default_management_auth(None).unwrap();
    let error = ProxyHookError::Other("boom".to_owned());
    let data = JsonMap::new();
    let step = HookStep {
        data: &data,
        error: &error,
        key: &key,
        route: Some(ROUTE),
    };
    let logging = Some(exit.logging(&state));
    let answered = hook_step(&exit.proxy_logging, step, logging).await;
    assert_eq!(answered, Some(replacement));
}

// the proxy's cost service as one fixed price, so the step's recorded cost is known
struct FixedCost;

impl ResponseCostService for FixedCost {
    fn completion_cost(&self, _request: &ResponseCostRequest<'_>) -> Result<Decimal, PortFailure> {
        Ok(Decimal::new(75, 2))
    }
}

#[tokio::test]
async fn failure_log_stream_step_writes_the_partial_usage_and_its_cost() {
    let server = state_for(&empty_config());
    let seen = record_failures(&server);
    let test = proxy_logging().unwrap();
    let mut exit = exit(&server, &test);
    exit.costs = Some(Arc::new(FixedCost));
    let state = request_state(&exit, "{}");
    let wire: JsonValue = serde_json::from_str(
        r#"{"usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}}"#,
    )
    .unwrap();
    let partial: Json = serde_json::from_value(wire).unwrap();
    let failure = StreamFailure {
        message: "boom".to_owned(),
        error_type: FailureType::Null,
        param: FailureParam::Null,
        status_code: Some(500),
        code: None,
        body: None,
        kind: FailureKind::Other,
    };
    let failed_at = Utc::now().fixed_offset();
    exit.log_stream(&state, Some(&partial), &failure, failed_at)
        .await;
    let locked = state.lock().unwrap_or_else(PoisonError::into_inner);
    let details = serde_json::to_value(&locked.model_call_details).unwrap();
    drop(locked);
    assert_eq!(details["combined_usage_object"]["total_tokens"], 5_i64);
    assert_eq!(details["response_cost"].to_string(), "0.75");
    // the failure the call step logs carries the partial usage
    assert_eq!(seen.total_tokens(), vec![5_i64]);
}

#[tokio::test]
async fn failure_log_call_step_cools_the_picked_deployment_through_the_routers_listener() {
    let server = routed_state(TWO_DEPLOYMENTS);
    let exit = FailureExit::for_server(&server).unwrap();
    let state = request_state(&exit, STAMPED);
    exit.log_call(&state, report("RateLimitError", 429)).await;
    let runtime = server.token_limits.as_ref().unwrap();
    assert_eq!(runtime.counters.failures_for_minute("dep-a"), 1);
    let group = ["dep-a".to_owned(), "dep-b".to_owned()];
    assert_eq!(
        runtime.cooldowns.local_cooling_ids(&group).unwrap(),
        vec!["dep-a".to_owned()]
    );
}

#[tokio::test]
async fn failure_log_proxy_only_failure_reaches_the_routers_listener() {
    let server = routed_state(TWO_DEPLOYMENTS);
    let exit = FailureExit::for_server(&server).unwrap();
    let state = request_state(&exit, STAMPED);
    let error = ProxyHookError::Http {
        status: 429,
        detail: "slow down".to_owned(),
    };
    // _handle_logging_proxy_only_error runs the async failure handler, so the router's failure callbacks run too
    exit.logging(&state).async_failure_handler(&error, "").await;
    let runtime = server.token_limits.as_ref().unwrap();
    assert_eq!(runtime.counters.failures_for_minute("dep-a"), 1);
}
