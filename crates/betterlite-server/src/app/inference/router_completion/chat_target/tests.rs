#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::target::CallTarget as _;

use super::{ChatTarget, Leg};
use crate::app::inference::attempt_logging::tests::recording;
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::completion_target::Client;
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::router_calls::slot::chat_calls;
use crate::app::inference::router_completion::inputs::Inputs;
use crate::app::inference::router_completion::router_completion;
use crate::app::inference::router_completion::tests::state_from;
use crate::server::chat_setup::entry::RowInputs;
use crate::state::ServerState;

const ANSWER: &str = r#"{"id":"answer","model":"gpt-4o","object":"chat.completion","created":1,"choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}]}"#;
const FAILURE: &str = r#"{"error":{"message":"upstream exploded","type":"server_error"}}"#;

fn config(address: SocketAddr) -> String {
    format!(
        "model_list:\n  - model_name: chat\n    model_info:\n      id: dep-one\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://{address}/v1\n      api_key: startup-key\n  - model_name: chat\n    model_info:\n      id: dep-two\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://{address}/v1\n      api_key: startup-key\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 0\n"
    )
}

fn installed(address: SocketAddr) -> Arc<ServerState> {
    let environment = BTreeMap::from([
        (String::from("INITIAL_RETRY_DELAY"), String::from("0")),
        (String::from("MAX_RETRY_DELAY"), String::from("0")),
        (String::from("JITTER"), String::from("0")),
    ]);
    let state = state_from(&config(address), &environment);
    let construction = RouterConstruction::default();
    let router = &state.shared.router;
    assert!(
        router
            .install_from_config(&state.config, false, construction)
            .unwrap()
    );
    state
}

fn target(state: &ServerState) -> ChatTarget {
    let calls = chat_calls(state).unwrap();
    ChatTarget {
        client: Arc::new(Client::over_calls(state, calls).unwrap()),
        rows: Arc::new(RowInputs::new(
            &state.config,
            state.shared.environment.clone(),
            Arc::clone(&state.executor.bundled_catalog),
            Arc::clone(&state.azure_runtime.composition),
        )),
        attempts: recording(state).0,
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
        &chat_calls(&state).unwrap()
    ));
    let request = attempt(r#","model_info":{"id":"dep-one"}"#);
    let picked = chat.pick(&request).unwrap();
    let startup = &state.executor.deployments[0];
    assert_eq!(picked.model_id, startup.model_id);
    assert_eq!(picked.endpoint, startup.endpoint);
    // the dispatch runs on the startup executor, whose outbound clients are keyed by the startup deployment's id
    let executor = &chat.client.calls.executor;
    assert!(Arc::ptr_eq(executor, &state.executor));
    assert!(executor.client.deployments.contains_key(&picked.model_id));
    let outcome = chat.call(request, None).await.unwrap();
    assert!(matches!(outcome, CallOutcome::Response(_)));
    assert_bearer(upstream, "startup-key");
}

// the database sync's upsert publishes its next catalog under the live router's lock; its HandleRouter sits above this crate
fn upsert(state: &ServerState, spec: DeploymentSpec) {
    let router = state.shared.router.get().unwrap();
    let mut catalog = (*router.catalog_snapshot()).clone();
    catalog.index_patterns(&spec).unwrap();
    catalog.model_names.insert(spec.model_name.clone());
    catalog.push(spec);
    *router.catalog.write().unwrap() = Arc::new(catalog);
}

#[tokio::test]
async fn a_row_the_router_gained_after_startup_is_called() {
    let upstream = answering();
    let state = installed(upstream.address);
    let litellm_params = format!(
        r#"{{"model":"openai/gpt-4o","api_base":"http://{}/v1","api_key":"row-key"}}"#,
        upstream.address
    );
    upsert(
        &state,
        DeploymentSpec {
            model_name: String::from("fresh"),
            litellm_params: serde_json::from_str(&litellm_params).unwrap(),
            model_info: serde_json::from_str(r#"{"id":"dep-new"}"#).unwrap(),
            extra: JsonObject::new(),
        },
    );
    let router = router_completion(&state).unwrap().completion;
    let request: RequestMap =
        serde_json::from_str(r#"{"model":"fresh","messages":[{"role":"user","content":"hi"}]}"#)
            .unwrap();
    router.acompletion(request, None, None).await.unwrap();
    assert_bearer(upstream, "row-key");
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
    let router = router_completion(&state).unwrap().completion;
    let request: RequestMap =
        serde_json::from_str(r#"{"model":"chat","messages":[{"role":"user","content":"hi"}]}"#)
            .unwrap();
    let error = router
        .acompletion(request, None, None)
        .await
        .err()
        .expect("the upstream answers 500");
    let kept = error.response_headers.expect("the provider's headers");
    assert_eq!(kept.get("x-request-id"), Some("req-7"));
    assert_eq!(kept.get("retry-after"), Some("2"));
    assert_bearer(upstream, "startup-key");
}

#[tokio::test]
async fn a_request_without_model_info_resolves_from_its_own_model_and_credentials() {
    let upstream = answering();
    let state = installed(upstream.address);
    let request: RequestMap = serde_json::from_str(&format!(
        r#"{{"model":"openai/gpt-4o","messages":[{{"role":"user","content":"hi"}}],"api_base":"http://{}/v1","api_key":"direct-key"}}"#,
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
    let inputs = Inputs::load(&state).unwrap();
    let calls = chat_calls(&state).unwrap();
    assert!(Arc::ptr_eq(&inputs.counter, &calls.counter));
}

#[tokio::test]
async fn provider_headers_of_a_failed_attempt_reach_its_one_failure_log() {
    let headers = [
        ("content-type", "application/json"),
        ("x-request-id", "req-7"),
        ("retry-after", "2"),
    ];
    let failure = reply("500 Internal Server Error", &headers, FAILURE);
    let failing = serve(failure, Duration::ZERO).unwrap();
    let state = installed(failing.address);
    let (attempts, seen) = recording(&state);
    let chat = ChatTarget {
        attempts,
        ..target(&state)
    };
    let handle = logging(0.0);
    let first = attempt(r#","model_info":{"id":"dep-one"}"#);
    chat.call(first, Some(&handle))
        .await
        .err()
        .expect("the first deployment answers 500");
    let upstream = answering();
    let second: RequestMap = serde_json::from_str(&format!(
        r#"{{"model":"openai/gpt-4o","messages":[{{"role":"user","content":"hi"}}],"api_base":"http://{}/v1","api_key":"direct-key"}}"#,
        upstream.address
    ))
    .unwrap();
    chat.call(second, Some(&handle)).await.unwrap();
    let heard = seen.heard();
    assert_eq!(heard.len(), 1);
    assert_eq!(heard[0].id, Some(Json::Text(String::from("dep-one"))));
    let logged = heard[0].headers.as_ref().expect("the provider's headers");
    assert_eq!(
        logged.get("x-request-id").map(String::as_str),
        Some("req-7")
    );
    assert_eq!(logged.get("retry-after").map(String::as_str), Some("2"));
    assert_bearer(failing, "startup-key");
    assert_bearer(upstream, "direct-key");
}
