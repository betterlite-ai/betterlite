use betterlite_bedrock::embedding_call::Clock;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::super::routed::RoutedEmbeddings;
use async_trait::async_trait;
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode, Uri},
    routing::post,
    serve,
};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::{
    embedding_host_settings, embedding_provider_settings, voyage_credentials,
};
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json as ModelValue;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object};
use betterlite_provider::embedding_rerank_providers::FamilySettings;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::class_status;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_completion::types::AsyncAnswer;
use betterlite_sdk::router_single_calls::CallResult;
use futures_util::future::{Either, join, select};
use rstest::rstest;
use secrecy::SecretString;
use serde_json::Number;
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::super::dispatch::Providers;
use super::super::reply::Reply;
use super::{
    DEFAULT_MODEL, Models, REDIS, SemanticBackend, SemanticDeps, build, deps, install, provider,
    redis_and_qdrant,
};

mod providers;
mod vertex;

pub(super) struct Available {
    models: Arc<Models>,
    executor: Arc<dyn GenericCallExecutor>,
    seen: Mutex<Vec<(String, ModelValue, RequestMap)>>,
}

#[async_trait]
impl RoutedEmbeddings for Available {
    async fn embed(&self, model: &str, input: ModelValue, fields: RequestMap) -> CallResult {
        self.seen
            .lock()
            .unwrap()
            .push((model.to_owned(), input.clone(), fields.clone()));
        let mut row = self.models.0.lock().unwrap().clone().unwrap();
        let healthy = row.litellm_params.shift_remove("sibling");
        let params = match healthy {
            Some(ModelValue::Object(fields)) => fields,
            None => row.litellm_params,
            Some(
                ModelValue::Text(_)
                | ModelValue::Bool(_)
                | ModelValue::Number(_)
                | ModelValue::List(_)
                | ModelValue::Null,
            ) => panic!("missing deployment"),
        };
        let mut args = params;
        args.extend(fields);
        args.insert("input".to_owned(), input);
        let request = GenericRequest {
            call_type: "aembedding".to_owned(),
            args,
            logging: None,
            caller: None,
        };
        let GenericOutcome::Json(body) = self.executor.call(request).await? else {
            panic!("expected a JSON embedding")
        };
        Ok(AsyncAnswer::Response(Box::new(body)))
    }
}

pub(super) fn attach(inputs: &mut SemanticDeps, models: &Arc<Models>) -> Arc<Available> {
    inputs.router = Arc::<Models>::clone(models);
    let available = Arc::new(Available {
        models: Arc::clone(models),
        executor: Arc::new(Providers::new(inputs)),
        seen: Mutex::default(),
    });
    let routing: Arc<dyn RoutedEmbeddings> = Arc::<Available>::clone(&available);
    inputs
        .routing
        .set(Arc::downgrade(&routing))
        .unwrap_or_else(|_error| panic!("router was already initialized"));
    available
}

#[tokio::test]
async fn embedder_keeps_empty_first_vector() {
    let (base, _server) = provider().await;
    let inputs = deps(&[("OPENAI_BASE_URL", &base), ("OPENAI_API_KEY", "key")]);
    let (redis, qdrant) = redis_and_qdrant(&inputs);
    let prompt = "empty vector";
    let stored = redis.embedder.embed(prompt, None).await.unwrap();
    let original = qdrant.embedder.embed(prompt, None).await.unwrap();
    assert!(stored.is_empty());
    assert!(original.is_empty());
}

