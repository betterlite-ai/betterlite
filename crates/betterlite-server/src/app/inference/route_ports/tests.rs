#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Extension;
use axum::http::response::Parts;
use axum::http::{HeaderValue, Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_core::api::rerank_call::AsyncRerankArgs;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as CapturedRequest;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::{RerankDocument, RerankResponse};
use betterlite_server_base::auth_context::testing::master_caller;
use indexmap::IndexMap;
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;

use crate::api::rerank_routes::RerankRouter as _;
use crate::api::rerank_routes::direct::DirectRerank;
use crate::api::vector_file_routes::processing::ProcessorSettings;
use crate::api::vector_search_routes;
use crate::proxy_router::handle::RouterHandle;
use crate::route_read_through::ModelReadThrough;
use crate::routes::tests::{empty_config, executor_and_shared, state_for};
use crate::routes::{rerank, responses};
use crate::state::ServerState;

const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
const RERANKED: &str = r#"{"id":"provider-id","results":[{"index":1,"relevance_score":0.2},{"index":0,"relevance_score":0.9}],"usage":{"total_tokens":5}}"#;
const RERANK_BODY: &str = r#"{"model":"primary","query":"q","documents":["a","b"]}"#;

// the primary group falls back to the backup group, each with one hosted vLLM deployment at its own mock upstream
fn fallback_server(primary: SocketAddr, backup: SocketAddr) -> Arc<ServerState> {
    let source = format!(
        "model_list:\n  - model_name: primary\n    model_info:\n      id: primary-one\n    litellm_params:\n      model: hosted_vllm/primary-rerank\n      api_base: http://{primary}\n  - model_name: backup\n    model_info:\n      id: backup-one\n    litellm_params:\n      model: hosted_vllm/backup-rerank\n      api_base: http://{backup}\nrouter_settings:\n  num_retries: 0\n  fallbacks: [{{primary: [backup]}}]\n"
    );
    installed(&source, BTreeMap::new())
}

// a server whose startup router was built from the config, as the lifespan builds it
fn installed(source: &str, lookup: BTreeMap<String, String>) -> Arc<ServerState> {
    let config = ConfigLoader { lookup }.load(source).unwrap();
    let state = state_for(&config);
    let construction = RouterConstruction::default();
    assert!(
        state
            .shared
            .router
            .install_from_config(&config, false, construction)
            .unwrap()
    );
    state
}

#[tokio::test]
async fn rerank_retries_the_next_deployment() {
    let failing = reply(
        "500 fixture",
        &JSON_HEADERS,
        r#"{"error":"upstream broke"}"#,
    );
    let primary = serve(failing, Duration::ZERO).unwrap();
    let backup = serve(
        reply("200 fixture", &JSON_HEADERS, RERANKED),
        Duration::ZERO,
    )
    .unwrap();
    let state = fallback_server(primary.address, backup.address);
    let (status, bytes) = reranked(rerank::routes(&state), RERANK_BODY).await;
    assert_eq!(status, 200, "{bytes:?}");
    let answer: RerankResponse = serde_json::from_slice(&bytes).unwrap();
    let order: Vec<i64> = answer
        .results
        .unwrap_or_default()
        .iter()
        .map(|result| result.index)
        .collect();
    assert_eq!(order, [1, 0]);
    let failed = primary.finish().unwrap();
    assert!(failed.body.contains("primary-rerank"), "{}", failed.body);
    let answered = backup.finish().unwrap();
    assert!(answered.body.contains("backup-rerank"), "{}", answered.body);
}

// the refusal envelope's message, the part these tests compare
#[derive(Deserialize)]
struct Refusal {
    error: RefusalFields,
}

#[derive(Deserialize)]
struct RefusalFields {
    message: String,
}

// one rerank call through the routes, as the master key
async fn reranked(app: Router, body: &str) -> (u16, Bytes) {
    let (head, bytes) = called(app, "/v1/rerank", body).await;
    (head.status.as_u16(), bytes)
}

// one JSON POST through the routes, as the master key
async fn called(app: Router, path: &str, body: &str) -> (Parts, Bytes) {
    let request = Request::post(path)
        .header("host", "proxy.local")
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = app
        .layer(Extension(master_caller()))
        .oneshot(request)
        .await
        .unwrap();
    let (head, stream) = response.into_parts();
    let bytes = to_bytes(stream, 0x0010_0000).await.unwrap();
    (head, bytes)
}

// one hosted vLLM rerank deployment named primary, served at the given base, under the given top-level settings
fn single_server(settings: &str, api_base: &str) -> Arc<ServerState> {
    installed(
        &format!(
            "{settings}model_list:\n  - model_name: primary\n    litellm_params:\n      model: hosted_vllm/primary-rerank\n      api_base: {api_base}\nrouter_settings:\n  num_retries: 0\n"
        ),
        BTreeMap::new(),
    )
}

const MISSING_BODY: &str = r#"{"model":"missing-model","query":"q","documents":["a","b"]}"#;
const MISSING: &str = "400: {'error': '/rerank: Invalid model name passed in model=missing-model. Call `/v1/models` to view available models for your key.'}";
const MOCK_REFUSED: &str = "400: {'error': 'Mock testing request params are disabled on this proxy: mock_testing_fallbacks, mock_delay. An admin can enable them by setting `general_settings.dangerously_allow_mock_testing_request_params: true` in config.yaml. This setting cannot be changed from the Admin UI or the API.'}";

#[tokio::test]
async fn rerank_unknown_model_is_not_found() {
    let state = single_server("", "http://127.0.0.1:9");
    let (status, bytes) = reranked(rerank::routes(&state), MISSING_BODY).await;
    assert_eq!(status, 400, "{bytes:?}");
    let refusal: Refusal = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(refusal.error.message, MISSING);
}

// the gate names the params in LiteLLM's GATED_MOCK_PARAM_NAMES order, not the body's
#[rstest]
#[case::refused("", MOCK_REFUSED)]
#[case::allowed(
    "general_settings:\n  dangerously_allow_mock_testing_request_params: true\n",
    MISSING
)]
#[tokio::test]
async fn rerank_mock_testing_params(#[case] settings: &str, #[case] message: &str) {
    let state = single_server(settings, "http://127.0.0.1:9");
    let body = r#"{"model":"missing-model","query":"q","documents":["a","b"],"mock_delay":1,"mock_testing_fallbacks":true}"#;
    let (status, bytes) = reranked(rerank::routes(&state), body).await;
    assert_eq!(status, 400, "{bytes:?}");
    let refusal: Refusal = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(refusal.error.message, message);
}

