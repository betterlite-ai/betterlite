#![cfg(test)]

mod vector_read_calls;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Extension;
use axum::http::response::Parts;
use axum::http::{HeaderValue, Request, StatusCode};
use axum::response::Response;
use axum::routing::post;
use axum::serve as serve_http;
use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_core::api::rerank_call::AsyncRerankArgs;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as CapturedRequest;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::{RerankDocument, RerankResponse};
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router_ports::call_ports::call_types::vector::VectorContext;
use betterlite_sdk::call_wrapper::error::class_status;
use betterlite_sdk::call_wrapper::target::CallTarget as _;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::executors::GenericExecutors;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_server_base::auth_context::testing::master_caller;
use futures_util::{StreamExt as _, stream};
use indexmap::IndexMap;
use opentelemetry::Context;
use rstest::rstest;
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::sleep;
use tower::ServiceExt as _;

use super::vector_store::vector_store_router;
use super::{RerankTarget, SdkRuntime, rerank_target};
use crate::api::rerank_routes::RerankRouter as _;
use crate::api::rerank_routes::direct::DirectRerank;
use crate::api::vector_file_routes::processing::ProcessorSettings;
use crate::api::vector_search_routes;
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_calls::{calls_over, router_calls};
use crate::app::inference::router_completion::{proxy_seam, router_completion};
use crate::messages_call::plan::route_input;
use crate::proxy_router::handle::RouterHandle;
use crate::proxy_router::tests::router_over;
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

fn installed(source: &str, lookup: BTreeMap<String, String>) -> Arc<ServerState> {
    let config = ConfigLoader { lookup }.load(source).unwrap();
    let state = state_for(&config);
    assert!(
        state
            .shared
            .router
            .install_from_config(&config, false, RouterConstruction::default())
            .unwrap()
    );
    state
}

#[rstest]
#[case::blocked(
    "openai/text-embedding-3-small",
    "    model_info: {blocked: true}",
    None
)]
#[case::project(
    "watsonx/cross-encoder/ms-marco-minilm-l-12-v2",
    "      project_id: project-fixture",
    Some("model_list.0.litellm_params.project_id")
)]
fn unsupported_deployment_keys(
    #[case] model: &str,
    #[case] field: &str,
    #[case] unsupported_path: Option<&str>,
) {
    let source = format!(
        "model_list:\n  - model_name: group\n    litellm_params:\n      model: {model}\n{field}\n"
    );
    let loaded = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source);
    if let Some(path) = unsupported_path {
        assert!(matches!(loaded, Err(ConfigError::Unsupported { paths }) if paths == [path]));
    } else {
        let deployments = loaded.unwrap().sections.model_info_v1.deployments;
        assert!(matches!(deployments.as_slice(), [deployment] if deployment.blocked));
    }
}

// A complete live catalog row, independent of the file-backed deployment used by the server.
fn live_deployment(config: &Config, source: &str) -> Arc<ServerState> {
    let row = serde_json::from_str::<ModelEntry>(source).unwrap();
    let state = state_for(config);
    assert!(state.shared.router.install(router_over(config, vec![row])));
    state
}

// A retryable 500 can be shuffled back to the same deployment unless the failure cools it.
fn retry_server(address: SocketAddr) -> Arc<ServerState> {
    installed(
        &format!(
            "model_list:
  - model_name: primary
    model_info: {{id: first-rerank}}
    litellm_params: {{model: hosted_vllm/first-rerank, api_base: 'http://{address}'}}
  - model_name: primary
    model_info: {{id: second-rerank}}
    litellm_params: {{model: hosted_vllm/second-rerank, api_base: 'http://{address}'}}
router_settings:
  routing_strategy: simple-shuffle
  num_retries: 1
  allowed_fails: 0
  cooldown_time: 60"
        ),
        BTreeMap::new(),
    )
}

#[derive(Deserialize)]
struct Attempt {
    model: String,
}