#[tokio::test]
async fn embedder_live_router() {
    let (base, _server) = provider().await;
    let (target, _routed) = provider().await;
    let mut inputs = deps(&[
        ("OPENAI_BASE_URL", &base),
        ("OPENAI_API_KEY", "key"),
        ("SEMANTIC_CACHE_EMBEDDING_TIMEOUT_SECONDS", "2.5"),
    ]);
    let models = Arc::new(Models::default());
    let router = attach(&mut inputs, &models);
    let (redis, qdrant) = redis_and_qdrant(&inputs);
    let prompt = "hello there world";
    let metadata =
        serde_json::from_str(r#"{"tenant":"alpha","semantic-cache-embedding":false}"#).unwrap();
    let caller = Some(&metadata);
    assert_eq!(
        redis.embedder.embed(prompt, caller).await.unwrap(),
        [2.0_f32]
    );
    assert_eq!(
        qdrant.embedder.embed(prompt, caller).await.unwrap(),
        [2.0_f64]
    );
    assert!(router.seen.lock().unwrap().is_empty());
    install(&models, "http://127.0.0.1:1");
    install_sibling(&models, &target);
    let redis_vector = redis.embedder.embed(prompt, caller).await.unwrap();
    let qdrant_vector = qdrant.embedder.embed(prompt, caller).await.unwrap();
    assert_eq!(redis_vector, [1.0_f32]);
    assert_eq!(qdrant_vector, [1.0_f64]);
    check_router(&router, &metadata);
}

pub(super) fn deployment(model: &str, base: &str, key: Option<&str>) -> RequestMap {
    let mut fields = RequestMap::from([
        ("model".to_owned(), ModelValue::Text(model.to_owned())),
        ("api_base".to_owned(), ModelValue::Text(base.to_owned())),
    ]);
    if let Some(token) = key {
        fields.insert("api_key".to_owned(), ModelValue::Text(token.to_owned()));
    }
    fields
}

fn install_sibling(models: &Models, target: &str) {
    let sibling = ModelValue::Object(deployment("openai/actual", target, Some("routed")));
    models
        .0
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .litellm_params
        .insert("sibling".to_owned(), sibling);
}

fn check_router(router: &Available, metadata: &Object) {
    let fields: RequestMap = serde_json::from_str(
        r#"{"cache":{"no-store":true,"no-cache":true},
        "metadata":{"tenant":"alpha","semantic-cache-embedding":true},
        "timeout":2.5,"num_retries":0}"#,
    )
    .unwrap();
    let expected = (
        DEFAULT_MODEL.to_owned(),
        ModelValue::Text("hello there".to_owned()),
        fields,
    );
    assert_eq!(*router.seen.lock().unwrap(), [expected.clone(), expected]);
    assert_eq!(
        metadata["semantic-cache-embedding"],
        PromptJson::Bool(false)
    );
}

