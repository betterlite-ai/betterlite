mod direct;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    Router,
    body::Body,
    extract::State,
    http::{HeaderMap, Request, StatusCode, Uri},
};
use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_core::caching::lookup::json::cache_value_json;
use betterlite_models::decisions::{Extra, Json};
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_sdk::call_wrapper::error::class_status;
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_completion::types::Selection;
use betterlite_server_ops::semantic_cache::SemanticBackend;
use rstest::rstest;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::sleep;
use tower::ServiceExt as _;

use super::support::cache_params;
use crate::app::inference::response_cache::step::{AttemptInput, CallTarget, ResponseCacheStep};
use crate::app::inference::response_cache::tests::{chat_dict, deployment};
use crate::app::inference::response_cache::{Found, stored_chat};
use crate::app::inference::router_calls::router_calls;
use crate::cache_settings_update::manager::CacheReinit as _;
use crate::routes::embeddings::embedding_routes;
use crate::routes::tests::state_in;
use crate::shared_ports::cache::embedding::client_request;
use crate::state::ServerState;

const DIRECT_MODEL: &str = "text-embedding-3-small";

fn direct_mock_id() -> String {
    let identity = format!("{DIRECT_MODEL}model{DIRECT_MODEL}");
    hex::encode(Sha256::digest(identity.as_bytes()))
}

#[derive(Clone, Default)]
struct Recording(Arc<Mutex<Vec<RecordedRequest>>>);

struct RecordedRequest {
    uri: Uri,
    body: String,
    headers: HeaderMap,
}

async fn record(
    State(seen): State<Recording>,
    uri: Uri,
    headers: HeaderMap,
    body: String,
) -> (StatusCode, &'static str) {
    let path = uri.path();
    inspect_embedding(path, &headers, &body);
    if path == "/embeddings" && body.contains("slow embedding") {
        sleep(Duration::from_millis(250)).await;
    }
    if path == "/direct/embeddings" {
        assert_eq!(headers["authorization"], "Bearer direct-key");
        assert!(body.contains("text-embedding-3-small"));
        assert!(!body.contains("direct-key"));
        if body.contains("reject direct") {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                r#"{"error":{"message":"embedding capacity reached","type":"rate_limit_error"}}"#,
            );
        }
    }
    let response = match path {
        "/backup/embeddings" | "/openai/deployments/embed-up/embeddings" | "/nim/embeddings" => {
            r#"{"object":"list","model":"spare","data":[{"object":"embedding","index":0,"embedding":[1.25]}],"usage":{"total_tokens":1,"prompt_tokens":1}}"#
        }
        "/embeddings" => {
            r#"{"object":"list","model":"text-embedding-3-large","data":[{"object":"embedding","index":0,"embedding":[0.5]}],"usage":{"total_tokens":1,"prompt_tokens":1}}"#
        }
        "/direct/embeddings" => {
            r#"{"object":"list","model":"text-embedding-3-small","data":[{"object":"embedding","index":0,"embedding":[2.5]}],"usage":{"total_tokens":1,"prompt_tokens":1}}"#
        }
        "/collections/books/exists" => r#"{"result":{"exists":true}}"#,
        "/collections/books/points/search" => r#"{"result":[]}"#,
        _ => "{}",
    };
    seen.0
        .lock()
        .unwrap()
        .push(RecordedRequest { uri, body, headers });
    (StatusCode::OK, response)
}

fn inspect_embedding(path: &str, headers: &HeaderMap, body: &str) {
    match path {
        "/embeddings" => {
            assert_eq!(headers["authorization"], "Bearer healthy");
            assert!(body.contains("text-embedding-3-large"));
        }
        "/backup/embeddings" => {
            assert_eq!(headers["authorization"], "Bearer backup-key");
            assert!(body.contains("spare"));
        }
        "/openai/deployments/embed-up/embeddings" => {
            let wire: Extra = serde_json::from_str(body).unwrap();
            assert!(!wire.contains_key("api_type"));
            assert!(!body.contains("azure-embed-token"));
            assert!(!body.contains("distinctive-azure-header"));
            assert!(!body.contains("distinctive-azure-default-header"));
        }
        "/nim/embeddings" => {
            assert_eq!(headers["authorization"], "Bearer nim-embed-key");
        }
        _ => {}
    }
}

struct Gateway {
    state: Arc<ServerState>,
    seen: Recording,
    base: String,
    _servers: JoinSet<()>,
}

#[derive(Deserialize)]
struct RawModels {
    model_list: Vec<ModelEntry>,
}

async fn gateway() -> Gateway {
    gateway_with_timeout(5.0_f64).await
}

