#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::str::from_utf8;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::{ALLOW, AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderValue, Method, Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_guardrails::guardrail_startup::from_config::start_from_config;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{serve, serve_each};
use rstest::rstest;
use rust_decimal::Decimal;
use serde::Deserialize;
use tower::ServiceExt as _;

use super::mount;
use crate::api::agents::collection_routes::AGENTS_PATH;
use crate::app::callbacks::start;
use crate::app::inference::evals::tests::capture;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::tests::install_router;
use crate::app::tests::started_state;
use crate::budget_services::tests::support::{counter, seed_spend, services};
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::RecordingProxyHooks;
use crate::routes::key_auth::with_key_auth;
use crate::routes::tests::{executor_and_shared, router, state_for};
use crate::state::ServerState;

const CONFIG: &str = "general_settings:
  master_key: sk-master
model_list:
  - model_name: gemini-2.0-flash
    litellm_params:
      model: gemini/gemini-2.0-flash
      api_key: studio-key
";
const AGENT_LIST: &str = r#"{"agents":[{"name":"agents/agent-1"}],"nextPageToken":"page-2"}"#;
// compact with sorted keys, so the frames read the same whether the guardrail relays or serializes them again
const FRAMES: &str = concat!(
    r#"data: {"candidates":[{"content":{"parts":[{"text":"Call Ana "}],"role":"model"},"index":0}],"modelVersion":"gemini-2.0-flash"}"#,
    "\n\n",
    r#"data: {"candidates":[{"content":{"parts":[{"text":"at 555-0100."}],"role":"model"},"finishReason":"STOP","index":0}],"modelVersion":"gemini-2.0-flash"}"#,
    "\n\n"
);
const REWRITE: &str = r#"{"action":"GUARDRAIL_INTERVENED","texts":["Call [NAME] at [PHONE]."]}"#;
const BLOCK: &str = r#"{"action":"BLOCKED","blocked_reason":"credential in output"}"#;

#[derive(Deserialize)]
struct Scanned {
    texts: Vec<String>,
}

#[derive(Deserialize)]
struct ErrorFrame {
    error: FrameError,
}

#[derive(Deserialize)]
struct FrameError {
    message: String,
}

#[derive(Deserialize)]
struct DetailBody {
    detail: String,
}

#[derive(Deserialize)]
struct ModelObject {
    id: String,
    owned_by: String,
}

#[derive(Deserialize)]
struct AgentList {
    agents: Vec<AgentName>,
    next_page_token: String,
}

#[derive(Deserialize)]
struct InteractionAnswer {
    id: String,
}

#[derive(Deserialize)]
struct AgentName {
    name: String,
}

fn server(lookup: BTreeMap<String, String>) -> Arc<ServerState> {
    let loader = ConfigLoader { lookup };
    state_for(&loader.load(CONFIG).unwrap())
}

// google::mount alone on an empty router, behind the key check routes::router puts around it
fn google_router(state: &Arc<ServerState>) -> Router {
    let calls = router_calls(state).unwrap();
    with_key_auth(mount(Router::new(), state, &calls), state)
}

#[rstest]
#[case::v1beta_generate("/v1beta/models/gemini-2.0-flash:generateContent")]
#[case::v1beta_stream("/v1beta/models/gemini-2.0-flash:streamGenerateContent")]
#[case::v1beta_count("/v1beta/models/gemini-2.0-flash:countTokens")]
#[case::unversioned_generate("/models/gemini-2.0-flash:generateContent")]
#[case::unversioned_slashed_name("/models/publishers/google/gemini-2.0-flash:countTokens")]
#[tokio::test]
async fn a_genai_route_without_a_key_is_the_auth_401(#[case] path: &str) {
    let request = Request::post(path)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"contents":[]}"#))
        .unwrap();
    let response = google_router(&server(BTreeMap::new()))
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_model_info_route_still_answers_beside_the_unversioned_prefix() {
    let request = Request::get("/models/gemini-2.0-flash")
        .header(AUTHORIZATION, "Bearer sk-master")
        .body(Body::empty())
        .unwrap();
    let state = server(BTreeMap::new());
    assert!(install_router(&state, false));
    let response = router(state, Router::new(), Router::new())
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let model: ModelObject = serde_json::from_slice(&body).unwrap();
    assert_eq!(model.id, "gemini-2.0-flash");
    assert_eq!(model.owned_by, "gemini");
}

// LiteLLM's GET /models/{model_id} meets a lone segment first, so a POST without a generate suffix or another method is its 405
#[rstest]
#[case::post_without_operation(Method::POST)]
#[case::put(Method::PUT)]
#[case::delete(Method::DELETE)]
#[tokio::test]
async fn another_method_on_the_model_info_path_is_its_405(#[case] method: Method) {
    let request = Request::builder()
        .method(method)
        .uri("/models/gemini-2.0-flash")
        .header(AUTHORIZATION, "Bearer sk-master")
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let response = google_router(&server(BTreeMap::new()))
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        response.headers().get(ALLOW),
        Some(&HeaderValue::from_static("GET"))
    );
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let answer: DetailBody = serde_json::from_slice(&body).unwrap();
    assert_eq!(answer.detail, "Method Not Allowed");
}

