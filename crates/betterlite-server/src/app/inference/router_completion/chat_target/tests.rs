#![cfg(test)]

mod attempts;
mod deadlines;
mod identities;
mod overrides;
mod provenance;
mod provider_rows;
mod selection;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::app::inference::router_completion::identity::catalog::installed_rows;
use crate::app::inference::router_completion::identity::{startup_ids, startup_row};
use crate::routing::router_core::strategy_state::loggers::SelectorLoggers;
use crate::routing::router_core::strategy_state::loggers::least_busy::InputHooks;
use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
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
use betterlite_logging::registry::Registration;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::Provider;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_identity::stable_id::{generate_model_id, generated_ids};
use betterlite_router::least_busy::identity::request_count_key;
use betterlite_router::router_observations::logged::request_facts;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router_ports::completion_ports::compaction::summary::RouterSummary;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::class_name;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::types::AsyncAnswer;
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use rstest::rstest;
use serde_json::Number;

use super::{ChatTarget, Leg, LoggedTarget};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::completion_target::Client;
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::router_calls::slot::chat_calls;
use crate::app::inference::router_completion::assemble::parts;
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
const LIMITED: &str = r#"{"error":{"message":"Rate limit reached","type":"rate_limit_error"}}"#;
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

fn target(state: &ServerState) -> LoggedTarget {
    let seam = proxy_seam(state).unwrap();
    let exit = attempt_exit(state, &seam).unwrap();
    LoggedTarget {
        input: Arc::new(InputHooks {
            registry: Arc::clone(&state.shared.callbacks),
            least_busy: None,
        }),
        failure: Arc::new(exit),
        picker: ChatTarget {
            client: Arc::new(Client::over_calls(state, seam.calls)),
            rows: Arc::new(RowInputs::new(
                &state.config,
                state.shared.environment.clone(),
                Arc::clone(&state.executor.model_cost),
                Arc::clone(&state.azure_runtime.composition),
            )),
            leg: Leg::Async,
        },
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
        &chat.picker.client.calls,
        &state.chat_calls().unwrap()
    ));
    let request = attempt(r#","model_info":{"id":"dep-one"}"#);
    let picked = chat.picker.pick(&request).unwrap();
    let startup = &state.executor.deployments[0];
    assert_eq!(picked.model_id, startup.model_id);
    assert_eq!(picked.endpoint, startup.endpoint);
    // the dispatch runs on the startup executor, whose outbound clients are keyed by the startup deployment's id
    let executor = &chat.picker.client.calls.executor;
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
        "model_list:\n  - model_name: chat\n    litellm_params:\n      model: openai/gpt-4o\n      ssl_verify: false\n      api_base: http://{}/v1\n      api_key: startup-key\n",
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

#[tokio::test]
async fn typed_router_id_selects_the_startup_row_in_file_order() {
    let yaml = "model_list:\n  - model_name: chat\n    litellm_params: {model: openai/gpt-4o, api_key: k, ssl_verify: false}\n";
    let state = state_from(yaml, &BTreeMap::new());
    assert!(install_router(&state, false));
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let params =
        serde_json::from_str(r#"{"model":"openai/gpt-4o","api_key":"k","ssl_verify":false}"#)
            .unwrap();
    let id = generate_model_id("chat", &params);
    let startup = &state.executor.deployments[0];
    assert_eq!(catalog.models[0].id(), Some(id.as_str()));
    assert_eq!(id, startup.model_id);
    let request = attempt(&format!(r#","model_info":{{"id":"{id}"}}"#));
    let picked = target(&state).picker.pick(&request).unwrap();
    assert_eq!(picked.model_id, startup.model_id);
    assert!(state.executor.client.deployments.contains_key(&id));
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
    assert!(target(&state).picker.pick(&request).unwrap().use_xai_oauth);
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

fn provider_error(status: &str, body: &str) -> Serving {
    let headers = [("content-type", "application/json")];
    serve(reply(status, &headers, body), Duration::ZERO).unwrap()
}

#[tokio::test]
async fn user_failure_does_not_cool_a_proxy_row_with_the_same_id() {
    let limited = provider_error("500 Internal Server Error", FAILURE);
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
    let upstream = provider_error("500 Internal Server Error", FAILURE);
    let state = installed(upstream.address);
    let delivered = delivery(&state);
    let seen = record_failures(&state);
    let router = router_completion(&state).unwrap().completion;
    let handle = logging(0.0);
    let request = attempt(r#","model_info":{"id":"dep-one"},"litellm_trace_id":"caller-trace""#);
    let leg = &router.parts.sync_target;
    assert_eq!(leg.name(), "completion");
    let earlier = attempt(
        r#","model_info":{"id":"dep-one"},"mock_response":"ok","litellm_session_id":"earlier""#,
    );
    leg.call(earlier, Some(&handle)).await.unwrap();
    let params = handle.state.lock().unwrap().litellm_params.clone();
    let session = Json::Text("earlier".to_owned());
    assert_eq!(params.get("litellm_session_id"), Some(&session));
    assert_eq!(params.get("litellm_trace_id"), Some(&Json::Null));
    let error = leg.call(request, Some(&handle)).await.unwrap_err();
    assert_eq!(error.class.metadata().status_code, 500);
    let updated = handle.state.lock().unwrap().litellm_params.clone();
    assert_eq!(updated.get("litellm_session_id"), Some(&Json::Null));
    assert_eq!(delivered.sync.lock().unwrap().len(), 1);
    assert_eq!(
        delivered.asynchronous.lock().unwrap()[0].payload.trace_id,
        "caller-trace"
    );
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
    let upstream = provider_error("500 Internal Server Error", FAILURE);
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
#[case::null(r#","model_info":null"#)]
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
    let picked = target(&state).picker.pick(&request).unwrap();
    assert_eq!(picked.model_group, "openai/gpt-4o");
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
    let chat = target(&state);
    let error = chat.call(request, Some(&handle)).await.unwrap_err();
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
async fn no_log_also_applies_before_provider_resolution() {
    let state = installed(SocketAddr::from(([127, 0, 0, 1], 1)));
    let seen = delivery(&state);
    let handle = logging(0.0);
    let request = attempt(
        r#","model_info":{"id":"unknown"},"api_base":"invalid?key=hidden1234","litellm_metadata":{"api_base":"invalid?key=hidden5678"},"no-log":true"#,
    );
    let chat = target(&state);
    chat.call(request, Some(&handle)).await.unwrap_err();
    assert!(seen.sync.lock().unwrap().is_empty());
    assert!(seen.asynchronous.lock().unwrap().is_empty());
    let current = handle.state.lock().unwrap();
    let params = &current.litellm_params;
    let masked = Json::Text("invalid?key=*****".to_owned());
    assert_eq!(params.get("api_base"), Some(&masked));
    let Some(Json::Object(routed)) = params.get("litellm_metadata") else {
        panic!("missing litellm_metadata");
    };
    assert_eq!(routed.get("api_base"), Some(&masked));
    assert!(
        !serde_json::to_string(params)
            .unwrap()
            .contains("key=hidden")
    );
    assert_eq!(params.get("no-log"), Some(&Json::Bool(true)));
    assert_eq!(params.get("acompletion"), Some(&Json::Bool(true)));
    assert!(!should_run_logging(&current, LoggingEvent::AsyncFailure));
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

// only an attempt with a logging handle reaches the outcome hooks that release a least-busy count, so a handle-less one counts nothing
#[rstest]
#[case::with_handle(true, Some(1_i64))]
#[case::without_handle(false, None)]
#[tokio::test]
async fn a_least_busy_pre_call_counts_only_an_attempt_with_a_logging_handle(
    #[case] with_handle: bool,
    #[case] expected: Option<i64>,
) {
    let upstream = answering();
    let state = installed(upstream.address);
    let hooks = InputHooks::of_server(&state);
    let in_flight = hooks.least_busy.as_ref().map(Arc::clone).unwrap();
    let loggers = SelectorLoggers {
        least_busy: Some(Arc::clone(&in_flight)),
        latency: None,
        usage: None,
        usage_v2: None,
        cost: None,
        order: vec![RoutingStrategy::LeastBusy],
    };
    loggers.register(&mut state.shared.callbacks.write().unwrap());
    let mut chat = target(&state);
    chat.input = Arc::new(hooks);
    let handle = logging(0.0);
    let request = attempt(r#","model_info":{"id":"dep-one"}"#);
    chat.call(request, with_handle.then_some(&handle))
        .await
        .unwrap();
    let key = request_count_key("chat", "dep-one").unwrap();
    let counts = in_flight.service.local_count_values(&[key]).unwrap();
    assert_eq!(counts, vec![expected]);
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
    assert_eq!(chat.picker.pick(&request).unwrap().model_group, "mapped");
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
    let seam = proxy_seam(&state).unwrap();
    let leg: Arc<dyn CallTarget> = Arc::new(target(&state));
    let summary = Arc::new(RouterSummary::default());
    let (built, _services) = parts(&state, &seam, Arc::clone(&leg), leg, &summary).unwrap();
    let calls = chat_calls(&state).unwrap();
    // Drop just the assembled metadata port, leaving every other counter owner alive.
    let owners = Arc::strong_count(&calls.counter);
    drop(built.metadata);
    assert_eq!(
        owners.checked_sub(1),
        Some(Arc::strong_count(&calls.counter))
    );
}

#[derive(Default)]
pub(crate) struct Delivery {
    pub(crate) sync: Mutex<Vec<String>>,
    pub(crate) asynchronous: Mutex<Vec<Arc<LoggerEvent>>>,
}

#[async_trait]
impl CallbackLogger for Delivery {
    fn callback_name(&self) -> &'static str {
        "external"
    }

    fn log_failure_event(&self, event: &LoggerEvent) -> Result<(), LoggerError> {
        self.sync
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event.payload.model.clone());
        Ok(())
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.asynchronous
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
        Ok(())
    }
}

pub(crate) fn delivery(state: &ServerState) -> Arc<Delivery> {
    let capture = Arc::new(Delivery::default());
    let sink: Arc<dyn CallbackLogger> = Arc::<Delivery>::clone(&capture);
    let registration = state.shared.callbacks.write().unwrap().register(
        CallbackIdentity {
            class_name: "Delivery".to_owned(),
            attributes: IndexMap::new(),
        },
        CallbackSink::Logger(sink),
        CallbackList::Failure,
    );
    assert_eq!(registration, Registration::Registered);
    capture
}

struct PreparedFailure;

#[async_trait]
impl DeploymentFailureListener for PreparedFailure {
    async fn deployment_failed(&self, event: &DeploymentFailureEvent<'_>) {
        assert_eq!(event.state.model, "gpt-4o");
        assert_eq!(event.state.user.as_deref(), Some("viewer"));
        assert_eq!(event.state.custom_llm_provider.as_deref(), Some("openai"));
    }
}

#[tokio::test]
async fn async_failure_delivers_only_prepared_async_event() {
    let upstream = provider_error("429 Too Many Requests", LIMITED);
    let state = installed(upstream.address);
    let seen = delivery(&state);
    let handle = logging(0.0);
    let request = attempt(
        r#","model_info":{"id":"dep-one"},"temperature":0.25,"user":"viewer","no-log":false,"litellm_session_id":"caller-session","litellm_trace_id":"caller-trace""#,
    );
    let temp = request.get("temperature").cloned().unwrap();
    let mut chat = target(&state);
    let exit = Arc::get_mut(&mut chat.failure).unwrap();
    let runtime = Arc::get_mut(&mut exit.runtime).unwrap();
    runtime.listeners.push(Arc::new(PreparedFailure));
    chat.call(request, Some(&handle)).await.unwrap_err();
    let body: RequestMap = serde_json::from_str(&upstream.finish().unwrap().body).unwrap();
    assert_eq!(body.get("temperature"), Some(&temp));
    assert!(seen.sync.lock().unwrap().is_empty());
    let events = seen.asynchronous.lock().unwrap();
    let [event] = events.as_slice() else {
        panic!("one asynchronous event is expected");
    };
    let failed = &event.payload;
    assert_eq!(failed.custom_llm_provider.as_deref(), Some("openai"));
    assert_eq!(failed.trace_id, "caller-session");
    assert_eq!(failed.model_parameters.get("temperature"), Some(&temp));
    drop(events);
    let current = handle.state.lock().unwrap();
    assert_eq!(current.model, "gpt-4o");
    assert_eq!(current.user.as_deref(), Some("viewer"));
    assert_eq!(
        current.litellm_params.get("acompletion"),
        Some(&Json::Bool(true))
    );
}

#[tokio::test]
async fn no_log_skips_external_callbacks_and_keeps_proxy_bookkeeping() {
    let upstream = provider_error("429 Too Many Requests", LIMITED);
    let state = installed(upstream.address);
    let seen = delivery(&state);
    let router = router_completion(&state).unwrap().completion;
    let handle = logging(0.0);
    let mut request = chat_request();
    request.insert("no-log".to_owned(), Json::Bool(true));
    let Err(error) = router.acompletion(request, Some(&handle), None).await else {
        panic!("the provider refused this attempt");
    };
    assert_eq!(error.class.metadata().status_code, 429);
    assert_bearer(upstream, "startup-key");
    assert!(seen.sync.lock().unwrap().is_empty());
    assert!(seen.asynchronous.lock().unwrap().is_empty());
    let runtime = state.token_limits.as_ref().unwrap();
    assert_eq!(runtime.counters.failures_for_minute("dep-one"), 1);
    let failed = failed_payload(&handle.state.lock().unwrap());
    assert_eq!(failed.model_id.as_deref(), Some("dep-one"));
}

#[rstest]
#[case::asynchronous(true)]
#[case::blocking(false)]
#[tokio::test]
async fn provider_headers_rate_limit_preserves_the_classified_error(#[case] asynchronous: bool) {
    let upstream = provider_error("429 Too Many Requests", LIMITED);
    let state = installed(upstream.address);
    let handle = logging(0.0);
    let router = router_completion(&state).unwrap().completion;
    let leg = if asynchronous {
        &router.parts.async_target
    } else {
        &router.parts.sync_target
    };
    let request = attempt(r#","model_info":{"id":"dep-one"}"#);
    let error = leg.call(request, Some(&handle)).await.unwrap_err();
    assert_eq!(error.class.metadata().status_code, 429);
    assert_bearer(upstream, "startup-key");
    let failed = failed_payload(&handle.state.lock().unwrap());
    let info = failed.error_information.unwrap();
    assert_eq!(info.llm_provider.flatten().as_deref(), Some("openai"));
    assert_eq!(info.error_code.flatten().as_deref(), Some("429"));
    assert_eq!(
        info.error_rate_limit_category.flatten().as_deref(),
        Some("vendor_rate_limit")
    );
}

#[test]
fn generated_ids_use_resolved_parameters_in_file_order() {
    let lookup = BTreeMap::from([
        ("KEY".to_owned(), "secret".to_owned()),
        ("FLAG".to_owned(), "true".to_owned()),
    ]);
    let yaml = "model_list:
  - model_name: chat
    litellm_params:
      api_key: os.environ/KEY
      model: openai/gpt-4o
      timeout: 6
      ssl_verify: false
      extra_body:
        empty: null
        unset: os.environ/ABSENT
        tags: [os.environ/KEY, {enabled: os.environ/FLAG}, [{literal: os.environ/KEY}]]";
    let config = ConfigLoader { lookup }.load(yaml).unwrap();
    let expected = serde_json::from_str(
        r#"{"api_key":"secret","model":"openai/gpt-4o","timeout":6,"ssl_verify":false,"extra_body":{"empty":null,"unset":null,"tags":["os.environ/KEY",{"enabled":true},[{"literal":"os.environ/KEY"}]]}}"#
    ).unwrap();
    assert_eq!(
        generated_ids(&config)[0],
        Some(generate_model_id("chat", &expected))
    );
}

#[tokio::test]
async fn direct_dispatch_uses_the_startup_mock_at_the_resolved_id() {
    let yaml = "model_list:\n  - model_name: private\n    model_info: {id: gpt-4o}\n    litellm_params: {model: openai/other, mock_response: private}\n";
    let state = state_from(yaml, &BTreeMap::new());
    assert!(state.executor.mock.responses.contains_key("gpt-4o"));
    let request = attempt(r#","api_base":"http://127.0.0.1:1/v1""#);
    let chat = target(&state);
    let picked = chat.picker.pick(&request).unwrap();
    assert_eq!(picked.model_id, "gpt-4o");
    assert_eq!(picked.litellm_model, "openai/gpt-4o");
    let CallOutcome::Response(body) = chat.call(request, None).await.unwrap() else {
        panic!("the startup mock answers a buffered completion");
    };
    assert!(serde_json::to_string(&body).unwrap().contains("private"));
}

#[tokio::test]
async fn wildcard_deployment_sends_the_expanded_model() {
    let upstream = answering();
    let yaml = format!(
        "model_list:\n  - model_name: alias/*\n    model_info: {{id: pattern}}\n    litellm_params: {{model: openai/*, api_base: 'http://{}/v1', api_key: star}}\n",
        upstream.address
    );
    let state = state_from(&yaml, &BTreeMap::new());
    assert!(install_router(&state, false));
    let mut request = chat_request();
    request.insert("model".to_owned(), Json::Text("alias/gpt-4o".to_owned()));
    let router = router_completion(&state).unwrap().completion;
    router.acompletion(request, None, None).await.unwrap();
    let sent: RequestMap = serde_json::from_str(&upstream.finish().unwrap().body).unwrap();
    assert_eq!(sent.get("model"), Some(&Json::Text("gpt-4o".to_owned())));
    assert_eq!(state.executor.deployments[0].litellm_model, "openai/*");
}

#[tokio::test]
async fn merged_key_overrides_only_one_attempt_at_the_configured_endpoint() {
    let headers = [("content-type", "application/json")];
    let upstream = serve_each(vec![
        reply("200 OK", &headers, ANSWER),
        reply("200 OK", &headers, ANSWER),
    ])
    .unwrap();
    let state = installed(upstream.address);
    let chat = target(&state);
    let first = attempt(
        r#","model_info":{"id":"dep-one"},"api_key":"allowed-key","api_base":"http://127.0.0.1:1/v1""#,
    );
    chat.call(first, None).await.unwrap();
    chat.call(attempt(r#","model_info":{"id":"dep-one"}"#), None)
        .await
        .unwrap();
    let sent = upstream.finish().unwrap();
    let first_head = sent[0].head.to_lowercase();
    let second_head = sent[1].head.to_lowercase();
    assert!(first_head.contains("authorization: bearer allowed-key"));
    assert!(second_head.contains("authorization: bearer startup-key"));
}

#[tokio::test]
async fn configured_custom_provider_reaches_sdk_dispatch() {
    let yaml = "model_list:\n  - model_name: custom\n    model_info: {id: custom-row}\n    litellm_params: {model: my-llm/my-model, mock_response: handled}\nlitellm_settings:\n  custom_provider_map:\n    - {provider: my-llm, custom_handler: handlers.instance}\n";
    let state = state_from(yaml, &BTreeMap::new());
    let handle = logging(0.0);
    let request = serde_json::from_str(r#"{"model":"my-llm/my-model","model_info":{"id":"custom-row"},"messages":[{"role":"user","content":"hi"}]}"#).unwrap();
    let response = target(&state).call(request, Some(&handle)).await.unwrap();
    let CallOutcome::Response(body) = response else {
        panic!("the configured mock answers a completion");
    };
    assert!(serde_json::to_string(&body).unwrap().contains("handled"));
    let logged = handle.state.lock().unwrap();
    assert_eq!(logged.custom_llm_provider.as_deref(), Some("my-llm"));
    assert_eq!(logged.model, "my-model");
}

#[tokio::test]
async fn user_config_generated_id_keeps_the_declared_provider_mock() {
    let upstream = answering();
    let users = UserRouterSource {
        state: installed(upstream.address),
    };
    let config = format!(
        r#"{{"model_list":[{{"model_name":"other","litellm_params":{{"model":"openai/gpt-4o","mock_response":"other"}}}},{{"model_name":"chat","litellm_params":{{"model":"gpt-4o","custom_llm_provider":"openai","api_base":"http://{}/v1","api_key":"user-key","ssl_verify":false,"mock_response":"user-only"}}}}]}}"#,
        upstream.address
    );
    let user = users
        .build(serde_json::from_str(&config).unwrap())
        .await
        .unwrap();
    let router = &user.calls.completion;
    let answer = router
        .acompletion(chat_request(), None, None)
        .await
        .unwrap();
    let AsyncAnswer::Response(body) = answer else {
        panic!("the user mock should answer a completion");
    };
    assert!(serde_json::to_string(&body).unwrap().contains("user-only"));
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::unprefixed("claude-sonnet-4-5")]
#[case::already_prefixed("anthropic/claude-sonnet-4-5")]
#[tokio::test]
async fn wildcard_keeps_the_configured_provider_prefix_once(#[case] expanded: &str) {
    let yaml = "model_list:\n  - model_name: alias/*\n    model_info: {id: pattern}\n    litellm_params: {model: '*', custom_llm_provider: anthropic}\n";
    let state = state_from(yaml, &BTreeMap::new());
    let chat = target(&state);
    let mut request = attempt(r#","model_info":{"id":"pattern"}"#);
    request.insert("model".to_owned(), Json::Text(expanded.to_owned()));
    let picked = chat.picker.pick(&request).unwrap();
    let Provider::Unsupported { model } = picked.provider else {
        panic!("the wildcard uses the Anthropic adapter");
    };
    assert_eq!(model, "anthropic/claude-sonnet-4-5");
    assert_eq!(picked.litellm_model, expanded);
}

#[tokio::test]
async fn prepared_logging_records_the_provider_default_base() {
    let state = installed(SocketAddr::from(([127, 0, 0, 1], 1)));
    let handle = logging(0.0);
    let request = serde_json::from_str(r#"{"model":"groq/llama-3","model_info":{"id":"live"},"messages":[{"role":"user","content":"hi"}],"mock_response":"handled"}"#).unwrap();
    target(&state).call(request, Some(&handle)).await.unwrap();
    let logged = handle.state.lock().unwrap();
    assert_eq!(
        logged.litellm_params.get("api_base"),
        Some(&Json::Text("https://api.groq.com/openai/v1".to_owned()))
    );
}

#[tokio::test]
async fn failure_callback_masks_the_provider_resolved_base() {
    let upstream = provider_error("500 Internal Server Error", FAILURE);
    let base = format!("http://{}/v1?key=", upstream.address);
    let env = BTreeMap::from([("GROQ_API_BASE".to_owned(), format!("{base}hidden1234"))]);
    let state = state_from(&config(upstream.address), &env);
    let seen = delivery(&state);
    let handle = logging(0.0);
    let request = serde_json::from_str(r#"{"model":"groq/llama-3","model_info":{"id":"live"},"api_key":"test-key","messages":[{"role":"user","content":"hi"}]}"#).unwrap();
    let chat = target(&state);
    chat.call(request, Some(&handle)).await.unwrap_err();
    let events = seen.asynchronous.lock().unwrap();
    let failed = &events[0].payload;
    assert_eq!(failed.api_base, format!("{base}*****"));
    let payload = serde_json::to_string(failed.as_ref()).unwrap();
    assert!(!payload.contains("hidden1234"));
}

fn check_aws_rows(config: &Config, catalog: &DeploymentCatalog, first: &str, second: &str) {
    let rows = installed_rows(config, catalog, &startup_ids(config));
    let position = |index: usize, id: &str| {
        let row = &catalog.models[index];
        assert_eq!(row.id(), Some(id));
        let (_, found) = startup_row(&rows, &row.model_info, "aws", &row.litellm_params).unwrap();
        found.index
    };
    assert_eq!(position(0, first), 0);
    assert_eq!(position(1, second), 1);
}
