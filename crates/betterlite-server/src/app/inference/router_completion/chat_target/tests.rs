#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::fields::timestamps::{Moment, timestamp_seconds};
use betterlite_logging::logging_failure::FailureReport;
use betterlite_logging::logging_failure::deployment::{
    DeploymentFailureEvent, DeploymentFailureListener,
};
use betterlite_logging::logging_failure::events::map_to_payload;
use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::events::{LoggingEvent, should_run_logging};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::router_observations::logged::request_facts;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::class_name;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::router_completion::RouterCompletion;
use chrono::{DateTime, FixedOffset};
use rstest::rstest;
use serde_json::Number;

use super::{ChatTarget, Leg};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::completion_target::Client;
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::router_calls::slot::chat_calls;
use crate::app::inference::router_completion::inputs::Inputs;
use crate::app::inference::router_completion::tests::{chat_request, install_router, state_from};
use crate::app::inference::router_completion::{
    assemble_with_targets, attempt_exit, proxy_seam, router_completion,
};
use crate::app::inference::user_router::UserRouterSource;
use crate::proxy_logging::failure_ports::tests::record_failures;
use crate::proxy_router::handle::RouterHandle;
use crate::server::chat_setup::entry::RowInputs;
use crate::state::ServerState;

const ANSWER: &str = r#"{"id":"answer","model":"gpt-4o","object":"chat.completion","created":1,"choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}]}"#;
const FAILURE: &str = r#"{"error":{"message":"upstream exploded","type":"server_error"}}"#;

fn config(address: SocketAddr) -> String {
    format!(
        "model_list:\n  - model_name: chat\n    model_info:\n      id: dep-one\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://{address}/v1\n      api_key: startup-key\n      weight: 1\n  - model_name: chat\n    model_info:\n      id: dep-two\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://{address}/v1\n      api_key: startup-key\n      weight: 0\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 0\n  allowed_fails: 0\n"
    )
}

fn installed(address: SocketAddr) -> Arc<ServerState> {
    let environment = BTreeMap::from([
        (String::from("INITIAL_RETRY_DELAY"), String::from("0")),
        (String::from("MAX_RETRY_DELAY"), String::from("0")),
        (String::from("JITTER"), String::from("0")),
    ]);
    let state = state_from(&config(address), &environment);
    assert!(install_router(&state, false));
    state
}

fn target(state: &ServerState) -> ChatTarget {
    let seam = proxy_seam(state).unwrap();
    let exit = attempt_exit(state, &seam).unwrap();
    ChatTarget {
        client: Arc::new(Client::over_calls(state, seam.calls)),
        failure: Arc::new(exit),
        rows: Arc::new(RowInputs::new(
            &state.config,
            state.shared.environment.clone(),
            Arc::clone(&state.executor.model_cost),
            Arc::clone(&state.azure_runtime.composition),
        )),
        leg: Leg::Async,
    }
}

fn answering() -> Serving {
    let headers = [("content-type", "application/json")];
    serve(reply("200 OK", &headers, ANSWER), Duration::ZERO).unwrap()
}

// the kwargs one router attempt hands its target: the pick's model_info and metadata merged into the request
fn attempt(extra: &str) -> RequestMap {
    serde_json::from_str(&format!(
        r#"{{"model":"openai/gpt-4o","messages":[{{"role":"user","content":"hi"}}],"metadata":{{"model_group":"chat","deployment":"openai/gpt-4o"}}{extra}}}"#
    ))
    .unwrap()
}

fn assert_bearer(upstream: Serving, key: &str) {
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(
        head.contains(&format!("authorization: bearer {key}")),
        "{head}"
    );
}