async fn gateway_with_timeout(startup_timeout: f64) -> Gateway {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Recording::default();
    let router = Router::new().fallback(record).with_state(seen.clone());
    let mut servers = JoinSet::new();
    servers.spawn(async move { axum::serve(listener, router).await.unwrap() });
    let state = installed_router(&base, startup_timeout);
    Gateway {
        state,
        seen,
        base,
        _servers: servers,
    }
}

fn router_source(base: &str, startup_timeout: f64) -> String {
    let extra_rows = additional_embedding_rows(base);
    format!(
        "
model_list:
  - model_name: embed
    model_info: {{id: unavailable}}
    litellm_params: {{model: openai/first, api_key: unavailable, api_base: 'http://127.0.0.1:1', weight: 0}}
  - model_name: embed
    model_info: {{id: serving}}
    litellm_params:
      model: openai/text-embedding-3-large
      api_key: healthy
      api_base: '{base}'
      weight: 1
      max_parallel_requests: 1
      timeout: {startup_timeout}
      oci_key: distinctive-cache-test-private-key
      ttl: 30
      fallbacks: [{{embed: [backup]}}]
      headers: {{X-ApiKey: distinctive-cache-test-private-key}}
      default_headers: {{X-ApiKey: distinctive-cache-test-default-key}}
      dimensions: 99
      user: fixture-user
      encoding_format: float
  - model_name: backup
    model_info: {{id: spare}}
    litellm_params: {{model: openai/spare, api_key: backup-key, api_base: '{base}/backup', default_headers: {{X-ApiKey: distinctive-cache-test-default-key}}}}
{extra_rows}
router_settings:
  routing_strategy: simple-shuffle
  fallbacks: [{{embed: [backup]}}]
litellm_settings:
  api_base: '{base}/direct'
  api_key: direct-key
"
    )
}

fn additional_embedding_rows(base: &str) -> String {
    let mock_id = direct_mock_id();
    format!(
        "  - model_name: unrelated
    model_info: {{id: '{mock_id}'}}
    litellm_params: {{model: openai/other, mock_response: [9.5]}}
  - model_name: azure-embed
    model_info: {{id: azure-embedding}}
    litellm_params:
      model: azure/embed-up
      api_base: '{base}'
      api_key: azure-embed-key
      azure_ad_token: azure-embed-token
      api_type: azure_ad
      api_version: '2024-10-21'
      headers: {{ocp-apim-subscription-key: original, X-ApiKey: distinctive-azure-header}}
      default_headers: {{X-ApiKey: distinctive-azure-default-header}}
      extra_headers: {{Ocp-Apim-Subscription-Key: overridden, X-Extra: extra-value}}
  - model_name: nim-embed
    model_info: {{id: nim-embedding}}
    litellm_params: {{model: nvidia_nim/nvidia/nv-embedqa-e5-v5, api_base: '{base}/nim', api_key: nim-embed-key, input_type: query, truncate: END}}"
    )
}