// GEMINI_API_BASE points the agent calls at the mock Studio upstream, so the list answer proves the handler ran
#[tokio::test]
async fn the_agent_list_with_the_master_key_reaches_the_handler() {
    let gemini = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            AGENT_LIST,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let state = server(BTreeMap::from([
        (
            "GEMINI_API_BASE".to_owned(),
            format!("http://{}", gemini.address),
        ),
        ("GEMINI_API_KEY".to_owned(), "studio-key".to_owned()),
    ]));
    assert!(install_router(&state, false));
    let request = Request::get(AGENTS_PATH)
        .header(AUTHORIZATION, "Bearer sk-master")
        .body(Body::empty())
        .unwrap();
    let response = google_router(&state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let listed: AgentList = serde_json::from_slice(&body).unwrap();
    let names: Vec<&str> = listed
        .agents
        .iter()
        .map(|agent| agent.name.as_str())
        .collect();
    assert_eq!(names, ["agents/agent-1"]);
    assert_eq!(listed.next_page_token, "page-2");
    let sent = gemini.finish().unwrap();
    assert!(sent.line.starts_with("GET /v1beta/agents"), "{}", sent.line);
}

// one post_call generic_guardrail_api scan of the whole stream, with the guardrails, callbacks and router started the way the server's startup starts them
async fn guarded_gemini(gemini: SocketAddr, scanner: SocketAddr) -> Arc<ServerState> {
    let yaml = format!(
        "{CONFIG}      api_base: http://{gemini}\nrouter_settings:\n  num_retries: 0\nguardrails:\n  - guardrail_name: native-scan\n    litellm_params:\n      guardrail: generic_guardrail_api\n      mode: post_call\n      default_on: true\n      api_base: http://{scanner}\n      streaming_end_of_stream_only: true\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&yaml)
    .unwrap();
    let state = Box::pin(started_state(&config)).await;
    let runtime = &state.shared.guardrails.runtime;
    start_from_config(runtime, &config.sections.guardrail_params)
        .await
        .unwrap();
    start(&state).await.unwrap();
    assert!(install_router(&state, false));
    state
}

// the oracle's SSE parser drops [DONE] and the frame breaks, so the raw body shows the native framing: the frames as sent, then only a block's one error event
fn assert_native_frames(text: &str, blocked: bool) {
    assert!(!text.contains("[DONE]"), "{text}");
    let tail = text.strip_prefix(FRAMES).unwrap();
    if !blocked {
        assert!(tail.is_empty(), "{tail}");
        return;
    }
    let event = tail
        .strip_prefix("data: ")
        .unwrap()
        .strip_suffix("\n\n")
        .unwrap();
    assert!(!event.contains("\n\n"), "{tail}");
    let frame: ErrorFrame = serde_json::from_str(event).unwrap();
    let message = frame.error.message;
    assert!(message.contains("credential in output"), "{message}");
}

#[rstest]
#[case::v1beta_rewrite_ignored("/v1beta/models", REWRITE, false)]
#[case::v1beta_late_block("/v1beta/models", BLOCK, true)]
#[case::unversioned_rewrite_ignored("/models", REWRITE, false)]
#[case::unversioned_late_block("/models", BLOCK, true)]
#[tokio::test]
async fn a_guardrailed_stream_keeps_the_native_frames(
    #[case] prefix: &str,
    #[case] verdict: &str,
    #[case] blocked: bool,
) {
    let stream_type = [("content-type", "text/event-stream")];
    let gemini = serve(reply("200 OK", &stream_type, FRAMES), Duration::ZERO).unwrap();
    let json_type = [("content-type", "application/json")];
    let scanner = serve(reply("200 OK", &json_type, verdict), Duration::ZERO).unwrap();
    let state = guarded_gemini(gemini.address, scanner.address).await;
    let request = Request::post(format!("{prefix}/gemini-2.0-flash:streamGenerateContent"))
        .header(AUTHORIZATION, "Bearer sk-master")
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"contents":[{"role":"user","parts":[{"text":"Who do I call?"}]}]}"#,
        ))
        .unwrap();
    let response = google_router(&state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_native_frames(from_utf8(&body).unwrap(), blocked);
    let scan = capture(scanner).await.unwrap();
    let payload: Scanned = serde_json::from_str(&scan.body).unwrap();
    assert_eq!(payload.texts, ["Call Ana at 555-0100."]);
    let sent = capture(gemini).await.unwrap();
    assert!(
        sent.line.contains(":streamGenerateContent"),
        "{}",
        sent.line
    );
}

#[rstest]
#[case::create(Method::POST, "/interactions")]
#[case::create_beta(Method::POST, "/v1beta/interactions")]
#[case::get(Method::GET, "/interactions/job-1")]
#[case::delete_beta(Method::DELETE, "/v1beta/interactions/job-1")]
#[case::cancel(Method::POST, "/interactions/job-1/cancel")]
#[tokio::test]
async fn interaction_route_without_a_key_is_the_auth_401(
    #[case] method: Method,
    #[case] path: &str,
) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"agent":"research","input":"hi"}"#))
        .unwrap();
    let response = google_router(&server(BTreeMap::new()))
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