fn deployment_reply(uri: &Uri, headers: &HeaderMap, body: &RequestMap) -> Json<RequestMap> {
    assert_eq!(headers["x-project"], "semantic");
    assert_eq!(headers["x-request"], "extra");
    if uri.path() == "/v1/embeddings" {
        assert_eq!(headers["authorization"], "Bearer deployed");
        let expected: RequestMap = serde_json::from_str(
            r#"{
            "model":"text-embedding-3-small", "input":"hello",
            "dimensions":2, "user":"worker"
        }"#,
        )
        .unwrap();
        assert_eq!(body, &expected);
        return Json(serde_json::from_str(r#"{"data":[{"embedding":[7.0,-1.25]}]}"#).unwrap());
    }

    assert_eq!(headers["api-key"], "azure-secret");
    assert!(!headers.contains_key("authorization"));
    assert_eq!(uri.query(), Some("api-version=2024-06-01"));
    assert_eq!(body["model"], ModelValue::Text("encoder".to_owned()));
    assert_eq!(
        body["encoding_format"],
        ModelValue::Text("base64".to_owned())
    );
    assert_eq!(body["dimensions"], ModelValue::Number(Number::from(2_u32)));
    Json(serde_json::from_str(r#"{"data":[{"embedding":"AADgQAAAoL8="}]}"#).unwrap())
}

async fn endpoint(path: &str) -> (String, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let route = post(
        |uri: Uri, headers: HeaderMap, Json(body): Json<RequestMap>| async move {
            match uri.path() {
                "/api/embed" => {
                    assert!(!headers.contains_key("authorization"));
                    assert_eq!(body["model"], ModelValue::Text("nomic".to_owned()));
                    assert_eq!(
                        body["input"],
                        ModelValue::List(vec![ModelValue::Text("hello".to_owned())])
                    );
                    return Json(serde_json::from_str(r#"{"embeddings":[[7.0]]}"#).unwrap());
                }
                "/embeddings" => {
                    assert_eq!(headers["authorization"], "Bearer private");
                }
                "/openai/deployments/token/embeddings" => {
                    assert_eq!(headers["authorization"], "Bearer managed");
                    assert!(!headers.contains_key("api-key"));
                }
                _ => return deployment_reply(&uri, &headers, &body),
            }
            assert_eq!(
                body["encoding_format"],
                ModelValue::Text("float".to_owned())
            );
            Json(serde_json::from_str(r#"{"data":[{"embedding":[7.0]}]}"#).unwrap())
        },
    );
    let paths = Router::new().route(path, route);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        serve(listener, paths).await.unwrap();
    });
    (base, tasks)
}

#[rstest]
#[case::base_url("OPENAI_BASE_URL", false)]
#[case::api_base("OPENAI_API_BASE", false)]
#[case::both("OPENAI_BASE_URL", true)]
#[tokio::test]
async fn openai_base_precedence(#[case] variable: &str, #[case] fallback: bool) {
    let (base, _server) = endpoint("/embeddings").await;
    let mut vars = vec![
        ("OPENAI_API_KEY", "private"),
        ("LITELLM_DEFAULT_EMBEDDING_ENCODING_FORMAT", "float"),
    ];
    vars.push((variable, &base));
    if fallback {
        vars.push(("OPENAI_API_BASE", "http://127.0.0.1:1"));
    }
    let (redis, _qdrant) = redis_and_qdrant(&deps(&vars));
    assert_eq!(
        redis.embedder.embed("hello", None).await.unwrap(),
        [7.0_f32]
    );
}

#[tokio::test]
async fn global_base_and_key_win() {
    let (base, _server) = endpoint("/embeddings").await;
    let mut inputs = deps(&[
        ("OPENAI_API_KEY", "ignored"),
        ("OPENAI_BASE_URL", "http://127.0.0.1:1"),
        ("LITELLM_DEFAULT_EMBEDDING_ENCODING_FORMAT", "float"),
    ]);
    let loader = ConfigLoader {
        lookup: inputs.env.clone(),
    };
    let config = loader
        .load(&format!(
            "litellm_settings: {{api_base: '{base}', api_key: private}}"
        ))
        .unwrap();
    inputs.sdk = config.sections.resource_sdk_settings;
    let (_redis, qdrant) = redis_and_qdrant(&inputs);
    assert_eq!(
        qdrant.embedder.embed("hello", None).await.unwrap(),
        [7.0_f64]
    );
}

#[tokio::test]
async fn ollama_without_openai_key() {
    let (base, _server) = endpoint("/api/embed").await;
    let inputs = deps(&[("OLLAMA_API_BASE", &base)]);
    let params = REDIS.replace(
        "redis_url",
        r#"redis_semantic_cache_embedding_model":"ollama/nomic","redis_url"#,
    );
    let SemanticBackend::Redis(cache, _) = build(&params, &inputs) else {
        panic!("expected Redis")
    };
    assert_eq!(
        cache.embedder.embed("hello", None).await.unwrap(),
        [7.0_f32]
    );
}

#[rstest]
#[case::deployment(false)]
#[case::global(true)]
#[tokio::test]
async fn ollama_endpoint_precedence(#[case] global: bool) {
    let (base, _server) = endpoint("/api/embed").await;
    let unused = "http://127.0.0.1:1";
    let mut inputs = deps(&[("OLLAMA_API_BASE", unused), ("OPENAI_API_KEY", "unused")]);
    let target = if global {
        inputs.sdk.api_base = Some(base.clone());
        unused
    } else {
        base.as_str()
    };
    let models = Arc::new(Models::default());
    install(&models, target);
    let _routing = attach(&mut inputs, &models);
    models.0.lock().unwrap().as_mut().unwrap().litellm_params =
        deployment("ollama/nomic", target, None);
    let (_, qdrant) = redis_and_qdrant(&inputs);
    assert_eq!(
        qdrant.embedder.embed("hello", None).await.unwrap(),
        [7.0_f64]
    );
}

fn deployment_options() -> RequestMap {
    let fields = r#"{"dimensions":2,
        "headers":{"x-project":"semantic","x-request":"original"},
        "extra_headers":{"x-request":"extra"}}"#;
    serde_json::from_str(fields).unwrap()
}

#[tokio::test]
async fn embedder_deployment_options_and_header_precedence() {
    let (base, _server) = endpoint("/v1/embeddings").await;
    let mut inputs = deps(&[]);
    let models = Arc::new(Models::default());
    install(&models, &base);
    let _routing = attach(&mut inputs, &models);
    let mut fields = deployment_options();
    fields.extend(deployment(
        "openai/text-embedding-3-small",
        &format!("{base}/v1"),
        Some("deployed"),
    ));
    fields.insert("user".to_owned(), ModelValue::Text("worker".to_owned()));
    models.0.lock().unwrap().as_mut().unwrap().litellm_params = fields;
    let (_, qdrant) = redis_and_qdrant(&inputs);
    assert_eq!(
        qdrant.embedder.embed("hello", None).await.unwrap(),
        [7.0_f64, -1.25_f64]
    );
}

#[tokio::test]
async fn azure_deployment_credentials() {
    let (base, _server) = endpoint("/openai/deployments/encoder/embeddings").await;
    let mut inputs = deps(&[
        ("OPENAI_API_KEY", "never-send"),
        ("AZURE_API_VERSION", "ignored"),
        ("AZURE_API_KEY", "wrong"),
    ]);
    let models = Arc::new(Models::default());
    install(&models, &base);
    let _routing = attach(&mut inputs, &models);
    let mut fields = deployment_options();
    fields.extend(deployment("azure/encoder", &base, Some("azure-secret")));
    fields.insert(
        "api_version".to_owned(),
        ModelValue::Text("2024-06-01".to_owned()),
    );
    models.0.lock().unwrap().as_mut().unwrap().litellm_params = fields;
    let (redis, qdrant) = redis_and_qdrant(&inputs);
    assert_eq!(
        redis.embedder.embed("hello", None).await.unwrap(),
        [7.0_f32, -1.25_f32]
    );
    assert_eq!(
        qdrant.embedder.embed("hello", None).await.unwrap(),
        [7.0_f64, -1.25_f64]
    );
}

#[tokio::test]
async fn azure_token_beats_the_key() {
    let (base, _server) = endpoint("/openai/deployments/token/embeddings").await;
    let mut inputs = deps(&[("AZURE_API_BASE", &base), ("AZURE_API_KEY", "unused")]);
    let models = Arc::new(Models::default());
    install(&models, &base);
    let _routing = attach(&mut inputs, &models);
    let fields = serde_json::from_str(
        r#"{"model":"azure/token","azure_ad_token":"managed","encoding_format":"float"}"#,
    )
    .unwrap();
    models.0.lock().unwrap().as_mut().unwrap().litellm_params = fields;
    let (_, qdrant) = redis_and_qdrant(&inputs);
    assert_eq!(
        qdrant.embedder.embed("hello", None).await.unwrap(),
        [7.0_f64]
    );
}

#[rstest]
#[case::unrelated_base("openai/actual")]
#[case::other_provider("other/encoder")]
#[tokio::test]
async fn never_sends_a_foreign_key(#[case] model: &str) {
    let (base, _server) = provider().await;
    let mut inputs = deps(&[
        ("OPENAI_API_KEY", "routed"),
        ("OPENAI_BASE_URL", "http://127.0.0.1:1"),
    ]);
    let models = Arc::new(Models::default());
    install(&models, &base);
    let _routing = attach(&mut inputs, &models);
    let fields = deployment(model, &base, None);
    models.0.lock().unwrap().as_mut().unwrap().litellm_params = fields;
    let (_, qdrant) = redis_and_qdrant(&inputs);
    let failure = qdrant.embedder.embed("hello", None).await.unwrap_err();
    assert_eq!(failure.to_string(), "the embedding call failed");
}

#[rstest]
#[case::unrelated("unregistered/other")]
#[case::unknown("unregistered-encoder")]
#[tokio::test]
async fn embedder_unprefixed_models_never_use_unrelated_openai_credentials(#[case] model: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let inputs = deps(&[("OPENAI_BASE_URL", &base), ("OPENAI_API_KEY", "unrelated")]);
    let params = REDIS.replace(
        "redis_url",
        &format!(r#"redis_semantic_cache_embedding_model":"{model}","redis_url"#),
    );
    let SemanticBackend::Redis(cache, _) = build(&params, &inputs) else {
        panic!("expected Redis")
    };
    let call = cache.embedder.embed("private prompt", None);
    let Either::Left((result, _)) = select(call, pin!(listener.accept())).await else {
        panic!("OpenAI received an embedding request for {model}");
    };
    assert_eq!(result.unwrap_err().to_string(), "the embedding call failed");
}

#[rstest]
#[case::invalid(r#"{"data":[{"embedding":"!"}]}"#, "invalid base64 embedding")]
#[case::partial_float(r#"{"data":[{"embedding":"AAAA"}]}"#, "incomplete FLOAT32 embedding")]
#[case::overflow(r#"{"data":[{"embedding":[1e999]}]}"#, "invalid embedding number")]
fn embedder_rejects_malformed_vectors(#[case] response: &str, #[case] message: &str) {
    let Err(error) = serde_json::from_str::<Reply>(response) else {
        panic!("malformed vector was accepted")
    };
    assert!(error.to_string().starts_with(message));
}

#[test]
fn embedder_normalizes_mixed_vectors() {
    let response = r#"{"data":[
        {"index":0,"embedding":"AADgQAAAoL8="},
        {"index":1,"embedding":[0.125,1.0e40]}
    ]}"#;
    let reply: Reply = serde_json::from_str(response).unwrap();
    let normalized: Reply = serde_json::from_slice(&serde_json::to_vec(&reply).unwrap()).unwrap();
    assert_eq!(normalized.data.len(), 2);
    assert_eq!(normalized.data[0].embedding, [7.0_f64, -1.25_f64]);
    assert_eq!(normalized.data[1].embedding, [0.125_f64, 1.0e40_f64]);
}

#[tokio::test]
async fn embedder_resolves_cohere_by_catalog() {
    let route = post(
        |headers: HeaderMap, Json(body): Json<RequestMap>| async move {
            assert_eq!(headers["authorization"], "Bearer cohere-secret");
            let expected: RequestMap = serde_json::from_str(
                r#"{
                "model":"embed-english-v3.0","texts":["hello"],"input_type":"search_query"
            }"#,
            )
            .unwrap();
            assert_eq!(body, expected);
            r#"{"embeddings":{"float":[[0.75]]}}"#
        },
    );
    let (base, _server) = serve_routes(Router::new().route("/v2/embed", route)).await;
    let mut inputs = deps(&[
        ("OPENAI_API_KEY", "unrelated"),
        ("COHERE_API_KEY", "cohere-secret"),
    ]);
    let models = Arc::new(Models::default());
    install(&models, &base);
    let mut fields = deployment("embed-english-v3.0", &format!("{base}/v2/embed"), None);
    fields.insert(
        "input_type".to_owned(),
        ModelValue::Text("search_query".to_owned()),
    );
    models.0.lock().unwrap().as_mut().unwrap().litellm_params = fields;
    let _routing = attach(&mut inputs, &models);
    let (cache, _) = redis_and_qdrant(&inputs);
    assert_eq!(
        cache.embedder.embed("hello", None).await.unwrap(),
        [0.75_f32]
    );
}

#[tokio::test]
async fn embedder_cohere_default_keeps_credentials_from_global_endpoint() {
    let unrelated = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_base = format!("http://{}", proxy.local_addr().unwrap());
    let mut inputs = deps(&[("COHERE_API_KEY", "cohere-secret")]);
    inputs.sdk.api_base = Some(format!("http://{}", unrelated.local_addr().unwrap()));
    let env = [
        ("HTTPS_PROXY".to_owned(), proxy_base),
        ("NO_PROXY".to_owned(), "127.0.0.1".to_owned()),
    ]
    .into_iter()
    .collect();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &env).unwrap();
    inputs.client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let args = serde_json::from_str(
        r#"{"model":"cohere/embed-english-v3.0","input":"private prompt","timeout":1}"#,
    )
    .unwrap();
    let executor = Providers::new(&inputs);
    let (result, ()) = join(executor.embed(args), expect_cohere_connect(proxy)).await;
    let Err(_closed) = result else {
        panic!("the test proxy never tunnels requests");
    };
    timeout(Duration::from_millis(20), unrelated.accept())
        .await
        .unwrap_err();
}

async fn expect_cohere_connect(listener: TcpListener) {
    timeout(Duration::from_secs(2), async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut line = String::new();
        BufReader::new(socket).read_line(&mut line).await.unwrap();
        assert!(line.starts_with("CONNECT api.cohere.ai:443 "));
    })
    .await
    .unwrap();
}