// a registry read-through that records each model it is asked for and installs its config into the router it is handed
struct LateModels {
    installs: Option<Config>,
    router: Mutex<Option<Arc<RouterHandle>>>,
    asked: Mutex<Vec<String>>,
}

#[async_trait]
impl ModelReadThrough for LateModels {
    async fn attempt_model(&self, model: &str) -> bool {
        self.asked.lock().unwrap().push(model.to_owned());
        let Some(config) = &self.installs else {
            return false;
        };
        let router = self.router.lock().unwrap().clone().unwrap();
        router
            .install_from_config(config, false, RouterConstruction::default())
            .unwrap()
    }
}

// a server with no router yet, as before the database sync installs one, whose read-through gets the empty router slot
fn late_server(installs: Option<Config>) -> (Arc<ServerState>, Arc<LateModels>) {
    let models = Arc::new(LateModels {
        installs,
        router: Mutex::new(None),
        asked: Mutex::new(Vec::new()),
    });
    let port: Arc<dyn ModelReadThrough> = Arc::<LateModels>::clone(&models);
    let config = empty_config();
    let (executor, memory) = executor_and_shared(&config, BTreeMap::new(), None);
    let mut server = ServerState::new(&config, Arc::new(executor), Arc::new(memory));
    server.model_read_through.read_through = Some(port);
    *models.router.lock().unwrap() = Some(Arc::clone(&server.shared.router));
    (Arc::new(server), models)
}

#[tokio::test]
async fn rerank_not_found_after_the_read_through_declines() {
    let (state, models) = late_server(None);
    let (status, bytes) = reranked(rerank::routes(&state), MISSING_BODY).await;
    assert_eq!(status, 400, "{bytes:?}");
    let refusal: Refusal = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(refusal.error.message, MISSING);
    assert_eq!(models.asked.lock().unwrap().clone(), ["missing-model"]);
}

#[tokio::test]
async fn rerank_retries_once_the_read_through_adds_the_model() {
    let upstream = serve(
        reply("200 fixture", &JSON_HEADERS, RERANKED),
        Duration::ZERO,
    )
    .unwrap();
    let late = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&format!(
        "model_list:\n  - model_name: missing-model\n    litellm_params:\n      model: hosted_vllm/late-rerank\n      api_base: http://{}\n",
        upstream.address
    ))
    .unwrap();
    let (state, models) = late_server(Some(late));
    let (status, bytes) = reranked(rerank::routes(&state), MISSING_BODY).await;
    assert_eq!(status, 200, "{bytes:?}");
    assert_eq!(models.asked.lock().unwrap().clone(), ["missing-model"]);
    let called = upstream.finish().unwrap();
    assert!(called.body.contains("late-rerank"), "{}", called.body);
}

