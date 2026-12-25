#![cfg(test)]

use std::sync::{Arc, Mutex, PoisonError};

use betterlite_logging::logging_failure::FailureReport;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;

use super::{FailureExit, HookStep};
use crate::failure_hook::ports::FailureLogging as _;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::management_effects::wrapper::default_management_auth;
use crate::proxy_logging::failure_ports::factory::StateLoggingFactory;
use crate::proxy_logging::failure_ports::runtime::failure_runtime;
use crate::proxy_logging::failure_ports::tests::record_failures;
use crate::proxy_logging::testing::{TestProxyLogging, proxy_logging};
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

const CALL_ID: &str = "call-failed";
const ROUTE: &str = "/v1/chat/completions";

// the exit over the test server's one registry, with recording hooks in place of the proxy's
fn exit(server: &ServerState, test: &TestProxyLogging) -> FailureExit {
    FailureExit {
        runtime: Arc::new(failure_runtime(server).unwrap()),
        listeners: Arc::new(Vec::new()),
        proxy_logging: Arc::clone(&test.logging),
    }
}

// the pre-call's logging object, as function_setup builds it for the request
fn request_state(exit: &FailureExit) -> Arc<Mutex<LoggingState>> {
    let factory = StateLoggingFactory {
        runtime: Arc::clone(&exit.runtime),
    };
    let state = factory
        .logging_state("acompletion", CALL_ID, &JsonMap::new())
        .unwrap();
    Arc::new(Mutex::new(state))
}

fn report() -> FailureReport {
    FailureReport {
        exception: Arc::new(failure_facts(
            "InternalServerError",
            "boom".to_owned(),
            Some(500),
        )),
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
    let state = request_state(&exit);
    exit.log_call(&state, report()).await;
    exit.log_call(&state, report()).await;
    assert_eq!(seen.call_ids(), vec![Some(CALL_ID.to_owned())]);
}

#[tokio::test]
async fn failure_log_call_step_unbinds_the_budget_reservation() {
    let server = state_for(&empty_config());
    let test = proxy_logging().unwrap();
    let exit = exit(&server, &test);
    let state = request_state(&exit);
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
    exit.log_call(&state, report()).await;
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
    let state = request_state(&exit);
    let key = default_management_auth(None).unwrap();
    let error = ProxyHookError::Other("boom".to_owned());
    let data = JsonMap::new();
    let step = HookStep {
        data: &data,
        error: &error,
        key: &key,
        route: Some(ROUTE),
    };
    assert_eq!(exit.hook(step, &state).await, None);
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
    let state = request_state(&exit);
    let key = default_management_auth(None).unwrap();
    let error = ProxyHookError::Other("boom".to_owned());
    let data = JsonMap::new();
    let step = HookStep {
        data: &data,
        error: &error,
        key: &key,
        route: Some(ROUTE),
    };
    assert_eq!(exit.hook(step, &state).await, Some(replacement));
}