#[tokio::test]
async fn rerank_retries_the_next_deployment() {
    let upstream = serve_each(vec![
        reply(
            "500 Internal Server Error",
            &JSON_HEADERS,
            r#"{"error":"upstream broke"}"#,
        ),
        reply("200 OK", &JSON_HEADERS, RERANKED),
    ])
    .unwrap();
    let state = retry_server(upstream.address);
    let (status, bytes) = reranked(rerank::routes(&state), RERANK_BODY).await;
    assert_eq!(status, 200, "{bytes:?}");
    let calls = upstream.finish().unwrap();
    let [failed, retried] = calls.as_slice() else {
        panic!("expected two attempts");
    };
    let models = [failed, retried].map(|call| {
        let payload: Attempt = serde_json::from_str(&call.body).unwrap();
        payload.model
    });
    let runtime = state.token_limits.as_ref().unwrap();
    let [failed_id, retried_id] = &models;
    assert_eq!(
        runtime.cooldowns.local_cooling_ids(&models).unwrap(),
        [failed_id.as_str()]
    );
    assert_eq!(runtime.counters.failures_for_minute(failed_id), 1);
    assert_eq!(runtime.counters.successes_for_minute(retried_id), 1);
    let mut ordered = models;
    ordered.sort_unstable();
    assert_eq!(ordered, ["first-rerank", "second-rerank"]);
}

