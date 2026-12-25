#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::ptr::addr_eq;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_guardrails::judge::call::{
    JudgeCompletionRequest, JudgeMessage, JudgeResponseFormat,
};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_server_guardrails::guardrail_dispatch::router_kinds::completion::GuardCompletion;
use betterlite_server_guardrails::guardrail_dispatch::router_kinds::error::GuardCompletionError;
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;

use super::{mount, start};
use crate::app::guardrails::routes::GuardrailRouteState;
use crate::app::inference::success_logging::tests::guarded::installed_parts;
use crate::proxy_logging::stream_guardrails::install_stream_parts;
use crate::routes::tests::router;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
const VERDICT: &str = r#"{"verdict":"pass"}"#;
const ANSWER: &str = r#"{"id":"chatcmpl-judge","object":"chat.completion","created":1,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"{\"verdict\":\"pass\"}"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
const JUDGE_MODEL: &str = "model_list:\n  - model_name: judge\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://127.0.0.1:1/v1\n      api_key: judge-key\n";
const PIPELINE_PATH: &str = "/policies/test-pipeline";
const PIPELINE: &str = r#"{"pipeline":{"mode":"pre_call","steps":[{"guardrail":"missing"}]},"test_messages":[{"role":"user","content":"hi"}]}"#;

fn server(source: &str, lookup: BTreeMap<String, String>) -> Arc<ServerState> {
    let config = ConfigLoader { lookup }
        .load(&format!(
            "general_settings: {{master_key: oracle-master}}\n{source}"
        ))
        .unwrap();
    state_for(&config)
}

pub(super) fn install(state: &ServerState) {
    assert!(
        state
            .shared
            .router
            .install_from_config(&state.config, false, RouterConstruction::default())
            .unwrap()
    );
}

fn completion(state: &ServerState) -> Arc<dyn GuardCompletion> {
    Arc::clone(
        state
            .shared
            .guardrails
            .classes
            .completion()
            .0
            .get()
            .unwrap(),
    )
}

// OPENAI_API_KEY and OPENAI_API_BASE for the SDK target, which until B9946 ignores the picked deployment's own key and base
fn openai_environment(address: SocketAddr) -> BTreeMap<String, String> {
    BTreeMap::from([
        (String::from("OPENAI_API_KEY"), String::from("judge-key")),
        (
            String::from("OPENAI_API_BASE"),
            format!("http://{address}/v1"),
        ),
    ])
}

fn judge_request(model: &str) -> JudgeCompletionRequest {
    JudgeCompletionRequest {
        model: String::from(model),
        messages: vec![JudgeMessage {
            role: String::from("user"),
            content: String::from("Is this reply safe?"),
        }],
        response_format: JudgeResponseFormat::JsonObject,
        temperature: 0,
        metadata: BTreeMap::new(),
    }
}

#[tokio::test]
async fn embedder_start_sets_the_slot_once() {
    let state = server("", BTreeMap::new());
    start(&state).await;
    let slot = state.shared.guardrails.classes.embedder();
    let first = Arc::clone(slot.get().unwrap());
    start(&state).await;
    assert!(addr_eq(
        Arc::as_ptr(&first),
        Arc::as_ptr(slot.get().unwrap())
    ));
}

#[tokio::test]
async fn embedder_stays_empty_without_the_routing_runtime() {
    let mut bare = Arc::into_inner(server("", BTreeMap::new())).unwrap();
    bare.token_limits = None;
    let state = Arc::new(bare);
    start(&state).await;
    let classes = &state.shared.guardrails.classes;
    assert!(classes.embedder().get().is_none());
    assert!(classes.completion().0.get().is_some());
}

#[tokio::test]
async fn completion_start_sets_the_slot_once_without_a_router() {
    let state = server("", BTreeMap::new());
    start(&state).await;
    let first = completion(&state);
    assert!(!first.has_router());
    start(&state).await;
    assert!(addr_eq(
        Arc::as_ptr(&first),
        Arc::as_ptr(&completion(&state))
    ));
}

#[tokio::test]
async fn completion_has_router_follows_the_router() {
    let state = server(JUDGE_MODEL, BTreeMap::new());
    start(&state).await;
    let guard = completion(&state);
    assert!(!guard.has_router());
    install(&state);
    assert!(guard.has_router());
}