#[tokio::test]
async fn rerank_deployment_name_pins_its_deployment() {
    let upstream = serve(
        reply("200 fixture", &JSON_HEADERS, RERANKED),
        Duration::ZERO,
    )
    .unwrap();
    let state = single_server("", &format!("http://{}", upstream.address));
    let body = r#"{"model":"hosted_vllm/primary-rerank","query":"q","documents":["a","b"]}"#;
    let (status, bytes) = reranked(rerank::routes(&state), body).await;
    assert_eq!(status, 200, "{bytes:?}");
    let called = upstream.finish().unwrap();
    assert!(called.body.contains("primary-rerank"), "{}", called.body);
}

#[tokio::test]
async fn rerank_router_failure_keeps_the_sdk_message() {
    let refused = reply(
        "400 fixture",
        &JSON_HEADERS,
        r#"{"error":{"message":"bad rerank input"}}"#,
    );
    let routed_upstream = serve(refused.clone(), Duration::ZERO).unwrap();
    let direct_upstream = serve(refused, Duration::ZERO).unwrap();
    let state = single_server("", &format!("http://{}", routed_upstream.address));
    let (status, bytes) = reranked(rerank::routes(&state), RERANK_BODY).await;
    assert_eq!(status, 400, "{bytes:?}");
    let refusal: Refusal = serde_json::from_slice(&bytes).unwrap();
    let api_base = Json::Text(format!("http://{}", direct_upstream.address));
    let args = AsyncRerankArgs {
        model: String::from("hosted_vllm/primary-rerank"),
        query: String::from("q"),
        documents: vec![
            RerankDocument::Text(String::from("a")),
            RerankDocument::Text(String::from("b")),
        ],
        custom_llm_provider: None,
        top_n: None,
        rank_fields: None,
        return_documents: None,
        max_chunks_per_doc: None,
        kwargs: IndexMap::from([(String::from("api_base"), api_base)]),
    };
    let exception = DirectRerank::from_server(&state)
        .arerank(args)
        .await
        .unwrap_err();
    assert_eq!(refusal.error.message, exception.message);
}

const RESPONSE: &str = r#"{"id":"resp_quiet","object":"response","created_at":1741476542,"status":"completed","model":"gpt-4o","output":[{"type":"message","id":"msg_quiet","status":"completed","role":"assistant","content":[{"type":"output_text","text":"late","annotations":[]}]}],"parallel_tool_calls":true,"tools":[],"tool_choice":"auto","usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}"#;

