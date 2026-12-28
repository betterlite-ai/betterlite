#![cfg(test)]

mod backend_storage;
mod embedder_dispatch;

use std::collections::BTreeMap;
use std::error::Error;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::{
    Router,
    http::HeaderMap,
    routing::{get, post, put},
    serve,
};
use betterlite_cache::backend::CacheBackend as _;
use betterlite_cache::cache_key::value::KeyValue;
use betterlite_cache::configuration::cache::Backend;
use betterlite_cache::configuration::settings::{CacheDependencies, CacheSettings};
use betterlite_cache::envelope::backend as envelope;
use betterlite_cache::envelope::lookup::{CacheLookup, SEMANTIC_SIMILARITY};
use betterlite_cache::types::cache_type::LiteLlmCacheType;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::redis_failure_policy::Settings;
use betterlite_config::sections::resource_sdk_settings::Settings as SdkSettings;
use betterlite_config::types::ProxyTrust;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::compatible_embedding::error::EmbeddingError;
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::qdrant_semantic_cache::error::QdrantSemanticError;
use betterlite_prompts::qdrant_semantic_cache::ports::{
    QdrantReply, QdrantRequest, QdrantTransport,
};
use betterlite_prompts::redis_semantic_cache::ports::{SemanticEmbedError, SemanticEmbedder};
use betterlite_redis::breaker_metrics::BreakerMetrics;
use betterlite_redis::redis_client_reuse::service_event::ServiceEvent;
use betterlite_redis::redis_client_reuse::service_hooks::ServiceHooks;
use betterlite_redis::redis_client_reuse::store::RedisClientStore;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_redis::redis_live_client::credentials::{
    RedisCredentialError, RedisCredentialSource, RedisCredentials,
};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::redis_failure_policy::{
    RedisFailurePolicy, Settings as FailureSettings, gate::PolicyGate,
};
use betterlite_router::semantic_embeddings::EmbeddingFailure as _;
use betterlite_tokenizer::engine::error::EngineError;
use betterlite_tokenizer::engine::limits::BlockingCounter as _;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::embedder::{CallError, metadata_map};
use super::tokenizer::{Worker, selector};
use super::{
    EmbeddingRouter, QdrantSemanticCache, RedisSemanticCache, SemanticBackend, SemanticDeps,
    SystemClock, build_response_cache, build_semantic_backend,
};
use crate::cache_settings_update::manager::CacheParams;

const REDIS: &str =
    r#"{"type":"redis-semantic","redis_url":"redis://test","similarity_threshold":1}"#;
const VALKEY: &str =
    r#"{"type":"valkey-semantic","redis_url":"redis://test","similarity_threshold":1}"#;
const QDRANT: &str = r#"{"type":"qdrant-semantic","qdrant_collection_name":"books","qdrant_api_base":"http://test","similarity_threshold":1}"#;
const DEFAULT_MODEL: &str = "text-embedding-ada-002";

#[derive(Default)]
struct Models(Mutex<Option<DeploymentSpec>>);

impl EmbeddingRouter for Models {
    fn deployment(&self, model: &str) -> Option<DeploymentSpec> {
        self.0
            .lock()
            .unwrap()
            .clone()
            .filter(|row| row.model_name == model)
    }
}

const REDIS_ENV: &[(&str, &str)] = &[
    ("REDIS_HOST", "red"),
    ("REDIS_PORT", "111"),
    ("REDIS_PASSWORD", "one"),
    ("SEMANTIC_CACHE_EMBEDDING_TIMEOUT_SECONDS", "2.5"),
];
const ZERO_TIMEOUT: &[(&str, &str)] = &[("SEMANTIC_CACHE_EMBEDDING_TIMEOUT_SECONDS", "0")];

fn deps(vars: &[(&str, &str)]) -> SemanticDeps {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    SemanticDeps {
        signing_clock: Arc::new(SystemClock),
        routing: Arc::default(),
        sdk: SdkSettings::default(),
        runtimes: Arc::default(),
        tokens: Arc::default(),
        drop_params: false,
        family: None,
        vertex: None,
        selector: selector(&client, None),
        router: Arc::new(Models::default()),
        factory: Arc::new(LiveClientFactory::new(None)),
        cloud_target: None,
        client,
        env: vars
            .iter()
            .map(|&(name, value)| (name.to_owned(), value.to_owned()))
            .collect(),
    }
}

fn build(text: &str, deps: &SemanticDeps) -> SemanticBackend {
    let params = serde_json::from_str(text).unwrap();
    build_semantic_backend(&params, deps).unwrap().unwrap()
}

#[rstest]
#[case::absent("{}")]
#[case::local(r#"{"type":"local","similarity_threshold":"unrelated"}"#)]
#[case::redis(r#"{"type":"redis"}"#)]
#[case::unknown(r#"{"type":"other"}"#)]
fn build_skips_other_types(#[case] text: &str) {
    let params = serde_json::from_str(text).unwrap();
    assert!(
        build_semantic_backend(&params, &deps(&[]))
            .unwrap()
            .is_none()
    );
}