#[tokio::test]
async fn rerank_follows_the_users_fallbacks() {
    let upstream = serve_each(vec![
        reply("500 fixture", &JSON_HEADERS, r#"{"error":"unavailable"}"#),
        reply("200 fixture", &JSON_HEADERS, RERANKED),
    ])
    .unwrap();
    let proxy = serve(
        reply("200 fixture", &JSON_HEADERS, RERANKED),
        Duration::ZERO,
    )
    .unwrap();
    let state = single_server("", &format!("http://{}", proxy.address));
    state.shared.live_secrets.environment.lock().await.insert(
        "HOSTED_VLLM_API_BASE".to_owned(),
        format!("http://{}", upstream.address),
    );
    let body = r#"{
        "model":"primary", "query":"q", "documents":["a","b"],
        "user_config":{
            "num_retries":0, "fallbacks":[{"primary":["secondary"]}],
            "model_list":[
                {"model_name":"primary","litellm_params":{"model":"hosted_vllm/first"}},
                {"model_name":"secondary","litellm_params":{"model":"hosted_vllm/second"}}
            ]
        }
    }"#;
    let (status, bytes) = reranked(rerank::routes(&state), body).await;
    assert_eq!(status, 200, "{bytes:?}");
    let calls = upstream.finish().unwrap();
    let [first, second] = calls.as_slice() else {
        panic!("expected both user deployments");
    };
    assert!(first.body.contains("first"));
    assert!(second.body.contains("second"));
    assert!(matches!(proxy.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn rerank_uses_fallback_group() {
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

// A delay before the HTTP headers would exercise only the first-byte timer.
async fn quiet_response() -> Response {
    let created = stream::once(async {
        Ok::<_, Infallible>(format!(
            "data: {{\"type\":\"response.created\",\"sequence_number\":0,\"response\":{RESPONSE}}}\n\n"
        ))
    });
    let completed = stream::once(async {
        sleep(Duration::from_millis(1500)).await;
        Ok::<_, Infallible>(format!(
            "data: {{\"type\":\"response.completed\",\"sequence_number\":1,\"response\":{RESPONSE}}}\n\n"
        ))
    });
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(created.chain(completed)))
        .unwrap()
}

#[tokio::test]
async fn responses_quiet_upstream_gets_a_ping() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let app = Router::new().route("/v1/responses", post(quiet_response));
        serve_http(listener, app).await.unwrap();
    });
    let state = installed(
        &format!(
            "model_list:
  - model_name: gpt-4o
    litellm_params:
      model: openai/gpt-4o
      api_base: http://{address}/v1
      api_key: sk-provider
      keepalive_seconds: 1"
        ),
        BTreeMap::new(),
    );
    let (head, bytes) = called(
        responses::routes(&state),
        "/v1/responses",
        r#"{"model":"gpt-4o","input":"hello","stream":true}"#,
    )
    .await;
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert_eq!(head.status, StatusCode::OK, "{text}");
    // The first-byte timer can also ping before response.created on a busy server.
    let (_, started) = text
        .split_once(r#""type":"response.created""#)
        .expect(&text);
    let (between, _) = started
        .split_once(r#""type":"response.completed""#)
        .expect(&text);
    assert!(between.contains("\n\n: ping\n\n"), "{text}");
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
    let direct = serve(
        reply("400 Bad Request", &JSON_HEADERS, "{}"),
        Duration::ZERO,
    )
    .unwrap();
    let state = vector_server(
        &format!("http://{}", deployed.address),
        &format!("http://{}", direct.address),
    );
    search_and_create(&state, r#","model":"vs-group""#).await;
    assert_vector_calls(deployed, "sk-deployment");
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
}

// the router's no-model branch is the SDK call itself, over litellm_settings.api_base and the environment's key
#[tokio::test]
async fn vector_without_model_is_direct() {
    let direct = vector_upstream();
    let deployed = serve(
        reply("400 Bad Request", &JSON_HEADERS, "{}"),
        Duration::ZERO,
    )
    .unwrap();
    let state = vector_server(
        &format!("http://{}", deployed.address),
        &format!("http://{}", direct.address),
    );
    search_and_create(&state, "").await;
    assert_vector_calls(direct, "sk-direct");
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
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

// Observe the context the SDK would use for a router-managed embedding model.
struct SearchContext;

#[async_trait]
impl GenericCallExecutor for SearchContext {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        assert_eq!(request.call_type, "avector_store_search");
        assert!(!request.args.contains_key("router"));
        assert!(
            !request
                .args
                .contains_key("_direct_vector_store_embedding_executor")
        );
        let scope = Context::current();
        let vector = scope.get::<VectorContext>().unwrap();
        Ok(GenericOutcome::Json(Json::Bool(vector.router.is_some())))
    }
}

#[rstest]
#[case::absent("", true)]
#[case::null(r#","model":null"#, true)]
#[case::deployment(r#","model":"vs-group""#, false)]
#[tokio::test]
async fn vector_search_context(#[case] fields: &str, #[case] direct: bool) {
    let state = vector_server(UNUSED_BASE, UNUSED_BASE);
    let seam = proxy_seam(&state).unwrap();
    let mut calls = calls_over(&state, &seam, router_completion(&state).unwrap()).unwrap();
    let table = Arc::get_mut(&mut calls.call_types).unwrap();
    table.executors = GenericExecutors::new(vec![(
        "avector_store_search".to_owned(),
        Arc::new(SearchContext),
    )])
    .unwrap();
    state.shared.router_calls.get_or_init(|| calls);
    let router = vector_store_router(&state);
    let body = format!(
        r#"{{"query":"hello","vector_store_id":"vs_a","router":"caller","_direct_vector_store_embedding_executor":"caller"{fields}}}"#
    );
    let data = serde_json::from_str(&body).unwrap();
    let input = route_input("avector_store_search", &data, false, None);
    let result = router.search(data, &input).await.unwrap().unwrap();
    assert_eq!(result, Json::Bool(direct));
}

async fn empty_target() -> (Arc<ServerState>, RerankTarget) {
    let mut loading = JoinSet::new();
    loading.spawn_blocking(empty_config);
    let state = state_for(&loading.join_next().await.unwrap().unwrap());
    let start = Instant::now();
    let target = rerank_target(&state, Arc::new(SdkRuntime { start })).unwrap();
    (state, target)
}

#[tokio::test]
async fn rerank_retry_requires_query() {
    let (_state, target) = empty_target().await;
    let body = r#"{"model":"hosted_vllm/primary-rerank","documents":["a"]}"#;
    let request = serde_json::from_str(body).unwrap();
    let error = target.retry(request, None).await.unwrap_err();
    assert!(error.to_string().contains("query"), "{error}");
    let empty = IndexMap::new();
    assert!(target.cache_attempt(&empty, None, "m").await.is_none());
    assert!(target.cache.get().is_none());
}

#[tokio::test]
async fn rerank_targets_share_cache() {
    let (state, target) = empty_target().await;
    assert!(Arc::ptr_eq(&target.cache, &state.shared.chat_calls.1));
}

#[tokio::test]
async fn rerank_attempt_uses_log() {
    let upstream = serve(reply("200 OK", &JSON_HEADERS, RERANKED), Duration::ZERO).unwrap();
    let base = format!("http://{}", upstream.address);
    let state = single_server("", &base);
    let args = format!(
        r#"{{"model":"hosted_vllm/primary-rerank","query":"q","documents":["a","b"],"api_base":"{base}","litellm_call_id":"argument-id"}}"#
    );
    let request = GenericRequest {
        call_type: "arerank".to_owned(),
        args: serde_json::from_str(&args).unwrap(),
        logging: Some(logging(12.0_f64)),
        caller: None,
    };
    let calls = router_calls(&state).unwrap();
    let executor = calls.call_types.executors.executor("arerank").unwrap();
    let GenericOutcome::Json(Json::Object(body)) = executor.call(request).await.unwrap() else {
        panic!("expected a rerank response");
    };
    let Some(Json::Object(hidden)) = body.get("_hidden_params") else {
        panic!("expected hidden parameters");
    };
    assert_eq!(
        hidden.get("litellm_call_id"),
        Some(&Json::Text("state-call".to_owned()))
    );
    assert_eq!(
        hidden.get("litellm_model_name"),
        Some(&Json::Text("hosted_vllm/primary-rerank".to_owned()))
    );
    assert!(matches!(hidden.get("_response_ms"), Some(Json::Number(_))));
    assert!(upstream.finish().unwrap().body.contains("primary-rerank"));
}

#[rstest]
#[case::search(
    "avector_store_search",
    r#"{"vector_store_id":"vs_a","query":"hello"}"#,
    SEARCHED
)]
#[case::create("avector_store_create", r#"{"name":"notes"}"#, CREATED)]
#[tokio::test]
async fn vector_attempt_uses_log(#[case] name: &str, #[case] args: &str, #[case] answer: &str) {
    let upstream = serve(reply("200 OK", &JSON_HEADERS, answer), Duration::ZERO).unwrap();
    let state = vector_server(UNUSED_BASE, &format!("http://{}", upstream.address));
    let handle = logging(0.0_f64);
    let request = GenericRequest {
        call_type: name.to_owned(),
        args: serde_json::from_str(args).unwrap(),
        logging: Some(handle.clone()),
        caller: None,
    };
    let calls = router_calls(&state).unwrap();
    let executor = calls.call_types.executors.executor(name).unwrap();
    let GenericOutcome::Json(Json::Object(body)) = executor.call(request).await.unwrap() else {
        panic!("expected a vector store response");
    };
    assert!(!body.contains_key("_hidden_params"));
    assert!(
        handle
            .state
            .lock()
            .unwrap()
            .response_timing_metrics
            .contains_key("_response_ms")
    );
    assert!(upstream.finish().unwrap().line.contains("/vector_stores"));
}

#[tokio::test]
async fn vector_pins_deployment_name() {
    let deployed = vector_upstream();
    let state = vector_server(&format!("http://{}", deployed.address), UNUSED_BASE);
    search_and_create(&state, r#","model":"openai/text-embedding-3-small""#).await;
    assert_vector_calls(deployed, "sk-deployment");
}

#[tokio::test]
async fn rerank_blocked() {
    let state = live_deployment(
        &empty_config(),
        r#"{
            "model_name": "primary",
            "model_info": {"id": "first", "blocked": true},
            "litellm_params": {"model": "hosted_vllm/primary-rerank", "api_base": "http://127.0.0.1:9"}
        }"#,
    );
    let (status, bytes) = reranked(rerank::routes(&state), RERANK_BODY).await;
    assert_eq!(status, 403, "{bytes:?}");
}

#[rstest]
#[case::search(VECTOR_SEARCH, r#"{"query":"hello","model":"paused"}"#)]
#[case::create("/v1/vector_stores", r#"{"name":"notes","model":"paused"}"#)]
#[tokio::test]
async fn vector_blocked_group(#[case] path: &str, #[case] body: &str) {
    let state = live_deployment(
        &empty_config(),
        r#"{
            "model_name": "paused",
            "model_info": {"id": "paused-one", "blocked": true},
            "litellm_params": {
                "model": "openai/text-embedding-3-small",
                "api_base": "http://127.0.0.1:9",
                "api_key": "sk-deployment"
            }
        }"#,
    );
    let app = vector_search_routes::routes(&state, ProcessorSettings::default());
    let (head, bytes) = called(app, path, body).await;
    assert_eq!(head.status, StatusCode::FORBIDDEN, "{bytes:?}");
}