// the interaction routes sit between the genai and agent routers, so a create with the master key reaches the mock beside them
#[tokio::test]
async fn interaction_create_with_the_master_key_reaches_the_mock() {
    let json = [("content-type", "application/json")];
    let body = r#"{"id":"job-1","status":"completed","steps":[]}"#;
    let gemini = serve(reply("200 OK", &json, body), Duration::ZERO).unwrap();
    let state = server(BTreeMap::from([
        (
            "GEMINI_API_BASE".to_owned(),
            format!("http://{}", gemini.address),
        ),
        ("GEMINI_API_KEY".to_owned(), "studio-key".to_owned()),
    ]));
    assert!(install_router(&state, false));
    let request = Request::post("/v1beta/interactions")
        .header(AUTHORIZATION, "Bearer sk-master")
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"agent":"research","input":"hi"}"#))
        .unwrap();
    let response = google_router(&state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let answered = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let answer: InteractionAnswer = serde_json::from_slice(&answered).unwrap();
    assert_eq!(answer.id, "job-1");
    let sent = gemini.finish().unwrap();
    assert_eq!(sent.line, "POST /v1beta/interactions HTTP/1.1");
}

const COUNTER: &str = "spend:user:interaction-owner";

fn background_server(address: SocketAddr) -> Arc<ServerState> {
    let base = format!("http://{address}");
    let lookup = BTreeMap::from([
        ("GEMINI_API_BASE".to_owned(), base.clone()),
        ("GEMINI_API_KEY".to_owned(), "studio-key".to_owned()),
        (
            "BACKGROUND_INTERACTION_COST_POLL_INITIAL_INTERVAL_SECONDS".to_owned(),
            "600".to_owned(),
        ),
    ]);
    let yaml = format!("{CONFIG}      api_base: {base}\n");
    let config = ConfigLoader {
        lookup: lookup.clone(),
    }
    .load(&yaml)
    .unwrap();
    let (executor, mut resources) = executor_and_shared(&config, lookup, None);
    let cache = &resources.spend_counter_cache;
    resources.budget = Arc::new(services(cache, false));
    seed_spend(cache, COUNTER, 15.0_f64);
    let state = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(resources),
    ));
    assert!(install_router(&state, false));
    state
}

// Supply the reservation at the trusted pre-call boundary, as key authentication would.
fn reserve_background(state: &ServerState) {
    let hooks = RecordingProxyHooks::default();
    let data = serde_json::json!({
        "model": "gemini-2.0-flash", "input": "research", "background": true,
        "custom_llm_provider": "gemini",
        "litellm_metadata": {"user_api_key_budget_reservation": {
            "reserved_cost": 5_i32, "input_cost": 1_i32, "finalized": false, "callback_bound": false,
            "entries": [{"entity_type": "User", "entity_id": "interaction-owner",
                "counter_key": COUNTER, "reserved_cost": 5_i32, "applied_adjustment": 0_i32}]
        }}
    });
    hooks.set_pre_call(Ok(Some(data.as_object().unwrap().clone())));
    install_hooks_service(&state.shared.proxy_logging, Arc::new(hooks));
}

#[tokio::test]
async fn interaction_background_delete_releases_the_shared_reservation_once() {
    let json = [("content-type", "application/json")];
    let pending = r#"{"id":"job-1","status":"in_progress","steps":[]}"#;
    let gemini = serve_each(vec![
        reply("200 OK", &json, pending),
        reply("200 OK", &json, pending),
        reply("200 OK", &json, r#"{"id":"job-1","deleted":true}"#),
    ])
    .unwrap();
    let state = background_server(gemini.address);
    let cache = &state.shared.spend_counter_cache;
    reserve_background(&state);
    let app = google_router(&state);
    create_background(&app).await;
    assert_eq!(counter(cache, COUNTER).await, Some(Decimal::from(15_i32)));
    install_hooks_service(
        &state.shared.proxy_logging,
        Arc::new(RecordingProxyHooks::default()),
    );
    let delete = Request::delete("/interactions/job-1")
        .header(AUTHORIZATION, "Bearer sk-master")
        .body(Body::empty())
        .unwrap();
    assert_eq!(app.oneshot(delete).await.unwrap().status(), StatusCode::OK);
    assert_eq!(counter(cache, COUNTER).await, Some(Decimal::from(10_i32)));
    let sent = gemini.finish().unwrap();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0].line, "POST /v1beta/interactions HTTP/1.1");
    assert_eq!(sent[1].line, "GET /v1beta/interactions/job-1 HTTP/1.1");
    assert_eq!(sent[2].line, "DELETE /v1beta/interactions/job-1 HTTP/1.1");
}

async fn create_background(app: &Router) {
    let create = Request::post("/v1beta/interactions")
        .header(AUTHORIZATION, "Bearer sk-master")
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"model":"gemini-2.0-flash","input":"research","background":true}"#,
        ))
        .unwrap();
    let response = app.clone().oneshot(create).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["x-litellm-model-name"],
        "gemini/gemini-2.0-flash"
    );
}
