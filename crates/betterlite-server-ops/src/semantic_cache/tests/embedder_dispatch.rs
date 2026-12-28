use std::pin::pin;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::{
    Json, Router,
    http::{HeaderMap, Uri},
    routing::post,
    serve,
};
use betterlite_config::loader::ConfigLoader;
use betterlite_models::decisions::Json as ModelValue;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::Routing;
use betterlite_sdk::router_completion::types::{Deployment, RouterError, Selection};
use futures_util::future::{Either, select};
use rstest::rstest;
use serde_json::{Number, json};
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::super::embedder::Reply;
use super::{
    DEFAULT_MODEL, Models, REDIS, SemanticBackend, SemanticDeps, build, deps, install, provider,
    redis_and_qdrant,
};

pub(super) struct Available {
    models: Arc<Models>,
    seen: Mutex<Vec<(String, ModelValue, RequestMap)>>,
}

#[async_trait]
impl Routing for Available {
    async fn select(&self, selection: &Selection<'_>) -> Result<Deployment, RouterError> {
        self.seen.lock().unwrap().push((
            selection.0.to_owned(),
            selection.1.clone(),
            selection.3.clone(),
        ));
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
        Ok(Deployment {
            model_name: row.model_name,
            litellm_params: params,
            model_info: row.model_info,
        })
    }
    async fn select_sync(&self, _: &Selection<'_>) -> Result<Deployment, RouterError> {
        panic!("synchronous selection")
    }
    fn model_names_contains(&self, _: &str) -> bool {
        panic!("unexpected model lookup")
    }
    fn has_model_id(&self, _: &str) -> bool {
        panic!("unexpected id lookup")
    }
    async fn check(&self, _: &Deployment, _: &RequestMap) -> Result<(), RouterError> {
        Ok(())
    }
    async fn check_sync(&self, _: &Deployment, _: &RequestMap) -> Result<(), RouterError> {
        panic!("synchronous check")
    }
    fn blocks(&self, _: &str, _: &ModelValue, _: &RequestMap) -> bool {
        panic!("unexpected chat check")
    }
}

pub(super) fn attach(inputs: &mut SemanticDeps, models: &Arc<Models>) -> Arc<Available> {
    inputs.router = Arc::<Models>::clone(models);
    let available = Arc::new(Available {
        models: Arc::clone(models),
        seen: Mutex::default(),
    });
    let routing: Arc<dyn Routing> = Arc::<Available>::clone(&available);
    inputs
        .routing
        .set(Arc::downgrade(&routing))
        .unwrap_or_else(|_error| panic!("router was already initialized"));
    available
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
    let routed = redis.embedder.embed(prompt, caller).await.unwrap();
    let routed_qdrant = qdrant.embedder.embed(prompt, caller).await.unwrap();
    assert_eq!(routed, [1.0_f32]);
    assert_eq!(routed_qdrant, [1.0_f64]);
    check_router(&router, &metadata);
}

fn install_sibling(models: &Models, target: &str) {
    let sibling = serde_json::from_value(
        json!({"model":"openai/actual","api_base":target,"api_key":"routed"}),
    )
    .unwrap();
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
        let expected: RequestMap = serde_json::from_value(json!({
            "model":"text-embedding-3-small", "input":"hello",
            "dimensions":2, "user":"worker"
        }))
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
    let fields = json!({"model":"ollama/nomic","api_base":target});
    models.0.lock().unwrap().as_mut().unwrap().litellm_params =
        serde_json::from_value(fields).unwrap();
    let (_, qdrant) = redis_and_qdrant(&inputs);
    assert_eq!(
        qdrant.embedder.embed("hello", None).await.unwrap(),
        [7.0_f64]
    );
}

#[tokio::test]
async fn embedder_deployment_options_and_header_precedence() {
    let (base, _server) = endpoint("/v1/embeddings").await;
    let mut inputs = deps(&[]);
    let models = Arc::new(Models::default());
    install(&models, &base);
    let _routing = attach(&mut inputs, &models);
    let fields = json!({
        "model":"openai/text-embedding-3-small", "api_base":format!("{base}/v1"),
        "api_key":"deployed", "dimensions":2, "user":"worker",
        "headers":{"x-project":"semantic","x-request":"original"},
        "extra_headers":{"x-request":"extra"}
    });
    models.0.lock().unwrap().as_mut().unwrap().litellm_params =
        serde_json::from_value(fields).unwrap();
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
    let fields = json!({
        "model":"azure/encoder", "api_base":base,
        "api_version":"2024-06-01", "api_key":"azure-secret", "dimensions":2,
        "headers":{"x-project":"semantic","x-request":"original"},
        "extra_headers":{"x-request":"extra"}
    });
    models.0.lock().unwrap().as_mut().unwrap().litellm_params =
        serde_json::from_value(fields).unwrap();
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
    let fields = serde_json::from_value(json!({"model":model,"api_base":base})).unwrap();
    models.0.lock().unwrap().as_mut().unwrap().litellm_params = fields;
    let (_, qdrant) = redis_and_qdrant(&inputs);
    let failure = qdrant.embedder.embed("hello", None).await.unwrap_err();
    assert_eq!(failure.to_string(), "the embedding call failed");
}

#[rstest]
#[case::cohere("embed-english-v3.0")]
#[case::bedrock("amazon.titan-embed-text-v1")]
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
#[case::invalid("!")]
#[case::partial_float("AAAA")]
fn embedder_rejects_malformed_vectors(#[case] encoded: &str) {
    let response = json!({"data":[{"embedding":encoded}]});
    assert!(serde_json::from_value::<Reply>(response).is_err());
}