// Scenario environments cannot expand the upstream address, so exercise os.environ at the config loader here.
fn watsonx_config(address: SocketAddr) -> Config {
    let lookup = BTreeMap::from([("CLOUD_API_BASE".to_owned(), format!("http://{address}"))]);
    ConfigLoader { lookup }
        .load(
            "model_list:
  - model_name: cloud-rerank
    litellm_params:
      model: watsonx/cross-encoder/ms-marco-minilm-l-12-v2
      api_base: os.environ/CLOUD_API_BASE
      api_key: sk-watsonx-fixture
router_settings:
  num_retries: 0",
        )
        .unwrap()
}

fn watsonx_server(address: SocketAddr, project: Option<&str>) -> Arc<ServerState> {
    let config = watsonx_config(address);
    let base = config
        .model_list
        .first()
        .unwrap()
        .litellm_params
        .api_base
        .as_deref()
        .unwrap();
    let project_field = project.map_or_else(String::new, |id| format!(r#","project_id":"{id}""#));
    let state = live_deployment(
        &config,
        &format!(
            r#"{{
                "model_name": "cloud-rerank",
                "litellm_params": {{
                    "model": "watsonx/cross-encoder/ms-marco-minilm-l-12-v2",
                    "api_base": "{base}",
                    "api_key": "sk-watsonx-fixture"{project_field}
                }}
            }}"#
        ),
    );
    state
        .shared
        .live_secrets
        .environment
        .try_lock()
        .unwrap()
        .insert(
            "WATSONX_TOKEN".to_owned(),
            "watsonx-fixture-token".to_owned(),
        );
    state
}