#[rstest]
#[case::redis(REDIS)]
#[case::valkey(VALKEY)]
#[case::qdrant(QDRANT)]
fn build_defaults(#[case] text: &str) {
    let backend = build(text, &deps(&[]));
    let (model, limit, timeout) = match &backend {
        SemanticBackend::Redis(cache, _) => {
            assert_eq!(cache.index_name, "litellm_semantic_cache_index");
            assert_eq!(cache.redis_url.expose_secret(), "redis://test");
            (
                &cache.embedding_model,
                cache.embedding_max_input_tokens,
                cache.embedding_timeout,
            )
        }
        SemanticBackend::Valkey(cache, _) => {
            assert_eq!(cache.url.as_ref().unwrap().expose_secret(), "redis://test");
            (
                &cache.embedding_model,
                cache.embedding_max_input_tokens,
                cache.embedding_timeout,
            )
        }
        SemanticBackend::Qdrant(cache, _) => {
            assert_eq!(cache.vector_size, 1536);
            (
                &cache.embedding_model,
                cache.embedding_max_input_tokens,
                cache.embedding_timeout,
            )
        }
    };
    assert_eq!(model, DEFAULT_MODEL);
    assert_eq!(limit, None);
    assert_eq!(timeout.to_bits(), 5.0_f64.to_bits());
}

#[test]
fn build_redis_options() {
    let backend = build(
        r#"{"type":"redis-semantic","similarity_threshold":0.75,
        "redis_semantic_cache_embedding_model":"embed","valkey_semantic_cache_embedding_model":"other",
        "redis_semantic_cache_index_name":"idx","semantic_cache_embedding_max_input_tokens":9}"#,
        &deps(REDIS_ENV),
    );
    let SemanticBackend::Redis(cache, _) = backend else {
        panic!("unexpected semantic cache result");
    };
    assert_eq!(cache.redis_url.expose_secret(), "redis://:one@red:111");
    assert_eq!(cache.embedding_model, "embed");
    assert_eq!(cache.index_name, "idx");
    assert_eq!(cache.embedding_timeout.to_bits(), 2.5_f64.to_bits());
    assert_eq!(cache.embedding_max_input_tokens, Some(9));
    assert_eq!(cache.distance_threshold.to_bits(), 0.25_f64.to_bits());
}

#[test]
fn build_valkey_options() {
    let mut inputs = deps(REDIS_ENV);
    let params = r#"{"type":"valkey-semantic","similarity_threshold":0,"ssl":true,
        "valkey_semantic_cache_embedding_model":"v","valkey_semantic_cache_index_name":"vidx",
        "semantic_cache_embedding_timeout":0,"semantic_cache_embedding_max_input_tokens":0}"#;
    let SemanticBackend::Valkey(first, _) = build(params, &inputs) else {
        panic!("unexpected semantic cache result");
    };
    assert_eq!(
        first.url.as_ref().unwrap().expose_secret(),
        "rediss://:one@red:111"
    );
    inputs.env.extend([
        ("VALKEY_HOST".to_owned(), "val".to_owned()),
        ("VALKEY_PORT".to_owned(), "222".to_owned()),
        ("VALKEY_PASSWORD".to_owned(), "two".to_owned()),
    ]);
    let SemanticBackend::Valkey(cache, _) = build(params, &inputs) else {
        panic!("unexpected semantic cache result");
    };
    assert_eq!(
        cache.url.as_ref().unwrap().expose_secret(),
        "rediss://:two@val:222"
    );
    assert_eq!(cache.index_name, "vidx");
    assert_eq!(cache.embedding_model, "v");
    assert_eq!(cache.embedding_timeout.to_bits(), 0.0_f64.to_bits());
    assert_eq!(cache.embedding_max_input_tokens, Some(0));
    assert_eq!(cache.similarity_threshold.to_bits(), 0.0_f64.to_bits());
}

#[test]
fn build_valkey_accepts_empty_startup_nodes_without_tls() {
    let params = r#"{"type":"valkey-semantic","redis_startup_nodes":[],"similarity_threshold":1}"#;
    let SemanticBackend::Valkey(cache, _) = build(params, &deps(REDIS_ENV)) else {
        panic!("expected Valkey");
    };
    assert_eq!(cache.index_name, "litellm_semantic_cache_index");
    assert_eq!(
        cache.url.as_ref().unwrap().expose_secret(),
        "redis://:one@red:111"
    );
}