#[tokio::test]
async fn responses_quiet_upstream_gets_a_ping() {
    let created =
        format!(r#"{{"type":"response.created","sequence_number":0,"response":{RESPONSE}}}"#);
    let completed =
        format!(r#"{{"type":"response.completed","sequence_number":1,"response":{RESPONSE}}}"#);
    let events = format!("data: {created}\n\ndata: {completed}\n\n");
    let answer = reply("200 OK", &[("content-type", "text/event-stream")], &events);
    let upstream = serve(answer, Duration::from_millis(1500)).unwrap();
    // only the deployment sets the interval, and only the production generator reads deployments
    let state = installed(
        &format!(
            "model_list:\n  - model_name: gpt-4o\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://{}/v1\n      api_key: sk-provider\n      keepalive_seconds: 1\n",
            upstream.address
        ),
        BTreeMap::new(),
    );
    let request = Request::post("/v1/responses")
        .header("host", "proxy.local")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"model":"gpt-4o","input":"hello","stream":true}"#,
        ))
        .unwrap();
    let response = responses::routes(&state)
        .layer(Extension(master_caller()))
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert_eq!(status, 200, "{text}");
    assert!(text.starts_with(": ping\n\n"), "{text}");
    assert!(text.contains(r#""type":"response.completed""#), "{text}");
    assert_eq!(
        upstream.finish().unwrap().line,
        "POST /v1/responses HTTP/1.1"
    );
}

const VECTOR_SEARCH: &str = "/v1/vector_stores/vs_a/search";
const SEARCHED: &str =
    r#"{"object":"vector_store.search_results.page","search_query":"hello","data":[]}"#;
const CREATED: &str = r#"{"id":"vs_a","name":"notes","object":"vector_store"}"#;
const UNUSED_BASE: &str = "http://127.0.0.1:9";

// one vs-group deployment at the deployed base, the SDK's litellm_settings.api_base at the direct one, and the environment's OpenAI key
fn vector_server(deployed: &str, direct: &str) -> Arc<ServerState> {
    let lookup = BTreeMap::from([(String::from("OPENAI_API_KEY"), String::from("sk-direct"))]);
    installed(
        &format!(
            "model_list:\n  - model_name: vs-group\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_key: sk-deployment\n      api_base: {deployed}\nlitellm_settings:\n  api_base: {direct}\n"
        ),
        lookup,
    )
}

// a search and then a create through the vector store routes, each with the given body fields after its own
async fn search_and_create(state: &Arc<ServerState>, fields: &str) {
    let app = vector_search_routes::routes(state, ProcessorSettings::default());
    let search = format!(r#"{{"query":"hello"{fields}}}"#);
    let (searched, search_bytes) = called(app.clone(), VECTOR_SEARCH, &search).await;
    assert_eq!(searched.status, 200, "{search_bytes:?}");
    let create = format!(r#"{{"name":"notes"{fields}}}"#);
    let (created, create_bytes) = called(app, "/v1/vector_stores", &create).await;
    assert_eq!(created.status, 200, "{create_bytes:?}");
}

fn vector_upstream() -> Serving<Vec<CapturedRequest>> {
    serve_each(vec![
        reply("200 OK", &JSON_HEADERS, SEARCHED),
        reply("200 OK", &JSON_HEADERS, CREATED),
    ])
    .unwrap()
}

// the search and then the create reached this upstream, each with the given bearer key
fn assert_vector_calls(upstream: Serving<Vec<CapturedRequest>>, key: &str) {
    let calls = upstream.finish().unwrap();
    let [search, create] = calls.as_slice() else {
        panic!("the upstream got {} calls", calls.len());
    };
    assert!(
        search.line.contains("/vector_stores/vs_a/search"),
        "{}",
        search.line
    );
    assert!(
        create.line.starts_with("POST /vector_stores "),
        "{}",
        create.line
    );
    let bearer = format!("authorization: bearer {key}");
    assert!(
        search.head.to_ascii_lowercase().contains(&bearer),
        "{}",
        search.head
    );
    assert!(
        create.head.to_ascii_lowercase().contains(&bearer),
        "{}",
        create.head
    );
}

// only the router merges a deployment's litellm_params, so both calls carry its key to its base
#[tokio::test]
async fn vector_model_uses_deployment() {
    let deployed = vector_upstream();
    let state = vector_server(&format!("http://{}", deployed.address), UNUSED_BASE);
    search_and_create(&state, r#","model":"vs-group""#).await;
    assert_vector_calls(deployed, "sk-deployment");
}

// the router's no-model branch is the SDK call itself, over litellm_settings.api_base and the environment's key
#[tokio::test]
async fn vector_without_model_is_direct() {
    let direct = vector_upstream();
    let state = vector_server(UNUSED_BASE, &format!("http://{}", direct.address));
    search_and_create(&state, "").await;
    assert_vector_calls(direct, "sk-direct");
}

// a search's status, the two provider headers the route projects, and its body
async fn limited_search(state: &Arc<ServerState>) -> (StatusCode, [Option<HeaderValue>; 2], Bytes) {
    let app = vector_search_routes::routes(state, ProcessorSettings::default());
    let (head, bytes) = called(app, VECTOR_SEARCH, r#"{"query":"hello"}"#).await;
    let kept =
        ["retry-after", "llm_provider-x-request-id"].map(|name| head.headers.get(name).cloned());
    (head.status, kept, bytes)
}

// the router's no-model branch is the SDK call itself, so an upstream limit answers as the route's own call does, the provider's headers included
#[tokio::test]
async fn vector_router_failure_answers_as_the_sdk_call() {
    let limited = reply(
        "429 Too Many Requests",
        &[
            ("content-type", "application/json"),
            ("retry-after", "17"),
            ("x-request-id", "req-1"),
        ],
        r#"{"error":{"message":"slow down"}}"#,
    );
    let upstream = serve_each(vec![limited.clone(), limited]).unwrap();
    let routed = vector_server(UNUSED_BASE, &format!("http://{}", upstream.address));
    let direct = state_for(&routed.config);
    let routed_answer = limited_search(&routed).await;
    assert_eq!(routed_answer, limited_search(&direct).await);
    assert_eq!(routed_answer.0, StatusCode::TOO_MANY_REQUESTS);
    let expected = [
        HeaderValue::from_static("17"),
        HeaderValue::from_static("req-1"),
    ];
    assert_eq!(routed_answer.1, expected.map(Some));
    assert_eq!(upstream.finish().unwrap().len(), 2);
}