async fn serve_routes(app: Router) -> (String, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { serve(listener, app).await.unwrap() });
    (base, tasks)
}

#[tokio::test]
async fn embedder_ollama_forwards_embedding_options() {
    let route = post(|Json(body): Json<RequestMap>| async move {
        let expected: RequestMap = serde_json::from_str(r#"{"model":"nomic","input":["hello"],"dimensions":2,"truncate":false,"keep_alive":"5m","options":{"num_ctx":512,"num_gpu":1}}"#).unwrap();
        assert_eq!(body, expected);
        r#"{"embeddings":[[0.125,-0.5]]}"#
    });
    let (base, _server) = serve_routes(Router::new().route("/api/embed", route)).await;
    let mut inputs = deps(&[]);
    let models = Arc::new(Models::default());
    install(&models, &base);
    let mut fields = deployment("ollama/nomic", &base, None);
    let native: RequestMap = serde_json::from_str(
        r#"{"dimensions":2,"truncate":false,"keep_alive":"5m","num_ctx":512,"options":{"num_gpu":1},"azure_ad_token":"unused","litellm_call_id":"unused","aws_region_name":"unused","authorization":"unused","num_batch":null}"#,
    )
    .unwrap();
    fields.extend(native);
    models.0.lock().unwrap().as_mut().unwrap().litellm_params = fields;
    let _routing = attach(&mut inputs, &models);
    let (redis, _) = redis_and_qdrant(&inputs);
    assert_eq!(
        redis.embedder.embed("hello", None).await.unwrap(),
        [0.125_f32, -0.5_f32]
    );
}

#[rstest]
#[case::cohere_reject("cohere/embed-english-v3.0", r#"{"user":"customer"}"#, "user", false)]
#[case::cohere_drop("cohere/embed-english-v3.0", r#"{"user":"customer"}"#, "user", true)]
#[case::ollama_reject(
    "ollama/nomic",
    r#"{"encoding_format":"base64"}"#,
    "encoding_format",
    false
)]
#[case::ollama_drop(
    "ollama/nomic",
    r#"{"encoding_format":"base64","drop_params":true}"#,
    "encoding_format",
    false
)]
#[tokio::test]
async fn embedder_native_standard_parameter_policy(
    #[case] model: &str,
    #[case] options: &str,
    #[case] name: &'static str,
    #[case] global_drop: bool,
) {
    let route = post(move |Json(body): Json<RequestMap>| async move {
        assert!(!serde_json::to_string(&body).unwrap().contains(name));
        r#"{"embeddings":[[0.125]],"meta":{"billed_units":{"input_tokens":1}}}"#
    });
    let (base, _server) = serve_routes(Router::new().fallback_service(route)).await;
    let mut inputs = deps(&[]);
    inputs.drop_params = global_drop;
    let mut args = deployment(model, &base, None);
    args.extend(serde_json::from_str::<RequestMap>(options).unwrap());
    args.insert("input".to_owned(), ModelValue::Text("hello".to_owned()));
    args.insert(
        "timeout".to_owned(),
        ModelValue::Number(Number::from(1_u32)),
    );
    let response = Providers::new(&inputs).embed(args).await;
    if global_drop || options.contains("drop_params") {
        assert_eq!(response.unwrap().data[0].embedding, [0.125_f64]);
    } else {
        let Err(error) = response else {
            panic!("expected parameter rejection")
        };
        assert!(error.to_string().contains(name));
    }
}