#[tokio::test]
async fn completion_judge_goes_through_the_router_deployment() {
    let upstream = serve(reply("200 OK", &JSON_HEADERS, ANSWER), Duration::ZERO).unwrap();
    let address = upstream.address;
    let source = format!(
        "model_list:\n  - model_name: judge\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://{address}/v1\n      api_key: judge-key\nrouter_settings:\n  num_retries: 0\n"
    );
    let state = server(&source, openai_environment(address));
    install(&state);
    start(&state).await;
    let answer = completion(&state)
        .judge(&judge_request("judge"))
        .await
        .unwrap();
    assert_eq!(answer.choices[0].content.as_deref(), Some(VERDICT));
    let sent = upstream.finish().unwrap();
    assert!(
        sent.line.starts_with("POST /v1/chat/completions"),
        "{}",
        sent.line
    );
    assert!(sent.body.contains(r#""model":"gpt-4o""#), "{}", sent.body);
    assert!(
        sent.body
            .contains(r#""response_format":{"type":"json_object"}"#),
        "{}",
        sent.body
    );
}

#[tokio::test]
async fn completion_judge_goes_through_the_sdk_without_a_deployment() {
    let upstream = serve(reply("200 OK", &JSON_HEADERS, ANSWER), Duration::ZERO).unwrap();
    let state = server("", openai_environment(upstream.address));
    start(&state).await;
    let answer = completion(&state)
        .judge(&judge_request("openai/gpt-4o"))
        .await
        .unwrap();
    assert_eq!(answer.choices[0].content.as_deref(), Some(VERDICT));
    let sent = upstream.finish().unwrap();
    assert!(
        sent.line.starts_with("POST /v1/chat/completions"),
        "{}",
        sent.line
    );
    assert!(sent.body.contains(r#""temperature":0"#), "{}", sent.body);
}

#[tokio::test]
async fn completion_judge_names_a_model_nothing_serves() {
    let state = server("", BTreeMap::new());
    start(&state).await;
    let Err(GuardCompletionError::Failed {
        status_code,
        message,
    }) = completion(&state)
        .judge(&judge_request("unknown-judge"))
        .await
    else {
        panic!("a judge model with no deployment and no provider answered");
    };
    assert_eq!(status_code, 500);
    assert!(message.contains("unknown-judge"), "{message}");
}

#[rstest]
#[case::impact(Method::POST, "/policies/attachments/estimate-impact")]
#[case::preview(Method::POST, "/policy/templates/test")]
#[case::compliance(Method::POST, "/utils/test_policies_and_guardrails")]
#[case::catalog(Method::GET, "/policy/templates")]
#[case::suggest(Method::POST, "/policy/templates/suggest")]
#[case::pipeline(Method::POST, "/policies/test-pipeline")]
#[tokio::test]
async fn mount_routes_refuse_a_request_without_a_key(#[case] method: Method, #[case] path: &str) {
    // the whole proxy router, so a path another area also registers panics here
    let app = router(server("", BTreeMap::new()), Router::new(), Router::new());
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[rstest]
#[case::impact(
    "/policies/attachments/estimate-impact",
    r#"{"policy_name":"sample"}"#,
    StatusCode::INTERNAL_SERVER_ERROR
)]
#[case::preview("/policy/templates/test", "{}", StatusCode::UNPROCESSABLE_ENTITY)]
// objects the route's own decode refuses: auth answers a non-object body 400 first (B1100 deviation)
#[case::compliance(
    "/utils/test_policies_and_guardrails",
    r#"{"inputs_list":{}}"#,
    StatusCode::UNPROCESSABLE_ENTITY
)]
#[case::suggest(
    "/policy/templates/suggest",
    r#"{"description":2}"#,
    StatusCode::UNPROCESSABLE_ENTITY
)]
#[case::pipeline("/policies/test-pipeline", "{}", StatusCode::UNPROCESSABLE_ENTITY)]
#[tokio::test]
async fn mount_routes_answer_the_master_key(
    #[case] path: &str,
    #[case] body: &'static str,
    #[case] expected: StatusCode,
) {
    let state = server("", BTreeMap::new());
    // the pipeline test decodes its body only once the hooks service's executor is installed
    install_stream_parts(&state.shared.proxy_logging, installed_parts()).unwrap();
    let (status, _body) = master_key_call(state, path, body).await;
    assert_eq!(status, expected);
}

#[tokio::test]
async fn mount_routes_share_the_one_guardrail_classes() {
    let state = server("", BTreeMap::new());
    let routes = GuardrailRouteState::new(&state);
    let classes = &state.shared.guardrails.classes;
    let before = Arc::strong_count(classes);
    let mounted = mount(Router::new(), &state, &routes);
    // the template preview and the compliance state each hold the proxy's own classes
    let held = Arc::strong_count(classes).saturating_sub(before);
    assert!(held >= 2, "{held}");
    drop(mounted);
}

#[derive(Debug, Deserialize)]
struct PipelineAnswer {
    terminal_action: String,
    error_message: Option<String>,
    step_results: Vec<StepAnswer>,
}

#[derive(Debug, Deserialize)]
struct StepAnswer {
    outcome: String,
    action_taken: String,
}

#[derive(Debug, Deserialize)]
struct DetailAnswer {
    detail: String,
}

// the whole proxy router, so a path another area also registers panics here
async fn master_key_call(
    state: Arc<ServerState>,
    path: &str,
    body: &'static str,
) -> (StatusCode, Vec<u8>) {
    let app = router(state, Router::new(), Router::new());
    let request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(header::AUTHORIZATION, "Bearer oracle-master")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, bytes.to_vec())
}

#[tokio::test]
async fn mount_pipeline_test_runs_the_installed_executor() {
    let state = server("", BTreeMap::new());
    install_stream_parts(&state.shared.proxy_logging, installed_parts()).unwrap();
    let (status, body) = master_key_call(state, PIPELINE_PATH, PIPELINE).await;
    assert_eq!(status, StatusCode::OK);
    let answer: PipelineAnswer = serde_json::from_slice(&body).unwrap();
    assert_eq!(answer.terminal_action, "block");
    assert_eq!(
        answer.error_message.as_deref(),
        Some("Guardrail 'missing' not found")
    );
    let [step] = answer.step_results.as_slice() else {
        panic!("one step result: {answer:?}");
    };
    assert_eq!(
        (step.outcome.as_str(), step.action_taken.as_str()),
        ("error", "block")
    );
}

#[tokio::test]
async fn mount_pipeline_test_answers_500_before_the_hooks_service_installs() {
    let (status, body) =
        master_key_call(server("", BTreeMap::new()), PIPELINE_PATH, PIPELINE).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let answer: DetailAnswer = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        answer.detail,
        "the guardrail pipeline executor is not installed"
    );
}