#[test]
fn build_qdrant_options() {
    let backend = build(
        r#"{"type":"qdrant-semantic","qdrant_api_base":"http://host","qdrant_api_key":"token",
        "qdrant_collection_name":"books","qdrant_quantization_config":"scalar",
        "qdrant_semantic_cache_embedding_model":"q","qdrant_semantic_cache_vector_size":3,
        "semantic_cache_embedding_timeout":7,"semantic_cache_embedding_max_input_tokens":13,
        "similarity_threshold":0.5,"scalar_quantile":0.1,"redis_startup_nodes":true,"ssl":1}"#,
        &deps(REDIS_ENV),
    );
    let SemanticBackend::Qdrant(cache, _) = backend else {
        panic!("unexpected semantic cache result");
    };
    assert_eq!(cache.api_base, "http://host");
    assert_eq!(cache.api_key.as_ref().unwrap().expose_secret(), "token");
    assert_eq!(cache.collection_name, "books");
    assert_eq!(cache.quantization_config.as_deref(), Some("scalar"));
    assert_eq!(cache.embedding_model, "q");
    assert_eq!(cache.embedding_timeout.to_bits(), 7.0_f64.to_bits());
    assert_eq!(cache.embedding_max_input_tokens, Some(13));
    assert_eq!(cache.similarity_threshold.to_bits(), 0.5_f64.to_bits());
    assert_eq!(cache.vector_size, 3);
    assert_eq!(cache.scalar_quantile.to_bits(), 0.99_f64.to_bits());
}

#[rstest]
#[case::threshold(
    r#"{"type":"redis-semantic"}"#,
    "similarity_threshold must be provided, passed None"
)]
#[case::host(
    r#"{"type":"redis-semantic","similarity_threshold":1}"#,
    "Missing required Redis configuration: REDIS_HOST. Provide REDIS_HOST or redis_url."
)]
#[case::cluster(r#"{"type":"valkey-semantic","redis_startup_nodes":[{"host":"node"}],"similarity_threshold":1}"#,"valkey-semantic does not support cluster-mode-enabled")]
#[case::collection(
    r#"{"type":"qdrant-semantic","qdrant_api_key":"hide"}"#,
    "collection_name must be provided, passed None"
)]
#[case::secret(
    r#"{"type":"redis-semantic","password":["hide"]}"#,
    "invalid cache option password"
)]
fn build_errors(#[case] text: &str, #[case] message: &str) {
    let params = serde_json::from_str(text).unwrap();
    let Err(error) = build_semantic_backend(&params, &deps(&[])) else {
        panic!("unexpected semantic cache result");
    };
    assert!(error.to_string().starts_with(message));
    assert!(!format!("{error:?}").contains("hide"));
}

async fn provider() -> (String, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let route = post(|headers: HeaderMap, body: String| async move {
        let request: BTreeMap<String, String> = serde_json::from_str(&body).unwrap();
        let key = if request["model"] == "actual" {
            "Bearer routed"
        } else {
            "Bearer key"
        };
        assert_eq!(headers["authorization"], key);
        assert!(!request.contains_key("encoding_format"));
        let vector = match (request["model"].as_str(), request["input"].as_str()) {
            (_, "empty reply") => return r#"{"data":[]}"#.to_owned(),
            (_, "empty vector") => {
                return r#"{"data":[{"embedding":[]},{"embedding":[5]}]}"#.to_owned();
            }
            (_, "wide vector") => return r#"{"data":[{"embedding":[0.5,1.0e40]}]}"#.to_owned(),
            (_, "float32 bounds") => {
                let bounds = [f64::from(f32::MIN), f64::from(f32::MAX)];
                let values = serde_json::to_string(&bounds).unwrap();
                return format!(r#"{{"data":[{{"embedding":{values}}}]}}"#);
            }
            ("actual", "hello there") => 1_i32,
            (DEFAULT_MODEL, "hello there world") => 2_i32,
            ("actual", "hello") => 3_i32,
            ("llama-3", "hello") => 4_i32,
            _ => 0_i32,
        };
        format!(r#"{{"data":[{{"embedding":[{vector}]}},{{"embedding":[3]}}]}}"#)
    });
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        serve(listener, Router::new().route("/embeddings", route))
            .await
            .unwrap();
    });
    (base, tasks)
}

fn redis_and_qdrant(inputs: &SemanticDeps) -> (Arc<RedisSemanticCache>, Arc<QdrantSemanticCache>) {
    let SemanticBackend::Redis(redis, _) = build(REDIS, inputs) else {
        panic!("expected Redis");
    };
    let SemanticBackend::Qdrant(qdrant, _) = build(QDRANT, inputs) else {
        panic!("expected Qdrant");
    };
    (redis, qdrant)
}

#[tokio::test]
async fn embedder_redis_float32_range_preserves_qdrant_precision() {
    let (base, _server) = provider().await;
    let inputs = deps(&[("OPENAI_API_BASE", &base), ("OPENAI_API_KEY", "key")]);
    let (redis, qdrant) = redis_and_qdrant(&inputs);
    let bounds = redis.embedder.embed("float32 bounds", None).await.unwrap();
    assert_eq!(bounds, [f32::MIN, f32::MAX]);
    let prompt = "wide vector";
    let error = redis.embedder.embed(prompt, None).await.unwrap_err();
    assert_eq!(error.to_string(), "embedding exceeds FLOAT32 range");
    let vector = qdrant.embedder.embed(prompt, None).await.unwrap();
    assert_eq!(vector, [0.5_f64, 1.0e40_f64]);
}