#[tokio::test]
async fn a_config_row_keeps_its_startup_deployment_and_the_one_chat_calls() {
    let upstream = answering();
    let state = installed(upstream.address);
    let chat = target(&state);
    assert!(Arc::ptr_eq(
        &chat.client.calls,
        &state.chat_calls().unwrap()
    ));
    let request = attempt(r#","model_info":{"id":"dep-one"}"#);
    let picked = chat.pick(&request).unwrap();
    let startup = &state.executor.deployments[0];
    assert_eq!(picked.model_id, startup.model_id);
    assert_eq!(picked.endpoint, startup.endpoint);
    // the dispatch runs on the startup executor, whose outbound clients are keyed by the startup deployment's id
    let executor = &chat.client.calls.executor;
    assert!(Arc::ptr_eq(executor, &state.executor));
    assert!(Arc::ptr_eq(
        &executor.client.deployments,
        &state.executor.client.deployments
    ));
    assert!(executor.client.deployments.contains_key(&picked.model_id));
    let outcome = chat.call(request, None).await.unwrap();
    assert!(matches!(outcome, CallOutcome::Response(_)));
    assert_bearer(upstream, "startup-key");
}

#[tokio::test]
async fn the_routers_generated_id_also_names_the_startup_client() {
    let upstream = answering();
    let yaml = format!(
        "model_list:\n  - model_name: chat\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://{}/v1\n      api_key: startup-key\n",
        upstream.address
    );
    let state = state_from(&yaml, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let handle = logging(0.0);
    router
        .acompletion(chat_request(), Some(&handle), None)
        .await
        .unwrap();
    let params = handle.state.lock().unwrap().litellm_params.clone();
    let id = request_facts(&params).deployment_id.unwrap();
    assert_eq!(id, state.executor.deployments[0].model_id);
    assert!(state.executor.client.deployments.contains_key(id));
    assert_bearer(upstream, "startup-key");
}

// the database sync's upsert publishes its next catalog under the live router's lock; its HandleRouter sits above this crate
pub(crate) fn upsert(handle: &RouterHandle, spec: DeploymentSpec) {
    let router = handle.get().unwrap();
    let mut catalog = (*router.catalog_snapshot()).clone();
    catalog.index_patterns(&spec).unwrap();
    catalog.model_names.insert(spec.model_name.clone());
    catalog.push(spec);
    *router.catalog.write().unwrap() = Arc::new(catalog);
}

#[tokio::test]
async fn a_new_router_row_keeps_its_xai_oauth_flag() {
    let state = installed(SocketAddr::from(([127, 0, 0, 1], 1)));
    let request = serde_json::from_str(
        r#"{"model":"xai/grok-4","model_info":{"id":"dep-new"},"use_xai_oauth":true}"#,
    )
    .unwrap();
    assert!(target(&state).pick(&request).unwrap().use_xai_oauth);
}

#[tokio::test]
async fn a_row_the_router_gained_after_startup_is_called() {
    let upstream = answering();
    let state = installed(upstream.address);
    let router = router_completion(&state).unwrap().completion;
    let litellm_params = format!(
        r#"{{"model":"openai/gpt-4o","api_base":"http://{}/v1","api_key":"row-key"}}"#,
        upstream.address
    );
    upsert(
        &state.shared.router,
        DeploymentSpec {
            model_name: String::from("fresh"),
            litellm_params: serde_json::from_str(&litellm_params).unwrap(),
            model_info: serde_json::from_str(r#"{"id":"dep-new"}"#).unwrap(),
            extra: JsonObject::new(),
        },
    );
    let request: RequestMap =
        serde_json::from_str(r#"{"model":"fresh","messages":[{"role":"user","content":"hi"}]}"#)
            .unwrap();
    router.acompletion(request, None, None).await.unwrap();
    assert_bearer(upstream, "row-key");
}

#[derive(Default)]
struct Exceptions(Mutex<Vec<ExceptionFacts>>);

#[async_trait]
impl DeploymentFailureListener for Exceptions {
    async fn deployment_failed(&self, event: &DeploymentFailureEvent<'_>) {
        self.0.lock().unwrap().push(event.exception.clone());
    }
}

fn observed(state: &Arc<ServerState>, exceptions: &Arc<Exceptions>) -> RouterCompletion {
    let mut chat = target(state);
    let exit = Arc::get_mut(&mut chat.failure).unwrap();
    let runtime = Arc::get_mut(&mut exit.runtime).unwrap();
    runtime.listeners.push(Arc::<Exceptions>::clone(exceptions));
    let leg: Arc<dyn CallTarget> = Arc::new(chat);
    let seam = proxy_seam(state).unwrap();
    assemble_with_targets(state, &seam, Arc::clone(&leg), leg)
        .unwrap()
        .assembled
        .completion
}

fn failed_payload(state: &LoggingState) -> StandardLoggingPayload {
    let Some(Json::Object(payload)) = state.model_call_details.get("standard_logging_object")
    else {
        panic!("the failed attempt should leave its payload on this request");
    };
    map_to_payload(payload).unwrap()
}

#[tokio::test]
async fn provider_headers_of_a_failed_attempt_stay_on_the_router_error() {
    let headers = [
        ("content-type", "application/json"),
        ("x-request-id", "req-7"),
        ("retry-after", "2"),
    ];
    let failure = reply("500 Internal Server Error", &headers, FAILURE);
    let upstream = serve(failure, Duration::ZERO).unwrap();
    let state = installed(upstream.address);
    let exceptions = Arc::new(Exceptions::default());
    let router = observed(&state, &exceptions);
    let handle = logging(0.0);
    let error = router
        .acompletion(chat_request(), Some(&handle), None)
        .await
        .err()
        .expect("the upstream answers 500");
    let kept = error.response_headers.expect("the provider's headers");
    assert_eq!(kept.get("x-request-id"), Some("req-7"));
    assert_eq!(kept.get("retry-after"), Some("2"));
    let events = exceptions.0.lock().unwrap();
    assert_eq!(events.len(), 1);
    let logged = &events[0];
    assert_eq!(logged.status_code, Some(500));
    assert_eq!(logged.class_name, class_name(&error.class));
    assert_eq!(logged.litellm_response_headers.as_ref(), Some(&kept.0));
    drop(events);
    let failed = failed_payload(&handle.state.lock().unwrap());
    let details = failed.error_information.unwrap();
    assert_eq!(
        details.error_provider_request_id.flatten().as_deref(),
        Some("req-7")
    );
    assert_bearer(upstream, "startup-key");
}

fn assert_retry_log(
    handle: &LoggingHandle,
    before: DateTime<FixedOffset>,
    after: DateTime<FixedOffset>,
) {
    let state = handle.state.lock().unwrap();
    assert!(!should_run_logging(&state, LoggingEvent::SyncFailure));
    assert!(!should_run_logging(&state, LoggingEvent::AsyncFailure));
    let failed = failed_payload(&state);
    assert_eq!(failed.model_id.as_deref(), Some("dep-one"));
    assert_eq!(failed.model_group.as_deref(), Some("chat"));
    assert!(failed.start_time >= timestamp_seconds(&Moment::DateTime(before)));
    assert!(failed.end_time >= failed.start_time);
    assert!(failed.end_time <= timestamp_seconds(&Moment::DateTime(after)));
    let current = request_facts(&state.litellm_params);
    assert_eq!(current.deployment_id, Some("dep-two"));
    assert_eq!(current.deployment_name, "openai/gpt-4o-mini");
    assert_eq!(current.model_group, Some("chat"));
}

#[rstest]
#[case::success("200 OK", ANSWER)]
#[case::another_failure("500 Internal Server Error", FAILURE)]
#[tokio::test]
async fn retry_logs_only_the_first_failed_deployment(#[case] status: &str, #[case] body: &str) {
    let headers = [("content-type", "application/json")];
    let upstream = serve_each(vec![
        reply("500 Internal Server Error", &headers, FAILURE),
        reply(status, &headers, body),
    ])
    .unwrap();
    let state = installed(upstream.address);
    let seen = record_failures(&state);
    let router = router_completion(&state).unwrap().completion;
    let handle = logging(0.0);
    let mut request = chat_request();
    request.insert("num_retries".to_owned(), Json::Number(Number::from(1_i64)));
    let before = router.parts.clock.now();
    let answer = router.acompletion(request, Some(&handle), None).await;
    let after = router.parts.clock.now();
    if status == "200 OK" {
        answer.unwrap();
    } else {
        assert!(answer.is_err());
    }
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.len(), 2);
    let first: RequestMap = serde_json::from_str(&sent[0].body).unwrap();
    let second: RequestMap = serde_json::from_str(&sent[1].body).unwrap();
    assert_eq!(first.get("model"), Some(&Json::Text("gpt-4o".to_owned())));
    assert_eq!(
        second.get("model"),
        Some(&Json::Text("gpt-4o-mini".to_owned()))
    );
    assert_eq!(seen.call_ids(), vec![Some("state-call".to_owned())]);
    assert_retry_log(&handle, before, after);
}

#[tokio::test]
async fn user_failure_does_not_cool_a_proxy_row_with_the_same_id() {
    let headers = [("content-type", "application/json")];
    let limited = serve(
        reply("500 Internal Server Error", &headers, FAILURE),
        Duration::ZERO,
    )
    .unwrap();
    let users = UserRouterSource {
        state: installed(limited.address),
    };
    let config = format!(
        r#"{{"model_list":[{{"model_name":"chat","model_info":{{"id":"dep-one"}},"litellm_params":{{"model":"openai/gpt-4o","api_base":"http://{}/v1","api_key":"user-key"}}}}],"num_retries":0,"allowed_fails":0}}"#,
        limited.address
    );
    let user = users
        .build(serde_json::from_str(&config).unwrap())
        .await
        .unwrap();
    let handle = logging(0.0);
    let failed = user
        .calls
        .completion
        .acompletion(chat_request(), Some(&handle), None)
        .await;
    let Err(error) = failed else {
        panic!("the user deployment answered 500");
    };
    assert_eq!(error.class.metadata().status_code, 500);
    assert_bearer(limited, "user-key");
    assert!(!should_run_logging(
        &handle.state.lock().unwrap(),
        LoggingEvent::AsyncFailure
    ));
    let proxy = users.state.token_limits.as_ref().unwrap();
    assert_eq!(proxy.counters.failures_for_minute("dep-one"), 0);
    let ids = [String::from("dep-one")];
    assert!(proxy.cooldowns.local_cooling_ids(&ids).unwrap().is_empty());
}

#[tokio::test]
async fn blocking_failure_leaves_the_route_nothing_to_log() {
    let upstream = serve(
        reply(
            "500 Internal Server Error",
            &[("content-type", "application/json")],
            FAILURE,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let state = installed(upstream.address);
    let seen = record_failures(&state);
    let router = router_completion(&state).unwrap().completion;
    let handle = logging(0.0);
    let request = attempt(r#","model_info":{"id":"dep-one"}"#);
    let leg = &router.parts.sync_target;
    assert_eq!(leg.name(), "completion");
    let error = leg.call(request, Some(&handle)).await.unwrap_err();
    assert_eq!(error.class.metadata().status_code, 500);
    assert_eq!(seen.call_ids(), vec![Some("state-call".to_owned())]);
    let route = FailureExit::for_server(&state).unwrap();
    let repeated = FailureReport {
        exception: Arc::new(failure_facts("Exception", "outer error".to_owned(), None)),
        traceback: String::new(),
        start_time: None,
        end_time: None,
    };
    route.log_call(&handle.state, repeated).await;
    assert_eq!(seen.call_ids(), vec![Some("state-call".to_owned())]);
    assert_bearer(upstream, "startup-key");
}

#[tokio::test]
async fn a_streaming_request_keeps_the_failure_handlers_available() {
    let state = installed(SocketAddr::from(([127, 0, 0, 1], 1)));
    let seen = record_failures(&state);
    let chat = target(&state);
    let handle = logging(0.0);
    handle.state.lock().unwrap().stream = Some(true);
    let request = attempt(r#","model_info":{"id":"unknown"},"api_base":"invalid","stream":true"#);
    chat.call(request.clone(), Some(&handle)).await.unwrap_err();
    chat.retry(request, Some(&handle)).await.unwrap_err();
    let id = Some("state-call".to_owned());
    assert_eq!(seen.call_ids(), vec![id.clone(), id]);
    let state_log = handle.state.lock().unwrap();
    assert!(should_run_logging(&state_log, LoggingEvent::SyncFailure));
    assert!(should_run_logging(&state_log, LoggingEvent::AsyncFailure));
}

#[tokio::test]
async fn failure_without_a_handle_returns_the_error_without_logging() {
    let upstream = serve(
        reply(
            "500 Internal Server Error",
            &[("content-type", "application/json")],
            FAILURE,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let state = installed(upstream.address);
    let seen = record_failures(&state);
    let router = router_completion(&state).unwrap().completion;
    let Err(error) = router.acompletion(chat_request(), None, None).await else {
        panic!("the provider failed");
    };
    assert_eq!(error.class.metadata().status_code, 500);
    assert!(error.response_headers.is_some());
    assert!(seen.call_ids().is_empty());
    assert_bearer(upstream, "startup-key");
}

#[rstest]
#[case::absent("")]
#[case::empty(r#","model_info":{}"#)]
#[case::null_id(r#","model_info":{"id":null}"#)]
#[tokio::test]
async fn a_request_without_model_info_resolves_from_its_own_model_and_credentials(
    #[case] extra: &str,
) {
    let upstream = answering();
    let state = installed(upstream.address);
    let request: RequestMap = serde_json::from_str(&format!(
        r#"{{"model":"openai/gpt-4o","messages":[{{"role":"user","content":"hi"}}],"api_base":"http://{}/v1","api_key":"direct-key"{extra}}}"#,
        upstream.address
    ))
    .unwrap();
    let picked = target(&state).pick(&request).unwrap();
    assert_eq!(picked.model_group, "openai/gpt-4o");
    // B5656 keys the one-deployment dispatch by the SDK's resolved name when no model_info names the row
    assert_eq!(picked.model_id, "gpt-4o");
    let outcome = target(&state).call(request, None).await.unwrap();
    assert!(matches!(outcome, CallOutcome::Response(_)));
    assert_bearer(upstream, "direct-key");
}

#[tokio::test]
async fn an_unresolvable_provider_logs_the_rows_bad_request() {
    let state = installed(SocketAddr::from(([127, 0, 0, 1], 1)));
    let seen = record_failures(&state);
    let handle = logging(0.0);
    let request = serde_json::from_str(
        r#"{"model":"nope-xyz","model_info":{"id":"unknown"},"messages":[{"role":"user","content":"hi"}]}"#,
    )
    .unwrap();
    let error = target(&state)
        .call(request, Some(&handle))
        .await
        .unwrap_err();
    assert_eq!(class_name(&error.class), "BadRequestError");
    assert_eq!(error.class.metadata().status_code, 400);
    assert!(error.response_headers.is_none());
    assert_eq!(seen.call_ids(), vec![Some("state-call".to_owned())]);
    let current = handle.state.lock().unwrap();
    assert_eq!(
        request_facts(&current.litellm_params).deployment_id,
        Some("unknown")
    );
}

#[tokio::test]
async fn a_bad_live_base_returns_the_deployment_error_for_the_group() {
    let state = installed(SocketAddr::from(([127, 0, 0, 1], 1)));
    let request = attempt(r#","model_info":{"id":"unknown"},"api_base":"invalid""#);
    let error = target(&state).call(request, None).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "model_list entry chat has an api_base that is not a URL: relative URL without a base"
    );
    assert!(error.response_headers.is_none());
}

#[tokio::test]
async fn the_handle_state_holds_the_picked_deployment_after_the_call() {
    let upstream = answering();
    let state = installed(upstream.address);
    let handle = logging(0.0);
    let request = attempt(r#","model_info":{"id":"dep-one"}"#);
    target(&state).call(request, Some(&handle)).await.unwrap();
    let written = handle.state.lock().unwrap().litellm_params.clone();
    let info: Json = serde_json::from_str(r#"{"id":"dep-one"}"#).unwrap();
    assert_eq!(written.get("model_info"), Some(&info));
    let Some(Json::Object(metadata)) = written.get("metadata") else {
        panic!("the attempt's metadata is on the state");
    };
    assert_eq!(
        metadata.get("model_group"),
        Some(&Json::Text(String::from("chat")))
    );
    assert_bearer(upstream, "startup-key");
}

#[tokio::test]
async fn the_attempt_keeps_the_routers_alternate_metadata_and_api_base() {
    let upstream = answering();
    let state = installed(upstream.address);
    let chat = target(&state);
    let handle = logging(0.0);
    let request: RequestMap = serde_json::from_str(&format!(
        r#"{{"model":"openai/gpt-4o","messages":[{{"role":"user","content":"hi"}}],"api_base":"http://{}/v1","api_key":"live-key","model_info":{{"id":"live"}},"litellm_metadata":{{"model_group":"mapped","deployment":"openai/gpt-4o","model_group_alias":"alias","api_base":"http://{}/v1"}}}}"#,
        upstream.address, upstream.address
    )).unwrap();
    assert_eq!(chat.pick(&request).unwrap().model_group, "mapped");
    let expected = request.get("litellm_metadata").cloned().unwrap();
    let base = request.get("api_base").cloned().unwrap();
    chat.call(request, Some(&handle)).await.unwrap();
    let written = handle.state.lock().unwrap().litellm_params.clone();
    assert_eq!(written.get("litellm_metadata"), Some(&expected));
    assert_eq!(written.get("metadata"), Some(&expected));
    assert_eq!(written.get("api_base"), Some(&base));
    assert!(!written.contains_key("api_key"));
    assert_bearer(upstream, "live-key");
}

#[tokio::test]
async fn acompletion_through_the_assembled_router_reaches_the_mock() {
    let upstream = answering();
    let state = installed(upstream.address);
    let router = router_completion(&state).unwrap().completion;
    let request: RequestMap =
        serde_json::from_str(r#"{"model":"chat","messages":[{"role":"user","content":"hi"}]}"#)
            .unwrap();
    router.acompletion(request, None, None).await.unwrap();
    assert_bearer(upstream, "startup-key");
}

#[tokio::test]
async fn the_metadata_step_counts_with_the_slot_chat_calls_counter() {
    let state = installed(SocketAddr::from(([127, 0, 0, 1], 1)));
    let inputs = Inputs::load(&state, &proxy_seam(&state).unwrap()).unwrap();
    let calls = chat_calls(&state).unwrap();
    assert!(Arc::ptr_eq(&inputs.counter, &calls.counter));
}
