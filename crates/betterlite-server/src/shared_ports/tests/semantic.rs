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
use betterlite_openai::embedding::EncodingFormat;
use betterlite_openai::openai_base_config::Object;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_sdk::call_wrapper::error::class_status;
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_completion::types::Selection;
use betterlite_server_ops::semantic_cache::SemanticBackend;
use rstest::rstest;
use serde::Deserialize;
use serde_json::Number;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::support::cache_params;
use crate::app::inference::response_cache::step::{AttemptInput, CallTarget, ResponseCacheStep};
use crate::app::inference::response_cache::tests::{chat_dict, deployment};
use crate::app::inference::response_cache::{Found, stored_chat};
use crate::app::inference::router_calls::router_calls;
use crate::cache_settings_update::manager::CacheReinit as _;
use crate::routes::embeddings::embedding_routes;
use crate::routes::tests::state_in;
use crate::shared_ports::cache::embedding::parse_cache_body;
use crate::state::ServerState;

#[derive(Clone, Default)]
struct Recording(Arc<Mutex<Vec<(String, String)>>>);

async fn record(
    State(seen): State<Recording>,
    uri: Uri,
    headers: HeaderMap,
    body: String,
) -> (StatusCode, &'static str) {
    let path = uri.path();
    inspect_embedding(&uri, &headers, &body);
    if path == "/embeddings" && body.contains("slow embedding") {
        tokio::time::sleep(Duration::from_millis(250)).await;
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
    seen.0.lock().unwrap().push((path.to_owned(), body));
    let response = match path {
        "/backup/embeddings" | "/openai/deployments/embed-up/embeddings" | "/nim/embeddings" => {
            r#"{"object":"list","model":"spare","data":[{"object":"embedding","index":0,"embedding":[1.25]}],"usage":{"total_tokens":1,"prompt_tokens":1}}"#
        }
        "/embeddings" => {
            r#"{"object":"list","model":"actual","data":[{"object":"embedding","index":0,"embedding":[0.5]}],"usage":{"total_tokens":1,"prompt_tokens":1}}"#
        }
        "/direct/embeddings" => {
            r#"{"object":"list","model":"text-embedding-3-small","data":[{"object":"embedding","index":0,"embedding":[2.5]}],"usage":{"total_tokens":1,"prompt_tokens":1}}"#
        }
        "/collections/books/exists" => r#"{"result":{"exists":true}}"#,
        "/collections/books/points/search" => r#"{"result":[]}"#,
        _ => "{}",
    };
    (StatusCode::OK, response)
}

fn inspect_embedding(uri: &Uri, headers: &HeaderMap, body: &str) {
    match uri.path() {
        "/embeddings" => {
            assert_eq!(headers["authorization"], "Bearer healthy");
            assert!(body.contains("actual"));
        }
        "/backup/embeddings" => {
            assert_eq!(headers["authorization"], "Bearer backup-key");
            assert!(body.contains("spare"));
        }
        "/openai/deployments/embed-up/embeddings" => {
            assert_eq!(headers["api-key"], "azure-embed-key");
            assert_eq!(uri.query(), Some("api-version=2024-10-21"));
        }
        "/nim/embeddings" => {
            assert_eq!(headers["authorization"], "Bearer nim-embed-key");
            let wire: Extra = serde_json::from_str(body).unwrap();
            assert_eq!(wire["input_type"], Json::Text("query".to_owned()));
            assert_eq!(wire["truncate"], Json::Text("END".to_owned()));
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

fn installed_router(base: &str, startup_timeout: f64) -> Arc<ServerState> {
    let source = format!(
        "
model_list:
  - model_name: embed
    model_info: {{id: unavailable}}
    litellm_params: {{model: openai/first, api_key: unavailable, api_base: 'http://127.0.0.1:1', weight: 0}}
  - model_name: embed
    model_info: {{id: serving}}
    litellm_params:
      model: openai/actual
      api_key: healthy
      api_base: '{base}'
      weight: 1
      max_parallel_requests: 1
      timeout: {startup_timeout}
      oci_key: distinctive-cache-test-private-key
      dimensions: 99
      extra_headers: {{x-probe: deployment-header}}
  - model_name: backup
    model_info: {{id: spare}}
    litellm_params: {{model: openai/spare, api_key: backup-key, api_base: '{base}/backup'}}
  - model_name: azure-embed
    model_info: {{id: azure-embedding}}
    litellm_params:
      model: azure/embed-up
      api_base: '{base}'
      api_key: azure-embed-key
      api_version: '2024-10-21'
  - model_name: nim-embed
    model_info: {{id: nim-embedding}}
    litellm_params:
      model: nvidia_nim/nvidia/nv-embedqa-e5-v5
      api_base: '{base}/nim'
      api_key: nim-embed-key
      input_type: query
      truncate: END
router_settings:
  routing_strategy: simple-shuffle
  fallbacks: [{{embed: [backup]}}]
litellm_settings:
  api_base: '{base}/direct'
  api_key: direct-key
"
    );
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
    let answer = stored_chat(body);
    attempt
        .write(&answer, &attempt.handler.request_kwargs)
        .unwrap();
    shared.cache_writes.wait_idle().await;
    let seen = gateway.seen.0.lock().unwrap();
    assert_eq!(seen.len(), 4);
    assert_eq!(seen[0].0, "/embeddings");
    assert!(seen[0].1.contains("read me"));
    assert_eq!(seen[1].0, "/collections/books/points/search");
    assert_eq!(seen[2], seen[0]);
    assert_eq!(seen[3].0, "/collections/books/points");
    assert!(seen[3].1.contains("saved answer"));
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
    assert!(seen[0].1.contains("one"));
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
    assert_eq!(seen[0].0, "/direct/embeddings");
    assert!(seen[0].1.contains("direct prompt"));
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
fn cache_embedding_request_keeps_provider_options() {
    let args = serde_json::from_str(
        r#"{"model":"actual","input":"dimension test","metadata":{"semantic-cache-embedding":true},
        "dimensions":99,"user":"fixture-user","encoding_format":"base64",
        "api_version":"2024-10-21","headers":{"x-probe":"deployment-header"},
        "extra_headers":{"x-probe":"request-header"},"input_type":"query","truncate":"END",
        "drop_params":true,"allowed_openai_params":["dimensions"],"additional_drop_params":["user"]}"#,
    )
    .unwrap();
    let request = parse_cache_body(&args).unwrap();
    let expected: Object = serde_json::from_str(
        r#"{"api_version":"2024-10-21","headers":{"x-probe":"deployment-header"},
        "extra_headers":{"x-probe":"request-header"},"input_type":"query","truncate":"END",
        "drop_params":true,"allowed_openai_params":["dimensions"],"additional_drop_params":["user"]}"#,
    )
    .unwrap();
    assert_eq!(request.dimensions, Some(99_u32));
    assert_eq!(request.user.as_deref(), Some("fixture-user"));
    assert_eq!(request.encoding_format, Some(EncodingFormat::Base64));
    assert_eq!(
        request.passthrough.into_iter().collect::<Object>(),
        expected
    );
}

#[test]
fn cache_embedding_request_omits_secrets_and_controls() {
    let args = serde_json::from_str(
        r#"{"model":"actual","input":"dimension test","metadata":{"semantic-cache-embedding":true},
        "azure_ad_token":"distinctive-cache-test-private-key","vertex_credentials":"distinctive-cache-test-private-key",
        "vertex_ai_credentials":"distinctive-cache-test-private-key","oci_key":"distinctive-cache-test-private-key",
        "headers":{"x-probe":"safe-header","Authorization":"distinctive-cache-test-private-key"},
        "extra_body":{"params":[{"api_key":"distinctive-cache-test-private-key","input_type":"query"}]},
        "client":null,"model_info":{"id":"fixture-deployment"},"weight":1,"timeout":5}"#,
    )
    .unwrap();
    let request = parse_cache_body(&args).unwrap();
    assert!(!format!("{request:?}").contains("distinctive-cache-test-private-key"));
    let expected: Object = serde_json::from_str(
        r#"{"headers":{"x-probe":"safe-header"},"extra_body":{"params":[{"input_type":"query"}]}}"#,
    )
    .unwrap();
    assert_eq!(
        request.passthrough.into_iter().collect::<Object>(),
        expected
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cache_embedding_matches_the_inbound_route() {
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
        .body(Body::from(r#"{"model":"backup","input":"same prompt"}"#))
        .unwrap();
    assert_eq!(
        routes.oneshot(inbound).await.unwrap().status(),
        StatusCode::OK
    );
    let params = cache_params(
        r#"{"type":"redis-semantic","redis_url":"redis://127.0.0.1:1",
        "similarity_threshold":1,"redis_semantic_cache_embedding_model":"backup"}"#,
    );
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
    assert_eq!(seen[0].0, "/backup/embeddings");
    assert_eq!(seen[0], seen[1]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dimension_probe_preserves_dimensions_and_omits_secrets() {
    let gateway = gateway().await;
    let backend = init_redis(&gateway);
    backend.index_info().await.unwrap().unwrap_err();
    let seen = gateway.seen.0.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "/embeddings");
    let wire: Extra = serde_json::from_str(&seen[0].1).unwrap();
    assert_eq!(wire["input"], Json::Text("dimension test".to_owned()));
    assert_eq!(wire["dimensions"], Json::Number(Number::from(99_u32)));
    assert!(!wire.contains_key("metadata"));
    assert!(!wire.contains_key("litellm_metadata"));
    assert!(!wire.contains_key("oci_key"));
    assert!(!seen[0].1.contains("distinctive-cache-test-private-key"));
}

#[rstest]
#[case::azure("azure-embed", "/openai/deployments/embed-up/embeddings")]
#[case::nvidia("nim-embed", "/nim/embeddings")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn routed_cache_embedding_preserves_deployment_options(
    #[case] model: &str,
    #[case] endpoint: &str,
) {
    let gateway = gateway().await;
    let shared = &gateway.state.shared;
    let params = cache_params(&format!(
        r#"{{"type":"redis-semantic","redis_url":"redis://127.0.0.1:1",
        "similarity_threshold":1,"redis_semantic_cache_embedding_model":"{model}"}}"#,
    ));
    shared.cache_reinit.init_cache(&params).unwrap();
    let backend = shared.response_cache.snapshot().unwrap().1.unwrap();
    let SemanticBackend::Redis(cache, _) = backend.as_ref() else {
        panic!("expected Redis")
    };
    assert_eq!(
        cache
            .embedder
            .embed("provider options", None)
            .await
            .unwrap(),
        [1.25_f32]
    );
    let seen = gateway.seen.0.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, endpoint);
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
    assert_eq!(seen[0].0, "/embeddings");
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
    assert_eq!(seen[0].0, "/backup/embeddings");
    assert!(seen[0].1.contains("dimension test"));
    assert_eq!(seen[1].0, "/embeddings");
    assert!(seen[1].1.contains("free"));
}