fn installed_router(base: &str, startup_timeout: f64) -> Arc<ServerState> {
    let source = router_source(base, startup_timeout);
    let environment = BTreeMap::from([("AZURE_API_VERSION".to_owned(), "2024-06-01".to_owned())]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&source)
    .unwrap();
    let raw: RawModels = serde_saphyr::from_str(&source).unwrap();
    let mut parts = RouterParts::from_config(&config, true, RouterConstruction::default());
    parts.entries = raw.model_list;
    let state = state_in(&config, environment);
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    router_calls(&state).unwrap();
    state
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_routes_search_and_store_to_the_available_deployment() {
    let gateway = gateway().await;
    let shared = &gateway.state.shared;
    let base = &gateway.base;
    let params = cache_params(&format!(
        r#"{{"type":"qdrant-semantic","qdrant_api_base":"{base}",
        "qdrant_collection_name":"books","similarity_threshold":1,
        "qdrant_semantic_cache_embedding_model":"embed"}}"#
    ));
    shared.cache_reinit.init_cache(&params).unwrap();
    gateway.seen.0.lock().unwrap().clear();
    let step = ResponseCacheStep::new(&gateway.state).unwrap();
    let data = serde_json::from_str(
        r#"{"messages":[{"role":"user","content":"read me"}],"caching":true}"#,
    )
    .unwrap();
    let mut attempt = step
        .begin(AttemptInput {
            call_type: CachingSupportedCallType::Acompletion,
            target: CallTarget::Routed(&deployment()),
            data: &data,
            logging: None,
        })
        .unwrap();
    assert!(matches!(attempt.found().await, Found::Miss));
    let Json::Object(body) = cache_value_json(&chat_dict("saved answer")) else {
        panic!("expected chat body")
    };
    attempt
        .write(&stored_chat(body), &attempt.handler.request_kwargs)
        .unwrap();
    shared.cache_writes.wait_idle().await;
    let seen = gateway.seen.0.lock().unwrap();
    assert_eq!(seen.len(), 4);
    assert_eq!(seen[0].uri.path(), "/embeddings");
    assert!(seen[0].body.contains("read me"));
    assert_eq!(seen[1].uri.path(), "/collections/books/points/search");
    assert_eq!(seen[2].uri, seen[0].uri);
    assert_eq!(seen[2].body, seen[0].body);
    assert_eq!(seen[3].uri.path(), "/collections/books/points");
    assert!(seen[3].body.contains("saved answer"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_embedding_batch_reads_only_keys() {
    let gateway = gateway().await;
    let _backend = init_redis(&gateway);
    let step = ResponseCacheStep::new(&gateway.state).unwrap();
    let data = serde_json::from_str(r#"{"input":["one","two"],"caching":true}"#).unwrap();
    let mut attempt = step
        .begin(AttemptInput {
            call_type: CachingSupportedCallType::Aembedding,
            target: CallTarget::Routed(&deployment()),
            data: &data,
            logging: None,
        })
        .unwrap();
    assert!(matches!(attempt.found().await, Found::Miss));
    assert!(gateway.seen.0.lock().unwrap().is_empty());
    let single = serde_json::from_str(r#"{"input":"one","caching":true}"#).unwrap();
    let mut control = step
        .begin(AttemptInput {
            call_type: CachingSupportedCallType::Embedding,
            target: CallTarget::Routed(&deployment()),
            data: &single,
            logging: None,
        })
        .unwrap();
    assert!(matches!(control.found().await, Found::Miss));
    let seen = gateway.seen.0.lock().unwrap();
    assert!(seen[0].body.contains("one"));
}

fn init_redis(gateway: &Gateway) -> Arc<SemanticBackend> {
    let shared = &gateway.state.shared;
    let params = cache_params(
        r#"{"type":"redis-semantic","redis_url":"redis://127.0.0.1:1",
        "similarity_threshold":1,"redis_semantic_cache_embedding_model":"embed",
        "semantic_cache_embedding_timeout":3}"#,
    );
    shared.cache_reinit.init_cache(&params).unwrap();
    shared.response_cache.snapshot().unwrap().1.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cache_embeds_a_direct_model_through_the_gateway() {
    let gateway = gateway().await;
    assert!(
        gateway
            .state
            .executor
            .mock
            .responses
            .contains_key(&direct_mock_id())
    );
    let shared = &gateway.state.shared;
    let params = cache_params(
        r#"{"type":"redis-semantic","redis_url":"redis://127.0.0.1:1",
        "similarity_threshold":1,"redis_semantic_cache_embedding_model":"text-embedding-3-small"}"#,
    );
    shared.cache_reinit.init_cache(&params).unwrap();
    let backend = shared.response_cache.snapshot().unwrap().1.unwrap();
    let SemanticBackend::Redis(cache, _) = backend.as_ref() else {
        panic!("expected Redis")
    };
    assert_eq!(
        cache.embedder.embed("direct prompt", None).await.unwrap(),
        [2.5_f32]
    );
    let seen = gateway.seen.0.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].uri.path(), "/direct/embeddings");
    assert!(seen[0].body.contains("direct prompt"));
}

#[tokio::test]
async fn cache_executor_preserves_gateway_failure_status_and_text() {
    let gateway = gateway().await;
    let executor = gateway
        .state
        .shared
        .cache_reinit
        .deps
        .embedding
        .get()
        .unwrap();
    let request = GenericRequest {
        call_type: "aembedding".to_owned(),
        args: serde_json::from_str(r#"{"model":"text-embedding-3-small","input":"reject direct"}"#)
            .unwrap(),
        logging: None,
        caller: None,
    };
    let Err(error) = executor.call(request).await else {
        panic!("expected gateway rate limit")
    };
    assert_eq!(class_status(&error.class()), Some(429_u16));
    assert!(error.to_string().contains("embedding capacity reached"));
}

#[test]
fn cache_embedding_request_omits_secrets_and_controls() {
    let args = serde_json::from_str(
        r#"{"model":"actual","input":"dimension test","metadata":{"semantic-cache-embedding":true,
        "user_api_key":"distinctive-cache-test-private-key"},
        "azure_ad_token":"distinctive-cache-test-private-key","vertex_credentials":"distinctive-cache-test-private-key",
        "vertex_ai_credentials":"distinctive-cache-test-private-key","oci_key":"distinctive-cache-test-private-key",
        "headers":{"Ocp-Apim-Subscription-Key":"distinctive-cache-test-private-key"},
        "extra_headers":{"X-ApiKey":"distinctive-cache-test-private-key"},
        "default_headers":{"X-ApiKey":"distinctive-cache-test-default-key"},"api_type":"azure_ad",
        "dimensions":99,"user":"fixture-user","encoding_format":"base64","drop_params":true,
        "extra_body":{"params":[{"input_type":"query","oci_key":"distinctive-cache-test-private-key",
        "headers":{"X-ApiKey":"distinctive-cache-test-private-key"}}]},
        "ttl":30,"fallbacks":[{"embed":["backup"]}],"timeout":5}"#,
    )
    .unwrap();
    let request = client_request(&args).unwrap();
    let expected =
        EmbeddingRequest::parse(br#"{"model":"actual","input":"dimension test"}"#).unwrap();
    assert_eq!(request, expected);
    let body = serde_json::to_string(&request).unwrap();
    assert!(!body.contains("distinctive-cache-test-default-key"));
    let debug = format!("{request:?}");
    assert!(!debug.contains("distinctive-cache-test-default-key"));
    assert!(!debug.contains("distinctive-cache-test-private-key"));
}

#[rstest]
#[case::openai("backup", "/backup/embeddings")]
#[case::azure("azure-embed", "/openai/deployments/embed-up/embeddings")]
#[case::nvidia("nim-embed", "/nim/embeddings")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cache_embedding_matches_the_inbound_route(#[case] model: &str, #[case] endpoint: &str) {
    let gateway = gateway().await;
    let state = &gateway.state;
    let routes = embedding_routes(
        Arc::clone(&state.executor),
        None,
        None,
        state.embedding_runtimes(),
    );
    let inbound = Request::post("/v1/embeddings")
        .header("content-type", "application/json")
        .body(Body::from(format!(
            r#"{{"model":"{model}","input":"same prompt"}}"#
        )))
        .unwrap();
    assert_eq!(
        routes.oneshot(inbound).await.unwrap().status(),
        StatusCode::OK
    );
    let params = cache_params(&format!(
        r#"{{"type":"redis-semantic","redis_url":"redis://127.0.0.1:1",
        "similarity_threshold":1,"redis_semantic_cache_embedding_model":"{model}"}}"#,
    ));
    let shared = &state.shared;
    shared.cache_reinit.init_cache(&params).unwrap();
    let backend = shared.response_cache.snapshot().unwrap().1.unwrap();
    let SemanticBackend::Redis(cache, _) = backend.as_ref() else {
        panic!("expected Redis")
    };
    assert_eq!(
        cache.embedder.embed("same prompt", None).await.unwrap(),
        [1.25_f32]
    );
    let seen = gateway.seen.0.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].uri.path(), endpoint);
    assert_eq!(seen[0].uri, seen[1].uri);
    assert_eq!(seen[0].headers, seen[1].headers);
    assert_eq!(seen[0].body, seen[1].body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dimension_probe_omits_deployment_secrets_and_controls() {
    let gateway = gateway().await;
    let backend = init_redis(&gateway);
    backend.index_info().await.unwrap().unwrap_err();
    let seen = gateway.seen.0.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].uri.path(), "/embeddings");
    let wire: Extra = serde_json::from_str(&seen[0].body).unwrap();
    assert_eq!(wire["input"], Json::Text("dimension test".to_owned()));
    assert!(!wire.contains_key("ttl"));
    assert!(!wire.contains_key("fallbacks"));
    assert!(!wire.contains_key("metadata"));
    assert!(!seen[0].body.contains("distinctive-cache-test-default-key"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cache_timeout_overrides_startup_deployment_timeout() {
    let gateway = gateway_with_timeout(0.1_f64).await;
    let backend = init_redis(&gateway);
    let SemanticBackend::Redis(cache, _) = backend.as_ref() else {
        panic!("expected Redis")
    };
    assert_eq!(
        cache.embedder.embed("slow embedding", None).await.unwrap(),
        [0.5_f32]
    );
    let seen = gateway.seen.0.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].uri.path(), "/embeddings");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_index_probe_uses_router_slots_and_fallbacks() {
    let gateway = gateway().await;
    let backend = init_redis(&gateway);
    let calls = gateway.state.shared.router_calls.get().unwrap();
    let parts = &calls.completion.parts;
    let fields = Extra::new();
    let prompt = Json::Text("held".to_owned());
    let selection = Selection("embed", &prompt, None, &fields, None, None);
    let deployment = parts.routing.select(&selection).await.unwrap();
    let held = parts.clients.slot(&deployment, &fields).unwrap().unwrap();
    // The local Redis port is closed. The dimension probe runs before the index is opened.
    backend.index_info().await.unwrap().unwrap_err();
    held.release();
    let SemanticBackend::Redis(cache, _) = backend.as_ref() else {
        panic!("expected Redis")
    };
    assert_eq!(cache.embedder.embed("free", None).await.unwrap(), [0.5_f32]);
    let seen = gateway.seen.0.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].uri.path(), "/backup/embeddings");
    assert!(seen[0].body.contains("dimension test"));
    assert_eq!(seen[1].uri.path(), "/embeddings");
    assert!(seen[1].body.contains("free"));
}