#[rstest]
#[case::reject("text-embedding-ada-002", "{}", false, None)]
#[case::allow(
    "text-embedding-ada-002",
    r#"{"allowed_openai_params":["dimensions"]}"#,
    false,
    Some(true)
)]
#[case::drop(
    "text-embedding-ada-002",
    r#"{"drop_params":true}"#,
    false,
    Some(false)
)]
#[case::global_drop(
    "text-embedding-ada-002",
    r#"{"drop_params":false}"#,
    true,
    Some(false)
)]
#[case::explicit_drop_ada(
    "text-embedding-ada-002",
    r#"{"additional_drop_params":["dimensions"]}"#,
    false,
    Some(false)
)]
#[case::explicit_drop_v3(
    "text-embedding-3-small",
    r#"{"additional_drop_params":["dimensions"]}"#,
    false,
    Some(false)
)]
#[tokio::test]
async fn embedder_openai_dimensions_policy(
    #[case] model: &str,
    #[case] policy: &str,
    #[case] global: bool,
    #[case] expected: Option<bool>,
) {
    let route = post(move |Json(body): Json<RequestMap>| async move {
        assert_eq!(Some(body.contains_key("dimensions")), expected);
        r#"{"data":[{"embedding":[0.125]}]}"#
    });
    let (base, _server) = serve_routes(Router::new().route("/embeddings", route)).await;
    let mut inputs = deps(&[("OPENAI_API_KEY", "private"), ("OPENAI_API_BASE", &base)]);
    inputs.drop_params = global;
    let mut args: RequestMap =
        serde_json::from_str(r#"{"input":"hello","timeout":1,"dimensions":2}"#).unwrap();
    args.insert("model".to_owned(), ModelValue::Text(model.to_owned()));
    args.extend(serde_json::from_str::<RequestMap>(policy).unwrap());
    let result = Providers::new(&inputs).embed(args).await;
    if expected.is_some() {
        assert_eq!(result.unwrap().data[0].embedding, [0.125_f64]);
    } else {
        let Err(error) = result else {
            panic!("expected dimensions rejection");
        };
        assert!(error.to_string().contains("dimensions"));
    }
}

#[test]
fn embedder_uses_current_time_for_signing() {
    let clock = deps(&[]).signing_clock;
    let start = SystemTime::now();
    let signed_at = clock.now();
    assert!((start..=SystemTime::now()).contains(&signed_at));
}

struct Fixed;
impl Clock for Fixed {
    fn now(&self) -> SystemTime {
        UNIX_EPOCH
    }
}

#[rstest]
#[case::v1(
    "amazon.titan-embed-text-v1",
    "{}",
    r#"{"inputText":"hello"}"#,
    r#"{"embedding":[0.125,-0.5],"inputTextTokenCount":1}"#
)]
#[case::v2(
    "amazon.titan-embed-text-v2:0",
    r#"{"encoding_format":"base64"}"#,
    r#"{"inputText":"hello","embeddingTypes":["binary"]}"#,
    r#"{"embedding":[0.125,-0.5],"inputTextTokenCount":1}"#
)]
#[case::cohere_list(
    "cohere.embed-english-v3",
    r#"{"dimensions":2}"#,
    r#"{"input_type":"search_document","texts":["hello"],"output_dimension":2}"#,
    r#"{"embeddings":[[0.125,-0.5]]}"#
)]
#[case::cohere_grouped(
    "cohere.embed-english-v3",
    r#"{"dimensions":2}"#,
    r#"{"input_type":"search_document","texts":["hello"],"output_dimension":2}"#,
    r#"{"response_type":"embeddings_by_type","embeddings":{"float":[[0.125,-0.5]]}}"#
)]
#[case::titan_image(
    "amazon.titan-embed-image-v1",
    r#"{"dimensions":256}"#,
    r#"{"inputText":"hello","embeddingConfig":{"outputEmbeddingLength":256}}"#,
    r#"{"embedding":[0.125,-0.5],"inputTextTokenCount":1}"#
)]
#[case::nova(
    "amazon.nova-2-multimodal-embeddings-v1:0",
    r#"{"dimensions":256}"#,
    r#"{"schemaVersion":"nova-multimodal-embed-v1","taskType":"SINGLE_EMBEDDING","singleEmbeddingParams":{"embeddingDimension":256,"embeddingPurpose":"GENERIC_INDEX","text":{"value":"hello","truncationMode":"END"}}}"#,
    r#"{"embeddings":[{"embedding":[0.125,-0.5]}]}"#
)]
#[tokio::test]
async fn embedder_signs_bedrock_for_selected_deployment(
    #[case] model: &str,
    #[case] supplied: &str,
    #[case] expected: &'static str,
    #[case] response: &'static str,
) {
    let route = post(
        move |headers: HeaderMap, Json(body): Json<RequestMap>| async move {
            let auth = headers["authorization"].to_str().unwrap();
            assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=deployment-access/"));
            assert!(auth.contains("/eu-west-1/bedrock/aws4_request"));
            assert_eq!(headers["x-amz-date"], "19700101T000000Z");
            assert_eq!(headers["x-amz-security-token"], "deployment-token");
            assert_eq!(headers["x-project"], "semantic");
            assert_eq!(body, serde_json::from_str::<RequestMap>(expected).unwrap());
            response
        },
    );
    let (base, _server) = serve_routes(Router::new().route("/model/{name}/invoke", route)).await;
    let mut inputs = deps(&[("OPENAI_API_KEY", "foreign"), ("AWS_REGION", "us-east-1")]);
    inputs.signing_clock = Arc::new(Fixed);
    let models = Arc::new(Models::default());
    install(&models, &base);
    let _router = attach(&mut inputs, &models);
    let mut options: RequestMap = serde_json::from_str(
        r#"{
        "aws_access_key_id":"deployment-access", "aws_secret_access_key":"deployment-secret",
        "aws_region_name":"eu-west-1","aws_session_token":"deployment-token",
        "extra_headers":{"x-project":"semantic"}
    }"#,
    )
    .unwrap();
    options.extend(deployment(&format!("bedrock/{model}"), &base, None));
    options.extend(serde_json::from_str::<RequestMap>(supplied).unwrap());
    models.0.lock().unwrap().as_mut().unwrap().litellm_params = options;
    let (_, qdrant) = redis_and_qdrant(&inputs);
    assert_eq!(
        qdrant.embedder.embed("hello", None).await.unwrap(),
        [0.125_f64, -0.5_f64]
    );
}