#[tokio::test]
async fn embedder_missing_vector_keeps_each_error() {
    let (base, _server) = provider().await;
    let inputs = deps(&[("OPENAI_API_BASE", &base), ("OPENAI_API_KEY", "key")]);
    let (redis, qdrant) = redis_and_qdrant(&inputs);
    let prompt = "empty reply";
    let redis_error = redis.embedder.embed(prompt, None).await.unwrap_err();
    let qdrant_error = qdrant.embedder.embed(prompt, None).await.unwrap_err();
    assert_eq!(redis_error.to_string(), "the embedding call failed");
    assert_eq!(
        qdrant_error.to_string(),
        "the embedding response carries no vector"
    );
}

#[tokio::test]
async fn embedder_errors() {
    let inputs = deps(ZERO_TIMEOUT);
    let SemanticBackend::Valkey(cache, _) = build(VALKEY, &inputs) else {
        panic!("unexpected semantic cache result");
    };
    let SemanticBackend::Qdrant(qdrant, _) = build(QDRANT, &inputs) else {
        panic!("unexpected semantic cache result");
    };
    let redis_error = cache.embedder.embed("p", None).await.unwrap_err();
    let qdrant_error = qdrant.embedder.embed("p", None).await.unwrap_err();
    assert_eq!(redis_error.to_string(), "the embedding call failed");
    assert_eq!(
        qdrant_error.to_string(),
        "the embedding call did not finish within 0 seconds"
    );
    let info = build(REDIS, &inputs).index_info().await.unwrap();
    assert_eq!(info.unwrap_err(), redis_error.to_string());
}

#[derive(Default)]
struct Probe(Mutex<Vec<String>>);

#[async_trait]
impl SemanticEmbedder for Probe {
    async fn embed(
        &self,
        prompt: &str,
        metadata: Option<&Object>,
    ) -> Result<Vec<f32>, SemanticEmbedError> {
        assert_eq!(metadata.unwrap().get("tenant").unwrap().as_str(), Some("t"));
        self.0.lock().unwrap().push(prompt.to_owned());
        Err(SemanticEmbedError::Failed {
            message: "stop before connecting".to_owned(),
        })
    }
}

#[rstest]
#[case::redis(REDIS, "redis-semantic")]
#[case::valkey(VALKEY, "valkey-semantic")]
#[case::qdrant(QDRANT, "qdrant-semantic")]
fn backend_sync_errors(#[case] text: &str, #[case] kind: &str) {
    let backend = build(text, &deps(&[]));
    let bridge: &dyn envelope::EnvelopeBackend = &backend;
    let mut lookup = CacheLookup::default();
    let read = backend.get_cache("k").unwrap_err().to_string();
    let write = backend
        .set_cache("k", CacheValue::Null, None)
        .unwrap_err()
        .to_string();
    assert_eq!(
        bridge.get_cache("k", &mut lookup).unwrap_err().to_string(),
        read
    );
    let sync_write = bridge.set_cache("k", CacheValue::Null, None).unwrap_err();
    assert_eq!(sync_write.to_string(), write);
    assert!(read.contains(kind) && read.contains("get_cache"));
    assert!(write.contains(kind) && write.contains("set_cache"));
    let delete = backend.delete_cache("k").unwrap_err().to_string();
    let flush = backend.flush_cache().unwrap_err().to_string();
    assert!(delete.contains(kind) && delete.contains("delete_cache"));
    assert!(flush.contains(kind) && flush.contains("flush_cache"));
    assert_eq!(backend.default_ttl(), 60);
}

async fn exercise(backend: &SemanticBackend) -> Option<CacheValue> {
    let kwargs = serde_json::from_str(
        r#"{"messages":[{"role":"user","content":"read me"}],"metadata":{"tenant":"t"}}"#,
    )
    .unwrap();
    let bound = backend.bind(&kwargs).unwrap();
    bound
        .async_set_cache("key", CacheValue::Boolean(true), Some(8.0_f64))
        .await
        .unwrap();
    bound
        .async_set_cache_pipeline(
            vec![
                ("a".to_owned(), CacheValue::Integer(3)),
                ("b".to_owned(), CacheValue::Null),
            ],
            Some(2.0_f64),
        )
        .await
        .unwrap();
    bound
        .batch_cache_write("batch", CacheValue::Integer(42), None)
        .await
        .unwrap();
    write_envelope(&bound).await;
    let direct = bound.async_get_cache("key").await.unwrap();
    let stored = read_envelope(&bound).await;
    assert_eq!(stored, direct);
    bound.disconnect().await.unwrap();
    stored
}

async fn write_envelope(bridge: &dyn envelope::EnvelopeBackend) {
    bridge
        .async_set_cache("request", CacheValue::Null, None)
        .await
        .unwrap();
    bridge
        .batch_cache_write("batch-request", CacheValue::Null, None)
        .await
        .unwrap();
}