#[tokio::test]
async fn rerank_missing_project() {
    let upstream = serve(
        reply("400 Bad Request", &JSON_HEADERS, "{}"),
        Duration::ZERO,
    )
    .unwrap();
    let state = watsonx_server(upstream.address, None);
    let body = r#"{"model":"cloud-rerank","query":"q","documents":["a","b"]}"#;
    let (status, bytes) = reranked(rerank::routes(&state), body).await;
    assert_eq!(status, 401, "{bytes:?}");
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn rerank_watsonx_env_base() {
    let answer = r#"{"id":"rerank-fixed","results":[{"index":1,"score":0.9,"input":{"text":"b"}},{"index":0,"score":0.1,"input":{"text":"a"}}],"input_token_count":7}"#;
    let upstream = serve(reply("200 OK", &JSON_HEADERS, answer), Duration::ZERO).unwrap();
    let state = watsonx_server(upstream.address, Some("project-fixture"));
    let body = r#"{"model":"cloud-rerank","query":"q","documents":["a","b"],"top_n":1,"return_documents":true,"max_tokens_per_doc":16}"#;
    let (status, bytes) = reranked(rerank::routes(&state), body).await;
    assert_eq!(status, 200, "{bytes:?}");
    let sent = upstream.finish().unwrap();
    assert_eq!(
        sent.line,
        "POST /ml/v1/text/rerank?version=2024-03-13 HTTP/1.1"
    );
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer watsonx-fixture-token")
    );
    let expected = r#"{"query":"q","inputs":[{"text":"a"},{"text":"b"}],"model_id":"cross-encoder/ms-marco-minilm-l-12-v2","project_id":"project-fixture","parameters":{"return_options":{"top_n":1,"inputs":true},"truncate_input_tokens":16}}"#;
    assert_eq!(
        serde_json::from_str::<Json>(&sent.body).unwrap(),
        serde_json::from_str::<Json>(expected).unwrap()
    );
}