#[tokio::test]
async fn embedder_routes_provider_status_with_configured_credentials() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let route = post(|headers: HeaderMap| async move {
        assert_eq!(headers["authorization"], "Bearer voyage-key");
        StatusCode::TOO_MANY_REQUESTS
    });
    let app = Router::new().route("/embeddings", route);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { serve(listener, app).await.unwrap() });
    let mut inputs = deps(&[]);
    inputs.family = Some(FamilySettings {
        provider: embedding_provider_settings::Settings::default(),
        host: embedding_host_settings::Settings::default(),
        voyage: voyage_credentials::Settings {
            api_key: Some(SecretString::from("voyage-key")),
        },
    });
    let executor = Providers::new(&inputs);
    let mut args = deployment("voyage/voyage-3", &base, None);
    args.insert("input".to_owned(), ModelValue::Text("hello".to_owned()));
    args.insert(
        "timeout".to_owned(),
        ModelValue::Number(Number::from(5_u32)),
    );
    let request = GenericRequest {
        call_type: "aembedding".to_owned(),
        args,
        logging: None,
        caller: None,
    };
    let Err(failure) = executor.call(request).await else {
        panic!("expected provider failure")
    };
    assert_eq!(class_status(&failure.class()), Some(429));
}

#[tokio::test]
async fn embedder_voyage_contextual_query() {
    let route = post(
        |headers: HeaderMap, Json(body): Json<RequestMap>| async move {
            assert_eq!(headers["authorization"], "Bearer voyage-test");
            let expected: RequestMap = serde_json::from_str(
            r#"{"model":"voyage-context-3","inputs":["hello"],"input_type":"query","encoding_format":"float"}"#,
            )
            .unwrap();
            assert_eq!(body, expected);
            r#"{"data":[{"embedding":[0.75]}]}"#
        },
    );
    let app = Router::new().route("/contextualizedembeddings", route);
    let (base, _server) = serve_routes(app).await;
    let mut inputs = deps(&[]);
    let models = Arc::new(Models::default());
    install(&models, &base);
    let mut fields = deployment("voyage/voyage-context-3", &base, Some("voyage-test"));
    fields.insert(
        "input_type".to_owned(),
        ModelValue::Text("query".to_owned()),
    );
    fields.insert(
        "encoding_format".to_owned(),
        ModelValue::Text("float".to_owned()),
    );
    models.0.lock().unwrap().as_mut().unwrap().litellm_params = fields;
    let _routing = attach(&mut inputs, &models);
    let (cache, _) = redis_and_qdrant(&inputs);
    assert_eq!(
        cache.embedder.embed("hello", None).await.unwrap(),
        [0.75_f32]
    );
}