async fn read_envelope(bridge: &dyn envelope::EnvelopeBackend) -> Option<CacheValue> {
    let mut lookup = CacheLookup {
        messages: Some(serde_json::from_str(r#"[{"role":"user","content":"read me"}]"#).unwrap()),
        input: None,
        metadata: Some(serde_json::from_str(r#"{"tenant":"t"}"#).unwrap()),
    };
    let stored = bridge.async_get_cache("key", &mut lookup).await.unwrap();
    let Some(KeyValue::Number(score)) = lookup.metadata.as_ref().unwrap().get(SEMANTIC_SIMILARITY)
    else {
        panic!("semantic lookup must report the similarity");
    };
    assert_eq!(
        score.as_f64(),
        Some(if stored.is_some() { 1.0_f64 } else { 0.0_f64 })
    );
    stored
}

#[rstest]
#[case::redis(REDIS)]
#[case::valkey(VALKEY)]
#[tokio::test]
async fn backend_redis_and_valkey(#[case] text: &str) {
    let mut backend = build(text, &deps(&[]));
    let probe = Arc::new(Probe::default());
    match &mut backend {
        SemanticBackend::Redis(cache, _) => {
            Arc::get_mut(cache).unwrap().embedder = Arc::<Probe>::clone(&probe);
        }
        SemanticBackend::Valkey(cache, _) => {
            Arc::get_mut(cache).unwrap().embedder = Arc::<Probe>::clone(&probe);
        }
        SemanticBackend::Qdrant(_, _) => panic!("expected a Redis or Valkey backend"),
    }
    if let SemanticBackend::Valkey(cache, _) = &mut backend {
        Arc::get_mut(cache).unwrap().url = None;
        let error = cache.index_info().await.unwrap_err();
        assert_eq!(
            backend.index_info().await.unwrap().unwrap_err(),
            error.to_string()
        );
    }
    assert_eq!(exercise(&backend).await, None);
    assert_eq!(*probe.0.lock().unwrap(), ["read me"; 8]);
}

#[async_trait]
impl QdrantTransport for Probe {
    async fn send(&self, request: QdrantRequest) -> Result<QdrantReply, QdrantSemanticError> {
        let body = String::from_utf8(request.body.unwrap()).unwrap();
        self.0.lock().unwrap().push(body);
        let response = br#"{"result":[{"score":1,"payload":{"text":"read me","litellm_cache_key":"key","response":"true"}}]}"#;
        Ok(QdrantReply {
            status: 200,
            body: response.to_vec(),
        })
    }
}

#[derive(Clone, Copy)]
enum Operation {
    Read,
    Write,
    Pipeline,
}

#[rstest]
#[case::read(Operation::Read)]
#[case::write(Operation::Write)]
#[case::pipeline(Operation::Pipeline)]
#[tokio::test]
async fn backend_qdrant_failure_keeps_embedding_cause(#[case] operation: Operation) {
    let inputs = deps(ZERO_TIMEOUT);
    let kwargs =
        serde_json::from_str(r#"{"messages":[{"role":"user","content":"read me"}]}"#).unwrap();
    let backend = build(QDRANT, &inputs).bind(&kwargs).unwrap();
    let failure = match operation {
        Operation::Read => backend.async_get_cache("key").await.unwrap_err(),
        Operation::Write => backend
            .async_set_cache("key", CacheValue::Null, None)
            .await
            .unwrap_err(),
        Operation::Pipeline => backend
            .async_set_cache_pipeline(vec![("key".to_owned(), CacheValue::Null)], None)
            .await
            .unwrap_err(),
    };
    assert_eq!(failure.to_string(), "failed to access semantic cache");
    assert_eq!(
        failure.source().unwrap().to_string(),
        "the embedding call did not finish within 0 seconds"
    );
}

#[tokio::test]
async fn backend_qdrant() {
    let (base, _server) = provider().await;
    let inputs = deps(&[("OPENAI_API_BASE", &base), ("OPENAI_API_KEY", "key")]);
    let mut backend = build(QDRANT, &inputs);
    let probe = Arc::new(Probe::default());
    let SemanticBackend::Qdrant(cache, _) = &mut backend else {
        panic!("unexpected semantic cache result");
    };
    Arc::get_mut(cache).unwrap().http_client = Arc::<Probe>::clone(&probe);
    assert_eq!(backend.index_info().await, None);
    assert_eq!(exercise(&backend).await, Some(CacheValue::Boolean(true)));
    let bodies = probe.0.lock().unwrap();
    assert_eq!(bodies.len(), 8);
    assert!(bodies[0].contains(r#""litellm_cache_key":"key","text":"read me","response":"true""#));
    let writes = bodies[1..3].join("\n");
    assert!(writes.contains(r#""litellm_cache_key":"a","text":"read me","response":"3""#));
    assert!(writes.contains(r#""litellm_cache_key":"b","text":"read me","response":"null""#));
    assert!(bodies[3].contains(r#""litellm_cache_key":"batch","text":"read me","response":"42""#));
    assert!(bodies[4].contains(r#""litellm_cache_key":"request""#));
    assert!(bodies[5].contains(r#""litellm_cache_key":"batch-request""#));
    assert!(bodies[6].contains(r#""value":"key""#));
    assert_eq!(bodies[7], bodies[6]);
}

impl ServiceHooks for Probe {
    fn success(&self, _event: &ServiceEvent) {}
    fn failure(&self, _event: &ServiceEvent, _error: &(dyn Error + Send + Sync)) {}
}

#[rstest]
#[case::redis(REDIS, LiteLlmCacheType::RedisSemantic)]
#[case::valkey(VALKEY, LiteLlmCacheType::ValkeySemantic)]
#[case::local("{}", LiteLlmCacheType::Local)]
#[tokio::test]
async fn response_cache_injection(#[case] text: &str, #[case] kind: LiteLlmCacheType) {
    let inputs = deps(&[]);
    let ports = dependencies(&inputs);
    let defaults = CacheSettings::default();
    let settings = CacheSettings {
        cache_type: kind,
        namespace: Some("scope".to_owned()),
        ..defaults
    };
    let params = serde_json::from_str(text).unwrap();
    let (cache, semantic) = build_response_cache(&params, &inputs, settings, &inputs.env, &ports)
        .await
        .unwrap();
    assert_eq!(cache.cache_type, kind);
    assert_eq!(cache.namespace.as_deref(), Some("scope"));
    if kind == LiteLlmCacheType::Local {
        assert!(matches!(cache.backend, Backend::Memory(_)));
        assert!(semantic.is_none());
    } else {
        assert!(matches!(cache.backend, Backend::Injected(_)));
        assert!(semantic.unwrap().upgrade().is_some());
    }
}

fn install(models: &Models, base: &str) {
    *models.0.lock().unwrap() = Some(DeploymentSpec {
        model_name: DEFAULT_MODEL.to_owned(),
        litellm_params: embedder_dispatch::deployment("openai/actual", base, Some("routed")),
        model_info: serde_json::from_str(r#"{"max_input_tokens":2}"#).unwrap(),
        extra: CacheParams::new(),
    });
}

#[test]
fn embedder_metadata_and_status() {
    let source = serde_json::from_str(r#"{"tenant":"alpha"}"#).unwrap();
    let fields = metadata_map(Some(&source)).unwrap().unwrap();
    assert_eq!(
        serde_json::to_string(&fields).unwrap(),
        r#"{"tenant":"alpha"}"#
    );
    assert_eq!(metadata_map(None).unwrap(), None);
    let error = CallError::from(Box::new(EmbeddingError::Status {
        status: 429,
        text: String::new(),
    }));
    assert_eq!(error.status_code(), Some(429));
}

#[tokio::test]
async fn embedder_counting_jobs() {
    let worker = Worker::Counting;
    assert_eq!(worker.count(Box::new(|| Ok(37))).await.unwrap(), 37);
    let bytes = worker.convert(Box::new(|| Ok(vec![9, 8]))).await.unwrap();
    assert_eq!(bytes, [9, 8]);
    let build = worker
        .build(Box::new(|| Err(EngineError::PoolClosed)))
        .await;
    assert!(matches!(build, Err(EngineError::PoolClosed)));
}

#[test]
fn build_redis_direct_and_null_options() {
    let backend = build(
        r#"{"type":"redis-semantic","host":"node","port":"444","password":"pass",
        "redis_url":null,"redis_semantic_cache_embedding_model":null,"similarity_threshold":0,
        "semantic_cache_embedding_timeout":null}"#,
        &deps(REDIS_ENV),
    );
    let SemanticBackend::Redis(cache, _) = backend else {
        panic!("expected Redis");
    };
    assert_eq!(cache.embedding_model, DEFAULT_MODEL);
    assert_eq!(cache.redis_url.expose_secret(), "redis://:pass@node:444");
    assert_eq!(cache.embedding_timeout.to_bits(), 2.5_f64.to_bits());
}

#[tokio::test]
async fn embedder_explicit_input_limit_overrides_deployment() {
    let (base, _server) = provider().await;
    let models = Arc::new(Models::default());
    install(&models, &base);
    let mut inputs = deps(&[]);
    let _routing = embedder_dispatch::attach(&mut inputs, &models);
    let backend = build(
        r#"{"type":"valkey-semantic","redis_url":"redis://test","similarity_threshold":0,
        "semantic_cache_embedding_max_input_tokens":1}"#,
        &inputs,
    );
    let SemanticBackend::Valkey(cache, _) = backend else {
        panic!("expected Valkey");
    };
    let vector = cache
        .embedder
        .embed("hello there world", None)
        .await
        .unwrap();
    assert_eq!(vector, vec![3.0_f32]);
}

#[tokio::test]
async fn backend_input_without_messages_and_ttl() {
    let mut backend = build(REDIS, &deps(&[]));
    let probe = Arc::new(Probe::default());
    let SemanticBackend::Redis(cache, _) = &mut backend else {
        panic!("expected Redis");
    };
    Arc::get_mut(cache).unwrap().embedder = Arc::<Probe>::clone(&probe);
    let kwargs = serde_json::from_str(r#"{"input":"read me","metadata":{"tenant":"t"}}"#).unwrap();
    let bound = backend.bind(&kwargs).unwrap();
    bound
        .async_set_cache("key", CacheValue::Null, Some(12.0_f64))
        .await
        .unwrap();
    assert_eq!(*probe.0.lock().unwrap(), ["read me"]);
    let SemanticBackend::Redis(_, prompt) = bound else {
        panic!("expected Redis");
    };
    assert_eq!(prompt.redis(Some(12.0_f64)).unwrap().ttl, Some(12));
    assert_eq!(prompt.redis(None).unwrap().ttl, None);
}

fn dependencies(inputs: &SemanticDeps) -> CacheDependencies {
    CacheDependencies {
        clock: Arc::new(|| 0.0_f64),
        redis_factory: Arc::clone(&inputs.factory),
        redis_store: Arc::new(RedisClientStore::new()),
        redis_hooks: Arc::new(Probe::default()),
        redis_gate: Arc::new(PolicyGate::new(
            RedisFailurePolicy::new(
                FailureSettings::from(&Settings::default()),
                BreakerMetrics::new(None),
            ),
            Arc::new(|| Duration::ZERO),
        )),
    }
}

async fn qdrant_server() -> (SemanticDeps, JoinSet<()>, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let inputs = deps(&[("QDRANT_URL", &base), ("QDRANT_API_KEY", "token")]);
    let checked = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&checked);
    let exists = get(move |headers: HeaderMap| async move {
        assert_eq!(headers["api-key"], "token");
        observed.store(true, Ordering::SeqCst);
        r#"{"result":{"exists":true}}"#
    });
    let paths = Router::new()
        .route("/collections/books/exists", exists)
        .route("/collections/books", get(|| async { "details" }))
        .route("/collections/books/index", put(|| async { "created" }));
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        serve(listener, paths).await.unwrap();
    });
    (inputs, tasks, checked)
}

#[rstest]
#[case::environment(false)]
#[case::explicit_references(true)]
#[tokio::test]
async fn response_cache_qdrant_initialization(#[case] references: bool) {
    let (mut inputs, _server, checked) = qdrant_server().await;
    let mut params: CacheParams = serde_json::from_str(
        r#"{"type":"qdrant-semantic","qdrant_collection_name":"books","similarity_threshold":1}"#,
    )
    .unwrap();
    if references {
        let url = inputs.env.remove("QDRANT_URL").unwrap();
        inputs.env.insert("STORE_URL".to_owned(), url);
        inputs.env.extend([
            ("STORE_KEY".to_owned(), "token".to_owned()),
            ("QDRANT_API_KEY".to_owned(), "wrong".to_owned()),
        ]);
        let extra: CacheParams = serde_json::from_str(
            r#"{"qdrant_api_base":"os.environ/STORE_URL","qdrant_api_key":"os.environ/STORE_KEY"}"#,
        )
        .unwrap();
        params.extend(extra);
    }
    let defaults = CacheSettings::default();
    let settings = CacheSettings {
        cache_type: LiteLlmCacheType::QdrantSemantic,
        ..defaults
    };
    let (cache, backend) = build_response_cache(
        &params,
        &inputs,
        settings,
        &inputs.env,
        &dependencies(&inputs),
    )
    .await
    .unwrap();
    assert!(matches!(cache.backend, Backend::Injected(_)));
    assert!(checked.load(Ordering::SeqCst));
    assert_eq!(cache.cache_type, LiteLlmCacheType::QdrantSemantic);
    assert!(backend.unwrap().upgrade().is_some());
}

struct CloudCredentials;

impl RedisCredentialSource for CloudCredentials {
    fn fetch(&self) -> Result<RedisCredentials, RedisCredentialError> {
        Ok(RedisCredentials {
            username: Some("cloud".to_owned()),
            password: SecretString::from("issued"),
        })
    }

    fn refresh_after(&self) -> Duration {
        Duration::from_secs(60)
    }
}

// The handshake and FT.INFO use only text arguments in this fixture.
async fn record_auth(listener: TcpListener) -> Vec<String> {
    let (stream, _) = listener.accept().await.unwrap();
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    let mut auth = Vec::new();
    while let Some(header) = lines.next_line().await.unwrap() {
        let count = header.strip_prefix('*').unwrap().parse::<usize>().unwrap();
        let mut words = Vec::new();
        for _ in 0..count {
            let size = lines.next_line().await.unwrap().unwrap();
            let word = lines.next_line().await.unwrap().unwrap();
            assert_eq!(size, format!("${}", word.len()));
            words.push(word);
        }
        match words[0].as_str() {
            "AUTH" => auth = words,
            "FT.INFO" => {
                writer
                    .write_all(b"*2\r\n+index_name\r\n+books\r\n")
                    .await
                    .unwrap();
                break;
            }
            _ => {}
        }
        writer.write_all(b"+OK\r\n").await.unwrap();
    }
    auth
}

async fn read_live_info(backend: &SemanticBackend) {
    match backend {
        SemanticBackend::Redis(cache, _) => {
            let index = cache
                .connector
                .connect(cache.redis_url.expose_secret())
                .await
                .unwrap();
            let reply = index.ft_info("books").await.unwrap().unwrap();
            assert_eq!(
                serde_json::to_string(&reply).unwrap(),
                r#"["index_name","books"]"#
            );
        }
        SemanticBackend::Valkey(_, _) => {
            let reply = backend.index_info().await.unwrap().unwrap();
            assert_eq!(
                serde_json::to_string(&reply).unwrap(),
                r#"{"index_name":"books"}"#
            );
        }
        SemanticBackend::Qdrant(_, _) => panic!("expected a Redis protocol backend"),
    }
}

#[rstest]
#[case::redis_cloud("redis-semantic", true)]
#[case::redis_url("redis-semantic", false)]
#[case::valkey_cloud("valkey-semantic", true)]
#[case::valkey_url("valkey-semantic", false)]
#[tokio::test]
async fn build_shared_factory(#[case] kind: &str, #[case] cloud: bool) {
    let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("redis://user:private@{}/2", first.local_addr().unwrap());
    let mut inputs = deps(&[("REDIS_URL", &url)]);
    inputs.factory = Arc::new(LiveClientFactory::new(Some(Arc::new(CloudCredentials))));
    let second = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let auth = handshake(&inputs, kind, first, "").await;
    assert_eq!(auth, ["AUTH", "cloud", "issued"]);
    let credentials = if cloud { "" } else { "local:configured@" };
    let next = handshake(&inputs, kind, second, credentials).await;
    if cloud {
        assert!(next.is_empty());
    } else {
        assert_eq!(next, ["AUTH", "local", "configured"]);
    }
}

async fn handshake(
    inputs: &SemanticDeps,
    kind: &str,
    listener: TcpListener,
    credentials: &str,
) -> Vec<String> {
    let address = listener.local_addr().unwrap();
    let params = format!(
        r#"{{"type":"{kind}","redis_url":"redis://{credentials}{address}","similarity_threshold":1}}"#
    );
    let backend = build(&params, inputs);
    let mut tasks = JoinSet::new();
    tasks.spawn(record_auth(listener));
    timeout(Duration::from_secs(5), read_live_info(&backend))
        .await
        .unwrap();
    tasks.join_next().await.unwrap().unwrap()
}

#[rstest]
#[case::disabled(true, "0")]
#[case::offline(false, "1")]
#[tokio::test]
async fn embedder_respects_hub_policy(#[case] disabled: bool, #[case] offline: &str) {
    let (base, _server) = provider().await;
    let hub = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", hub.local_addr().unwrap());
    let mut inputs = deps(&[
        ("OPENAI_BASE_URL", &base),
        ("OPENAI_API_KEY", "key"),
        ("HF_ENDPOINT", &endpoint),
        ("HF_HUB_OFFLINE", offline),
    ]);
    let config = ConfigLoader {
        lookup: inputs.env.clone(),
    }
    .load(&format!(
        "litellm_settings: {{disable_hf_tokenizer_download: {disabled}}}"
    ))
    .unwrap();
    inputs.selector = selector(&inputs.client, Some(&config));
    let backend = build(
        r#"{"type":"redis-semantic","redis_url":"redis://test","similarity_threshold":1,
    "redis_semantic_cache_embedding_model":"openai/llama-3","semantic_cache_embedding_max_input_tokens":1}"#,
        &inputs,
    );
    let SemanticBackend::Redis(cache, _) = backend else {
        panic!("expected Redis")
    };
    let vector = cache
        .embedder
        .embed("hello there world", None)
        .await
        .unwrap();
    assert_eq!(vector, [4.0_f32]);
    timeout(Duration::from_millis(50), hub.accept())
        .await
        .unwrap_err();
}

#[tokio::test]
async fn embedder_omits_disabled_encoding() {
    let (base, _server) = provider().await;
    let inputs = deps(&[
        ("OPENAI_BASE_URL", &base),
        ("OPENAI_API_KEY", "key"),
        ("LITELLM_DEFAULT_EMBEDDING_ENCODING_FORMAT", " None "),
    ]);
    let (redis, _) = redis_and_qdrant(&inputs);
    let reply = redis
        .embedder
        .embed("hello there world", None)
        .await
        .unwrap();
    assert_eq!(reply, [2.0_f32]);
}

#[rstest]
#[case::redis("redis-semantic")]
#[case::valkey("valkey-semantic")]
#[tokio::test]
async fn build_url_credentials_win_even_on_shared_host(#[case] kind: &str) {
    let store = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = store.local_addr().unwrap().port().to_string();
    let mut inputs = deps(&[("REDIS_HOST", "127.0.0.1"), ("REDIS_PORT", &port)]);
    inputs.factory = Arc::new(LiveClientFactory::new(Some(Arc::new(CloudCredentials))));
    let auth = handshake(&inputs, kind, store, "local:configured@").await;
    assert_eq!(auth, ["AUTH", "local", "configured"]);
}