#[tokio::test]
async fn rerank_watsonx_provider_error() {
    let refused = reply(
        "400 Bad Request",
        &JSON_HEADERS,
        r#"{"errors":[{"code":"invalid_input_argument","message":"the inputs are not valid"}],"trace":"rerank-trace-fixed","status_code":400}"#,
    );
    let upstream = serve(refused, Duration::ZERO).unwrap();
    let state = watsonx_server(upstream.address, Some("project-fixture"));
    let body = r#"{"model":"cloud-rerank","query":"q","documents":["a","b"]}"#;
    let (status, bytes) = reranked(rerank::routes(&state), body).await;
    assert_eq!(status, 400, "{bytes:?}");
    let sent = upstream.finish().unwrap();
    // arerank leaves return_documents unset, so the provider gets no return_options.
    let expected = r#"{"query":"q","inputs":[{"text":"a"},{"text":"b"}],"model_id":"cross-encoder/ms-marco-minilm-l-12-v2","project_id":"project-fixture"}"#;
    assert_eq!(
        serde_json::from_str::<Json>(&sent.body).unwrap(),
        serde_json::from_str::<Json>(expected).unwrap()
    );
}

#[tokio::test]
async fn vector_rejects_user_config() {
    let upstream = serve(reply("200 OK", &JSON_HEADERS, SEARCHED), Duration::ZERO).unwrap();
    let base = format!("http://{}", upstream.address);
    let state = vector_server(&base, &base);
    let router = vector_store_router(&state);
    let search = serde_json::from_str(
        r#"{"vector_store_id":"vs_a","query":"hello","model":"vs-group","user_config":{"model_list":[]}}"#,
    )
    .unwrap();
    let lookup = route_input("avector_store_search", &search, false, None);
    let search_error = router.search(search, &lookup).await.unwrap().unwrap_err();
    assert_eq!(class_status(&search_error.class()), Some(400));
    assert_eq!(
        search_error.to_string(),
        "user_config is not supported on avector_store_search"
    );
    let create = serde_json::from_str(r#"{"name":"notes","user_config":{}}"#).unwrap();
    let insert = route_input("avector_store_create", &create, false, None);
    let create_error = router.create(create, &insert).await.unwrap().unwrap_err();
    assert_eq!(class_status(&create_error.class()), Some(400));
    assert_eq!(
        create_error.to_string(),
        "user_config is not supported on avector_store_create"
    );
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn vector_empty_router() {
    let direct = vector_upstream();
    let state = installed(
        &format!(
            "model_list: []\nlitellm_settings:\n  api_base: http://{}\n",
            direct.address
        ),
        BTreeMap::from([("OPENAI_API_KEY".to_owned(), "sk-direct".to_owned())]),
    );
    let router = vector_store_router(&state);
    let search = serde_json::from_str(r#"{"vector_store_id":"vs_a","query":"hello"}"#).unwrap();
    let create = serde_json::from_str(r#"{"name":"notes"}"#).unwrap();
    let lookup = route_input("avector_store_search", &search, false, None);
    let insert = route_input("avector_store_create", &create, false, None);
    router.search(search, &lookup).await.unwrap().unwrap();
    router.create(create, &insert).await.unwrap().unwrap();
    assert_vector_calls(direct, "sk-direct");
}

#[tokio::test]
async fn rerank_empty_router() {
    let state = installed("model_list: []\n", BTreeMap::new());
    let (status, bytes) = reranked(rerank::routes(&state), MISSING_BODY).await;
    assert_eq!(status, 400, "{bytes:?}");
    let refusal: Refusal = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(refusal.error.message, MISSING);
}