#[tokio::test]
async fn embedder_routes_gemini_through_studio() {
    let route = post(
        |headers: HeaderMap, Json(body): Json<RequestMap>| async move {
            assert_eq!(headers["x-goog-api-key"], "studio-secret");
            let body = serde_json::to_string(&body).unwrap();
            assert!(body.contains("hello"));
            r#"{"embeddings":[{"values":[0.75]}]}"#
        },
    );
    let app = Router::new().route("/models/gemini-embedding-001:batchEmbedContents", route);
    let (base, _server) = serve_routes(app).await;
    let mut inputs = deps(&[]);
    let models = Arc::new(Models::default());
    install(&models, &base);
    models.0.lock().unwrap().as_mut().unwrap().litellm_params =
        deployment("gemini/gemini-embedding-001", &base, Some("studio-secret"));
    let _routing = attach(&mut inputs, &models);
    let (redis, _) = redis_and_qdrant(&inputs);
    assert_eq!(
        redis.embedder.embed("hello", None).await.unwrap(),
        [0.75_f32]
    );
}

fn mistral_embedding_app() -> Router {
    let route = post(
        |headers: HeaderMap, Json(body): Json<RequestMap>| async move {
            assert_eq!(headers["authorization"], "Bearer mistral-secret");
            assert_eq!(body["model"].as_str(), Some("mistral-embed"));
            assert_eq!(body["input"].as_str(), Some("hello"));
            r#"{"object":"list","model":"mistral-embed","data":[{"object":"embedding","index":0,"embedding":[0.75]}],"usage":{"prompt_tokens":1,"total_tokens":1}}"#
        },
    );
    Router::new().route("/v1/embeddings", route)
}

#[tokio::test]
async fn embedder_calls_mistral_without_router() {
    let (base, _server) = serve_routes(mistral_embedding_app()).await;
    let inputs = deps(&[
        ("MISTRAL_AZURE_API_BASE", &base),
        ("MISTRAL_API_KEY", "mistral-secret"),
    ]);
    let params = REDIS.replace(
        "redis_url",
        r#"redis_semantic_cache_embedding_model":"mistral/mistral-embed","redis_url"#,
    );
    let SemanticBackend::Redis(cache, _) = build(&params, &inputs) else {
        panic!("expected Redis");
    };
    assert_eq!(
        cache.embedder.embed("hello", None).await.unwrap(),
        [0.75_f32]
    );
}

#[rstest]
#[case::sdk_key(None, "mistral-secret")]
#[case::deployment_key(Some("mistral-secret"), "unused-sdk-key")]
#[tokio::test]
async fn embedder_routed_mistral_uses_sdk_key(#[case] key: Option<&str>, #[case] sdk_key: &str) {
    let (base, _server) = serve_routes(mistral_embedding_app()).await;
    let config = ConfigLoader {
        lookup: Default::default(),
    }
    .load(&format!("litellm_settings: {{api_key: {sdk_key}}}"))
    .unwrap();
    let mut inputs = deps(&[]);
    inputs.sdk = config.sections.resource_sdk_settings;
    let models = Arc::new(Models::default());
    install(&models, &base);
    models.0.lock().unwrap().as_mut().unwrap().litellm_params =
        deployment("mistral/mistral-embed", &base, key);
    let _routing = attach(&mut inputs, &models);
    let (redis, _) = redis_and_qdrant(&inputs);
    assert_eq!(
        redis.embedder.embed("hello", None).await.unwrap(),
        [0.75_f32]
    );
}

#[rstest]
#[case::drop_globally(true)]
#[case::reject(false)]
#[tokio::test]
async fn embedder_mistral_uses_parameter_policy(#[case] global: bool) {
    let route = post(|Json(body): Json<RequestMap>| async move {
        assert!(!body.contains_key("dimensions"));
        r#"{"object":"list","model":"mistral-embed","data":[{"object":"embedding","index":0,"embedding":[0.75]}],"usage":{"prompt_tokens":1,"total_tokens":1}}"#
    });
    let app = Router::new().route("/v1/embeddings", route);
    let (base, _server) = serve_routes(app).await;
    let mut inputs = deps(&[
        ("MISTRAL_AZURE_API_BASE", &base),
        ("MISTRAL_API_KEY", "mistral-secret"),
    ]);
    inputs.drop_params = global;
    let args = serde_json::from_str(r#"{"model":"mistral/mistral-embed","input":"hello","timeout":1,"dimensions":2,"drop_params":false}"#).unwrap();
    let response = Providers::new(&inputs).embed(args).await;
    if global {
        assert_eq!(response.unwrap().data[0].embedding, [0.75_f64]);
    } else {
        let Err(error) = response else {
            panic!("expected parameter rejection");
        };
        assert!(error.to_string().contains("dimensions"));
    }
}
